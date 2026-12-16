//! Cached solid-color buffers for window borders.
//!
//! Each border ring (outer, middle, and inner) is drawn as four thin edge
//! strips (top, bottom, left, right) around an open interior so
//! semi-transparent windows show the wallpaper or underlying windows cleanly.
//! Left and right strips sit strictly between top and bottom so corners never
//! double-blend at partial alpha. The buffers are cached per window so their
//! IDs and commit counters stay stable for the damage tracker.

use smithay::{
    backend::renderer::{Color32F, element::solid::SolidColorBuffer},
    utils::{Logical, Point, Rectangle, Size},
};

/// Border geometry and colors captured for a window. The renderer turns this
/// into four-strip solid-color rings.
#[derive(Debug, Clone, Copy)]
pub struct BorderStyle {
    pub outer_width: f64,
    pub middle_width: f64,
    pub inner_width: f64,
    pub outer_color: Color32F,
    pub middle_color: Color32F,
    pub inner_color: Color32F,
}

impl BorderStyle {
    /// Total thickness of all three border rings on one side.
    pub fn total_width(&self) -> f64 {
        self.outer_width + self.middle_width + self.inner_width
    }
}

#[derive(Default)]
pub struct BorderStrip {
    pub buffer: SolidColorBuffer,
    pub rect: Rectangle<i32, Logical>,
}

impl BorderStrip {
    fn update(&mut self, rect: Rectangle<i32, Logical>, color: Color32F) {
        self.rect = rect;
        if rect.size.w > 0 && rect.size.h > 0 {
            self.buffer.update(rect.size, color);
        }
    }

    pub fn is_visible(&self) -> bool {
        self.rect.size.w > 0 && self.rect.size.h > 0
    }
}

#[derive(Default)]
pub struct BorderRing {
    pub top: BorderStrip,
    pub bottom: BorderStrip,
    pub left: BorderStrip,
    pub right: BorderStrip,
}

impl BorderRing {
    pub fn strips(&self) -> [&BorderStrip; 4] {
        [&self.top, &self.bottom, &self.left, &self.right]
    }

    fn update(&mut self, inset: i32, size: Size<i32, Logical>, thickness: i32, color: Color32F) {
        let w = size.w.max(0);
        let h = size.h.max(0);
        let t = thickness.max(0);
        if w == 0 || h == 0 || t == 0 {
            let empty = Rectangle::from_size(Size::from((0, 0)));
            self.top.update(empty, color);
            self.bottom.update(empty, color);
            self.left.update(empty, color);
            self.right.update(empty, color);
            return;
        }

        let top_h = t.min(h);
        let bottom_h = t.min(h - top_h);
        let mid_h = h - top_h - bottom_h;
        let left_w = t.min(w);
        let right_w = t.min(w - left_w);

        self.top.update(
            Rectangle::new(Point::from((inset, inset)), Size::from((w, top_h))),
            color,
        );
        self.bottom.update(
            Rectangle::new(
                Point::from((inset, inset + h - bottom_h)),
                Size::from((w, bottom_h)),
            ),
            color,
        );
        self.left.update(
            Rectangle::new(
                Point::from((inset, inset + top_h)),
                Size::from((left_w, mid_h)),
            ),
            color,
        );
        self.right.update(
            Rectangle::new(
                Point::from((inset + w - right_w, inset + top_h)),
                Size::from((right_w, mid_h)),
            ),
            color,
        );
    }
}

#[derive(Default)]
pub struct SelectionBoxBuffers {
    pub fill: BorderStrip,
    pub border: BorderRing,
}

impl SelectionBoxBuffers {
    /// Update the translucent fill and four non-overlapping border strips for
    /// a `draw-window` rubber-band box.
    pub fn update(
        &mut self,
        size: Size<i32, Logical>,
        border_width: i32,
        fill_color: Color32F,
        border_color: Color32F,
    ) {
        let w = size.w.max(0);
        let h = size.h.max(0);
        if w == 0 || h == 0 {
            let empty = Rectangle::from_size(Size::from((0, 0)));
            self.fill.update(empty, fill_color);
            self.border.update(0, Size::from((0, 0)), 0, border_color);
            return;
        }
        let bw = border_width.max(0).min(w / 2).min(h / 2);
        self.border.update(0, Size::from((w, h)), bw, border_color);
        let inner_w = (w - 2 * bw).max(0);
        let inner_h = (h - 2 * bw).max(0);
        self.fill.update(
            Rectangle::new(Point::from((bw, bw)), Size::from((inner_w, inner_h))),
            fill_color,
        );
    }
}

#[derive(Default)]
pub struct BorderBuffers {
    pub outer: BorderRing,
    pub middle: BorderRing,
    pub inner: BorderRing,
}

impl BorderBuffers {
    /// Update the outer, middle, and inner four-strip rings. Sizes and offsets
    /// are logical pixels relative to the tile origin; the renderer scales them
    /// to physical pixels.
    pub fn update(&mut self, tile: Size<f64, Logical>, style: BorderStyle) {
        let outer_size = Size::from((
            tile.w.max(0.0).round() as i32,
            tile.h.max(0.0).round() as i32,
        ));
        let outer_px = style.outer_width.max(0.0).round() as i32;
        let middle_px = style.middle_width.max(0.0).round() as i32;
        let inner_px = style.inner_width.max(0.0).round() as i32;

        let middle_inset = outer_px;
        let middle_size = Size::from((
            (outer_size.w - 2 * middle_inset).max(0),
            (outer_size.h - 2 * middle_inset).max(0),
        ));

        let inner_inset = outer_px + middle_px;
        let inner_size = Size::from((
            (outer_size.w - 2 * inner_inset).max(0),
            (outer_size.h - 2 * inner_inset).max(0),
        ));

        self.outer
            .update(0, outer_size, outer_px, style.outer_color);
        self.middle
            .update(middle_inset, middle_size, middle_px, style.middle_color);
        self.inner
            .update(inner_inset, inner_size, inner_px, style.inner_color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn style(outer: f64, middle: f64, inner: f64) -> BorderStyle {
        BorderStyle {
            outer_width: outer,
            middle_width: middle,
            inner_width: inner,
            outer_color: Color32F::new(1.0, 0.0, 0.0, 1.0),
            middle_color: Color32F::new(0.0, 1.0, 0.0, 1.0),
            inner_color: Color32F::new(0.0, 0.0, 1.0, 1.0),
        }
    }

    #[test]
    fn border_rings_form_non_overlapping_strips_around_open_interior() {
        let mut buffers = BorderBuffers::default();
        buffers.update(Size::from((100.0, 50.0)), style(3.0, 2.0, 1.0));

        assert_eq!(
            buffers.outer.top.rect,
            Rectangle::new((0, 0).into(), (100, 3).into())
        );
        assert_eq!(
            buffers.outer.bottom.rect,
            Rectangle::new((0, 47).into(), (100, 3).into())
        );
        assert_eq!(
            buffers.outer.left.rect,
            Rectangle::new((0, 3).into(), (3, 44).into())
        );
        assert_eq!(
            buffers.outer.right.rect,
            Rectangle::new((97, 3).into(), (3, 44).into())
        );

        assert_eq!(
            buffers.middle.top.rect,
            Rectangle::new((3, 3).into(), (94, 2).into())
        );
        assert_eq!(
            buffers.middle.bottom.rect,
            Rectangle::new((3, 45).into(), (94, 2).into())
        );
        assert_eq!(
            buffers.middle.left.rect,
            Rectangle::new((3, 5).into(), (2, 40).into())
        );
        assert_eq!(
            buffers.middle.right.rect,
            Rectangle::new((95, 5).into(), (2, 40).into())
        );

        assert_eq!(
            buffers.inner.top.rect,
            Rectangle::new((5, 5).into(), (90, 1).into())
        );
        assert_eq!(
            buffers.inner.bottom.rect,
            Rectangle::new((5, 44).into(), (90, 1).into())
        );
        assert_eq!(
            buffers.inner.left.rect,
            Rectangle::new((5, 6).into(), (1, 38).into())
        );
        assert_eq!(
            buffers.inner.right.rect,
            Rectangle::new((94, 6).into(), (1, 38).into())
        );
    }

    #[test]
    fn disabled_outer_and_middle_rings_keep_inner_at_origin() {
        let mut buffers = BorderBuffers::default();
        buffers.update(Size::from((100.0, 50.0)), style(0.0, 0.0, 1.0));

        assert!(
            buffers
                .outer
                .strips()
                .iter()
                .all(|strip| !strip.is_visible())
        );
        assert!(
            buffers
                .middle
                .strips()
                .iter()
                .all(|strip| !strip.is_visible())
        );
        assert_eq!(
            buffers.inner.top.rect,
            Rectangle::new((0, 0).into(), (100, 1).into())
        );
        assert_eq!(
            buffers.inner.bottom.rect,
            Rectangle::new((0, 49).into(), (100, 1).into())
        );
        assert_eq!(
            buffers.inner.left.rect,
            Rectangle::new((0, 1).into(), (1, 48).into())
        );
        assert_eq!(
            buffers.inner.right.rect,
            Rectangle::new((99, 1).into(), (1, 48).into())
        );
    }

    #[test]
    fn disabled_middle_ring_leaves_inner_flush_with_outer() {
        let mut buffers = BorderBuffers::default();
        buffers.update(Size::from((100.0, 50.0)), style(3.0, 0.0, 2.0));

        assert!(
            buffers
                .middle
                .strips()
                .iter()
                .all(|strip| !strip.is_visible())
        );
        assert_eq!(
            buffers.inner.top.rect,
            Rectangle::new((3, 3).into(), (94, 2).into())
        );
        assert_eq!(
            buffers.inner.bottom.rect,
            Rectangle::new((3, 45).into(), (94, 2).into())
        );
        assert_eq!(
            buffers.inner.left.rect,
            Rectangle::new((3, 5).into(), (2, 40).into())
        );
        assert_eq!(
            buffers.inner.right.rect,
            Rectangle::new((95, 5).into(), (2, 40).into())
        );
    }

    #[test]
    fn tiny_tile_clamps_without_overlap_or_negative_sizes() {
        let mut buffers = BorderBuffers::default();
        buffers.update(Size::from((4.0, 4.0)), style(3.0, 2.0, 1.0));

        assert_eq!(
            buffers.outer.top.rect,
            Rectangle::new((0, 0).into(), (4, 3).into())
        );
        assert_eq!(
            buffers.outer.bottom.rect,
            Rectangle::new((0, 3).into(), (4, 1).into())
        );
        assert!(!buffers.outer.left.is_visible());
        assert!(!buffers.outer.right.is_visible());
        assert!(
            buffers
                .middle
                .strips()
                .iter()
                .all(|strip| !strip.is_visible())
        );
        assert!(
            buffers
                .inner
                .strips()
                .iter()
                .all(|strip| !strip.is_visible())
        );
    }

    #[test]
    fn selection_box_separates_fill_and_non_overlapping_border() {
        let mut box_buf = SelectionBoxBuffers::default();
        let fill = Color32F::new(0.2, 0.2, 0.2, 0.2);
        let border = Color32F::new(1.0, 1.0, 1.0, 1.0);

        box_buf.update(Size::from((100, 60)), 2, fill, border);
        assert_eq!(
            box_buf.border.top.rect,
            Rectangle::new((0, 0).into(), (100, 2).into())
        );
        assert_eq!(
            box_buf.border.bottom.rect,
            Rectangle::new((0, 58).into(), (100, 2).into())
        );
        assert_eq!(
            box_buf.border.left.rect,
            Rectangle::new((0, 2).into(), (2, 56).into())
        );
        assert_eq!(
            box_buf.border.right.rect,
            Rectangle::new((98, 2).into(), (2, 56).into())
        );
        assert_eq!(
            box_buf.fill.rect,
            Rectangle::new((2, 2).into(), (96, 56).into())
        );

        // Zero border width gives the full box to the fill.
        box_buf.update(Size::from((100, 60)), 0, fill, border);
        assert!(box_buf.border.strips().iter().all(|s| !s.is_visible()));
        assert_eq!(
            box_buf.fill.rect,
            Rectangle::new((0, 0).into(), (100, 60).into())
        );

        // Tiny box clamps border thickness without negative interior size.
        box_buf.update(Size::from((3, 3)), 4, fill, border);
        assert_eq!(
            box_buf.fill.rect,
            Rectangle::new((1, 1).into(), (1, 1).into())
        );

        // Empty box hides all elements.
        box_buf.update(Size::from((0, 50)), 2, fill, border);
        assert!(!box_buf.fill.is_visible());
        assert!(box_buf.border.strips().iter().all(|s| !s.is_visible()));
    }
}
