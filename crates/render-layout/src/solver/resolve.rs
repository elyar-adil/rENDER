//! Deterministic reference layout for block and inline formatting contexts.

use crate::fragment::Fragment;
use crate::fragment::FragmentId;
use crate::fragment::FragmentKind;
use crate::geometry::EdgeSizes;
use crate::geometry::PhysicalRect;
use crate::solver::AutoEdge;
use crate::solver::IntrinsicSizingRefusal;
use crate::solver::LayoutDiagnostic;
use crate::solver::LayoutDiagnosticCode;
use crate::solver::Solver;
use crate::tree::FormattingContextKind;
use crate::tree::FormattingNodeId;
use crate::tree::FormattingNodeKind;
use render_css::computed::ComputedStyle;
use render_css::properties::AutoLengthPercentage;
use render_css::properties::BorderStyle;
use render_css::properties::BorderWidth;
use render_css::properties::BoxSizing;
use render_css::properties::Clear;
use render_css::properties::Direction;
use render_css::properties::Display;
use render_css::properties::DisplayBox;
use render_css::properties::DisplayInside;
use render_css::properties::DisplayOutside;
use render_css::properties::Float;
use render_css::properties::Gap;
use render_css::properties::LengthPercentage;
use render_css::properties::LengthResolutionContext;
use render_css::properties::LengthUnit;
use render_css::properties::MaxSize;
use render_css::properties::NumericType;
use render_css::properties::Position;
use render_css::properties::Size;
use render_css::properties::TypedPropertyValue;
use render_dom::NodeId;

// These are the owner's and its DOM parent's typed display categories, not
// guessed formatting ancestry or raw display text. Anonymous boxes and
// missing/unsupported styles remain explicitly Unknown.
fn intrinsic_display_category(style: Option<&ComputedStyle>) -> &'static str {
    match style.and_then(|style| style.typed("display")) {
        Some(TypedPropertyValue::Display(Display::Normal {
            outside: DisplayOutside::Block,
            inside: DisplayInside::Flow,
            ..
        })) => "BlockFlow",
        Some(TypedPropertyValue::Display(Display::Normal {
            outside: DisplayOutside::Inline,
            inside: DisplayInside::Flow,
            ..
        })) => "InlineFlow",
        Some(TypedPropertyValue::Display(Display::Normal {
            inside: DisplayInside::FlowRoot,
            ..
        })) => "FlowRoot",
        Some(TypedPropertyValue::Display(Display::Normal {
            inside: DisplayInside::Flex,
            ..
        })) => "Flex",
        Some(TypedPropertyValue::Display(Display::Normal {
            inside: DisplayInside::Grid,
            ..
        })) => "Grid",
        Some(TypedPropertyValue::Display(Display::Normal {
            inside: DisplayInside::Table,
            ..
        })) => "Table",
        Some(TypedPropertyValue::Display(Display::Internal(_))) => "Internal",
        Some(TypedPropertyValue::Display(Display::Box(DisplayBox::None))) => "None",
        Some(TypedPropertyValue::Display(Display::Box(DisplayBox::Contents))) => "Contents",
        Some(TypedPropertyValue::Display(_)) => "Other",
        _ => "Unknown",
    }
}

pub(crate) fn position(style: Option<&ComputedStyle>) -> Position {
    render_css::positioning::position(style)
}

/// CSS Writing Modes 3 §2.1: the used `direction` of a box.
///
/// `direction` is inherited and its initial value is `ltr`, so a missing or
/// unparsed declaration is left-to-right. Every consumer that needs the start
/// edge of a horizontal flow goes through this one reading rather than each
/// looking for a different spelling of the keyword.
pub(super) fn is_rtl(style: Option<&ComputedStyle>) -> bool {
    matches!(
        style.and_then(|style| style.typed("direction")),
        Some(TypedPropertyValue::Direction(Direction::Rtl))
    )
}

/// `true` when the used value of `value` depends on the percentage basis and
/// therefore cannot resolve against an indefinite containing size.
pub(super) fn length_depends_on_percentage(value: &LengthPercentage) -> bool {
    match value {
        LengthPercentage::Percentage(_) => true,
        LengthPercentage::Calculation(calculation) => matches!(
            calculation.value_type,
            NumericType::Percentage | NumericType::LengthPercentage
        ),
        LengthPercentage::Zero | LengthPercentage::Length(_) => false,
    }
}

/// Moves one fragment's own rectangle, and the content rectangle or baseline it
/// owns, by `(dx, dy)`. Its children are left to the caller.
pub(super) fn translate_fragment(fragment: &mut Fragment, dx: f32, dy: f32) {
    fragment.rect.origin.x += dx;
    fragment.rect.origin.y += dy;
    match &mut fragment.kind {
        FragmentKind::Box(geometry) => {
            geometry.content_rect.origin.x += dx;
            geometry.content_rect.origin.y += dy;
        }
        FragmentKind::Text(text) => text.baseline += dy,
    }
}

#[allow(clippy::cast_precision_loss)]
pub(super) fn count_as_f32(count: usize) -> f32 {
    count as f32
}

impl Solver<'_> {
    pub(super) fn resolve_gap(
        &mut self,
        style: Option<&ComputedStyle>,
        property: &str,
        basis: f32,
        source: Option<NodeId>,
    ) -> f32 {
        match style.and_then(|style| style.typed(property)) {
            Some(TypedPropertyValue::Gap(Gap::LengthPercentage(value))) => {
                self.resolve_length(value, basis, source, property).max(0.0)
            }
            _ => 0.0,
        }
    }

    pub(super) fn fragment_outer_rect(&self, fragment: FragmentId) -> Option<PhysicalRect> {
        let fragment = self
            .fragments
            .get(usize::try_from(fragment.as_u32()).ok()?)?;
        match &fragment.kind {
            FragmentKind::Box(geometry) => Some(geometry.margin_rect()),
            FragmentKind::Text(_) => Some(fragment.rect),
        }
    }

    /// The used height of a box's content box, which is what its in-flow
    /// children are laid out in and what `vertical-align` aligns them within.
    pub(super) fn fragment_content_height(&self, fragment: FragmentId) -> Option<f32> {
        match &self
            .fragments
            .get(usize::try_from(fragment.as_u32()).ok()?)?
            .kind
        {
            FragmentKind::Box(geometry) => Some(geometry.content_rect.size.height),
            FragmentKind::Text(_) => None,
        }
    }

    pub(super) fn translate_fragment_subtree(&mut self, root: FragmentId, dx: f32, dy: f32) {
        // Preserve the original plain walk for pages with no fixed fragments.
        if self.fixed_relocations.is_empty() {
            let mut stack = vec![root];
            while let Some(id) = stack.pop() {
                let Some(fragment) = self.fragment_mut(id) else {
                    continue;
                };
                translate_fragment(fragment, dx, dy);
                stack.extend(fragment.children.iter().copied());
            }
            return;
        }
        self.translate_fragment_subtree_with_fixed(root, dx, dy, false);
    }

    /// Move a subtree during a layout correction (collapsed margin or static positioning).
    ///
    /// Absolute descendants whose containing block lies outside the subtree
    /// retain their previous margin-correction behavior. Fixed descendants
    /// are different: only their anchored axes follow the actual containing
    /// block, while an axis with both insets auto follows its static position.
    pub(super) fn translate_fragment_subtree_for_margin(
        &mut self,
        root: FragmentId,
        dx: f32,
        dy: f32,
    ) {
        self.translate_fragment_subtree_with_fixed(root, dx, dy, true);
    }

    /// Alignment, relative offsets, and late out-of-flow positioning may move
    /// a laid-out ancestor after its fixed descendants have resolved their
    /// insets. Move every normal descendant with its parent, but retain the
    /// anchored axes of a fixed descendant whose containing block did not
    /// move. A transformed fixed ancestor can itself move on just one axis;
    /// use the actual recorded containing fragment's displacement, rather
    /// than blindly applying the original root movement to nested boxes.
    fn translate_fragment_subtree_with_fixed(
        &mut self,
        root: FragmentId,
        dx: f32,
        dy: f32,
        freeze_external_absolute: bool,
    ) {
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        let root_source = if freeze_external_absolute {
            self.fragments
                .get(usize::try_from(root.as_u32()).unwrap_or(usize::MAX))
                .and_then(|fragment| fragment.source)
        } else {
            None
        };
        let mut moved_containing_blocks = std::collections::BTreeMap::new();
        let mut stack = vec![(root, dx, dy)];
        while let Some((id, inherited_x, inherited_y)) = stack.pop() {
            let Some(fragment) = self
                .fragments
                .get(usize::try_from(id.as_u32()).unwrap_or(usize::MAX))
            else {
                continue;
            };
            let (mut move_x, mut move_y) = (inherited_x, inherited_y);
            if freeze_external_absolute
                && id != root
                && let Some(source) = self.relocation_position_source(fragment)
                && position(self.styles.get(&source)) == Position::Absolute
                && !self.positioned_containing_block_within(root_source, Some(source))
            {
                if !render_css::pseudo::is_generated_style_source(source) {
                    // Preserve the established relocation behavior for ordinary
                    // DOM-backed absolute descendants in this correction.
                    continue;
                }
                // A generated absolute box has no DOM node, but it is
                // anchored to the same containing block as a real box.
                // With both insets auto an axis still follows its static
                // position, just as for fixed descendants below. Do not
                // suppress that axis when the containing block is external.
                let style = self.styles.get(&source);
                let anchored = |name| {
                    matches!(
                        style.and_then(|style| style.typed(name)),
                        Some(TypedPropertyValue::Inset(
                            AutoLengthPercentage::LengthPercentage(_)
                        ))
                    )
                };
                if anchored("left") || anchored("right") {
                    move_x = 0.0;
                }
                if anchored("top") || anchored("bottom") {
                    move_y = 0.0;
                }
                if move_x == 0.0 && move_y == 0.0 {
                    continue;
                }
            }
            if id != root
                && let Some(fixed) = self.fixed_relocations.get(&id)
            {
                let (anchored_x, anchored_y) = fixed
                    .containing
                    .and_then(|containing| moved_containing_blocks.get(&containing).copied())
                    .unwrap_or((0.0, 0.0));
                if !fixed.static_x {
                    move_x = anchored_x;
                }
                if !fixed.static_y {
                    move_y = anchored_y;
                }
            }
            if self.fixed_containing_fragments.contains(&id) {
                moved_containing_blocks.insert(id, (move_x, move_y));
            }
            if let Some(fragment) = self.fragment_mut(id) {
                translate_fragment(fragment, move_x, move_y);
                stack.extend(
                    fragment
                        .children
                        .iter()
                        .copied()
                        .map(|child| (child, move_x, move_y)),
                );
            }
        }
    }

    /// The positioning style key of a principal fragment. Generated block
    /// and atomic boxes carry a synthetic style ID but no DOM ID; anonymous
    /// wrappers and generated text must not be mistaken for another box.
    fn relocation_position_source(&self, fragment: &Fragment) -> Option<NodeId> {
        fragment.source.or_else(|| {
            if !matches!(fragment.kind, FragmentKind::Box(_)) {
                return None;
            }
            let node = self.formatting.get(fragment.formatting_node)?;
            if !matches!(
                node.kind,
                FormattingNodeKind::BlockContainer { .. } | FormattingNodeKind::AtomicInline { .. }
            ) {
                return None;
            }
            node.style_source
                .filter(|source| render_css::pseudo::is_generated_style_source(*source))
        })
    }

    /// Whether the containing block of `source` is `root` or a descendant of
    /// `root`. A fixed box with no containing-block-forming ancestor resolves
    /// against the viewport, which is never inside a shifted subtree.
    fn positioned_containing_block_within(
        &self,
        root: Option<NodeId>,
        source: Option<NodeId>,
    ) -> bool {
        let (Some(root), Some(source)) = (root, source) else {
            return true;
        };
        let fixed = position(self.styles.get(&source)) == Position::Fixed;
        let generated = render_css::pseudo::originating_element(source);
        // A generated ::before/::after is a child of the originating
        // element. That element itself may establish its containing block;
        // start there, not at the origin's parent.
        let mut current = generated.or_else(|| self.dom.parent(source));
        while let Some(node) = current {
            let style = self.styles.get(&node);
            if generated.is_some()
                && matches!(
                    style.and_then(|style| style.typed("display")),
                    Some(TypedPropertyValue::Display(Display::Box(
                        DisplayBox::Contents
                    )))
                )
            {
                current = self.dom.parent(node);
                continue;
            }
            let establishes = if fixed {
                super::block::establishes_fixed_positioning_containing_block(style)
            } else {
                matches!(
                    position(style),
                    Position::Relative | Position::Absolute | Position::Fixed | Position::Sticky
                ) || super::block::establishes_positioning_containing_block(style)
            };
            if establishes {
                let mut ancestor = Some(node);
                while let Some(candidate) = ancestor {
                    if candidate == root {
                        return true;
                    }
                    ancestor = self.dom.parent(candidate);
                }
                return false;
            }
            current = self.dom.parent(node);
        }
        false
    }

    /// Moves one fragment, and not its children, by `(dx, dy)`.
    pub(super) fn translate_fragment_own(&mut self, id: FragmentId, dx: f32, dy: f32) {
        if let Some(fragment) = self.fragment_mut(id) {
            translate_fragment(fragment, dx, dy);
        }
    }

    pub(super) fn stretch_fragment_outer_height(
        &mut self,
        fragment: FragmentId,
        outer_height: f32,
    ) {
        self.resize_fragment_outer_height(fragment, outer_height);
    }

    pub(super) fn resize_fragment_outer_height(&mut self, fragment: FragmentId, outer_height: f32) {
        let Some(fragment) = self.fragment_mut(fragment) else {
            return;
        };
        let FragmentKind::Box(geometry) = &mut fragment.kind else {
            return;
        };
        geometry.content_rect.size.height = (outer_height
            - geometry.margin.vertical()
            - geometry.border.vertical()
            - geometry.padding.vertical())
        .max(0.0);
        fragment.rect = geometry.border_rect();
    }

    pub(super) fn resolve_auto_edge(
        &mut self,
        style: Option<&ComputedStyle>,
        property: &str,
        basis: f32,
        node: Option<NodeId>,
    ) -> AutoEdge {
        match style.and_then(|style| style.typed(property)) {
            Some(TypedPropertyValue::Margin(AutoLengthPercentage::Auto)) => AutoEdge {
                value: 0.0,
                auto: true,
            },
            Some(TypedPropertyValue::Margin(AutoLengthPercentage::LengthPercentage(value))) => {
                AutoEdge {
                    value: self.resolve_length(value, basis, node, property),
                    auto: false,
                }
            }
            _ => AutoEdge::default(),
        }
    }

    pub(super) fn resolve_edge(
        &mut self,
        style: Option<&ComputedStyle>,
        property: &str,
        basis: f32,
        node: Option<NodeId>,
    ) -> f32 {
        let value = match style.and_then(|style| style.typed(property)) {
            Some(
                TypedPropertyValue::Margin(AutoLengthPercentage::LengthPercentage(value))
                | TypedPropertyValue::Inset(AutoLengthPercentage::LengthPercentage(value))
                | TypedPropertyValue::Padding(value),
            ) => Some(value),
            _ => None,
        };
        value.map_or(0.0, |value| {
            self.resolve_length(value, basis, node, property)
        })
    }

    /// The used border and padding of a box.
    ///
    /// The table algorithm can collapse them first: in the collapsed border
    /// model only the winning cell of a shared grid line keeps its border, and
    /// an `empty-cells: hide` cell keeps neither border nor padding (§17.6.2,
    /// §17.5.2.1). An override replaces the resolved value edge for edge, so a
    /// cell that only loses its left border still has its other three.
    pub(super) fn resolve_box_edges(
        &mut self,
        style: Option<&ComputedStyle>,
        basis: f32,
        source: Option<NodeId>,
    ) -> (EdgeSizes, EdgeSizes) {
        let collapsed = source
            .and_then(|source| self.collapsed_edges.get(&source).copied())
            .unwrap_or_default();
        let border = collapsed
            .border
            .unwrap_or_else(|| self.resolve_box_border(style, basis, source));
        let padding = collapsed
            .padding
            .unwrap_or_else(|| self.resolve_box_padding(style, basis, source));
        (border, padding)
    }

    fn resolve_box_border(
        &mut self,
        style: Option<&ComputedStyle>,
        basis: f32,
        source: Option<NodeId>,
    ) -> EdgeSizes {
        EdgeSizes {
            top: self.resolve_border(style, "border-top-width", basis, source),
            right: self.resolve_border(style, "border-right-width", basis, source),
            bottom: self.resolve_border(style, "border-bottom-width", basis, source),
            left: self.resolve_border(style, "border-left-width", basis, source),
        }
    }

    fn resolve_box_padding(
        &mut self,
        style: Option<&ComputedStyle>,
        basis: f32,
        source: Option<NodeId>,
    ) -> EdgeSizes {
        EdgeSizes {
            top: self
                .resolve_edge(style, "padding-top", basis, source)
                .max(0.0),
            right: self
                .resolve_edge(style, "padding-right", basis, source)
                .max(0.0),
            bottom: self
                .resolve_edge(style, "padding-bottom", basis, source)
                .max(0.0),
            left: self
                .resolve_edge(style, "padding-left", basis, source)
                .max(0.0),
        }
    }

    pub(super) fn resolve_inset(
        &mut self,
        style: Option<&ComputedStyle>,
        property: &str,
        basis: f32,
        node: Option<NodeId>,
    ) -> Option<f32> {
        match style.and_then(|style| style.typed(property)) {
            Some(TypedPropertyValue::Inset(AutoLengthPercentage::LengthPercentage(value))) => {
                Some(self.resolve_length(value, basis, node, property))
            }
            _ => None,
        }
    }

    pub(super) fn resolve_border(
        &mut self,
        style: Option<&ComputedStyle>,
        property: &str,
        basis: f32,
        node: Option<NodeId>,
    ) -> f32 {
        let style_property = match property {
            "border-top-width" => "border-top-style",
            "border-right-width" => "border-right-style",
            "border-bottom-width" => "border-bottom-style",
            "border-left-width" => "border-left-style",
            _ => unreachable!("only physical border-width longhands are resolved"),
        };
        if matches!(
            style.and_then(|style| style.typed(style_property)),
            Some(TypedPropertyValue::BorderStyle(
                BorderStyle::None | BorderStyle::Hidden
            )) | None
        ) {
            return 0.0;
        }
        let zoom = style.map_or(1.0, ComputedStyle::effective_zoom);
        let width = match style.and_then(|style| style.typed(property)) {
            Some(TypedPropertyValue::BorderWidth(BorderWidth::Thin)) => zoom,
            Some(TypedPropertyValue::BorderWidth(BorderWidth::Medium)) => 3.0 * zoom,
            Some(TypedPropertyValue::BorderWidth(BorderWidth::Thick)) => 5.0 * zoom,
            Some(TypedPropertyValue::BorderWidth(BorderWidth::Length(value))) => {
                self.resolve_length(value, basis, node, property).max(0.0)
            }
            _ => 0.0,
        };
        if zoom.to_bits() != 1.0_f32.to_bits() && width > 0.0 {
            width.floor().max(1.0)
        } else {
            width
        }
    }

    /// Resolve a sizing property against a possibly indefinite percentage
    /// basis. `basis == None` models a containing size that depends on
    /// content: percentage-dependent sizes compute to `auto` (content
    /// sizing) instead of resolving against a tentative used value
    /// (CSS 2 §10.5). Definite lengths still resolve. Width call sites
    /// always pass `Some` because a containing block width never depends
    /// on content.
    pub(super) fn resolve_size_against(
        &mut self,
        style: Option<&ComputedStyle>,
        property: &str,
        basis: Option<f32>,
        node: Option<NodeId>,
    ) -> Option<f32> {
        match style.and_then(|style| style.typed(property)) {
            Some(TypedPropertyValue::Size(Size::LengthPercentage(value))) => {
                if basis.is_none() && length_depends_on_percentage(value) {
                    return None;
                }
                Some(
                    self.resolve_length(value, basis.unwrap_or(0.0), node, property)
                        .max(0.0),
                )
            }
            Some(TypedPropertyValue::Size(
                size @ (Size::MinContent | Size::MaxContent | Size::FitContent(_) | Size::Stretch),
            )) => {
                if self.intrinsic_sizing_refusals.is_some() {
                    self.record_intrinsic_sizing_refusal(style, property, basis, node, size);
                }
                self.diagnostics.push(LayoutDiagnostic {
                    node,
                    code: LayoutDiagnosticCode::IntrinsicSizingNotImplemented,
                    message: format!("intrinsic sizing for '{property}' is not implemented"),
                });
                None
            }
            _ => None,
        }
    }

    fn record_intrinsic_sizing_refusal(
        &mut self,
        style: Option<&ComputedStyle>,
        property: &str,
        basis: Option<f32>,
        node: Option<NodeId>,
        size: &Size,
    ) {
        let parent_style = node
            .and_then(|node| self.dom.node(node))
            .and_then(render_dom::Node::parent)
            .and_then(|parent| self.styles.get(&parent));
        let property = match property {
            "width" => "Width",
            "height" => "Height",
            "min-width" => "MinWidth",
            "min-height" => "MinHeight",
            _ => "Other",
        };
        let keyword = match size {
            Size::MinContent => "MinContent",
            Size::MaxContent => "MaxContent",
            Size::FitContent(None) => "FitContentKeyword",
            Size::FitContent(Some(_)) => "FitContentFunction",
            Size::Stretch => "Stretch",
            _ => "Other",
        };
        let key = IntrinsicSizingRefusal {
            property,
            keyword,
            definite_basis: basis.is_some(),
            owner_display: intrinsic_display_category(style),
            parent_display: intrinsic_display_category(parent_style),
        };
        if let Some(counts) = &mut self.intrinsic_sizing_refusals {
            *counts.entry(key).or_default() += 1;
        }
    }

    /// Measure the content box, not this box's own specified width. A
    /// contribution lookup on the box itself would simply return that width
    /// and make an intrinsic minimum or maximum have no effect.
    pub(super) fn intrinsic_width_limit(
        &mut self,
        node: FormattingNodeId,
        style: Option<&ComputedStyle>,
        keyword: &Size,
    ) -> f32 {
        let source = self
            .formatting
            .get(node)
            .and_then(|entry| entry.style_source);
        if let Some(size) = self.contained_intrinsic_size(style, source, true) {
            return size + self.intrinsic_classic_width(node);
        }
        let minimum = matches!(keyword, Size::MinContent);
        let Some(entry) = self.formatting.get(node) else {
            return 0.0;
        };
        if let Some(natural) = self.replaced_size(entry.source, None, None) {
            return natural.width;
        }
        if self.is_table(node) {
            return self.table_intrinsic_widths(node, style, self.options.viewport.width, minimum);
        }
        if !matches!(
            entry.kind,
            FormattingNodeKind::BlockContainer {
                context: FormattingContextKind::Block
            } | FormattingNodeKind::AtomicInline {
                context: FormattingContextKind::Block
            }
        ) {
            return if minimum {
                self.atomic_inline_min_content_width(node)
            } else {
                self.atomic_inline_intrinsic_width(node)
            };
        }
        self.block_intrinsic_width(&entry.children.clone(), minimum, 0)
            + self.intrinsic_classic_width(node)
    }

    /// An in-flow block contributes its margin box to its parent's intrinsic
    /// size. Apply its constraints once, at that boundary, including through
    /// intermediate auto-width wrappers.
    pub(super) fn block_intrinsic_width(
        &mut self,
        children: &[FormattingNodeId],
        minimum: bool,
        depth: usize,
    ) -> f32 {
        let mut widest = 0.0_f32;
        let (mut left_run, mut right_run) = (0.0_f32, 0.0_f32);
        for &child in children {
            if self.is_out_of_flow(child) {
                continue;
            }
            let contribution = if let Some(entry) = self.formatting.get(child)
                && matches!(entry.kind, FormattingNodeKind::BlockContainer { .. })
            {
                // A block's definite width and its outer edges contribute
                // even when it is empty. Resolve percentage widths against
                // an indefinite basis to avoid a cyclic contribution.
                let source = entry.source;
                let style = entry.style_source.and_then(|id| self.styles.get(&id));
                let (border, padding) = self.resolve_box_edges(style, 0.0, source);
                let extras = border.horizontal() + padding.horizontal();
                let margins = self.resolve_edge(style, "margin-left", 0.0, source)
                    + self.resolve_edge(style, "margin-right", 0.0, source);
                let sizing = match style.and_then(|s| s.typed("box-sizing")) {
                    Some(TypedPropertyValue::BoxSizing(value)) => *value,
                    _ => BoxSizing::ContentBox,
                };
                let width = match self.resolve_node_width(child, style, None, source) {
                    Some(value) if sizing == BoxSizing::BorderBox => (value - extras).max(0.0),
                    Some(value) => value,
                    None if minimum => self.min_content_width_at(child, depth.saturating_add(1)),
                    None => self.max_content_width(child),
                };
                self.apply_min_max_width(style, width, None, source, extras, sizing, None)
                    + extras
                    + margins
            } else if minimum {
                self.min_content_width_at(child, depth.saturating_add(1))
            } else {
                self.max_content_width(child)
            };
            widest = widest.max(contribution);
            // At max-content width adjacent floats can occupy the same
            // horizontal band; at min-content they can wrap independently.
            // Keep physical sides separately so explicit clearance starts a
            // new run on the cleared side. Empty anonymous inline wrappers
            // (source whitespace) do not terminate a run.
            if !minimum {
                let side = self.float_side(child);
                if side == Float::None {
                    if contribution > f32::EPSILON {
                        left_run = 0.0;
                        right_run = 0.0;
                    }
                    continue;
                }
                let style = self
                    .formatting
                    .get(child)
                    .and_then(|entry| entry.style_source)
                    .and_then(|id| self.styles.get(&id));
                let clear = match style.and_then(|s| s.typed("clear")) {
                    Some(TypedPropertyValue::Clear(value)) => *value,
                    _ => Clear::None,
                };
                let rtl = is_rtl(style);
                if matches!(clear, Clear::Left | Clear::Both)
                    || (clear == Clear::InlineStart && !rtl)
                    || (clear == Clear::InlineEnd && rtl)
                {
                    left_run = 0.0;
                }
                if matches!(clear, Clear::Right | Clear::Both)
                    || (clear == Clear::InlineStart && rtl)
                    || (clear == Clear::InlineEnd && !rtl)
                {
                    right_run = 0.0;
                }
                if side == Float::Left {
                    left_run += contribution;
                } else {
                    right_run += contribution;
                }
                widest = widest.max(left_run + right_run);
            }
        }
        widest
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_min_max_width(
        &mut self,
        style: Option<&ComputedStyle>,
        width: f32,
        basis: Option<f32>,
        node: Option<NodeId>,
        non_content: f32,
        box_sizing: BoxSizing,
        formatting_node: Option<FormattingNodeId>,
    ) -> f32 {
        let to_content_width = |value: f32| match box_sizing {
            BoxSizing::ContentBox => value.max(0.0),
            BoxSizing::BorderBox => (value - non_content).max(0.0),
        };
        let min = match style.and_then(|style| style.typed("min-width")) {
            Some(TypedPropertyValue::Size(Size::LengthPercentage(value))) => to_content_width(
                self.resolve_length(value, basis.unwrap_or(0.0), node, "min-width"),
            ),
            Some(TypedPropertyValue::Size(keyword @ (Size::MinContent | Size::MaxContent))) => {
                formatting_node.map_or(0.0, |id| self.intrinsic_width_limit(id, style, keyword))
            }
            _ => 0.0,
        };
        let max = match style.and_then(|style| style.typed("max-width")) {
            // A cyclic percentage maximum is treated as none for intrinsic sizing.
            Some(TypedPropertyValue::MaxSize(MaxSize::Size(Size::LengthPercentage(value))))
                if basis.is_some() || !length_depends_on_percentage(value) =>
            {
                Some(to_content_width(self.resolve_length(
                    value,
                    basis.unwrap_or(0.0),
                    node,
                    "max-width",
                )))
            }
            Some(TypedPropertyValue::MaxSize(MaxSize::Size(
                keyword @ (Size::MinContent | Size::MaxContent),
            ))) => formatting_node.map(|id| self.intrinsic_width_limit(id, style, keyword)),
            _ => None,
        };
        // CSS Sizing: a conflicting minimum wins over the maximum. This
        // mirrors the height clamp below and applies in both sizing boxes.
        max.map_or(width.max(min), |max| width.min(max).max(min))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_min_max_height(
        &mut self,
        style: Option<&ComputedStyle>,
        height: f32,
        intrinsic_height: f32,
        basis: f32,
        basis_definite: bool,
        node: Option<NodeId>,
        non_content: f32,
        box_sizing: BoxSizing,
    ) -> f32 {
        let to_content_height = |value: f32| match box_sizing {
            BoxSizing::ContentBox => value.max(0.0),
            BoxSizing::BorderBox => (value - non_content).max(0.0),
        };
        // CSS 2 §10.7: against an indefinite containing height a percentage
        // min-height resolves to 0 and a percentage max-height to `none`,
        // never against a tentative used value.
        let min = match style.and_then(|style| style.typed("min-height")) {
            Some(TypedPropertyValue::Size(Size::LengthPercentage(value)))
                if basis_definite || !length_depends_on_percentage(value) =>
            {
                to_content_height(self.resolve_length(value, basis, node, "min-height"))
            }
            // CSS Sizing 3 §4.2. In unfragmented horizontal flow, both
            // intrinsic block sizes are the auto content height at the
            // resolved inline size. This already excludes border/padding.
            Some(TypedPropertyValue::Size(Size::MinContent | Size::MaxContent)) => intrinsic_height,
            _ => 0.0,
        };
        let max = match style.and_then(|style| style.typed("max-height")) {
            Some(TypedPropertyValue::MaxSize(MaxSize::Size(Size::LengthPercentage(value))))
                if basis_definite || !length_depends_on_percentage(value) =>
            {
                Some(to_content_height(self.resolve_length(
                    value,
                    basis,
                    node,
                    "max-height",
                )))
            }
            Some(TypedPropertyValue::MaxSize(MaxSize::Size(
                Size::MinContent | Size::MaxContent,
            ))) => Some(intrinsic_height),
            _ => None,
        };
        max.map_or(height.max(min), |max| height.min(max).max(min))
    }

    pub(super) fn resolve_length(
        &mut self,
        value: &LengthPercentage,
        basis: f32,
        node: Option<NodeId>,
        property: &str,
    ) -> f32 {
        // These common values need neither font metrics nor an ancestor
        // search for query containers. Percentages already use layout units.
        let zoom = || {
            node.and_then(|id| self.styles.get(&id))
                .map_or(1.0, ComputedStyle::effective_zoom)
        };
        let simple = match value {
            LengthPercentage::Zero => return 0.0,
            LengthPercentage::Percentage(p) => Some(*p * basis),
            LengthPercentage::Length(length) if length.unit == LengthUnit::Px => {
                Some(length.value * zoom())
            }
            _ => None,
        };
        if let Some(result) = simple.filter(|v| v.is_finite()) {
            return result;
        }
        let zoom = zoom();
        let text_style = node.map(|node| self.inline_text_style(Some(node)));
        let font_size =
            text_style.map_or(self.options.root_font_size, |style| style.style.font_size);
        let line_height = text_style.map_or(self.options.default_line_height, |style| {
            style.style.line_height
        });
        let zero_advance = match value {
            LengthPercentage::Length(length) if length.unit != LengthUnit::Ch => None,
            _ => text_style.map(|style| self.text_measurer.measure("0", style.style).advance),
        };
        let mut context = LengthResolutionContext {
            zoom,
            percentage_basis: Some(basis),
            font_size,
            root_font_size: self.options.root_font_size * zoom,
            zero_advance,
            line_height,
            root_line_height: self.options.default_line_height * zoom,
            viewport_width: self.options.viewport.width,
            viewport_height: self.options.viewport.height,
            ..LengthResolutionContext::default()
        };
        if let (Some(containers), Some(node)) = (self.containers, node) {
            containers.apply_container_sizes(self.dom, node, true, &mut context);
        }
        match value.resolve(&context) {
            Ok(value) => value,
            Err(error) => {
                self.diagnostics.push(LayoutDiagnostic {
                    node,
                    code: LayoutDiagnosticCode::UnresolvedUsedValue,
                    message: format!("could not resolve '{property}': {error}"),
                });
                0.0
            }
        }
    }
}
