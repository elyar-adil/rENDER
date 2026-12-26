//! Rasterise inline `<svg>` subtrees, so an icon in the document draws.
//!
//! The parser already builds a faithful SVG DOM: namespaced elements, the
//! case-adjusted local names of the "adjust SVG tag names" table
//! (`clipPath`, `foreignObject`, `viewBox`), the foreign-attribute tables, and
//! `xlink:`/`xml:`/`xmlns` attributes kept in their own namespaces. What was
//! missing is the *rendering* half: `render-layout` and the display list give
//! foreign content no geometry, so every inline `<svg>` on every page rendered
//! as nothing - and inline SVG is essentially all of a modern page's
//! iconography.
//!
//! The path from the DOM to pixels is short and adds no new rendering code:
//!
//! 1. find the SVG-namespace `svg` element;
//! 2. serialise its subtree with `render_html::serialize_html_node`, which
//!    restores the `xlink:`, `xml:` and `xmlns` prefixes;
//! 3. feed that text to [`super::svg`], the same rasteriser that draws an
//!    `<img src=icon.svg>`;
//! 4. register the result as an image resource keyed to the `svg` element, so
//!    the display list paints it through the ordinary `Image` command.
//!
//! # Sizing
//!
//! An `svg` element's size comes from its own `width`/`height` geometry
//! attributes and its `viewBox`, and never from layout, which cannot measure
//! foreign content. Those attributes are presentation attributes for the CSS
//! properties of the same name (SVG 2 §4.2: "all presentation attributes,
//! since they are defined by reference to their corresponding CSS
//! properties"), so [`crate::document`] turns them into user-agent-origin
//! `width`/`height` declarations through the presentational-hint path, and
//! [`svg_geometry`] resolves the same three values for the raster. One
//! resolution, two consumers.
//!
//! # What is deliberately not done
//!
//! * `text` and `<image>`: outside the rasteriser's documented subset, so
//!   they contribute nothing.
//! * `<use>` is supported for same-document fragment references, including
//!   `<symbol>` viewports, nested use, cycle detection and inherited paint.
//!   An external reference (`href="file.svg#id"`, `https://...#id`) cannot be
//!   resolved by the rasteriser and is reported as
//!   [`InlineSvgDiagnosticCode::UnsupportedReference`] instead of being
//!   silently dropped; nothing is painted for that use element. External CSS
//!   selectors are not applied to the serialised markup either, so styling
//!   must be carried by presentation attributes or inline `style`.
//! * Filter primitives other than `feGaussianBlur`, `feColorMatrix`,
//!   `feOffset`, `feBlend`, `feComposite`, `feFlood`, `feMerge`,
//!   `feDropShadow` and `feMorphology`: an unsupported primitive is skipped
//!   with its input passed through and is reported as
//!   [`InlineSvgDiagnosticCode::UnsupportedFilter`], rather than silently
//!   claiming the filter ran. Gradients, attribute `clip-path`, `mask` and
//!   those filter primitives are supported, including `filterUnits`,
//!   `primitiveUnits`, filter-region percentages and primitive subregions,
//!   but `xlink:href` inheritance between gradient definitions and spread
//!   modes other than `pad` are not.
//! * `foreignObject`: its HTML subtree is laid out by render-layout as
//!   ordinary in-flow HTML rather than in the SVG viewport coordinate system,
//!   so it is positioned correctly only for `x=0 y=0` with no viewBox
//!   scaling. It is not rasterised, and an `svg` inside one is not descended
//!   into for rasterisation either - see [`discover_inline_svgs`].

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the raster size is clamped to a finite positive range immediately before each cast"
)]

use std::collections::BTreeMap;

use render_dom::{Dom, DomRevision, ElementData, Namespace, NodeId, NodeKind};
use render_html::serialize_html_node;
use url::Url;

use super::{
    DecodedImage, ImageLimits, ImageResourceId, ImageResourceKey, ImageResources,
    ImageSelectionContext, ImageSource, svg,
};
use crate::paint::Color;

pub(crate) mod used_size;

/// The `xlink` namespace URI, for the one attribute this module reads by
/// namespace.
const XLINK_NAMESPACE: Option<&str> = Some("http://www.w3.org/1999/xlink");

/// SVG 2 §3.2.1's "never-rendered element" types: elements with no direct
/// representation in the rendering tree whatever their `display` value.
///
/// [`crate::document`]'s user-agent sheet gives each of these `display: none`,
/// which is also what keeps their contents - a `<title>`'s text, a `<style>`'s
/// CSS - out of the page's text layout. The list is asserted against the
/// specification text in this crate's tests so the rule and the list cannot
/// drift apart.
pub const NEVER_RENDERED_SVG_ELEMENTS: [&str; 12] = [
    "clipPath",
    "defs",
    "desc",
    "linearGradient",
    "marker",
    "mask",
    "metadata",
    "pattern",
    "radialGradient",
    "script",
    "style",
    "title",
];

/// The SVG "HTML integration points" of HTML 13.2.6.5: the SVG-namespace
/// elements whose children are parsed as HTML rather than as foreign content.
///
/// Everything else below an `svg` is foreign content drawn by the raster, so
/// only these are descended into when looking for a *second*, independent
/// `svg` that needs its own raster.
pub const SVG_HTML_INTEGRATION_POINTS: [&str; 3] = ["foreignObject", "desc", "title"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlineSvgDiagnosticCode {
    /// The node budget for the DOM walk was reached, so the remaining `svg`
    /// elements were never looked at.
    NodeLimit,
    /// The serialised subtree is larger than the encoded-byte budget.
    EncodedBytesLimit,
    /// The rasteriser could not produce an image from the serialised subtree.
    DecodeFailed,
    /// A filter primitive or unit outside the rasteriser's subset was
    /// skipped, and its documented visible fallback was used.
    UnsupportedFilter,
    /// A `<use>` reference was unresolved, external, cyclic, or too deeply
    /// nested. Nothing is painted for that use element; the rest of the
    /// inline SVG still renders.
    UnsupportedReference,
    /// A presentation or geometry attribute used an unsupported value, and
    /// its documented fallback was used.
    UnsupportedAttribute,
    /// The image store refused the decoded raster.
    StoreLimit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineSvgDiagnostic {
    pub node: Option<NodeId>,
    pub code: InlineSvgDiagnosticCode,
    pub message: String,
}

// Deliberately not folded into `ImageDiscoveryDiagnostic`: none of that enum's
// variants names what can go wrong here, and coercing a decode failure into
// `UnsupportedScheme` would make the diagnostic describe something that did
// not happen. The two types carry the same shape, so a caller can render them
// the same way.

/// One decoded inline `svg`, ready to be installed.
#[derive(Clone, Debug, PartialEq)]
pub struct InlineSvgRaster {
    /// The `svg` element this raster belongs to.
    pub owner: NodeId,
    /// The identity the image store records the raster under.
    pub key: ImageResourceKey,
    /// The serialised subtree. The raster's content identity is this markup
    /// together with the colour `currentColor` resolved to, since both decide
    /// the pixels: the same markup in a different colour is a different raster.
    pub source: String,
    pub image: DecodedImage,
}

/// A revision-bound pass over the document's inline `svg` elements.
#[derive(Clone, Debug, PartialEq)]
pub struct InlineSvgDiscovery {
    pub revision: DomRevision,
    pub resources: Vec<InlineSvgRaster>,
    pub diagnostics: Vec<InlineSvgDiagnostic>,
}

impl InlineSvgDiscovery {
    /// Install every raster into `images`, returning the resource ids the
    /// display list will read.
    ///
    /// A raster already installed with the same markup is left alone and its
    /// existing id returned, so a caller may run discovery on every frame
    /// without reallocating every icon. A raster the store refuses is reported
    /// and skipped, so one oversized icon cannot stop the rest of the page's
    /// icons from being installed.
    #[must_use]
    pub fn install(
        &self,
        images: &mut ImageResources,
        limits: ImageLimits,
    ) -> (Vec<ImageResourceId>, Vec<InlineSvgDiagnostic>) {
        let mut installed = Vec::with_capacity(self.resources.len());
        let mut diagnostics = Vec::new();
        for raster in &self.resources {
            if let Some(loaded) = images.get_for_node_url(raster.owner, &raster.key.requested_url)
                && loaded.key.source_snapshot == raster.key.source_snapshot
            {
                installed.push(loaded.id);
                continue;
            }
            // The markup changed, so whatever this owner held before is stale.
            // Leaving it would keep the old pixels alive and let
            // `get_for_node` answer with either of two entries.
            if let Some(previous) = images.get_for_node(raster.owner)
                && previous.key.source == ImageSource::Element
            {
                images.remove_node(raster.owner);
            }
            match images.insert(raster.key.clone(), raster.image.clone(), limits) {
                Ok(id) => installed.push(id),
                Err(error) => diagnostics.push(InlineSvgDiagnostic {
                    node: Some(raster.owner),
                    code: InlineSvgDiagnosticCode::StoreLimit,
                    message: format!("inline SVG raster was not stored: {error}"),
                }),
            }
        }
        (installed, diagnostics)
    }
}

/// Find and rasterise every inline `<svg>` element in the document, resolving
/// `currentColor` to the initial value of `color`, which is black.
///
/// Use [`discover_inline_svgs_with_colors`] when the page has a computed
/// `color` for the element, as the document pipeline does.
#[must_use]
pub fn discover_inline_svgs(dom: &Dom, limits: ImageLimits) -> InlineSvgDiscovery {
    discover_inline_svgs_with_colors(dom, limits, |_| Color::BLACK)
}

/// [`discover_inline_svgs`] with `currentColor` resolved per `svg` element:
/// `current_color` is asked for the computed `color` of each `svg` element it
/// rasterises.
///
/// The walk stops at `limits.max_discovery_nodes`, the same node budget image
/// discovery uses, so a pathological document cannot make this pass unbounded.
///
/// An `svg` element found *below* another one is not rasterised separately:
/// its content is already inside the outer element's raster, and painting it
/// again would draw the same geometry twice. The exception is an `svg` reached
/// through an SVG HTML integration point, where the content between the two is
/// HTML and the inner icon is not in the outer raster at all.
///
/// `currentColor` inside a nested shape resolves to the outer `svg`'s colour.
/// Descendants that set their own `color` are not consulted; the raster is
/// built from the serialised markup, which carries no computed styles.
#[must_use]
pub fn discover_inline_svgs_with_colors(
    dom: &Dom,
    limits: ImageLimits,
    current_color: impl Fn(NodeId) -> Color,
) -> InlineSvgDiscovery {
    discover_inline_svgs_with_colors_at_scale(dom, limits, current_color, 1.0)
}

/// [`discover_inline_svgs_with_colors`] rasterising at a device scale.
///
/// Inline SVG is vector content: a 24 CSS-px icon on a 2x display needs a
/// 48x48 raster, not a 24x24 bitmap stretched by the display list. Layout and
/// intrinsic sizes stay in CSS pixels; only the stored raster is larger.
pub fn discover_inline_svgs_with_colors_at_scale(
    dom: &Dom,
    limits: ImageLimits,
    current_color: impl Fn(NodeId) -> Color,
    device_scale: f32,
) -> InlineSvgDiscovery {
    discover_with_selector(dom, limits, current_color, device_scale, |_, _| true)
}

// The selector is internal: a deferred owner has metadata supplied by the
// document's layout provider and is decoded after its box is known.
fn discover_with_selector(
    dom: &Dom,
    limits: ImageLimits,
    current_color: impl Fn(NodeId) -> Color,
    device_scale: f32,
    should_decode: impl FnMut(NodeId, &ElementData) -> bool,
) -> InlineSvgDiscovery {
    discover_with_selector_impl(
        dom,
        limits,
        current_color,
        device_scale,
        should_decode,
        true,
    )
    .0
}

// The in-pass index points only into already-owned successful rasters. It
// never retains pixel buffers, markup keys, or entries across preparations.
const MAX_REUSE_ENTRIES: usize = 256;
const MAX_REUSE_SOURCE_BYTES: usize = 64 * 1024;

// The hard accounted budget covers both old and staged snapshots: each
// snapshot may retain at most half the requested session allocation.
const MAX_PREVIOUS_CACHE_BYTES: usize = 64 * 1024 * 1024;
const MAX_PREVIOUS_CACHE_ENTRIES: usize = 64;
const PREVIOUS_ENTRY_OVERHEAD: usize = 128;

struct CachedSvg {
    digest: u64,
    source: String,
    identity: String,
    image: DecodedImage,
    selection_context: ImageSelectionContext,
}

/// Content-free outcome of the existing all-ready cache admission checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CacheStageReason {
    DiscoveryDiagnostics,
    InstallDiagnostics,
    Disabled,
    NoResources,
    MissingImages,
    MissingOwner,
    KeyMismatch,
    BackingMismatch,
    TableBudget,
    NoAdmittedEntries,
    Staged,
}

/// Explicit caller-owned, per-document cache of fully ready clean legacy SVG
/// rasters. No DOM, owner, resource id, global or thread-local state is retained.
/// The caller must discard it on navigation. The total accounted old+new
/// snapshot allocation is bounded; each snapshot reserves half the given cap.
#[derive(Default)]
pub struct SvgRasterCache {
    budget: usize,
    retained_bytes: usize,
    device_scale_bits: Option<u32>,
    entries: Vec<CachedSvg>,
    // Aggregate, content-free admission diagnostics from the last staging.
    duplicates: usize,
    source_skipped: usize,
    entry_skipped: usize,
    budget_skipped: usize,
}

impl SvgRasterCache {
    /// Create a cache with an old-plus-staged total budget of at most 64 MiB.
    /// Zero disables retention and reuse.
    #[must_use]
    pub fn with_budget_bytes(budget: usize) -> Self {
        Self {
            budget: budget.min(MAX_PREVIOUS_CACHE_BYTES),
            ..Self::default()
        }
    }

    #[must_use]
    pub const fn budget_bytes(&self) -> usize {
        self.budget
    }

    #[must_use]
    pub const fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    pub fn clear(&mut self) {
        self.entries = Vec::new();
        self.retained_bytes = 0;
        self.device_scale_bits = None;
        self.duplicates = 0;
        self.source_skipped = 0;
        self.entry_skipped = 0;
        self.budget_skipped = 0;
    }

    pub(crate) fn print_staged_admission(&self) {
        eprintln!(
            "stage inline-svg-cache-staged-admission: entries={} retained_bytes={} duplicates={} source_limit={} entry_limit={} budget_limit={}",
            self.entry_count(),
            self.retained_bytes(),
            self.duplicates,
            self.source_skipped,
            self.entry_skipped,
            self.budget_skipped,
        );
    }

    pub(crate) fn print_admission(&self) {
        eprintln!(
            "stage inline-svg-cache-admission: duplicates={} source_limit={} entry_limit={} budget_limit={}",
            self.duplicates, self.source_skipped, self.entry_skipped, self.budget_skipped
        );
    }

    fn lookup(
        &self,
        identity: &str,
        source: &str,
        dimensions: (u32, u32),
        selection_context: ImageSelectionContext,
    ) -> Option<&DecodedImage> {
        let digest = content_digest(identity);
        self.entries
            .iter()
            .find(|entry| {
                entry.digest == digest
                    && entry.identity == identity
                    && entry.source == source
                    && entry.image.intrinsic_size() == dimensions
                    && entry.selection_context == selection_context
            })
            .map(|entry| &entry.image)
    }

    // Called only after the original all-ready path has installed its owner
    // resources. A global warning, missing or changed resource, or budget
    // refusal prevents the whole snapshot from becoming reusable.
    #[cfg(test)]
    pub(crate) fn stage_ready(
        &self,
        discovery: &InlineSvgDiscovery,
        images: Option<&ImageResources>,
        diagnostics: &[InlineSvgDiagnostic],
        device_scale: f32,
    ) -> Option<Self> {
        self.stage_ready_with_reason(discovery, images, diagnostics, device_scale)
            .0
    }

    pub(crate) fn stage_ready_with_reason(
        &self,
        discovery: &InlineSvgDiscovery,
        images: Option<&ImageResources>,
        diagnostics: &[InlineSvgDiagnostic],
        device_scale: f32,
    ) -> (Option<Self>, CacheStageReason) {
        if !discovery.diagnostics.is_empty() {
            return (None, CacheStageReason::DiscoveryDiagnostics);
        }
        if !diagnostics.is_empty() {
            return (None, CacheStageReason::InstallDiagnostics);
        }
        let mut next = Self::with_budget_bytes(self.budget);
        if self.budget == 0 {
            return (Some(next), CacheStageReason::Disabled);
        }
        let Some(images) = images else {
            return if discovery.resources.is_empty() {
                (Some(next), CacheStageReason::NoResources)
            } else {
                (None, CacheStageReason::MissingImages)
            };
        };
        if let Some(reason) = Self::installed_resource_mismatch(discovery, images) {
            return (None, reason);
        }
        let snapshot_cap = self.budget / 2;
        let table_bytes = MAX_PREVIOUS_CACHE_ENTRIES * std::mem::size_of::<CachedSvg>()
            + std::mem::size_of::<Self>();
        if table_bytes > snapshot_cap {
            next.budget_skipped = discovery.resources.len();
            return (Some(next), CacheStageReason::TableBudget);
        }
        next.entries = Vec::with_capacity(MAX_PREVIOUS_CACHE_ENTRIES);
        next.retained_bytes = next.entries.capacity() * std::mem::size_of::<CachedSvg>()
            + std::mem::size_of::<Self>();
        if next.retained_bytes > snapshot_cap {
            next.clear();
            return (Some(next), CacheStageReason::TableBudget);
        }
        for raster in &discovery.resources {
            let identity = &raster.key.source_snapshot;
            if next
                .lookup(
                    identity,
                    &raster.source,
                    raster.image.intrinsic_size(),
                    raster.key.selection_context,
                )
                .is_some()
            {
                next.duplicates += 1;
                continue;
            }
            if next.entries.len() >= MAX_PREVIOUS_CACHE_ENTRIES {
                next.entry_skipped += 1;
                continue;
            }
            if raster.source.len() > MAX_REUSE_SOURCE_BYTES {
                next.source_skipped += 1;
                continue;
            }
            let data_bytes = raster
                .image
                .decoded_bytes()
                .saturating_add(PREVIOUS_ENTRY_OVERHEAD);
            let minimum = data_bytes
                .saturating_add(raster.source.len())
                .saturating_add(identity.len());
            if minimum > snapshot_cap.saturating_sub(next.retained_bytes) {
                next.budget_skipped += 1;
                continue;
            }
            let source = raster.source.clone();
            let identity = identity.clone();
            let bytes = data_bytes
                .saturating_add(source.capacity())
                .saturating_add(identity.capacity());
            if bytes > snapshot_cap.saturating_sub(next.retained_bytes) {
                next.budget_skipped += 1;
                continue;
            }
            next.retained_bytes += bytes;
            next.entries.push(CachedSvg {
                digest: content_digest(&identity),
                source,
                identity,
                image: raster.image.clone(),
                selection_context: raster.key.selection_context,
            });
        }
        let reason = if next.entries.is_empty() {
            next.entries = Vec::new();
            next.retained_bytes = 0;
            CacheStageReason::NoAdmittedEntries
        } else {
            next.device_scale_bits = Some(normalized_device_scale(device_scale).to_bits());
            CacheStageReason::Staged
        };
        (Some(next), reason)
    }

    fn installed_resource_mismatch(
        discovery: &InlineSvgDiscovery,
        images: &ImageResources,
    ) -> Option<CacheStageReason> {
        for raster in &discovery.resources {
            let Some(loaded) = images.get_for_node_url(raster.owner, &raster.key.requested_url)
            else {
                return Some(CacheStageReason::MissingOwner);
            };
            if loaded.key != raster.key {
                return Some(CacheStageReason::KeyMismatch);
            }
            if !loaded.image.shares_svg_pixels_with(&raster.image) {
                return Some(CacheStageReason::BackingMismatch);
            }
        }
        None
    }
}

fn discover_with_selector_impl(
    dom: &Dom,
    limits: ImageLimits,
    current_color: impl Fn(NodeId) -> Color,
    device_scale: f32,
    should_decode: impl FnMut(NodeId, &ElementData) -> bool,
    allow_reuse: bool,
) -> (InlineSvgDiscovery, usize) {
    let (discovery, hits, _) = discover_with_selector_cached_impl(
        dom,
        limits,
        current_color,
        device_scale,
        should_decode,
        allow_reuse,
        None,
    );
    (discovery, hits)
}

fn discover_with_selector_cached(
    dom: &Dom,
    limits: ImageLimits,
    current_color: impl Fn(NodeId) -> Color,
    device_scale: f32,
    should_decode: impl FnMut(NodeId, &ElementData) -> bool,
    previous: Option<&SvgRasterCache>,
) -> InlineSvgDiscovery {
    discover_with_selector_cached_impl(
        dom,
        limits,
        current_color,
        device_scale,
        should_decode,
        true,
        previous,
    )
    .0
}

#[allow(
    clippy::too_many_lines,
    reason = "keep the bounded discovery traversal and original owner diagnostic order in one walk"
)]
fn discover_with_selector_cached_impl(
    dom: &Dom,
    limits: ImageLimits,
    current_color: impl Fn(NodeId) -> Color,
    device_scale: f32,
    mut should_decode: impl FnMut(NodeId, &ElementData) -> bool,
    allow_reuse: bool,
    previous: Option<&SvgRasterCache>,
) -> (InlineSvgDiscovery, usize, usize) {
    let device_scale = normalized_device_scale(device_scale);
    let selection_context = ImageSelectionContext::default();
    let mut resources = Vec::new();
    let mut diagnostics = Vec::new();
    let mut reuse_index = BTreeMap::new();
    let mut reuse_hits = 0;
    let mut previous_hits = 0;
    let mut previous_empty = 0;
    let mut previous_scale_miss = 0;
    let mut previous_source_miss = 0;
    let mut previous_identity_miss = 0;
    let mut failed_rasters = 0;
    let mut stack = vec![(dom.document(), false)];
    let mut visited = 0_usize;

    while let Some((node_id, inside_an_svg)) = stack.pop() {
        if visited >= limits.max_discovery_nodes {
            diagnostics.push(InlineSvgDiagnostic {
                node: None,
                code: InlineSvgDiagnosticCode::NodeLimit,
                message: "inline SVG discovery stopped at its DOM node limit".to_owned(),
            });
            break;
        }
        visited += 1;
        let Some(node) = dom.node(node_id) else {
            continue;
        };
        let Some(element) = node_element(node.kind()) else {
            // A document, fragment or character-data node can still hold
            // children, so the walk continues through it rather than stopping.
            for child in node.children().iter().rev().copied() {
                stack.push((child, inside_an_svg));
            }
            continue;
        };

        if is_svg_root(element) && should_decode(node_id, element) {
            let color = current_color(node_id);
            let reuse = allow_reuse.then_some(RasterReuse {
                previous: &resources,
                index: &reuse_index,
                older: previous,
            });
            match rasterise_impl(
                dom,
                node_id,
                element,
                color,
                limits,
                selection_context,
                device_scale,
                None,
                reuse,
            ) {
                Ok((raster, warnings, hit)) => {
                    match hit {
                        RasterReuseHit::InPass => reuse_hits += 1,
                        RasterReuseHit::Previous => previous_hits += 1,
                        RasterReuseHit::PreviousEmpty => previous_empty += 1,
                        RasterReuseHit::PreviousScale => previous_scale_miss += 1,
                        RasterReuseHit::PreviousSourceLimit => previous_source_miss += 1,
                        RasterReuseHit::PreviousIdentity => previous_identity_miss += 1,
                        RasterReuseHit::Miss => {}
                    }
                    // Never reuse owner-specific warnings or failed decodes.
                    // A colliding hash keeps the first entry; the exact key
                    // comparison below makes later mismatches ordinary misses.
                    if allow_reuse
                        && warnings.is_empty()
                        && raster.source.len() <= MAX_REUSE_SOURCE_BYTES
                        && reuse_index.len() < MAX_REUSE_ENTRIES
                    {
                        reuse_index
                            .entry(content_digest(&raster.key.source_snapshot))
                            .or_insert(resources.len());
                    }
                    resources.push(raster);
                    diagnostics.extend(warnings);
                }
                Err(diagnostic) => {
                    failed_rasters += 1;
                    diagnostics.push(diagnostic);
                }
            }
        }

        // A `template`'s contents are parentless and unreachable, so nothing
        // in one is on the page; skipping the subtree mirrors the invariant
        // that makes `<template>` contents inert.
        let skip_children = is_template(element)
            || (inside_an_svg && !is_svg_root(element) && !is_html_integration_point(element));
        if skip_children {
            continue;
        }
        let nested = inside_an_svg || is_svg_root(element);
        for child in node.children().iter().rev().copied() {
            stack.push((child, nested));
        }
    }

    if std::env::var_os("RENDER_STAGE_TIMING").is_some() {
        eprintln!(
            "stage inline-svg-reuse: successful={} hits={reuse_hits} index_entries={}",
            resources.len(),
            reuse_index.len()
        );
        if let Some(previous) = previous {
            eprintln!(
                "stage inline-svg-previous: hits={previous_hits} entries={} retained_bytes={} budget_bytes={}",
                previous.entry_count(),
                previous.retained_bytes(),
                previous.budget_bytes()
            );
            eprintln!(
                "stage inline-svg-previous-misses: empty={previous_empty} scale={previous_scale_miss} source_limit={previous_source_miss} identity={previous_identity_miss} failures={failed_rasters} in_pass={reuse_hits}"
            );
        }
    }
    (
        InlineSvgDiscovery {
            revision: dom.revision(),
            resources,
            diagnostics,
        },
        reuse_hits,
        previous_hits,
    )
}

fn node_element(kind: &NodeKind) -> Option<&ElementData> {
    match kind {
        NodeKind::Element(element) => Some(element),
        _ => None,
    }
}

fn is_template(element: &ElementData) -> bool {
    element.namespace == Namespace::Html && element.local_name == "template"
}

/// Whether the element is an `svg` element in the SVG namespace.
///
/// The namespace test is not decoration: an HTML element with the local name
/// `svg` is unknown markup that is laid out as ordinary flow content, and
/// rasterising it would replace real page content with an empty image.
fn is_svg_root(element: &ElementData) -> bool {
    element.namespace == Namespace::Svg && element.local_name == "svg"
}

fn is_html_integration_point(element: &ElementData) -> bool {
    element.namespace == Namespace::Svg
        && SVG_HTML_INTEGRATION_POINTS.contains(&element.local_name.as_str())
}

#[allow(
    clippy::too_many_arguments,
    reason = "the optional physical target is independent of legacy geometry, device scale, and decode budget"
)]
fn rasterise(
    dom: &Dom,
    owner: NodeId,
    element: &ElementData,
    current_color: Color,
    limits: ImageLimits,
    selection_context: ImageSelectionContext,
    device_scale: f32,
    target: Option<(u32, u32)>,
) -> Result<(InlineSvgRaster, Vec<InlineSvgDiagnostic>), InlineSvgDiagnostic> {
    rasterise_impl(
        dom,
        owner,
        element,
        current_color,
        limits,
        selection_context,
        device_scale,
        target,
        None,
    )
    .map(|(raster, warnings, _)| (raster, warnings))
}

struct RasterReuse<'a> {
    previous: &'a [InlineSvgRaster],
    index: &'a BTreeMap<u64, usize>,
    older: Option<&'a SvgRasterCache>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RasterReuseHit {
    Miss,
    InPass,
    Previous,
    PreviousEmpty,
    PreviousScale,
    PreviousSourceLimit,
    PreviousIdentity,
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "reuse stays local to the existing checked raster and owner-diagnostic construction"
)]
fn rasterise_impl(
    dom: &Dom,
    owner: NodeId,
    element: &ElementData,
    current_color: Color,
    limits: ImageLimits,
    selection_context: ImageSelectionContext,
    device_scale: f32,
    target: Option<(u32, u32)>,
    reuse: Option<RasterReuse<'_>>,
) -> Result<(InlineSvgRaster, Vec<InlineSvgDiagnostic>, RasterReuseHit), InlineSvgDiagnostic> {
    let source = serialize_html_node(dom, owner);
    if source.len() > limits.max_encoded_bytes {
        return Err(InlineSvgDiagnostic {
            node: Some(owner),
            code: InlineSvgDiagnosticCode::EncodedBytesLimit,
            message: format!(
                "inline SVG markup uses {} bytes; the encoded-byte limit is {}",
                source.len(),
                limits.max_encoded_bytes
            ),
        });
    }
    let scale = normalized_device_scale(device_scale).max(1.0);
    let (width, height) = target.unwrap_or_else(|| legacy_raster_size(element, scale));
    let make_identity = || {
        let mut identity = raster_identity(&source, current_color, scale);
        if target.is_some() && (width, height) != legacy_raster_size(element, scale) {
            use std::fmt::Write as _;
            write!(identity, "\u{0}{width}x{height}").expect("writing to a string is infallible");
        }
        identity
    };
    let previous_miss =
        reuse
            .as_ref()
            .and_then(|reuse| reuse.older)
            .map_or(RasterReuseHit::Miss, |older| {
                if older.entries.is_empty() {
                    RasterReuseHit::PreviousEmpty
                } else if older.device_scale_bits
                    != Some(normalized_device_scale(device_scale).to_bits())
                {
                    RasterReuseHit::PreviousScale
                } else if source.len() > MAX_REUSE_SOURCE_BYTES {
                    RasterReuseHit::PreviousSourceLimit
                } else {
                    RasterReuseHit::PreviousIdentity
                }
            });
    let candidate = reuse
        .filter(|reuse| {
            (!reuse.index.is_empty() || reuse.older.is_some_and(|old| !old.entries.is_empty()))
                && source.len() <= MAX_REUSE_SOURCE_BYTES
                && super::enforce_dimensions(width, height, limits).is_ok()
        })
        .map(|reuse| (reuse, make_identity()));
    let reused = candidate.as_ref().and_then(|(reuse, identity)| {
        reuse
            .index
            .get(&content_digest(identity))
            .and_then(|i| reuse.previous.get(*i))
            .filter(|old| {
                &old.key.source_snapshot == identity
                    && old.source == source
                    && old.image.intrinsic_size() == (width, height)
                    && old.key.selection_context == selection_context
            })
            .map(|old| (&old.image, RasterReuseHit::InPass))
            .or_else(|| {
                reuse
                    .older
                    .filter(|old| {
                        old.device_scale_bits
                            == Some(normalized_device_scale(device_scale).to_bits())
                    })
                    .and_then(|old| {
                        old.lookup(identity, &source, (width, height), selection_context)
                    })
                    .map(|image| (image, RasterReuseHit::Previous))
            })
    });
    let (image, filter_diagnostics, hit) = if let Some((old, hit)) = reused {
        // Each owner gets its own logical image and resource key. The pixels
        // may share immutable SVG backing, but the store reserves full bytes.
        ((*old).clone(), Vec::new(), hit)
    } else {
        let (image, diagnostics) = svg::decode_svg_viewport_with_diagnostics(
            source.as_bytes(),
            width,
            height,
            current_color,
            limits,
        )
        .map_err(|error| InlineSvgDiagnostic {
            node: Some(owner),
            code: InlineSvgDiagnosticCode::DecodeFailed,
            message: format!("inline SVG did not rasterise: {error}"),
        })?;
        (image, diagnostics, previous_miss)
    };
    let identity = candidate.map_or_else(make_identity, |(_, identity)| identity);
    Ok((
        InlineSvgRaster {
            owner,
            key: ImageResourceKey {
                owner,
                requested_url: inline_svg_url(owner, &identity),
                // The identity is the source snapshot, so editing the subtree, or
                // changing the colour `currentColor` resolves to, produces a
                // different key and a fresh resource id. That is what makes the
                // display-list diff see the change.
                source_snapshot: identity,
                source: ImageSource::Element,
                selection_context,
            },
            source,
            image,
        },
        filter_diagnostics
            .into_iter()
            .map(|diagnostic| {
                let code = match diagnostic.code {
                    svg::SvgRenderDiagnosticCode::UnsupportedFilter => {
                        InlineSvgDiagnosticCode::UnsupportedFilter
                    }
                    svg::SvgRenderDiagnosticCode::UnsupportedReference => {
                        InlineSvgDiagnosticCode::UnsupportedReference
                    }
                    svg::SvgRenderDiagnosticCode::UnsupportedAttribute => {
                        InlineSvgDiagnosticCode::UnsupportedAttribute
                    }
                };
                let subject = if code == InlineSvgDiagnosticCode::UnsupportedFilter {
                    "inline SVG filter"
                } else {
                    "inline SVG"
                };
                InlineSvgDiagnostic {
                    node: Some(owner),
                    code,
                    message: format!(
                        "{subject} `<{}>`: {}",
                        diagnostic.element, diagnostic.message
                    ),
                }
            })
            .collect(),
        hit,
    ))
}

fn normalized_device_scale(scale: f32) -> f32 {
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

fn legacy_raster_size(element: &ElementData, scale: f32) -> (u32, u32) {
    let (width, height) = svg_geometry(element).raster_size();
    (
        (width as f32 * scale.max(1.0))
            .round()
            .clamp(1.0, u32::MAX as f32) as u32,
        (height as f32 * scale.max(1.0))
            .round()
            .clamp(1.0, u32::MAX as f32) as u32,
    )
}

/// What decides an inline `svg`'s pixels: its serialised markup and the colour
/// `currentColor` resolves to. The colour is part of the identity because a
/// colour change under unchanged markup must install a new raster.
fn raster_identity(source: &str, current_color: Color, device_scale: f32) -> String {
    format!(
        "{source}\u{0}{:02x}{:02x}{:02x}{:02x}\u{0}{:08x}",
        current_color.red,
        current_color.green,
        current_color.blue,
        current_color.alpha,
        device_scale.to_bits()
    )
}

/// A stable, non-fetchable URL standing in for the markup an inline `svg`
/// carries.
///
/// [`ImageResourceKey`] is keyed by `(owner, requested_url)`, and an inline
/// `svg` has no URL to fetch. The `inline-svg:` scheme is not one the loader
/// supports, so such a key can never be mistaken for a network request, and
/// the content digest keeps two different identities for one owner from
/// sharing a slot.
fn inline_svg_url(owner: NodeId, identity: &str) -> Url {
    Url::parse(&format!(
        "inline-svg://element/{}/{:016x}",
        owner.as_u64(),
        content_digest(identity)
    ))
    .expect("the inline SVG URL scheme and its digits are a well-formed URL")
}

/// FNV-1a over the markup, for key identity only.
///
/// A collision would mean one icon's raster replacing another's for the same
/// owner and the display list then showing the wrong pixels, so the digest is
/// over the whole serialised subtree rather than its length.
fn content_digest(bytes: &str) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    bytes.as_bytes().iter().fold(OFFSET, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(PRIME)
    })
}

/// An `svg` element's own size, as its geometry attributes define it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SvgGeometry {
    /// The `width` attribute, when it names an absolute length.
    pub width: Option<f32>,
    /// The `height` attribute, when it names an absolute length.
    pub height: Option<f32>,
    /// The `viewBox`, as `(min-x, min-y, width, height)`.
    pub view_box: Option<(f32, f32, f32, f32)>,
}

impl SvgGeometry {
    /// The width the element's box takes, in CSS pixels.
    ///
    /// SVG 2 leaves the initial value of `width` at the property's initial
    /// value, which a browser resolves against the containing block. This
    /// engine resolves a missing or percentage `width` to the `viewBox` extent
    /// instead. That is a deliberate difference, and it is the safe direction:
    /// an unsized icon under the browser rule becomes a block as wide as its
    /// container, and no real page writes one.
    #[must_use]
    pub fn used_width(self) -> Option<f32> {
        self.width
            .or_else(|| self.view_box.and_then(|view| positive(view.2)))
    }

    /// The height the element's box takes, in CSS pixels. See
    /// [`Self::used_width`] for the `auto` difference.
    #[must_use]
    pub fn used_height(self) -> Option<f32> {
        self.height
            .or_else(|| self.view_box.and_then(|view| positive(view.3)))
    }

    /// The device-pixel size to raster at.
    ///
    /// A percentage or missing dimension has no device-pixel size before
    /// layout runs, so the `viewBox` extent is used, and the SVG default
    /// viewport (300x150) when there is no `viewBox` either. Paint then fits
    /// the raster to the element's content box through `object-fit`, so the
    /// box decides the on-screen size and this only decides the resolution.
    #[must_use]
    pub fn raster_size(self) -> (u32, u32) {
        let fallback_width = self.view_box.map_or(300.0, |view| view.2);
        let fallback_height = self.view_box.map_or(150.0, |view| view.3);
        let width = self.used_width().unwrap_or(fallback_width);
        let height = self.used_height().unwrap_or(fallback_height);
        (
            width.round().clamp(1.0, u32::MAX as f32) as u32,
            height.round().clamp(1.0, u32::MAX as f32) as u32,
        )
    }
}

fn positive(value: f32) -> Option<f32> {
    (value.is_finite() && value > 0.0).then_some(value)
}

/// Read an `svg` element's geometry attributes.
///
/// `width`, `height` and `viewBox` are in the null namespace for inline SVG,
/// so a null-namespace lookup finds them. `viewBox` is camelCase and the SVG
/// namespace is case-sensitive, so the name is spelled exactly - a lowercased
/// lookup finds nothing and silently leaves the viewport unscaled.
#[must_use]
pub fn svg_geometry(element: &ElementData) -> SvgGeometry {
    SvgGeometry {
        width: attribute_length(element, "width"),
        height: attribute_length(element, "height"),
        view_box: parse_view_box(element),
    }
}

fn attribute_value<'a>(element: &'a ElementData, name: &str) -> Option<&'a str> {
    element
        .attributes
        .iter()
        .find(|attribute| attribute.namespace.is_none() && attribute.local_name == name)
        .map(|attribute| attribute.value.trim())
        .filter(|value| !value.is_empty())
}

fn attribute_length(element: &ElementData, name: &str) -> Option<f32> {
    svg_length(attribute_value(element, name)?)
}

/// An SVG length in user units.
///
/// A user unit is a CSS pixel, so a unitless number and a `px` length are the
/// same value. Every other form is rejected rather than guessed: a percentage
/// needs a viewport the caller does not have, and a font-relative or physical
/// unit is not a count of user units, so reading `2em` as `2` would be a
/// silently wrong size.
fn svg_length(raw: &str) -> Option<f32> {
    let number: String = raw
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '-' || *c == '+')
        .collect();
    let suffix = raw[number.len()..].trim();
    if !(suffix.is_empty() || suffix.eq_ignore_ascii_case("px")) {
        return None;
    }
    let value = number.parse::<f32>().ok()?;
    (value.is_finite()).then_some(value)
}

fn parse_view_box(element: &ElementData) -> Option<(f32, f32, f32, f32)> {
    let raw = attribute_value(element, "viewBox")?;
    let numbers: Vec<f32> = raw
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .filter_map(svg_length)
        .collect();
    (numbers.len() == 4).then_some((numbers[0], numbers[1], numbers[2], numbers[3]))
}

/// The `href` of a namespaced reference such as `<use xlink:href="#icon">`.
///
/// A `xlink:href` is in the `xlink` namespace, and `Dom::attribute` deliberately
/// does not return it: that accessor matches the null namespace only, because
/// an attribute is identified by the `(namespace, local name)` pair. Reading a
/// namespaced attribute through the wrong accessor returns `None` and
/// silently drops every `xlink:href` reference, so the namespace is part of
/// this call and the tests assert both ways round.
#[must_use]
pub fn xlink_href(dom: &Dom, element: NodeId) -> Option<&str> {
    dom.attribute_ns(element, XLINK_NAMESPACE, "href")
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "test surface coordinates are small, finite, non-negative device pixels"
    )]
    use super::{
        NEVER_RENDERED_SVG_ELEMENTS, SVG_HTML_INTEGRATION_POINTS, SvgGeometry,
        discover_inline_svgs, discover_inline_svgs_with_colors,
        discover_inline_svgs_with_colors_at_scale, svg_geometry, xlink_href,
    };
    use crate::css::selector::{MatchContext, parse_selector_list, select_all};
    use crate::dom::{Dom, NodeId, NodeKind};
    use crate::html::parse_document_with_scripting;
    use crate::image::{Color, ImageLimits, ImageResources};
    use crate::layout::{FragmentKind, PhysicalSize};
    use crate::paint::Color as PaintColor;

    fn parse(html: &str) -> Dom {
        parse_document_with_scripting(html, true).dom
    }

    fn only_svg(dom: &Dom) -> NodeId {
        let selectors = parse_selector_list("svg").expect("valid selector");
        select_all(dom, dom.document(), &selectors, &MatchContext::default())[0]
    }

    fn element(dom: &Dom, node: NodeId) -> &crate::dom::ElementData {
        match dom.node(node).expect("node exists").kind() {
            NodeKind::Element(element) => element,
            other => panic!("expected an element, found {other:?}"),
        }
    }

    #[test]
    fn clean_svg_reuse_preserves_owner_pixels_and_logical_store_limits() {
        let plain = "<svg width='40' height='20' viewBox='0 0 40 20'><path d='M0 0H40V20H0Z' fill='currentColor'/></svg>";
        let warning = "<svg width='8' height='8' viewBox='0 0 8 8'><defs><filter id='f'><feImage/></filter></defs><rect width='8' height='8' filter='url(#f)'/></svg>";
        let oversized = "<svg width='100' height='100'><path d='M0 0H100V100Z'/></svg>";
        let dom = parse(&format!(
            "{plain}{plain}{plain}{plain}{warning}{warning}{oversized}{oversized}"
        ));
        let selectors = parse_selector_list("svg").expect("valid selector");
        let owners = select_all(&dom, dom.document(), &selectors, &MatchContext::default());
        assert_eq!(owners.len(), 8);
        let color = |node| {
            if node == owners[2] || node == owners[3] {
                PaintColor::rgb(0, 0, 255)
            } else {
                PaintColor::rgb(255, 0, 0)
            }
        };
        for scale in [1.0, 2.0] {
            let limits = ImageLimits {
                max_width: 90,
                max_height: 90,
                max_resources: 3,
                ..ImageLimits::default()
            };
            let (expected, disabled_hits) =
                super::discover_with_selector_impl(&dom, limits, color, scale, |_, _| true, false);
            let (actual, hits) =
                super::discover_with_selector_impl(&dom, limits, color, scale, |_, _| true, true);
            assert_eq!(disabled_hits, 0);
            assert_eq!(hits, 2);
            assert_eq!(actual, expected);
            assert_eq!(actual.resources.len(), 6);
            assert_eq!(actual.diagnostics.len(), 4);
            assert_eq!(
                actual.resources[0].image.pixel(5, 5),
                Some(Color::rgb(255, 0, 0))
            );
            assert_eq!(
                actual.resources[2].image.pixel(5, 5),
                Some(Color::rgb(0, 0, 255))
            );
            assert_ne!(actual.resources[0].key.owner, actual.resources[1].key.owner);
            assert_ne!(
                actual.resources[0].key.requested_url,
                actual.resources[1].key.requested_url
            );
            let mut a = ImageResources::default();
            let mut b = ImageResources::default();
            let (a_ids, a_diagnostics) = actual.install(&mut a, limits);
            let (b_ids, b_diagnostics) = expected.install(&mut b, limits);
            assert_eq!(a_ids.len(), b_ids.len());
            assert_eq!(a_diagnostics, b_diagnostics);
            assert_eq!(a.len(), b.len());
            assert_eq!(a.decoded_bytes(), b.decoded_bytes());
            let byte_limited = ImageLimits {
                max_resources: ImageLimits::default().max_resources,
                max_total_decoded_bytes: actual.resources[0].image.decoded_bytes() * 2,
                ..limits
            };
            let mut a = ImageResources::default();
            let mut b = ImageResources::default();
            let (a_ids, a_diagnostics) = actual.install(&mut a, byte_limited);
            let (b_ids, b_diagnostics) = expected.install(&mut b, byte_limited);
            assert_eq!(a_ids.len(), b_ids.len());
            assert_eq!(a_diagnostics, b_diagnostics);
            assert_eq!(a.len(), b.len());
            assert_eq!(a.decoded_bytes(), b.decoded_bytes());
            assert_ne!(a_diagnostics, [] as [super::InlineSvgDiagnostic; 0]);
        }
    }

    #[test]
    fn clean_svg_reuse_rejects_hash_collision_and_sees_dom_mutation() {
        let plain = "<svg width='12' height='12'><rect width='12' height='12' fill='red'/></svg>";
        let mut dom = parse(&format!("{plain}{plain}"));
        let limits = ImageLimits::default();
        let (before, hits) = super::discover_with_selector_impl(
            &dom,
            limits,
            |_| PaintColor::BLACK,
            1.0,
            |_, _| true,
            true,
        );
        assert_eq!(hits, 1);
        let rects = select_all(
            &dom,
            dom.document(),
            &parse_selector_list("rect").expect("valid selector"),
            &MatchContext::default(),
        );
        dom.set_attribute(rects[1], "fill", "blue")
            .expect("set fill");
        let (after, hits) = super::discover_with_selector_impl(
            &dom,
            limits,
            |_| PaintColor::BLACK,
            1.0,
            |_, _| true,
            true,
        );
        assert_eq!(hits, 0);
        assert_eq!(
            after.resources[0].image.pixel(5, 5),
            Some(Color::rgb(255, 0, 0))
        );
        assert_eq!(
            after.resources[1].image.pixel(5, 5),
            Some(Color::rgb(0, 0, 255))
        );
        // Force the new identity's hash to point at the old image, as though
        // a genuine digest collision had occurred. It must still be a miss.
        let owner = after.resources[1].owner;
        let index = super::BTreeMap::from([(
            super::content_digest(&after.resources[1].key.source_snapshot),
            0,
        )]);
        let (raster, warnings, hit) = super::rasterise_impl(
            &dom,
            owner,
            element(&dom, owner),
            PaintColor::BLACK,
            limits,
            super::ImageSelectionContext::default(),
            1.0,
            None,
            Some(super::RasterReuse {
                previous: &before.resources,
                index: &index,
                older: None,
            }),
        )
        .expect("valid raster");
        assert_eq!(hit, super::RasterReuseHit::Miss);
        assert_eq!(warnings, []);
        assert_eq!(raster, after.resources[1]);
    }

    #[test]
    fn previous_svg_cache_exact_hits_mutation_color_dpr_and_budget() {
        let mut dom = parse(
            "<svg id='a' width='40' height='20'><rect id='shape' width='40' height='20' fill='currentColor'/></svg><svg id='b' width='40' height='20'><rect width='40' height='20' fill='currentColor'/></svg>",
        );
        let limits = ImageLimits::default();
        let color = |_| PaintColor::rgb(25, 90, 170);
        let discover = |dom: &Dom, scale, cache: &super::SvgRasterCache| {
            super::discover_with_selector_cached_impl(
                dom,
                limits,
                color,
                scale,
                |_, _| true,
                true,
                Some(cache),
            )
        };
        for budget in [0, 16 * 1024 * 1024, 32 * 1024 * 1024, 64 * 1024 * 1024] {
            let empty = super::SvgRasterCache::with_budget_bytes(budget);
            let (first, _, hits) = discover(&dom, 2.0, &empty);
            assert_eq!(hits, 0);
            let mut images = ImageResources::default();
            let (_, diagnostics) = first.install(&mut images, limits);
            assert_eq!(diagnostics, []);
            let retained = empty
                .stage_ready(&first, Some(&images), &diagnostics, 2.0)
                .unwrap();
            assert!(retained.retained_bytes() <= budget / 2);
            assert_eq!(retained.entry_count(), if budget == 0 { 0 } else { 2 });
            let (second, _, hits) = discover(&dom, 2.0, &retained);
            assert_eq!(hits, if budget == 0 { 0 } else { 2 });
            assert_eq!(first, second);
            let mut second_images = ImageResources::default();
            let (_, diagnostics) = second.install(&mut second_images, limits);
            assert_eq!(images.decoded_bytes(), second_images.decoded_bytes());
            let next = retained
                .stage_ready(&second, Some(&second_images), &diagnostics, 2.0)
                .unwrap();
            assert!(retained.retained_bytes() + next.retained_bytes() <= budget);
            assert_eq!(discover(&dom, 1.0, &retained).2, 0);
            let (different_color, _, color_hits) = super::discover_with_selector_cached_impl(
                &dom,
                limits,
                |_| PaintColor::rgb(170, 90, 25),
                2.0,
                |_, _| true,
                true,
                Some(&retained),
            );
            assert_eq!(color_hits, 0);
            assert_ne!(
                first.resources[0].image.pixel(5, 5),
                different_color.resources[0].image.pixel(5, 5)
            );
            let shape = select_all(
                &dom,
                dom.document(),
                &parse_selector_list("#shape").unwrap(),
                &MatchContext::default(),
            )[0];
            dom.set_attribute(shape, "fill", "red").unwrap();
            let (mutated, _, hits) = discover(&dom, 2.0, &retained);
            assert_eq!(hits, usize::from(budget != 0));
            assert_eq!(
                mutated.resources[0].image.pixel(5, 5),
                Some(Color::rgb(255, 0, 0))
            );
            assert_eq!(mutated.resources[1], first.resources[1]);
            dom.set_attribute(shape, "fill", "currentColor").unwrap();
        }
    }

    #[test]
    fn previous_svg_cache_never_stages_partial_or_wrong_identity() {
        let dom = parse(
            "<svg id='a' width='16' height='16'><rect width='16' height='16'/></svg><svg id='b' width='16' height='16'><rect width='16' height='16'/></svg>",
        );
        let limits = ImageLimits::default();
        let discovery = discover_inline_svgs(&dom, limits);
        let cache = super::SvgRasterCache::with_budget_bytes(16 * 1024 * 1024);
        let mut too_small = ImageResources::default();
        let restricted = ImageLimits {
            max_resources: 1,
            ..limits
        };
        let (_, diagnostics) = discovery.install(&mut too_small, restricted);
        assert_ne!(diagnostics, [] as [super::InlineSvgDiagnostic; 0]);
        assert!(
            cache
                .stage_ready(&discovery, Some(&too_small), &diagnostics, 1.0)
                .is_none()
        );
        assert!(
            cache
                .stage_ready(&discovery, Some(&too_small), &[], 1.0)
                .is_none()
        );
        let mut images = ImageResources::default();
        let (_, diagnostics) = discovery.install(&mut images, limits);
        let ready = cache
            .stage_ready(&discovery, Some(&images), &diagnostics, 1.0)
            .unwrap();
        assert_eq!(ready.entry_count(), 2);
        let raster = &discovery.resources[0];
        let identity = &raster.key.source_snapshot;
        let mut changed_context = raster.key.selection_context;
        changed_context.viewport_width += 1;
        assert!(
            ready
                .lookup(identity, &raster.source, (16, 16), changed_context)
                .is_none()
        );
        assert!(
            ready
                .lookup(
                    identity,
                    "different source",
                    (16, 16),
                    raster.key.selection_context
                )
                .is_none()
        );
        assert!(
            ready
                .lookup(
                    identity,
                    &raster.source,
                    (16, 15),
                    raster.key.selection_context
                )
                .is_none()
        );
        let (_, _, scale_hits) = super::discover_with_selector_cached_impl(
            &dom,
            limits,
            |_| PaintColor::BLACK,
            0.5,
            |_, _| true,
            true,
            Some(&ready),
        );
        assert_eq!(scale_hits, 0);
    }

    #[test]
    fn previous_svg_cache_never_stages_warning_wrong_backing_or_limit() {
        let dom = parse(
            "<svg id='a' width='16' height='16'><rect width='16' height='16'/></svg><svg id='b' width='16' height='16'><rect width='16' height='16'/></svg>",
        );
        let limits = ImageLimits::default();
        let discovery = discover_inline_svgs(&dom, limits);
        let cache = super::SvgRasterCache::with_budget_bytes(16 * 1024 * 1024);
        let mut images = ImageResources::default();
        let (_, diagnostics) = discovery.install(&mut images, limits);
        let ready = cache
            .stage_ready(&discovery, Some(&images), &diagnostics, 1.0)
            .unwrap();
        assert_eq!(ready.entry_count(), 2);
        let warning_dom = parse(
            "<svg width='8' height='8'><defs><filter id='f'><feImage/></filter></defs><rect width='8' height='8' filter='url(#f)'/></svg>",
        );
        let warning = discover_inline_svgs(&warning_dom, limits);
        let mut warning_images = ImageResources::default();
        let (_, warning_diagnostics) = warning.install(&mut warning_images, limits);
        assert_eq!(warning.diagnostics.len(), 1);
        assert_eq!(
            warning.diagnostics[0].code,
            super::InlineSvgDiagnosticCode::UnsupportedFilter
        );
        assert_eq!(warning_diagnostics, []);
        assert!(
            ready
                .stage_ready(&warning, Some(&warning_images), &warning_diagnostics, 1.0)
                .is_none()
        );
        let mut wrong = ImageResources::default();
        for raster in &discovery.resources {
            let owned =
                crate::image::DecodedImage::from_pixels(16, 16, raster.image.pixels().to_vec())
                    .unwrap();
            wrong.insert(raster.key.clone(), owned, limits).unwrap();
        }
        assert!(
            ready
                .stage_ready(&discovery, Some(&wrong), &[], 1.0)
                .is_none()
        );
        let (failed, _, hits) = super::discover_with_selector_cached_impl(
            &dom,
            ImageLimits {
                max_width: 8,
                ..limits
            },
            |_| PaintColor::BLACK,
            1.0,
            |_, _| true,
            true,
            Some(&ready),
        );
        assert_eq!(hits, 0);
        assert_eq!(failed.resources.len(), 0);
        assert_eq!(failed.diagnostics.len(), 2);
        assert!(
            ready
                .stage_ready(&failed, None, &failed.diagnostics, 1.0)
                .is_none()
        );
    }

    #[test]
    fn previous_cache_stage_reason_distinguishes_install_identity_and_backing() {
        use super::CacheStageReason;
        let dom = parse("<svg width='16' height='16'><rect width='16' height='16'/></svg>");
        let limits = ImageLimits::default();
        let discovery = discover_inline_svgs(&dom, limits);
        let cache = super::SvgRasterCache::with_budget_bytes(16 * 1024 * 1024);
        let (none, reason) = cache.stage_ready_with_reason(&discovery, None, &[], 1.0);
        assert!(none.is_none());
        assert_eq!(reason, CacheStageReason::MissingImages);
        let (none, reason) =
            cache.stage_ready_with_reason(&discovery, Some(&ImageResources::default()), &[], 1.0);
        assert!(none.is_none());
        assert_eq!(reason, CacheStageReason::MissingOwner);
        let mut images = ImageResources::default();
        let (_, diagnostics) = discovery.install(&mut images, limits);
        let (ready, reason) =
            cache.stage_ready_with_reason(&discovery, Some(&images), &diagnostics, 1.0);
        assert_eq!(reason, CacheStageReason::Staged);
        assert_eq!(ready.unwrap().entry_count(), 1);
        let raster = &discovery.resources[0];
        let mut wrong_key = ImageResources::default();
        let mut key = raster.key.clone();
        key.selection_context.viewport_width += 1;
        wrong_key.insert(key, raster.image.clone(), limits).unwrap();
        let (none, reason) = cache.stage_ready_with_reason(&discovery, Some(&wrong_key), &[], 1.0);
        assert!(none.is_none());
        assert_eq!(reason, CacheStageReason::KeyMismatch);
        let mut wrong_backing = ImageResources::default();
        let owned = crate::image::DecodedImage::from_pixels(16, 16, raster.image.pixels().to_vec())
            .unwrap();
        wrong_backing
            .insert(raster.key.clone(), owned, limits)
            .unwrap();
        let (none, reason) =
            cache.stage_ready_with_reason(&discovery, Some(&wrong_backing), &[], 1.0);
        assert!(none.is_none());
        assert_eq!(reason, CacheStageReason::BackingMismatch);
        let store = [super::InlineSvgDiagnostic {
            node: Some(raster.owner),
            code: super::InlineSvgDiagnosticCode::StoreLimit,
            message: "generic test store refusal".to_owned(),
        }];
        let (none, reason) = cache.stage_ready_with_reason(&discovery, Some(&images), &store, 1.0);
        assert!(none.is_none());
        assert_eq!(reason, CacheStageReason::InstallDiagnostics);
    }

    #[test]
    fn previous_cache_stage_reason_distinguishes_warning_and_disabled_or_budgeted_snapshot() {
        use super::CacheStageReason;
        let limits = ImageLimits::default();
        let dom = parse("<svg width='16' height='16'><rect width='16' height='16'/></svg>");
        let discovery = discover_inline_svgs(&dom, limits);
        let mut images = ImageResources::default();
        let (_, diagnostics) = discovery.install(&mut images, limits);
        let zero = super::SvgRasterCache::default();
        let (next, reason) =
            zero.stage_ready_with_reason(&discovery, Some(&images), &diagnostics, 1.0);
        assert_eq!(reason, CacheStageReason::Disabled);
        assert_eq!(next.unwrap().entry_count(), 0);
        let small = super::SvgRasterCache::with_budget_bytes(1);
        let (next, reason) =
            small.stage_ready_with_reason(&discovery, Some(&images), &diagnostics, 1.0);
        assert_eq!(reason, CacheStageReason::TableBudget);
        assert_eq!(next.unwrap().entry_count(), 0);
        let warning_dom = parse(
            "<svg width='8' height='8'><defs><filter id='f'><feImage/></filter></defs><rect width='8' height='8' filter='url(#f)'/></svg>",
        );
        let warning = discover_inline_svgs(&warning_dom, limits);
        let mut warning_images = ImageResources::default();
        let (_, warning_diagnostics) = warning.install(&mut warning_images, limits);
        assert_eq!(warning.diagnostics.len(), 1);
        assert_eq!(warning_diagnostics, []);
        let (none, reason) = zero.stage_ready_with_reason(
            &warning,
            Some(&warning_images),
            &warning_diagnostics,
            1.0,
        );
        assert!(none.is_none());
        assert_eq!(reason, CacheStageReason::DiscoveryDiagnostics);
    }

    #[test]
    fn clean_svg_reuse_index_is_bounded_and_does_not_cross_passes() {
        use std::fmt::Write as _;
        let mut html = String::new();
        for i in 0..=super::MAX_REUSE_ENTRIES {
            write!(
                html,
                "<svg width='2' height='2' id='s{i}'><rect width='2' height='2'/></svg>"
            )
            .unwrap();
        }
        html.push_str("<svg width='2' height='2' id='s0'><rect width='2' height='2'/></svg>");
        write!(
            html,
            "<svg width='2' height='2' id='s{}'><rect width='2' height='2'/></svg>",
            super::MAX_REUSE_ENTRIES
        )
        .unwrap();
        let dom = parse(&html);
        for scale in [1.0, 2.0] {
            let limits = ImageLimits::default();
            let (expected, _) = super::discover_with_selector_impl(
                &dom,
                limits,
                |_| PaintColor::BLACK,
                scale,
                |_, _| true,
                false,
            );
            for _ in 0..2 {
                let (actual, hits) = super::discover_with_selector_impl(
                    &dom,
                    limits,
                    |_| PaintColor::BLACK,
                    scale,
                    |_, _| true,
                    true,
                );
                assert_eq!(hits, 1);
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn an_inline_svg_rasterises_its_shapes() {
        let dom = parse(
            "<!doctype html><body><svg width=10 height=10 viewBox='0 0 10 10'>\
             <rect x='2' y='2' width='6' height='6' fill='#ff0000'/></svg>",
        );
        let discovery = discover_inline_svgs(&dom, ImageLimits::default());

        assert_eq!(discovery.resources.len(), 1);
        assert_eq!(discovery.diagnostics, []);
        let raster = &discovery.resources[0];
        assert_eq!((raster.image.width(), raster.image.height()), (10, 10));
        assert_eq!(raster.image.pixel(4, 4), Some(Color::rgb(255, 0, 0)));
        assert_eq!(raster.image.pixel(9, 9), Some(Color::rgba(0, 0, 0, 0)));
        // The serialised subtree is what went to the rasteriser, with the
        // case-adjusted local names the parser produced.
        assert!(raster.source.contains("<rect"), "{}", raster.source);
    }

    #[test]
    fn an_inline_svg_filter_changes_the_raster_pixels() {
        let dom = parse(
            "<!doctype html><body><svg width=12 height=12 viewBox='0 0 12 12'>\
             <defs><filter id='f'><feGaussianBlur stdDeviation='1'/></filter></defs>\
             <rect x='4' y='4' width='4' height='4' fill='#ff0000' filter='url(#f)'/></svg>",
        );
        let discovery = discover_inline_svgs(&dom, ImageLimits::default());

        assert_eq!(discovery.resources.len(), 1);
        assert_eq!(discovery.diagnostics, []);
        let image = &discovery.resources[0].image;
        let centre = image.pixel(6, 6).expect("centre pixel");
        let edge = image.pixel(4, 6).expect("blurred edge pixel");
        assert_eq!(centre.red, 255);
        assert!(centre.alpha > 180, "{centre:?}");
        assert!(edge.alpha > 0 && edge.alpha < 255, "{edge:?}");
        assert_eq!(image.pixel(9, 9).map(|pixel| pixel.alpha), Some(0));
    }

    #[test]
    fn an_unsupported_inline_svg_filter_is_reported_not_silently_faked() {
        let dom = parse(
            "<!doctype html><body><svg width=8 height=8 viewBox='0 0 8 8'>\
             <defs><filter id='f'><feImage/></filter></defs>\
             <rect width='8' height='8' fill='#00ff00' filter='url(#f)'/></svg>",
        );
        let discovery = discover_inline_svgs(&dom, ImageLimits::default());

        assert_eq!(discovery.resources.len(), 1);
        assert_eq!(discovery.diagnostics.len(), 1);
        assert_eq!(
            discovery.diagnostics[0].code,
            super::InlineSvgDiagnosticCode::UnsupportedFilter
        );
        assert_eq!(
            discovery.resources[0].image.pixel(4, 4),
            Some(Color::rgb(0, 255, 0))
        );
    }

    /// An inline icon sprite is the common `<use>`/`<symbol>` case: the
    /// symbol is defined in `<defs>`, instantiated by `<use>`, and the
    /// resulting pixels must reach the display list like any other inline
    /// SVG raster.
    #[test]
    fn inline_svg_use_and_symbol_reach_the_display_list() {
        let document = crate::document::Document::parse(
            "<!doctype html><style>body{margin:0}</style>\
             <svg id='icon' width='20' height='20' viewBox='0 0 20 20'>\
             <defs><symbol id='tile' viewBox='0 0 10 10'>\
             <rect width='10' height='10' fill='#ff0000'/></symbol></defs>\
             <use href='#tile' x='10' y='0' width='10' height='10'/></svg>",
        );
        let limits = ImageLimits::default();
        let discovery = discover_inline_svgs(document.dom(), limits);
        assert_eq!(discovery.resources.len(), 1);
        assert!(
            discovery.diagnostics.is_empty(),
            "{:?}",
            discovery.diagnostics
        );
        assert_eq!(
            discovery.resources[0].image.pixel(15, 5),
            Some(Color::rgb(255, 0, 0)),
            "the use instance is in the raster"
        );
        assert_eq!(
            discovery.resources[0].image.pixel(5, 5),
            Some(Color::TRANSPARENT),
            "the symbol definition is not painted directly"
        );

        let mut images = ImageResources::default();
        let (installed, diagnostics) = discovery.install(&mut images, limits);
        assert_eq!(installed.len(), 1);
        assert_eq!(diagnostics, []);
        let render = document.render_with_images(
            crate::document::DocumentRenderOptions::default(),
            crate::document::DocumentBackends {
                text_measurer: &crate::layout::SimpleTextMeasurer,
                text_shaper: &crate::paint::ReferenceTextShaper,
                glyph_masks: &crate::paint::NoGlyphMasks,
                font_face_installer: None,
            },
            &images,
        );
        let destination = render
            .display
            .list
            .items()
            .iter()
            .find_map(|item| match item.command {
                crate::paint::DisplayCommand::Image(image) => Some(image.destination),
                _ => None,
            })
            .expect("the use-generated raster is painted as an image");
        assert_eq!(
            render.raster.surface.pixel(
                destination.origin.x as u32 + 15,
                destination.origin.y as u32 + 5
            ),
            Some(PaintColor::rgb(255, 0, 0))
        );
        assert_eq!(
            render.raster.surface.pixel(
                destination.origin.x as u32 + 5,
                destination.origin.y as u32 + 5
            ),
            Some(PaintColor::rgb(255, 255, 255)),
            "the symbol definition must not be painted to the left of the use instance"
        );
    }

    /// An `xlink:href` survives serialisation with its namespace prefix and is
    /// accepted by the same `<use>` resolver as an SVG 2 `href`.
    #[test]
    fn inline_svg_use_accepts_xlink_href_after_serialisation() {
        let dom = parse(
            "<!doctype html><body><svg width=4 height=4 viewBox='0 0 4 4'>\
             <defs><rect id='tile' width='4' height='4' fill='#ff0000'/></defs>\
             <use xlink:href='#tile'/></svg>",
        );
        let discovery = discover_inline_svgs(&dom, ImageLimits::default());
        assert_eq!(discovery.resources.len(), 1);
        assert!(
            discovery.diagnostics.is_empty(),
            "{:?}",
            discovery.diagnostics
        );
        assert_eq!(
            discovery.resources[0].image.pixel(2, 2),
            Some(Color::rgb(255, 0, 0))
        );
    }

    /// An external reference has no resource seam in the inline-SVG path, so
    /// it is reported and the use paints nothing rather than being mistaken
    /// for a local fragment or drawing stale pixels.
    #[test]
    fn an_external_inline_svg_use_is_reported_and_paints_nothing() {
        let dom = parse(
            "<!doctype html><body><svg width=10 height=10 viewBox='0 0 10 10'>\
             <defs><rect id='icon' width='10' height='10' fill='#ff0000'/></defs>\
             <use href='https://example.com/icons.svg#icon'/></svg>",
        );
        let discovery = discover_inline_svgs(&dom, ImageLimits::default());

        assert_eq!(discovery.resources.len(), 1);
        assert_eq!(
            discovery.resources[0].image.pixel(5, 5),
            Some(Color::TRANSPARENT)
        );
        assert_eq!(discovery.diagnostics.len(), 1);
        assert_eq!(
            discovery.diagnostics[0].code,
            super::InlineSvgDiagnosticCode::UnsupportedReference
        );
        assert_eq!(discovery.diagnostics[0].node, Some(only_svg(&dom)));
        assert!(
            discovery.diagnostics[0]
                .message
                .contains("external-document"),
            "{}",
            discovery.diagnostics[0].message
        );
    }

    #[test]
    fn the_raster_is_measured_from_the_geometry_attributes_and_painted() {
        let document = crate::document::Document::parse(
            "<!doctype html><style>body{margin:0}</style>\
             <svg id=icon width=20 height=10 viewBox='0 0 10 10'>\
             <rect width='10' height='10' fill='#0000ff'/></svg>",
        );
        let discovery = discover_inline_svgs(document.dom(), ImageLimits::default());
        let mut images = ImageResources::default();
        let (installed, diagnostics) = discovery.install(&mut images, ImageLimits::default());
        assert_eq!(installed.len(), 1);
        assert_eq!(diagnostics, []);

        let render = document.render_with_images(
            crate::document::DocumentRenderOptions::default(),
            crate::document::DocumentBackends {
                text_measurer: &crate::layout::SimpleTextMeasurer,
                text_shaper: &crate::paint::ReferenceTextShaper,
                glyph_masks: &crate::paint::NoGlyphMasks,
                font_face_installer: None,
            },
            &images,
        );

        // The box comes from width/height, and the raster from the same two
        // attributes: a 2:1 viewBox stretched into a 20x10 box.
        let icon = only_svg(document.dom());
        let box_size = render
            .layout
            .fragments
            .iter()
            .find_map(
                |fragment| match (&fragment.kind, fragment.source == Some(icon)) {
                    (FragmentKind::Box(geometry), true) => Some(geometry.content_rect.size),
                    _ => None,
                },
            )
            .expect("the svg element is laid out as a box");
        assert_eq!(
            box_size,
            PhysicalSize {
                width: 20.0,
                height: 10.0
            }
        );
        let destination = render
            .display
            .list
            .items()
            .iter()
            .find_map(|item| match item.command {
                crate::paint::DisplayCommand::Image(image) => Some(image.destination),
                _ => None,
            })
            .expect("the raster is painted as an image");
        assert_eq!(
            destination.size,
            crate::layout::PhysicalSize {
                width: 20.0,
                height: 10.0
            }
        );
        assert_eq!(
            render.raster.surface.pixel(
                destination.origin.x as u32 + 1,
                destination.origin.y as u32 + 1
            ),
            Some(PaintColor::rgb(0, 0, 255))
        );
    }

    #[test]
    fn device_scale_rasterises_inline_svg_at_device_size() {
        let dom = parse(
            "<!doctype html><body><svg width=24 height=24 viewBox='0 0 24 24'>\
             <circle cx=12 cy=12 r=10 fill=black/></svg>",
        );
        let limits = ImageLimits::default();
        let one = discover_inline_svgs(&dom, limits);
        let two = discover_inline_svgs_with_colors_at_scale(&dom, limits, |_| Color::BLACK, 2.0);
        assert_eq!(one.resources.len(), 1);
        assert_eq!(two.resources.len(), 1);
        assert_eq!(
            one.resources[0].image.intrinsic_size(),
            (24, 24),
            "CSS size at 1x"
        );
        assert_eq!(
            two.resources[0].image.intrinsic_size(),
            (48, 48),
            "device-size raster for a 2x display"
        );
        assert_ne!(
            one.resources[0].key.source_snapshot, two.resources[0].key.source_snapshot,
            "a different device scale needs a different raster identity"
        );
    }

    /// Installing the same markup twice keeps one resource, so a caller may
    /// run discovery every frame; changed markup gets a new resource id, which
    /// is what makes the display-list diff see the change.
    #[test]
    fn installing_unchanged_markup_reuses_the_resource_and_changed_markup_does_not() {
        let dom = parse(
            "<!doctype html><body><svg width=4 height=4><rect width=4 height=4 fill=black/></svg>",
        );
        let mut images = ImageResources::default();
        let limits = ImageLimits::default();
        let (first, diagnostics) = discover_inline_svgs(&dom, limits).install(&mut images, limits);
        assert_eq!(diagnostics, []);
        let (second, diagnostics) = discover_inline_svgs(&dom, limits).install(&mut images, limits);

        assert_eq!(diagnostics, []);
        assert_eq!(first, second);
        assert_eq!(images.len(), 1);

        // `span` would not do here: it is on the foreign-content breakout list,
        // so it closes the `svg` and leaves the serialised subtree identical.
        let changed = parse(
            "<!doctype html><body><svg width=4 height=4>\
             <g><rect width=4 height=4 fill=black/></g></svg>",
        );
        let (third, diagnostics) =
            discover_inline_svgs(&changed, limits).install(&mut images, limits);
        assert_eq!(diagnostics, []);
        assert_eq!(third.len(), 1);
        assert_ne!(
            third[0], first[0],
            "changed markup needs a new resource id so the display-list diff sees it"
        );
        assert_eq!(images.len(), 1, "the owner still holds exactly one raster");
    }

    /// `currentColor` decides the pixels, so the same markup in another colour
    /// is another raster: the owner's entry is replaced and the pixels follow
    /// the colour, rather than the old colour being kept under the same key.
    #[test]
    fn the_resolved_current_color_is_part_of_the_raster_identity() {
        // The value is quoted: unquoted, the tokenizer would read `currentColor/`.
        let dom = parse(
            "<!doctype html><body><svg width=4 height=4>\
             <rect width=4 height=4 fill='currentColor'/></svg>",
        );
        let limits = ImageLimits::default();
        let mut images = ImageResources::default();
        let green = PaintColor::rgb(0, 128, 0);
        let blue = PaintColor::rgb(0, 0, 255);

        let (first, diagnostics) =
            discover_inline_svgs_with_colors(&dom, limits, |_| green).install(&mut images, limits);
        assert_eq!(diagnostics, []);
        let (second, diagnostics) =
            discover_inline_svgs_with_colors(&dom, limits, |_| blue).install(&mut images, limits);
        assert_eq!(diagnostics, []);

        assert_eq!(first.len(), 1);
        assert_ne!(first[0], second[0], "a new colour needs a new resource id");
        assert_eq!(images.len(), 1, "the owner still holds exactly one raster");
        let owner = only_svg(&dom);
        let loaded = images.get_for_node(owner).expect("the raster is installed");
        assert_eq!(loaded.image.pixel(1, 1), Some(blue));
    }

    /// A `xlink:href` is in the `xlink` namespace and a null-namespace `href`
    /// is a different attribute. Reading the namespaced one through the
    /// null-namespace accessor returns `None`, which would silently drop every
    /// `xlink:href` reference on a page, so both directions are asserted.
    #[test]
    fn xlink_href_is_read_through_its_own_namespace() {
        let dom = parse(
            "<!doctype html><body><svg>\
             <use id=both xlink:href='#xlink-target' href='#null-target'></use>\
             <use id=namespaced xlink:href='#only-xlink'></use>\
             <use id=null-only href='#only-null'></use>\
             </svg>",
        );
        let node = |selector: &str| {
            select_all(
                &dom,
                dom.document(),
                &parse_selector_list(selector).expect("valid selector"),
                &MatchContext::default(),
            )[0]
        };

        assert_eq!(xlink_href(&dom, node("#both")), Some("#xlink-target"));
        assert_eq!(
            dom.attribute(node("#both"), "href")
                .expect("attributes are readable"),
            Some("#null-target"),
            "the null-namespace accessor must not see a xlink:href"
        );
        assert_eq!(xlink_href(&dom, node("#namespaced")), Some("#only-xlink"));
        assert_eq!(
            dom.attribute(node("#namespaced"), "href")
                .expect("attributes are readable"),
            None,
            "an xlink:href alone must not be readable as a plain href"
        );
        assert_eq!(
            xlink_href(&dom, node("#null-only")),
            None,
            "a null-namespace href is not a xlink:href"
        );
    }

    /// The namespace test is load-bearing: an HTML element with the local name
    /// `svg` is unknown markup that lays out as ordinary flow content, and
    /// rasterising it would replace real page content with an empty image.
    ///
    /// The parser puts a `<svg>` start tag in the SVG namespace, so the guard
    /// can only be exercised against an element built through the DOM API -
    /// which is what `document.createElement("svg")` produces, and what a
    /// script gets.
    #[test]
    fn an_html_element_named_svg_is_not_rasterised() {
        let mut dom = parse("<!doctype html><body><p>text</p>");
        let body = select_all(
            &dom,
            dom.document(),
            &parse_selector_list("body").expect("valid selector"),
            &MatchContext::default(),
        )[0];
        let fake = dom.create_element("svg");
        dom.append_child(body, fake).expect("append the element");
        let rect = dom.create_element("rect");
        dom.set_attribute(rect, "width", "4").expect("set width");
        dom.set_attribute(rect, "height", "4").expect("set height");
        dom.append_child(fake, rect).expect("append the child");

        assert_eq!(element(&dom, fake).namespace, crate::dom::Namespace::Html);
        let discovery = discover_inline_svgs(&dom, ImageLimits::default());
        assert!(
            discovery.resources.is_empty(),
            "an HTML-namespace svg is not foreign content and must keep its own layout"
        );
        assert_eq!(discovery.diagnostics, []);

        // The parser's own namespace assignment is the other half, and it is
        // what the guard exists to respect.
        let parsed = parse("<!doctype html><body><svg><rect width=4 height=4/></svg>");
        assert_eq!(
            element(&parsed, only_svg(&parsed)).namespace,
            crate::dom::Namespace::Svg
        );
        assert_eq!(
            discover_inline_svgs(&parsed, ImageLimits::default())
                .resources
                .len(),
            1
        );
    }

    /// A nested `svg` is already inside the outer raster, so rasterising it
    /// again would draw the same geometry twice. An `svg` reached through an
    /// SVG HTML integration point is a different case: the content between them
    /// is HTML, so the inner icon is not in the outer raster.
    #[test]
    fn a_nested_svg_is_rasterised_once_unless_an_html_island_separates_them() {
        let nested = parse(
            "<!doctype html><body><svg width=8 height=8>\
             <g><svg width=4 height=4><rect width=4 height=4 fill=black/></svg></g></svg>",
        );
        let island = parse(
            "<!doctype html><body><svg width=8 height=8><foreignObject width=8 height=8>\
             <svg width=4 height=4><rect width=4 height=4 fill=black/></svg>\
             </foreignObject></svg>",
        );

        let nested_discovery = discover_inline_svgs(&nested, ImageLimits::default());
        assert_eq!(nested_discovery.resources.len(), 1);
        assert_eq!(nested_discovery.resources[0].owner, only_svg(&nested));

        let island_discovery = discover_inline_svgs(&island, ImageLimits::default());
        assert_eq!(
            island_discovery.resources.len(),
            2,
            "an svg inside a foreignObject is not part of the outer raster"
        );
    }

    /// SVG 2 §3.2.1's never-rendered element types, as the specification text
    /// lists them. The user-agent sheet in `document.rs` carries a rule over
    /// these names, and this is what stops the two copies drifting.
    #[test]
    fn the_never_rendered_element_list_matches_svg_2() {
        assert_eq!(
            NEVER_RENDERED_SVG_ELEMENTS,
            [
                "clipPath",
                "defs",
                "desc",
                "linearGradient",
                "marker",
                "mask",
                "metadata",
                "pattern",
                "radialGradient",
                "script",
                "style",
                "title",
            ]
        );
        assert_eq!(
            SVG_HTML_INTEGRATION_POINTS,
            ["foreignObject", "desc", "title"]
        );
    }

    #[test]
    fn never_rendered_svg_elements_take_no_part_in_layout() {
        let document = crate::document::Document::parse(
            "<!doctype html><svg id=icon width=8 height=8><title>Star</title>\
             <desc>A five pointed star</desc><defs><rect width=8 height=8 fill=black/></defs>\
             <rect width=8 height=8 fill=black/></svg>",
        );
        let render = document.render_reference(crate::document::DocumentRenderOptions::default());
        for selector in ["title", "desc", "defs"] {
            let node = select_all(
                document.dom(),
                document.dom().document(),
                &parse_selector_list(selector).expect("valid selector"),
                &MatchContext::default(),
            )[0];
            assert!(
                render
                    .layout
                    .fragments
                    .iter()
                    .all(|f| f.source != Some(node)),
                "a {selector} element is never rendered, so it must have no box"
            );
        }
        // The icon itself does get one, or the rule would have fixed the
        // problem by hiding everything.
        let icon = only_svg(document.dom());
        assert!(
            render
                .layout
                .fragments
                .iter()
                .any(|f| f.source == Some(icon)),
            "the svg element is laid out as a box"
        );
    }

    #[test]
    fn geometry_reads_width_height_and_the_camel_case_view_box() {
        let dom = parse(
            "<!doctype html><body>\
             <svg id=explicit width='24' height='16' viewBox='0 0 48 32'></svg>\
             <svg id=viewbox-only viewBox='0 0 10 4'></svg>\
             <svg id=percent width='100%' height='50%' viewBox='0 0 30 20'></svg>\
             <svg id=em width='2em' height='16px' viewBox='0 0 30 20'></svg>\
             <svg id=bare></svg>",
        );
        let geometry = |selector: &str| {
            let node = select_all(
                &dom,
                dom.document(),
                &parse_selector_list(selector).expect("valid selector"),
                &MatchContext::default(),
            )[0];
            svg_geometry(element(&dom, node))
        };

        assert_eq!(
            geometry("#explicit"),
            SvgGeometry {
                width: Some(24.0),
                height: Some(16.0),
                view_box: Some((0.0, 0.0, 48.0, 32.0)),
            }
        );
        // A missing or percentage dimension falls back to the viewBox extent.
        assert_eq!(geometry("#viewbox-only").used_width(), Some(10.0));
        assert_eq!(geometry("#viewbox-only").used_height(), Some(4.0));
        assert_eq!(geometry("#percent").used_width(), Some(30.0));
        assert_eq!(geometry("#percent").used_height(), Some(20.0));
        // A `px` length is a user unit; a font-relative one is not a count of
        // user units and is rejected rather than read as its number.
        assert_eq!(geometry("#em").used_height(), Some(16.0));
        assert_eq!(geometry("#em").used_width(), Some(30.0));
        // With neither, the raster falls back to the SVG default viewport.
        assert_eq!(geometry("#bare").raster_size(), (300, 150));
        // The box and the raster read the same two attributes.
        assert_eq!(geometry("#explicit").raster_size(), (24, 16));
        assert_eq!(geometry("#viewbox-only").raster_size(), (10, 4));
    }

    /// The node budget is reported, so a truncated pass never looks complete.
    #[test]
    fn the_node_budget_is_reported() {
        let dom =
            parse("<!doctype html><body><svg width=4 height=4><rect width=4 height=4/></svg>");
        let discovery = discover_inline_svgs(
            &dom,
            ImageLimits {
                max_discovery_nodes: 1,
                ..ImageLimits::default()
            },
        );

        assert_eq!(discovery.diagnostics.len(), 1);
        assert_eq!(
            discovery.diagnostics[0].code,
            super::InlineSvgDiagnosticCode::NodeLimit
        );
    }
}
