//! Deterministic reference layout for block and inline formatting contexts.

use crate::fragment::BoxGeometry;
use crate::fragment::FragmentId;
use crate::fragment::FragmentKind;
use crate::geometry::EdgeSizes;
use crate::geometry::{PhysicalPoint, PhysicalRect};
use crate::solver::BlockResult;
use crate::solver::FixedRelocation;
use crate::solver::FloatArea;
use crate::solver::LayoutDiagnostic;
use crate::solver::LayoutDiagnosticCode;
use crate::solver::MarginStrut;
use crate::solver::Solver;
use crate::solver::columns::ColumnFlow;
use crate::solver::flex::FlexStaticAlignment;
use crate::solver::inline::InlineTextContextSource;
use crate::solver::resolve::{is_rtl, position};
use crate::tree::FormattingContextKind;
use crate::tree::FormattingNodeId;
use crate::tree::FormattingNodeKind;
use render_css::computed::ComputedStyle;
use render_css::container::ContainerType;
use render_css::properties::AspectRatio;
use render_css::properties::BoxSizing;
use render_css::properties::Clear;
use render_css::properties::ContentVisibility;
use render_css::properties::Display;
use render_css::properties::DisplayInside;
use render_css::properties::Float;
use render_css::properties::MarginTrim;
use render_css::properties::Overflow;
use render_css::properties::Position;
use render_css::properties::Size;
use render_css::properties::TextAlign;
use render_css::properties::TypedPropertyValue;
use render_css::properties::{ScrollbarGutter, ScrollbarWidth};
use render_dom::NodeId;

use crate::scrollport::ClipMode;

/// A definite flex item height, before applying the item's min/max limits.
#[derive(Clone, Copy)]
pub(super) enum FlexHeight {
    Content(f32),
    StretchMarginBox(f32),
}

pub(super) use render_css::positioning::effective_containment;

/// HTML rendering §15: legacy alignment distributes positive over-constraint
/// in descendant block margins (unlike ordinary CSS `text-align: center`).
fn legacy_descendant_alignment(
    dom: &render_dom::Dom,
    styles: &std::collections::BTreeMap<NodeId, ComputedStyle>,
    source: Option<NodeId>,
) -> Option<TextAlign> {
    let source = source?;
    let parent = dom.parent(source)?;
    let alignment = match styles.get(&parent)?.typed("text-align") {
        Some(TypedPropertyValue::TextAlign(
            value @ (TextAlign::LegacyLeft | TextAlign::LegacyRight | TextAlign::LegacyCenter),
        )) => *value,
        _ => return None,
    };
    let render_dom::NodeKind::Element(element) = dom.node(source)?.kind() else {
        return None;
    };
    if element.namespace == render_dom::Namespace::Html
        && let Some(align) = dom.attribute(source, "align").ok().flatten()
    {
        let align = align.to_ascii_lowercase();
        let applicable = match element.local_name.as_str() {
            "div" | "td" | "th" | "tr" | "thead" | "tbody" | "tfoot" => matches!(
                align.as_str(),
                "left" | "right" | "center" | "middle" | "justify"
            ),
            "table" | "img" | "video" | "object" | "embed" => {
                matches!(align.as_str(), "left" | "right" | "center")
            }
            "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                matches!(align.as_str(), "left" | "right" | "center" | "justify")
            }
            _ => false,
        };
        if applicable {
            return None;
        }
    }
    Some(alignment)
}

fn principal_box_style_source(node: &crate::tree::FormattingNode) -> Option<NodeId> {
    // Generated principal boxes have a synthetic style key but no DOM id.
    // Anonymous wrappers may borrow it for text and must not float, clear,
    // or establish their own position.
    node.source.or_else(|| {
        node.style_source.filter(|id| {
            render_css::pseudo::is_generated_style_source(*id)
                && matches!(
                    node.kind,
                    FormattingNodeKind::BlockContainer { .. }
                        | FormattingNodeKind::AtomicInline { .. }
                )
        })
    })
}

pub(super) fn establishes_block_formatting_context(style: Option<&ComputedStyle>) -> bool {
    // CSS Containment 2 §3.3 and §3.5: layout and paint containment both make
    // the principal box an independent formatting context. CSS Conditional 5
    // §5.1 gives `container-type` the same effect through size/inline-size
    // containment. Like `overflow: hidden`, that keeps an in-flow float's
    // height inside the box instead of letting it escape into the parent flow.
    effective_containment(style).establishes_independent_formatting_context()
        || style.is_some_and(|style| ContainerType::from_style(style) != ContainerType::Normal)
        || ["overflow-x", "overflow-y"].into_iter().any(|property| {
            matches!(
                style.and_then(|style| style.typed(property)),
                Some(TypedPropertyValue::Overflow(value)) if !matches!(value, Overflow::Visible)
            )
        })
}

pub(super) fn content_visibility_hidden(style: Option<&ComputedStyle>) -> bool {
    matches!(
        style.and_then(|style| style.typed("content-visibility")),
        Some(TypedPropertyValue::ContentVisibility(
            ContentVisibility::Hidden
        ))
    )
}

/// Whether a box applies block-axis size containment.
///
/// CSS Containment 2 §3.1: `contain: size` applies size containment in both
/// axes, so the intrinsic block size is zero and an `auto` height no longer
/// grows to fit the contents. `inline-size` does not contain the block axis.
pub(super) fn has_size_containment(style: Option<&ComputedStyle>) -> bool {
    effective_containment(style).contains_size()
        || style.is_some_and(|style| ContainerType::from_style(style) == ContainerType::Size)
}

/// Whether a box applies inline-axis size containment.
///
/// Both `contain: size` and `contain: inline-size` contain the inline axis, as
/// do `container-type: size` and `container-type: inline-size`.
pub(super) fn has_inline_size_containment(style: Option<&ComputedStyle>) -> bool {
    effective_containment(style).contains_inline_size()
        || style.is_some_and(|style| ContainerType::from_style(style).supports_inline_axis())
}

/// Whether the principal box is a containing block for absolutely and fixed
/// positioned descendants. CSS Containment 2 §3.3/§3.5 give this to layout and
/// paint containment; a transform or filter also establishes one for fixed
/// positioned descendants (CSS Position 3 §2.1).
pub(super) fn establishes_positioning_containing_block(style: Option<&ComputedStyle>) -> bool {
    render_css::positioning::establishes_fixed_containing_block(style)
}

/// Whether the box establishes a fixed positioning containing block. The
/// shared predicate is also used by CSSOM View's offsetParent getter.
pub(super) fn establishes_fixed_positioning_containing_block(
    style: Option<&ComputedStyle>,
) -> bool {
    render_css::positioning::establishes_fixed_containing_block(style)
}

/// The computed `overflow-x` and `overflow-y` of a box. An absent value is
/// `visible`, which is also the initial value.
pub(super) fn overflow_axes(style: Option<&ComputedStyle>) -> (Overflow, Overflow) {
    let axis = |property: &str| match style.and_then(|style| style.typed(property)) {
        Some(TypedPropertyValue::Overflow(value)) => *value,
        _ => Overflow::Visible,
    };
    (axis("overflow-x"), axis("overflow-y"))
}

/// Resolve the classic scrollbar policy and the cross-axis computed overflow
/// values for a horizontal writing-mode element. Overlay scrollbars have zero
/// occupancy. Nothing is inferred from site names or content text.
#[derive(Clone, Copy)]
pub(super) struct ScrollbarRules {
    pub x: Overflow,
    pub y: Overflow,
    pub thickness: f32,
    stable: bool,
    mirrored: bool,
}

pub(super) fn scrollbar_rules(
    style: Option<&ComputedStyle>,
    metrics: crate::solver::ScrollbarMetrics,
) -> Option<ScrollbarRules> {
    if metrics.normal <= 0.0 && metrics.thin <= 0.0 {
        return None;
    }
    let style = style?;
    let typed = style.typed_properties();
    // The ordinary non-scroll-container path uses only its own declarations.
    let axis = |name| match typed.get(name).map(AsRef::as_ref) {
        Some(TypedPropertyValue::Overflow(value)) => *value,
        _ => Overflow::Visible,
    };
    let (mut x, mut y) = (axis("overflow-x"), axis("overflow-y"));
    if matches!(x, Overflow::Visible | Overflow::Clip)
        && matches!(y, Overflow::Visible | Overflow::Clip)
    {
        return None;
    }
    // CSS Overflow 3 §3.1: if either axis is neither visible nor clip,
    // visible computes to auto and clip computes to hidden on the other.
    let normalize = |value| match value {
        Overflow::Visible => Overflow::Auto,
        Overflow::Clip => Overflow::Hidden,
        value => value,
    };
    x = normalize(x);
    y = normalize(y);
    // overflow-x/y are physical axes regardless of the block's writing
    // mode. The current block solver does not yet reserve the logical stable
    // inline gutter for vertical modes, but a physically forced scrollbar
    // still occupies its own physical axis.
    let horizontal_writing = style
        .get("writing-mode")
        .is_none_or(|value| value.css_text().eq_ignore_ascii_case("horizontal-tb"));
    let thickness = (match style.typed("scrollbar-width") {
        Some(TypedPropertyValue::ScrollbarWidth(ScrollbarWidth::None)) => 0.0,
        Some(TypedPropertyValue::ScrollbarWidth(ScrollbarWidth::Thin)) => metrics.thin,
        _ => metrics.normal,
    } * style.effective_zoom())
    .max(0.0);
    if !thickness.is_finite() || thickness == 0.0 {
        return None;
    }
    let gutter = match typed.get("scrollbar-gutter").map(AsRef::as_ref) {
        Some(TypedPropertyValue::ScrollbarGutter(value)) => *value,
        _ => ScrollbarGutter::Auto,
    };
    Some(ScrollbarRules {
        x,
        y,
        thickness,
        stable: horizontal_writing && gutter != ScrollbarGutter::Auto,
        mirrored: horizontal_writing && gutter == ScrollbarGutter::StableBothEdges,
    })
}

/// Intrinsic widths contain unavoidable classic vertical scrollbar strips.
/// Unlike explicit used widths, intrinsic contributions need enough nominal
/// width for the content *and* the gutter. An ordinary auto scrollbar only
/// contributes once a prior complete layout pass observed vertical overflow.
/// The subsequent solver pass rebuilds all intrinsic caches and can expand
/// shrink-to-fit ancestors without assuming a cyclic gutter up front.
/// Vertical writing-mode and overlay remain governed by the physical rules.
pub(super) fn intrinsic_scrollbar_width(
    style: Option<&ComputedStyle>,
    metrics: crate::solver::ScrollbarMetrics,
    solved_vertical_auto: bool,
) -> f32 {
    let Some(rules) = scrollbar_rules(style, metrics) else {
        return 0.0;
    };
    if rules.y == Overflow::Scroll
        || (rules.y == Overflow::Auto && solved_vertical_auto)
        || (rules.stable && matches!(rules.y, Overflow::Auto | Overflow::Hidden))
    {
        rules.thickness * if rules.mirrored { 2.0 } else { 1.0 }
    } else {
        0.0
    }
}

/// Reserve forced scrollbars immediately and auto scrollbars whose solved
/// content extent overflowed on a prior pass. Stable gutters reserve the
/// inline edges even if there is no actual vertical scrollbar. These are
/// effective layout strips, independent of scrollbar painting.
fn scrollbar_gutter(
    style: Option<&ComputedStyle>,
    rtl: bool,
    metrics: crate::solver::ScrollbarMetrics,
    allocated_width: f32,
    solved: impl FnOnce() -> crate::solver::ScrollbarAxes,
) -> EdgeSizes {
    let Some(rules) = scrollbar_rules(style, metrics) else {
        return EdgeSizes::default();
    };
    let solved = solved();
    let vertical = rules.y == Overflow::Scroll
        || (rules.y == Overflow::Auto && solved.y)
        || (rules.stable && matches!(rules.y, Overflow::Auto | Overflow::Hidden));
    let horizontal = rules.x == Overflow::Scroll || (rules.x == Overflow::Auto && solved.x);
    let width = if vertical {
        rules
            .thickness
            .min(allocated_width.max(0.0) / if rules.mirrored { 2.0 } else { 1.0 })
    } else {
        0.0
    };
    EdgeSizes {
        left: if rtl || rules.mirrored { width } else { 0.0 },
        right: if !rtl || rules.mirrored { width } else { 0.0 },
        bottom: if horizontal { rules.thickness } else { 0.0 },
        ..EdgeSizes::default()
    }
}

/// CSS Overflow 3 §3.1: what a box does with content that exceeds its padding
/// box. `None` is `overflow: visible`, which neither clips nor scrolls.
///
/// The mode is the whole difference between `hidden` and `auto`: both clip, and
/// only a scrollable axis produces a scrollport. `hidden` on one axis with
/// `auto` on the other scrolls, because the axes are independent.
pub(super) fn overflow_clip_mode(style: Option<&ComputedStyle>) -> Option<ClipMode> {
    let (x, y) = overflow_axes(style);
    if matches!(x, Overflow::Visible) && matches!(y, Overflow::Visible) {
        // Paint containment clips overflowing descendants even when the
        // computed overflow is visible. Register a non-scrolling clip so
        // CSSOM still sees its own descendant extent, but enclosing scroll
        // areas and hit testing do not include hidden overflow.
        return effective_containment(style)
            .has_paint_containment()
            .then_some(ClipMode::Clip);
    }
    let scrollable = [x, y]
        .into_iter()
        .any(|value| matches!(value, Overflow::Auto | Overflow::Scroll));
    Some(if scrollable {
        ClipMode::Scrollport
    } else {
        ClipMode::Clip
    })
}

pub(super) fn float_band(
    floats: &[FloatArea],
    y: f32,
    mut left: f32,
    mut right: f32,
) -> (f32, f32) {
    for area in floats
        .iter()
        .filter(|area| area.rect.origin.y <= y && area.rect.bottom() > y)
    {
        match area.side {
            Float::Left => left = left.max(area.rect.right()),
            Float::Right => right = right.min(area.rect.origin.x),
            _ => {}
        }
    }
    (left, right.max(left))
}

pub(super) fn inline_float_band(
    floats: &[FloatArea],
    containing: PhysicalRect,
    y: &mut f32,
    line_height: f32,
    minimum_width: f32,
) -> (f32, f32) {
    loop {
        let (left, right) = float_line_band(
            floats,
            *y,
            line_height,
            containing.origin.x,
            containing.right(),
        );
        let active = floats
            .iter()
            .any(|area| area.rect.origin.y < *y + line_height && area.rect.bottom() > *y);
        if right - left >= minimum_width && right > left || !active {
            return (left, right);
        }
        let Some(next_y) = floats
            .iter()
            .filter(|area| area.rect.origin.y < *y + line_height && area.rect.bottom() > *y)
            .map(|area| area.rect.bottom())
            .min_by(f32::total_cmp)
        else {
            return (left, right);
        };
        if next_y <= *y {
            return (left, right);
        }
        *y = next_y;
    }
}

pub(super) fn float_line_band(
    floats: &[FloatArea],
    y: f32,
    line_height: f32,
    mut left: f32,
    mut right: f32,
) -> (f32, f32) {
    for area in floats
        .iter()
        .filter(|area| area.rect.origin.y < y + line_height && area.rect.bottom() > y)
    {
        match area.side {
            Float::Left => left = left.max(area.rect.right()),
            Float::Right => right = right.min(area.rect.origin.x),
            _ => {}
        }
    }
    (left.min(right), right.max(left))
}

impl Solver<'_> {
    /// The unavoidable physical width for an intrinsically measured scroll
    /// container. Synthetic anonymous boxes, replaced elements, tables and
    /// viewport-propagated overflow are not inner classic scroll containers.
    pub(super) fn intrinsic_classic_width(&self, node: FormattingNodeId) -> f32 {
        let Some(entry) = self.formatting.get(node) else {
            return 0.0;
        };
        if !matches!(
            entry.kind,
            FormattingNodeKind::BlockContainer { .. } | FormattingNodeKind::AtomicInline { .. }
        ) {
            return 0.0;
        }
        let Some(source) = entry.source else {
            return 0.0;
        };
        let style = entry
            .style_source
            .and_then(|source| self.styles.get(&source));
        let solved_vertical_auto = self.solved_scrollbars.get(&node).is_some_and(|axes| axes.y);
        let width =
            intrinsic_scrollbar_width(style, self.options.scrollbar_metrics, solved_vertical_auto);
        if width <= 0.0
            || self.overflow_is_propagated(source)
            || self.replaced_size(Some(source), None, None).is_some()
            || self.is_table(node)
        {
            0.0
        } else {
            width
        }
    }

    /// CSS Sizing 4 §5.2: when size containment applies, the explicit
    /// intrinsic fallback substitutes for the box's contents on that axis.
    /// The remembered-size branch of `auto` requires the separate viewport
    /// lifecycle observer; until a remembered size exists the fallback is used.
    pub(super) fn contained_intrinsic_size(
        &mut self,
        style: Option<&ComputedStyle>,
        source: Option<NodeId>,
        horizontal: bool,
    ) -> Option<f32> {
        let contained = if horizontal {
            has_inline_size_containment(style)
        } else {
            has_size_containment(style)
        };
        if !contained {
            return None;
        }
        let property = if horizontal {
            "contain-intrinsic-width"
        } else {
            "contain-intrinsic-height"
        };
        let value = match style.and_then(|style| style.typed(property)) {
            Some(TypedPropertyValue::ContainIntrinsicSize(size)) => size.length.as_ref(),
            _ => None,
        };
        Some(value.map_or(0.0, |value| {
            self.resolve_length(value, 0.0, source, property).max(0.0)
        }))
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "containing-block rectangles and their directions are independent geometry inputs"
    )]
    pub(super) fn layout_block_like(
        &mut self,
        node_id: FormattingNodeId,
        containing: PhysicalRect,
        containing_rtl: bool,
        positioning_containing: PhysicalRect,
        positioning_containing_rtl: bool,
        margin_box_y: f32,
        depth: usize,
        containing_height_definite: bool,
        flex_static_alignment: Option<FlexStaticAlignment>,
    ) -> Option<BlockResult> {
        if depth > self.options.limits.max_depth {
            self.diagnostics.push(LayoutDiagnostic {
                node: self.source(node_id),
                code: LayoutDiagnosticCode::DepthLimit,
                message: "layout depth limit exceeded".to_owned(),
            });
            return None;
        }
        let node = self.formatting.get(node_id)?.clone();
        match node.kind {
            FormattingNodeKind::AnonymousBlock
            | FormattingNodeKind::Inline
            | FormattingNodeKind::Text(_) => self.layout_anonymous_block(
                node_id,
                containing,
                containing_rtl,
                positioning_containing,
                positioning_containing_rtl,
                margin_box_y,
                depth,
                containing_height_definite.then_some(containing.size.height),
            ),
            FormattingNodeKind::BlockContainer { context } => {
                if !matches!(
                    context,
                    FormattingContextKind::Block
                        | FormattingContextKind::Flex
                        | FormattingContextKind::Grid
                        | FormattingContextKind::Table
                ) {
                    self.diagnostics.push(LayoutDiagnostic {
                        node: node.source,
                        code: LayoutDiagnosticCode::FormattingContextNotImplemented,
                        message: format!(
                            "{context:?} formatting currently uses the block reference path"
                        ),
                    });
                }
                self.layout_block_with_containing_height(
                    node_id,
                    containing,
                    containing_rtl,
                    positioning_containing,
                    positioning_containing_rtl,
                    margin_box_y,
                    depth,
                    None,
                    containing_height_definite,
                    true,
                    None,
                    flex_static_alignment,
                    render_css::properties::MarginTrim::default(),
                )
            }
            FormattingNodeKind::AtomicInline { .. } => self.layout_block_with_containing_height(
                node_id,
                containing,
                containing_rtl,
                positioning_containing,
                positioning_containing_rtl,
                margin_box_y,
                depth,
                None,
                containing_height_definite,
                true,
                None,
                flex_static_alignment,
                render_css::properties::MarginTrim::default(),
            ),
            FormattingNodeKind::Root => None,
        }
    }

    #[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
    pub(super) fn layout_block_with_containing_height(
        &mut self,
        node_id: FormattingNodeId,
        containing: PhysicalRect,
        containing_rtl: bool,
        positioning_containing: PhysicalRect,
        positioning_containing_rtl: bool,
        margin_box_y: f32,
        depth: usize,
        forced_content_width: Option<f32>,
        containing_height_definite: bool,
        collapse_children: bool,
        forced_height: Option<FlexHeight>,
        flex_static_alignment: Option<FlexStaticAlignment>,
        trim: MarginTrim,
    ) -> Option<BlockResult> {
        self.layout_block_with_inherited_floats(
            node_id,
            containing,
            containing_rtl,
            positioning_containing,
            positioning_containing_rtl,
            margin_box_y,
            depth,
            forced_content_width,
            containing_height_definite,
            collapse_children,
            forced_height,
            flex_static_alignment,
            trim,
            &[],
        )
    }

    // Keep the CSS block constraint algorithm in specification order so each
    // sizing and auto-margin step remains directly auditable against CSS 2.
    #[allow(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        clippy::fn_params_excessive_bools,
        reason = "the bools are independent direction, height-definiteness and margin-collapsing inputs"
    )]
    fn layout_block_with_inherited_floats(
        &mut self,
        node_id: FormattingNodeId,
        containing: PhysicalRect,
        containing_rtl: bool,
        positioning_containing: PhysicalRect,
        positioning_containing_rtl: bool,
        margin_box_y: f32,
        depth: usize,
        forced_content_width: Option<f32>,
        containing_height_definite: bool,
        // Whether this box's margins may collapse with its in-flow children.
        // Flex items, grid items, floats, absolutely positioned boxes and
        // table cells establish independent formatting contexts and pass
        // `false` (CSS 2.1 §8.3.1, Flexbox §4, Grid §6).
        collapse_children: bool,
        forced_height: Option<FlexHeight>,
        // Direct out-of-flow children of a flex container use its content-box
        // alignment for auto insets, not the ancestor positioning CB.
        flex_static_alignment: Option<FlexStaticAlignment>,
        trim: MarginTrim,
        inherited_floats: &[FloatArea],
    ) -> Option<BlockResult> {
        if depth > self.options.limits.max_depth {
            self.diagnostics.push(LayoutDiagnostic {
                node: self.source(node_id),
                code: LayoutDiagnosticCode::DepthLimit,
                message: "layout depth limit exceeded".to_owned(),
            });
            return None;
        }
        let node = self.formatting.get(node_id)?.clone();
        let style = node
            .style_source
            .and_then(|source| self.styles.get(&source));
        if node.style_source.is_some() && style.is_none() {
            self.diagnostics.push(LayoutDiagnostic {
                node: node.source,
                code: LayoutDiagnosticCode::MissingComputedStyle,
                message: "formatting box has no computed style".to_owned(),
            });
        }
        let position = position(style);
        let out_of_flow = matches!(position, Position::Absolute | Position::Fixed);
        // CSS Writing Modes 3 §2.1: `direction` is inherited and is the
        // inline-axis start edge of this box's own contents. It also becomes
        // the containing-block direction of every child laid out inside it.
        let self_rtl = is_rtl(style);
        // CSS Containment 2 §3.3/§3.5: layout and paint containment each make
        // the principal box a containing block for absolutely and fixed
        // positioned descendants. `container-type` only establishes an
        // independent formatting context and size containment; it does not
        // create a positioning containing block.
        // The static containing-block creators are the same for absolute and
        // fixed positioning. Compute the shared predicate once per block.
        let establishes_fixed_containing = establishes_fixed_positioning_containing_block(style);
        let positioning_contained = establishes_fixed_containing;
        let saved_fixed_containing = self.fixed_positioning_containing;
        // CSS 2 §10.3.7/§10.6.4: with `left`/`top` auto, the used inset is the
        // box's *static position* - where it would have been in normal flow.
        // That position comes from the parent's formatting context (its
        // content edge and the flow cursor), not from the padding box of the
        // positioned ancestor that supplies percentage and inset bases. An
        // in-flow cursor already lives in the parent's coordinate space, so
        // keep it across the containing-block substitution below.
        let static_position_y = margin_box_y;
        let static_position_rect = containing;
        let static_position_rtl = containing_rtl;
        let (containing, containing_rtl, containing_height_definite) = match position {
            // A fixed box resolves against the nearest transform/containment
            // ancestor's padding box, or the initial containing block. The
            // latter takes the root element's direction (CSS 2 §10.1).
            Position::Fixed => self.fixed_positioning_containing.map_or(
                (
                    self.initial_containing_rect,
                    self.initial_containing_rtl,
                    true,
                ),
                |(rect, rtl, _)| (rect, rtl, true),
            ),
            Position::Absolute => (positioning_containing, positioning_containing_rtl, true),
            _ => (containing, containing_rtl, containing_height_definite),
        };
        let margin_box_y = if out_of_flow {
            static_position_y
        } else {
            margin_box_y
        };

        let basis = containing.size.width;
        let context = match &node.kind {
            FormattingNodeKind::BlockContainer { context }
            | FormattingNodeKind::AtomicInline { context } => *context,
            _ => FormattingContextKind::Block,
        };
        // §17.6.2.1: in the collapsed model the table's own border is what
        // survives the conflict on the outer grid lines, so it has to be
        // resolved before the edges and the `non_content` below are read.
        // Sizing against the *declared* border and collapsing the box's edges
        // afterwards leaves the grid wider than the table it sits in.
        if context == FormattingContextKind::Table && forced_content_width.is_none() {
            self.resolve_table_edge_rules_before_sizing(node_id, style, basis);
        }
        let mut margin_left = self.resolve_auto_edge(style, "margin-left", basis, node.source);
        let mut margin_right = self.resolve_auto_edge(style, "margin-right", basis, node.source);
        let (start, end) = if containing_rtl {
            (&mut margin_right, &mut margin_left)
        } else {
            (&mut margin_left, &mut margin_right)
        };
        if trim.contains(MarginTrim::INLINE_START) {
            *start = crate::solver::AutoEdge::default();
        }
        if trim.contains(MarginTrim::INLINE_END) {
            *end = crate::solver::AutoEdge::default();
        }
        let authored_inline_margins = (margin_left.value, margin_right.value);
        let margin_top = if trim.contains(MarginTrim::BLOCK_START) {
            0.0
        } else {
            self.resolve_edge(style, "margin-top", basis, node.source)
        };
        let margin_bottom = if trim.contains(MarginTrim::BLOCK_END) {
            0.0
        } else {
            self.resolve_edge(style, "margin-bottom", basis, node.source)
        };
        let (border, mut padding) = self.resolve_box_edges(style, basis, node.source);
        let forced_content_height = forced_height.map(|height| match height {
            FlexHeight::Content(value) => value,
            FlexHeight::StretchMarginBox(value) => {
                (value - margin_top - margin_bottom - padding.vertical() - border.vertical())
                    .max(0.0)
            }
        });
        let box_sizing = match style.and_then(|style| style.typed("box-sizing")) {
            Some(TypedPropertyValue::BoxSizing(value)) => *value,
            _ => BoxSizing::ContentBox,
        };

        let non_content = padding.horizontal() + border.horizontal();
        let fixed_margins = margin_left.value + margin_right.value;
        let left = self.resolve_inset(style, "left", containing.size.width, node.source);
        let right = self.resolve_inset(style, "right", containing.size.width, node.source);
        // CSS Sizing 3: preferred intrinsic inline sizes describe the content
        // contribution. The fit-content keyword clamps the stretch-fit inline
        // size between min/max-content. A positioned box with explicit left
        // and right is not an auto-width stretch when it has such a preferred
        // width; its auto margins must then be solved using the used size.
        // Keep this path in used-size layout rather than recursive
        // contribution lookup. Flex containers measure their own intrinsic
        // content through the existing flex contribution algorithm.
        let css_width = if matches!(
            context,
            FormattingContextKind::Block | FormattingContextKind::Flex
        ) && forced_content_width.is_none()
            && let Some(TypedPropertyValue::Size(
                keyword @ (Size::MinContent | Size::MaxContent | Size::FitContent(None)),
            )) = style.and_then(|style| style.typed("width"))
            && self.replaced_size(node.source, None, None).is_none()
        {
            let available = (containing.size.width
                - if out_of_flow {
                    left.unwrap_or(0.0) + right.unwrap_or(0.0)
                } else {
                    0.0
                }
                - non_content
                - fixed_margins)
                .max(0.0);
            let intrinsic_used = match keyword {
                Size::MinContent | Size::MaxContent => {
                    self.intrinsic_width_limit(node_id, style, keyword)
                }
                Size::FitContent(None) => {
                    let minimum = self.intrinsic_width_limit(node_id, style, &Size::MinContent);
                    let maximum = self
                        .intrinsic_width_limit(node_id, style, &Size::MaxContent)
                        .max(minimum);
                    minimum.max(available).min(maximum)
                }
                _ => unreachable!("guarded intrinsic keyword"),
            };
            // Width call sites expect the CSS sizing box; intrinsic limits
            // above are always content-box sizes. Preserve the ordinary
            // border-box conversion and min/max clamping below.
            Some(
                intrinsic_used
                    + if box_sizing == BoxSizing::BorderBox {
                        non_content
                    } else {
                        0.0
                    },
            )
        } else {
            self.resolve_node_width(node_id, style, Some(basis), node.source)
        };
        // CSS 2 §10.5: against an indefinite containing height a percentage
        // height computes to `auto`; it must never resolve against the
        // tentative 0 used value of a content-sized parent.
        let css_height = self.resolve_size_against(
            style,
            "height",
            containing_height_definite.then_some(containing.size.height),
            node.source,
        );
        // A raster has physical pixel dimensions, not necessarily CSS
        // natural dimensions. A ratio-only SVG in normal block flow uses
        // its definite containing width (CSS 2.1 §10.3.4, §10.6.2) when
        // both natural sizes are absent. Ignore only the winning synthetic
        // viewBox hints for this sizing operation, never shared computed CSS.
        let natural = if self.svg_block_ratios.is_some()
            && !out_of_flow
            && forced_content_width.is_none()
            && forced_content_height.is_none()
            && context == FormattingContextKind::Block
        {
            node.source
                .and_then(|source| self.svg_block_ratios?.get(&source).copied())
                .and_then(|ratio| {
                    let style = style?;
                    let width = if style.dimension_has_presentational_hint("width") {
                        None
                    } else {
                        css_width
                    };
                    let height = if style.dimension_has_presentational_hint("height") {
                        None
                    } else {
                        css_height
                    };
                    let width_used = width
                        .or_else(|| height.map(|height| height * ratio))
                        .unwrap_or(basis);
                    let height_used = height.unwrap_or(width_used / ratio);
                    (ratio.is_finite()
                        && ratio > 0.0
                        && width_used.is_finite()
                        && width_used > 0.0
                        && height_used.is_finite()
                        && height_used > 0.0
                        && width_used <= 1_000_000.0
                        && height_used <= 1_000_000.0)
                        .then_some((
                            width,
                            height,
                            crate::geometry::PhysicalSize {
                                width: width_used,
                                height: height_used,
                            },
                        ))
                })
        } else {
            None
        };
        let (css_width, css_height, replaced_size) = natural.map_or_else(
            || {
                (
                    css_width,
                    css_height,
                    self.replaced_size(node.source, css_width, css_height),
                )
            },
            |(width, height, size)| (width, height, Some(size)),
        );
        let specified_width = css_width.or(replaced_size.map(|size| size.width));
        let positioned_content_width = if out_of_flow && specified_width.is_none() {
            left.zip(right).map(|(left, right)| {
                (containing.size.width
                    - left
                    - right
                    - non_content
                    - margin_left.value
                    - margin_right.value)
                    .max(0.0)
            })
        } else {
            None
        };
        // CSS 2.1 §10.3.7: when left, width and right are all `auto`, the used
        // left is the static position and the width is shrink-to-fit. Requiring
        // a definite inset here stretched such a box to its containing block
        // (Bing's 国内版/国际版 switch became 955px wide instead of 160px).
        // §10.3.5's shrink-to-fit is
        // `min(max(preferred minimum width, available width), preferred width)`,
        // so the min-content floor keeps the box as wide as its longest
        // unbreakable content even when the static position leaves no room
        // (an out-of-flow inline inside a zero-width shrink-to-fit parent).
        let shrink_to_fit_width =
            if out_of_flow && specified_width.is_none() && positioned_content_width.is_none() {
                let available = (containing.size.width
                    - left.or(right).unwrap_or(0.0)
                    - non_content
                    - fixed_margins)
                    .max(0.0);
                let preferred = self.max_content_width(node_id);
                let preferred_minimum = self.min_content_width(node_id);
                Some(preferred.min(preferred_minimum.max(available)))
            } else {
                None
            };
        let parent_forced_width = forced_content_width.is_some();
        let forced_content_width = forced_content_width.or(positioned_content_width);
        let mut content_width = forced_content_width.unwrap_or_else(|| {
            specified_width.map_or_else(
                || {
                    shrink_to_fit_width.unwrap_or_else(|| {
                        (containing.size.width - non_content - fixed_margins).max(0.0)
                    })
                },
                |width| match (css_width.is_some(), box_sizing) {
                    (true, BoxSizing::BorderBox) => (width - non_content).max(0.0),
                    _ => width,
                },
            )
        });
        content_width = self.apply_min_max_width(
            style,
            content_width,
            Some(basis),
            node.source,
            non_content,
            box_sizing,
            Some(node_id),
        );
        if context == FormattingContextKind::Table && forced_content_width.is_none() {
            // CSS 2.1 §17.5.2.2 and §17.5.2.5: a `display: table` box is sized
            // by the table algorithm, which shrink-to-fits its columns when the
            // width is `auto` and grows an over-constrained table to fit them.
            // Resolving it here means the fragment, the containing block of the
            // table's positioned descendants and its columns all use one width.
            content_width =
                self.table_content_width(node_id, style, content_width, specified_width.is_some());
        }

        // CSS 2.2 §10.4: if min/max-width changes the provisional
        // width, solve the horizontal constraint again using that width.
        // An absolutely positioned auto width with both definite insets
        // initially treats auto margins as zero, but a size cap/floor
        // changes that equation just like a specified width. Keep genuine
        // parent-forced flex/grid sizes on their original margin path.
        let positioned_width_clamped = !parent_forced_width
            && positioned_content_width
                .is_some_and(|width| width.to_bits() != content_width.to_bits());
        if parent_forced_width || (positioned_content_width.is_some() && !positioned_width_clamped)
        {
            margin_left.value = if margin_left.auto {
                0.0
            } else {
                margin_left.value
            };
            margin_right.value = if margin_right.auto {
                0.0
            } else {
                margin_right.value
            };
        } else if out_of_flow
            && ((specified_width.is_none() && !positioned_width_clamped)
                || (flex_static_alignment.is_some() && (left.is_none() || right.is_none())))
        {
            // An auto width or a flex static-position axis resolves auto side
            // margins to zero; a fixed margin
            // still places the box at its static position (§10.3.7).
            if margin_left.auto {
                margin_left.value = 0.0;
            }
            if margin_right.auto {
                margin_right.value = 0.0;
            }
        } else if out_of_flow {
            // CSS 2 §10.3.7: with a definite width, auto margins absorb the
            // space left by both definite insets; otherwise auto margins are
            // zero and the auto inset resolves from the constraint equation
            // (handled by the out-of-flow anchor below). The in-flow
            // over-constrained margin adjustment must not run here.
            let definite_insets = left.unwrap_or(0.0) + right.unwrap_or(0.0);
            let remaining = containing.size.width
                - definite_insets
                - content_width
                - non_content
                - margin_left.value
                - margin_right.value;
            match (margin_left.auto, margin_right.auto) {
                (true, true) if remaining >= 0.0 => {
                    margin_left.value = remaining / 2.0;
                    margin_right.value = remaining / 2.0;
                }
                // Equal auto margins would go negative. CSS 2 §10.3.7 makes
                // the start margin zero and solves the end margin; the start
                // margin is the left one in LTR and the right one in RTL.
                (true, true) => {
                    if containing_rtl {
                        margin_right.value = 0.0;
                        margin_left.value = remaining;
                    } else {
                        margin_left.value = 0.0;
                        margin_right.value = remaining;
                    }
                }
                (true, false) => margin_left.value = remaining,
                (false, true) => margin_right.value = remaining,
                _ => {}
            }
        } else {
            let remaining = containing.size.width
                - content_width
                - non_content
                - margin_left.value
                - margin_right.value;
            let legacy_alignment = if remaining > 0.0
                && !margin_left.auto
                && !margin_right.auto
                && matches!(node.kind, FormattingNodeKind::BlockContainer { .. })
                && !matches!(
                    style.and_then(|style| style.typed("float")),
                    Some(TypedPropertyValue::Float(Float::Left | Float::Right))
                ) {
                legacy_descendant_alignment(self.dom, self.styles, node.source)
            } else {
                None
            };
            match (margin_left.auto, margin_right.auto, legacy_alignment) {
                (true, true, _) if remaining > 0.0 => {
                    margin_left.value = remaining / 2.0;
                    margin_right.value = remaining / 2.0;
                }
                (true, false, _) if remaining > 0.0 => margin_left.value = remaining,
                (false, true, _) if remaining > 0.0 => margin_right.value = remaining,
                (false, false, Some(TextAlign::LegacyLeft)) => margin_right.value += remaining,
                (false, false, Some(TextAlign::LegacyRight)) => margin_left.value += remaining,
                (false, false, Some(TextAlign::LegacyCenter)) => {
                    margin_left.value += remaining / 2.0;
                    margin_right.value += remaining / 2.0;
                }
                _ => {
                    // CSS 2.1 §10.3.3: when the box is over-constrained, the
                    // ignored margin is the one on the direction-selected
                    // side: `margin-right` in LTR and `margin-left` in RTL.
                    // Positive free space in LTR is deliberately left as
                    // empty space at the end, which is the reference solver's
                    // established geometry; RTL has to move the box to the
                    // right edge, so its used start margin absorbs the same
                    // remainder even when positive.
                    if margin_left.auto {
                        margin_left.value = 0.0;
                    }
                    if margin_right.auto {
                        margin_right.value = 0.0;
                    }
                    if containing_rtl {
                        margin_left.value += remaining;
                    } else if remaining < 0.0 {
                        margin_right.value += remaining;
                    }
                }
            }
        }

        // When both horizontal insets are auto, place an ordinary positioned
        // block at the inline-start edge of its original static-position
        // containing box. The substituted positioning containing block still
        // supplies percentage/width and explicit inset bases. Do this before
        // laying out descendants, so a viewport-fixed descendant does not get
        // translated along with a late horizontal positioning correction.
        let margin_box_x = if out_of_flow
            && left.is_none()
            && right.is_none()
            && flex_static_alignment.is_none()
        {
            if static_position_rtl {
                static_position_rect.right()
                    - (content_width + non_content + margin_left.value + margin_right.value)
            } else {
                static_position_rect.origin.x
            }
        } else {
            containing.origin.x
        };
        // Allocate the outer CSS box before carving the gutter from its
        // nominal content width. This preserves content-box and border-box
        // specified widths, auto margins, flex/grid item allocation, and
        // the outer border rectangle. Only children and scrollport shrink.
        let nominal_content_width = content_width;
        let mut scrollbar_gutter = if context == FormattingContextKind::Table {
            EdgeSizes::default()
        } else {
            scrollbar_gutter(
                style,
                self_rtl,
                self.options.scrollbar_metrics,
                content_width,
                || {
                    self.solved_scrollbars
                        .get(&node_id)
                        .copied()
                        .unwrap_or_default()
                },
            )
        };
        if (scrollbar_gutter.horizontal() > 0.0 || scrollbar_gutter.vertical() > 0.0)
            && node
                .source
                .is_some_and(|source| self.overflow_is_propagated(source))
        {
            // Root/first body overflow propagation is a viewport policy, not
            // an inner box scrollbar reservation.
            scrollbar_gutter = EdgeSizes::default();
        }
        content_width = (content_width - scrollbar_gutter.horizontal()).max(0.0);
        padding.left += scrollbar_gutter.left;
        padding.right += scrollbar_gutter.right;
        let content_x = margin_box_x + margin_left.value + border.left + padding.left;
        let mut content_y = margin_box_y + margin_top + border.top + padding.top;
        let client_x = content_x - padding.left + scrollbar_gutter.left;
        let client_width = content_width + padding.horizontal() - scrollbar_gutter.horizontal();
        let provisional_content = PhysicalRect::new(content_x, content_y, content_width, 0.0);
        let fragment = self.allocate_fragment(
            node_id,
            node.source,
            PhysicalRect::new(
                content_x - padding.left - border.left,
                content_y - padding.top - border.top,
                content_width + padding.horizontal() + border.horizontal(),
                0.0,
            ),
            FragmentKind::Box(BoxGeometry {
                margin: EdgeSizes {
                    top: margin_top,
                    right: margin_right.value,
                    bottom: margin_bottom,
                    left: margin_left.value,
                },
                border,
                padding,
                content_rect: provisional_content,
            }),
        )?;
        let flow_margins = (
            margin_left.value.max(authored_inline_margins.0),
            margin_right.value.max(authored_inline_margins.1),
        );
        if flow_margins.0 > margin_left.value || flow_margins.1 > margin_right.value {
            self.scroll_flow_inline_margins
                .insert(fragment, flow_margins);
        }
        let nominal_padding_height = padding.vertical();
        let nominal_non_content_height = nominal_padding_height + border.vertical();

        let aspect_ratio_height = (css_height.is_none() && replaced_size.is_none())
            .then(
                || match style.and_then(|style| style.typed("aspect-ratio")) {
                    Some(TypedPropertyValue::AspectRatio(AspectRatio::Ratio(ratio)))
                        if ratio.is_finite() && *ratio > 0.0 && nominal_content_width > 0.0 =>
                    {
                        Some((nominal_content_width / *ratio).max(0.0))
                    }
                    _ => None,
                },
            )
            .flatten();
        let top = self.resolve_inset(style, "top", containing.size.height, node.source);
        let bottom = self.resolve_inset(style, "bottom", containing.size.height, node.source);
        if position == Position::Fixed {
            let containing = saved_fixed_containing.map(|(_, _, fragment)| fragment);
            if let Some(containing) = containing {
                self.fixed_containing_fragments.insert(containing);
            }
            self.fixed_relocations.insert(
                fragment,
                FixedRelocation {
                    containing,
                    static_x: left.is_none() && right.is_none(),
                    static_y: top.is_none() && bottom.is_none(),
                },
            );
        }
        // CSS 2.2 §10.4 and §10.6.2: when a loaded HTML image's
        // used width is changed by a min/max-width constraint, an auto
        // height follows its intrinsic ratio from that new width. Keep a
        // definite CSS/HTML height, an author ratio, and other replaced
        // kinds on their existing paths. A dominant height constraint
        // that must transfer back to the width is a separate sizing path;
        // this step does not change the already allocated inline size.
        let constrained_image_height = replaced_size.and_then(|size| {
            let source = node.source?;
            if css_height.is_some()
                || forced_content_height.is_some()
                || self.html_image_dimension(source, "height").is_some()
                || matches!(
                    style.and_then(|style| style.typed("aspect-ratio")),
                    Some(TypedPropertyValue::AspectRatio(AspectRatio::Ratio(_)))
                )
                || !matches!(
                    self.dom.node(source).map(render_dom::Node::kind),
                    Some(render_dom::NodeKind::Element(element))
                        if element.namespace == render_dom::Namespace::Html
                            && element.local_name == "img"
                )
                || !self
                    .images
                    .and_then(|images| images.intrinsic_size_for_node(source))
                    .is_some_and(|(width, height)| width > 0 && height > 0)
            {
                return None;
            }
            let tentative_width = if css_width.is_some() && box_sizing == BoxSizing::BorderBox {
                (size.width - non_content).max(0.0)
            } else {
                size.width
            };
            if tentative_width.to_bits() == nominal_content_width.to_bits() {
                return None;
            }
            // A parent can also impose an inline size (flex/grid/inline
            // atomic allocation). Require proof that the current width is
            // exactly the author's min/max-width result before transferring it.
            let clamped_width = self.apply_min_max_width(
                style,
                tentative_width,
                Some(basis),
                Some(source),
                non_content,
                box_sizing,
                None,
            );
            if clamped_width.to_bits() != nominal_content_width.to_bits() {
                return None;
            }
            self.replaced_size(Some(source), Some(nominal_content_width), None)
                .map(|size| size.height)
        });
        let specified_content_height = forced_content_height.or_else(|| {
            css_height
                .or(constrained_image_height)
                .or(replaced_size.map(|size| size.height))
                .or(aspect_ratio_height)
                .map(|height| match (css_height.is_some(), box_sizing) {
                    (true, BoxSizing::BorderBox) => {
                        (height - padding.vertical() - border.vertical()).max(0.0)
                    }
                    _ => height,
                })
                .or_else(|| {
                    // CSS 2 §10.6.4: an absolutely positioned non-replaced box
                    // with auto height and both block insets resolves its used
                    // height before its percentage-height descendants are laid
                    // out. Resizing only after child layout leaves them at a
                    // provisional 0px basis (common in carousel overlays).
                    if out_of_flow {
                        top.zip(bottom).map(|(top, bottom)| {
                            (containing.size.height
                                - top
                                - bottom
                                - margin_top
                                - margin_bottom
                                - border.vertical()
                                - padding.vertical())
                            .max(0.0)
                        })
                    } else {
                        None
                    }
                })
        });
        // Definite constraints affect the percentage basis and flex alignment
        // before child layout. Intrinsic limits still need the final pass.
        let nominal_specified_height = specified_content_height.map(|height| {
            self.apply_min_max_height(
                style,
                height,
                height,
                containing.size.height,
                containing_height_definite,
                node.source,
                nominal_non_content_height,
                box_sizing,
            )
        });
        // The outer specified height stays fixed when the horizontal bar
        // occupies its block-end edge. For an auto height the bar instead
        // adds to the content-driven height. Cap tiny boxes before recursion.
        let horizontal_thickness = scrollbar_gutter.bottom;
        if let Some(height) = nominal_specified_height {
            scrollbar_gutter.bottom =
                horizontal_thickness.min(height.max(0.0) + nominal_padding_height);
        }
        // A tiny horizontal scrollport can consume its CSS padding without
        // increasing the outer box: reserve all visible gutter, but only the
        // nominal content height changes the effective layout padding.
        let horizontal_occupancy = nominal_specified_height
            .map_or(scrollbar_gutter.vertical(), |height| {
                scrollbar_gutter.vertical().min(height.max(0.0))
            });
        padding.bottom += horizontal_occupancy;
        if scrollbar_gutter.horizontal() > 0.0 || scrollbar_gutter.vertical() > 0.0 {
            self.scrollbar_gutters.insert(fragment, scrollbar_gutter);
            if scrollbar_gutter.bottom > horizontal_occupancy {
                self.scrollbar_padding_overlap
                    .insert(fragment, scrollbar_gutter.bottom - horizontal_occupancy);
            }
            if let Some(entry) = self.fragment_mut(fragment)
                && let FragmentKind::Box(geometry) = &mut entry.kind
            {
                geometry.padding = padding;
            }
        }
        let specified_content_height =
            nominal_specified_height.map(|height| (height - horizontal_occupancy).max(0.0));
        // A specified (or replaced) content height is definite, so in-flow
        // children may resolve percentage heights against it; a content-sized
        // parent is indefinite (CSS 2 §10.5) and only contributes a tentative
        // 0 basis that children must ignore.
        let child_containing_height = specified_content_height.unwrap_or(0.0);
        let child_containing_height_definite = specified_content_height.is_some();
        // Fixed descendants are laid out while this box's in-flow content is
        // still being sized, so install its padding box as the fixed
        // positioning containing block before recursing. The height is
        // updated once the used content height is known.
        if establishes_fixed_containing {
            self.fixed_positioning_containing = Some((
                PhysicalRect::new(
                    client_x,
                    content_y - padding.top,
                    client_width,
                    (child_containing_height + padding.vertical() - scrollbar_gutter.vertical())
                        .max(0.0),
                ),
                self_rtl,
                fragment,
            ));
        }
        let relative_offset = if position == Position::Relative {
            // CSS 2 §9.4.3: with both insets specified, `direction` decides
            // which one is ignored. In RTL the right inset wins and the left
            // one is the negative of it.
            let horizontal = match (left, right) {
                (Some(left), Some(right)) => {
                    if self_rtl {
                        -right
                    } else {
                        left
                    }
                }
                (Some(left), None) => left,
                (None, Some(right)) => -right,
                (None, None) => 0.0,
            };
            let vertical = match (top, bottom) {
                (Some(top), _) => top,
                (None, Some(bottom)) => -bottom,
                (None, None) => 0.0,
            };
            (horizontal, vertical)
        } else {
            (0.0, 0.0)
        };
        let positioned_child_containing = if position == Position::Static && !positioning_contained
        {
            // An absolute descendant may cross one or more static wrappers
            // before reaching its positioned ancestor.  During the first
            // pass an auto-height positioned ancestor has a zero provisional
            // height, while its in-flow wrapper can already have a definite
            // padding-derived height (the common `padding-top:56.25%`
            // media-cover pattern).  Carry that known height through static
            // wrappers so `height:100%` on the absolute child uses the
            // ancestor's eventual padding box instead of the provisional 0.
            // The wrapper's own margin box bottom (border/padding edges and
            // the flow cursor are known even before its children lay out)
            // bounds the ancestor's eventual padding box from below.
            let known_margin_box_bottom =
                margin_box_y + margin_top + border.vertical() + padding.vertical();
            let carried = (known_margin_box_bottom - positioning_containing.origin.y)
                .max(0.0)
                .max(positioning_containing.size.height);
            if positioning_containing.size.height <= 0.0 && carried > 0.0 {
                PhysicalRect::new(
                    positioning_containing.origin.x,
                    positioning_containing.origin.y,
                    positioning_containing.size.width,
                    carried,
                )
            } else {
                positioning_containing
            }
        } else {
            PhysicalRect::new(
                client_x,
                content_y - padding.top,
                client_width,
                specified_content_height.unwrap_or(0.0) + padding.vertical() - horizontal_occupancy,
            )
        };
        let positioned_child_containing_rtl =
            if position == Position::Static && !positioning_contained {
                positioning_containing_rtl
            } else {
                self_rtl
            };
        let content_hidden = content_visibility_hidden(style);
        let contained_block_size = self.contained_intrinsic_size(style, node.style_source, false);
        // Preserve each positioned child's original place between flow
        // children, without adding it to in-flow sizing or margin collapse.
        // The optional block-axis coordinate is filled by the ordinary block
        // flow cursor below; flex/grid/table use their existing alignment.
        let mut flow_children = Vec::new();
        let mut positioned_children = Vec::new();
        // CSS Containment 2 §4.1: hidden content produces no child fragments.
        if !content_hidden {
            for &child in &node.children {
                if self.is_out_of_flow(child) {
                    positioned_children.push((child, flow_children.len(), None::<f32>));
                } else {
                    flow_children.push(child);
                }
            }
        }
        // Vertical margin collapsing state shared by the block-flow branch.
        // A box's own top and bottom margins are replaced by the collapsed
        // groups they form with their first/last in-flow children, and an
        // empty box's strut passes through to the next sibling.
        let mut effective_top = margin_top;
        let mut effective_bottom = margin_bottom;
        let mut collapses_through = false;
        let mut establishes_bfc =
            !collapse_children || out_of_flow || !matches!(context, FormattingContextKind::Block);
        if matches!(
            style.and_then(|style| style.typed("display")),
            Some(TypedPropertyValue::Display(Display::Normal {
                inside: DisplayInside::FlowRoot,
                ..
            }))
        ) || style.is_some_and(|style| style.legacy_line_clamp().is_some())
            || establishes_block_formatting_context(style)
        {
            establishes_bfc = true;
        }
        let (mut children, auto_height) = match context {
            FormattingContextKind::Flex => {
                // An auto flex container's min-height is a lower bound,
                // not a definite preferred height. Measuring a column
                // against min-height:0 must not collapse its in-flow content
                // or turn a percentage flex basis into a definite zero.
                // Apply the floor after intrinsic line measurement, while
                // preserving alignment when a positive floor adds space.
                let minimum_height = if specified_content_height.is_none() {
                    self.apply_min_max_height(
                        style,
                        0.0,
                        0.0,
                        containing.size.height,
                        containing_height_definite,
                        node.source,
                        padding.vertical() + border.vertical(),
                        box_sizing,
                    )
                } else {
                    0.0
                };
                let flex_height = specified_content_height;
                self.layout_flex_children(
                    &flow_children,
                    PhysicalRect::new(
                        content_x,
                        content_y,
                        content_width,
                        flex_height.unwrap_or(0.0),
                    ),
                    positioned_child_containing,
                    positioned_child_containing_rtl,
                    flex_height,
                    minimum_height,
                    depth.saturating_add(1),
                    style,
                    node.source,
                )
            }
            FormattingContextKind::Grid => self.layout_grid_children(
                &flow_children,
                PhysicalRect::new(content_x, content_y, content_width, 0.0),
                positioned_child_containing,
                positioned_child_containing_rtl,
                specified_content_height,
                super::grid::GridBlockConstraints {
                    outer_basis: containing.size.height,
                    outer_basis_definite: containing_height_definite,
                    non_content: padding.vertical() + border.vertical(),
                    box_sizing,
                },
                depth.saturating_add(1),
                style,
                node.source,
            ),
            FormattingContextKind::Table => self.layout_table_children(
                node_id,
                style,
                &flow_children,
                PhysicalRect::new(content_x, content_y, content_width, 0.0),
                positioned_child_containing,
                positioned_child_containing_rtl,
                specified_content_height,
                depth.saturating_add(1),
            ),
            _ => {
                // CSS Multi-column §2: the children are laid out at the width of
                // one column, and distributed into the columns afterwards.
                let columns = self.column_geometry(style, content_width, node.source);
                let flow_width = columns.map_or(content_width, |geometry| geometry.width);
                if columns.is_some() {
                    // A multi-column container is an independent formatting
                    // context (CSS Multi-column §2), like a BFC root.
                    establishes_bfc = true;
                }
                // The column set being filled runs from `set_top`, and its children
                // are `children[set_start..]`. A spanning child starts a new set.
                let mut set_start = 0;
                let mut set_top = content_y;
                let remaining = |top: f32| {
                    specified_content_height.map(|height| (height - (top - content_y)).max(0.0))
                };
                // `cursor_y` is always the border-box bottom of the last
                // in-flow box placed. Margins that have not met their next
                // border edge yet live in `pending`, so a sibling's bottom
                // margin and the next sibling's top margin can collapse
                // without either being counted twice.
                let mut cursor_y = content_y;
                let mut pending = MarginStrut::ZERO;
                // CSS Box 4: trim the adjoining group at each requested edge,
                // including empty boxes that collapse through. The container's
                // own margins never participate in this trimming.
                let child_trim = match style.and_then(|s| s.typed("margin-trim")) {
                    Some(TypedPropertyValue::MarginTrim(value)) => *value,
                    _ => MarginTrim::default(),
                };
                let trim_start = child_trim.contains(MarginTrim::BLOCK_START);
                let trim_end = child_trim.contains(MarginTrim::BLOCK_END);
                let mut trailing_group = 0;
                let mut children = Vec::new();
                // Ordinary block boxes share the enclosing formatting
                // context. Its floats constrain descendant LINE boxes, not
                // the normal block's border/background/percentage basis.
                // An independent formatting context starts a fresh list.
                let mut floats = if establishes_bfc {
                    Vec::new()
                } else {
                    inherited_floats.to_vec()
                };
                let mut last_in_flow: Option<BlockResult> = None;
                // The margin group that reaches the first non-empty content
                // box. Empty boxes that collapse through contribute their
                // whole strut to this group, so a parent's top margin still
                // collapses with a later sibling's top margin across them.
                let mut first_content_strut: Option<MarginStrut> = None;
                let mut in_flow_count = 0usize;
                let mut all_in_flow_collapse_through = true;
                let mut first_in_flow_had_clearance = false;
                let track_static_y = context == FormattingContextKind::Block
                    && columns.is_none()
                    && !positioned_children.is_empty();
                let mut next_positioned = 0;
                for (flow_index, child) in flow_children.into_iter().enumerate() {
                    if track_static_y {
                        while let Some(positioned) = positioned_children.get_mut(next_positioned) {
                            if positioned.1 != flow_index {
                                break;
                            }
                            // Before a real in-flow block the final content
                            // edge remains the static origin (including parent
                            // top-margin collapse). Once a block has occupied
                            // space, its trailing margin strut is part of the
                            // hypothetical next block's margin-box position.
                            if in_flow_count > 0 && !all_in_flow_collapse_through {
                                positioned.2 = Some(cursor_y + pending.value());
                            }
                            next_positioned += 1;
                        }
                    }
                    // CSS Multi-column §4: a spanning child closes the column set before
                    // it, and is laid out at the full width of the container.
                    let spans = columns.is_some()
                        && self.float_side(child) == Float::None
                        && self.spans_all_columns(child);
                    let child_width = if spans { content_width } else { flow_width };
                    if let Some(geometry) = columns.filter(|_| spans) {
                        // A column set boundary is not a margin edge: the
                        // pending strut belongs to the flow inside the set.
                        cursor_y += pending.value();
                        pending = MarginStrut::ZERO;
                        cursor_y = self.distribute_column_set(
                            &mut children,
                            set_start,
                            ColumnFlow {
                                top: set_top,
                                height: (cursor_y - set_top).max(0.0),
                                constrained_height: remaining(set_top),
                                geometry,
                            },
                        );
                    }
                    // Clearance is measured from the position the next
                    // border edge would occupy, including the pending
                    // collapsed margin. When clearance is introduced it
                    // suppresses collapsing with the preceding sibling.
                    let clear_from = cursor_y + pending.value();
                    let cleared = self.cleared_y(child, clear_from, &floats);
                    let had_clearance = cleared > clear_from;
                    if had_clearance {
                        pending = MarginStrut::ZERO;
                        cursor_y = cleared;
                    }
                    let float = self.float_side(child);
                    if float == Float::None {
                        let result = if matches!(
                            self.formatting.get(child).map(|node| &node.kind),
                            Some(
                                FormattingNodeKind::AnonymousBlock
                                    | FormattingNodeKind::Inline
                                    | FormattingNodeKind::Text(_)
                            )
                        ) {
                            self.layout_anonymous_block_with_floats(
                                child,
                                PhysicalRect::new(
                                    content_x,
                                    content_y,
                                    child_width,
                                    child_containing_height,
                                ),
                                self_rtl,
                                positioned_child_containing,
                                positioned_child_containing_rtl,
                                cursor_y,
                                depth.saturating_add(1),
                                specified_content_height,
                                &floats,
                            )
                        } else if !floats.is_empty()
                            && self.normal_block_shares_float_context(child)
                        {
                            // CSS 2.1 §9.5: non-positioned block boxes flow
                            // vertically as if floats did not exist. Their
                            // line boxes, including nested ordinary blocks,
                            // must shorten or move past the intrusion.
                            self.layout_block_with_inherited_floats(
                                child,
                                PhysicalRect::new(
                                    content_x,
                                    content_y,
                                    child_width,
                                    child_containing_height,
                                ),
                                self_rtl,
                                positioned_child_containing,
                                positioned_child_containing_rtl,
                                cursor_y,
                                depth.saturating_add(1),
                                None,
                                child_containing_height_definite,
                                true,
                                None,
                                None,
                                MarginTrim::default(),
                                &floats,
                            )
                        } else {
                            let band =
                                float_band(&floats, cursor_y, content_x, content_x + child_width);
                            self.layout_block_like(
                                child,
                                PhysicalRect::new(
                                    band.0,
                                    content_y,
                                    (band.1 - band.0).max(0.0),
                                    child_containing_height,
                                ),
                                self_rtl,
                                positioned_child_containing,
                                positioned_child_containing_rtl,
                                cursor_y,
                                depth.saturating_add(1),
                                child_containing_height_definite,
                                None,
                            )
                        };
                        if let Some(result) = result {
                            // The child was laid out with its own effective
                            // top margin above its border edge. Reposition it
                            // to the collapsed group of that margin and the
                            // pending margins from preceding siblings.
                            let trimming_top =
                                trim_start && all_in_flow_collapse_through && !had_clearance;
                            let child_top = if trimming_top {
                                self.trim_block_edges(
                                    result.fragment,
                                    true,
                                    result.collapses_through,
                                );
                                MarginStrut::ZERO
                            } else {
                                MarginStrut::from_margin(result.margin_top)
                            };
                            let collapsed_top = pending.merge(child_top).value();
                            let shift = if trimming_top && result.collapses_through {
                                // A through-collapsed result reports the merged
                                // strut, not the position of the empty border.
                                self.fragment_outer_rect(result.fragment)
                                    .map_or(0.0, |rect| cursor_y - rect.origin.y)
                            } else {
                                collapsed_top - result.margin_top
                            };
                            if shift != 0.0 {
                                self.translate_fragment_subtree_for_margin(
                                    result.fragment,
                                    0.0,
                                    shift,
                                );
                            }
                            children.push(result.fragment);
                            if result.collapses_through && !had_clearance {
                                // The empty box's own top and bottom margins
                                // are one group; it advances no border edge.
                                pending = pending.merge(child_top);
                            } else {
                                cursor_y += collapsed_top + result.border_height;
                                if first_content_strut.is_none() {
                                    first_content_strut = Some(pending.merge(child_top));
                                    first_in_flow_had_clearance = had_clearance;
                                }
                                pending = MarginStrut::from_margin(result.margin_bottom);
                                trailing_group = children.len() - 1;
                            }
                            last_in_flow = Some(result);
                            in_flow_count += 1;
                            // Clearance separates the parent edges even if the
                            // clearing child itself is an empty, zero-height box.
                            all_in_flow_collapse_through &=
                                result.collapses_through && !had_clearance;
                        }
                    } else {
                        // A float is out of flow for collapsing purposes: its
                        // margins neither collapse nor pass through, so any
                        // pending sibling margin is placed before it.
                        cursor_y += pending.value();
                        pending = MarginStrut::ZERO;
                        if let Some((fragment, area)) = self.layout_float(
                            child,
                            float,
                            PhysicalRect::new(
                                content_x,
                                content_y,
                                child_width,
                                child_containing_height,
                            ),
                            self_rtl,
                            positioned_child_containing,
                            positioned_child_containing_rtl,
                            cursor_y,
                            &floats,
                            depth.saturating_add(1),
                            child_containing_height_definite,
                        ) {
                            floats.push(area);
                            children.push(fragment);
                            trailing_group = children.len();
                        }
                    }
                    if spans {
                        // What follows a spanning child starts a new column set.
                        set_start = children.len();
                        set_top = cursor_y;
                    }
                }
                if trim_end {
                    // Only the last nonempty child's bottom edge and the
                    // following through-collapsed boxes adjoin block-end.
                    // An interior sibling margin was already consumed above.
                    for (offset, &id) in children[trailing_group..].iter().enumerate() {
                        let through = offset > 0 || all_in_flow_collapse_through;
                        self.trim_block_edges(id, through, true);
                        if through && let Some(rect) = self.fragment_outer_rect(id) {
                            self.translate_fragment_subtree_for_margin(
                                id,
                                0.0,
                                cursor_y - rect.origin.y,
                            );
                        }
                    }
                    pending = MarginStrut::ZERO;
                }
                if track_static_y && in_flow_count > 0 && !all_in_flow_collapse_through {
                    // Positioned children after the last normal-flow child
                    // share the final hypothetical margin-box cursor.
                    for positioned in &mut positioned_children[next_positioned..] {
                        positioned.2 = Some(cursor_y + pending.value());
                    }
                }
                let mut flow_height = match columns {
                    Some(geometry) => {
                        let end = self.distribute_column_set(
                            &mut children,
                            set_start,
                            ColumnFlow {
                                top: set_top,
                                height: (cursor_y - set_top).max(0.0),
                                constrained_height: remaining(set_top),
                                geometry,
                            },
                        );
                        (end - content_y).max(0.0)
                    }
                    None => cursor_y - content_y,
                };
                // CSS 2.1 §10.6.7. Independent formatting contexts also
                // contain their floats when established by a float, positioned
                // box, table cell, flex item or grid item.
                let contains_floats = establishes_bfc
                    || matches!(&node.kind, FormattingNodeKind::AtomicInline { .. })
                    || columns.is_some();
                let float_height = floats
                    .iter()
                    .map(|area| area.rect.bottom() - content_y)
                    .fold(0.0_f32, f32::max);
                // CSS 2 §10.7: a `min-height` of zero is required before an
                // empty box's top and bottom margins may collapse together.
                let min_height = self.apply_min_max_height(
                    style,
                    0.0,
                    flow_height.max(0.0),
                    containing.size.height,
                    containing_height_definite,
                    node.source,
                    nominal_non_content_height,
                    box_sizing,
                );
                let zero_vertical_edges = border.top == 0.0
                    && border.bottom == 0.0
                    && padding.top == 0.0
                    && padding.bottom == 0.0;
                let empty_content = in_flow_count == 0 || all_in_flow_collapse_through;
                let auto_content_height = specified_content_height.is_none();
                let through = columns.is_none()
                    && !establishes_bfc
                    && zero_vertical_edges
                    && empty_content
                    && min_height <= 0.0
                    // A positive intrinsic-size substitute behaves like a
                    // nonempty content box for sizing. Do not pass its two
                    // margins through each other and lose its flow extent.
                    && contained_block_size.is_none_or(|size| size <= 0.0)
                    && (auto_content_height || specified_content_height == Some(0.0));
                if through {
                    // §8.3.1: the top and bottom margins of an empty box
                    // collapse with each other and with every group that
                    // reached it, so the whole strut passes through.
                    let total = MarginStrut::from_margin(margin_top)
                        .merge(pending)
                        .merge(MarginStrut::from_margin(margin_bottom));
                    effective_top = total.value();
                    effective_bottom = total.value();
                    collapses_through = true;
                    flow_height = 0.0;
                } else {
                    // Parent and first in-flow child top margins collapse
                    // when nothing separates them (§8.3.1). The parent's
                    // border edge moves to the collapsed position and the
                    // child's margin is then no longer applied inside.
                    if !establishes_bfc
                        && border.top == 0.0
                        && padding.top == 0.0
                        && !first_in_flow_had_clearance
                        && let Some(first_strut) = first_content_strut
                    {
                        let merged = MarginStrut::from_margin(margin_top).merge(first_strut);
                        let collapsed_top = merged.value();
                        let delta = collapsed_top - margin_top;
                        // The fragment's children are not attached until
                        // `set_children` at the end of layout, but the border
                        // edge moves every in-flow descendant now. Attach
                        // them so the translation reaches each subtree.
                        self.set_children(fragment, children.clone());
                        if delta != 0.0 {
                            self.translate_fragment_subtree_for_margin(fragment, 0.0, delta);
                            content_y += delta;
                        }
                        // The group that reached the first content box was
                        // part of the parent's outer margin; it is no longer
                        // applied between the parent's content edge and that
                        // box. Every in-flow child was already moved by
                        // `delta`; removing the strut is the remaining shift.
                        let child_shift = -first_strut.value();
                        if child_shift != 0.0 {
                            for child in &children {
                                self.translate_fragment_subtree_for_margin(
                                    *child,
                                    0.0,
                                    child_shift,
                                );
                            }
                        }
                        // Recorded static positions after real content were
                        // taken in the provisional coordinate space. Apply
                        // the same correction as the in-flow child fragments.
                        for (_, _, static_y) in &mut positioned_children {
                            if let Some(y) = static_y {
                                *y += delta + child_shift;
                            }
                        }
                        flow_height -= first_strut.value();
                        effective_top = collapsed_top;
                    }
                    // §8.3.1: the bottom margin collapses with the last
                    // in-flow child's bottom margin when the height is auto,
                    // `min-height` is zero, and no bottom edge separates
                    // them. Otherwise the trailing margin is inside.
                    let collapses_bottom = !establishes_bfc
                        && border.bottom == 0.0
                        && padding.bottom == 0.0
                        && auto_content_height
                        && min_height <= 0.0
                        && last_in_flow.is_some();
                    if collapses_bottom {
                        effective_bottom = MarginStrut::from_margin(margin_bottom)
                            .merge(pending)
                            .value();
                    } else {
                        flow_height += pending.value();
                    }
                }
                let mut flow_height = flow_height.max(0.0);
                if contains_floats {
                    flow_height = flow_height.max(float_height);
                }
                (children, flow_height)
            }
        };
        // CSS Containment 3 §3: size containment makes the intrinsic block size
        // zero, so an `auto` height is determined as if the box had no
        // contents. A specified height, aspect ratio, and min/max constraints
        // still apply, and the laid-out children may overflow the box.
        let auto_height = contained_block_size.unwrap_or(auto_height);
        // Replaced content has no in-flow child fragments to measure.
        // Its natural dimensions supply intrinsic limits independently
        // of a preferred size that the limits may override.
        let intrinsic_height = if replaced_size.is_some()
            && (style.is_some_and(|s| s.specified("min-height") || s.specified("max-height")))
            && !has_size_containment(style)
        {
            self.replaced_size(node.source, None, None)
                .map_or(auto_height, |natural| natural.height)
        } else {
            auto_height
        };
        // An auto-scrollbar generated solely by out-of-flow overflow cannot
        // grow a zero-height auto box. Forced scrollbars still reserve their
        // thickness; a nonempty padding box or positive min-height may grow.
        let empty_auto_port = nominal_specified_height.is_none()
            && auto_height <= 0.0
            && nominal_padding_height <= 0.0
            && horizontal_occupancy > 0.0
            && scrollbar_rules(style, self.options.scrollbar_metrics)
                .is_some_and(|rules| rules.x == Overflow::Auto)
            && self.apply_min_max_height(
                style,
                auto_height,
                intrinsic_height,
                containing.size.height,
                containing_height_definite,
                node.source,
                nominal_non_content_height,
                box_sizing,
            ) <= 0.0;
        let auto_occupancy = if empty_auto_port {
            0.0
        } else {
            horizontal_occupancy
        };
        let nominal_height = self.apply_min_max_height(
            style,
            nominal_specified_height.unwrap_or(auto_height + auto_occupancy),
            intrinsic_height + auto_occupancy,
            containing.size.height,
            containing_height_definite,
            node.source,
            nominal_non_content_height,
            box_sizing,
        );
        // A max-height may cap an auto box below even the scrollbar thickness.
        // Keep its border-box constraint rather than growing it to fit.
        let final_gutter =
            horizontal_thickness.min(nominal_height.max(0.0) + nominal_padding_height);
        let final_occupancy = final_gutter.min(nominal_height.max(0.0));
        if final_occupancy.partial_cmp(&horizontal_occupancy) != Some(std::cmp::Ordering::Equal)
            || final_gutter.partial_cmp(&scrollbar_gutter.bottom) != Some(std::cmp::Ordering::Equal)
        {
            padding.bottom += final_occupancy - horizontal_occupancy;
            scrollbar_gutter.bottom = final_gutter;
            self.scrollbar_gutters.insert(fragment, scrollbar_gutter);
            if final_gutter > final_occupancy {
                self.scrollbar_padding_overlap
                    .insert(fragment, final_gutter - final_occupancy);
            } else {
                self.scrollbar_padding_overlap.remove(&fragment);
            }
            if let Some(entry) = self.fragment_mut(fragment)
                && let FragmentKind::Box(geometry) = &mut entry.kind
            {
                geometry.padding = padding;
            }
        }
        let content_height = (nominal_height - final_occupancy).max(0.0);
        self.finish_box(fragment, content_height, children.clone());
        if establishes_fixed_containing {
            // Now that the used content height is known, expose the final
            // padding box to positioned children and descendants.
            self.fixed_positioning_containing = Some((
                PhysicalRect::new(
                    client_x,
                    content_y - padding.top,
                    client_width,
                    (content_height + padding.vertical() - final_gutter).max(0.0),
                ),
                self_rtl,
                fragment,
            ));
        }
        let positioned_child_containing = if position == Position::Static && !positioning_contained
        {
            if positioning_containing.size.height <= 0.0 {
                // The positioning ancestor's provisional padding box had no
                // height because its auto height comes from this wrapper's
                // own in-flow content (the `padding-top:56.25%` aspect-box
                // pattern). In-flow layout has now resolved this wrapper's
                // final margin box, which bounds the ancestor from below, so
                // carry that extent into the containing rect: absolute
                // descendants with `height:100%` must resolve against the
                // real box (CSS 2 §10.5/§10.6), never a tentative zero.
                let margin_box_bottom = if collapses_through {
                    margin_box_y + effective_top
                } else {
                    margin_box_y
                        + effective_top
                        + border.vertical()
                        + padding.vertical()
                        + content_height
                        + effective_bottom
                };
                let carried = (margin_box_bottom - positioning_containing.origin.y).max(0.0);
                PhysicalRect::new(
                    positioning_containing.origin.x,
                    positioning_containing.origin.y,
                    positioning_containing.size.width,
                    carried.max(positioning_containing.size.height),
                )
            } else {
                positioning_containing
            }
        } else {
            PhysicalRect::new(
                client_x,
                content_y - padding.top,
                client_width,
                (content_height + padding.vertical() - final_gutter).max(0.0),
            )
        };
        // Absolute boxes are appended after layout. Recover their tree order
        // relative to in-flow positioned siblings for equal stacking levels.
        // Flex and grid items paint in order-modified document order.
        let source_order = (!positioned_children.is_empty() && !children.is_empty()).then(|| {
            node.children
                .iter()
                .copied()
                .enumerate()
                .map(|(index, child)| (child, index))
                .collect::<std::collections::HashMap<_, _>>()
        });
        for (child, _, static_y) in positioned_children {
            if let Some(result) = self.layout_block_like(
                child,
                PhysicalRect::new(content_x, content_y, content_width, content_height),
                self_rtl,
                positioned_child_containing,
                positioned_child_containing_rtl,
                static_y.unwrap_or(content_y),
                depth.saturating_add(1),
                // Positioned children resolve against used heights: the
                // final containing rects above are the post-layout padding
                // box (or viewport), never a tentative content estimate.
                true,
                match context {
                    FormattingContextKind::Flex => Some(self.flex_static_alignment(child, style)),
                    FormattingContextKind::Grid => self.grid_static_block_alignment(child, style),
                    _ => None,
                },
            ) {
                children.push(result.fragment);
            }
        }
        // Positioned descendants are laid out separately, but their paint
        // order still follows z-index, then positioned-ness (Appendix E). Sorting
        // the completed fragments keeps low-index overlays (such as a decorative
        // border) behind higher positioned content, and a sticky box behind the
        // in-flow siblings it can overlap, while preserving source order within
        // a layer.
        if let Some(source_order) = source_order {
            children.sort_by_cached_key(|&child| {
                let layer = self.paint_layer(child);
                if !layer.1 {
                    return (layer, 0, 0);
                }
                let order = if matches!(
                    context,
                    FormattingContextKind::Flex | FormattingContextKind::Grid
                ) && let Some(TypedPropertyValue::Order(order)) = self
                    .fragment_style(child)
                    .and_then(|style| style.typed("order"))
                {
                    *order
                } else {
                    0
                };
                let node = self.fragments[child.as_u32() as usize].formatting_node;
                (layer, order, source_order.get(&node).copied().unwrap_or(0))
            });
        } else {
            children.sort_by_cached_key(|child| self.paint_layer(*child));
        }
        self.set_children(fragment, children);
        if position == Position::Relative {
            if relative_offset.0 != 0.0 || relative_offset.1 != 0.0 {
                self.scroll_flow_relative_offsets.insert(
                    fragment,
                    PhysicalPoint {
                        x: relative_offset.0,
                        y: relative_offset.1,
                    },
                );
            }
            self.translate_fragment_subtree(fragment, relative_offset.0, relative_offset.1);
        }
        if position == Position::Sticky {
            // §4.1: the box keeps the position layout gave it and the consumer
            // displaces it when it paints, so the only thing layout records is
            // which boxes are sticky. The constraint is resolved from the
            // finished tree, once no ancestor can still move this subtree.
            self.sticky_boxes.push(fragment);
        }
        if overflow_clip_mode(style).is_some() {
            // CSS Overflow 3 §3.1: the box clips, and may be a scrollport. Its
            // rectangle and range are resolved from the finished tree, because
            // both need the content to be in its final place and a nested
            // scrollport stops its content counting towards an outer one.
            self.clipping_boxes.push((fragment, node.source));
        }
        if out_of_flow && let Some(outer) = self.fragment_outer_rect(fragment) {
            // CSS 2 §10.3.7: a definite left/right pair is over-constrained,
            // so the direction-selected inset is the one that wins - `left`
            // in LTR and `right` in RTL. With neither inset specified the
            // static position is on the start edge of the static-position
            // containing block, which is its right edge under RTL.
            let target_x = match (left, right) {
                (Some(left), Some(right)) => {
                    if containing_rtl {
                        containing.right() - right - outer.size.width
                    } else {
                        containing.origin.x + left
                    }
                }
                (Some(left), None) => containing.origin.x + left,
                (None, Some(right)) => containing.right() - right - outer.size.width,
                // Ordinary both-auto blocks were already aligned at their
                // static inline-start edge before laying out descendants.
                (None, None) => flex_static_alignment.map_or(outer.origin.x, |alignment| {
                    alignment.target_x(static_position_rect, outer.size.width)
                }),
            };
            let target_y = top.map_or_else(
                || {
                    bottom.map_or_else(
                        || {
                            flex_static_alignment.map_or(outer.origin.y, |alignment| {
                                alignment.target_y(static_position_rect, outer.size.height)
                            })
                        },
                        |bottom| containing.bottom() - bottom - outer.size.height,
                    )
                },
                |top| containing.origin.y + top,
            );
            let dx = target_x - outer.origin.x;
            let dy = target_y - outer.origin.y;
            // Both-auto block boxes are now placed at their static position
            // before their descendants are laid out. A zero displacement has
            // no geometry effect, so avoid allocating a traversal stack and
            // walking the entire already-positioned subtree.
            if dx != 0.0 || dy != 0.0 {
                if flex_static_alignment.is_some() {
                    self.translate_fragment_subtree_for_margin(fragment, dx, dy);
                } else {
                    self.translate_fragment_subtree(fragment, dx, dy);
                }
            }
        }
        self.fixed_positioning_containing = saved_fixed_containing;
        if matches!(
            effective_bottom.partial_cmp(&margin_bottom),
            Some(std::cmp::Ordering::Less | std::cmp::Ordering::Greater)
        ) {
            self.scroll_flow_block_end_margins
                .insert(fragment, effective_bottom);
        }
        let border_height = border.vertical() + padding.vertical() + content_height;
        Some(BlockResult {
            fragment,
            margin_top: effective_top,
            border_height,
            margin_bottom: effective_bottom,
            collapses_through,
            outer_height: if out_of_flow {
                0.0
            } else if collapses_through {
                effective_top
            } else {
                effective_top + border_height + effective_bottom
            },
            flow_height: auto_height,
            intrinsic_height,
        })
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "anonymous boxes need both containing-block rectangles and their directions"
    )]
    pub(super) fn layout_anonymous_block(
        &mut self,
        node_id: FormattingNodeId,
        containing: PhysicalRect,
        containing_rtl: bool,
        positioning_containing: PhysicalRect,
        positioning_containing_rtl: bool,
        y: f32,
        depth: usize,
        containing_height: Option<f32>,
    ) -> Option<BlockResult> {
        self.layout_anonymous_block_with_floats(
            node_id,
            containing,
            containing_rtl,
            positioning_containing,
            positioning_containing_rtl,
            y,
            depth,
            containing_height,
            &[],
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "anonymous boxes need both containing-block rectangles and their directions"
    )]
    pub(super) fn layout_anonymous_block_with_floats(
        &mut self,
        node_id: FormattingNodeId,
        containing: PhysicalRect,
        containing_rtl: bool,
        positioning_containing: PhysicalRect,
        positioning_containing_rtl: bool,
        y: f32,
        depth: usize,
        containing_height: Option<f32>,
        floats: &[FloatArea],
    ) -> Option<BlockResult> {
        let node = self.formatting.get(node_id)?.clone();
        let inline_roots = if matches!(
            node.kind,
            FormattingNodeKind::Inline | FormattingNodeKind::Text(_)
        ) {
            vec![node_id]
        } else {
            node.children
        };
        if let [inline_root] = inline_roots.as_slice()
            && matches!(
                self.formatting.get(*inline_root).map(|node| &node.kind),
                Some(FormattingNodeKind::BlockContainer {
                    context: FormattingContextKind::Grid
                })
            )
        {
            // An isolated inline-grid is an atomic inline-level box. The
            // surrounding inline solver does not yet mix atomic boxes and text,
            // but it can preserve the grid formatting context and geometry.
            // Anonymous block boxes are ignored for percentage resolution
            // (CSS 2 §9.2.1.1): the nearest real block container supplies
            // its definite height, if any.
            return self.layout_block_with_containing_height(
                *inline_root,
                containing,
                containing_rtl,
                positioning_containing,
                positioning_containing_rtl,
                y,
                depth,
                None,
                containing_height.is_some(),
                false,
                None,
                None,
                render_css::properties::MarginTrim::default(),
            );
        }
        let fragment = self.allocate_fragment(
            node_id,
            node.source,
            PhysicalRect::new(containing.origin.x, y, containing.size.width, 0.0),
            FragmentKind::Box(BoxGeometry {
                margin: EdgeSizes::default(),
                border: EdgeSizes::default(),
                padding: EdgeSizes::default(),
                content_rect: PhysicalRect::new(containing.origin.x, y, containing.size.width, 0.0),
            }),
        )?;
        let (children, height) = self.layout_inline_content(
            &inline_roots,
            PhysicalRect::new(containing.origin.x, y, containing.size.width, 0.0),
            positioning_containing,
            positioning_containing_rtl,
            InlineTextContextSource {
                container_fragment: fragment,
                // An anonymous block borrows its parent's style source, so
                // `text-indent`, `overflow` and `text-overflow` all resolve on
                // the element that actually carries them.
                style_source: node.style_source,
                // CSS Text 3 §8.1: only the first line of an anonymous block
                // that is its parent's first child is indented.
                is_first_child: node.is_first_child,
                // An anonymous line wrapper's auto height is not the
                // percentage containing block of an atomic inline.
                containing_height,
            },
            depth.saturating_add(1),
            floats,
        );
        self.finish_box(fragment, height, children);
        Some(BlockResult {
            fragment,
            margin_top: 0.0,
            border_height: height,
            margin_bottom: 0.0,
            // An anonymous wrapper with no line boxes is empty in the margin
            // sense: its zero top and bottom margins are adjoining, so the
            // surrounding margins collapse through it (CSS 2.1 §8.3.1).
            collapses_through: height <= 0.0,
            outer_height: height,
            flow_height: height,
            intrinsic_height: height,
        })
    }

    fn normal_block_shares_float_context(&self, child: FormattingNodeId) -> bool {
        let Some(node) = self.formatting.get(child) else {
            return false;
        };
        let style = node
            .style_source
            .and_then(|source| self.styles.get(&source));
        matches!(
            node.kind,
            FormattingNodeKind::BlockContainer {
                context: FormattingContextKind::Block
            }
        ) && !establishes_block_formatting_context(style)
            && !matches!(
                style.and_then(|style| style.typed("display")),
                Some(TypedPropertyValue::Display(Display::Normal {
                    inside: DisplayInside::FlowRoot,
                    ..
                }))
            )
            && !style.is_some_and(|style| {
                style.legacy_line_clamp().is_some()
                    || matches!(
                        style.typed("column-count"),
                        Some(TypedPropertyValue::ColumnCount(
                            render_css::properties::ColumnCount::Count(_)
                        ))
                    )
                    || matches!(
                        style.typed("column-width"),
                        Some(TypedPropertyValue::ColumnWidth(
                            render_css::properties::ColumnWidth::Length(_)
                        ))
                    )
            })
            && self.replaced_size(node.source, None, None).is_none()
    }

    fn trim_block_edges(&mut self, id: FragmentId, top: bool, bottom: bool) {
        if let Some(FragmentKind::Box(geometry)) =
            self.fragment_mut(id).map(|fragment| &mut fragment.kind)
        {
            if top {
                geometry.margin.top = 0.0;
            }
            if bottom {
                geometry.margin.bottom = 0.0;
            }
        }
    }

    pub(super) fn source_is_out_of_flow(&self, source: Option<NodeId>) -> bool {
        source.is_some_and(|source| {
            matches!(
                position(self.styles.get(&source)),
                Position::Absolute | Position::Fixed
            )
        })
    }

    pub(super) fn is_out_of_flow(&self, node: FormattingNodeId) -> bool {
        // An anonymous box borrows its parent's text style but has no box of
        // its own, so `position` is not inherited into it: the out-of-flow test
        // follows the principal box style, including generated boxes that
        // have a synthetic style key but no DOM source element.
        self.source_is_out_of_flow(
            self.formatting
                .get(node)
                .and_then(principal_box_style_source),
        )
    }

    pub(super) fn float_side(&self, node: FormattingNodeId) -> Float {
        let Some(formatting_node) = self.formatting.get(node) else {
            return Float::None;
        };
        // Anonymous inline wrappers borrow their parent's text style, but
        // float is not inherited and the wrapper has no box of its own.
        let Some(source) = principal_box_style_source(formatting_node) else {
            return Float::None;
        };
        let style = self.styles.get(&source);
        let rtl = is_rtl(style);
        match style.and_then(|style| style.typed("float")) {
            // `left` and `right` are physical (CSS 2.1 §9.5.1). The logical
            // values are CSS Logical Properties' inline edges, so they follow
            // the declaring element's used `direction`.
            Some(TypedPropertyValue::Float(Float::Left)) => Float::Left,
            Some(TypedPropertyValue::Float(Float::Right)) => Float::Right,
            Some(TypedPropertyValue::Float(Float::InlineStart)) => {
                if rtl {
                    Float::Right
                } else {
                    Float::Left
                }
            }
            Some(TypedPropertyValue::Float(Float::InlineEnd)) => {
                if rtl {
                    Float::Left
                } else {
                    Float::Right
                }
            }
            _ => Float::None,
        }
    }

    pub(super) fn cleared_y(&self, node: FormattingNodeId, y: f32, floats: &[FloatArea]) -> f32 {
        let Some(formatting_node) = self.formatting.get(node) else {
            return y;
        };
        // Anonymous inline wrappers borrow the surrounding text style, but
        // clear is a box property and must not be inherited by the wrapper.
        let style =
            principal_box_style_source(formatting_node).and_then(|source| self.styles.get(&source));
        let clear = match style.and_then(|style| style.typed("clear")) {
            Some(TypedPropertyValue::Clear(value)) => *value,
            _ => Clear::None,
        };
        let rtl = is_rtl(style);
        floats
            .iter()
            .filter(|area| match clear {
                Clear::Left => area.side == Float::Left,
                Clear::Right => area.side == Float::Right,
                // `inline-start`/`inline-end` are logical: they clear the
                // physical side that is the start/end edge of this element.
                Clear::InlineStart => area.side == if rtl { Float::Right } else { Float::Left },
                Clear::InlineEnd => area.side == if rtl { Float::Left } else { Float::Right },
                Clear::Both => true,
                Clear::None => false,
            })
            .map(|area| area.rect.bottom())
            .fold(y, f32::max)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn layout_float(
        &mut self,
        node: FormattingNodeId,
        side: Float,
        containing: PhysicalRect,
        containing_rtl: bool,
        positioning_containing: PhysicalRect,
        positioning_containing_rtl: bool,
        mut y: f32,
        floats: &[FloatArea],
        depth: usize,
        containing_height_definite: bool,
    ) -> Option<(FragmentId, FloatArea)> {
        // CSS 2.2 §10.3.5: float shrink-to-fit sizing uses the
        // containing block, not the unoccupied band at its initial y.
        // Compute the width once before trying candidate positions.
        let forced_content_width = self.atomic_content_width(
            node,
            containing.size.width,
            containing_height_definite.then_some(containing.size.height),
            true,
        );
        // CSS 2.2 §9.5.1 rule 5: later floats in the same formatting
        // context cannot be placed above the top of earlier floats.
        y = floats
            .iter()
            .map(|area| area.rect.origin.y)
            .fold(y.max(containing.origin.y), f32::max);
        loop {
            let (left, right) = float_band(floats, y, containing.origin.x, containing.right());
            let available = (right - left).max(0.0);
            let result = self.layout_block_with_containing_height(
                node,
                // The band determines the tentative x and whether the
                // already sized margin box fits. The true containing block
                // supplies the width basis for all percentage box edges.
                PhysicalRect::new(
                    left,
                    containing.origin.y,
                    containing.size.width,
                    containing.size.height,
                ),
                containing_rtl,
                positioning_containing,
                positioning_containing_rtl,
                y,
                depth,
                Some(forced_content_width),
                containing_height_definite,
                // A float establishes its own block formatting context, so
                // its margins never collapse with its children's.
                false,
                None,
                None,
                render_css::properties::MarginTrim::default(),
            )?;
            let outer = self.fragment_outer_rect(result.fragment)?;
            if outer.size.width <= available || available >= containing.size.width {
                let target_x = if side == Float::Right {
                    right - outer.size.width
                } else {
                    left
                };
                self.translate_fragment_subtree(
                    result.fragment,
                    target_x - outer.origin.x,
                    y - outer.origin.y,
                );
                let rect = self.fragment_outer_rect(result.fragment)?;
                return Some((result.fragment, FloatArea { side, rect }));
            }
            // Rule 8: use the highest legal position. The earliest
            // obstruction bottom may create sufficient space, even while
            // another taller float remains active.
            let Some(next_y) = floats
                .iter()
                .filter(|area| area.rect.origin.y <= y && area.rect.bottom() > y)
                .map(|area| area.rect.bottom())
                .min_by(f32::total_cmp)
            else {
                return Some((result.fragment, FloatArea { side, rect: outer }));
            };
            self.remove_fragment_subtree(result.fragment);
            y = next_y;
        }
    }
}
