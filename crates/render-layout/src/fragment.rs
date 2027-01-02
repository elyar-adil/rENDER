//! Immutable output of formatting-context layout.

use std::collections::BTreeMap;

use render_dom::{DomRevision, NodeId};

use super::font::{FontRequest, FontStyle, FontSynthesis};
use super::geometry::{EdgeSizes, PhysicalRect, PhysicalSize};
use super::scrollport::ScrollportGeometry;
use super::solver::TextSpacing;
use super::sticky::StickyConstraint;
use super::tree::FormattingNodeId;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FragmentId(u32);

impl FragmentId {
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }

    /// Construct a fragment id from a raw arena index.
    ///
    /// Public so the embedder's paint tests can synthesize fragments.
    ///
    /// # Panics
    ///
    /// Panics when `index` does not fit in a `u32`.
    #[must_use]
    pub fn from_index(index: usize) -> Self {
        Self(u32::try_from(index).expect("fragment arena exceeded u32 capacity"))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct BoxGeometry {
    pub margin: EdgeSizes,
    pub border: EdgeSizes,
    /// Effective padding includes reserved scrollbar gutters for box/paint
    /// sizing. The CSSOM scrollport/client box subtracts the gutters again.
    pub padding: EdgeSizes,
    pub content_rect: PhysicalRect,
}

impl BoxGeometry {
    #[must_use]
    pub fn padding_rect(&self) -> PhysicalRect {
        PhysicalRect::new(
            self.content_rect.origin.x - self.padding.left,
            self.content_rect.origin.y - self.padding.top,
            self.content_rect.size.width + self.padding.horizontal(),
            self.content_rect.size.height + self.padding.vertical(),
        )
    }

    /// The padding box with any reserved scrollbar strips excluded. This is
    /// the scrollport and CSSOM client rectangle, not the border or paint box.
    #[must_use]
    pub fn client_rect(&self, gutter: EdgeSizes) -> PhysicalRect {
        let padding = self.padding_rect();
        PhysicalRect::new(
            padding.origin.x + gutter.left,
            padding.origin.y + gutter.top,
            (padding.size.width - gutter.horizontal()).max(0.0),
            (padding.size.height - gutter.vertical()).max(0.0),
        )
    }

    #[must_use]
    pub fn border_rect(&self) -> PhysicalRect {
        let padding = self.padding_rect();
        PhysicalRect::new(
            padding.origin.x - self.border.left,
            padding.origin.y - self.border.top,
            padding.size.width + self.border.horizontal(),
            padding.size.height + self.border.vertical(),
        )
    }

    #[must_use]
    pub fn margin_rect(&self) -> PhysicalRect {
        let border = self.border_rect();
        PhysicalRect::new(
            border.origin.x - self.margin.left,
            border.origin.y - self.margin.top,
            border.size.width + self.margin.horizontal(),
            border.size.height + self.margin.vertical(),
        )
    }
}

/// The font request a text run was measured with, owned.
///
/// [`TextFragmentData`] outlives the cascade it was built from, so the family's
/// name is copied into it. Paint reads this rather than re-reading the
/// computed style: layout may have measured a run whose source is not the
/// element the fragment box belongs to, and a second parse of the same
/// declarations at paint time is a second answer waiting to disagree.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredFontRequest {
    family: String,
    weight: u16,
    style: FontStyle,
    synthesis: FontSynthesis,
}

impl StoredFontRequest {
    /// Takes ownership of a borrowed request.
    #[must_use]
    pub fn new(request: FontRequest<'_>) -> Self {
        Self {
            family: request.family.to_owned(),
            weight: request.weight,
            style: request.style,
            synthesis: request.synthesis,
        }
    }

    /// Borrows the owned request again.
    #[must_use]
    pub fn request(&self) -> FontRequest<'_> {
        FontRequest {
            family: &self.family,
            weight: self.weight,
            style: self.style,
            synthesis: self.synthesis,
        }
    }

    /// The `font-family` list this run asked for.
    #[must_use]
    pub fn family(&self) -> &str {
        &self.family
    }

    /// The `font-weight` this run asked for, on §2.2's 1 to 1000 scale.
    #[must_use]
    pub const fn weight(&self) -> u16 {
        self.weight
    }

    /// The `font-style` this run asked for.
    #[must_use]
    pub const fn style(&self) -> FontStyle {
        self.style
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TextFragmentData {
    /// Hanging white-space advances excluded from scrollable overflow at the
    /// physical left and right edges. Painted and selection geometry remain
    /// unchanged; these values travel with the fragment through relayout.
    pub hanging_left: f32,
    pub hanging_right: f32,

    /// The run in display order for a left-to-right painter. An odd-level
    /// bidirectional run has already been reversed by layout (UAX #9 L2), so
    /// the painter must not apply bidi reordering a second time.
    pub text: String,
    pub baseline: f32,
    pub font_size: f32,
    /// The request [`font_size`](Self::font_size) and this run's advances came
    /// from. The painter selects a face from exactly this value, which is what
    /// keeps a measure/draw mismatch from being possible.
    pub font: StoredFontRequest,
    /// The CSS Text 3 §7 `letter-spacing` and `word-spacing` used values the
    /// solver measured this run with.
    ///
    /// Painting and hit testing need the same numbers the line breaker used:
    /// a run's fragment rect is already wide enough for the spacing, so a
    /// painter that shapes the text without it would draw the last glyph short
    /// of the box and a click near the end of a word would land past the text.
    /// Carrying the used values on the fragment is what keeps those consumers
    /// from re-reading (and possibly re-interpreting) the cascade.
    pub spacing: TextSpacing,
    /// Spacing before the run's first typographic character unit because the
    /// run continues after a previous inline unit.
    ///
    /// CSS Text 3 §7.2 inserts tracking between adjacent units, half on each
    /// side, so the gap at an inline boundary is the average of the two runs'
    /// `letter-spacing`. Layout puts that gap at the start of the later run;
    /// this is the used value it recorded, and it is zero at the start of a
    /// line, where §7.2 excludes tracking.
    pub leading_spacing: f32,
    /// Spacing after the run's last typographic character unit that belongs to
    /// the run box rather than to the next one.
    ///
    /// This is normally zero. UAX #9 L2 reverses the characters of an odd-level
    /// run for the left-to-right painter, and that reversal moves the gap at
    /// the logical start of the run to its visual end; `trailing_spacing` is
    /// where the solver records that move so the painted glyphs and the run's
    /// fragment rect still describe the same interval.
    pub trailing_spacing: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FragmentKind {
    Box(BoxGeometry),
    Text(TextFragmentData),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Fragment {
    pub id: FragmentId,
    pub formatting_node: FormattingNodeId,
    pub source: Option<NodeId>,
    pub rect: PhysicalRect,
    pub kind: FragmentKind,
    pub children: Vec<FragmentId>,
}

/// A non-replaced inline's border-box segment contributed by an actual
/// laid-out run. It is separate from painted boxes so geometry publication
/// does not duplicate a glyph, background, or display item.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InlineBoxSegment {
    pub source: NodeId,
    pub rect: PhysicalRect,
}

/// One flat allocation for all contributed segments. Use a sparse index
/// rather than a heap allocation for every inline text-run anchor.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct InlineBoxSegments {
    segments: Vec<InlineBoxSegment>,
    by_anchor: BTreeMap<FragmentId, std::ops::Range<usize>>,
}

impl InlineBoxSegments {
    pub(crate) fn push(&mut self, anchor: FragmentId, segment: InlineBoxSegment) {
        let index = self.segments.len();
        self.segments.push(segment);
        self.by_anchor
            .entry(anchor)
            .and_modify(|range| {
                debug_assert_eq!(range.end, index, "segments for one anchor are contiguous");
                range.end += 1;
            })
            .or_insert(index..index + 1);
    }

    fn get(&self, anchor: FragmentId) -> &[InlineBoxSegment] {
        self.by_anchor
            .get(&anchor)
            .map_or(&[], |range| &self.segments[range.clone()])
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct FragmentTree {
    pub dom_revision: DomRevision,
    /// CSS layout viewport. Its dimensions remain independent from document
    /// overflow so viewport units and fixed-position containing blocks do not
    /// change when a document becomes scrollable.
    pub viewport: PhysicalSize,
    viewport_scrollport_size: PhysicalSize,
    /// Positive document-space extent reachable by the root viewport's
    /// scrollport. This is at least as large as `viewport`.
    pub scrollable_content_size: PhysicalSize,
    root: FragmentId,
    /// The actual document element, when the solver has a DOM.
    document_element: Option<NodeId>,
    fragments: Vec<Fragment>,
    /// Sparse geometry owned by finalized text fragments, in content order.
    inline_boxes: InlineBoxSegments,
    /// Sticky boxes and the geometry that constrains them, keyed by fragment.
    /// Sticky does not move a box during layout (§4.1), so this is the only
    /// record that the box is sticky at all.
    sticky: BTreeMap<FragmentId, StickyConstraint>,
    /// Boxes whose overflow is not `visible`, and what they do with it. A box
    /// that is absent clips nothing.
    clips: BTreeMap<FragmentId, ScrollportGeometry>,
}

impl FragmentTree {
    #[must_use]
    pub const fn root(&self) -> FragmentId {
        self.root
    }

    #[must_use]
    pub fn get(&self, id: FragmentId) -> Option<&Fragment> {
        usize::try_from(id.0)
            .ok()
            .and_then(|index| self.fragments.get(index))
    }

    pub fn iter(&self) -> impl Iterator<Item = &Fragment> {
        self.fragments.iter()
    }

    /// Iterate the final painted layout tree, excluding abandoned fragments
    /// from tentative flex/grid measurements. The arena intentionally keeps
    /// such slots for stable fragment identities but geometry APIs must never
    /// select those stale boxes. Preorder preserves the tree's box order.
    pub fn reachable_fragments(&self) -> impl Iterator<Item = &Fragment> {
        let mut stack = vec![self.root];
        let mut seen = vec![false; self.fragments.len()];
        std::iter::from_fn(move || {
            while let Some(id) = stack.pop() {
                let index = id.as_u32() as usize;
                let Some(visited) = seen.get_mut(index) else {
                    continue;
                };
                if std::mem::replace(visited, true) {
                    continue;
                }
                let Some(fragment) = self.get(id) else {
                    continue;
                };
                stack.extend(fragment.children.iter().rev().copied());
                return Some(fragment);
            }
            None
        })
    }

    /// Largest valid document-space origin for a viewport-sized scrollport.
    #[must_use]
    pub fn max_scroll_offset(&self) -> super::geometry::PhysicalPoint {
        super::geometry::PhysicalPoint {
            x: (self.scrollable_content_size.width - self.viewport_scrollport_size.width).max(0.0),
            y: (self.scrollable_content_size.height - self.viewport_scrollport_size.height)
                .max(0.0),
        }
    }

    /// Clamp an externally supplied scroll offset to this fragment tree.
    #[must_use]
    pub fn clamp_scroll_offset(
        &self,
        offset: super::geometry::PhysicalPoint,
    ) -> super::geometry::PhysicalPoint {
        let maximum = self.max_scroll_offset();
        super::geometry::PhysicalPoint {
            x: finite_non_negative(offset.x).min(maximum.x),
            y: finite_non_negative(offset.y).min(maximum.y),
        }
    }

    /// Convert a pointer/selection coordinate from the painted viewport into
    /// the document coordinate space used by fragments and future hit tests.
    #[must_use]
    pub fn viewport_to_document_point(
        &self,
        point: super::geometry::PhysicalPoint,
        scroll_offset: super::geometry::PhysicalPoint,
    ) -> super::geometry::PhysicalPoint {
        let scroll_offset = self.clamp_scroll_offset(scroll_offset);
        super::geometry::PhysicalPoint {
            x: point.x + scroll_offset.x,
            y: point.y + scroll_offset.y,
        }
    }

    /// Convert a fragment/selection coordinate into the painted viewport.
    #[must_use]
    pub fn document_to_viewport_point(
        &self,
        point: super::geometry::PhysicalPoint,
        scroll_offset: super::geometry::PhysicalPoint,
    ) -> super::geometry::PhysicalPoint {
        let scroll_offset = self.clamp_scroll_offset(scroll_offset);
        super::geometry::PhysicalPoint {
            x: point.x - scroll_offset.x,
            y: point.y - scroll_offset.y,
        }
    }

    /// Assemble a fragment tree from the solver's flat fragment arena.
    #[must_use]
    pub fn new(
        dom_revision: DomRevision,
        viewport: PhysicalSize,
        root: FragmentId,
        fragments: Vec<Fragment>,
    ) -> Self {
        let size = scrollable_content_size(viewport, root, &fragments);
        Self::new_with_document_extent(dom_revision, viewport, root, fragments, size, None)
    }

    /// Assemble the final tree using the solver's overflow-aware root extent.
    pub(crate) fn new_with_document_extent(
        dom_revision: DomRevision,
        viewport: PhysicalSize,
        root: FragmentId,
        fragments: Vec<Fragment>,
        scrollable_content_size: PhysicalSize,
        document_element: Option<NodeId>,
    ) -> Self {
        Self {
            dom_revision,
            viewport,
            viewport_scrollport_size: viewport,
            scrollable_content_size,
            root,
            document_element,
            fragments,
            inline_boxes: InlineBoxSegments::default(),
            sticky: BTreeMap::new(),
            clips: BTreeMap::new(),
        }
    }

    pub(crate) fn with_inline_boxes(mut self, boxes: InlineBoxSegments) -> Self {
        self.inline_boxes = boxes;
        self
    }

    /// Actual inline border-box segments anchored to this finalized fragment.
    /// Their content order follows the fragment tree, not a physical sort.
    #[must_use]
    pub fn inline_boxes(&self, anchor: FragmentId) -> &[InlineBoxSegment] {
        self.inline_boxes.get(anchor)
    }

    pub(crate) fn with_viewport_scrollport_size(mut self, size: PhysicalSize) -> Self {
        self.viewport_scrollport_size = size;
        self
    }

    /// The actual document element whose CSSOM View scroll metrics refer to the root viewport.
    #[must_use]
    pub const fn document_element(&self) -> Option<NodeId> {
        self.document_element
    }

    /// Attach the sticky constraints the solver resolved. Kept apart from
    /// [`FragmentTree::new`] so the arena, the viewport and the scroll offset
    /// that callers already pass keep their meaning.
    #[must_use]
    pub fn with_sticky_constraints(
        mut self,
        sticky: BTreeMap<FragmentId, StickyConstraint>,
    ) -> Self {
        self.sticky = sticky;
        self
    }

    /// The sticky geometry of a box whose computed `position` is `sticky`.
    /// Any other fragment has none, so a box that is not sticky is a no-op
    /// rather than a box that is silently moved.
    #[must_use]
    pub fn sticky_constraint(&self, id: FragmentId) -> Option<&StickyConstraint> {
        self.sticky.get(&id)
    }

    /// Every sticky box in the document, in fragment order.
    pub fn sticky_fragments(&self) -> impl Iterator<Item = (FragmentId, &StickyConstraint)> {
        self.sticky.iter().map(|(id, constraint)| (*id, constraint))
    }

    /// Attach the scrollport geometry the solver resolved. Kept apart from
    /// [`FragmentTree::new`] for the same reason as the sticky constraints.
    #[must_use]
    pub fn with_scrollports(mut self, clips: BTreeMap<FragmentId, ScrollportGeometry>) -> Self {
        self.clips = clips;
        self
    }

    /// The clipping or scrolling geometry of a box whose `overflow` is not
    /// `visible`. `None` means the box clips nothing.
    #[must_use]
    pub fn scrollport(&self, id: FragmentId) -> Option<&ScrollportGeometry> {
        self.clips.get(&id)
    }

    /// Every box that clips or scrolls its overflow, in fragment order.
    pub fn scrollports(&self) -> impl Iterator<Item = (FragmentId, &ScrollportGeometry)> {
        self.clips.iter().map(|(id, scrollport)| (*id, scrollport))
    }
}

fn scrollable_content_size(
    viewport: PhysicalSize,
    root: FragmentId,
    fragments: &[Fragment],
) -> PhysicalSize {
    let mut width = finite_non_negative(viewport.width);
    let mut height = finite_non_negative(viewport.height);
    let mut seen = vec![false; fragments.len()];
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        let index = id.as_u32() as usize;
        let Some(visited) = seen.get_mut(index) else {
            continue;
        };
        if std::mem::replace(visited, true) {
            continue;
        }
        let fragment = &fragments[index];
        stack.extend(fragment.children.iter().copied());
        let rect = match &fragment.kind {
            FragmentKind::Box(geometry) => geometry.margin_rect(),
            FragmentKind::Text(_) => fragment.rect,
        };
        for right in [fragment.rect.right(), rect.right()] {
            if right.is_finite() {
                width = width.max(right.max(0.0));
            }
        }
        for bottom in [fragment.rect.bottom(), rect.bottom()] {
            if bottom.is_finite() {
                height = height.max(bottom.max(0.0));
            }
        }
    }
    PhysicalSize { width, height }
}

fn finite_non_negative(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}
