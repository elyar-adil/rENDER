//! Positive, physical root scrollable-overflow extent from the final layout tree.
//!
//! In-flow content behind an overflow clip is not reachable from the root;
//! the clipping box itself is. An out-of-flow box follows its containing
//! block's clip chain, not its static-position parent. Viewport-fixed content
//! never enlarges the document scrollport. CSS transforms of the painted bounds
//! and negative/RTL scroll origins remain separate work.

use super::{Solver, block, resolve};
use crate::{
    FragmentId, FragmentKind, PhysicalRect, PhysicalSize, ScrollAxisMode, ScrollportGeometry,
};
use render_css::properties::{
    Overflow, Position, ScrollbarGutter, ScrollbarWidth, TypedPropertyValue,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Default)]
struct Axes {
    x: bool,
    y: bool,
}

impl Axes {
    fn union(self, other: Self) -> Self {
        Self {
            x: self.x || other.x,
            y: self.y || other.y,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct State {
    clips: Axes,
    absolute_containing_clips: Axes,
    fixed_containing_clips: Option<Axes>,
}

impl Solver<'_> {
    pub(super) fn viewport_with_root_gutter(&self) -> PhysicalRect {
        let mut rect = self.initial_containing_rect;
        let Some(style) = self
            .dom
            .children(self.dom.document())
            .unwrap_or_default()
            .iter()
            .find_map(|&id| {
                self.dom
                    .node(id)
                    .is_some_and(|node| matches!(node.kind(), render_dom::NodeKind::Element(_)))
                    .then(|| self.styles.get(&id))
                    .flatten()
            })
        else {
            return rect;
        };
        let gutter = match style.typed("scrollbar-gutter") {
            Some(TypedPropertyValue::ScrollbarGutter(gutter)) => *gutter,
            _ => ScrollbarGutter::Auto,
        };
        if gutter == ScrollbarGutter::Auto
            || style
                .get("writing-mode")
                .is_some_and(|value| !value.css_text().eq_ignore_ascii_case("horizontal-tb"))
        {
            return rect;
        }
        let thickness = match style.typed("scrollbar-width") {
            Some(TypedPropertyValue::ScrollbarWidth(ScrollbarWidth::None)) => 0.0,
            Some(TypedPropertyValue::ScrollbarWidth(ScrollbarWidth::Thin)) => {
                self.options.scrollbar_metrics.thin
            }
            _ => self.options.scrollbar_metrics.normal,
        };
        // The viewport uses the platform's right edge regardless of root
        // direction; both-edges also reserves its left edge.
        let both = gutter == ScrollbarGutter::StableBothEdges;
        let strip = (thickness * style.effective_zoom())
            .max(0.0)
            .min(rect.size.width / if both { 2.0 } else { 1.0 });
        rect.origin.x += if both { strip } else { 0.0 };
        rect.size.width -= strip * if both { 2.0 } else { 1.0 };
        rect
    }

    pub(super) fn root_scrollable_content_size(
        &self,
        root: FragmentId,
        ports: &BTreeMap<FragmentId, ScrollportGeometry>,
    ) -> PhysicalSize {
        let mut size = self.initial_containing_rect.size;
        size.width = size.width.max(0.0);
        size.height = size.height.max(0.0);
        // The solver records only actual overflow boxes; an inline span that
        // happens to specify overflow does not become a clipping ancestor.
        let overflow_boxes: BTreeSet<_> = self.clipping_boxes.iter().map(|(id, _)| *id).collect();
        let mut stack = vec![(root, State::default())];
        let mut visited = vec![false; self.fragments.len()];
        while let Some((id, mut state)) = stack.pop() {
            let index = id.as_u32() as usize;
            let Some(seen) = visited.get_mut(index) else {
                continue;
            };
            if std::mem::replace(seen, true) {
                continue;
            }
            let fragment = &self.fragments[index];
            // Anonymous wrappers may borrow a style, but do not introduce
            // their own positioning or overflow clips. The actual box does.
            let style = match (&fragment.kind, fragment.source) {
                (FragmentKind::Box(_), Some(source)) => self.styles.get(&source),
                _ => None,
            };
            let position = resolve::position(style);
            match position {
                Position::Absolute => state.clips = state.absolute_containing_clips,
                Position::Fixed => {
                    let Some(containing) = state.fixed_containing_clips else {
                        // A viewport-fixed subtree is not document overflow,
                        // including its in-flow and positioned descendants.
                        continue;
                    };
                    state.clips = containing;
                }
                _ => {}
            }
            let margin = match &fragment.kind {
                FragmentKind::Box(geometry) => geometry.margin_rect(),
                FragmentKind::Text(_) => fragment.rect,
            };
            if !state.clips.x {
                let hanging_right = match &fragment.kind {
                    FragmentKind::Text(data) => data.hanging_right,
                    FragmentKind::Box(_) => 0.0,
                };
                for edge in [
                    fragment.rect.right() - hanging_right,
                    margin.right() - hanging_right,
                ] {
                    if edge.is_finite() {
                        size.width = size.width.max(edge - self.initial_containing_rect.origin.x);
                    }
                }
            }
            if !state.clips.y {
                for edge in [fragment.rect.bottom(), margin.bottom()] {
                    if edge.is_finite() {
                        size.height = size.height.max(edge);
                    }
                }
            }

            if let Some(port) = ports.get(&id)
                && port.x_mode == ScrollAxisMode::None
                && port.y_mode == ScrollAxisMode::None
                && let Some(visible) = port.paint_clip
            {
                // A pure clip's exposed descendant overflow is part of its
                // contribution to the document extent, bounded by its actual
                // paint edge. Ancestor clips still stop the document range.
                let right = (port.clip.origin.x + port.scrollable.width).min(visible.right());
                let bottom = (port.clip.origin.y + port.scrollable.height).min(visible.bottom());
                if !state.clips.x {
                    size.width = size
                        .width
                        .max(right - self.initial_containing_rect.origin.x);
                }
                if !state.clips.y {
                    size.height = size
                        .height
                        .max(bottom - self.initial_containing_rect.origin.y);
                }
            }
            if let Some(source) = fragment.source {
                let (x, y) = block::overflow_axes(style);
                // CSS Overflow 3: when either value is not visible or clip,
                // visible computes to auto and clip computes to hidden. If
                // only one axis is clip, the other visible axis stays open.
                let both = [x, y]
                    .into_iter()
                    .any(|axis| !matches!(axis, Overflow::Visible | Overflow::Clip));
                let clips_overflow =
                    overflow_boxes.contains(&id) && !self.overflow_is_propagated(source);
                let paint_containment = block::effective_containment(style).has_paint_containment();
                state.clips = state.clips.union(Axes {
                    x: paint_containment || (clips_overflow && (both || x != Overflow::Visible)),
                    y: paint_containment || (clips_overflow && (both || y != Overflow::Visible)),
                });
                let fixed_containing = block::establishes_fixed_positioning_containing_block(style);
                if fixed_containing || position != Position::Static {
                    state.absolute_containing_clips = state.clips;
                }
                if fixed_containing {
                    state.fixed_containing_clips = Some(state.clips);
                }
            }
            stack.extend(fragment.children.iter().map(|child| (*child, state)));
        }
        size
    }
}
