//! Deterministic reference layout for block and inline formatting contexts.

use crate::font::FontRequest;
use crate::fragment::BoxGeometry;
use crate::fragment::Fragment;
use crate::fragment::FragmentId;
use crate::fragment::FragmentKind;
use crate::fragment::FragmentTree;
use crate::geometry::EdgeSizes;
use crate::geometry::PhysicalPoint;
use crate::geometry::PhysicalRect;
use crate::geometry::PhysicalSize;
use crate::linebreak::LineBreakOptions;
use crate::scrollport::{ClipMode, ScrollAxisMode, ScrollportGeometry};
use crate::sticky::{StickyConstraint, StickyInsets};
use crate::tree::FormattingNodeId;
use crate::tree::FormattingNodeKind;
use crate::tree::FormattingTree;
use render_css::computed::ComputedStyle;
use render_css::container::ContainerContext;
use render_css::properties::Float;
use render_css::properties::Overflow;
use render_css::properties::Position;
use render_dom::Dom;
use render_dom::Node;
use render_dom::NodeId;
use render_dom::NodeKind;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};

mod block;
mod columns;
mod flex;
mod grid;
mod inline;
mod inline_boundary;
mod inline_geometry;
pub(crate) mod resolve;
mod root_overflow;
mod table;

#[cfg(test)]
mod bidi_tests;
#[cfg(test)]
mod collapse_tests;
#[cfg(test)]
mod columns_tests;
#[cfg(test)]
mod content_visibility_tests;
#[cfg(test)]
mod fixed_alignment_tests;
#[cfg(test)]
mod linebreak_tests;
#[cfg(test)]
mod rtl_layout_tests;
#[cfg(test)]
mod scrollport_tests;
#[cfg(test)]
mod sticky_tests;
#[cfg(test)]
mod table_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod text_tests;
#[cfg(test)]
mod vanish_tests;
#[cfg(test)]
mod vertical_align_tests;

/// The typographic inputs one text run is measured with.
///
/// The family, weight and style are what CSS Fonts 4 §5.2 selects a face with.
/// They are read from the computed style once per element and borrowed rather
/// than owned, because this value is rebuilt for every typographic character
/// unit of an inline run; the owned copy that has to outlive the cascade lives
/// on [`crate::fragment::TextFragmentData`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextStyle<'a> {
    pub font_size: f32,
    pub line_height: f32,
    pub font: FontRequest<'a>,
}

impl Default for TextStyle<'_> {
    /// `font-size: 16px`, `line-height: normal`, and the initial font
    /// request. The two lengths are the values a document with no stylesheet
    /// and a 16px root font size produces.
    fn default() -> Self {
        Self {
            font_size: 16.0,
            line_height: 19.2,
            font: FontRequest::initial(),
        }
    }
}

/// The typographic spacing that changes a text run's advance width.
///
/// CSS Text 3 §7.1 (`word-spacing`) and §7.2 (`letter-spacing`) are part of
/// text *measurement*, not painting, so they travel beside [`TextStyle`] into
/// [`TextMeasurer`] rather than being resolved by the painter. That is what
/// makes the reference measurer's numbers and the geometry the painter
/// receives agree.
///
/// This is a separate value rather than two more `TextStyle` fields on
/// purpose. `TextStyle` is a public struct that embedders build as a struct
/// literal - `render-core`'s hit test builds one per character, in
/// `interaction::hit_test` - so every new field is a breaking change to a
/// public API of this crate, and the queued font-axis work (S1 in
/// `docs/visual_fidelity_gaps.md`) already has to add three of them. The
/// solver reads both values from the same computed style, so the two are
/// never out of step, and a measurer that does not override
/// [`TextMeasurer::measure_spaced`] still returns spec-correct advances.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TextSpacing {
    /// Extra advance inserted between adjacent typographic character units,
    /// half on each side. Negative values tighten text and are allowed.
    pub letter_spacing: f32,
    /// Extra advance applied to each word separator left in the text after
    /// white space processing. Negative values are allowed.
    pub word_spacing: f32,
}

impl TextSpacing {
    /// The extra advance CSS Text 3 §7 adds to a run of `text`.
    ///
    /// §7.2 inserts tracking *between* adjacent typographic character units,
    /// half on each side, and explicitly excludes the beginning and end of a
    /// line, so a run of `n` units carries `n - 1` gaps. §7.1 adds one extra
    /// advance per word separator, on top of the tracking that separator
    /// already receives as a character unit in its own right.
    ///
    /// The engine's line breaker indexes text by Unicode scalar value and its
    /// reference shaper emits one glyph per scalar, so that is the unit counted
    /// here. A combining sequence or emoji ZWJ cluster therefore receives the
    /// spacing of each of its scalars rather than one typographic character
    /// unit's worth; grapheme segmentation is the remaining gap for those
    /// scripts.
    #[must_use]
    pub fn extra_advance(&self, text: &str) -> f32 {
        let mut units = 0.0_f32;
        let mut separators = 0.0_f32;
        for character in text.chars() {
            units += 1.0;
            if is_word_separator(character) {
                separators += 1.0;
            }
        }
        (units - 1.0).max(0.0) * self.letter_spacing + separators * self.word_spacing
    }
}

/// CSS Text 3 §7.1: a word separator is "a typographic character unit whose
/// primary purpose and general usage is to separate words". The specification
/// lists these code points as included but "not exhaustively defined", and
/// explicitly excludes fixed-width spaces such as U+3000 IDEOGRAPHIC SPACE
/// and U+2000..U+200A, which separate words often but exist for other
/// reasons.
#[must_use]
pub const fn is_word_separator(character: char) -> bool {
    matches!(
        character,
        '\u{0020}'
            | '\u{00a0}'
            | '\u{1361}'
            | '\u{10100}'
            | '\u{10101}'
            | '\u{1039f}'
            | '\u{1091f}'
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextMeasure {
    pub advance: f32,
    pub ascent: f32,
    pub descent: f32,
}

/// Font backends are leaf adapters. The reference solver remains deterministic
/// and parallel-safe as long as the supplied measurer is.
pub trait TextMeasurer: Sync {
    /// Measure `text` in the face `style.font` selects.
    ///
    /// The request reaches the measurer inside `TextStyle` rather than as extra
    /// parameters, so an implementor that already took a `TextStyle` starts
    /// seeing the axis without its signature changing - but it also cannot
    /// ignore it without deliberately ignoring it. A backend with no face
    /// table resolves the request the only way it can, through
    /// [`crate::font::nominal_face`].
    fn measure(&self, text: &str, style: TextStyle<'_>) -> TextMeasure;

    /// The used value of `line-height: normal` for one face, in CSS pixels.
    ///
    /// CSS 2.1 §10.8.1 leaves this to the user agent and recommends a value
    /// "reasonable for the font"; browsers use the face's ascent, descent and
    /// line gap. The default keeps font-free test measurers deterministic at
    /// 1.2em, while a real backend overrides it with the selected face's
    /// metrics so Arial and `PingFang` do not share one line height.
    fn normal_line_height(&self, font_size: f32, _font: &FontRequest<'_>) -> f32 {
        font_size * 1.2
    }

    /// The ascent/descent of an inline's used line-height (including leading).
    /// Real platform font backends may quantize these to their text layout
    /// grid; the deterministic reference measurer keeps fractional CSS pixels.
    fn line_box_metrics(&self, line_height: f32, metrics: TextMeasure) -> (f32, f32) {
        let half_leading = (line_height - (metrics.ascent + metrics.descent)) / 2.0;
        let baseline = half_leading + metrics.ascent;
        // Preserve the authoritative used line-height. Rounding two
        // independent half-leading sums can make their union one ULP
        // taller than the author's line-height (e.g. 36px * 1.5).
        // The baseline stays unchanged; descent is its complementary extent.
        (baseline, line_height - baseline)
    }

    /// The face's x-height in CSS pixels, used by `vertical-align: middle`
    /// (CSS 2.1 §10.8.1) to place a box's midpoint half an x-height above the
    /// parent's baseline.
    ///
    /// The reference path has no glyph table, so it falls back to half an em,
    /// which is the usual x-height of the nominal faces. A backend with a real
    /// face overrides this with the metrics the face reports.
    fn x_height(&self, font_size: f32, _font: &FontRequest<'_>) -> f32 {
        font_size * 0.5
    }

    /// Measure `text` with the CSS Text 3 §7 spacing that applies to it.
    ///
    /// The default body keeps this trait source-compatible for existing
    /// backends while still returning the used advance: the unspaced advance
    /// plus the extra advance §7 requires, counted with
    /// [`is_word_separator`]. A backend only needs to override this when it
    /// shapes whole runs itself and can fold the spacing into the shaped run
    /// rather than adding it to the shaped result.
    fn measure_spaced(
        &self,
        text: &str,
        style: TextStyle<'_>,
        spacing: TextSpacing,
    ) -> TextMeasure {
        let mut metrics = self.measure(text, style);
        metrics.advance = (metrics.advance + spacing.extra_advance(text)).max(0.0);
        metrics
    }
}

/// Read-only view of decoded image resources for replaced-element sizing.
///
/// The concrete resource store is owned by the embedder because it shares deep
/// dependencies with painting and networking, so the reference solver depends
/// only on this seam.
pub trait ImageResourceProvider: Sync {
    /// Intrinsic pixel size of the decoded image currently loaded for `node`.
    #[must_use]
    fn intrinsic_size_for_node(&self, node: NodeId) -> Option<(u32, u32)>;

    /// Natural aspect ratio of the resource, separate from its fallback
    /// raster/viewport dimensions. A dimensionless SVG can have no ratio
    /// even when decoded into a 300×150 surface.
    #[must_use]
    fn natural_image_aspect_ratio(&self, node: NodeId) -> Option<f32> {
        let (width, height) = self.intrinsic_size_for_node(node)?;
        if width == 0 || height == 0 {
            return None;
        }
        #[allow(
            clippy::cast_precision_loss,
            reason = "CSS image dimensions use f32 physical geometry"
        )]
        let ratio = width as f32 / height as f32;
        Some(ratio)
    }

    /// Natural aspect ratio (width / height) for a ratio-only outer SVG
    /// whose normal-flow block layout is supported by the embedder. This is
    /// CSS geometry metadata, not the pixel size of the decoded raster.
    #[must_use]
    fn natural_svg_block_ratios(&self) -> Option<&BTreeMap<NodeId, f32>> {
        None
    }
}

/// The deterministic, font-free measurer the reference path measures with.
///
/// It resolves `style.font` through [`crate::font::nominal_face`] and reads
/// advances from [`crate::font::NominalFace`], which is the same table
/// `render-core`'s `ReferenceTextShaper` shapes with. That shared table is the
/// whole reason a reference-path line box matches the reference-path glyph run
/// it is about to paint: neither half of the path has a font file, and both
/// halves derive their numbers from the same nominal face.
#[derive(Clone, Copy, Debug, Default)]
pub struct SimpleTextMeasurer;

impl TextMeasurer for SimpleTextMeasurer {
    fn measure(&self, text: &str, style: TextStyle<'_>) -> TextMeasure {
        let face = crate::font::nominal_face(&style.font);
        let ascent = face.ascent_em() * style.font_size;
        let descent = face.descent_em() * style.font_size;
        if text.is_empty() {
            return TextMeasure {
                advance: 0.0,
                ascent,
                descent,
            };
        }
        TextMeasure {
            advance: crate::font::nominal_advance(face, text, style.font_size),
            ascent,
            descent,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutLimits {
    pub max_fragments: usize,
    pub max_depth: usize,
    pub max_inline_characters: usize,
    pub max_grid_tracks: usize,
}

impl Default for LayoutLimits {
    fn default() -> Self {
        Self {
            max_fragments: 2_000_000,
            max_depth: 4_096,
            max_inline_characters: 64 * 1_024 * 1_024,
            max_grid_tracks: 65_536,
        }
    }
}

/// CSS-pixel thickness selected by the embedder's scrollbar policy.
/// A zero width denotes overlay scrollbars (no reserved gutter). The classic
/// defaults are the renderer's UI policy, not a measurement of the host OS.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollbarMetrics {
    pub normal: f32,
    pub thin: f32,
}

impl Default for ScrollbarMetrics {
    fn default() -> Self {
        if cfg!(target_os = "macos") {
            // The macOS browser defaults to overlay scrollbars. Embedders may
            // supply classic metrics when the user's platform preference differs.
            Self {
                normal: 0.0,
                thin: 0.0,
            }
        } else {
            Self {
                normal: 15.0,
                thin: 10.0,
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayoutOptions {
    pub viewport: PhysicalSize,
    pub root_font_size: f32,
    pub default_line_height: f32,
    pub scrollbar_metrics: ScrollbarMetrics,
    pub limits: LayoutLimits,
}

impl Default for LayoutOptions {
    fn default() -> Self {
        Self {
            viewport: PhysicalSize {
                width: 1_280.0,
                height: 720.0,
            },
            root_font_size: 16.0,
            default_line_height: 19.2,
            scrollbar_metrics: ScrollbarMetrics::default(),
            limits: LayoutLimits::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutDiagnosticCode {
    FragmentLimit,
    DepthLimit,
    InlineTextLimit,
    GridTrackLimit,
    MissingFormattingNode,
    MissingComputedStyle,
    UnresolvedUsedValue,
    IntrinsicSizingNotImplemented,
    FormattingContextNotImplemented,
    PositioningNotImplemented,
    ScrollbarFeedbackLimit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutDiagnostic {
    pub node: Option<NodeId>,
    pub code: LayoutDiagnosticCode,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LayoutOutput {
    pub fragments: FragmentTree,
    pub diagnostics: Vec<LayoutDiagnostic>,
}

// Stage-only bounded categories; no node identity or authored value is stored.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct IntrinsicSizingRefusal {
    property: &'static str,
    keyword: &'static str,
    definite_basis: bool,
    owner_display: &'static str,
    parent_display: &'static str,
}

/// Resolve a formatting tree into immutable fragments for the same DOM
/// revision. This is the deterministic reference path; optimized schedulers
/// may execute independent work units concurrently and must produce equivalent
/// fragments.
#[must_use]
pub fn layout_formatting_tree(
    dom: &Dom,
    formatting: &FormattingTree,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    options: LayoutOptions,
    text_measurer: &dyn TextMeasurer,
) -> LayoutOutput {
    run_reference_layout(dom, formatting, styles, options, text_measurer, None, None)
}

/// Layout with decoded replaced-element resources available for intrinsic sizing.
///
/// The provider is generic so embedders can pass their concrete resource store
/// by reference without naming a trait object.
#[must_use]
pub fn layout_formatting_tree_with_images<I: ImageResourceProvider>(
    dom: &Dom,
    formatting: &FormattingTree,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    options: LayoutOptions,
    text_measurer: &dyn TextMeasurer,
    images: Option<&I>,
) -> LayoutOutput {
    layout_formatting_tree_with_images_and_containers(
        dom,
        formatting,
        styles,
        options,
        text_measurer,
        images,
        None,
    )
}

/// Layout with the query-container geometry measured by a previous pass.
///
/// This is the image-free form of
/// [`layout_formatting_tree_with_images_and_containers`].
#[must_use]
pub fn layout_formatting_tree_with_containers(
    dom: &Dom,
    formatting: &FormattingTree,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    options: LayoutOptions,
    text_measurer: &dyn TextMeasurer,
    containers: Option<&ContainerContext>,
) -> LayoutOutput {
    run_reference_layout(
        dom,
        formatting,
        styles,
        options,
        text_measurer,
        None,
        containers,
    )
}

/// Layout with decoded replaced-element resources and the query-container
/// geometry measured by a previous pass.
///
/// `containers` is what container-relative units (`cqw`, `cqh`, `cqi`, `cqb`,
/// `cqmin`, `cqmax`) resolve against. A `None` context resolves them against
/// the small viewport, which is CSS Containment 3 §5.1's fallback when no
/// eligible ancestor container exists.
#[must_use]
pub fn layout_formatting_tree_with_images_and_containers<I: ImageResourceProvider>(
    dom: &Dom,
    formatting: &FormattingTree,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    options: LayoutOptions,
    text_measurer: &dyn TextMeasurer,
    images: Option<&I>,
    containers: Option<&ContainerContext>,
) -> LayoutOutput {
    run_reference_layout(
        dom,
        formatting,
        styles,
        options,
        text_measurer,
        images.map(|provider| provider as &dyn ImageResourceProvider),
        containers,
    )
}

#[cfg(test)]
thread_local! {
    static TEST_INTRINSIC_SIZING_OBSERVATION: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

fn intrinsic_sizing_observation_enabled() -> bool {
    #[cfg(test)]
    if let Some(enabled) = TEST_INTRINSIC_SIZING_OBSERVATION.with(std::cell::Cell::get) {
        return enabled;
    }
    std::env::var_os("RENDER_STAGE_TIMING").is_some()
}

/// Only auto-axis occupancy that is supported by actual solved overflow is
/// carried forward; forced and stable gutters are handled in the box solver.
/// Monotonic within one layout, reset on every independent layout/style pass.
#[derive(Clone, Copy, Debug, Default)]
struct ScrollbarAxes {
    x: bool,
    y: bool,
}

fn run_reference_layout(
    dom: &Dom,
    formatting: &FormattingTree,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    options: LayoutOptions,
    text_measurer: &dyn TextMeasurer,
    images: Option<&dyn ImageResourceProvider>,
    containers: Option<&ContainerContext>,
) -> LayoutOutput {
    // An added vertical bar can make an inline axis overflow, and vice versa.
    // Nested containers may need another pass. Bounds keep hostile pages from
    // triggering unbounded full-layout feedback; ordinary pages exit after
    // their single solved pass, and overlay policies never repeat layout.
    const MAX_PASSES: usize = 4;
    // The layout precision may be finer than a physical CSS pixel; skip only
    // negligible float error, not a genuinely narrow range.
    const EPSILON: f32 = 1.0 / 64.0;
    let mut solved = BTreeMap::<FormattingNodeId, ScrollbarAxes>::new();
    for pass in 0..MAX_PASSES {
        let mut output = run_reference_layout_once(
            dom,
            formatting,
            styles,
            options,
            text_measurer,
            images,
            containers,
            &solved,
        );
        if options.scrollbar_metrics.normal <= 0.0 && options.scrollbar_metrics.thin <= 0.0 {
            return output;
        }
        let mut changed = false;
        for (fragment_id, port) in output.fragments.scrollports() {
            if port.overflow_propagated {
                continue;
            }
            let Some(fragment) = output.fragments.get(fragment_id) else {
                continue;
            };
            let Some(node) = formatting.get(fragment.formatting_node) else {
                continue;
            };
            if !matches!(
                node.kind,
                FormattingNodeKind::BlockContainer { .. } | FormattingNodeKind::AtomicInline { .. }
            ) {
                continue;
            }
            let style = node.style_source.and_then(|source| styles.get(&source));
            let Some(rules) = block::scrollbar_rules(style, options.scrollbar_metrics) else {
                continue;
            };
            let x = rules.x == Overflow::Auto
                && port.gutter.vertical() == 0.0
                && port.scrollable.width > port.clip.size.width + EPSILON;
            let y = rules.y == Overflow::Auto
                && port.gutter.horizontal() == 0.0
                && port.scrollable.height > port.clip.size.height + EPSILON;
            if x || y {
                let axes = solved.entry(fragment.formatting_node).or_default();
                changed |= (x && !axes.x) || (y && !axes.y);
                axes.x |= x;
                axes.y |= y;
            }
        }
        if !changed {
            return output;
        }
        if pass + 1 == MAX_PASSES {
            output.diagnostics.push(LayoutDiagnostic {
                node: None,
                code: LayoutDiagnosticCode::ScrollbarFeedbackLimit,
                message: "classic auto-scrollbar layout did not settle within four passes"
                    .to_owned(),
            });
            return output;
        }
    }
    unreachable!("bounded layout loop returns its last output")
}

#[allow(
    clippy::too_many_arguments,
    reason = "the one-pass solver receives the same document inputs plus sparse solved scrollbar axes"
)]
fn run_reference_layout_once(
    dom: &Dom,
    formatting: &FormattingTree,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    options: LayoutOptions,
    text_measurer: &dyn TextMeasurer,
    images: Option<&dyn ImageResourceProvider>,
    containers: Option<&ContainerContext>,
    solved_scrollbars: &BTreeMap<FormattingNodeId, ScrollbarAxes>,
) -> LayoutOutput {
    let mut solver = Solver {
        dom,
        formatting,
        styles,
        options,
        text_measurer,
        images,
        svg_block_ratios: images.and_then(ImageResourceProvider::natural_svg_block_ratios),
        containers,
        fragments: Vec::new(),
        inline_bidi: BTreeMap::new(),
        inline_boundary_anchors: BTreeMap::new(),
        diagnostics: Vec::new(),
        intrinsic_sizing_refusals: intrinsic_sizing_observation_enabled().then(BTreeMap::new),
        inline_characters: 0,
        fragment_limit_reported: false,
        table_columns: BTreeMap::new(),
        collapsed_edges: BTreeMap::new(),
        flex_intrinsic_cache: HashMap::new(),
        flex_intrinsic_hits: 0,
        flex_intrinsic_misses: 0,
        inline_text_styles: HashMap::new(),
        min_content_widths: HashMap::new(),
        max_content_widths: HashMap::new(),
        grid_intrinsic_widths: HashMap::new(),
        inline_advances: RefCell::new(HashMap::new()),
        sticky_boxes: Vec::new(),
        clipping_boxes: Vec::new(),
        scrollbar_gutters: BTreeMap::new(),
        scrollbar_padding_overlap: BTreeMap::new(),
        scroll_flow_inline_margins: BTreeMap::new(),
        scroll_flow_block_end_margins: BTreeMap::new(),
        scroll_flow_relative_offsets: BTreeMap::new(),
        solved_scrollbars,
        fixed_positioning_containing: None,
        fixed_relocations: BTreeMap::new(),
        fixed_containing_fragments: BTreeSet::new(),
        initial_containing_rtl: false,
        initial_containing_rect: PhysicalRect::new(
            0.0,
            0.0,
            options.viewport.width.max(0.0),
            options.viewport.height.max(0.0),
        ),
    };
    // CSS Overflow 4: the root scrollbar-gutter propagates to the viewport,
    // never the root element's own padding. The viewport UI remains overlay
    // under the desktop/headless policy, but explicit classic stable space
    // shortens the initial containing block just as an always-reserved strip.
    let viewport_rect = solver.viewport_with_root_gutter();
    solver.initial_containing_rect = viewport_rect;
    let root = solver
        .allocate_fragment(
            formatting.root(),
            None,
            viewport_rect,
            FragmentKind::Box(BoxGeometry {
                margin: EdgeSizes::default(),
                border: EdgeSizes::default(),
                padding: EdgeSizes::default(),
                content_rect: viewport_rect,
            }),
        )
        .unwrap_or(FragmentId::from_index(0));

    let root_children = formatting
        .get(formatting.root())
        .map(|node| node.children.clone())
        .unwrap_or_default();
    // CSS 2 §10.1: the initial containing block has the root element's
    // direction. That decides the static position of a top-level absolutely
    // positioned child and the over-constrained margin of a top-level box.
    let viewport_rtl = root_children
        .first()
        .and_then(|child| formatting.get(*child))
        .and_then(|node| node.style_source)
        .and_then(|source| styles.get(&source))
        .is_some_and(|style| resolve::is_rtl(Some(style)));
    solver.initial_containing_rtl = viewport_rtl;
    let mut cursor_y = viewport_rect.origin.y;
    let mut children = Vec::new();
    for child in root_children {
        // The viewport is the root containing block: its height is definite,
        // so top-level percentage heights resolve against it (CSS 2 §10.5).
        if let Some(result) = solver.layout_block_like(
            child,
            viewport_rect,
            viewport_rtl,
            viewport_rect,
            viewport_rtl,
            cursor_y,
            0,
            true,
            None,
        ) {
            cursor_y += result.outer_height;
            children.push(result.fragment);
        }
    }
    solver.set_children(root, children);
    finalize_reference_layout(solver, root)
}

fn finalize_reference_layout(mut solver: Solver<'_>, root: FragmentId) -> LayoutOutput {
    let sticky = solver.sticky_constraints();
    let clips = solver.scrollport_geometries(root);
    if std::env::var_os("RENDER_DEBUG_FLEX_CACHE").is_some() {
        eprintln!(
            "render-layout flex intrinsic cache hits={} misses={}",
            solver.flex_intrinsic_hits, solver.flex_intrinsic_misses
        );
    }
    solver.report_intrinsic_sizing_refusals();
    let scrollable_content_size = solver.root_scrollable_content_size(root, &clips);
    let document_element = solver
        .dom
        .children(solver.dom.document())
        .and_then(|children| {
            children.iter().copied().find(|id| {
                matches!(
                    solver.dom.node(*id).map(Node::kind),
                    Some(NodeKind::Element(_))
                )
            })
        });
    let inline_boxes = solver.finalized_inline_boxes(root);
    let fragments = FragmentTree::new_with_document_extent(
        solver.formatting.dom_revision,
        solver.options.viewport,
        root,
        solver.fragments,
        scrollable_content_size,
        document_element,
    )
    .with_inline_boxes(inline_boxes)
    .with_viewport_scrollport_size(solver.initial_containing_rect.size)
    .with_sticky_constraints(sticky)
    .with_scrollports(clips);
    LayoutOutput {
        fragments,
        diagnostics: solver.diagnostics,
    }
}

struct Solver<'a> {
    dom: &'a Dom,
    formatting: &'a FormattingTree,
    styles: &'a BTreeMap<NodeId, ComputedStyle>,
    options: LayoutOptions,
    text_measurer: &'a dyn TextMeasurer,
    images: Option<&'a dyn ImageResourceProvider>,
    // Read once per layout: pages without scoped SVG metadata do not perform
    // an extra virtual call or map lookup for every ordinary block.
    svg_block_ratios: Option<&'a BTreeMap<NodeId, f32>>,
    /// Query containers measured by a previous style/layout pass. Container
    /// units resolve against these; `None` is the first pass, where §5.1's
    /// small-viewport fallback applies.
    containers: Option<&'a ContainerContext>,
    fragments: Vec<Fragment>,
    /// The line and resolved bidi level of each inline fragment that can take
    /// part in line reordering. Entries are removed by the pass that consumes
    /// them; descendants of an atomic inline are not top-level inline content
    /// and never appear here.
    inline_bidi: BTreeMap<FragmentId, InlineBidiPlacement>,
    /// Empty/collapsed inline cursor rectangles relative to the actual inline
    /// container fragment. Speculative layout must discard/remap them with
    /// that fragment's identity.
    inline_boundary_anchors: BTreeMap<FragmentId, Vec<crate::fragment::InlineBoxSegment>>,
    diagnostics: Vec<LayoutDiagnostic>,
    intrinsic_sizing_refusals: Option<BTreeMap<IntrinsicSizingRefusal, usize>>,
    inline_characters: usize,
    fragment_limit_reported: bool,
    /// The column widths and used content width the table algorithm resolved
    /// for each table box, so its sizing pass and its layout pass agree without
    /// measuring the same cells twice.
    table_columns: BTreeMap<FormattingNodeId, (f32, Vec<f32>)>,
    /// The border and padding the table algorithm collapsed for a cell, keyed by
    /// the element they belong to.
    collapsed_edges: BTreeMap<NodeId, CollapsedEdges>,
    /// Flexbox §9.9 intrinsic measurements already taken during this layout
    /// pass. A flex container asks for its children's min/max-content sizes
    /// several times (line breaking, flex base size, min/max clamping), and each
    /// miss clones a `ComputedStyle` that contains every computed property.
    flex_intrinsic_cache: HashMap<FlexIntrinsicKey, f32>,
    flex_intrinsic_hits: u64,
    flex_intrinsic_misses: u64,
    /// Typography (font request, line height, spacing) already resolved for a
    /// style source. Layout asks for it while collecting atoms, measuring
    /// min/max-content widths, breaking lines and painting text nodes, and
    /// resolving it walks several computed properties plus a font-family
    /// request key each time.
    inline_text_styles:
        HashMap<Option<NodeId>, (inline::InlineTextStyle<'a>, Vec<LayoutDiagnostic>)>,
    /// Min/max-content widths already measured for a formatting node. Table
    /// sizing asks for the same cell's intrinsic widths in several passes, and
    /// each miss recursively measures the cell's whole subtree.
    min_content_widths: HashMap<FormattingNodeId, f32>,
    max_content_widths: HashMap<FormattingNodeId, f32>,
    grid_intrinsic_widths: HashMap<(FormattingNodeId, bool), Option<f32>>,
    /// The advance of one character under one typography, measured once per
    /// layout pass. Line breaking, intrinsic sizing and line filling all ask
    /// the measurer for the same characters, and a list of cards repeats a
    /// handful of styles across thousands of runs.
    inline_advances: RefCell<HashMap<InlineAdvanceKey, f32>>,
    /// Boxes whose computed `position` is `sticky`, in allocation order. The
    /// displacement itself is not applied here (§4.1): it depends on the scroll
    /// offset, which layout never sees, so these are resolved into constraints
    /// once the whole tree is in its final position.
    sticky_boxes: Vec<FragmentId>,
    /// Boxes whose `overflow` is not `visible`, with the element to read the
    /// declaration from. Like the sticky boxes, the geometry is resolved once
    /// the tree is finished.
    clipping_boxes: Vec<(FragmentId, Option<NodeId>)>,
    /// Sparse reservation: don't grow every document fragment by four floats
    /// when only a few scroll containers actually occupy a gutter.
    scrollbar_gutters: BTreeMap<FragmentId, EdgeSizes>,
    // Only tiny scrollports whose horizontal gutter extends into authored
    // padding need this correction to retain the true scroll overflow extent.
    scrollbar_padding_overlap: BTreeMap<FragmentId, f32>,
    // Over-constrained CSS block equations change used margins, but the flow
    // overflow contribution still uses the resolved authored inline margins.
    // Only changed negative corrections need storage.
    scroll_flow_inline_margins: BTreeMap<FragmentId, (f32, f32)>,
    // A child's last in-flow margin may collapse through an auto-height
    // parent. Use the actual collapsed group, not the parent's standalone
    // authored bottom margin, for its scrollable flow contribution.
    scroll_flow_block_end_margins: BTreeMap<FragmentId, f32>,
    // Relative offsets affect paint/border overflow, not normal-flow padding.
    scroll_flow_relative_offsets: BTreeMap<FragmentId, PhysicalPoint>,
    /// Sparse previous solved overflow information used only for this pass.
    solved_scrollbars: &'a BTreeMap<FormattingNodeId, ScrollbarAxes>,
    /// The padding box of the nearest ancestor that establishes a fixed
    /// positioning containing block (CSS Position 3 §2.1). `None` means the
    /// viewport is the containing block. Store its used direction and actual
    /// layout fragment, so later alignment can move anchored descendants by
    /// precisely that containing block's displacement.
    fixed_positioning_containing: Option<(PhysicalRect, bool, FragmentId)>,
    /// Fixed descendants record their resolved containing-block fragment and
    /// which axes use their static position, not that containing block.
    fixed_relocations: BTreeMap<FragmentId, FixedRelocation>,
    /// Only containing blocks actually used by a fixed fragment need their
    /// per-axis displacement tracked during subtree alignment.
    fixed_containing_fragments: BTreeSet<FragmentId>,
    /// The initial containing block's direction, which is the root element's
    /// used `direction` (CSS 2 §10.1).
    initial_containing_rtl: bool,
    initial_containing_rect: PhysicalRect,
}

#[derive(Clone, Copy)]
struct ScrollportMode {
    mode: ClipMode,
    x_mode: ScrollAxisMode,
    y_mode: ScrollAxisMode,
    clips_content: bool,
    overflow_propagated: bool,
}

#[derive(Clone, Copy)]
struct FixedRelocation {
    containing: Option<FragmentId>,
    static_x: bool,
    static_y: bool,
}

/// The used border and padding of a box whose edges the table algorithm has
/// collapsed. `None` on either side leaves that edge to the cascade.
#[derive(Clone, Copy, Default)]
struct CollapsedEdges {
    border: Option<EdgeSizes>,
    padding: Option<EdgeSizes>,
}

/// A set of adjoining vertical margins, represented so that merging is
/// associative even when positive and negative margins mix (CSS 2.1 §8.3.1):
/// the collapsed value of a set is its largest positive margin plus its most
/// negative one.
#[derive(Clone, Copy, Debug, Default)]
struct MarginStrut {
    positive: f32,
    negative: f32,
}

impl MarginStrut {
    const ZERO: Self = Self {
        positive: 0.0,
        negative: 0.0,
    };

    fn from_margin(margin: f32) -> Self {
        if margin >= 0.0 {
            Self {
                positive: margin,
                negative: 0.0,
            }
        } else {
            Self {
                positive: 0.0,
                negative: margin,
            }
        }
    }

    /// Adjoining margins collapse together: the used margin is the largest
    /// positive contribution plus the most negative one.
    fn merge(self, other: Self) -> Self {
        Self {
            positive: self.positive.max(other.positive),
            negative: self.negative.min(other.negative),
        }
    }

    fn value(self) -> f32 {
        self.positive + self.negative
    }
}

#[derive(Clone, Copy)]
struct BlockResult {
    fragment: FragmentId,
    /// The effective top margin of the box, measured from its margin box top
    /// to its border box top. This is the collapsed group formed by the box's
    /// own `margin-top` and its first in-flow child's top margin when they
    /// collapse (CSS 2.1 §8.3.1).
    margin_top: f32,
    /// The box's border-box height, excluding both margins.
    border_height: f32,
    /// The effective bottom margin, the collapsed group formed with the last
    /// in-flow child's bottom margin when they collapse.
    margin_bottom: f32,
    /// An empty block whose own top and bottom margins collapsed together:
    /// its margin strut passes through it into the surrounding group.
    collapses_through: bool,
    /// Margin-box height for consumers that never collapse margins (flex
    /// items, grid items and the viewport's root flow).
    outer_height: f32,
    /// The height the box's in-flow children occupy, before a used `height`
    /// stretches the content box past them. This is what a consumer aligns
    /// inside the box - a table cell's `vertical-align` (§17.5.3) places the
    /// content within the cell's content box, and the content box is not the
    /// content's height.
    flow_height: f32,
    /// Intrinsic content height used for min/max-content block sizing, before
    /// an explicit or flex-assigned height clamps the box.
    intrinsic_height: f32,
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is one independent margin edge of the item"
)]
struct FlexItem {
    trim: render_css::properties::MarginTrim,
    node: FormattingNodeId,
    source: Option<NodeId>,
    order: i32,
    grow: f32,
    shrink: f32,
    base_outer: f32,
    base_content: f32,
    outer_extras: f32,
    target_outer: f32,
    min_outer: f32,
    max_outer: f32,
    /// Whether `min_outer` is the content-based automatic minimum rather than
    /// the item's computed `min-width`/`min-height`.
    min_is_auto: bool,
    fragment: Option<FragmentId>,
    natural_outer_cross: f32,
    auto_main_before: bool,
    auto_main_after: bool,
    /// Auto margins on the cross axis. They absorb the free cross space before
    /// `align-self` applies (CSS Flexbox §8.1), so they win over the alignment.
    auto_cross_before: bool,
    auto_cross_after: bool,
}

struct GridItem {
    fragment: FragmentId,
    node: FormattingNodeId,
    trim: render_css::properties::MarginTrim,
    forced_content_width: Option<f32>,
    tentative_height: Option<f32>,
    align: render_css::properties::AlignItems,
    inline_align: render_css::properties::InlineSelfAlignment,
    auto_block_start: bool,
    auto_block_end: bool,
    sticky_range: std::ops::Range<usize>,
    clipping_range: std::ops::Range<usize>,
    row: usize,
    row_span: usize,
    column: usize,
    column_span: usize,
    natural_outer_height: f32,
    stretch_height: bool,
}

#[derive(Clone, Copy)]
struct FloatArea {
    side: Float,
    rect: PhysicalRect,
}

#[derive(Clone, Copy, Debug, Default)]
struct AutoEdge {
    value: f32,
    auto: bool,
}

/// The identity of one character's advance: the face request, the size, and
/// the character.
///
/// The family string is identified by its address and length rather than its
/// contents: the computed styles that own it outlive the layout pass, so the
/// address cannot be reused for different text while the cache is alive.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct InlineAdvanceKey {
    family: (usize, usize),
    weight: u16,
    style: (u8, u32),
    synthesis: (bool, bool),
    font_size_bits: u32,
    character: char,
}

impl InlineAdvanceKey {
    fn new(character: char, style: TextStyle<'_>) -> Self {
        let (style_kind, style_angle) = match style.font.style {
            crate::font::FontStyle::Normal => (0, 0),
            crate::font::FontStyle::Italic => (1, 0),
            crate::font::FontStyle::Oblique(degrees) => (2, degrees.to_bits()),
        };
        Self {
            family: (style.font.family.as_ptr() as usize, style.font.family.len()),
            weight: style.font.weight,
            style: (style_kind, style_angle),
            synthesis: (style.font.synthesis.weight, style.font.synthesis.style),
            font_size_bits: style.font_size.to_bits(),
            character,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct FlexIntrinsicKey {
    node: FormattingNodeId,
    horizontal: bool,
    basis: u32,
    depth: usize,
    minimum: bool,
}

/// Emergency opportunities matter only after the complete run overflows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum InlineBreak {
    Prohibited,
    Normal,
    Emergency,
}

#[derive(Clone, Copy)]
pub(super) struct InlineAtom<'a> {
    formatting_node: FormattingNodeId,
    source: Option<NodeId>,
    character: char,
    whitespace: inline::InlineWhitespace,
    forced_break: bool,
    /// Whether a line may end immediately before this unit.
    ///
    /// This is the output of the UAX #14 line breaking algorithm in
    /// [`crate::linebreak`], narrowed by `word-break`, `line-break` and
    /// `white-space`, and it is what CSS Text 3 §5 means by "Wrapping is only
    /// performed at an allowed break point". Kinsoku shori is *not* a separate
    /// pass over it: a position the forbidden-line-start or forbidden-line-end
    /// classes prohibit is simply not an opportunity, so the line filler below
    /// moves to the next one and no measurement changes.
    break_before: InlineBreak,
    atomic: Option<FormattingNodeId>,
    /// The text properties that decide this unit's own break opportunities.
    /// CSS Text 3 §1.5 ignores inline box boundaries when determining adjacency
    /// for line breaking, so the opportunities are computed over the whole
    /// inline sequence while these stay per unit.
    line_breaking: LineBreakOptions,
    style: TextStyle<'a>,
    spacing: TextSpacing,
    /// The CSS 2.1 §10.8.1 alignment this inline-level box asks for, together
    /// with the parent metrics the keywords need.
    vertical_align: inline::VerticalAlignContext,
    /// The resolved UAX #9 embedding level of this atom.
    bidi_level: u8,
}

struct TextRun<'a> {
    formatting_node: FormattingNodeId,
    source: Option<NodeId>,
    text: String,
    x: f32,
    y: f32,
    width: f32,
    typography: inline::InlineTextStyle<'a>,
    /// The §10.8.1 alignment of the inline box this run belongs to.
    vertical_align: inline::VerticalAlignContext,
    /// CSS Text 3 §7 spacing before the run's first unit, recorded when the
    /// run is opened. Interior spacing is derived from `typography.spacing`
    /// when the run is painted, because it is the same for every character.
    leading_spacing: f32,
    /// The atom's resolved embedding level; a run never mixes levels.
    bidi_level: u8,
    /// The line box this run belongs to, which is what `BidiInfo::reorder_visual`
    /// and line-local alignment need after every line has been filled.
    line: usize,
    leading_hang: inline::HangMetrics,
    trailing_hang: inline::HangMetrics,
    all_hangable: bool,
    removable_ogham: bool,
}

/// Where an inline fragment was placed, so bidi reordering and line alignment
/// can work on the fragments of one line rather than guessing from their y
/// coordinate: an atomic inline's margin box can start above its line box.
#[derive(Clone, Copy, Debug)]
struct InlineBidiPlacement {
    line: usize,
    level: u8,
    leading_hang: inline::HangMetrics,
    trailing_hang: inline::HangMetrics,
    all_hangable: bool,
    removable_ogham: bool,
}

/// The typographic character unit immediately before the one being placed on
/// the current line.
///
/// CSS Text 3 §7.2 inserts half of a unit's tracking on each side, so the gap
/// between two units with different values is their average, and nothing is
/// inserted at the beginning or end of a line. That makes the previous unit -
/// not just the current one - part of the measurement.
#[derive(Clone, Copy)]
struct PreviousUnit<'a> {
    typography: inline::InlineTextStyle<'a>,
    /// Part of a consecutive run of atomic inlines, which §7.2 treats as a
    /// single typographic character unit.
    atomic: bool,
}

impl Solver<'_> {
    fn report_intrinsic_sizing_refusals(&self) {
        if let Some(counts) = &self.intrinsic_sizing_refusals {
            let diagnostic_count = self
                .diagnostics
                .iter()
                .filter(|d| d.code == LayoutDiagnosticCode::IntrinsicSizingNotImplemented)
                .count();
            let recorded = counts.values().sum::<usize>();
            eprintln!(
                "stage layout-intrinsic-sizing-refusals: diagnostics={diagnostic_count} recorded={recorded} categories={counts:?}"
            );
        }
    }

    fn remove_fragment_subtree(&mut self, root: FragmentId) {
        let index = usize::try_from(root.as_u32()).unwrap_or(self.fragments.len());
        if index < self.fragments.len() {
            self.fragments.truncate(index);
            if self.inline_boundary_anchors.range(root..).next().is_some() {
                let _discarded = self.inline_boundary_anchors.split_off(&root);
            }
            // Speculative flex/grid/float measurement reuses truncated ids.
            // Never let a removed fixed fragment's axes or containing-block
            // identity apply to the subsequently allocated replacement.
            if self.fixed_relocations.range(root..).next().is_some() {
                let _discarded = self.fixed_relocations.split_off(&root);
                self.fixed_containing_fragments = self
                    .fixed_relocations
                    .values()
                    .filter_map(|fixed| fixed.containing)
                    .collect();
            }
        }
    }

    /// Fragment ids reachable through this subtree, before any measuring-pass
    /// slots are cleared or replaced by a final layout.
    fn fragment_subtree_ids(&self, root: FragmentId) -> Vec<FragmentId> {
        let mut result = Vec::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            let fragment = &self.fragments[id.as_u32() as usize];
            result.push(id);
            stack.extend(fragment.children.iter().rev().copied());
        }
        result
    }

    /// Grid and column-flex relayouts keep some measuring-pass fragment ids
    /// for stable geometry identity. The final fixed metadata belongs to the
    /// replacement fragment, including its *actual* containing block id.
    /// Discard all measuring-pass records before moving new ones into their
    /// reused slots; keep unremapped replacement descendants, and update
    /// containing ids throughout the remaining records.
    fn remap_fixed_fragment_metadata(
        &mut self,
        obsolete: &[FragmentId],
        remap: &HashMap<FragmentId, FragmentId>,
    ) {
        if !self.inline_boundary_anchors.is_empty() {
            for id in obsolete {
                self.inline_boundary_anchors.remove(id);
            }
            let mut replacements = Vec::new();
            for (&old, &new) in remap {
                if let Some(boundaries) = self.inline_boundary_anchors.remove(&old) {
                    replacements.push((new, boundaries));
                }
            }
            self.inline_boundary_anchors.extend(replacements);
        }
        if self.fixed_relocations.is_empty() {
            return;
        }
        for id in obsolete {
            self.fixed_relocations.remove(id);
        }
        let mut replacements = Vec::new();
        for (&old, &new) in remap {
            if let Some(fixed) = self.fixed_relocations.remove(&old) {
                replacements.push((new, fixed));
            }
        }
        self.fixed_relocations.extend(replacements);
        for fixed in self.fixed_relocations.values_mut() {
            if let Some(containing) = fixed.containing
                && let Some(&mapped) = remap.get(&containing)
            {
                fixed.containing = Some(mapped);
            }
        }
        self.fixed_containing_fragments = self
            .fixed_relocations
            .values()
            .filter_map(|fixed| fixed.containing)
            .collect();
        if let Some((_, _, id)) = &mut self.fixed_positioning_containing
            && let Some(&mapped) = remap.get(id)
        {
            *id = mapped;
        }
    }

    fn allocate_fragment(
        &mut self,
        formatting_node: FormattingNodeId,
        source: Option<NodeId>,
        rect: PhysicalRect,
        kind: FragmentKind,
    ) -> Option<FragmentId> {
        if self.fragments.len() >= self.options.limits.max_fragments {
            if !self.fragment_limit_reported {
                self.fragment_limit_reported = true;
                self.diagnostics.push(LayoutDiagnostic {
                    node: source,
                    code: LayoutDiagnosticCode::FragmentLimit,
                    message: "fragment limit exceeded".to_owned(),
                });
            }
            return None;
        }
        let id = FragmentId::from_index(self.fragments.len());
        self.fragments.push(Fragment {
            id,
            formatting_node,
            source,
            rect,
            kind,
            children: Vec::new(),
        });
        Some(id)
    }

    fn finish_box(&mut self, fragment: FragmentId, content_height: f32, children: Vec<FragmentId>) {
        let Some(fragment) = self.fragment_mut(fragment) else {
            return;
        };
        if let FragmentKind::Box(geometry) = &mut fragment.kind {
            geometry.content_rect.size.height = content_height;
            fragment.rect = geometry.border_rect();
        }
        fragment.children = children;
    }

    fn set_children(&mut self, fragment: FragmentId, children: Vec<FragmentId>) {
        if let Some(fragment) = self.fragment_mut(fragment) {
            fragment.children = children;
        }
    }

    fn fragment_mut(&mut self, id: FragmentId) -> Option<&mut Fragment> {
        usize::try_from(id.as_u32())
            .ok()
            .and_then(|index| self.fragments.get_mut(index))
    }

    /// The computed style of a fragment's box, or `None` for an anonymous box.
    fn fragment_style(&self, id: FragmentId) -> Option<&ComputedStyle> {
        let fragment = usize::try_from(id.as_u32())
            .ok()
            .and_then(|index| self.fragments.get(index))?;
        self.formatting
            .get(fragment.formatting_node)
            .and_then(|node| node.style_source)
            .and_then(|source| self.styles.get(&source))
    }

    /// The layer a child of a block container paints in: its own `z-index`
    /// (positioned boxes only), then whether it is positioned. CSS 2.1
    /// Appendix E paints a positioned box above the in-flow content of the
    /// same `z-index`, so a sticky box, which is in flow for layout, sorts
    /// after the in-flow siblings it can overlap.
    ///
    /// The key deliberately does not inherit a descendant's z-index. An
    /// in-flow wrapper is painted with the in-flow content no matter how high
    /// a positioned descendant of its own goes; carrying that descendant's
    /// layer onto the wrapper moved the wrapper's *background* above later
    /// siblings (Bing's full-viewport `#555` block covered the fixed search
    /// box this way). Positioned descendants of an earlier sibling are painted
    /// from inside it, so until a full stacking-context tree exists a later
    /// sibling can cover them; the common fixed-header case does not overlap.
    fn paint_layer(&self, id: FragmentId) -> (i32, bool) {
        let style = self.fragment_style(id);
        let positioned =
            style.is_some_and(|style| resolve::position(Some(style)) != Position::Static);
        let z_index = if positioned {
            style
                .and_then(|style| style.get("z-index"))
                .and_then(|value| value.css_text().trim().parse::<i32>().ok())
                .unwrap_or(0)
        } else {
            0
        };
        (z_index, positioned)
    }

    fn source(&self, node: FormattingNodeId) -> Option<NodeId> {
        self.formatting.get(node).and_then(|node| node.source)
    }

    /// CSS Position 4 §4.1: resolve every sticky box's constraint from the
    /// finished tree.
    ///
    /// This runs after layout rather than during it because the rectangles have
    /// to be in final document coordinates: a relatively positioned ancestor, an
    /// out-of-flow ancestor, a table row or a cell's `vertical-align` offset all
    /// move a subtree once the box in it is already finished, and a constraint
    /// recorded before that movement would be stale.
    ///
    /// The containing block of an in-flow box is the content box of its nearest
    /// block container ancestor (§10.1), so anonymous block boxes and inline
    /// boxes in the chain are skipped.
    fn sticky_constraints(&mut self) -> BTreeMap<FragmentId, StickyConstraint> {
        let mut constraints = BTreeMap::new();
        if self.sticky_boxes.is_empty() {
            return constraints;
        }
        let mut parents: Vec<u32> = vec![u32::MAX; self.fragments.len()];
        for fragment in &self.fragments {
            for child in &fragment.children {
                if let Some(slot) = parents.get_mut(child.as_u32() as usize) {
                    *slot = fragment.id.as_u32();
                }
            }
        }
        for id in std::mem::take(&mut self.sticky_boxes) {
            let Some(fragment) = self.fragments.get(id.as_u32() as usize) else {
                continue;
            };
            let FragmentKind::Box(geometry) = &fragment.kind else {
                continue;
            };
            let margin_rect = geometry.margin_rect();
            let Some(block) = self.sticky_containing_block(id, &parents) else {
                continue;
            };
            let insets = self.sticky_insets(fragment.formatting_node, block.size.width);
            let (scroll_container, scrollport_origin, scrollport) =
                self.sticky_scrollport(id, &parents);
            constraints.insert(
                id,
                StickyConstraint {
                    margin_rect,
                    containing_block: block,
                    insets,
                    scrollport,
                    scrollport_origin,
                    scroll_container,
                },
            );
        }
        constraints
    }

    /// CSS Positioned Layout 4 §4.1: a sticky box is constrained by its nearest
    /// scrollport, which is the padding box of its nearest ancestor scroll
    /// container, and by the viewport only when it has no such ancestor. Returns
    /// that box's document-space origin at scroll offset zero, and its size.
    ///
    /// The walk starts at the box's parent, so a sticky box that is itself a
    /// scroll container is not its own scrollport.
    fn sticky_scrollport(
        &self,
        id: FragmentId,
        parents: &[u32],
    ) -> (Option<FragmentId>, PhysicalPoint, PhysicalSize) {
        let mut current = id.as_u32();
        while let Some(&parent) = parents.get(current as usize) {
            if parent == u32::MAX {
                break;
            }
            let Some(fragment) = self.fragments.get(parent as usize) else {
                break;
            };
            if let FragmentKind::Box(geometry) = &fragment.kind
                && self.is_scroll_container(fragment)
            {
                let gutter = self
                    .scrollbar_gutters
                    .get(&fragment.id)
                    .copied()
                    .unwrap_or_default();
                let client = geometry.client_rect(gutter);
                return (Some(fragment.id), client.origin, client.size);
            }
            current = parent;
        }
        (
            None,
            self.initial_containing_rect.origin,
            self.initial_containing_rect.size,
        )
    }

    /// CSS Overflow 3: a scroll container is a box whose `overflow` is other
    /// than `visible` or `clip` on at least one axis. That includes `hidden`,
    /// which `scrollport_geometries` models as a clip because it has no user
    /// scroll range; a sticky box is still constrained by it.
    fn is_scroll_container(&self, fragment: &Fragment) -> bool {
        let Some(source) = fragment.source else {
            return false;
        };
        if self.overflow_is_propagated(source) {
            return false;
        }
        let (x, y) = block::overflow_axes(self.styles.get(&source));
        [x, y]
            .into_iter()
            .any(|value| !matches!(value, Overflow::Visible | Overflow::Clip))
    }

    /// CSS Overflow 3 propagates the root element's `overflow` to the viewport,
    /// and the `body`'s when the root's is `visible`. A box whose `overflow` was
    /// propagated is not a scroll container of its own, because the viewport is
    /// the scrollport those values produce. Without this a page with
    /// `body { overflow-x: hidden }` would constrain every sticky box to the
    /// body's own padding box.
    fn overflow_is_propagated(&self, source: NodeId) -> bool {
        use render_css::container::ContainerType;
        use render_css::properties::{Display, DisplayBox, TypedPropertyValue};
        use render_dom::Namespace;
        let Some(parent) = self.dom.parent(source) else {
            return false;
        };
        if matches!(
            self.dom.node(parent).map(Node::kind),
            Some(NodeKind::Document)
        ) {
            return true;
        }
        let html_element = |node, name: &str| {
            matches!(self.dom.node(node).map(Node::kind),
                Some(NodeKind::Element(element))
                    if element.namespace == Namespace::Html && element.local_name == name)
        };
        let parent_is_root = self
            .dom
            .parent(parent)
            .and_then(|grandparent| self.dom.node(grandparent))
            .is_some_and(|node| matches!(node.kind(), NodeKind::Document));
        if !(parent_is_root && html_element(parent, "html") && html_element(source, "body")) {
            return false;
        }
        let first_body = self
            .dom
            .children(parent)
            .unwrap_or_default()
            .iter()
            .copied()
            .find(|&child| {
                html_element(child, "body")
                    && !matches!(
                        self.styles.get(&child).and_then(|s| s.typed("display")),
                        Some(TypedPropertyValue::Display(Display::Box(DisplayBox::None)))
                    )
            });
        // CSS Containment 2 disables body-to-viewport propagation when
        // containment is active on either HTML element.
        let contained = |node| {
            let style = self.styles.get(&node);
            !block::effective_containment(style).is_none()
                || style.is_some_and(|s| ContainerType::from_style(s) != ContainerType::Normal)
        };
        if first_body != Some(source) || contained(parent) || contained(source) {
            return false;
        }
        let (x, y) = block::overflow_axes(self.styles.get(&parent));
        matches!(x, Overflow::Visible) && matches!(y, Overflow::Visible)
    }

    /// The content box of the nearest block container ancestor of `id`.
    fn sticky_containing_block(&self, id: FragmentId, parents: &[u32]) -> Option<PhysicalRect> {
        let mut current = id.as_u32();
        loop {
            let parent = *parents.get(current as usize)?;
            // A fragment with no parent is the root, whose content box is the
            // initial containing block.
            if parent == u32::MAX {
                return match self.fragments.first()?.kind {
                    FragmentKind::Box(ref geometry) => Some(geometry.content_rect),
                    FragmentKind::Text(_) => None,
                };
            }
            let parent = self.fragments.get(parent as usize)?;
            let is_block_container =
                self.formatting
                    .get(parent.formatting_node)
                    .is_some_and(|node| {
                        matches!(
                            node.kind,
                            FormattingNodeKind::Root
                                | FormattingNodeKind::BlockContainer { .. }
                                | FormattingNodeKind::AtomicInline { .. }
                        )
                    });
            if is_block_container {
                return match parent.kind {
                    FragmentKind::Box(ref geometry) => Some(geometry.content_rect),
                    FragmentKind::Text(_) => None,
                };
            }
            current = parent.id.as_u32();
        }
    }

    /// §9.4.3: the four insets that form the sticky view rectangle, with an
    /// `auto` inset left as `None` because an unconstrained side is not the
    /// same as a zero one.
    fn sticky_insets(&mut self, node_id: FormattingNodeId, basis: f32) -> StickyInsets {
        let Some(node) = self.formatting.get(node_id) else {
            return StickyInsets::default();
        };
        let style = node
            .style_source
            .and_then(|source| self.styles.get(&source));
        let source = node.source;
        StickyInsets {
            top: self.resolve_inset(style, "top", basis, source),
            right: self.resolve_inset(style, "right", basis, source),
            bottom: self.resolve_inset(style, "bottom", basis, source),
            left: self.resolve_inset(style, "left", basis, source),
        }
    }

    /// CSS Overflow 3 §3.1: the padding box of every box that clips its
    /// overflow, and how much of its content is reachable by scrolling.
    ///
    /// One walk resolves all of them, because a nested scrollport's content is
    /// clipped by that scrollport and so must not count towards an outer one's
    /// range: each box only collects the content of the boxes between it and the
    /// nearest clipping descendant. Reach extends in its logical inline-end
    /// and physical block-end directions; start overflow is clipped away.
    fn scrollport_modes(&self) -> BTreeMap<FragmentId, ScrollportMode> {
        use render_css::properties::Overflow;
        self.clipping_boxes
            .iter()
            .filter_map(|(fragment, source)| {
                let style = source.and_then(|source| self.styles.get(&source));
                let (x, y) = block::overflow_axes(style);
                let propagated = source.is_some_and(|source| self.overflow_is_propagated(source));
                let cross_normalizes = [x, y]
                    .into_iter()
                    .any(|axis| !matches!(axis, Overflow::Visible | Overflow::Clip));
                let axis = |value| match value {
                    _ if propagated => ScrollAxisMode::None,
                    Overflow::Hidden => ScrollAxisMode::Programmatic,
                    Overflow::Clip if cross_normalizes => ScrollAxisMode::Programmatic,
                    Overflow::Visible if cross_normalizes => ScrollAxisMode::User,
                    Overflow::Auto | Overflow::Scroll => ScrollAxisMode::User,
                    _ => ScrollAxisMode::None,
                };
                let clips_content = !propagated
                    && (cross_normalizes
                        || (x != Overflow::Visible && y != Overflow::Visible)
                        || block::effective_containment(style).has_paint_containment());
                block::overflow_clip_mode(style).map(|mode| {
                    (
                        *fragment,
                        ScrollportMode {
                            mode,
                            x_mode: axis(x),
                            y_mode: axis(y),
                            clips_content,
                            overflow_propagated: propagated,
                        },
                    )
                })
            })
            .collect()
    }

    /// Resolve actual overflow clip edges from the same used geometry as
    /// layout/CSSOM. A scroll container may shrink its padding clip, but
    /// cannot expand it beyond the scrollport; border-box is ignored there.
    fn adjusted_overflow_paint_clips(
        &mut self,
        modes: &BTreeMap<FragmentId, ScrollportMode>,
    ) -> BTreeMap<FragmentId, PhysicalRect> {
        use render_css::properties::{OverflowClipMarginBox, TypedPropertyValue};
        let mut clips = BTreeMap::new();
        for (&id, mode) in modes {
            if !mode.clips_content || mode.overflow_propagated {
                continue;
            }
            let Some(fragment) = self.fragments.get(id.as_u32() as usize) else {
                continue;
            };
            let FragmentKind::Box(geometry) = &fragment.kind else {
                continue;
            };
            let Some(source) = fragment.source else {
                continue;
            };
            let Some(TypedPropertyValue::OverflowClipMargin(value)) = self
                .fragment_style(id)
                .filter(|style| style.specified("overflow-clip-margin"))
                .and_then(|style| style.typed("overflow-clip-margin"))
            else {
                continue;
            };
            let scroll_container =
                mode.x_mode != ScrollAxisMode::None || mode.y_mode != ScrollAxisMode::None;
            if scroll_container && value.visual_box == OverflowClipMarginBox::BorderBox {
                continue;
            }
            let gutter = self.scrollbar_gutters.get(&id).copied().unwrap_or_default();
            let viewport = geometry.client_rect(gutter);
            let reference = match value.visual_box {
                OverflowClipMarginBox::ContentBox => geometry.content_rect,
                OverflowClipMarginBox::PaddingBox => viewport,
                OverflowClipMarginBox::BorderBox => geometry.border_rect(),
            };
            let offset = value.offset.clone();
            let offset = self.resolve_length(&offset, 0.0, Some(source), "overflow-clip-margin");
            let mut left = reference.origin.x - offset;
            let mut top = reference.origin.y - offset;
            let mut right = reference.right() + offset;
            let mut bottom = reference.bottom() + offset;
            if scroll_container {
                left = left.max(viewport.origin.x);
                top = top.max(viewport.origin.y);
                right = right.min(viewport.right());
                bottom = bottom.min(viewport.bottom());
            }
            clips.insert(
                id,
                PhysicalRect::new(left, top, (right - left).max(0.0), (bottom - top).max(0.0)),
            );
        }
        clips
    }

    #[allow(
        clippy::too_many_lines,
        reason = "single traversal keeps nested reachable overflow and padding accounting consistent"
    )]
    fn scrollport_geometries(
        &mut self,
        root: FragmentId,
    ) -> BTreeMap<FragmentId, ScrollportGeometry> {
        struct OpenScrollport {
            id: FragmentId,
            clip: PhysicalRect,
            extent: PhysicalSize,
            end_padding: f32,
            bottom_padding: f32,
            rtl: bool,
            ancestor_reachable: usize,
            expanded_clip: Option<PhysicalRect>,
        }
        let mut result = BTreeMap::new();
        if self.clipping_boxes.is_empty() {
            return result;
        }
        let modes = self.scrollport_modes();
        let adjusted_clips = self.adjusted_overflow_paint_clips(&modes);
        // Each scrollport still open, with the content it can reach so far.
        // Include the end-side authored padding beyond overflowing contents,
        // but not reserved scrollbar strips. RTL overflow extends leftward.
        let mut open = Vec::<OpenScrollport>::new();
        // (fragment, next child, scrollports open before this box, first
        // scrollport this box's content counts towards, direct parent).
        let mut stack = vec![(root, 0_usize, 0_usize, 0_usize, None)];
        while let Some((id, next, base, reachable, parent)) = stack.pop() {
            let Some(fragment) = self.fragments.get(id.as_u32() as usize) else {
                continue;
            };
            let own = modes.contains_key(&id);
            // Only on the way in: a box is not its own scrollable overflow, and
            // it opens its scrollport exactly once however many children it has.
            if next == 0 {
                // CSS Overflow 3 §3.3: reachable, nonempty border boxes and
                // the applicable margin areas contribute independently.
                // The used end margin of an over-constrained block can be
                // negative even when the author did not specify one. Taking
                // the margin rect alone would erase part of its border-box
                // overflow (an empty 350px block in a 196px scrollport then
                // falsely had no horizontal scrolling range).
                let (left, right, bottom) = match &fragment.kind {
                    FragmentKind::Box(geometry) => {
                        let margin = geometry.margin_rect();
                        let border = geometry.border_rect();
                        let margin_bottom = self
                            .scroll_flow_block_end_margins
                            .get(&id)
                            .map_or(margin.bottom(), |collapsed| border.bottom() + collapsed);
                        let authored_inline = self.scroll_flow_inline_margins.get(&id).copied();
                        let (margin_left, margin_right) = authored_inline
                            .map_or((margin.origin.x, margin.right()), |(left, right)| {
                                (border.origin.x - left, border.right() + right)
                            });
                        if border.size.width > 0.0 && border.size.height > 0.0 {
                            (
                                margin_left.min(border.origin.x),
                                margin_right.max(border.right()),
                                margin_bottom.max(border.bottom()),
                            )
                        } else {
                            // A zero-area border box does not extend scrollable
                            // overflow; keep the existing margin-area handling.
                            (margin_left, margin_right, margin_bottom)
                        }
                    }
                    FragmentKind::Text(data) => (
                        fragment.rect.origin.x + data.hanging_left,
                        fragment.rect.right() - data.hanging_right,
                        fragment.rect.bottom(),
                    ),
                };
                // Trailing scrollport padding follows the direct child's
                // normal-flow margin area. An overflowing descendant's visual
                // border (including a relative/absolute offset) contributes
                // separately, without repeating the ancestor's padding.
                let needs_flow_padding = open.last().is_some_and(|entry| {
                    parent == Some(entry.id)
                        && (entry.end_padding > 0.0 || entry.bottom_padding > 0.0)
                });
                let flow = if !needs_flow_padding || self.fragment_is_out_of_flow(id) {
                    None
                } else {
                    Some(match &fragment.kind {
                        FragmentKind::Box(geometry) => {
                            let border = geometry.border_rect();
                            let (left_margin, right_margin) = self
                                .scroll_flow_inline_margins
                                .get(&id)
                                .copied()
                                .unwrap_or((geometry.margin.left, geometry.margin.right));
                            let offset = self
                                .scroll_flow_relative_offsets
                                .get(&id)
                                .copied()
                                .unwrap_or_default();
                            (
                                border.origin.x - left_margin - offset.x,
                                border.right() + right_margin - offset.x,
                                border.bottom()
                                    + self
                                        .scroll_flow_block_end_margins
                                        .get(&id)
                                        .copied()
                                        .unwrap_or(geometry.margin.bottom)
                                    - offset.y,
                            )
                        }
                        FragmentKind::Text(_) => (left, right, bottom),
                    })
                };
                // Past the nearest enclosing scrollport this content is
                // unreachable from further out: an inner scrollport clips it.
                for entry in open.iter_mut().skip(reachable) {
                    let inline_extent = if entry.rtl {
                        entry.clip.right() - left
                    } else {
                        right - entry.clip.origin.x
                    };
                    entry.extent.width = entry.extent.width.max(inline_extent);
                    entry.extent.height = entry.extent.height.max(bottom - entry.clip.origin.y);
                    if parent == Some(entry.id)
                        && let Some((flow_left, flow_right, flow_bottom)) = flow
                    {
                        let flow_inline = if entry.rtl {
                            entry.clip.right() - flow_left
                        } else {
                            flow_right - entry.clip.origin.x
                        };
                        if entry.end_padding > 0.0 {
                            entry.extent.width =
                                entry.extent.width.max(flow_inline + entry.end_padding);
                        }
                        if entry.bottom_padding > 0.0 {
                            entry.extent.height = entry
                                .extent
                                .height
                                .max(flow_bottom - entry.clip.origin.y + entry.bottom_padding);
                        }
                    }
                }
                if let Some(ScrollportMode {
                    mode,
                    x_mode,
                    y_mode,
                    clips_content,
                    overflow_propagated,
                }) = modes.get(&id).copied()
                {
                    let gutter = self.scrollbar_gutters.get(&id).copied().unwrap_or_default();
                    let rtl = resolve::is_rtl(self.fragment_style(id));
                    let (clip, end_padding, bottom_padding) = match &fragment.kind {
                        FragmentKind::Box(geometry) => (
                            geometry.client_rect(gutter),
                            if rtl {
                                (geometry.padding.left - gutter.left).max(0.0)
                            } else {
                                (geometry.padding.right - gutter.right).max(0.0)
                            },
                            (geometry.padding.bottom - gutter.bottom
                                + self
                                    .scrollbar_padding_overlap
                                    .get(&id)
                                    .copied()
                                    .unwrap_or(0.0))
                            .max(0.0),
                        ),
                        FragmentKind::Text(_) => (fragment.rect, 0.0, 0.0),
                    };
                    result.insert(
                        id,
                        ScrollportGeometry {
                            mode,
                            x_mode,
                            y_mode,
                            clips_content,
                            overflow_propagated,
                            gutter,
                            clip,
                            paint_clip: adjusted_clips.get(&id).copied(),
                            scrollable: clip.size,
                        },
                    );
                    open.push(OpenScrollport {
                        id,
                        clip,
                        extent: clip.size,
                        // Non-scroll clips expose visual overflow, not a
                        // trailing normal-flow scrolling area on that axis.
                        end_padding: if x_mode == ScrollAxisMode::None {
                            0.0
                        } else {
                            end_padding
                        },
                        bottom_padding: if y_mode == ScrollAxisMode::None {
                            0.0
                        } else {
                            bottom_padding
                        },
                        rtl,
                        ancestor_reachable: reachable,
                        expanded_clip: (x_mode == ScrollAxisMode::None
                            && y_mode == ScrollAxisMode::None)
                            .then(|| adjusted_clips.get(&id).copied())
                            .flatten(),
                    });
                }
            }
            // A box that clips its own content keeps that content to itself.
            let child_reachable = if own {
                open.len().saturating_sub(1)
            } else {
                reachable
            };
            if next < fragment.children.len() {
                // One child per visit, and a frame to come back on afterwards so
                // that the last child still closes this box's scrollport.
                if next < fragment.children.len() {
                    stack.push((id, next + 1, base, reachable, parent));
                }
                stack.push((
                    fragment.children[next],
                    0,
                    open.len(),
                    child_reachable,
                    Some(id),
                ));
            } else {
                while open.len() > base {
                    let closed = open.pop().expect("length is checked");
                    if let Some(entry) = result.get_mut(&closed.id) {
                        entry.scrollable = closed.extent;
                    }
                    // Non-scroll clipping may expose a bounded part of
                    // descendant overflow beyond its padding edge. Feed only
                    // that visible intersection, not the hidden full extent,
                    // to reachable enclosing scrollports.
                    if let Some(visible) = closed.expanded_clip {
                        let end = (closed.clip.origin.x + closed.extent.width).min(visible.right());
                        let start =
                            (closed.clip.right() - closed.extent.width).max(visible.origin.x);
                        let bottom =
                            (closed.clip.origin.y + closed.extent.height).min(visible.bottom());
                        for ancestor in open.iter_mut().skip(closed.ancestor_reachable) {
                            ancestor.extent.width = ancestor.extent.width.max(if ancestor.rtl {
                                ancestor.clip.right() - start
                            } else {
                                end - ancestor.clip.origin.x
                            });
                            ancestor.extent.height =
                                ancestor.extent.height.max(bottom - ancestor.clip.origin.y);
                        }
                    }
                }
            }
        }
        result
    }
}
