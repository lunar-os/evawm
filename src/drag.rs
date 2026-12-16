//! Interactive drag state: moves, resizes, canvas pans, and `draw-window` boxes.

use std::time::{Duration, Instant};

use smithay::{
    desktop::Window,
    input::pointer::{CursorIcon, MotionEvent},
    reexports::calloop::timer::{TimeoutAction, Timer},
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Size},
};

use crate::{
    layout::{MIN_COLUMN_WIDTH, ResizeEdges, resized_width},
    state::EvaWM,
    workspace::{Mode, canvas_pixel_size, rects_approx_eq},
};

/// How long a `draw-window` release waits for the spawned client to map before
/// expiring so a failed launch cannot hijack a later unrelated window.
const DRAW_WINDOW_TIMEOUT: Duration = Duration::from_secs(5);

/// Virtual pointer tracking for `clamp-cursor-to-resize` in Canvas mode.
pub struct ResizeClamp {
    /// Unclamped virtual corner coordinate in world space, driven by pointer
    /// deltas so client clamping or cell increments never drift the grab.
    pub virtual_corner: Point<f64, Logical>,
    /// Fixed opposite outer-frame corner in world space.
    pub outer_anchor: Point<f64, Logical>,
    /// Most recently configured content size.
    pub last_configured: Size<i32, Logical>,
}

/// Keeps a clamped Canvas resize anchored until its final post-release commit
/// or finish timeout settles.
pub struct CanvasResizeFinish {
    pub window: Window,
    pub source_output: usize,
    pub source_workspace: usize,
    pub outer_anchor: Point<f64, Logical>,
    pub edges: ResizeEdges,
}

/// Pending placement recorded on `draw-window` release and consumed when the
/// spawned top-level window maps.
#[derive(Debug, Clone)]
pub struct PendingDrawWindow {
    pub output: usize,
    pub workspace_id: u64,
    pub outer_world: Rectangle<f64, Logical>,
    pub app_id: String,
    pub deadline: Instant,
}

impl PendingDrawWindow {
    pub fn is_expired(&self, now: Instant) -> bool {
        now > self.deadline
    }

    pub fn matches_app_id(&self, app_id: Option<&str>) -> bool {
        self.app_id.is_empty() || app_id == Some(self.app_id.as_str())
    }
}

pub enum Drag {
    /// Drag a single window.
    Move {
        window: Window,
        button: u32,
        /// Pointer position minus the window content origin at grab time, in
        /// content-local coordinates. Output independent.
        offset: Point<f64, Logical>,
        source_output: usize,
        source_workspace: usize,
        source_mode: Mode,
        /// Output whose `Space` currently maps the dragged window.
        visual_output: usize,
        /// Whether the preview is currently mapped in `visual_output`.
        preview_mapped: bool,
        /// Source canvas rectangle, for restoring on cancel.
        original_rect: Option<Rectangle<f64, Logical>>,
    },
    ColumnResize {
        window: Window,
        source_output: usize,
        source_workspace: usize,
        index: usize,
        tile: usize,
        button: u32,
        /// Screen-space pointer position at grab time. Screen deltas keep the
        /// grabbed edge under the cursor when the camera moves.
        start: Point<f64, Logical>,
        /// Unclamped virtual screen coordinate when `clamp-cursor-to-resize` is
        /// enabled.
        virtual_screen: Option<Point<f64, Logical>>,
        initial_width: f64,
        initial_height: f64,
        /// Height of the tile above when dragging a top edge.
        initial_previous_height: Option<f64>,
        edges: ResizeEdges,
    },
    CanvasResize {
        window: Window,
        source_output: usize,
        source_workspace: usize,
        button: u32,
        /// World-space pointer position at grab time.
        start: Point<f64, Logical>,
        initial: Rectangle<f64, Logical>,
        edges: ResizeEdges,
        /// Present when `clamp-cursor-to-resize` is enabled.
        clamp: Option<ResizeClamp>,
    },
    Pan {
        button: u32,
        /// Screen-space pointer position at grab time.
        start: Point<f64, Logical>,
        start_view: Point<f64, Logical>,
    },
    DrawWindow {
        output: usize,
        workspace_id: u64,
        button: u32,
        /// Output-local screen coordinates.
        anchor: Point<f64, Logical>,
        current: Point<f64, Logical>,
    },
}

impl Drag {
    pub fn button(&self) -> u32 {
        match self {
            Drag::Move { button, .. }
            | Drag::ColumnResize { button, .. }
            | Drag::CanvasResize { button, .. }
            | Drag::Pan { button, .. }
            | Drag::DrawWindow { button, .. } => *button,
        }
    }

    pub fn is_clamped_resize(&self) -> bool {
        matches!(
            self,
            Drag::CanvasResize { clamp: Some(_), .. }
                | Drag::ColumnResize {
                    virtual_screen: Some(_),
                    ..
                }
        )
    }
}

/// Active corner of an outer window frame for `edges`.
pub(crate) fn outer_rect_corner(
    outer: Rectangle<f64, Logical>,
    edges: ResizeEdges,
) -> Point<f64, Logical> {
    Point::from((
        if edges.left {
            outer.loc.x
        } else {
            outer.loc.x + outer.size.w
        },
        if edges.top {
            outer.loc.y
        } else {
            outer.loc.y + outer.size.h
        },
    ))
}

/// Fixed opposite corner of an outer window frame for `edges`.
pub(crate) fn outer_rect_anchor(
    outer: Rectangle<f64, Logical>,
    edges: ResizeEdges,
) -> Point<f64, Logical> {
    Point::from((
        if edges.left {
            outer.loc.x + outer.size.w
        } else {
            outer.loc.x
        },
        if edges.top {
            outer.loc.y + outer.size.h
        } else {
            outer.loc.y
        },
    ))
}

/// Compute a Canvas window's content rectangle anchored to `outer_anchor`.
pub(crate) fn canvas_anchored_content_rect(
    outer_anchor: Point<f64, Logical>,
    edges: ResizeEdges,
    inset: f64,
    content_size: Size<f64, Logical>,
) -> Rectangle<f64, Logical> {
    let left = if edges.left {
        outer_anchor.x - inset - content_size.w
    } else {
        outer_anchor.x + inset
    };
    let top = if edges.top {
        outer_anchor.y - inset - content_size.h
    } else {
        outer_anchor.y + inset
    };
    Rectangle::new(Point::from((left, top)), content_size)
}

/// Compute the constrained target content size from a clamped Canvas resize's
/// fixed outer anchor and virtual corner.
pub(crate) fn clamped_canvas_target_size(
    outer_anchor: Point<f64, Logical>,
    virtual_corner: Point<f64, Logical>,
    edges: ResizeEdges,
    inset: f64,
    min: Size<i32, Logical>,
    max: Size<i32, Logical>,
) -> Size<i32, Logical> {
    let outer_w = if edges.left {
        outer_anchor.x - virtual_corner.x
    } else {
        virtual_corner.x - outer_anchor.x
    };
    let outer_h = if edges.top {
        outer_anchor.y - virtual_corner.y
    } else {
        virtual_corner.y - outer_anchor.y
    };
    let mut width = (outer_w - 2.0 * inset).max(1.0);
    let mut height = (outer_h - 2.0 * inset).max(1.0);
    if min.w > 0 {
        width = width.max(f64::from(min.w));
    }
    if min.h > 0 {
        height = height.max(f64::from(min.h));
    }
    if max.w > 0 {
        width = width.min(f64::from(max.w));
    }
    if max.h > 0 {
        height = height.min(f64::from(max.h));
    }
    Size::from((
        width.round().max(1.0) as i32,
        height.round().max(1.0) as i32,
    ))
}

/// Normalize a `draw-window` rubber-band rectangle clamped to `working_area`.
pub(crate) fn selection_box(
    anchor: Point<f64, Logical>,
    current: Point<f64, Logical>,
    working_area: Rectangle<f64, Logical>,
) -> Rectangle<i32, Logical> {
    let min_x = working_area.loc.x;
    let max_x = working_area.loc.x + working_area.size.w;
    let min_y = working_area.loc.y;
    let max_y = working_area.loc.y + working_area.size.h;

    let x0 = anchor.x.clamp(min_x, max_x).round() as i32;
    let y0 = anchor.y.clamp(min_y, max_y).round() as i32;
    let x1 = current.x.clamp(min_x, max_x).round() as i32;
    let y1 = current.y.clamp(min_y, max_y).round() as i32;

    Rectangle::new(
        Point::from((x0.min(x1), y0.min(y1))),
        Size::from(((x1 - x0).abs(), (y1 - y0).abs())),
    )
}

/// Panning translates every element, so it keeps a full redraw. Moves,
/// resizes, and selection boxes rely on the output damage tracker.
fn drag_uses_full_redraw(drag: Option<&Drag>) -> bool {
    drag.is_some_and(|drag| matches!(drag, Drag::Pan { .. }))
}

impl EvaWM {
    pub(crate) fn is_clamped_resize_drag(&self) -> bool {
        self.drag.as_ref().is_some_and(Drag::is_clamped_resize)
    }

    pub(crate) fn active_draw_window_box(
        &self,
        output_index: usize,
    ) -> Option<Rectangle<i32, Logical>> {
        if let Some(Drag::DrawWindow {
            output,
            anchor,
            current,
            ..
        }) = &self.drag
        {
            if *output != output_index {
                return None;
            }
            let output_state = self.outputs.get(output_index)?;
            let working_area =
                output_state.workspaces[output_state.active_workspace].working_area();
            return Some(selection_box(*anchor, *current, working_area));
        }

        // Hold the painted box in place until the spawned window maps so the
        // desktop does not flash between release and the client's first frame.
        let pending = self.pending_draw_window.as_ref()?;
        if self.overview_open || pending.is_expired(Instant::now()) {
            return None;
        }
        let output_state = self.outputs.get(output_index)?;
        let workspace = &output_state.workspaces[output_state.active_workspace];
        if workspace.id != pending.workspace_id
            || workspace.mode != Mode::Canvas
            || workspace.has_fullscreen()
        {
            return None;
        }
        let loc = pending.outer_world.loc - output_state.camera_location();
        Some(Rectangle::new(
            loc.to_i32_round(),
            pending.outer_world.size.to_i32_round(),
        ))
    }

    pub(crate) fn cancel_pending_draw_window(&mut self) -> bool {
        let Some(pending) = self.pending_draw_window.take() else {
            return false;
        };
        self.request_redraw_output(pending.output);
        true
    }

    /// Begin a `draw-window` rubber-band grab on the active Canvas workspace.
    pub fn begin_draw_window(&mut self, button: u32) {
        if self.drag.is_some()
            || self.overview_open
            || self.active_fullscreen().is_some()
            || self.active_mode() != Mode::Canvas
            || self.layer_above_windows(self.pointer_pos).is_some()
            || self.config.draw_window.command.is_empty()
        {
            return;
        }
        self.cancel_pending_draw_window();
        let output = self.active_output;
        let workspace_id = self.workspaces()[self.active_workspace()].id;
        let anchor = self.pointer_pos;
        self.set_drag_cursor(CursorIcon::Crosshair);
        self.drag = Some(Drag::DrawWindow {
            output,
            workspace_id,
            button,
            anchor,
            current: anchor,
        });
        self.clear_pointer_focus(self.event_time_msec());
        self.request_redraw_output(output);
    }

    /// Rendered outer frame (content + borders) of `window` in world space,
    /// matching how `render::window` places borders during an active drag.
    pub(crate) fn window_rendered_outer_rect(
        &self,
        output_index: usize,
        workspace_index: usize,
        window: &Window,
    ) -> Option<Rectangle<f64, Logical>> {
        let output = self.outputs.get(output_index)?;
        let workspace = output.workspaces.get(workspace_index)?;
        let inset = workspace.frame_inset();
        let committed = window.geometry().size;
        if let Some(content_loc) = output.space.element_location(window)
            && committed.w > 0
            && committed.h > 0
        {
            let size = committed.to_f64();
            return Some(Rectangle::new(
                content_loc.to_f64() - Point::from((inset, inset)),
                Size::from((size.w + 2.0 * inset, size.h + 2.0 * inset)),
            ));
        }
        match workspace.mode {
            Mode::Canvas => {
                let rect = workspace.canvas.rect(window)?;
                Some(Rectangle::new(
                    rect.loc - Point::from((inset, inset)),
                    Size::from((rect.size.w + 2.0 * inset, rect.size.h + 2.0 * inset)),
                ))
            }
            Mode::Scroll => workspace.scroll.tile_rect(window),
        }
    }

    /// Position the visible pointer onto the active outer corner of the window
    /// currently undergoing a clamped interactive resize.
    pub(crate) fn snap_pointer_to_resize_corner(&mut self, time: u32) {
        let Some((output_index, workspace_index, window, edges)) = (match &self.drag {
            Some(Drag::CanvasResize {
                window,
                source_output,
                source_workspace,
                edges,
                clamp: Some(_),
                ..
            })
            | Some(Drag::ColumnResize {
                window,
                source_output,
                source_workspace,
                edges,
                virtual_screen: Some(_),
                ..
            }) => Some((*source_output, *source_workspace, window.clone(), *edges)),
            _ => None,
        }) else {
            return;
        };

        let Some(outer) = self.window_rendered_outer_rect(output_index, workspace_index, &window)
        else {
            return;
        };
        let Some(output_rect) = self.outputs[output_index].global_rect() else {
            return;
        };

        let corner_world = outer_rect_corner(outer, edges);
        let screen = self.outputs[output_index].overview_world_to_screen(corner_world);
        let max_x = (output_rect.size.w - 1.0).max(0.0);
        let max_y = (output_rect.size.h - 1.0).max(0.0);
        let clamped_screen = Point::from((screen.x.clamp(0.0, max_x), screen.y.clamp(0.0, max_y)));
        if self.pointer_output == output_index
            && (self.pointer_pos.x - clamped_screen.x).abs() < 0.01
            && (self.pointer_pos.y - clamped_screen.y).abs() < 0.01
        {
            return;
        }
        let global = output_rect.loc + clamped_screen;

        self.pointer_output = output_index;
        self.pointer_pos = clamped_screen;
        self.pointer_global = global;

        let world = self.outputs[output_index].overview_screen_to_world(clamped_screen);
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.pointer.clone();
        pointer.motion(
            self,
            None,
            &MotionEvent {
                location: world,
                serial,
                time,
            },
        );
        pointer.frame(self);
        self.pointer_motion = None;
        self.request_redraw_output(output_index);
    }

    /// Re-anchor a clamped Canvas resize (active or finishing) to the window's
    /// newly committed size and re-snap the pointer if the grab is still active.
    pub(crate) fn sync_clamped_canvas_commit(&mut self, window: &Window) {
        if self.canvas_resize_finish.is_none() && !self.is_clamped_resize_drag() {
            return;
        }
        let committed = window.geometry().size;
        if committed.w <= 0 || committed.h <= 0 {
            return;
        }
        let active = match &self.drag {
            Some(Drag::CanvasResize {
                window: dragged,
                source_output,
                source_workspace,
                edges,
                clamp: Some(clamp),
                ..
            }) if dragged == window => Some((
                *source_output,
                *source_workspace,
                clamp.outer_anchor,
                *edges,
                true,
            )),
            _ => self
                .canvas_resize_finish
                .as_ref()
                .filter(|finish| &finish.window == window)
                .map(|finish| {
                    (
                        finish.source_output,
                        finish.source_workspace,
                        finish.outer_anchor,
                        finish.edges,
                        false,
                    )
                }),
        };

        let Some((source_output, source_workspace, outer_anchor, edges, is_active_drag)) = active
        else {
            return;
        };
        let Some(inset) = self
            .outputs
            .get(source_output)
            .and_then(|output| output.workspaces.get(source_workspace))
            .map(|workspace| workspace.frame_inset())
        else {
            return;
        };

        let rect = canvas_anchored_content_rect(outer_anchor, edges, inset, committed.to_f64());
        self.canvas_update_rect_at(source_output, source_workspace, window, rect);
        if is_active_drag {
            self.snap_pointer_to_resize_corner(self.event_time_msec());
        }
    }

    /// Re-snap the pointer after a Scroll client commits new geometry during a
    /// clamped interactive resize.
    pub(crate) fn sync_clamped_scroll_commit(&mut self, window: &Window) {
        if matches!(
            &self.drag,
            Some(Drag::ColumnResize {
                window: dragged,
                virtual_screen: Some(_),
                ..
            }) if dragged == window
        ) {
            self.snap_pointer_to_resize_corner(self.event_time_msec());
        }
    }

    /// Start dragging `window` as a single tile, not its whole column.
    pub fn begin_window_move(&mut self, window: &Window, button: u32) {
        if self.active_fullscreen().is_some() {
            return;
        }
        let source_output = self.active_output;
        let source_workspace = self.active_workspace();
        let source_mode = self.workspaces()[source_workspace].mode;
        if !self.workspaces()[source_workspace].contains(window) {
            return;
        }
        let Some(origin) = self.space().element_location(window) else {
            return;
        };

        // A quick second drag can begin while an open/resize/layout transition
        // is still running. Settle it first so the preview does not briefly use
        // the transition's old rect or scale.
        self.window_states.settle_transitions(window);

        let world = self
            .output_state()
            .overview_screen_to_world(self.pointer_pos);
        let original_rect = (source_mode == crate::workspace::Mode::Canvas)
            .then(|| self.workspaces()[source_workspace].canvas.rect(window))
            .flatten();
        self.space_mut().raise_element(window, false);
        self.set_drag_cursor(CursorIcon::Grabbing);
        self.drag = Some(Drag::Move {
            window: window.clone(),
            button,
            offset: world - origin.to_f64(),
            source_output,
            source_workspace,
            source_mode,
            visual_output: source_output,
            preview_mapped: true,
            original_rect,
        });
        self.clear_pointer_focus(self.event_time_msec());
    }

    fn place_drag_preview(
        &mut self,
        target_output: usize,
        window: &Window,
        location: Point<f64, Logical>,
        mapped: &mut bool,
    ) {
        let space = &mut self.outputs[target_output].space;
        if *mapped {
            space.relocate_element(window, location.to_i32_round());
        } else {
            space.map_element(window.clone(), location.to_i32_round(), false);
            // A newly mapped preview must stay above the target output's
            // existing windows until the drop.
            space.raise_element(window, false);
            *mapped = true;
        }
    }

    /// Restore a dragged window to its source workspace without dropping it.
    pub fn cancel_drag(&mut self) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        match drag {
            Drag::Move {
                window,
                source_output,
                source_workspace,
                source_mode,
                visual_output,
                original_rect,
                ..
            } => {
                if visual_output != source_output {
                    self.outputs[visual_output].space.unmap_elem(&window);
                }
                if source_mode == crate::workspace::Mode::Canvas
                    && let Some(rect) = original_rect
                {
                    self.outputs[source_output].workspaces[source_workspace]
                        .canvas
                        .set_rect(&window, rect);
                }
                {
                    let output = &mut self.outputs[source_output];
                    let workspace = &mut output.workspaces[source_workspace];
                    workspace.apply(&mut output.space);
                    output.map_output();
                }
                self.active_output = source_output;
                let serial = SERIAL_COUNTER.next_serial();
                self.focus_window(Some(&window), serial);
                self.mark_full_redraw_output(source_output);
                if visual_output != source_output {
                    self.mark_full_redraw_output(visual_output);
                }
            }
            Drag::CanvasResize { window, .. } => {
                if self
                    .canvas_resize_finish
                    .as_ref()
                    .is_some_and(|finish| finish.window == window)
                {
                    self.canvas_resize_finish = None;
                }
                self.window_states.end_mouse_resize(&window, Instant::now());
                self.finish_canvas_resize(&window);
            }
            Drag::ColumnResize {
                window,
                source_output,
                ..
            } => {
                self.window_states.end_mouse_resize(&window, Instant::now());
                // The column keeps its last dragged width; just repaint the
                // source output if the layout was changed before cancellation.
                self.request_redraw_output(source_output);
            }
            Drag::Pan { .. } => {}
            Drag::DrawWindow { output, .. } => {
                self.request_redraw_output(output);
            }
        }
        if let Some(status) = self.drag_cursor.take() {
            self.set_cursor_image(status);
        }
        self.sync_pointer_focus(self.event_time_msec());
        self.request_redraw();
    }

    /// Drop drag state for a window that is being destroyed.
    ///
    /// Unlike [`Self::cancel_drag`], this never reinserts or focuses the
    /// window. A client can disappear at any point during a drag; keeping the
    /// dead `Window` in the drag state would let later pointer motion remap it
    /// into a `Space` and retain its client buffers.
    pub fn forget_dragged_window(&mut self, window: &Window) -> bool {
        if self
            .canvas_resize_finish
            .as_ref()
            .is_some_and(|finish| &finish.window == window)
        {
            self.canvas_resize_finish = None;
        }
        let relevant = match &self.drag {
            Some(Drag::Move {
                window: dragged, ..
            })
            | Some(Drag::CanvasResize {
                window: dragged, ..
            })
            | Some(Drag::ColumnResize {
                window: dragged, ..
            }) => dragged == window,
            _ => false,
        };
        if !relevant {
            return false;
        }

        let Some(drag) = self.drag.take() else {
            return false;
        };
        if let Drag::Move {
            source_output,
            visual_output,
            ..
        } = drag
        {
            if let Some(output) = self.outputs.get_mut(visual_output) {
                output.space.unmap_elem(window);
            }
            if visual_output != source_output
                && let Some(output) = self.outputs.get_mut(source_output)
            {
                output.space.unmap_elem(window);
            }
            // The preview was mapped in one or both outputs; force those areas
            // to repaint without the dead element.
            self.mark_full_redraw_output(source_output);
            if visual_output != source_output {
                self.mark_full_redraw_output(visual_output);
            }
        } else {
            self.request_redraw();
        }

        if let Some(status) = self.drag_cursor.take() {
            self.set_cursor_image(status);
        }
        self.sync_pointer_focus(self.event_time_msec());
        true
    }

    pub fn end_drag(&mut self) {
        if let Some(drag) = self.drag.take() {
            match drag {
                Drag::Move {
                    window,
                    offset,
                    source_output,
                    source_workspace,
                    source_mode,
                    ..
                } => {
                    let target_output = self.pointer_output;
                    if target_output != source_output {
                        let output = &self.outputs[target_output];
                        let location = output.overview_screen_to_world(self.pointer_pos) - offset;
                        self.drop_window_from_drag(
                            window,
                            source_output,
                            source_workspace,
                            source_mode,
                            target_output,
                            location,
                        );
                    } else {
                        let world = self
                            .output_state()
                            .overview_screen_to_world(self.pointer_pos);
                        let index = self.active_workspace();
                        if self.workspaces()[index].mode == crate::workspace::Mode::Canvas {
                            let serial = SERIAL_COUNTER.next_serial();
                            self.focus_window(Some(&window), serial);
                        } else {
                            let inset = self.workspaces()[index].frame_inset();
                            let x = world.x - offset.x - inset;
                            let now = self.animation_now();
                            let before = self.capture_content_world_rects(now);
                            self.output_state_mut().workspaces[index]
                                .scroll
                                .move_window_to_position(&window, x);
                            self.apply_layout();
                            // Animate the dropped window from where it was released
                            // into its settled tile, and shift the windows that made
                            // room for it. Without this the drop snaps in one frame.
                            self.start_pending_layout_transitions(&before, now, true);
                            let serial = SERIAL_COUNTER.next_serial();
                            self.focus_window(Some(&window), serial);
                        }
                    }
                }
                Drag::ColumnResize {
                    window,
                    source_output,
                    ..
                } => {
                    // Niri animates the resized column into view on release.
                    let now = self.animation_now();
                    self.window_states
                        .end_mouse_resize(&window, std::time::Instant::now());
                    let config = self.config.animations.view_movement;
                    let animations_off = self.config.animations.off;
                    if let Some(output) = self.outputs.get_mut(source_output) {
                        output.apply_layout(now, config, animations_off);
                    }
                }
                Drag::CanvasResize {
                    window,
                    source_output,
                    source_workspace,
                    edges,
                    clamp,
                    ..
                } => {
                    self.window_states.end_mouse_resize(&window, Instant::now());
                    // Re-send the final size after the last motion event so a
                    // configure that was coalesced or ignored cannot leave the
                    // client smaller than its canvas frame. Keep the xdg
                    // Resizing state until the final commit (or a short
                    // timeout), matching Niri's final-configure wait.
                    if let Some(clamp) = clamp {
                        self.configure_canvas_window(&window, clamp.last_configured);
                        self.canvas_resize_finish = Some(CanvasResizeFinish {
                            window: window.clone(),
                            source_output,
                            source_workspace,
                            outer_anchor: clamp.outer_anchor,
                            edges,
                        });
                    } else if let Some(rect) = self.outputs[source_output].workspaces
                        [source_workspace]
                        .canvas
                        .rect(&window)
                    {
                        self.configure_canvas_window(&window, canvas_pixel_size(rect));
                    }
                    self.window_states.begin_canvas_finish(&window);
                    self.schedule_canvas_resize_finish(window.clone());
                    let serial = SERIAL_COUNTER.next_serial();
                    self.focus_window(Some(&window), serial);
                }
                Drag::Pan { .. } => {}
                Drag::DrawWindow {
                    output,
                    workspace_id,
                    anchor,
                    current,
                    ..
                } => {
                    self.finish_draw_window(output, workspace_id, anchor, current);
                }
            }
            if let Some(status) = self.drag_cursor.take() {
                self.set_cursor_image(status);
            }
            self.sync_pointer_focus(self.event_time_msec());
        }
        self.request_redraw();
    }

    pub fn advance_drag(&mut self, pos: Point<f64, Logical>) {
        let Some(mut drag) = self.drag.take() else {
            return;
        };

        match &mut drag {
            Drag::Move {
                window,
                offset,
                source_output,
                source_workspace,
                source_mode,
                visual_output,
                preview_mapped,
                ..
            } => {
                let target_output = self.pointer_output;
                let target = &self.outputs[target_output];
                let location = target.overview_screen_to_world(self.pointer_pos) - *offset;

                if target_output != *visual_output {
                    self.outputs[*visual_output].space.unmap_elem(window);
                    *visual_output = target_output;
                    *preview_mapped = false;
                }

                if target_output == *source_output && *source_mode == crate::workspace::Mode::Canvas
                {
                    let Some(mut rect) = self.outputs[*source_output].workspaces[*source_workspace]
                        .canvas
                        .rect(window)
                    else {
                        self.drag = Some(drag);
                        return;
                    };
                    rect.loc = location;
                    let workspace = &mut self.outputs[*source_output].workspaces[*source_workspace];
                    if workspace
                        .canvas
                        .maximized
                        .as_ref()
                        .is_some_and(|(maximized, _)| maximized == window)
                    {
                        workspace.canvas.maximized = None;
                    }
                    workspace.canvas.last_restore = Some((window.clone(), rect));
                    workspace.canvas.set_rect(window, rect);
                    // The window is normally already mapped while dragging.
                    // Relocate it without re-inserting or changing activation;
                    // mapping with `activate = true` on every pointer event
                    // activates/deactivates the whole stack and causes visible
                    // stutter from client reconfigures.
                    self.place_drag_preview(target_output, window, location, preview_mapped);
                } else {
                    self.place_drag_preview(target_output, window, location, preview_mapped);
                }
            }
            Drag::ColumnResize {
                source_output,
                source_workspace,
                index,
                tile,
                start,
                initial_width,
                initial_height,
                initial_previous_height,
                edges,
                ..
            } => {
                self.apply_column_resize_step(
                    *source_output,
                    *source_workspace,
                    *index,
                    *tile,
                    self.pointer_pos - *start,
                    *initial_width,
                    *initial_height,
                    *initial_previous_height,
                    *edges,
                );
            }
            Drag::CanvasResize {
                window,
                source_output,
                source_workspace,
                start,
                initial,
                edges,
                ..
            } => {
                let dx = pos.x - start.x;
                let dy = pos.y - start.y;
                let (min, max) =
                    self.canvas_constraints_at(*source_output, *source_workspace, window);
                let mut left = initial.loc.x;
                let mut top = initial.loc.y;
                let mut right = initial.loc.x + initial.size.w;
                let mut bottom = initial.loc.y + initial.size.h;
                if edges.left {
                    left += dx;
                }
                if edges.right {
                    right += dx;
                }
                if edges.top {
                    top += dy;
                }
                if edges.bottom {
                    bottom += dy;
                }
                let mut width = (right - left).max(1.0);
                let mut height = (bottom - top).max(1.0);
                if min.w > 0 {
                    width = width.max(f64::from(min.w));
                }
                if min.h > 0 {
                    height = height.max(f64::from(min.h));
                }
                if max.w > 0 {
                    width = width.min(f64::from(max.w));
                }
                if max.h > 0 {
                    height = height.min(f64::from(max.h));
                }
                if edges.left {
                    left = right - width;
                }
                if edges.top {
                    top = bottom - height;
                }
                let rect = smithay::utils::Rectangle::new(
                    Point::from((left, top)),
                    Size::from((width, height)),
                );
                if let Some(toplevel) = window.toplevel() {
                    toplevel.with_pending_state(|state| {
                        state.states.set(
                            smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::Resizing,
                        );
                    });
                }
                self.canvas_update_rect_at(*source_output, *source_workspace, window, rect);
                self.queue_canvas_configure(
                    window,
                    Size::from((width.round() as i32, height.round() as i32)),
                );
            }
            Drag::Pan {
                start, start_view, ..
            } => {
                let pointer_pos = self.pointer_pos;
                let output = self.output_state_mut();
                let zoom = output.overview_zoom.value.max(0.05);
                let dx = (pointer_pos.x - start.x) / zoom;
                let dy = (pointer_pos.y - start.y) / zoom;
                // Dragging moves the canvas with the pointer: the camera goes
                // opposite to the drag so content follows the hand.
                output.view_x.snap(start_view.x - dx);
                output.view_y.snap(start_view.y - dy);
                output.map_output();
            }
            Drag::DrawWindow { current, .. } => {
                *current = self.pointer_pos;
            }
        }

        let mut dirty = [self.active_output; 2];
        let dirty_count = match &drag {
            Drag::Move {
                source_output,
                visual_output,
                ..
            } => {
                dirty[0] = *source_output;
                dirty[1] = *visual_output;
                usize::from(dirty[0] != dirty[1]) + 1
            }
            Drag::ColumnResize { source_output, .. } | Drag::CanvasResize { source_output, .. } => {
                dirty[0] = *source_output;
                1
            }
            Drag::DrawWindow { output, .. } => {
                dirty[0] = *output;
                1
            }
            _ => 1,
        };
        // Panning translates every element; keep the full redraw there.
        // Moves, resizes, and selection boxes are tracked by normal damage.
        let full_redraw = drag_uses_full_redraw(Some(&drag));
        self.drag = Some(drag);
        for &index in &dirty[..dirty_count] {
            if full_redraw {
                self.mark_full_redraw_output(index);
            } else {
                self.request_redraw_output(index);
            }
        }
    }

    /// Advance a `clamp-cursor-to-resize` drag using raw logical pointer deltas
    /// and snap the visible cursor back to the window's active outer corner.
    pub(crate) fn advance_clamped_resize(&mut self, delta: Point<f64, Logical>, time: u32) {
        let Some(mut drag) = self.drag.take() else {
            return;
        };

        let mut column_dirty = None;
        match &mut drag {
            Drag::CanvasResize {
                window,
                source_output,
                source_workspace,
                edges,
                clamp: Some(clamp),
                ..
            } => {
                let zoom = self.outputs[*source_output].overview_zoom.value.max(0.05);
                clamp.virtual_corner.x += delta.x / zoom;
                clamp.virtual_corner.y += delta.y / zoom;

                let inset =
                    self.outputs[*source_output].workspaces[*source_workspace].frame_inset();
                let (min, max) =
                    self.canvas_constraints_at(*source_output, *source_workspace, window);
                let target_px = clamped_canvas_target_size(
                    clamp.outer_anchor,
                    clamp.virtual_corner,
                    *edges,
                    inset,
                    min,
                    max,
                );
                if target_px != clamp.last_configured {
                    clamp.last_configured = target_px;
                    if let Some(toplevel) = window.toplevel() {
                        toplevel.with_pending_state(|state| {
                            state.states.set(
                                smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::Resizing,
                            );
                        });
                    }
                    self.queue_canvas_configure(window, target_px);
                }

                let committed = window.geometry().size;
                let content_size = if committed.w > 0 && committed.h > 0 {
                    committed.to_f64()
                } else {
                    target_px.to_f64()
                };
                let rect =
                    canvas_anchored_content_rect(clamp.outer_anchor, *edges, inset, content_size);
                let current_rect = self.outputs[*source_output].workspaces[*source_workspace]
                    .canvas
                    .rect(window);
                if current_rect.is_none_or(|old| !rects_approx_eq(old, rect)) {
                    self.canvas_update_rect_at(*source_output, *source_workspace, window, rect);
                }
            }
            Drag::ColumnResize {
                source_output,
                source_workspace,
                index,
                tile,
                start,
                virtual_screen: Some(virtual_screen),
                initial_width,
                initial_height,
                initial_previous_height,
                edges,
                ..
            } => {
                column_dirty = Some(*source_output);
                virtual_screen.x += delta.x;
                virtual_screen.y += delta.y;
                self.apply_column_resize_step(
                    *source_output,
                    *source_workspace,
                    *index,
                    *tile,
                    *virtual_screen - *start,
                    *initial_width,
                    *initial_height,
                    *initial_previous_height,
                    *edges,
                );
            }
            _ => {}
        }

        self.drag = Some(drag);
        self.snap_pointer_to_resize_corner(time);
        if let Some(output) = column_dirty {
            self.request_redraw_output(output);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_column_resize_step(
        &mut self,
        source_output: usize,
        source_workspace: usize,
        index: usize,
        tile: usize,
        screen_delta: Point<f64, Logical>,
        initial_width: f64,
        initial_height: f64,
        initial_previous_height: Option<f64>,
        edges: ResizeEdges,
    ) {
        let zoom = self.outputs[source_output].overview_zoom.value.max(0.05);
        let dx = screen_delta.x / zoom;
        let dy = screen_delta.y / zoom;

        let output = &mut self.outputs[source_output];
        let gap = output.workspaces[source_workspace].gap();
        let max_width = (output.workspaces[source_workspace].working_area().size.w - 2.0 * gap)
            .max(MIN_COLUMN_WIDTH);

        let mut camera_delta = 0.0;
        if let Some(column) = output.workspaces[source_workspace]
            .scroll
            .columns
            .get_mut(index)
            && edges.horizontal()
        {
            let old_width = column.width;
            let new_width =
                resized_width(initial_width, dx, edges.left, MIN_COLUMN_WIDTH, max_width);
            column.set_fixed_width(new_width);
            if edges.left {
                // Keep the right edge anchored on screen while the left edge moves.
                camera_delta = new_width - old_width;
            }
        }

        if edges.top && tile > 0 {
            // Move the boundary between the previous tile and this one instead
            // of growing this tile downward from the column top.
            let previous = initial_previous_height.unwrap_or(0.0) + dy;
            let current = initial_height - dy;
            output.workspaces[source_workspace]
                .scroll
                .set_tile_fixed_height(index, tile - 1, previous);
            output.workspaces[source_workspace]
                .scroll
                .set_tile_fixed_height(index, tile, current);
        } else if edges.bottom {
            output.workspaces[source_workspace]
                .scroll
                .set_tile_fixed_height(index, tile, initial_height + dy);
        }

        if camera_delta != 0.0 {
            let camera = output.workspaces[source_workspace]
                .scroll
                .clamp_camera_x(output.view_x.value + camera_delta);
            output.view_x.snap(camera);
            output.workspaces[source_workspace].scroll.camera_x = camera;
        }
        output.workspaces[source_workspace].apply_windows(&mut output.space);
        output.map_output();
    }

    fn finish_draw_window(
        &mut self,
        output: usize,
        workspace_id: u64,
        anchor: Point<f64, Logical>,
        current: Point<f64, Logical>,
    ) {
        let Some((working_area, camera)) = self.outputs.get(output).map(|output_state| {
            (
                output_state.workspaces[output_state.active_workspace].working_area(),
                output_state.camera_location(),
            )
        }) else {
            return;
        };
        let rect = selection_box(anchor, current, working_area);
        self.request_redraw_output(output);

        let min_size = self.config.draw_window.min_size.max(1);
        if rect.size.w < min_size || rect.size.h < min_size {
            return;
        }
        let Some((program, args)) = self.config.draw_window.command.split_first() else {
            return;
        };

        let outer_world = Rectangle::new(rect.loc.to_f64() + camera, rect.size.to_f64());
        let app_id = self.config.draw_window.app_id.clone();

        let mut command = std::process::Command::new(program);
        command.args(args);
        self.apply_child_env(&mut command);
        match crate::spawn::reap(command, program) {
            Ok(()) => {
                let deadline = Instant::now() + DRAW_WINDOW_TIMEOUT;
                self.pending_draw_window = Some(PendingDrawWindow {
                    output,
                    workspace_id,
                    outer_world,
                    app_id,
                    deadline,
                });
                let handle = self.handle.clone();
                let _ = handle.insert_source(
                    Timer::from_duration(DRAW_WINDOW_TIMEOUT),
                    move |_, _, state: &mut EvaWM| {
                        if state
                            .pending_draw_window
                            .as_ref()
                            .is_some_and(|pending| pending.deadline == deadline)
                        {
                            state.pending_draw_window = None;
                            state.request_redraw_output(output);
                        }
                        TimeoutAction::Drop
                    },
                );
            }
            Err(err) => {
                tracing::warn!("failed to spawn draw-window command {program}: {err}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use smithay::utils::{Point, Rectangle, Size};

    use crate::layout::ResizeEdges;

    use super::{
        Drag, PendingDrawWindow, canvas_anchored_content_rect, clamped_canvas_target_size,
        drag_uses_full_redraw, outer_rect_anchor, outer_rect_corner, selection_box,
    };

    #[test]
    fn only_panning_forces_a_full_redraw() {
        assert!(!drag_uses_full_redraw(None));
        let pan = Drag::Pan {
            button: 0x110,
            start: Point::from((10.0, 20.0)),
            start_view: Point::from((0.0, 0.0)),
        };
        assert!(drag_uses_full_redraw(Some(&pan)));
        let draw = Drag::DrawWindow {
            output: 0,
            workspace_id: 1,
            button: 0x112,
            anchor: Point::from((10.0, 20.0)),
            current: Point::from((110.0, 120.0)),
        };
        assert!(!drag_uses_full_redraw(Some(&draw)));
    }

    #[test]
    fn outer_corner_and_anchor_are_opposite_across_all_quadrants() {
        let outer = Rectangle::new(Point::from((100.0, 200.0)), Size::from((300.0, 150.0)));
        let se = ResizeEdges {
            right: true,
            bottom: true,
            ..Default::default()
        };
        assert_eq!(outer_rect_corner(outer, se), Point::from((400.0, 350.0)));
        assert_eq!(outer_rect_anchor(outer, se), Point::from((100.0, 200.0)));

        let nw = ResizeEdges {
            left: true,
            top: true,
            ..Default::default()
        };
        assert_eq!(outer_rect_corner(outer, nw), Point::from((100.0, 200.0)));
        assert_eq!(outer_rect_anchor(outer, nw), Point::from((400.0, 350.0)));
    }

    #[test]
    fn clamped_canvas_resize_respects_borders_constraints_and_left_top_anchoring() {
        let inset = 4.0;
        let outer = Rectangle::new(Point::from((96.0, 196.0)), Size::from((508.0, 408.0)));
        let nw = ResizeEdges {
            left: true,
            top: true,
            ..Default::default()
        };
        let anchor = outer_rect_anchor(outer, nw); // (604, 604)

        // Drag 50px up-left from initial corner (96, 196) -> (46, 146).
        let target = clamped_canvas_target_size(
            anchor,
            Point::from((46.0, 146.0)),
            nw,
            inset,
            Size::from((200, 150)),
            Size::from((530, 0)),
        );
        assert_eq!(target, Size::from((530, 450)));

        // Drag far past minimum size -> clamped to client min_size.
        let clamped_min = clamped_canvas_target_size(
            anchor,
            Point::from((580.0, 580.0)),
            nw,
            inset,
            Size::from((200, 150)),
            Size::from((0, 0)),
        );
        assert_eq!(clamped_min, Size::from((200, 150)));

        // When a cell-snapping client commits 522x444 instead of 530x450,
        // anchoring keeps the bottom-right outer edge fixed at (604, 604).
        let rect = canvas_anchored_content_rect(anchor, nw, inset, Size::from((522.0, 444.0)));
        assert_eq!(rect.loc, Point::from((78.0, 156.0)));
        assert_eq!(rect.loc.x + rect.size.w + inset, anchor.x);
        assert_eq!(rect.loc.y + rect.size.h + inset, anchor.y);
    }

    #[test]
    fn selection_box_normalizes_all_directions_and_clamps_to_working_area() {
        let area = Rectangle::new(Point::from((0.0, 32.0)), Size::from((1920.0, 1048.0)));

        // Dragging bottom-right to top-left normalizes cleanly.
        let reverse = selection_box(
            Point::from((500.0, 400.0)),
            Point::from((200.0, 150.0)),
            area,
        );
        assert_eq!(
            reverse,
            Rectangle::new(Point::from((200, 150)), Size::from((300, 250)))
        );

        // Dragging into the top bar and past the right edge clamps to working_area.
        let clamped = selection_box(
            Point::from((1800.0, 100.0)),
            Point::from((2100.0, 5.0)),
            area,
        );
        assert_eq!(
            clamped,
            Rectangle::new(Point::from((1800, 32)), Size::from((120, 68)))
        );
    }

    #[test]
    fn pending_draw_window_matches_app_id_wildcard_and_expiry() {
        let now = Instant::now();
        let mut pending = PendingDrawWindow {
            output: 0,
            workspace_id: 1,
            outer_world: Rectangle::new(Point::from((0.0, 0.0)), Size::from((400.0, 300.0))),
            app_id: "evawm-draw-window".to_string(),
            deadline: now + Duration::from_secs(5),
        };
        assert!(!pending.is_expired(now));
        assert!(pending.is_expired(now + Duration::from_secs(6)));
        assert!(pending.matches_app_id(Some("evawm-draw-window")));
        assert!(!pending.matches_app_id(Some("foot")));
        assert!(!pending.matches_app_id(None));

        pending.app_id.clear();
        assert!(pending.matches_app_id(Some("anything")));
        assert!(pending.matches_app_id(None));
    }
}
