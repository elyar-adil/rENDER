//! CSS Overflow 3 §3.1: what a box does with the content that exceeds it.
//!
//! `overflow: hidden` and `overflow: auto` look alike to layout and are not the
//! same thing. Both clip: content outside the padding box is not painted. Only
//! `auto` and `scroll` allow user input to scroll to reach clipped content.
//! `hidden` allows programmatic scrolling, but no user scrolling. `clip`
//! accepts neither. The legacy `ClipMode` distinguishes user scrollports for
//! layout consumers while each axis records its actual permission.
//!
//! Each physical axis additionally distinguishes programmatic-only scrolling
//! (`hidden`) from user scrolling (`auto`/`scroll`) and non-scrollable axes.
//!
//! The scroll offset is deliberately absent. It belongs to whoever owns input
//! and paint scheduling (the shell), the same split sticky positioning makes:
//! layout produces the rectangle and the range, and the consumer supplies the
//! offset and translates the content by it.
//!
//! The range itself is a physical, end-direction extent from the clip's
//! top-left origin, so it models LTR scrolling only. CSS Overflow 3 puts an RTL
//! scrollport's initial scroll position at its inline-start (right) edge and
//! measures offsets from there; representing that needs a direction/origin on
//! this value *and* the shell's scroll-offset convention to change together.
//! Until that consumer-side convention is defined, layout reports the physical
//! reachable extent and does not claim RTL scroll-origin mirroring. That is the
//! remaining RTL sub-case for overflow, kept explicit rather than approximated.

use crate::geometry::{EdgeSizes, PhysicalPoint, PhysicalRect, PhysicalSize};

/// What a box does with the content that exceeds its padding box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipMode {
    /// The content is painted inside the padding box without user scrolling.
    /// Axis modes distinguish hidden programmatic scrolling from clip.
    Clip,
    /// The content is painted only inside the padding box, and the consumer can
    /// scroll it within [`ScrollportGeometry::scrollable`].
    Scrollport,
}

/// Whether an individual axis can move its content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollAxisMode {
    None,
    Programmatic,
    User,
}

/// The geometry of a box that clips its overflow.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollportGeometry {
    pub mode: ClipMode,
    pub x_mode: ScrollAxisMode,
    pub y_mode: ScrollAxisMode,
    /// Both axes clip locally (not propagated to viewport).
    pub clips_content: bool,
    /// CSS overflow is applied at the viewport, not at this element.
    pub overflow_propagated: bool,
    /// Reserved classic scrollbar strips; zero for overlay/default scrollports.
    pub gutter: EdgeSizes,
    /// The padding box, excluding any reserved scrollbar strips, in document space. Content is painted only inside it and
    /// the scroll offset moves the content within it.
    pub clip: PhysicalRect,
    /// An explicitly adjusted overflow paint edge, not CSSOM client geometry.
    pub paint_clip: Option<PhysicalRect>,
    /// The content extent reachable by scrolling, measured from the clip's
    /// origin. Never smaller than the clip itself, so a box with nothing to
    /// scroll has a zero range.
    ///
    /// Only the physical end direction is reachable in this model: content
    /// above or to the left of the padding box is clipped away and cannot be
    /// scrolled to, which is why this is an extent from the origin rather than
    /// a rectangle. See the module comment for the unmodelled RTL start edge.
    pub scrollable: PhysicalSize,
}

impl ScrollportGeometry {
    #[must_use]
    pub fn paint_clip_rect(&self) -> PhysicalRect {
        self.paint_clip.unwrap_or(self.clip)
    }

    /// Largest positive physical offset reachable by user input.
    #[must_use]
    pub fn max_scroll_offset(&self) -> PhysicalPoint {
        self.range(|mode| mode == ScrollAxisMode::User)
    }

    /// The positive physical range accessible to CSSOM View, including hidden.
    #[must_use]
    pub fn max_programmatic_offset(&self) -> PhysicalPoint {
        self.range(|mode| mode != ScrollAxisMode::None)
    }

    fn range(&self, accepts: impl Fn(ScrollAxisMode) -> bool) -> PhysicalPoint {
        let extent = |mode, size: f32, clip: f32| {
            if accepts(mode) {
                (size - clip).max(0.0)
            } else {
                0.0
            }
        };
        PhysicalPoint {
            x: extent(self.x_mode, self.scrollable.width, self.clip.size.width),
            y: extent(self.y_mode, self.scrollable.height, self.clip.size.height),
        }
    }

    /// Clamp a user-input offset to this box's range.
    #[must_use]
    pub fn clamp_scroll_offset(&self, offset: PhysicalPoint) -> PhysicalPoint {
        let maximum = self.max_scroll_offset();
        PhysicalPoint {
            x: finite_non_negative(offset.x).min(maximum.x),
            y: finite_non_negative(offset.y).min(maximum.y),
        }
    }
}

fn finite_non_negative(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}
