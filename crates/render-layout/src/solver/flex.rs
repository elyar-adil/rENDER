//! Deterministic reference layout for block and inline formatting contexts.

use crate::fragment::FragmentId;
use crate::geometry::PhysicalRect;
use crate::solver::FlexItem;
use crate::solver::Solver;
use crate::solver::block::FlexHeight;
use crate::solver::inline::align_offset;
use crate::solver::inline::justify_offsets;
use crate::solver::resolve::count_as_f32;
use crate::solver::resolve::is_rtl;
use crate::solver::resolve::length_depends_on_percentage;
use crate::tree::FormattingContextKind;
use crate::tree::FormattingNodeId;
use crate::tree::FormattingNodeKind;
use render_css::computed::ComputedStyle;
use render_css::properties::AlignContent;
use render_css::properties::AlignItems;
use render_css::properties::AlignSelf;
use render_css::properties::AspectRatio;
use render_css::properties::AutoLengthPercentage;
use render_css::properties::BoxSizing;
use render_css::properties::FlexBasis;
use render_css::properties::FlexDirection;
use render_css::properties::FlexWrap;
use render_css::properties::JustifyContent;
use render_css::properties::MarginTrim;
use render_css::properties::MaxSize;
use render_css::properties::Overflow;
use render_css::properties::Size;
use render_css::properties::TypedPropertyValue;
use render_dom::NodeId;

fn requested_trim(style: Option<&ComputedStyle>) -> MarginTrim {
    match style.and_then(|s| s.typed("margin-trim")) {
        Some(TypedPropertyValue::MarginTrim(trim)) => *trim,
        _ => MarginTrim::default(),
    }
}

/// CSS Box 4: an item touches a main edge within its own line and
/// a cross edge only when its line touches that container edge.
fn trim_at_edges(
    mut trim: MarginTrim,
    horizontal: bool,
    reverse: bool,
    index: usize,
    count: usize,
) -> MarginTrim {
    let (start, end) = if horizontal {
        (MarginTrim::INLINE_START, MarginTrim::INLINE_END)
    } else {
        (MarginTrim::BLOCK_START, MarginTrim::BLOCK_END)
    };
    if index != 0 {
        trim.remove(if reverse { end } else { start });
    }
    if index + 1 != count {
        trim.remove(if reverse { start } else { end });
    }
    trim
}

/// Physical alignment of a flex container's static-position rectangle for an
/// out-of-flow child's margin box. It is not a positioning containing block.
#[derive(Clone, Copy)]
pub(super) struct FlexStaticAlignment {
    x: f32,
    y: f32,
}

/// The sizing box for a preferred ratio excludes margins on both axes.
/// `auto <ratio>` uses the content box even with border-box sizing.
#[derive(Clone, Copy)]
struct FlexRatio {
    ratio: f32,
    inline_edges: f32,
    block_edges: f32,
}

impl FlexRatio {
    fn transfer(self, cross_content: f32, horizontal: bool) -> f32 {
        let value = if horizontal {
            (cross_content + self.block_edges) * self.ratio - self.inline_edges
        } else {
            (cross_content + self.inline_edges) / self.ratio - self.block_edges
        };
        value.max(0.0)
    }
}

impl FlexStaticAlignment {
    pub(super) fn target_x(self, rect: PhysicalRect, width: f32) -> f32 {
        rect.origin.x + (rect.size.width - width) * self.x
    }

    pub(super) fn target_y(self, rect: PhysicalRect, height: f32) -> f32 {
        rect.origin.y + (rect.size.height - height) * self.y
    }
}

const fn physical_start(reverse: bool) -> f32 {
    if reverse { 1.0 } else { 0.0 }
}

// Narrow, side-effect-free proof for fixed empty flex-item contributions.
// Do not traverse the normal intrinsic solver: that would re-enter width
// resolution on the same owner and duplicate diagnostics.
fn fixed_nonnegative_px(value: &render_css::properties::LengthPercentage) -> Option<f32> {
    use render_css::properties::{LengthPercentage, LengthUnit};
    match value {
        LengthPercentage::Zero => Some(0.0),
        LengthPercentage::Length(length)
            if length.unit == LengthUnit::Px && length.value.is_finite() && length.value >= 0.0 =>
        {
            Some(length.value)
        }
        _ => None,
    }
}

fn fixed_flex_edge(style: &ComputedStyle, property: &str) -> Option<f32> {
    use render_css::properties::{BorderStyle, BorderWidth};
    match style.typed(property) {
        Some(TypedPropertyValue::Margin(AutoLengthPercentage::Auto)) | None => Some(0.0),
        Some(
            TypedPropertyValue::Margin(AutoLengthPercentage::LengthPercentage(value))
            | TypedPropertyValue::Padding(value),
        ) => fixed_nonnegative_px(value),
        Some(TypedPropertyValue::BorderWidth(width)) => {
            let style_property = if property == "border-left-width" {
                "border-left-style"
            } else {
                "border-right-style"
            };
            if matches!(
                style.typed(style_property),
                None | Some(TypedPropertyValue::BorderStyle(
                    BorderStyle::None | BorderStyle::Hidden
                ))
            ) {
                return Some(0.0);
            }
            match width {
                BorderWidth::Thin => Some(1.0),
                BorderWidth::Medium => Some(3.0),
                BorderWidth::Thick => Some(5.0),
                BorderWidth::Length(value) => fixed_nonnegative_px(value),
            }
        }
        _ => None,
    }
}

fn fixed_flex_min_max(style: &ComputedStyle) -> Option<(f32, f32)> {
    let min = match style.typed("min-width") {
        None | Some(TypedPropertyValue::Size(Size::Auto)) => 0.0,
        Some(TypedPropertyValue::Size(Size::LengthPercentage(value))) => {
            fixed_nonnegative_px(value)?
        }
        _ => return None,
    };
    let max = match style.typed("max-width") {
        None | Some(TypedPropertyValue::MaxSize(MaxSize::None)) => f32::INFINITY,
        Some(TypedPropertyValue::MaxSize(MaxSize::Size(Size::LengthPercentage(value)))) => {
            fixed_nonnegative_px(value)?
        }
        _ => return None,
    };
    Some((min, max.max(min)))
}

fn fixed_flex_horizontal_extras(style: &ComputedStyle) -> Option<(f32, f32)> {
    let non_margin = fixed_flex_edge(style, "padding-left")?
        + fixed_flex_edge(style, "padding-right")?
        + fixed_flex_edge(style, "border-left-width")?
        + fixed_flex_edge(style, "border-right-width")?;
    let margin = fixed_flex_edge(style, "margin-left")? + fixed_flex_edge(style, "margin-right")?;
    (non_margin.is_finite() && margin.is_finite()).then_some((non_margin, margin))
}

fn plain_fixed_flex_style(style: &ComputedStyle) -> bool {
    use render_css::properties::{Float, Position};
    // The shortcut reads raw px values, so zoomed boxes need normal resolution.
    style.effective_zoom().to_bits() == 1.0_f32.to_bits()
        && crate::solver::resolve::position(Some(style)) == Position::Static
        && !is_rtl(Some(style))
        && style
            .get("writing-mode")
            .is_none_or(|value| value.css_text() == "horizontal-tb")
        && [
            "inline-size",
            "min-inline-size",
            "max-inline-size",
            "block-size",
            "min-block-size",
            "max-block-size",
        ]
        .into_iter()
        .all(|name| !style.specified(name))
        && matches!(
            style.typed("float"),
            None | Some(TypedPropertyValue::Float(Float::None))
        )
        && matches!(
            style.typed("aspect-ratio"),
            None | Some(TypedPropertyValue::AspectRatio(AspectRatio::Auto))
        )
        && !crate::solver::block::has_size_containment(Some(style))
        && !crate::solver::block::has_inline_size_containment(Some(style))
}

fn fixed_flex_container(style: &ComputedStyle) -> bool {
    use render_css::properties::{Display, DisplayInside};
    plain_fixed_flex_style(style)
        && style.legacy_line_clamp().is_none()
        && matches!(
            style.typed("display"),
            Some(TypedPropertyValue::Display(Display::Normal {
                inside: DisplayInside::Flex,
                ..
            }))
        )
}

fn fixed_nowrap_flex(style: &ComputedStyle) -> bool {
    fixed_flex_container(style)
        && matches!(
            style.typed("flex-wrap"),
            None | Some(TypedPropertyValue::FlexWrap(FlexWrap::NoWrap))
        )
}

fn fixed_row_flex(style: &ComputedStyle) -> bool {
    matches!(
        style.typed("flex-direction"),
        None | Some(TypedPropertyValue::FlexDirection(FlexDirection::Row))
    )
}

fn fixed_visible_overflow(style: &ComputedStyle) -> bool {
    use render_css::properties::Overflow;
    ["overflow-x", "overflow-y"].into_iter().all(|property| {
        matches!(
            style.typed(property),
            None | Some(TypedPropertyValue::Overflow(Overflow::Visible))
        )
    })
}

fn plain_html_structural(node: &render_dom::Node) -> bool {
    // Plain structural elements only; never substitute this proof for a
    // replaced element, widget or generated content.
    matches!(node.kind(), render_dom::NodeKind::Element(element)
        if element.namespace == render_dom::Namespace::Html
            && matches!(element.local_name.as_str(), "div" | "span" | "section" | "article" | "main" | "header" | "footer" | "nav"))
}

fn plain_html_leaf(node: &render_dom::Node) -> bool {
    plain_html_structural(node) && node.children().is_empty()
}

fn fixed_flex_leaf_outer(style: &ComputedStyle) -> Option<f32> {
    use render_css::properties::{Display, DisplayInside};
    if !plain_fixed_flex_style(style)
        || !matches!(
            style.typed("display"),
            Some(TypedPropertyValue::Display(Display::Normal {
                inside: DisplayInside::Flow | DisplayInside::FlowRoot,
                list_item: false,
                ..
            }))
        )
        || !Solver::flex_basis_is_auto(Some(style))
    {
        return None;
    }
    let Some(TypedPropertyValue::Size(Size::LengthPercentage(value))) = style.typed("width") else {
        return None;
    };
    let preferred = fixed_nonnegative_px(value)?;
    let (min, max) = fixed_flex_min_max(style)?;
    let (non_margin, margin) = fixed_flex_horizontal_extras(style)?;
    let preferred = preferred.clamp(min, max);
    let outer = if matches!(
        style.typed("box-sizing"),
        Some(TypedPropertyValue::BoxSizing(BoxSizing::BorderBox))
    ) {
        preferred.max(non_margin)
    } else {
        preferred + non_margin
    } + margin;
    outer.is_finite().then_some(outer)
}

impl Solver<'_> {
    /// Resolve the supported fixed-leaf nested-flex subset of width:max-content.
    /// The proof returns the size in the same box convention as the normal
    /// width resolver; caller constraints and flex distribution stay intact.
    pub(super) fn resolve_node_width(
        &mut self,
        node: FormattingNodeId,
        style: Option<&ComputedStyle>,
        basis: Option<f32>,
        source: Option<NodeId>,
    ) -> Option<f32> {
        if let Some(style) = style
            && matches!(
                style.typed("width"),
                Some(TypedPropertyValue::Size(Size::MaxContent))
            )
            && let Some(width) = self.fixed_nested_flex_intrinsic_width(node, style, source, false)
        {
            return Some(width);
        }
        self.resolve_size_against(style, "width", basis, source)
    }

    fn fixed_nested_flex_intrinsic_width(
        &self,
        node: FormattingNodeId,
        style: &ComputedStyle,
        source: Option<NodeId>,
        minimum: bool,
    ) -> Option<f32> {
        let source = source?;
        let entry = self.formatting.get(node)?;
        let wrapped_row = fixed_flex_container(style)
            && fixed_row_flex(style)
            && fixed_visible_overflow(style)
            && matches!(
                style.typed("flex-wrap"),
                Some(TypedPropertyValue::FlexWrap(FlexWrap::Wrap))
            );
        if (minimum || !fixed_nowrap_flex(style)) && !wrapped_row {
            return None;
        }
        if entry.source != Some(source)
            || entry.style_source != Some(source)
            || !matches!(
                entry.kind,
                FormattingNodeKind::BlockContainer {
                    context: FormattingContextKind::Flex
                } | FormattingNodeKind::AtomicInline {
                    context: FormattingContextKind::Flex
                }
            )
            || !Self::flex_basis_is_auto(Some(style))
            || entry.children.is_empty()
            || entry.children.len() > 64
        {
            return None;
        }
        let (min, max) = fixed_flex_min_max(style)?;
        let (non_margin, _) = fixed_flex_horizontal_extras(style)?;
        self.fixed_nested_flex_parent(source, wrapped_row)?;
        let row = !matches!(
            style.typed("flex-direction"),
            Some(TypedPropertyValue::FlexDirection(
                FlexDirection::Column | FlexDirection::ColumnReverse
            ))
        );
        let gap = |property| match style.typed(property) {
            None | Some(TypedPropertyValue::Gap(render_css::properties::Gap::Normal)) => Some(0.0),
            Some(TypedPropertyValue::Gap(render_css::properties::Gap::LengthPercentage(value))) => {
                fixed_nonnegative_px(value)
            }
            _ => None,
        };
        let horizontal_gap = gap("column-gap")?;
        gap("row-gap")?;
        let border_box = matches!(
            style.typed("box-sizing"),
            Some(TypedPropertyValue::BoxSizing(BoxSizing::BorderBox))
        );
        let constraints_extra = if border_box { non_margin } else { 0.0 };
        let max_content_box = (max - constraints_extra).max(0.0);
        let mut width = 0.0_f32;
        for child in &entry.children {
            let contribution = self.fixed_nested_flex_child_outer(*child, source, wrapped_row)?;
            // The fixed-line subset does not yet prove flexing a child whose
            // outer contribution exceeds the owner's effective maximum width.
            // Keep both intrinsic queries on the diagnosed fallback in that case.
            if wrapped_row && contribution > max_content_box {
                return None;
            }
            // A multi-line row's min-content main size is its largest
            // fixed child contribution, not its unlimited-line preferred size.
            width = if row && !minimum {
                width + contribution
            } else {
                width.max(contribution)
            };
        }
        if row && !minimum {
            width += horizontal_gap * count_as_f32(entry.children.len().saturating_sub(1));
        }
        if minimum {
            // Intrinsic callers consume a content-box size; outer extras are
            // added once by flex_main_outer_bounds. Width:min/max constraints
            // use the author's box-sizing convention.
            width = width.clamp((min - constraints_extra).max(0.0), max_content_box);
        } else if border_box {
            width += non_margin;
        }
        width.is_finite().then_some(width)
    }

    fn fixed_nested_flex_parent(&self, source: NodeId, wrapped_row: bool) -> Option<()> {
        let owner = self.dom.node(source)?;
        let parent_source = owner.parent()?;
        let parent = self.dom.node(parent_source)?;
        let parent_style = self.styles.get(&parent_source)?;
        if !plain_html_structural(owner)
            || !plain_html_structural(parent)
            || !fixed_nowrap_flex(parent_style)
        {
            return None;
        }
        if wrapped_row {
            let Some(TypedPropertyValue::Size(Size::LengthPercentage(parent_width))) =
                parent_style.typed("width")
            else {
                return None;
            };
            fixed_nonnegative_px(parent_width)?;
            if !fixed_row_flex(parent_style) {
                return None;
            }
        }
        let mut ancestor = Some(parent_source);
        for _ in 0..64 {
            let Some(current) = ancestor else { break };
            if self.styles.get(&current).is_some_and(|ancestor_style| {
                ancestor_style
                    .get("writing-mode")
                    .is_some_and(|value| value.css_text() != "horizontal-tb")
            }) {
                return None;
            }
            ancestor = self.dom.parent(current);
        }
        if ancestor.is_some() {
            return None;
        }
        Some(())
    }

    fn fixed_nested_flex_child_outer(
        &self,
        child: FormattingNodeId,
        source: NodeId,
        wrapped_row: bool,
    ) -> Option<f32> {
        let child = self.formatting.get(child)?;
        let child_source = child.source?;
        if child.style_source != Some(child_source)
            || !child.children.is_empty()
            || !matches!(
                child.kind,
                FormattingNodeKind::BlockContainer {
                    context: FormattingContextKind::Block
                } | FormattingNodeKind::AtomicInline {
                    context: FormattingContextKind::Block
                }
            )
        {
            return None;
        }
        let dom_child = self.dom.node(child_source)?;
        if dom_child.parent() != Some(source) || !plain_html_leaf(dom_child) {
            return None;
        }
        let child_style = self.styles.get(&child_source)?;
        if wrapped_row
            && (!matches!(
                child_style.typed("flex-grow"),
                None | Some(TypedPropertyValue::FlexGrow(0.0))
            ) || !matches!(
                child_style.typed("flex-shrink"),
                None | Some(TypedPropertyValue::FlexShrink(1.0))
            ))
        {
            return None;
        }
        fixed_flex_leaf_outer(child_style)
    }

    /// Flexbox §4.1: an absolutely positioned child has its main-axis static
    /// position as if it were the sole flex item, with auto margins zero;
    /// cross-axis alignment uses the full container content box and align-self.
    /// Start/end follow logical edges, flex-start/end follow the flex axes.
    pub(super) fn flex_static_alignment(
        &self,
        child: FormattingNodeId,
        style: Option<&ComputedStyle>,
    ) -> FlexStaticAlignment {
        let direction = match style.and_then(|style| style.typed("flex-direction")) {
            Some(TypedPropertyValue::FlexDirection(value)) => *value,
            _ => FlexDirection::Row,
        };
        let rtl = is_rtl(style);
        let horizontal = matches!(direction, FlexDirection::Row | FlexDirection::RowReverse);
        let main_reverse = matches!(
            direction,
            FlexDirection::RowReverse | FlexDirection::ColumnReverse
        );
        let wrap_reverse = matches!(
            style.and_then(|style| style.typed("flex-wrap")),
            Some(TypedPropertyValue::FlexWrap(FlexWrap::WrapReverse))
        );
        let logical_main = horizontal && rtl;
        let logical_cross = !horizontal && rtl;
        let main_start = physical_start(logical_main != main_reverse);
        let cross_start = physical_start(logical_cross != wrap_reverse);
        let justify = match style.and_then(|style| style.typed("justify-content")) {
            Some(TypedPropertyValue::JustifyContent(value)) => *value,
            _ => JustifyContent::Normal,
        };
        let main = match justify {
            JustifyContent::Start => physical_start(logical_main),
            JustifyContent::End => physical_start(!logical_main),
            JustifyContent::FlexEnd => 1.0 - main_start,
            JustifyContent::Center | JustifyContent::SpaceAround | JustifyContent::SpaceEvenly => {
                0.5
            }
            JustifyContent::Normal
            | JustifyContent::Stretch
            | JustifyContent::FlexStart
            | JustifyContent::SpaceBetween => main_start,
        };
        let align_items = match style.and_then(|style| style.typed("align-items")) {
            Some(TypedPropertyValue::AlignItems(value)) => *value,
            _ => AlignItems::Stretch,
        };
        let cross = match self.flex_item_align(child, align_items) {
            AlignItems::Start => physical_start(logical_cross),
            AlignItems::End => physical_start(!logical_cross),
            AlignItems::FlexEnd => 1.0 - cross_start,
            AlignItems::Center => 0.5,
            AlignItems::Normal | AlignItems::Stretch | AlignItems::FlexStart => cross_start,
        };
        if horizontal {
            FlexStaticAlignment { x: main, y: cross }
        } else {
            FlexStaticAlignment { x: cross, y: main }
        }
    }

    /// CSS Grid §9.1 and CSS Position §3.5.2: a grid child's static-position
    /// rectangle is the grid container's content box when its area is not
    /// explicitly positioned. Resolve the block self-alignment on that box,
    /// not the viewport used for definite absolute insets.
    pub(super) fn grid_static_block_alignment(
        &self,
        child: FormattingNodeId,
        style: Option<&ComputedStyle>,
    ) -> Option<FlexStaticAlignment> {
        let inherited = match style.and_then(|s| s.typed("align-items")) {
            Some(TypedPropertyValue::AlignItems(align)) => *align,
            _ => AlignItems::Normal,
        };
        let y = match self.grid_item_block_align(child, inherited) {
            AlignItems::Center => 0.5,
            AlignItems::End | AlignItems::FlexEnd => 1.0,
            _ => return None,
        };
        Some(FlexStaticAlignment {
            x: physical_start(is_rtl(style)),
            y,
        })
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub(super) fn layout_flex_children(
        &mut self,
        children: &[FormattingNodeId],
        containing: PhysicalRect,
        positioning_containing: PhysicalRect,
        positioning_containing_rtl: bool,
        specified_height: Option<f32>,
        minimum_height: f32,
        depth: usize,
        container_style: Option<&ComputedStyle>,
        container_source: Option<NodeId>,
    ) -> (Vec<FragmentId>, f32) {
        let wrapping = match container_style.and_then(|style| style.typed("flex-wrap")) {
            Some(TypedPropertyValue::FlexWrap(value)) => *value,
            _ => FlexWrap::NoWrap,
        };
        let direction = match container_style.and_then(|style| style.typed("flex-direction")) {
            Some(TypedPropertyValue::FlexDirection(value)) => *value,
            _ => FlexDirection::Row,
        };
        if wrapping != FlexWrap::NoWrap
            && matches!(direction, FlexDirection::Row | FlexDirection::RowReverse)
            && !children.is_empty()
        {
            return self.layout_wrapped_flex_rows(
                children,
                containing,
                positioning_containing,
                positioning_containing_rtl,
                specified_height,
                minimum_height,
                depth,
                container_style,
                container_source,
                wrapping == FlexWrap::WrapReverse,
            );
        }
        if wrapping != FlexWrap::NoWrap
            && matches!(
                direction,
                FlexDirection::Column | FlexDirection::ColumnReverse
            )
            && let Some(height) = specified_height
            && !children.is_empty()
        {
            return self.layout_wrapped_flex_columns(
                children,
                containing,
                positioning_containing,
                positioning_containing_rtl,
                height,
                depth,
                container_style,
                container_source,
                wrapping == FlexWrap::WrapReverse,
            );
        }
        self.layout_flex_line(
            children,
            containing,
            positioning_containing,
            positioning_containing_rtl,
            specified_height,
            minimum_height,
            depth,
            container_style,
            container_source,
            requested_trim(container_style),
        )
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn layout_wrapped_flex_rows(
        &mut self,
        children: &[FormattingNodeId],
        containing: PhysicalRect,
        positioning_containing: PhysicalRect,
        positioning_containing_rtl: bool,
        specified_height: Option<f32>,
        minimum_height: f32,
        depth: usize,
        container_style: Option<&ComputedStyle>,
        container_source: Option<NodeId>,
        wrap_reverse: bool,
    ) -> (Vec<FragmentId>, f32) {
        let column_gap = self.resolve_gap(
            container_style,
            "column-gap",
            containing.size.width,
            container_source,
        );
        let row_gap = self.resolve_gap(
            container_style,
            "row-gap",
            specified_height.unwrap_or(0.0),
            container_source,
        );
        let mut ordered = children.to_vec();
        ordered.sort_by_key(|id| {
            let style = self
                .formatting
                .get(*id)
                .and_then(|node| node.style_source)
                .and_then(|source| self.styles.get(&source));
            match style.and_then(|style| style.typed("order")) {
                Some(TypedPropertyValue::Order(value)) => *value,
                _ => 0,
            }
        });
        let mut lines: Vec<Vec<FormattingNodeId>> = vec![Vec::new()];
        let mut line_width = 0.0;
        let trim = requested_trim(container_style);
        let reverse = matches!(
            container_style.and_then(|s| s.typed("flex-direction")),
            Some(TypedPropertyValue::FlexDirection(FlexDirection::RowReverse))
        );
        for node in ordered {
            let source = self.formatting.get(node).and_then(|node| node.source);
            let style = self
                .formatting
                .get(node)
                .and_then(|node| node.style_source)
                .and_then(|source| self.styles.get(&source));
            let basis = self.flex_basis(node, style, true, containing.size.width, true, source);
            let extras = self.flex_outer_extras(style, true, containing.size.width, source);
            let (minimum, maximum, _) = self.flex_main_outer_bounds(
                node,
                style,
                true,
                containing.size.width,
                true,
                containing.size.width,
                source,
                extras,
                None,
            );
            // CSS Flexbox §9.3: collect items into lines using their outer
            // hypothetical main sizes, not the unclamped flex bases.
            let outer = (basis + extras).clamp(minimum, maximum);
            // A candidate may trim its end edge for the fit test. Once
            // another item follows it that end margin becomes interior.
            let (start, end) = self.flex_wrap_trim(
                style,
                source,
                containing.size.width,
                trim,
                true,
                reverse,
                is_rtl(container_style),
            );
            let next_width = if lines.last().is_some_and(Vec::is_empty) {
                outer - start
            } else {
                line_width + column_gap + outer
            };
            if next_width - end > containing.size.width
                && lines.last().is_some_and(|line| !line.is_empty())
            {
                lines.push(Vec::new());
                line_width = outer - start;
            } else {
                line_width = next_width;
            }
            lines.last_mut().expect("at least one flex line").push(node);
        }

        let mut laid_out = Vec::with_capacity(lines.len());
        for (index, line) in lines.iter().enumerate() {
            // A line is sized against the full inline size. The cross size is
            // initially intrinsic; after all lines have been measured a
            // definite container can distribute extra cross space to them.
            let (fragments, height) = self.layout_flex_line(
                line,
                containing,
                positioning_containing,
                positioning_containing_rtl,
                None,
                0.0,
                depth,
                container_style,
                container_source,
                trim_at_edges(trim, false, wrap_reverse, index, lines.len()),
            );
            laid_out.push((fragments, height));
        }
        let natural_height = laid_out.iter().map(|(_, height)| height).sum::<f32>()
            + row_gap * count_as_f32(laid_out.len().saturating_sub(1));
        let used_height = specified_height
            .unwrap_or(natural_height.max(minimum_height))
            .max(natural_height);
        let free_cross = (used_height - natural_height).max(0.0);
        let align_content = match container_style.and_then(|style| style.typed("align-content")) {
            Some(TypedPropertyValue::AlignContent(value)) => *value,
            _ => AlignContent::Normal,
        };
        let line_count = laid_out.len();
        let (extra_per_line, line_offset, extra_gap) =
            Self::flex_line_distribution(align_content, line_count, free_cross);
        let align = match container_style.and_then(|style| style.typed("align-items")) {
            Some(TypedPropertyValue::AlignItems(AlignItems::Normal)) => AlignItems::Stretch,
            Some(TypedPropertyValue::AlignItems(value)) => *value,
            _ => AlignItems::Stretch,
        };
        let mut cursor = line_offset;
        let mut fragments = Vec::new();
        for (line_fragments, natural_line_height) in laid_out {
            let line_height = natural_line_height + extra_per_line;
            let line_y = if wrap_reverse {
                used_height - cursor - line_height
            } else {
                cursor
            };
            for fragment in line_fragments {
                let node = self
                    .fragments
                    .get(fragment.as_u32() as usize)
                    .map(|fragment| fragment.formatting_node);
                let item_align = node.map_or(align, |node| self.flex_item_align(node, align));
                let auto_height = node.is_some_and(|node| self.flex_cross_is_auto(node, "height"));
                let original_height = self
                    .fragment_outer_rect(fragment)
                    .map_or(0.0, |rect| rect.size.height);
                let cross_shift = if item_align == AlignItems::Stretch && auto_height {
                    self.stretch_fragment_outer_height(fragment, line_height);
                    0.0
                } else {
                    align_offset(item_align, line_height, original_height)
                        - align_offset(item_align, natural_line_height, original_height)
                };
                self.translate_fragment_subtree(fragment, 0.0, line_y + cross_shift);
                fragments.push(fragment);
            }
            cursor += line_height + row_gap + extra_gap;
        }
        (fragments, used_height)
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn layout_wrapped_flex_columns(
        &mut self,
        children: &[FormattingNodeId],
        containing: PhysicalRect,
        positioning_containing: PhysicalRect,
        positioning_containing_rtl: bool,
        specified_height: f32,
        depth: usize,
        container_style: Option<&ComputedStyle>,
        container_source: Option<NodeId>,
        wrap_reverse: bool,
    ) -> (Vec<FragmentId>, f32) {
        let row_gap = self.resolve_gap(
            container_style,
            "row-gap",
            specified_height,
            container_source,
        );
        let column_gap = self.resolve_gap(
            container_style,
            "column-gap",
            containing.size.width,
            container_source,
        );
        let mut ordered = children.to_vec();
        ordered.sort_by_key(|id| {
            let style = self
                .formatting
                .get(*id)
                .and_then(|node| node.style_source)
                .and_then(|source| self.styles.get(&source));
            match style.and_then(|style| style.typed("order")) {
                Some(TypedPropertyValue::Order(value)) => *value,
                _ => 0,
            }
        });
        let mut columns: Vec<Vec<FormattingNodeId>> = vec![Vec::new()];
        let mut column_widths = vec![0.0_f32];
        let mut column_height = 0.0;
        let trim = requested_trim(container_style);
        let reverse = matches!(
            container_style.and_then(|s| s.typed("flex-direction")),
            Some(TypedPropertyValue::FlexDirection(
                FlexDirection::ColumnReverse
            ))
        );
        for node in ordered {
            let source = self.formatting.get(node).and_then(|node| node.source);
            let style = self
                .formatting
                .get(node)
                .and_then(|node| node.style_source)
                .and_then(|source| self.styles.get(&source));
            let basis = self.flex_basis(node, style, false, specified_height, true, source);
            let vertical_extras =
                self.flex_outer_extras(style, false, containing.size.width, source);
            let (minimum, maximum, _) = self.flex_main_outer_bounds(
                node,
                style,
                false,
                specified_height,
                true,
                containing.size.width,
                source,
                vertical_extras,
                None,
            );
            let outer_height = (basis + vertical_extras).clamp(minimum, maximum);
            let (start, end) = self.flex_wrap_trim(
                style,
                source,
                containing.size.width,
                trim,
                false,
                reverse,
                false,
            );
            let next_height = if columns.last().is_some_and(Vec::is_empty) {
                outer_height - start
            } else {
                column_height + row_gap + outer_height
            };
            if next_height - end > specified_height
                && columns.last().is_some_and(|column| !column.is_empty())
            {
                columns.push(Vec::new());
                column_widths.push(0.0);
                column_height = outer_height - start;
            } else {
                column_height = next_height;
            }
            let width = self.intrinsic_flex_size(node, true, containing.size.width, 0)
                + self.flex_outer_extras(style, true, containing.size.width, source);
            let last_width = column_widths.last_mut().expect("at least one flex column");
            *last_width = last_width.max(width);
            columns
                .last_mut()
                .expect("at least one flex column")
                .push(node);
        }

        // Cross-axis edge adjacency becomes known only after the last
        // column has been collected.
        if trim.contains(MarginTrim::INLINE_START) || trim.contains(MarginTrim::INLINE_END) {
            for (index, column) in columns.iter().enumerate() {
                let edges = trim_at_edges(trim, true, wrap_reverse, index, columns.len());
                if edges.contains(MarginTrim::INLINE_START)
                    || edges.contains(MarginTrim::INLINE_END)
                {
                    let mut widest = 0.0_f32;
                    for &node in column {
                        let entry = self.formatting.get(node);
                        let source = entry.and_then(|n| n.source);
                        let style = entry
                            .and_then(|n| n.style_source)
                            .and_then(|id| self.styles.get(&id));
                        let (start, end) = self.flex_wrap_trim(
                            style,
                            source,
                            containing.size.width,
                            edges,
                            true,
                            false,
                            is_rtl(container_style),
                        );
                        let width = self.intrinsic_flex_size(node, true, containing.size.width, 0)
                            + self.flex_outer_extras(style, true, containing.size.width, source);
                        widest = widest.max(width - start - end);
                    }
                    column_widths[index] = widest;
                }
            }
        }
        let total_width = column_widths.iter().sum::<f32>()
            + column_gap * count_as_f32(columns.len().saturating_sub(1));
        let free_cross = (containing.size.width - total_width).max(0.0);
        let align_content = match container_style.and_then(|style| style.typed("align-content")) {
            Some(TypedPropertyValue::AlignContent(value)) => *value,
            _ => AlignContent::Normal,
        };
        let (extra_per_column, offset, extra_gap) =
            Self::flex_line_distribution(align_content, columns.len(), free_cross);
        let used_width = containing.size.width.max(total_width);
        let container_rtl = is_rtl(container_style);
        // A wrapped column's cross axis is the inline axis. Cross-start is the
        // right edge under RTL, and `wrap-reverse` reverses it again.
        let cross_reverse = wrap_reverse != container_rtl;
        let mut cursor = offset;
        let mut fragments = Vec::new();
        let count = columns.len();
        for (index, (column, natural_width)) in columns.into_iter().zip(column_widths).enumerate() {
            let width = natural_width + extra_per_column;
            let x = if cross_reverse {
                containing.origin.x + used_width - cursor - width
            } else {
                containing.origin.x + cursor
            };
            let (column_fragments, _) = self.layout_flex_line(
                &column,
                PhysicalRect::new(x, containing.origin.y, width, specified_height),
                positioning_containing,
                positioning_containing_rtl,
                Some(specified_height),
                0.0,
                depth,
                container_style,
                container_source,
                trim_at_edges(trim, true, wrap_reverse, index, count),
            );
            fragments.extend(column_fragments);
            cursor += width + column_gap + extra_gap;
        }
        (fragments, specified_height)
    }

    fn flex_line_distribution(align: AlignContent, count: usize, free: f32) -> (f32, f32, f32) {
        if count == 1 || matches!(align, AlignContent::Normal | AlignContent::Stretch) {
            return (free / count_as_f32(count), 0.0, 0.0);
        }
        match align {
            AlignContent::FlexEnd | AlignContent::End => (0.0, free, 0.0),
            AlignContent::Center => (0.0, free / 2.0, 0.0),
            AlignContent::SpaceBetween => (0.0, 0.0, free / count_as_f32(count - 1)),
            AlignContent::SpaceAround => {
                let gap = free / count_as_f32(count);
                (0.0, gap / 2.0, gap)
            }
            AlignContent::SpaceEvenly => {
                let gap = free / count_as_f32(count + 1);
                (0.0, gap, gap)
            }
            _ => (0.0, 0.0, 0.0),
        }
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn layout_flex_line(
        &mut self,
        children: &[FormattingNodeId],
        containing: PhysicalRect,
        positioning_containing: PhysicalRect,
        positioning_containing_rtl: bool,
        specified_height: Option<f32>,
        minimum_height: f32,
        depth: usize,
        container_style: Option<&ComputedStyle>,
        container_source: Option<NodeId>,
        line_trim: MarginTrim,
    ) -> (Vec<FragmentId>, f32) {
        let direction = match container_style.and_then(|style| style.typed("flex-direction")) {
            Some(TypedPropertyValue::FlexDirection(value)) => *value,
            _ => FlexDirection::Row,
        };
        let container_rtl = is_rtl(container_style);
        let horizontal = matches!(direction, FlexDirection::Row | FlexDirection::RowReverse);
        // Flexbox §5.4: `row` runs along the inline axis, so its main-start is
        // the inline-start edge and reverses with `direction`; `row-reverse`
        // reverses again. The block axis is unaffected by `direction`, so a
        // column only reverses for `column-reverse`.
        let main_reverse = matches!(
            direction,
            FlexDirection::RowReverse | FlexDirection::ColumnReverse
        );
        let line_reverse = if horizontal {
            main_reverse != container_rtl
        } else {
            main_reverse
        };
        let main_size = if horizontal {
            containing.size.width
        } else {
            specified_height.unwrap_or(0.0)
        };
        let gap_property = if horizontal { "column-gap" } else { "row-gap" };
        let gap_basis = if horizontal {
            containing.size.width
        } else {
            specified_height.unwrap_or(0.0)
        };
        let gap = self.resolve_gap(container_style, gap_property, gap_basis, container_source);
        // The main axis basis is definite when the container has a definite
        // main size; on the inline axis it always is (containing block
        // widths never depend on content).
        let main_axis_definite = horizontal || specified_height.is_some();
        let align = match container_style.and_then(|style| style.typed("align-items")) {
            Some(TypedPropertyValue::AlignItems(AlignItems::Normal)) => AlignItems::Stretch,
            Some(TypedPropertyValue::AlignItems(value)) => *value,
            _ => AlignItems::Stretch,
        };
        let cross_hint = if horizontal {
            specified_height
        } else {
            Some(containing.size.width)
        };
        let mut items = children
            .iter()
            .filter_map(|node| {
                let formatting = self.formatting.get(*node)?;
                let source = formatting.source;
                let style = formatting
                    .style_source
                    .and_then(|style_source| self.styles.get(&style_source));
                let order = match style.and_then(|style| style.typed("order")) {
                    Some(TypedPropertyValue::Order(value)) => *value,
                    _ => 0,
                };
                let grow = match style.and_then(|style| style.typed("flex-grow")) {
                    Some(TypedPropertyValue::FlexGrow(value)) => *value,
                    _ => 0.0,
                };
                let shrink = match style.and_then(|style| style.typed("flex-shrink")) {
                    Some(TypedPropertyValue::FlexShrink(value)) => *value,
                    _ => 1.0,
                };
                let basis = self.flex_basis(
                    *node,
                    style,
                    horizontal,
                    main_size,
                    main_axis_definite,
                    source,
                );
                let extras =
                    self.flex_outer_extras(style, horizontal, containing.size.width, source);
                // A flex item may have a negative outer main size (Flexbox §9.2).
                // The content size remains nonnegative; negative margins increase
                // the available free space rather than disappearing.
                let base_outer = basis + extras;
                // A main-axis auto margin absorbs free space on the side it is
                // declared on. `row` starts at the inline-start edge, so under
                // RTL that is the right margin; `row-reverse` starts at the
                // inline-end edge and swaps again.
                let (before_property, after_property) = match (direction, container_rtl) {
                    (FlexDirection::Row, true) | (FlexDirection::RowReverse, false) => {
                        ("margin-right", "margin-left")
                    }
                    (FlexDirection::Row, false) | (FlexDirection::RowReverse, true) => {
                        ("margin-left", "margin-right")
                    }
                    (FlexDirection::Column, _) => ("margin-top", "margin-bottom"),
                    (FlexDirection::ColumnReverse, _) => ("margin-bottom", "margin-top"),
                };
                let (cross_before_property, cross_after_property) = if horizontal {
                    ("margin-top", "margin-bottom")
                } else if container_rtl {
                    // A column's cross axis is the inline axis, whose start is
                    // the right edge under RTL.
                    ("margin-right", "margin-left")
                } else {
                    ("margin-left", "margin-right")
                };
                Some(FlexItem {
                    node: *node,
                    source,
                    order,
                    grow,
                    shrink,
                    trim: MarginTrim::default(),
                    base_outer,
                    base_content: basis,
                    outer_extras: extras,
                    target_outer: base_outer,
                    min_outer: 0.0,
                    max_outer: f32::INFINITY,
                    min_is_auto: false,
                    fragment: None,
                    natural_outer_cross: 0.0,
                    auto_main_before: Self::margin_is_auto(style, before_property),
                    auto_main_after: Self::margin_is_auto(style, after_property),
                    auto_cross_before: Self::margin_is_auto(style, cross_before_property),
                    auto_cross_after: Self::margin_is_auto(style, cross_after_property),
                })
            })
            .collect::<Vec<_>>();
        items.sort_by_key(|item| item.order);
        let count = items.len();
        for (index, item) in items.iter_mut().enumerate() {
            let node = item.node;
            let source = item.source;
            let style = self
                .formatting
                .get(node)
                .and_then(|node| node.style_source)
                .and_then(|source| self.styles.get(&source))
                .cloned();
            if line_trim != MarginTrim::default() {
                item.trim = trim_at_edges(line_trim, horizontal, main_reverse, index, count);
                let (start, end) = self.flex_wrap_trim(
                    style.as_ref(),
                    source,
                    containing.size.width,
                    item.trim,
                    horizontal,
                    main_reverse,
                    container_rtl,
                );
                item.outer_extras -= start + end;
                item.base_outer = item.base_content + item.outer_extras;
                let (before, after, cross_before, cross_after) = if horizontal {
                    (
                        MarginTrim::INLINE_START,
                        MarginTrim::INLINE_END,
                        MarginTrim::BLOCK_START,
                        MarginTrim::BLOCK_END,
                    )
                } else {
                    (
                        MarginTrim::BLOCK_START,
                        MarginTrim::BLOCK_END,
                        MarginTrim::INLINE_START,
                        MarginTrim::INLINE_END,
                    )
                };
                item.auto_main_before &=
                    !item
                        .trim
                        .contains(if main_reverse { after } else { before });
                item.auto_main_after &=
                    !item
                        .trim
                        .contains(if main_reverse { before } else { after });
                item.auto_cross_before &= !item.trim.contains(cross_before);
                item.auto_cross_after &= !item.trim.contains(cross_after);
            }
            let (minimum, maximum, automatic_minimum) = self.flex_main_outer_bounds(
                node,
                style.as_ref(),
                horizontal,
                main_size,
                main_axis_definite,
                containing.size.width,
                source,
                item.outer_extras,
                None,
            );
            item.min_outer = minimum;
            item.max_outer = maximum;
            item.min_is_auto = automatic_minimum;
            if let Some(ratio) = self.flex_ratio(style.as_ref(), containing.size.width, source) {
                self.apply_flex_ratio(
                    item,
                    style.as_ref(),
                    ratio,
                    horizontal,
                    cross_hint,
                    main_axis_definite.then_some(main_size),
                    containing.size.width,
                    align,
                );
            }
        }
        let gaps = gap * count_as_f32(items.len().saturating_sub(1));

        // An auto-height column first uses natural item heights as its flex
        // base. Definite-height columns and rows can distribute immediately.
        let initial_main_total = items.iter().map(|item| item.base_outer).sum::<f32>() + gaps;
        let mut available_main = if horizontal {
            containing.size.width
        } else {
            specified_height.unwrap_or(initial_main_total.max(0.0))
        };
        Self::distribute_flex_space(&mut items, available_main - gaps);

        // Lay out at a stable origin first. Once natural cross sizes are known,
        // alignment is a pure subtree translation and optional stretch.
        for item in &mut items {
            let item_style = self
                .formatting
                .get(item.node)
                .and_then(|node| node.style_source)
                .and_then(|source| self.styles.get(&source));
            let item_align = self.flex_item_align(item.node, align);
            let (outer_width, forced_content_width) = if horizontal {
                (
                    item.target_outer,
                    (item.target_outer - item.outer_extras).max(0.0),
                )
            } else {
                self.flex_column_widths(
                    item,
                    item_style,
                    containing.size.width,
                    item_align,
                    container_rtl,
                )
            };
            // CSS Flexbox §9.4: a single line with a definite cross size can
            // lay out stretched items at their final height on the first pass.
            let forced_height = if !self.flex_cross_is_auto(item.node, "height") {
                None
            } else if horizontal
                && item_align == AlignItems::Stretch
                && !item.auto_cross_before
                && !item.auto_cross_after
                && let Some(height) = specified_height
            {
                Some(FlexHeight::StretchMarginBox(height))
            } else {
                self.flex_ratio(item_style, containing.size.width, item.source)
                    .map(|ratio| ratio.transfer(forced_content_width, false))
                    .filter(|height| height.is_finite())
                    .map(FlexHeight::Content)
            };
            let result = match self.formatting.get(item.node).map(|node| &node.kind) {
                Some(FormattingNodeKind::BlockContainer { .. }) => self
                    .layout_block_with_containing_height(
                        item.node,
                        PhysicalRect::new(
                            containing.origin.x,
                            containing.origin.y,
                            containing.size.width,
                            specified_height.unwrap_or(0.0),
                        ),
                        container_rtl,
                        positioning_containing,
                        positioning_containing_rtl,
                        containing.origin.y,
                        depth,
                        Some(forced_content_width),
                        // Flex items are in-flow: their percentage heights are
                        // definite only against a definite container height
                        // (CSS 2 §10.5).
                        // Flex items establish independent formatting
                        // contexts; their margins do not collapse with their
                        // children (CSS Flexbox §4).
                        specified_height.is_some(),
                        false,
                        forced_height,
                        None,
                        item.trim,
                    ),
                _ => self.layout_anonymous_block(
                    item.node,
                    PhysicalRect::new(
                        containing.origin.x,
                        containing.origin.y,
                        outer_width,
                        specified_height.unwrap_or(0.0),
                    ),
                    container_rtl,
                    positioning_containing,
                    positioning_containing_rtl,
                    containing.origin.y,
                    depth,
                    specified_height,
                ),
            };
            if let Some(result) = result {
                item.fragment = Some(result.fragment);
                item.natural_outer_cross = if horizontal {
                    result.outer_height
                } else {
                    self.fragment_outer_rect(result.fragment)
                        .map_or(outer_width, |rect| rect.size.width)
                };
                if !horizontal
                    && (matches!(
                        item_style.and_then(|style| style.typed("min-height")),
                        Some(TypedPropertyValue::Size(
                            Size::MinContent | Size::MaxContent
                        ))
                    ) || matches!(
                        item_style.and_then(|style| style.typed("max-height")),
                        Some(TypedPropertyValue::MaxSize(MaxSize::Size(
                            Size::MinContent | Size::MaxContent
                        )))
                    ))
                {
                    // Intrinsic block limits depend on the used inline size.
                    // Replace the preliminary estimates with the same content
                    // measurement consumed by block layout's min/max-height.
                    let (minimum, maximum, automatic) = self.flex_main_outer_bounds(
                        item.node,
                        item_style,
                        false,
                        main_size,
                        main_axis_definite,
                        containing.size.width,
                        item.source,
                        item.outer_extras,
                        Some(result.intrinsic_height),
                    );
                    item.min_outer = minimum;
                    item.max_outer = maximum;
                    item.min_is_auto = automatic;
                    if let Some(ratio) =
                        self.flex_ratio(item_style, containing.size.width, item.source)
                    {
                        self.apply_flex_ratio(
                            item,
                            item_style,
                            ratio,
                            false,
                            cross_hint,
                            main_axis_definite.then_some(main_size),
                            containing.size.width,
                            align,
                        );
                    }
                    item.target_outer = item.base_outer.clamp(item.min_outer, item.max_outer);
                }
                if !horizontal && Self::flex_basis_is_auto(item_style) {
                    item.base_outer = result.outer_height;
                    item.base_content = (result.outer_height - item.outer_extras).max(0.0);
                    item.target_outer = result.outer_height;
                    // The content-based minimum is the item's content size.
                    // Measuring it before the item has a used width could
                    // return a larger, width-dependent number (a footer whose
                    // block axis is its main axis read 1174px before it was
                    // laid out at 312px). Lay the item out first, then keep the
                    // automatic floor equal to what its content actually used;
                    // a definite computed minimum is never relaxed this way.
                    if item.min_is_auto {
                        item.min_outer = result.outer_height.min(item.max_outer);
                    }
                    item.target_outer = item.target_outer.clamp(item.min_outer, item.max_outer);
                }
            }
        }

        if !horizontal && specified_height.is_some() {
            Self::distribute_flex_space(&mut items, available_main - gaps);
        } else if !horizontal {
            let natural_main =
                (items.iter().map(|item| item.target_outer).sum::<f32>() + gaps).max(0.0);
            available_main = natural_main.max(minimum_height);
            if available_main > natural_main {
                Self::distribute_flex_space(&mut items, available_main - gaps);
            }
        }
        // A column item's used main size is known only after space is
        // distributed. Relaying it out with that height makes percentage and
        // absolutely positioned descendants resolve against the final size;
        // resizing the fragment afterwards would leave them on the tentative
        // auto height computed in the measuring pass.
        if !horizontal {
            let resized: Vec<(usize, FormattingNodeId, f32)> = items
                .iter()
                .enumerate()
                .filter(|(_, item)| {
                    let measured = item
                        .fragment
                        .and_then(|fragment| self.fragment_outer_rect(fragment));
                    measured.is_some_and(|rect| (item.target_outer - rect.size.height).abs() > 0.01)
                })
                .map(|(index, item)| (index, item.node, item.target_outer))
                .collect();
            for (index, node, target_outer) in resized {
                let item_style = self
                    .formatting
                    .get(node)
                    .and_then(|node| node.style_source)
                    .and_then(|style_source| self.styles.get(&style_source));
                let item_align = self.flex_item_align(node, align);
                let (outer_width, forced_content_width) = self.flex_column_widths(
                    &items[index],
                    item_style,
                    containing.size.width,
                    item_align,
                    container_rtl,
                );
                let vertical_extras = items[index].outer_extras;
                let content_height = (target_outer - vertical_extras).max(0.0);
                if matches!(
                    self.formatting.get(node).map(|node| &node.kind),
                    Some(FormattingNodeKind::BlockContainer { .. })
                ) && let Some(result) = self.layout_block_with_containing_height(
                    node,
                    PhysicalRect::new(
                        containing.origin.x,
                        containing.origin.y,
                        containing.size.width,
                        specified_height.unwrap_or(0.0),
                    ),
                    container_rtl,
                    positioning_containing,
                    positioning_containing_rtl,
                    containing.origin.y,
                    depth,
                    Some(forced_content_width),
                    true,
                    false,
                    Some(FlexHeight::Content(content_height)),
                    None,
                    items[index].trim,
                ) {
                    // Keep the original fragment identity: the embedding's
                    // geometry index is keyed by the fragment the first pass
                    // already published, so leaving that slot at the measuring
                    // size would paint the old position behind the new one.
                    let fragment = match items[index].fragment {
                        Some(previous) => {
                            if !self.fixed_relocations.is_empty()
                                || !self.inline_boundary_anchors.is_empty()
                            {
                                let obsolete = self.fragment_subtree_ids(previous);
                                let remap =
                                    std::collections::HashMap::from([(result.fragment, previous)]);
                                self.remap_fixed_fragment_metadata(&obsolete, &remap);
                            }
                            let mut replacement =
                                self.fragments[result.fragment.as_u32() as usize].clone();
                            replacement.id = previous;
                            self.fragments[previous.as_u32() as usize] = replacement;
                            previous
                        }
                        None => result.fragment,
                    };
                    items[index].fragment = Some(fragment);
                    items[index].natural_outer_cross = self
                        .fragment_outer_rect(fragment)
                        .map_or(outer_width, |rect| rect.size.width);
                }
            }
        }
        let natural_cross = items
            .iter()
            .map(|item| item.natural_outer_cross)
            .fold(0.0_f32, f32::max);
        let line_cross = if horizontal {
            specified_height.unwrap_or(natural_cross.max(minimum_height))
        } else {
            containing.size.width
        };
        let used_main = items.iter().map(|item| item.target_outer).sum::<f32>() + gaps;
        // Positional alignment applies to negative free space too: an
        // overflowing flex-end group keeps its end edge anchored, and
        // center overflows equally. Only auto margins and distributed gaps
        // require positive free space.
        let free_main = available_main - used_main;
        let auto_main_margin_count = items
            .iter()
            .map(|item| usize::from(item.auto_main_before) + usize::from(item.auto_main_after))
            .sum::<usize>();
        let auto_main_margin = if auto_main_margin_count > 0 && free_main > 0.0 {
            free_main / count_as_f32(auto_main_margin_count)
        } else {
            0.0
        };
        let justify = match container_style.and_then(|style| style.typed("justify-content")) {
            Some(TypedPropertyValue::JustifyContent(value)) => *value,
            _ => JustifyContent::Normal,
        };
        // The distributed alignments have safe fallbacks under overflow.
        // space-between falls back to flex-start; space-around/evenly to
        // safe center, which resolves to logical start when items overflow.
        let justify = if free_main < 0.0 {
            match justify {
                JustifyContent::SpaceBetween => JustifyContent::FlexStart,
                JustifyContent::SpaceAround | JustifyContent::SpaceEvenly => JustifyContent::Start,
                other => other,
            }
        } else {
            justify
        };
        // CSS Box Alignment §5.1: `start` and `end` name the container's
        // writing-mode edges, not the flex main-start/main-end sides, so they
        // swap when `flex-direction` reverses. `flex-start`/`flex-end` keep
        // their main-axis meaning and are handled by the physical cursor.
        let justify = match justify {
            JustifyContent::Start if main_reverse => JustifyContent::FlexEnd,
            JustifyContent::End if main_reverse => JustifyContent::FlexStart,
            other => other,
        };
        let (main_offset, distributed_gap) = if auto_main_margin_count > 0 && free_main > 0.0 {
            (0.0, gap)
        } else {
            justify_offsets(justify, free_main, items.len(), gap)
        };
        let mut cursor = main_offset;
        let mut fragments = Vec::new();
        for item in items {
            let Some(fragment) = item.fragment else {
                continue;
            };
            let item_align = self.flex_item_align(item.node, align);
            if item.auto_main_before {
                cursor += auto_main_margin;
            }
            if horizontal {
                if specified_height.is_none()
                    && item_align == AlignItems::Stretch
                    && !item.auto_cross_before
                    && !item.auto_cross_after
                    && self.flex_cross_is_auto(item.node, "height")
                {
                    self.stretch_fragment_outer_height(fragment, line_cross);
                }
                let outer = self
                    .fragment_outer_rect(fragment)
                    .unwrap_or(PhysicalRect::new(
                        containing.origin.x,
                        containing.origin.y,
                        item.target_outer,
                        item.natural_outer_cross,
                    ));
                let cross_offset = aligned_cross_offset(
                    item_align,
                    line_cross,
                    outer.size.height,
                    item.auto_cross_before,
                    item.auto_cross_after,
                );
                let target_x = if line_reverse {
                    containing.origin.x + available_main - cursor - item.target_outer
                } else {
                    containing.origin.x + cursor
                };
                self.translate_fragment_subtree(
                    fragment,
                    target_x - outer.origin.x,
                    containing.origin.y + cross_offset - outer.origin.y,
                );
            } else {
                self.resize_fragment_outer_height(fragment, item.target_outer);
                let outer = self
                    .fragment_outer_rect(fragment)
                    .unwrap_or(PhysicalRect::new(
                        containing.origin.x,
                        containing.origin.y,
                        item.natural_outer_cross,
                        item.target_outer,
                    ));
                let cross_offset = aligned_cross_offset(
                    item_align,
                    line_cross,
                    outer.size.width,
                    item.auto_cross_before,
                    item.auto_cross_after,
                );
                let cross_offset = if container_rtl {
                    (line_cross - outer.size.width) - cross_offset
                } else {
                    cross_offset
                };
                let target_y = if main_reverse {
                    containing.origin.y + available_main - cursor - item.target_outer
                } else {
                    containing.origin.y + cursor
                };
                self.translate_fragment_subtree(
                    fragment,
                    containing.origin.x + cross_offset - outer.origin.x,
                    target_y - outer.origin.y,
                );
            }
            cursor += item.target_outer + distributed_gap;
            if item.auto_main_after {
                cursor += auto_main_margin;
            }
            fragments.push(fragment);
        }
        let auto_height = if horizontal {
            line_cross
        } else {
            available_main
        };
        (fragments, auto_height)
    }

    fn flex_item_align(&self, node: FormattingNodeId, inherited: AlignItems) -> AlignItems {
        let style = self
            .formatting
            .get(node)
            .and_then(|node| node.style_source)
            .and_then(|source| self.styles.get(&source));
        match style.and_then(|style| style.typed("align-self")) {
            Some(TypedPropertyValue::AlignSelf(AlignSelf::Normal | AlignSelf::Stretch)) => {
                AlignItems::Stretch
            }
            Some(TypedPropertyValue::AlignSelf(AlignSelf::FlexStart)) => AlignItems::FlexStart,
            Some(TypedPropertyValue::AlignSelf(AlignSelf::FlexEnd)) => AlignItems::FlexEnd,
            Some(TypedPropertyValue::AlignSelf(AlignSelf::Start | AlignSelf::SelfStart)) => {
                AlignItems::Start
            }
            Some(TypedPropertyValue::AlignSelf(AlignSelf::End | AlignSelf::SelfEnd)) => {
                AlignItems::End
            }
            Some(TypedPropertyValue::AlignSelf(AlignSelf::Center)) => AlignItems::Center,
            _ => inherited,
        }
    }

    fn flex_ratio(
        &mut self,
        style: Option<&ComputedStyle>,
        inline_basis: f32,
        source: Option<NodeId>,
    ) -> Option<FlexRatio> {
        let style = style?;
        let TypedPropertyValue::AspectRatio(AspectRatio::Ratio(ratio)) =
            style.typed("aspect-ratio")?
        else {
            return None;
        };
        // Natural sizes and ratios of replaced content have their own path.
        if self.replaced_size(source, None, None).is_some() {
            return None;
        }
        // The typed property retains the numeric ratio. Inspect the winning
        // token stream for the optional auto keyword, which it does not store.
        let border_box = matches!(
            style.typed("box-sizing"),
            Some(TypedPropertyValue::BoxSizing(BoxSizing::BorderBox))
        ) && !style.get("aspect-ratio").is_some_and(|value| {
            value
                .css_text()
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("auto"))
        });
        let mut ratio = FlexRatio {
            ratio: *ratio,
            inline_edges: 0.0,
            block_edges: 0.0,
        };
        if border_box {
            ratio.inline_edges =
                self.flex_non_margin_extras(Some(style), true, inline_basis, source);
            ratio.block_edges =
                self.flex_non_margin_extras(Some(style), false, inline_basis, source);
        }
        Some(ratio)
    }

    /// Flexbox §4.5 and §9.2. A definite cross size supplies a content
    /// flex basis. For non-replaced items the automatic minimum must also
    /// accommodate in-flow content, subject to transferred cross limits.
    #[allow(clippy::too_many_arguments)]
    fn apply_flex_ratio(
        &mut self,
        item: &mut FlexItem,
        style: Option<&ComputedStyle>,
        ratio: FlexRatio,
        horizontal: bool,
        cross_basis: Option<f32>,
        main_basis: Option<f32>,
        inline_basis: f32,
        align: AlignItems,
    ) {
        let (main, cross, min_cross, max_cross) = if horizontal {
            ("width", "height", "min-height", "max-height")
        } else {
            ("height", "width", "min-width", "max-width")
        };
        let source = item.source;
        let auto_main = self.flex_cross_is_auto(item.node, main);
        // A preferred main size fixes the auto basis but still permits
        // a smaller transferred minimum when the cross size is definite.
        let specified = if auto_main {
            None
        } else {
            if !item.min_is_auto {
                return;
            }
            let Some(size) = self.resolve_size_against(style, main, main_basis, source) else {
                return;
            };
            Some(self.flex_basis_content_box(style, size, horizontal, inline_basis, source))
        };
        let minimum = self
            .resolve_size_against(style, min_cross, cross_basis, source)
            .map(|size| {
                self.flex_basis_content_box(style, size, !horizontal, inline_basis, source)
            });
        let maximum = match style.and_then(|s| s.typed(max_cross)) {
            Some(TypedPropertyValue::MaxSize(MaxSize::Size(Size::LengthPercentage(value))))
                if cross_basis.is_some() || !length_depends_on_percentage(value) =>
            {
                let size =
                    self.resolve_length(value, cross_basis.unwrap_or(0.0), source, max_cross);
                self.flex_basis_content_box(style, size, !horizontal, inline_basis, source)
            }
            _ => f32::INFINITY,
        }
        .max(minimum.unwrap_or(0.0));
        let cross_size = self
            .resolve_size_against(style, cross, cross_basis, source)
            .map(|size| self.flex_basis_content_box(style, size, !horizontal, inline_basis, source))
            .or_else(|| {
                let available = cross_basis?;
                if self.flex_item_align(item.node, align) != AlignItems::Stretch
                    || item.auto_cross_before
                    || item.auto_cross_after
                    || !self.flex_cross_is_auto(item.node, cross)
                {
                    return None;
                }
                let (start, end) = self.flex_wrap_trim(
                    style,
                    source,
                    inline_basis,
                    item.trim,
                    !horizontal,
                    false,
                    false,
                );
                let edges =
                    self.flex_outer_extras(style, !horizontal, inline_basis, source) - start - end;
                Some((available - edges).max(0.0))
            });
        let transferred = cross_size
            .or(minimum)
            .map(|size| ratio.transfer(size.clamp(minimum.unwrap_or(0.0), maximum), horizontal))
            .filter(|size| size.is_finite());
        if auto_main
            && let Some(size) = transferred
            && matches!(
                style.and_then(|s| s.typed("flex-basis")),
                None | Some(TypedPropertyValue::FlexBasis(
                    FlexBasis::Auto | FlexBasis::Content
                ))
            )
        {
            item.base_content = if cross_size.is_some() {
                size
            } else {
                item.base_content.max(size)
            };
            item.base_outer = item.base_content + item.outer_extras;
        }
        if item.min_is_auto {
            let content = (item.min_outer - item.outer_extras).max(0.0);
            let floor = content
                .max(transferred.unwrap_or(0.0))
                .min(ratio.transfer(maximum, horizontal))
                .min(specified.unwrap_or(f32::INFINITY));
            item.min_outer = (floor + item.outer_extras).min(item.max_outer);
            // Preserve the content suggestion through the column measurement
            // pass, whose preferred ratio height may be smaller than the child.
            item.min_is_auto = false;
        }
    }

    /// Used main-size constraints in the same outer-box coordinate system as
    /// the flex basis. A definite min wins over max when they conflict. The
    /// automatic min-content suggestion, on the other hand, is capped by the
    /// definite max main size (Flexbox §4.5). Padding and border are converted
    /// once from the specified box-sizing, and margin extras stay outside.
    #[allow(
        clippy::too_many_arguments,
        reason = "main and inline bases differ for column percentages"
    )]
    fn flex_main_outer_bounds(
        &mut self,
        node: FormattingNodeId,
        style: Option<&ComputedStyle>,
        horizontal: bool,
        main_size: f32,
        main_definite: bool,
        inline_basis: f32,
        source: Option<NodeId>,
        extras: f32,
        intrinsic_block_height: Option<f32>,
    ) -> (f32, f32, bool) {
        let min_property = if horizontal {
            "min-width"
        } else {
            "min-height"
        };
        let max_property = if horizontal {
            "max-width"
        } else {
            "max-height"
        };
        let basis = main_definite.then_some(main_size);
        let automatic = style
            .and_then(|style| style.typed(min_property))
            .is_none_or(|value| matches!(value, TypedPropertyValue::Size(Size::Auto)));
        // Flexbox §4.5: only a non-scrollable computed overflow keeps a
        // content-based automatic minimum. Hidden is scrollable (by script),
        // while clip is non-scrollable. If either axis is scrollable the other
        // computes to auto/hidden when specified as visible/clip (Overflow §3.1).
        // Anonymous text items borrow their container's style source but do not
        // inherit its overflow property.
        let (x, y) = super::block::overflow_axes(style);
        let non_scrollable = |axis| matches!(axis, Overflow::Visible | Overflow::Clip);
        let anonymous = self.formatting.get(node).is_some_and(|entry| {
            matches!(
                entry.kind,
                FormattingNodeKind::AnonymousBlock | FormattingNodeKind::Text(_)
            )
        });
        let content_based_automatic =
            automatic && (anonymous || (non_scrollable(x) && non_scrollable(y)));
        let minimum = if automatic {
            if !content_based_automatic {
                0.0
            } else if horizontal
                && self.formatting.get(node).is_some_and(|n| {
                    n.children.is_empty()
                        && matches!(n.kind, FormattingNodeKind::BlockContainer { .. })
                })
                && self.replaced_size(source, None, None).is_none()
            {
                // An empty non-replaced item has no min-content contribution.
                // Its specified width is a cap, not a floor (Flexbox §4.5).
                // Preferred ratios are applied separately in apply_flex_ratio.
                0.0
            } else if horizontal {
                self.flex_intrinsic_size(node, true, main_size, 0, true)
            } else {
                self.intrinsic_flex_size(node, false, main_size, 0)
            }
        } else if let Some(TypedPropertyValue::Size(
            keyword @ (Size::MinContent | Size::MaxContent),
        )) = style.and_then(|style| style.typed(min_property))
        {
            if horizontal {
                self.intrinsic_width_limit(node, style, keyword)
            } else {
                intrinsic_block_height
                    .unwrap_or_else(|| self.intrinsic_flex_size(node, false, inline_basis, 0))
            }
        } else {
            let specified = self
                .resolve_size_against(style, min_property, basis, source)
                .unwrap_or(0.0);
            self.flex_basis_content_box(style, specified, horizontal, inline_basis, source)
        };
        // max-* is a separate MaxSize typed property (`none` is its initial
        // value), unlike the Size used for min-* and width/height. Reuse the
        // same percentage-definiteness rule as block max-height resolution.
        let maximum = match style.and_then(|style| style.typed(max_property)) {
            Some(TypedPropertyValue::MaxSize(MaxSize::Size(Size::LengthPercentage(value))))
                if main_definite || !length_depends_on_percentage(value) =>
            {
                let specified = self.resolve_length(value, main_size, source, max_property);
                self.flex_basis_content_box(style, specified, horizontal, inline_basis, source)
                    .max(0.0)
                    + extras
            }
            Some(TypedPropertyValue::MaxSize(MaxSize::Size(
                keyword @ (Size::MinContent | Size::MaxContent),
            ))) => {
                let content = if horizontal {
                    self.intrinsic_width_limit(node, style, keyword)
                } else {
                    intrinsic_block_height
                        .unwrap_or_else(|| self.intrinsic_flex_size(node, false, inline_basis, 0))
                };
                content.max(0.0) + extras
            }
            _ => f32::INFINITY,
        };
        let mut minimum = minimum.max(0.0) + extras;
        if automatic {
            minimum = minimum.min(maximum);
        }
        // A zero automatic floor must not be overwritten by the column's
        // subsequent natural-layout measurement or aspect-ratio transfer.
        (minimum, maximum.max(minimum), content_based_automatic)
    }

    /// CSS Flexbox §9.7: select grow/shrink from hypothetical outer sizes,
    /// then repeatedly distribute and freeze min/max violations. The scaled
    /// shrink factor uses the *inner* flex base, excluding border/padding and
    /// margins. Every iteration freezes at least one item, so an adversarial
    /// row cannot loop indefinitely. Ordinary rows finish in one iteration.
    pub(super) fn distribute_flex_space(items: &mut [FlexItem], available_without_gaps: f32) {
        let grow = items
            .iter()
            .map(|item| item.base_outer.clamp(item.min_outer, item.max_outer))
            .sum::<f32>()
            < available_without_gaps;
        let mut frozen = vec![false; items.len()];
        let mut violations = vec![0.0; items.len()];
        for (item, frozen) in items.iter_mut().zip(&mut frozen) {
            let hypothetical = item.base_outer.clamp(item.min_outer, item.max_outer);
            let factor = if grow { item.grow } else { item.shrink };
            if factor == 0.0
                || (grow && item.base_outer > hypothetical)
                || (!grow && item.base_outer < hypothetical)
            {
                item.target_outer = hypothetical;
                *frozen = true;
            } else {
                item.target_outer = item.base_outer;
            }
        }
        let initial_free = Self::flex_remaining_space(items, &frozen, available_without_gaps);
        for _ in 0..items.len() {
            if frozen.iter().all(|frozen| *frozen) {
                break;
            }
            let mut remaining = Self::flex_remaining_space(items, &frozen, available_without_gaps);
            let factors = items
                .iter()
                .zip(&frozen)
                .filter(|(_, frozen)| !**frozen)
                .map(|(item, _)| if grow { item.grow } else { item.shrink })
                .sum::<f32>();
            if factors < 1.0 {
                let scaled = initial_free * factors;
                if scaled.abs() < remaining.abs() {
                    remaining = scaled;
                }
            }
            let weights = if grow {
                factors
            } else {
                items
                    .iter()
                    .zip(&frozen)
                    .filter(|(_, frozen)| !**frozen)
                    .map(|(item, _)| item.shrink * item.base_content)
                    .sum::<f32>()
            };
            let mut total_violation = 0.0;
            for ((item, frozen), violation) in items.iter_mut().zip(&frozen).zip(&mut violations) {
                if *frozen {
                    *violation = 0.0;
                    continue;
                }
                let weight = if grow {
                    item.grow
                } else {
                    item.shrink * item.base_content
                };
                let target = if weights > 0.0 && remaining != 0.0 {
                    if grow {
                        item.base_outer + remaining * weight / weights
                    } else {
                        item.base_outer - remaining.abs() * weight / weights
                    }
                } else {
                    item.base_outer
                };
                item.target_outer = target.clamp(item.min_outer, item.max_outer);
                *violation = item.target_outer - target;
                total_violation += *violation;
            }
            if total_violation.abs() <= 0.0001 {
                break;
            }
            let mut progressed = false;
            for (frozen, violation) in frozen.iter_mut().zip(&violations) {
                if !*frozen
                    && ((total_violation > 0.0 && *violation > 0.0)
                        || (total_violation < 0.0 && *violation < 0.0))
                {
                    *frozen = true;
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }
    }

    /// The spec substitutes frozen target sizes for their original bases
    /// when calculating remaining free space.
    fn flex_remaining_space(items: &[FlexItem], frozen: &[bool], available: f32) -> f32 {
        available
            - items
                .iter()
                .zip(frozen)
                .map(|(item, frozen)| {
                    if *frozen {
                        item.target_outer
                    } else {
                        item.base_outer
                    }
                })
                .sum::<f32>()
    }

    pub(super) fn flex_basis(
        &mut self,
        node: FormattingNodeId,
        style: Option<&ComputedStyle>,
        horizontal: bool,
        basis: f32,
        basis_definite: bool,
        source: Option<NodeId>,
    ) -> f32 {
        let basis_value = if basis_definite { Some(basis) } else { None };
        match style.and_then(|style| style.typed("flex-basis")) {
            Some(TypedPropertyValue::FlexBasis(FlexBasis::LengthPercentage(value))) => {
                if !basis_definite && length_depends_on_percentage(value) {
                    // A percentage flex-basis against an indefinite main size
                    // resolves as `content` (CSS Flexbox §7.2.2).
                    self.intrinsic_flex_size(node, horizontal, basis, 0)
                } else {
                    let specified = self.resolve_length(value, basis, source, "flex-basis");
                    self.flex_basis_content_box(style, specified, horizontal, basis, source)
                }
            }
            Some(TypedPropertyValue::FlexBasis(FlexBasis::Auto)) | None => {
                let property = if horizontal { "width" } else { "height" };
                let specified = if horizontal {
                    self.resolve_node_width(node, style, basis_value, source)
                } else {
                    self.resolve_size_against(style, property, basis_value, source)
                };
                match specified {
                    Some(specified) => {
                        self.flex_basis_content_box(style, specified, horizontal, basis, source)
                    }
                    None => self.intrinsic_flex_size(node, horizontal, basis, 0),
                }
            }
            Some(TypedPropertyValue::FlexBasis(FlexBasis::Content)) => {
                self.intrinsic_flex_size(node, horizontal, basis, 0)
            }
            _ => 0.0,
        }
        .max(0.0)
    }

    pub(super) fn intrinsic_flex_size(
        &mut self,
        node: FormattingNodeId,
        horizontal: bool,
        basis: f32,
        depth: usize,
    ) -> f32 {
        self.flex_intrinsic_size(node, horizontal, basis, depth, false)
    }

    /// Flexbox §9.9: a box's main-axis intrinsic size, which `minimum` selects
    /// between the two halves of the pair - the max-content size (§10.3.5's
    /// "preferred width") and the min-content size (§10.3.5's "preferred
    /// minimum width").
    ///
    /// They are different numbers wherever there is a soft wrap opportunity to
    /// take, so a consumer that wants the smaller one must ask for it: §9.9.1's
    /// max-content main size is the preferred width of a flex item, while §4.5's
    /// content-based minimum size is its min-content width.
    pub(super) fn flex_intrinsic_size(
        &mut self,
        node: FormattingNodeId,
        horizontal: bool,
        basis: f32,
        depth: usize,
        minimum: bool,
    ) -> f32 {
        let key = super::FlexIntrinsicKey {
            node,
            horizontal,
            basis: basis.to_bits(),
            depth,
            minimum,
        };
        if let Some(size) = self.flex_intrinsic_cache.get(&key).copied() {
            self.flex_intrinsic_hits += 1;
            return size;
        }
        self.flex_intrinsic_misses += 1;
        let size = self.flex_intrinsic_size_uncached(node, horizontal, basis, depth, minimum);
        self.flex_intrinsic_cache.insert(key, size);
        size
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one measurement walks text, replaced elements, flex and block items"
    )]
    fn flex_intrinsic_size_uncached(
        &mut self,
        node: FormattingNodeId,
        horizontal: bool,
        basis: f32,
        depth: usize,
        minimum: bool,
    ) -> f32 {
        if depth > self.options.limits.max_depth {
            return 0.0;
        }
        let Some(entry) = self.formatting.get(node) else {
            return 0.0;
        };
        if minimum
            && horizontal
            && let Some(style) = entry
                .style_source
                .and_then(|source| self.styles.get(&source))
            && matches!(
                style.typed("width"),
                Some(TypedPropertyValue::Size(Size::MaxContent))
            )
            && let Some(width) =
                self.fixed_nested_flex_intrinsic_width(node, style, entry.source, true)
        {
            return width;
        }
        if let FormattingNodeKind::Text(text) = &entry.kind {
            let style_source = entry.style_source;
            let style = self.inline_text_style(style_source);
            return if horizontal {
                if minimum {
                    // §4.5's content size suggestion is "the min-content size
                    // in the main axis", which for a text run is the width of
                    // its widest unbreakable run - the same measurement §10.3.5
                    // defines, so the helper answers rather than a second one.
                    self.min_content_width(node)
                } else {
                    self.intrinsic_text_width(text, style_source, style)
                }
            } else if text.chars().all(char::is_whitespace) {
                0.0
            } else {
                style.style.line_height
            };
        }
        if matches!(
            entry.kind,
            FormattingNodeKind::BlockContainer { .. } | FormattingNodeKind::AtomicInline { .. }
        ) {
            let source = entry.style_source;
            let style = source.and_then(|source| self.styles.get(&source));
            if (horizontal && super::block::has_inline_size_containment(style))
                || (!horizontal && super::block::has_size_containment(style))
            {
                let style = style.cloned();
                if let Some(size) =
                    self.contained_intrinsic_size(style.as_ref(), source, horizontal)
                {
                    return size
                        + if horizontal {
                            self.intrinsic_classic_width(node)
                        } else {
                            0.0
                        };
                }
            }
        }
        // A replaced flex item (an image, video or canvas) takes its main-axis
        // intrinsic size from the replaced element's used size. Walking its
        // (empty) children would report zero, which collapsed Bing's QR image
        // to `width: 0` inside a column flex container.
        if entry.source.is_some() {
            let source = entry.source;
            let style = entry
                .style_source
                .and_then(|source| self.styles.get(&source))
                .cloned();
            // A percentage width on a replaced flex item resolves against the
            // flex container's main size, which `basis` already carries for a
            // row. Falling back to the viewport made `<img width:100%>` inside
            // a 250px card measure 1180px, and §4.5's automatic minimum then
            // kept it from shrinking, so every cover overflowed its card.
            // The block-size percentage of an intrinsically measured child
            // does not have a definite containing-block height. A definite
            // height still resolves, but a cyclic percentage must behave as
            // auto (CSS Sizing §5.2.1). Likewise a column's unknown cross
            // width is not the viewport width. The later used-size layout
            // resolves percentages against the actual containing block.
            let width_basis = horizontal.then_some(basis);
            let css_width = self.resolve_node_width(node, style.as_ref(), width_basis, source);
            let css_height = self.resolve_size_against(style.as_ref(), "height", None, source);
            if let Some(size) = self.replaced_size(source, css_width, css_height) {
                return if horizontal { size.width } else { size.height };
            }
        }
        let style = entry
            .style_source
            .and_then(|source| self.styles.get(&source))
            .cloned();
        let is_flex = matches!(
            entry.kind,
            FormattingNodeKind::BlockContainer {
                context: FormattingContextKind::Flex
            } | FormattingNodeKind::AtomicInline {
                context: FormattingContextKind::Flex
            }
        );
        // §4: absolutely positioned children are not flex items and do not
        // contribute to a flex container's intrinsic main size.
        let children: Vec<_> = entry
            .children
            .iter()
            .copied()
            .filter(|child| !self.is_out_of_flow(*child))
            .collect();
        let mut line: f32 = 0.0;
        let mut widest: f32 = 0.0;
        let mut broadest: f32 = 0.0;
        let mut total: f32 = 0.0;
        for child in children.iter().copied() {
            let child_is_atomic = self
                .formatting
                .get(child)
                .is_some_and(|node| matches!(node.kind, FormattingNodeKind::AtomicInline { .. }));
            let child_is_block = self
                .formatting
                .get(child)
                .is_some_and(|node| matches!(node.kind, FormattingNodeKind::BlockContainer { .. }));
            let child_is_flow_block = horizontal
                && !is_flex
                && child_is_block
                && self.float_side(child) == render_css::properties::Float::None;
            // An atomic inline in an inline sequence contributes its *margin
            // box*, not just its content width. The recursive walk below only
            // adds outer extras for flex items, so a row of inline-blocks with
            // `margin-right` measured as if it had no margins and wrapped
            // (Bing's scope bar).
            let child_size = if horizontal && child_is_atomic {
                if minimum {
                    self.min_content_width(child)
                } else {
                    self.atomic_outer_max_content_width(child)
                }
            } else {
                self.flex_intrinsic_size(child, horizontal, basis, depth.saturating_add(1), minimum)
            };
            let child_size = if is_flex {
                let child_node = self.formatting.get(child);
                // A direct text child has no box of its own even though its
                // style source is the flex container; adding the container's
                // padding and border here counted them twice and made an
                // auto-width `<input type=submit>` 16px wider than the same
                // text in a `<button>`.
                if child_node.is_some_and(|node| matches!(node.kind, FormattingNodeKind::Text(_))) {
                    child_size
                } else {
                    let child_source = child_node.and_then(|node| node.source);
                    let child_style = child_node
                        .and_then(|node| node.style_source)
                        .and_then(|source| self.styles.get(&source))
                        .cloned();
                    // A row's intrinsic contribution includes a flex
                    // item's preferred ratio width, not merely its content.
                    let child_size = if horizontal
                        && style
                            .as_ref()
                            .and_then(|style| style.typed("flex-direction"))
                            .is_none_or(|value| {
                                matches!(
                                    value,
                                    TypedPropertyValue::FlexDirection(
                                        FlexDirection::Row | FlexDirection::RowReverse
                                    )
                                )
                            }) {
                        self.flex_intrinsic_ratio_item_width(
                            child,
                            child_style.as_ref(),
                            basis,
                            depth,
                            minimum,
                            child_size,
                        )
                    } else {
                        child_size
                    };
                    child_size
                        + self.flex_outer_extras(
                            child_style.as_ref(),
                            horizontal,
                            basis,
                            child_source,
                        )
                }
            } else if horizontal
                && !child_is_atomic
                && self.float_side(child) != render_css::properties::Float::None
            {
                // A floated block inside an intrinsically measured flex item
                // occupies its entire margin box, not just its content width.
                // Atomic inlines already returned an outer contribution.
                // Direct flex items ignore float and take the is_flex path.
                let child_node = self.formatting.get(child);
                let child_source = child_node.and_then(|node| node.source);
                let child_style = child_node
                    .and_then(|node| node.style_source)
                    .and_then(|source| self.styles.get(&source))
                    .cloned();
                child_size + self.flex_outer_extras(child_style.as_ref(), true, basis, child_source)
            } else if child_is_flow_block {
                // A normal-flow block's outer max/min-content contribution
                // includes its padding, border and margins. Its measured
                // content width alone collapses nested display:flex controls
                // whose padding then consumes the available inner width.
                let child_node = self.formatting.get(child);
                let child_source = child_node.and_then(|node| node.source);
                let child_style = child_node
                    .and_then(|node| node.style_source)
                    .and_then(|source| self.styles.get(&source))
                    .cloned();
                child_size + self.flex_outer_extras(child_style.as_ref(), true, basis, child_source)
            } else if !horizontal {
                // A block container's intrinsic height is the sum of its
                // children's *outer* heights. A padded title line inside a
                // result row was measured without its 10px padding and 3px
                // margin, so the row's flex-basis:100% base came out 13px
                // short and the next line painted over the title.
                let child_node = self.formatting.get(child);
                let child_is_box = child_node.is_some_and(|node| {
                    !matches!(node.kind, FormattingNodeKind::Text(_)) && node.source.is_some()
                });
                if child_is_box {
                    let child_source = child_node.and_then(|node| node.source);
                    let child_style = child_node
                        .and_then(|node| node.style_source)
                        .and_then(|source| self.styles.get(&source))
                        .cloned();
                    child_size
                        + self.flex_outer_extras(child_style.as_ref(), false, basis, child_source)
                } else {
                    child_size
                }
            } else if horizontal && self.is_forced_break(child) {
                // CSS 2.1 §10.3.5: the max-content width of an inline sequence
                // is its widest line, so a forced break ends the run instead of
                // adding to it.
                widest = widest.max(line);
                line = 0.0;
                0.0
            } else {
                child_size
            };
            broadest = broadest.max(child_size);
            if child_is_flow_block {
                // In normal block flow a block starts its own line. Do not
                // sum the widths of stacked descendants as if they were
                // contiguous inline text.
                widest = widest.max(line).max(child_size);
                line = 0.0;
            } else {
                line += child_size;
            }
            total += child_size;
        }
        // A row flex container's intrinsic *height* is its tallest item, not
        // the sum of every item's height. The old `total` branch was correct
        // only when measuring the main axis: a row of 36px tabs reported
        // 216px (six tabs tall) as its content height, which inflated the
        // auto-height column that contained it.
        let flex_direction = match style
            .as_ref()
            .and_then(|style| style.typed("flex-direction"))
        {
            Some(TypedPropertyValue::FlexDirection(value)) => *value,
            _ => FlexDirection::Row,
        };
        let main_axis = is_flex
            && (matches!(
                flex_direction,
                FlexDirection::Row | FlexDirection::RowReverse
            ) == horizontal);
        let content = if !is_flex && horizontal && minimum {
            if matches!(
                entry.kind,
                FormattingNodeKind::AnonymousBlock | FormattingNodeKind::Inline
            ) {
                self.inline_sequence_min_content_width(&children, depth)
            } else {
                broadest
            }
        } else if !is_flex && horizontal {
            widest.max(line)
        } else if is_flex && !main_axis {
            broadest
        } else {
            total
        };
        let content = if main_axis {
            content
                + self.resolve_gap(
                    style.as_ref(),
                    if horizontal { "column-gap" } else { "row-gap" },
                    basis,
                    entry.source,
                ) * count_as_f32(children.len().saturating_sub(1))
        } else {
            content
        };
        // A classic forced/stable vertical gutter contributes to the box's
        // intrinsic nominal width, before width constraints are applied. The
        // final layout then carves this same gutter from the allocated width.
        // Definite width suggestions below replace the intrinsic width; they
        // must not grow the specified outer box.
        let content = if horizontal {
            content + self.intrinsic_classic_width(node)
        } else {
            content
        };
        // CSS Sizing §3.1/§4.5: intrinsic sizes honor the box's min/max
        // constraints. A `max-height:0` fallback block still has children, but
        // its own content contribution is zero; measuring the children and
        // ignoring the clamp made a Google result's hidden duplicate site line
        // inflate the auto-height flex container by its full height.
        let non_content =
            self.flex_non_margin_extras(style.as_ref(), horizontal, basis, entry.source);
        let box_sizing = match style.as_ref().and_then(|style| style.typed("box-sizing")) {
            Some(TypedPropertyValue::BoxSizing(value)) => *value,
            _ => BoxSizing::ContentBox,
        };
        let content = {
            if horizontal {
                // CSS Sizing §3.1: intrinsic sizes honor min/max constraints on
                // both axes. Only the block axis used to be clamped, so a
                // `max-width:500px` search box still contributed its unclamped
                // input width to a `flex-grow:1` header item and pushed the
                // whole header off the viewport.
                self.apply_min_max_width(
                    style.as_ref(),
                    content,
                    Some(basis),
                    entry.source,
                    non_content,
                    box_sizing,
                    None,
                )
            } else {
                self.apply_min_max_height(
                    style.as_ref(),
                    content,
                    content,
                    self.options.viewport.height,
                    false,
                    entry.source,
                    non_content,
                    box_sizing,
                )
            }
        };
        let property = if horizontal { "width" } else { "height" };
        // Intrinsic sizing normally treats percentage-dependent sizes as auto:
        // the percentage basis would itself depend on content (CSS Sizing §5).
        // The exception is §4.5's automatic minimum size: its specified size
        // suggestion is the item's used preferred size, and a percentage width
        // resolves against the flex container's definite main size. Without
        // that cap a `width:100%` carousel slide measured its image's intrinsic
        // 1180px, and the automatic minimum then blew the slide up to 1180px
        // inside a 520px column. A definite (non-percentage) size still caps
        // both measurements, so §4.5's "however wide its contents are" holds.
        let percentage_suggestion = (minimum && horizontal).then_some(basis);
        let specified = if horizontal {
            self.resolve_node_width(node, style.as_ref(), percentage_suggestion, entry.source)
        } else {
            self.resolve_size_against(
                style.as_ref(),
                property,
                percentage_suggestion,
                entry.source,
            )
        };
        match specified {
            // The specified size suggestion is an outer size under
            // `box-sizing: border-box`; this function returns a content size,
            // and the caller adds the padding and border back. Returning the
            // border-box width here made the automatic minimum 30px too large
            // (and a definite-size flex item 30px too wide).
            Some(specified) => {
                let specified = self.flex_basis_content_box(
                    style.as_ref(),
                    specified,
                    horizontal,
                    basis,
                    entry.source,
                );
                let specified = if horizontal {
                    self.apply_min_max_width(
                        style.as_ref(),
                        specified,
                        Some(basis),
                        entry.source,
                        non_content,
                        box_sizing,
                        None,
                    )
                } else {
                    specified
                };
                let width_is_percentage = horizontal
                    && matches!(
                        style.as_ref().and_then(|style| style.typed("width")),
                        Some(TypedPropertyValue::Size(Size::LengthPercentage(value)))
                            if length_depends_on_percentage(value)
                    );
                if minimum && width_is_percentage {
                    // Flexbox §4.5: the automatic minimum is the smaller of
                    // the specified size suggestion (the percentage's used
                    // size) and the content size suggestion. Taking the
                    // specified size alone kept a `width:100%` header column
                    // from shrinking beside its fixed-width sibling; taking
                    // the content size alone would drop the definite size of
                    // a fixed-width box from its min-content contribution.
                    content.min(specified)
                } else {
                    specified
                }
            }
            None => content,
        }
    }

    /// A definite cross size transfers through the preferred aspect ratio
    /// of a flex item (CSS Sizing 4 §4.2 and Flexbox §9.2). Keep the
    /// automatic minimum when non-scrollable content needs more room.
    fn flex_intrinsic_ratio_item_width(
        &mut self,
        node: FormattingNodeId,
        style: Option<&ComputedStyle>,
        basis: f32,
        depth: usize,
        minimum: bool,
        content: f32,
    ) -> f32 {
        let Some(style) = style else { return content };
        if !self.flex_cross_is_auto(node, "width")
            || !matches!(
                style.typed("aspect-ratio"),
                Some(TypedPropertyValue::AspectRatio(AspectRatio::Ratio(_)))
            )
            || !matches!(
                style.typed("flex-basis"),
                None | Some(TypedPropertyValue::FlexBasis(
                    FlexBasis::Auto | FlexBasis::Content
                ))
            )
            || matches!(
                style.typed("min-height"),
                Some(TypedPropertyValue::Size(
                    Size::MinContent | Size::MaxContent
                ))
            )
            || matches!(
                style.typed("max-height"),
                Some(TypedPropertyValue::MaxSize(MaxSize::Size(
                    Size::MinContent | Size::MaxContent
                )))
            )
        {
            return content;
        }
        let source = self.formatting.get(node).and_then(|entry| entry.source);
        let Some(height) = self.resolve_size_against(Some(style), "height", None, source) else {
            // A cyclic percent height remains auto in intrinsic sizing.
            return content;
        };
        let Some(ratio) = self.flex_ratio(Some(style), basis, source) else {
            return content;
        };
        let block_edges = self.flex_non_margin_extras(Some(style), false, basis, source);
        let sizing = match style.typed("box-sizing") {
            Some(TypedPropertyValue::BoxSizing(sizing)) => *sizing,
            _ => BoxSizing::ContentBox,
        };
        let height = self.flex_basis_content_box(Some(style), height, false, basis, source);
        let height = self.apply_min_max_height(
            Some(style),
            height,
            height,
            0.0,
            false,
            source,
            block_edges,
            sizing,
        );
        let preferred = ratio.transfer(height, true);
        if !preferred.is_finite() {
            return content;
        }
        let (x, y) = super::block::overflow_axes(Some(style));
        let automatic_minimum = style
            .typed("min-width")
            .is_none_or(|value| matches!(value, TypedPropertyValue::Size(Size::Auto)))
            && matches!(x, Overflow::Visible | Overflow::Clip)
            && matches!(y, Overflow::Visible | Overflow::Clip);
        let preferred = if automatic_minimum && content > preferred {
            let minimum_content = if minimum {
                content
            } else {
                self.flex_intrinsic_size(node, true, basis, depth.saturating_add(1), true)
            };
            preferred.max(minimum_content)
        } else {
            preferred
        };
        let inline_edges = self.flex_non_margin_extras(Some(style), true, basis, source);
        self.apply_min_max_width(
            Some(style),
            preferred,
            Some(basis),
            source,
            inline_edges,
            sizing,
            None,
        )
    }

    #[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
    fn flex_wrap_trim(
        &mut self,
        style: Option<&ComputedStyle>,
        source: Option<NodeId>,
        basis: f32,
        trim: MarginTrim,
        horizontal: bool,
        reverse: bool,
        rtl: bool,
    ) -> (f32, f32) {
        if trim == MarginTrim::default() {
            return (0.0, 0.0);
        }
        let mut edge = |edge, name| {
            if trim.contains(edge) {
                self.resolve_edge(style, name, basis, source)
            } else {
                0.0
            }
        };
        let (start, end) = if horizontal {
            (
                edge(
                    MarginTrim::INLINE_START,
                    if rtl { "margin-right" } else { "margin-left" },
                ),
                edge(
                    MarginTrim::INLINE_END,
                    if rtl { "margin-left" } else { "margin-right" },
                ),
            )
        } else {
            (
                edge(MarginTrim::BLOCK_START, "margin-top"),
                edge(MarginTrim::BLOCK_END, "margin-bottom"),
            )
        };
        if reverse { (end, start) } else { (start, end) }
    }

    pub(super) fn flex_outer_extras(
        &mut self,
        style: Option<&ComputedStyle>,
        horizontal: bool,
        basis: f32,
        source: Option<NodeId>,
    ) -> f32 {
        let margins = if horizontal {
            ["margin-left", "margin-right"]
        } else {
            ["margin-top", "margin-bottom"]
        };
        margins
            .iter()
            .map(|property| self.resolve_edge(style, property, basis, source))
            .sum::<f32>()
            + self.flex_non_margin_extras(style, horizontal, basis, source)
    }

    pub(super) fn flex_non_margin_extras(
        &mut self,
        style: Option<&ComputedStyle>,
        horizontal: bool,
        basis: f32,
        source: Option<NodeId>,
    ) -> f32 {
        let padding = if horizontal {
            ["padding-left", "padding-right"]
        } else {
            ["padding-top", "padding-bottom"]
        };
        let mut total = padding
            .iter()
            .map(|property| self.resolve_edge(style, property, basis, source).max(0.0))
            .sum::<f32>();
        let borders = if horizontal {
            ["border-left-width", "border-right-width"]
        } else {
            ["border-top-width", "border-bottom-width"]
        };
        total += borders
            .iter()
            .map(|property| self.resolve_border(style, property, basis, source))
            .sum::<f32>();
        total
    }

    pub(super) fn flex_basis_content_box(
        &mut self,
        style: Option<&ComputedStyle>,
        specified: f32,
        horizontal: bool,
        basis: f32,
        source: Option<NodeId>,
    ) -> f32 {
        if matches!(
            style.and_then(|style| style.typed("box-sizing")),
            Some(TypedPropertyValue::BoxSizing(BoxSizing::BorderBox))
        ) {
            (specified - self.flex_non_margin_extras(style, horizontal, basis, source)).max(0.0)
        } else {
            specified
        }
    }

    fn flex_column_widths(
        &mut self,
        item: &FlexItem,
        style: Option<&ComputedStyle>,
        available: f32,
        align: AlignItems,
        rtl: bool,
    ) -> (f32, f32) {
        let node = item.node;
        let source = item.source;
        let (start, end) =
            self.flex_wrap_trim(style, source, available, item.trim, true, false, rtl);
        let extras = self.flex_outer_extras(style, true, available, source) - start - end;
        let outer = if align == AlignItems::Stretch && self.flex_cross_is_auto(node, "width") {
            available
        } else {
            let border_box = matches!(
                style.and_then(|style| style.typed("box-sizing")),
                Some(TypedPropertyValue::BoxSizing(BoxSizing::BorderBox))
            );
            match self.resolve_node_width(node, style, Some(available), source) {
                // A specified width is already the outer size under
                // `box-sizing: border-box`; adding the padding and border a
                // second time turns a 100%-wide item into 100% + extras.
                Some(width) if border_box => width,
                Some(width) => width + extras,
                None => {
                    // CSS Flexbox §9.4.8: an auto cross size is the fit-content
                    // size, `min(max-content, max(min-content, available))`.
                    // Without the min-content floor the clamp is a bare
                    // `min`, and an item whose longest unbreakable run is wider
                    // than the flex line comes out narrower than that run and
                    // wraps inside itself instead of overflowing the line. The
                    // clamp is also what keeps a non-stretch item of an
                    // `align-items:center` column from keeping its full
                    // max-content width and being centered into negative
                    // coordinates (zhihu signin card).
                    let available = (available - extras).max(0.0);
                    f32::min(
                        self.intrinsic_flex_size(node, true, available, 0),
                        self.flex_intrinsic_size(node, true, available, 0, true)
                            .max(available),
                    ) + extras
                }
            }
        };
        (outer, (outer - extras).max(0.0))
    }

    pub(super) fn flex_basis_is_auto(style: Option<&ComputedStyle>) -> bool {
        matches!(
            style.and_then(|style| style.typed("flex-basis")),
            Some(TypedPropertyValue::FlexBasis(FlexBasis::Auto)) | None
        )
    }

    pub(super) fn margin_is_auto(style: Option<&ComputedStyle>, property: &str) -> bool {
        matches!(
            style.and_then(|style| style.typed(property)),
            Some(TypedPropertyValue::Margin(AutoLengthPercentage::Auto))
        )
    }

    pub(super) fn flex_cross_is_auto(&self, node: FormattingNodeId, property: &str) -> bool {
        let style = self
            .formatting
            .get(node)
            .and_then(|node| node.style_source)
            .and_then(|source| self.styles.get(&source));
        matches!(
            style.and_then(|style| style.typed(property)),
            Some(TypedPropertyValue::Size(Size::Auto)) | None
        )
    }
}

/// CSS Flexbox §8.1: auto margins on the cross axis absorb the free space
/// before `align-self` is applied, so they override the alignment.
fn aligned_cross_offset(
    align: AlignItems,
    line_cross: f32,
    item_cross: f32,
    auto_before: bool,
    auto_after: bool,
) -> f32 {
    if !auto_before && !auto_after {
        return align_offset(align, line_cross, item_cross);
    }
    let free = (line_cross - item_cross).max(0.0);
    match (auto_before, auto_after) {
        (true, true) => free / 2.0,
        (true, false) => free,
        _ => 0.0,
    }
}

#[cfg(test)]
mod flex_ratio_tests {
    use crate::solver::tests::{find, fragment, pipeline};

    #[test]
    fn empty_ratio_items_clamp_the_automatic_minimum_to_the_specified_width() {
        for (item, expected) in [
            ("height:100px", 100.0),
            ("height:60px", 60.0),
            ("height:150px", 100.0),
            ("height:50%", 50.0),
            ("height:auto", 100.0),
            ("height:100px;min-width:0", 0.0),
            ("height:100px;overflow:hidden", 0.0),
            ("height:70px;flex-basis:20px", 70.0),
        ] {
            let (parsed, _, layout) = pipeline(
                "<main><div></div></main>",
                &format!(
                    "main{{display:flex;width:0;height:100px}}div{{display:block;width:100px;aspect-ratio:1;{item}}}"
                ),
                400.0,
            );
            let rect = fragment(&layout, find(&parsed.dom, "div")).rect;
            assert!(
                (rect.size.width - expected).abs() < 0.01,
                "{item}: {rect:?}"
            );
        }
    }

    #[test]
    fn definite_cross_size_and_content_both_contribute_to_the_automatic_minimum() {
        for (direction, item, child, expected) in [
            ("row", "aspect-ratio:2", "", (160.0, 80.0)),
            ("row", "aspect-ratio:2;height:75%", "", (120.0, 60.0)),
            ("row", "aspect-ratio:2;min-width:0", "", (5.0, 80.0)),
            ("row", "aspect-ratio:2;overflow:hidden", "", (5.0, 80.0)),
            ("row", "aspect-ratio:2;align-self:start", "", (0.0, 0.0)),
            ("column", "aspect-ratio:2", "height:87px", (80.0, 87.0)),
            (
                "column",
                "aspect-ratio:2;width:75%",
                "height:87px",
                (60.0, 87.0),
            ),
            ("column", "aspect-ratio:2", "", (80.0, 40.0)),
        ] {
            let size = if direction == "row" {
                "width:5px;height:80px"
            } else {
                "width:80px;height:5px"
            };
            let (parsed, _, layout) = pipeline(
                "<main><section><div></div></section></main>",
                &format!(
                    "main{{display:flex;flex-direction:{direction};{size}}}section{{display:block;{item}}}div{{display:block;{child}}}"
                ),
                400.0,
            );
            let rect = fragment(&layout, find(&parsed.dom, "section")).rect;
            assert_eq!(
                (rect.size.width, rect.size.height),
                expected,
                "{direction} {item}"
            );
        }
    }

    #[test]
    fn row_ratio_uses_the_preferred_sizing_box_and_clamps_cross_limits() {
        for (ratio, expected) in [("4", 120.0), ("auto 4", 91.0)] {
            for (container, item) in [
                ("width:250px", "height:30px;min-width:0"),
                ("width:1px", "height:30px"),
                ("width:1px", "min-height:30px"),
                ("width:1px", "max-height:30px;height:90px"),
            ] {
                let (parsed, _, layout) = pipeline(
                    "<main><section></section></main>",
                    &format!(
                        "main{{display:flex;{container}}}section{{display:block;box-sizing:border-box;padding-left:11px;padding-top:10px;aspect-ratio:{ratio};{item}}}"
                    ),
                    400.0,
                );
                let rect = fragment(&layout, find(&parsed.dom, "section")).rect;
                assert_eq!(
                    (rect.size.width, rect.size.height),
                    (expected, 30.0),
                    "{ratio} {item}"
                );
            }
        }
    }

    #[test]
    fn floated_column_takes_the_widest_constrained_item_and_transfers_its_limits() {
        for (ratio, expected) in [("1/4", 120.0), ("auto 1/4", 91.0)] {
            let (parsed, _, layout) = pipeline(
                "<!doctype html><body><main><section id='a'><div></div></section><section id='b'></section></main></body>",
                &format!(
                    "html,body{{display:block;margin:0}}main{{display:flex;flex-direction:column;float:left;height:2px}}section{{display:block;box-sizing:border-box;padding-left:10px;padding-top:11px;aspect-ratio:{ratio}}} #a{{width:90px;max-width:30px}} #b{{min-width:27px}} div{{display:block;height:300px}}"
                ),
                400.0,
            );
            let rect = |selector| fragment(&layout, find(&parsed.dom, selector)).rect;
            assert!((rect("main").size.width - 30.0).abs() < 0.001);
            assert!((rect("#a").size.height - expected).abs() < 0.001);
            assert!((rect("#b").size.width - 30.0).abs() < 0.001);
        }
    }
}

#[cfg(test)]
mod fixed_nested_max_content_tests {
    use crate::solver::LayoutDiagnosticCode;
    use crate::solver::tests::{find, fragment, pipeline};

    #[test]
    fn nested_fixed_flex_max_content_row_and_column_are_resolved() {
        let (parsed, _, layout) = pipeline(
            "<main><section id='row'><div></div><div></div></section><section id='column'><div></div><div></div></section></main>",
            "main{display:flex;width:400px;align-items:start} section{display:flex;width:max-content;flex-shrink:0;column-gap:6px} #column{flex-direction:column} section div{width:32px;height:20px} section div:last-child{width:44px}",
            500.0,
        );
        for (selector, expected) in [("#row", 82.0), ("#column", 44.0)] {
            let owner = find(&parsed.dom, selector);
            assert!((fragment(&layout, owner).rect.size.width - expected).abs() < 0.001);
            assert!(
                !layout
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.node == Some(owner)
                        && diagnostic.code == LayoutDiagnosticCode::IntrinsicSizingNotImplemented)
            );
        }
    }

    #[test]
    fn wrapped_fixed_flex_max_content_has_independent_automatic_minimum() {
        let (parsed, _, layout) = pipeline(
            "<main><section id='auto'><div></div><div></div><div></div></section><aside></aside></main>",
            "main{display:flex;width:103px;align-items:start} section{display:flex;flex-wrap:wrap;width:max-content;align-items:start;column-gap:7px;row-gap:5px} section div{width:36px;height:22px} section div:nth-child(2){width:52px;height:24px} section div:nth-child(3){width:26px;height:16px} aside{flex:none;width:31px;height:18px}",
            500.0,
        );
        let owner = find(&parsed.dom, "#auto");
        let rect = fragment(&layout, owner).rect;
        assert!((rect.size.width - 72.0).abs() < 0.001);
        assert!((rect.size.height - 72.0).abs() < 0.001);
        assert!(
            !layout
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.node == Some(owner)
                    && diagnostic.code == LayoutDiagnosticCode::IntrinsicSizingNotImplemented)
        );
    }

    #[test]
    fn nested_fixed_flex_max_content_exclusions_keep_diagnostics() {
        let (parsed, _, layout) = pipeline(
            "<main><section id='percent'><div></div></section><section id='text'><div>abc def</div></section><section id='wrap'><div></div></section><section id='clamped'><div></div></section></main>",
            "main{display:flex;width:400px} section{display:flex;width:max-content} section div{width:40px;height:20px} #percent div{width:50%} #wrap{flex-wrap:wrap-reverse} #clamped{flex-wrap:wrap;max-width:30px}",
            500.0,
        );
        for selector in ["#percent", "#text", "#wrap", "#clamped"] {
            let owner = find(&parsed.dom, selector);
            assert!(
                layout
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.node == Some(owner)
                        && diagnostic.code == LayoutDiagnosticCode::IntrinsicSizingNotImplemented)
            );
        }
    }
}
