//! Retained layer tree and banded compositor for scrolling.
//!
//! Layout owns geometry and display-list construction; this module owns the
//! retained frame that survives between scroll positions. A scene is split
//! into three kinds of retained surface:
//!
//! - **root segments**: contiguous runs of ordinary display items between
//!   top-level scopes, split by coordinate space so fixed content keeps
//!   viewport coordinates and document content follows the scroll;
//! - **layers**: a top-level stacking context (transform/opacity) or sticky
//!   scope, rasterized once in its own space and composited through its own
//!   matrix and alpha;
//! - **bands**: every surface is cut into fixed-height bands, so a long
//!   document does not need one giant allocation and a scroll only rasterizes
//!   the bands that were not already cached. Bands and effect surfaces share
//!   a per-scene pixel budget, so scrolling through a long page is bounded.
//!
//! Fixed content is rasterized into a viewport-sized source and composited
//! without the scroll translation. A sticky scope is rasterized untransformed
//! and displaced at composite time, so its bands survive a scroll. Scale,
//! rotate and skew layers are supported by inverse-mapping the viewport into
//! source-local coordinates when choosing bands, then compositing the
//! untransformed source through the affine matrix.
//!
//! A top-level stacking context with a `filter` or `mask` is retained as one
//! effect surface instead of independent bands: filters move pixels (a blur
//! reaches across band boundaries and a drop shadow shifts them), so the
//! effect must see the layer's whole input and run exactly once before the
//! surface is composited. The surface is the layer's content bounds expanded
//! by the filter's reach, which costs more memory than a band but keeps the
//! result pixel-identical to the complete raster's offscreen pass.
//!
//! A top-level stacking context that is open inside an ambient clip is retained
//! when every inherited clip is a pixel-aligned rectangle and the scope has no
//! filter or mask. Document scopes replay the clips into their cached source,
//! then clip the composite result; identity viewport scopes apply the clips at
//! composite time. A transformed document scope also reproduces the reference's
//! viewport-sized offscreen: the warp is expressed in reference coordinates
//! and samples the document-anchored source through a per-frame offset, so
//! content the reference clipped before transforming cannot appear.
//!
//! The compositor is deliberately conservative. A non-normal blend mode, a
//! rounded or viewport-space inherited clip on an extracted scope, nested
//! sticky, a layer wider than the 8192px raster ceiling, or an effect surface
//! above the retained-effect limits returns `None` and the caller keeps the
//! complete-raster path.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::image::ImageResources;
use crate::layout::{PhysicalPoint, PhysicalRect, PhysicalSize, StickyConstraint};

use super::color::Color;
use super::display_list::{
    BlendMode, ClipShape, DisplayCommand, DisplayItem, DisplayList, FilterEffect, FontInstanceId,
    GlyphId, MaskLayer, PaintCoordinateSpace, Transform2D,
};
use super::raster::{
    CpuRasterOutput, CpuRasterizer, FilterOutset, GlyphMask, GlyphMaskProvider,
    PARALLEL_BAND_MAX_CLIP_DEPTH, RasterCancelled, RasterControl, Surface, apply_layer_effects,
    clip_shape_bounds, composite_cached_surface, composite_surface,
    composite_surface_with_clip_shapes, composite_surface_with_source_clip, filter_outset,
    parallel_clip_storage_bound, translate_clip_shape,
};
use super::sticky::sticky_displacement;

/// Report why the retained compositor refused a scene when
/// `RENDER_DEBUG_COMPOSITOR` is set, then take the conservative path.
macro_rules! compositor_refuse {
    ($($arg:tt)*) => {{
        if std::env::var_os("RENDER_DEBUG_COMPOSITOR").is_some() {
            eprintln!("compositor fallback: {}", format!($($arg)*));
        }
        return None;
    }};
}

/// The physical height of one retained compositor band.
pub const DEFAULT_COMPOSITOR_BAND_HEIGHT: u32 = 512;

/// The widest effect surface the retained compositor will allocate.
///
/// This matches the rasterizer's general layer ceiling: a layer this wide is
/// already too expensive to retain as one offscreen surface.
const MAX_EFFECT_SURFACE_WIDTH: f32 = 8192.0;

/// The tallest effect surface the retained compositor will allocate.
///
/// A filtered or masked layer cannot be cut into bands without either
/// duplicating the effect work or getting the pixels wrong, so a very tall
/// layer would need one large surface. Falling back to the complete raster at
/// this point keeps peak memory bounded.
const MAX_EFFECT_SURFACE_HEIGHT: f32 = 4096.0;

/// The total pixel budget for one cached effect surface.
///
/// A 4M-pixel layer is about 16 MiB of `Color` pixels; the blur scratch
/// buffers are the larger cost because they store four `f32` channels.
const MAX_EFFECT_SURFACE_PIXELS: f32 = 4_194_304.0;

/// Cache key component reserved for the single effect surface of a layer.
///
/// Band indices are physical band numbers and can never reach `u32::MAX`.
const EFFECT_SURFACE_BAND: u32 = u32::MAX;

/// Transparent padding that keeps bilinear layer-edge sampling identical to
/// the complete raster's viewport-sized offscreen surface.
const EFFECT_SURFACE_MARGIN: f32 = 1.0;

/// A transformed, transparent, filtered, masked or sticky top-level scope.
#[derive(Clone, Debug, PartialEq)]
struct CompositedLayer {
    /// The display-list range, excluding the push/pop commands themselves.
    start: usize,
    end: usize,
    /// Untransformed bounds. Document layers use the item union; viewport
    /// layers use the viewport rectangle so a viewport-space item keeps its
    /// viewport coordinates.
    bounds: PhysicalRect,
    transform: Transform2D,
    opacity: f32,
    space: PaintCoordinateSpace,
    /// A sticky scope's displacement is resolved from the current scroll
    /// offset at composite time; the source bands stay fixed.
    sticky: Option<StickyConstraint>,
    /// A top-level `filter`, applied once to the whole effect surface before
    /// it is composited.
    filter: Option<FilterEffect>,
    /// A top-level `mask-image`, sampled in document or viewport coordinates
    /// and applied after the filter.
    mask: Option<MaskLayer>,
    /// Clips that were open when this scope started.
    ///
    /// A document layer replays them while rasterizing its source and also
    /// clips the composite result; an identity viewport layer applies them at
    /// composite time in viewport coordinates.
    clips: Vec<InheritedClip>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayerOp {
    Segment(usize),
    Layer(usize),
}

#[derive(Clone, Debug, PartialEq)]
struct RootSegment {
    start: usize,
    end: usize,
    bounds: PhysicalRect,
    space: PaintCoordinateSpace,
    /// Clips that were already open when this segment starts.
    ///
    /// A segment normally begins before its own clip commands, so this is
    /// empty. It is non-empty when a coordinate-space change split the display
    /// list inside a clip: the document side replays the clip while
    /// rasterizing its bands, and the viewport side applies it at composite
    /// time because its source surface is scroll-independent.
    clips: Vec<InheritedClip>,
}

/// One clip open at a root-segment boundary.
#[derive(Clone, Copy, Debug, PartialEq)]
struct InheritedClip {
    shape: ClipShape,
    space: PaintCoordinateSpace,
}

/// Transparent padding around a transformed layer's retained source.
///
/// Bilinear sampling at a source edge reads the neighboring texel. A layer
/// surface that ends exactly at its content bounds would drop that sample,
/// while the complete raster's viewport-sized offscreen supplies transparent
/// padding. One physical pixel reproduces it.
const LAYER_SAMPLING_MARGIN: f32 = 1.0;

/// Per-frame compositor counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompositorStats {
    /// Completed frames.
    pub frames: u64,
    /// Bands rasterized since the cache was built.
    pub bands_rasterized: u64,
    /// Bands rasterized by the most recent frame.
    pub last_frame_bands: u32,
    /// Bands currently retained.
    pub cached_bands: u32,
    /// Pixel storage retained by bands and effect surfaces (excludes scratch space).
    pub cached_bytes: usize,
    /// Surfaces dropped to make room since the cache was built.
    pub evicted_bands: u64,
    /// Cold band pairs actually started with a scoped helper.
    pub parallel_band_pairs: u64,
}

type BandKey = (u8, usize, u32);

// A single scoped helper across all compositor caches in this process. The
// permit stays held until the prefetched surface is consumed or discarded,
// not merely until its helper thread joins.
const MAX_COLD_BAND_EXTRA_BYTES: usize = 8 * 1024 * 1024;
const COLD_BAND_HELPER_STACK: usize = 512 * 1024;
const MIN_PARALLEL_BAND_BYTES: usize = 512 * 1024;
const MAX_PARALLEL_CACHED_GLYPHS: usize = 512;
const MAX_PARALLEL_PREFLIGHT_ITEMS: usize = 4096;
const MAX_PARALLEL_PREFLIGHT_GLYPHS: usize = 65_536;
const GLYPH_SNAPSHOT_ENTRY_RESERVE: usize = 256;
const PARALLEL_FIXED_METADATA_RESERVE: usize = 64 * 1024;
static COLD_BAND_HELPER_IN_USE: AtomicBool = AtomicBool::new(false);

struct ColdBandPermit;

impl ColdBandPermit {
    fn try_acquire() -> Option<Self> {
        COLD_BAND_HELPER_IN_USE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for ColdBandPermit {
    fn drop(&mut self) {
        COLD_BAND_HELPER_IN_USE.store(false, Ordering::Release);
    }
}

#[derive(Clone, Copy)]
struct ParallelBandInput {
    viewport: PhysicalSize,
    origin: PhysicalPoint,
}

struct ParallelBandPair {
    permit: ColdBandPermit,
    first: Result<CpuRasterOutput, RasterCancelled>,
    second: Result<CpuRasterOutput, RasterCancelled>,
}

struct PrefetchedBand {
    key: BandKey,
    raster: Result<CpuRasterOutput, RasterCancelled>,
    _permit: ColdBandPermit,
}

// Only ordinary paint commands without effect surfaces or image resampling
// qualify. Reserve the helper's stack, bounded clip stack and cached-mask map
// before allocating its one extra surface. Cached glyph coverage is shared,
// not copied; no new glyph-cache allocation or missing-glyph diagnostic is
// permitted on this path.
fn parallel_band_size_allowed(viewport: PhysicalSize) -> bool {
    let Some(pixel_bytes) = usize::try_from(ceil_to_u32(viewport.width))
        .ok()
        .and_then(|width| {
            usize::try_from(ceil_to_u32(viewport.height))
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .and_then(|pixels| pixels.checked_mul(size_of::<Color>()))
    else {
        return false;
    };
    let reserve = COLD_BAND_HELPER_STACK
        + parallel_clip_storage_bound()
        + MAX_PARALLEL_CACHED_GLYPHS * GLYPH_SNAPSHOT_ENTRY_RESERVE
        + PARALLEL_FIXED_METADATA_RESERVE;
    pixel_bytes >= MIN_PARALLEL_BAND_BYTES
        && pixel_bytes
            .checked_add(reserve)
            .is_some_and(|bytes| bytes <= MAX_COLD_BAND_EXTRA_BYTES)
}

type ParallelGlyphKey = (FontInstanceId, GlyphId, u32);

struct ParallelGlyphSnapshot {
    masks: HashMap<ParallelGlyphKey, Arc<GlyphMask>>,
}

impl GlyphMaskProvider for ParallelGlyphSnapshot {
    fn mask(&self, font: FontInstanceId, glyph: GlyphId, font_size: f32) -> Option<GlyphMask> {
        self.shared_mask(font, glyph, font_size)
            .map(|mask| (*mask).clone())
    }

    fn shared_mask(
        &self,
        font: FontInstanceId,
        glyph: GlyphId,
        font_size: f32,
    ) -> Option<Arc<GlyphMask>> {
        self.masks
            .get(&(font, glyph, font_size.to_bits()))
            .map(Arc::clone)
    }
}

fn parallel_glyph_snapshot(
    items: &[DisplayItem],
    glyphs: &dyn GlyphMaskProvider,
    control: Option<&dyn RasterControl>,
) -> Option<ParallelGlyphSnapshot> {
    use crate::css::properties::BorderStyle;

    if items.len() > MAX_PARALLEL_PREFLIGHT_ITEMS {
        return None;
    }
    let mut depth = 0_usize;
    let mut glyph_count = 0_usize;
    let mut masks = HashMap::new();
    for item in items {
        if control.is_some_and(RasterControl::is_cancelled) {
            return None;
        }
        match &item.command {
            DisplayCommand::SolidRect { .. }
            | DisplayCommand::TextDecoration(_)
            | DisplayCommand::ListMarker(_)
            | DisplayCommand::LinearGradient(_)
            | DisplayCommand::RadialGradient(_)
            | DisplayCommand::ConicGradient(_) => {}
            DisplayCommand::Border(border)
                if border.styles.iter().all(|style| {
                    matches!(
                        style,
                        BorderStyle::None | BorderStyle::Hidden | BorderStyle::Solid
                    )
                }) => {}
            DisplayCommand::PushClip(_) => {
                depth += 1;
                if depth > PARALLEL_BAND_MAX_CLIP_DEPTH {
                    return None;
                }
            }
            DisplayCommand::PopClip => depth = depth.checked_sub(1)?,
            DisplayCommand::GlyphRun(run) => {
                glyph_count = glyph_count.checked_add(run.glyphs.len())?;
                if glyph_count > MAX_PARALLEL_PREFLIGHT_GLYPHS {
                    return None;
                }
                for (index, glyph) in run.glyphs.iter().enumerate() {
                    if index.is_multiple_of(128) && control.is_some_and(RasterControl::is_cancelled)
                    {
                        return None;
                    }
                    let key = (run.font, glyph.glyph, run.font_size.to_bits());
                    let at_limit = masks.len() >= MAX_PARALLEL_CACHED_GLYPHS;
                    if let std::collections::hash_map::Entry::Vacant(entry) = masks.entry(key) {
                        if at_limit {
                            return None;
                        }
                        let mask = glyphs.cached_mask_for_parallel(
                            run.font,
                            glyph.glyph,
                            run.font_size,
                        )?;
                        entry.insert(mask);
                    }
                }
            }
            // No provider side effects, unbounded image/shadow scratch,
            // stacking scopes, or diagnostic-bearing commands in a helper.
            _ => return None,
        }
    }
    (depth == 0).then_some(ParallelGlyphSnapshot { masks })
}

/// At 1920 pixels wide, 64 MiB holds seventeen full-height document bands.
/// Bound metadata separately for scenes with many small layers.
const MAX_BAND_BYTES: usize = 64 * 1024 * 1024;
const MAX_BANDS: usize = 4096;

#[derive(Clone, Debug)]
struct CachedBand {
    surface: Surface,
    offset: PhysicalPoint,
    opaque: bool,
    reused: bool,
}

impl CachedBand {
    fn new(mut surface: Surface, trim: bool, check_opacity: bool) -> Self {
        let offset = if trim {
            surface.trim_transparent_edges()
        } else {
            PhysicalPoint::default()
        };
        let opaque = check_opacity && surface.pixels().iter().all(|color| color.alpha == u8::MAX);
        Self {
            surface,
            offset,
            opaque,
            reused: false,
        }
    }
}

#[derive(Debug, Default)]
struct BandCache {
    entries: HashMap<BandKey, CachedBand>,
    order: VecDeque<BandKey>,
    bytes: usize,
    evictions: u64,
}

impl BandCache {
    fn get(&mut self, key: BandKey) -> Option<&CachedBand> {
        let band = self.entries.get_mut(&key)?;
        band.reused = true;
        Some(band)
    }

    /// Called only on a miss. Give recently reused bands a second chance
    /// without moving queue entries on every scroll frame.
    fn insert(&mut self, key: BandKey, band: CachedBand, budget: usize) -> Cow<'_, CachedBand> {
        let bytes = size_of_val(band.surface.pixels());
        if bytes > budget {
            // A large fixed layer can still be composited this frame.
            return Cow::Owned(band);
        }
        while self.bytes > budget - bytes || self.entries.len() >= MAX_BANDS {
            let oldest = self.order.pop_front().expect("one queue slot per band");
            let entry = self.entries.get_mut(&oldest).expect("queued band");
            if std::mem::take(&mut entry.reused) {
                self.order.push_back(oldest);
                continue;
            }
            self.bytes -= size_of_val(entry.surface.pixels());
            self.entries.remove(&oldest);
            self.evictions = self.evictions.saturating_add(1);
        }
        self.order.push_back(key);
        self.bytes += bytes;
        Cow::Borrowed(self.entries.entry(key).or_insert(band))
    }
}

#[derive(Debug, Default)]
struct CompositorState {
    bands: BandCache,
    /// Root-segment bands whose cached surface contains partial transparency.
    /// Those bands paint their items directly over the destination so the
    /// source-over rounding matches the complete raster exactly. Fully opaque
    /// and fully transparent bands stay on the cached fast path.
    direct_bands: HashSet<BandKey>,
    stats: CompositorStats,
}

/// A retained composited scene.
///
/// `render` only touches bands that intersect the requested scroll viewport;
/// older bands remain available within the cache budget. The browser's page
/// state and render worker share it, so a scroll job does not need to rebuild
/// layout or the display list.
#[derive(Debug)]
pub struct CompositorCache {
    display_list: Arc<DisplayList>,
    segments: Vec<RootSegment>,
    layers: Vec<CompositedLayer>,
    ops: Vec<LayerOp>,
    background: Color,
    viewport: PhysicalSize,
    band_height: u32,
    band_budget: usize,
    exact_alpha: bool,
    state: Mutex<CompositorState>,
}

impl CompositorCache {
    /// Builds a compositor for `display_list`.
    ///
    /// `None` means the scene uses a command the retained path cannot replay
    /// independently, and the caller must use the conservative raster path.
    #[must_use]
    #[allow(
        clippy::too_many_lines,
        reason = "the extraction walk is one state machine over the display list; splitting it would duplicate the root-segment bookkeeping"
    )]
    pub fn from_display_list(display_list: Arc<DisplayList>, background: Color) -> Option<Self> {
        let items = display_list.items();
        let viewport = display_list.viewport;
        let mut segments = Vec::new();
        let mut layers = Vec::new();
        let mut ops = Vec::new();
        let mut index = 0_usize;
        let mut root_start = 0_usize;
        let mut root_space: Option<PaintCoordinateSpace> = None;
        let mut root_clips: Vec<InheritedClip> = Vec::new();
        let mut active_clips: Vec<InheritedClip> = Vec::new();
        let mut clip_depth = 0_usize;
        while index < items.len() {
            let item = &items[index];
            let space = item.coordinate_space;
            match &item.command {
                DisplayCommand::PushClip(_) | DisplayCommand::PopClip => {
                    if root_space.is_none() {
                        root_space = Some(space);
                    }
                    if root_space != Some(space) {
                        split_root_segment(
                            items,
                            viewport,
                            &mut root_start,
                            &mut root_space,
                            &root_clips,
                            index,
                            space,
                            &mut segments,
                            &mut ops,
                        )?;
                        root_clips.clone_from(&active_clips);
                    }
                    match item.command {
                        DisplayCommand::PushClip(shape) => {
                            active_clips.push(InheritedClip { shape, space });
                            clip_depth += 1;
                        }
                        DisplayCommand::PopClip => {
                            active_clips.pop();
                            clip_depth = clip_depth.saturating_sub(1);
                        }
                        _ => unreachable!("matched clip commands"),
                    }
                    index += 1;
                }
                DisplayCommand::PushSticky(constraint) => {
                    // A sticky scope is a retained layer with a displacement
                    // resolved from the current scroll offset. Nested sticky or
                    // a stacking context inside it would need the outer
                    // displacement when rebasing the inner transform pivot, so
                    // keep those on the complete-raster path for now.
                    // A document clip opened outside the sticky scope follows
                    // the page, not the displaced box. Pixel-aligned rectangles
                    // can be intersected at composite time without changing
                    // antialiasing or applying fractional coverage twice.
                    if space != PaintCoordinateSpace::Document || active_clips.iter().any(|clip| {
                        clip.space != PaintCoordinateSpace::Document
                            || !matches!(clip.shape, ClipShape::Rect(rect) if rect_is_pixel_aligned(rect))
                    }) {
                        compositor_refuse!("sticky scope in viewport space or under an unsupported clip");
                    }
                    let Some(end) = matching_sticky_pop(items, index) else {
                        compositor_refuse!("sticky scope has no matching pop");
                    };
                    if items[index + 1..end].iter().any(|item| {
                        item.coordinate_space != PaintCoordinateSpace::Document
                            || matches!(
                                &item.command,
                                DisplayCommand::PushSticky(_)
                                    | DisplayCommand::PopSticky
                                    | DisplayCommand::PushStackingContext(_)
                                    | DisplayCommand::PopStackingContext
                                    | DisplayCommand::PushTransform(_)
                                    | DisplayCommand::PopTransform
                            )
                    }) {
                        compositor_refuse!("sticky scope contains a nested scope or viewport item");
                    }
                    push_segment(
                        items,
                        viewport,
                        root_start,
                        index,
                        root_space,
                        &root_clips,
                        &mut segments,
                        &mut ops,
                    )?;
                    let Some(bounds) = item_bounds(&items[index + 1..end]) else {
                        compositor_refuse!("sticky scope has no item bounds");
                    };
                    let bounds = pixel_aligned_rect(bounds);
                    if bounds.size.width > MAX_EFFECT_SURFACE_WIDTH {
                        compositor_refuse!("sticky layer is wider than {MAX_EFFECT_SURFACE_WIDTH}");
                    }
                    let layer = layers.len();
                    layers.push(CompositedLayer {
                        start: index + 1,
                        end,
                        bounds,
                        transform: Transform2D::default(),
                        opacity: 1.0,
                        space: PaintCoordinateSpace::Document,
                        sticky: Some(**constraint),
                        filter: None,
                        mask: None,
                        clips: active_clips.clone(),
                    });
                    ops.push(LayerOp::Layer(layer));
                    index = end + 1;
                    root_start = index;
                    root_space = None;
                    root_clips.clone_from(&active_clips);
                }
                DisplayCommand::PushStackingContext(context) => {
                    // A context inside an ambient clip would need that clip
                    // copied into its layer and removed from the root segment.
                    // The conservative answer is the complete raster path.
                    let start = index + 1;
                    let Some(end) = matching_pop(items, index) else {
                        compositor_refuse!("stacking context has no matching pop");
                    };
                    if start == end {
                        // An empty scope paints no pixels. Leave the balanced
                        // push/pop in the surrounding segment so the band
                        // rasterizer replays it; extracting a layer would
                        // require an empty bounds rectangle.
                        if root_space.is_some_and(|current| current != space) {
                            compositor_refuse!("empty scope changes coordinate space");
                        }
                        root_space = Some(space);
                        index = end + 1;
                        continue;
                    }
                    if context.blend_mode != BlendMode::Normal {
                        compositor_refuse!("non-normal blend mode {:?}", context.blend_mode);
                    }
                    if items[start..end]
                        .iter()
                        .any(|item| item.coordinate_space != space)
                    {
                        compositor_refuse!("scope mixes coordinate spaces");
                    }
                    if items[start..end].iter().any(|item| {
                        matches!(
                            &item.command,
                            DisplayCommand::PushSticky(_)
                                | DisplayCommand::PopSticky
                                | DisplayCommand::PushTransform(_)
                                | DisplayCommand::PopTransform
                        )
                    }) {
                        compositor_refuse!("scope contains a nested sticky or transform command");
                    }
                    let raw_bounds = if space == PaintCoordinateSpace::Viewport {
                        viewport_rect(viewport)
                    } else {
                        let Some(bounds) = item_bounds(&items[start..end]) else {
                            compositor_refuse!("scope has no item bounds");
                        };
                        bounds
                    };
                    let has_effect = context.filter.is_some() || context.mask.is_some();
                    let content_bounds = if space == PaintCoordinateSpace::Document && !has_effect {
                        pixel_aligned_rect(raw_bounds)
                    } else {
                        raw_bounds
                    };
                    let translation_only = context.transform.is_translation();
                    let inherited = if clip_depth == 0 {
                        Vec::new()
                    } else {
                        // A scope inside an ambient clip is extracted when that
                        // clip can be reproduced exactly. An identity or
                        // translation-only scope defers rectangle and rounded
                        // rectangle clips to composite time: the reference
                        // rasterizer folds the translation into the paint
                        // offset, so an ancestor clip applies *after* it.
                        // Effects still need the clip applied to their input
                        // before the filter runs, which is only exact when the
                        // clip shares the layer's coordinate space.
                        if active_clips.iter().any(|clip| {
                            !matches!(
                                clip.shape,
                                ClipShape::Rect(_) | ClipShape::RoundedRect { .. }
                            )
                        }) {
                            compositor_refuse!(
                                "scope inside an unsupported clip shape (only rect and rounded rect are composited)"
                            );
                        }
                        if has_effect {
                            if !translation_only {
                                compositor_refuse!(
                                    "effect scope inside a clip has a non-translation transform"
                                );
                            }
                            if active_clips.iter().any(|clip| clip.space != space) {
                                compositor_refuse!(
                                    "effect scope has a clip from another coordinate space"
                                );
                            }
                        } else if !translation_only {
                            // A scaled, rotated or skewed scope clips its
                            // source before the warp. Only a pixel-aligned
                            // rectangle is exact on that path.
                            if active_clips.iter().any(|clip| {
                                !matches!(clip.shape, ClipShape::Rect(rect) if rect_is_pixel_aligned(rect))
                            }) {
                                compositor_refuse!(
                                    "non-translation scope inside a clip needs pixel-aligned rects"
                                );
                            }
                            match space {
                                PaintCoordinateSpace::Document => {
                                    if active_clips
                                        .iter()
                                        .any(|clip| clip.space != PaintCoordinateSpace::Document)
                                    {
                                        compositor_refuse!(
                                            "document scope has a viewport-space clip"
                                        );
                                    }
                                }
                                PaintCoordinateSpace::Viewport => {
                                    if !context.transform.is_identity() {
                                        compositor_refuse!(
                                            "transformed viewport scope inside a clip"
                                        );
                                    }
                                }
                            }
                        }
                        active_clips.clone()
                    };
                    let mut bounds = if has_effect || space == PaintCoordinateSpace::Viewport {
                        content_bounds
                    } else {
                        inflate_rect(content_bounds, LAYER_SAMPLING_MARGIN)
                    };
                    // A translation-only layer can be much wider than the
                    // raster ceiling (a carousel track holding every slide).
                    // Under a horizontal translation only a narrow source
                    // interval can reach the viewport and its inherited clips,
                    // so retain that interval instead of rejecting the scene.
                    if !has_effect
                        && space == PaintCoordinateSpace::Document
                        && translation_only
                        && bounds.size.width > MAX_EFFECT_SURFACE_WIDTH
                    {
                        bounds = clamp_translated_source_x(
                            bounds,
                            context.transform.translate_x,
                            viewport,
                            &active_clips,
                        );
                    }
                    if has_effect {
                        // The effect surface must be one allocation: a banded
                        // filter would either clip a blur at a band edge or
                        // repeat the effect over overlapping inputs. Reject a
                        // layer that would exceed the retention budget so the
                        // caller keeps the complete-raster path.
                        if effect_surface_bounds(
                            content_bounds,
                            space,
                            context.filter.as_ref(),
                            viewport,
                        )
                        .is_none()
                        {
                            compositor_refuse!("effect surface exceeds the retention budget");
                        }
                    } else if bounds.size.width > MAX_EFFECT_SURFACE_WIDTH {
                        compositor_refuse!(
                            "scope is {:.0}px wide (limit {MAX_EFFECT_SURFACE_WIDTH})",
                            bounds.size.width
                        );
                    }
                    push_segment(
                        items,
                        viewport,
                        root_start,
                        index,
                        root_space,
                        &root_clips,
                        &mut segments,
                        &mut ops,
                    )?;
                    let layer = layers.len();
                    layers.push(CompositedLayer {
                        start,
                        end,
                        bounds,
                        transform: context.transform,
                        opacity: context.opacity.clamp(0.0, 1.0),
                        space,
                        sticky: None,
                        filter: context.filter.clone(),
                        mask: context.mask.clone(),
                        clips: inherited,
                    });
                    ops.push(LayerOp::Layer(layer));
                    index = end + 1;
                    root_start = index;
                    root_space = None;
                    root_clips.clone_from(&active_clips);
                }
                DisplayCommand::PushTransform(_) | DisplayCommand::PopTransform => {
                    compositor_refuse!("top-level transform command")
                }
                _ => {
                    if let Some(current) = root_space
                        && current != space
                    {
                        split_root_segment(
                            items,
                            viewport,
                            &mut root_start,
                            &mut root_space,
                            &root_clips,
                            index,
                            space,
                            &mut segments,
                            &mut ops,
                        )?;
                        root_clips = if clip_depth == 0 {
                            Vec::new()
                        } else {
                            active_clips.clone()
                        };
                    }
                    root_space = Some(space);
                    index += 1;
                }
            }
        }
        push_segment(
            items,
            viewport,
            root_start,
            items.len(),
            root_space,
            &root_clips,
            &mut segments,
            &mut ops,
        )?;
        debug_dump_structure(items, &segments, &layers, &ops);
        Some(Self {
            display_list,
            segments,
            layers,
            ops,
            background,
            viewport,
            band_height: DEFAULT_COMPOSITOR_BAND_HEIGHT.max(1),
            band_budget: MAX_BAND_BYTES,
            exact_alpha: std::env::var_os("RENDER_COMPOSITOR_EXACT_ALPHA").is_some(),
            state: Mutex::new(CompositorState::default()),
        })
    }

    /// The scene's viewport, which is the size of the surface `render` returns.
    #[must_use]
    pub const fn viewport(&self) -> PhysicalSize {
        self.viewport
    }

    /// The number of retained layers, including root segments.
    #[must_use]
    pub fn layer_count(&self) -> usize {
        self.segments.len() + self.layers.len()
    }

    /// The current counters. Cheap enough for a frame log and tests.
    #[must_use]
    pub fn stats(&self) -> CompositorStats {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stats
    }

    /// Composites the scene at `viewport_origin`, reusing every cached band.
    ///
    /// `viewport_origin` is the document-space scroll offset, so a scroll by
    /// one pixel changes only the blit matrix; it does not invalidate a band.
    /// A caller supplying a cancellation token must discard the unfinished
    /// frame when cancelled; only fully rasterized inputs enter the cache.
    #[must_use]
    pub fn render(
        &self,
        viewport_origin: PhysicalPoint,
        glyphs: &dyn GlyphMaskProvider,
        images: Option<&ImageResources>,
        control: Option<&dyn RasterControl>,
    ) -> CpuRasterOutput {
        let width = ceil_to_u32(self.viewport.width);
        let height = ceil_to_u32(self.viewport.height);
        let mut output = Surface::new(width, height, self.background);
        let mut diagnostics = Vec::new();
        let mut last_frame_bands = 0_u32;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        for op in &self.ops {
            if control.is_some_and(RasterControl::is_cancelled) {
                break;
            }
            match *op {
                LayerOp::Segment(index) => {
                    let segment = &self.segments[index];
                    last_frame_bands += self.composite_surface(
                        &mut output,
                        &mut state,
                        segment.start,
                        segment.end,
                        segment.bounds,
                        Transform2D::default(),
                        1.0,
                        segment.space,
                        None,
                        &segment.clips,
                        viewport_origin,
                        glyphs,
                        images,
                        control,
                        0,
                        index,
                        &mut diagnostics,
                    );
                }
                LayerOp::Layer(index) => {
                    let layer = &self.layers[index];
                    if layer.filter.is_some() || layer.mask.is_some() {
                        last_frame_bands += self.composite_effect_layer(
                            &mut output,
                            &mut state,
                            index,
                            layer,
                            viewport_origin,
                            glyphs,
                            images,
                            control,
                            &mut diagnostics,
                        );
                    } else {
                        last_frame_bands += self.composite_surface(
                            &mut output,
                            &mut state,
                            layer.start,
                            layer.end,
                            layer.bounds,
                            layer.transform,
                            layer.opacity,
                            layer.space,
                            layer.sticky,
                            &layer.clips,
                            viewport_origin,
                            glyphs,
                            images,
                            control,
                            1,
                            index,
                            &mut diagnostics,
                        );
                    }
                }
            }
        }
        if !control.is_some_and(RasterControl::is_cancelled) {
            state.stats.frames = state.stats.frames.saturating_add(1);
            state.stats.last_frame_bands = last_frame_bands;
        }
        state.stats.cached_bands = u32::try_from(state.bands.entries.len()).unwrap_or(u32::MAX);
        state.stats.cached_bytes = state.bands.bytes;
        state.stats.evicted_bands = state.bands.evictions;
        CpuRasterOutput {
            surface: output,
            diagnostics,
        }
    }

    #[allow(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "one band compositing path carries the layer parameters and the shared cache; band indices are bounded physical pixels"
    )]
    fn composite_surface(
        &self,
        output: &mut Surface,
        state: &mut CompositorState,
        start: usize,
        end: usize,
        bounds: PhysicalRect,
        transform: Transform2D,
        opacity: f32,
        space: PaintCoordinateSpace,
        sticky: Option<StickyConstraint>,
        clips: &[InheritedClip],
        viewport_origin: PhysicalPoint,
        glyphs: &dyn GlyphMaskProvider,
        images: Option<&ImageResources>,
        control: Option<&dyn RasterControl>,
        kind: u8,
        index: usize,
        diagnostics: &mut Vec<super::raster::RasterDiagnostic>,
    ) -> u32 {
        if bounds.size.width <= 0.0 || bounds.size.height <= 0.0 {
            return 0;
        }
        // The complete raster paints a top-level context into a viewport-sized
        // offscreen surface whose paint offset is `-viewport_origin` in both
        // coordinate spaces. Its pop warps that surface through
        // `T(offset) * transform * T(-offset)`, so a fixed transformed layer is
        // conjugated by the scroll offset even though its items never scroll.
        // The retained source is anchored differently, but the same conjugation
        // reproduces the reference pixels.
        let scroll = viewport_origin;
        let sticky_offset = sticky.map_or_else(PhysicalPoint::default, |constraint| {
            sticky_displacement(&constraint, PhysicalPoint::default(), viewport_origin)
        });
        let transform = Transform2D {
            translate_x: sticky_offset.x,
            translate_y: sticky_offset.y,
            ..Transform2D::default()
        }
        .then(&transform);
        let viewport_rect = viewport_rect(self.viewport);
        // An identity or translation-only layer can defer its inherited clips
        // to this composite pass. The reference rasterizer folds the
        // translation into the paint offset, so an ancestor clip applies after
        // the translation, in destination coordinates. The source bands stay
        // unchanged across scroll offsets and only this clip moves.
        let deferred_clip_shapes = if kind == 1
            && sticky.is_none()
            && !clips.is_empty()
            && transform.is_translation()
            && clips.iter().all(|clip| {
                matches!(
                    clip.shape,
                    ClipShape::Rect(_) | ClipShape::RoundedRect { .. }
                )
            }) {
            Some(destination_clip_shapes(clips, viewport_origin))
        } else {
            None
        };
        // A viewport segment split out of a document clip keeps its source
        // surface scroll-independent, so its inherited clips are applied here
        // in viewport coordinates. Document segments replay clips while
        // rasterizing their bands instead.
        let composite_clip = if clips.is_empty() || deferred_clip_shapes.is_some() {
            viewport_rect
        } else if space == PaintCoordinateSpace::Viewport || kind == 1 {
            let Some(clip) = inherited_viewport_clip(clips, viewport_origin, viewport_rect) else {
                return 0;
            };
            clip
        } else {
            // Document root segments replay inherited clips while rasterizing
            // their bands, so the baked pixels already respect them.
            viewport_rect
        };
        let band_height = if space == PaintCoordinateSpace::Viewport {
            ceil_to_u32(self.viewport.height).max(1)
        } else {
            self.band_height
        };
        let source_height = if space == PaintCoordinateSpace::Viewport {
            self.viewport.height
        } else {
            bounds.size.height
        };
        let source_width = if space == PaintCoordinateSpace::Viewport {
            self.viewport.width
        } else {
            bounds.size.width
        };
        if source_width <= 0.0 || source_height <= 0.0 {
            return 0;
        }
        let to_viewport = Transform2D {
            translate_x: -scroll.x,
            translate_y: -scroll.y,
            ..Transform2D::default()
        };
        // Source pixels are document coordinates for document layers and
        // viewport coordinates for fixed layers. The reference surface is
        // anchored at `-scroll` in both cases, so a viewport source contributes
        // `T(scroll)` before the transform and `T(-scroll)` after it; the two
        // cancel for the identity matrix and leave fixed content in place.
        let to_band = Transform2D {
            translate_x: if space == PaintCoordinateSpace::Viewport {
                scroll.x
            } else {
                bounds.origin.x
            },
            translate_y: if space == PaintCoordinateSpace::Viewport {
                scroll.y
            } else {
                bounds.origin.y
            },
            ..Transform2D::default()
        };
        let base_mapped = to_viewport.then(&transform.then(&to_band));
        let Some(inverse) = base_mapped.inverse() else {
            return 0;
        };
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for (x, y) in [
            (0.0, 0.0),
            (viewport_rect.size.width, 0.0),
            (0.0, viewport_rect.size.height),
            (viewport_rect.size.width, viewport_rect.size.height),
        ] {
            let (source_x, source_y) = inverse.apply(x, y);
            min_x = min_x.min(source_x);
            min_y = min_y.min(source_y);
            max_x = max_x.max(source_x);
            max_y = max_y.max(source_y);
        }
        let source_rect = PhysicalRect::new(0.0, 0.0, source_width, source_height);
        let Some(visible) = intersect_rect(
            PhysicalRect::new(min_x, min_y, max_x - min_x, max_y - min_y),
            source_rect,
        ) else {
            return 0;
        };
        let first = (visible.origin.y / band_height as f32).floor().max(0.0) as u32;
        let last = (visible.bottom() / band_height as f32).ceil().max(0.0) as u32;
        let band_count = (source_height / band_height as f32).ceil().max(0.0) as u32;
        let last = last.min(band_count);
        let mut rasterized = 0_u32;
        let mut prefetched: Option<PrefetchedBand> = None;
        let mut parallel_refused = false;
        for band in first..last {
            if control.is_some_and(RasterControl::is_cancelled) {
                break;
            }
            let local_y = band as f32 * band_height as f32;
            let band_height = (source_height - local_y).min(band_height as f32).max(0.0);
            let band_size = PhysicalSize {
                width: source_width,
                height: band_height,
            };
            if band_size.width <= 0.0 || band_size.height <= 0.0 {
                continue;
            }
            let key = (kind, index, band);
            let band_origin = Transform2D {
                translate_x: if space == PaintCoordinateSpace::Viewport {
                    scroll.x
                } else {
                    bounds.origin.x
                },
                translate_y: if space == PaintCoordinateSpace::Viewport {
                    scroll.y
                } else {
                    bounds.origin.y + local_y
                },
                ..Transform2D::default()
            };
            let mapped = to_viewport.then(&transform.then(&band_origin));
            if self.exact_alpha && kind == 0 && state.direct_bands.contains(&key) {
                if !self.paint_direct_band(
                    output,
                    start,
                    end,
                    mapped,
                    source_width,
                    band_height,
                    clips,
                    scroll,
                    glyphs,
                    images,
                    control,
                    diagnostics,
                ) {
                    break;
                }
                continue;
            }
            let source = if let Some(source) = state.bands.get(key) {
                Cow::Borrowed(source)
            } else {
                let raster_origin = if space == PaintCoordinateSpace::Viewport {
                    PhysicalPoint { x: 0.0, y: 0.0 }
                } else {
                    PhysicalPoint {
                        x: bounds.origin.x,
                        y: bounds.origin.y + local_y,
                    }
                };
                let bake_clips = space == PaintCoordinateSpace::Document
                    && !clips.is_empty()
                    && sticky.is_none()
                    && deferred_clip_shapes.is_none();
                let mut raster = prefetched
                    .take()
                    .and_then(|next| (next.key == key).then_some(next.raster));
                if raster.is_none()
                    && !parallel_refused
                    && kind == 0
                    && space == PaintCoordinateSpace::Document
                    && transform.is_identity()
                    && opacity >= 1.0
                    && sticky.is_none()
                    && clips.is_empty()
                    && !self.exact_alpha
                {
                    let next_band = band.saturating_add(1);
                    let next_key = (kind, index, next_band);
                    if next_band < last
                        && !state.bands.entries.contains_key(&next_key)
                        && !state.direct_bands.contains(&next_key)
                    {
                        let next_y = next_band as f32 * self.band_height as f32;
                        let next_size = PhysicalSize {
                            width: source_width,
                            height: (source_height - next_y)
                                .min(self.band_height as f32)
                                .max(0.0),
                        };
                        let first = ParallelBandInput {
                            viewport: band_size,
                            origin: raster_origin,
                        };
                        let second = ParallelBandInput {
                            viewport: next_size,
                            origin: PhysicalPoint {
                                x: bounds.origin.x,
                                y: bounds.origin.y + next_y,
                            },
                        };
                        if let Some(pair) = self
                            .try_rasterize_parallel_pair(start, end, first, second, glyphs, control)
                        {
                            state.stats.parallel_band_pairs =
                                state.stats.parallel_band_pairs.saturating_add(1);
                            raster = Some(pair.first);
                            prefetched = Some(PrefetchedBand {
                                key: next_key,
                                raster: pair.second,
                                _permit: pair.permit,
                            });
                        } else {
                            parallel_refused = true;
                        }
                    }
                }
                let Ok(raster) = raster.unwrap_or_else(|| {
                    self.rasterize_cache_input(
                        start,
                        end,
                        band_size,
                        raster_origin,
                        glyphs,
                        images,
                        if bake_clips { clips } else { &[] },
                        control,
                    )
                }) else {
                    break;
                };
                if control.is_some_and(RasterControl::is_cancelled) {
                    break;
                }
                diagnostics.extend(raster.diagnostics);
                state.stats.bands_rasterized = state.stats.bands_rasterized.saturating_add(1);
                rasterized = rasterized.saturating_add(1);
                // A root-segment band with partial transparency cannot be
                // composited as one source-over step without rounding its
                // pixels twice. Paint that band's items in order over the
                // destination instead, exactly like the complete raster.
                // Fully transparent and fully opaque bands stay cached.
                // Caching a partially transparent band and compositing it once
                // can differ from the complete raster by one channel because the
                // reference rounds after every source-over. That difference is
                // invisible, and repainting every translucent band on every
                // scroll frame made a real page's scroll frame ~40ms. Keep the
                // exact per-item path behind an explicit diagnostic switch for
                // tests that require bit identity.
                let partial = self.exact_alpha
                    && kind == 0
                    && raster
                        .surface
                        .pixels()
                        .iter()
                        .any(|pixel| pixel.alpha != 0 && pixel.alpha != u8::MAX);
                if partial {
                    // A missing marker merely repeats the alpha check on a
                    // later frame. Keep that diagnostic metadata bounded too.
                    if state.direct_bands.len() < MAX_BANDS {
                        state.direct_bands.insert(key);
                    }
                    if !self.paint_direct_band(
                        output,
                        start,
                        end,
                        mapped,
                        source_width,
                        band_height,
                        clips,
                        scroll,
                        glyphs,
                        images,
                        control,
                        diagnostics,
                    ) {
                        break;
                    }
                    continue;
                }
                // Fixed sources stay on the viewport grid across scrolls.
                // Keep the original padding for warped sources: transparent
                // neighbors participate in bilinear sampling at their edges.
                let trim = space == PaintCoordinateSpace::Viewport && transform.is_identity();
                let band = CachedBand::new(
                    raster.surface,
                    trim,
                    opacity >= 1.0 && transform.is_translation(),
                );
                state.bands.insert(key, band, self.band_budget)
            };
            let band = source.as_ref();
            let source = &band.surface;
            if source.pixels().is_empty() {
                continue;
            }
            let mapped = Transform2D {
                translate_x: mapped.translate_x + band.offset.x,
                translate_y: mapped.translate_y + band.offset.y,
                ..mapped
            };
            let clip = Some(composite_clip);
            // A transformed stacking context is painted into a viewport-sized
            // offscreen by the complete raster before it is warped. The layer's
            // own pixels are anchored at `band_origin`, so sample through the
            // reference coordinate system: compute the reference coordinate
            // with the reference matrix order, then shift into layer-local
            // coordinates. That keeps viewport-edge decisions bit-identical.
            let reference_offset = PhysicalPoint {
                x: band_origin.translate_x - scroll.x,
                y: band_origin.translate_y - scroll.y,
            };
            let reference_bounds = PhysicalRect::new(
                reference_offset.x,
                reference_offset.y,
                bounds.size.width,
                bounds.size.height,
            );
            let reference_inside_viewport = reference_bounds.origin.x >= 0.0
                && reference_bounds.origin.y >= 0.0
                && reference_bounds.right() <= viewport_rect.size.width
                && reference_bounds.bottom() <= viewport_rect.size.height;
            let uses_reference_clip = kind == 1
                && sticky.is_none()
                && !(transform.is_translation() && opacity >= 1.0)
                && !reference_inside_viewport
                && reference_offset.x.fract() == 0.0
                && reference_offset.y.fract() == 0.0;
            let composited = if let Some(shapes) = deferred_clip_shapes.as_deref() {
                composite_surface_with_clip_shapes(output, source, mapped, opacity, shapes, control)
            } else if uses_reference_clip {
                let reference_mapped = to_viewport.then(&transform.then(&Transform2D {
                    translate_x: scroll.x,
                    translate_y: scroll.y,
                    ..Transform2D::default()
                }));
                composite_surface_with_source_clip(
                    output,
                    source,
                    reference_mapped,
                    opacity,
                    clip,
                    Some(viewport_rect),
                    reference_offset,
                    control,
                )
            } else {
                composite_cached_surface(
                    output,
                    source,
                    band.opaque,
                    mapped,
                    opacity,
                    clip,
                    control,
                )
            };
            if !composited {
                break;
            }
        }
        rasterized
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "two immutable cache inputs share one display range, font provider and cancellation token"
    )]
    fn try_rasterize_parallel_pair(
        &self,
        start: usize,
        end: usize,
        first: ParallelBandInput,
        second: ParallelBandInput,
        glyphs: &dyn GlyphMaskProvider,
        control: Option<&dyn RasterControl>,
    ) -> Option<ParallelBandPair> {
        if std::thread::available_parallelism().ok()?.get() < 2
            || !parallel_band_size_allowed(first.viewport)
            || !parallel_band_size_allowed(second.viewport)
            || control.is_some_and(|control| !control.supports_parallel_checks())
        {
            return None;
        }
        let permit = ColdBandPermit::try_acquire()?;
        let snapshot =
            parallel_glyph_snapshot(&self.display_list.items()[start..end], glyphs, control)?;
        let (first, second) = std::thread::scope(|scope| {
            let helper = std::thread::Builder::new()
                .name("render-cold-band".to_owned())
                .stack_size(COLD_BAND_HELPER_STACK)
                .spawn_scoped(scope, || {
                    self.rasterize_cache_input(
                        start,
                        end,
                        second.viewport,
                        second.origin,
                        &snapshot,
                        None,
                        &[],
                        control,
                    )
                })
                .ok()?;
            let first = self.rasterize_cache_input(
                start,
                end,
                first.viewport,
                first.origin,
                &snapshot,
                None,
                &[],
                control,
            );
            let second = match helper.join() {
                Ok(result) => result,
                Err(payload) => std::panic::resume_unwind(payload),
            };
            Some((first, second))
        })?;
        Some(ParallelBandPair {
            permit,
            first,
            second,
        })
    }

    /// Paint one complete cache input, with the same inherited clips and
    /// coordinate space as the old uncancellable band path. Cancellation
    /// discards the incomplete surface before it can enter the cache.
    #[allow(
        clippy::too_many_arguments,
        reason = "the cache input carries the display range, band geometry, providers, clips and control"
    )]
    fn rasterize_cache_input(
        &self,
        start: usize,
        end: usize,
        viewport: PhysicalSize,
        origin: PhysicalPoint,
        glyphs: &dyn GlyphMaskProvider,
        images: Option<&ImageResources>,
        clips: &[InheritedClip],
        control: Option<&dyn RasterControl>,
    ) -> Result<CpuRasterOutput, RasterCancelled> {
        let inherited = clips
            .iter()
            .map(|clip| (clip.shape, clip.space))
            .collect::<Vec<_>>();
        let items = &self.display_list.items()[start..end];
        if let Some(control) = control {
            CpuRasterizer::rasterize_item_slice_cancellable(
                items,
                viewport,
                Color::TRANSPARENT,
                glyphs,
                origin,
                images,
                &inherited,
                control,
            )
        } else {
            Ok(CpuRasterizer.rasterize_item_slice_with_clips(
                items,
                viewport,
                Color::TRANSPARENT,
                glyphs,
                origin,
                images,
                &inherited,
            ))
        }
    }

    /// Paints one root-segment band directly over the destination.
    ///
    /// The band's items run in display-list order against the real destination,
    /// so partially transparent pixels round exactly as they do in the complete
    /// raster. A destination clip keeps the band from touching rows or columns
    /// owned by a neighboring band.
    #[allow(
        clippy::too_many_arguments,
        clippy::cast_precision_loss,
        reason = "the direct band path carries the slice, its inherited clips and the shared providers"
    )]
    fn paint_direct_band(
        &self,
        output: &mut Surface,
        start: usize,
        end: usize,
        mapped: Transform2D,
        source_width: f32,
        band_height: f32,
        clips: &[InheritedClip],
        viewport_origin: PhysicalPoint,
        glyphs: &dyn GlyphMaskProvider,
        images: Option<&ImageResources>,
        control: Option<&dyn RasterControl>,
        diagnostics: &mut Vec<super::raster::RasterDiagnostic>,
    ) -> bool {
        let (destination_x, destination_y) = mapped.apply(0.0, 0.0);
        let destination =
            PhysicalRect::new(destination_x, destination_y, source_width, band_height);
        let inherited = clips
            .iter()
            .map(|clip| (clip.shape, clip.space))
            .collect::<Vec<_>>();
        diagnostics.extend(CpuRasterizer.rasterize_item_slice_over(
            output,
            &self.display_list.items()[start..end],
            glyphs,
            viewport_origin,
            images,
            &inherited,
            Some((ClipShape::Rect(destination), PaintCoordinateSpace::Viewport)),
            control,
        ));
        !control.is_some_and(RasterControl::is_cancelled)
    }

    /// Rasterizes and composites a top-level layer that carries a filter or a
    /// mask.
    ///
    /// The layer is one surface, not a set of bands: a filter can move pixels
    /// across any band boundary, and applying it to each band in isolation
    /// would clip the blur or repeat the border. The surface is cached exactly
    /// like a band, so scrolling still reuses the finished effect.
    #[allow(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        clippy::cast_precision_loss,
        reason = "the effect path carries the same layer context as the band path; cache dimensions are bounded physical pixels"
    )]
    fn composite_effect_layer(
        &self,
        output: &mut Surface,
        state: &mut CompositorState,
        layer_index: usize,
        layer: &CompositedLayer,
        viewport_origin: PhysicalPoint,
        glyphs: &dyn GlyphMaskProvider,
        images: Option<&ImageResources>,
        control: Option<&dyn RasterControl>,
        diagnostics: &mut Vec<super::raster::RasterDiagnostic>,
    ) -> u32 {
        let Some(surface_bounds) = effect_surface_bounds(
            layer.bounds,
            layer.space,
            layer.filter.as_ref(),
            self.viewport,
        ) else {
            return 0;
        };
        if surface_bounds.size.width <= 0.0 || surface_bounds.size.height <= 0.0 {
            return 0;
        }
        let sticky_offset = layer
            .sticky
            .map_or_else(PhysicalPoint::default, |constraint| {
                sticky_displacement(&constraint, PhysicalPoint::default(), viewport_origin)
            });
        let transform = Transform2D {
            translate_x: sticky_offset.x,
            translate_y: sticky_offset.y,
            ..Transform2D::default()
        }
        .then(&layer.transform);
        let viewport_rect = viewport_rect(self.viewport);
        // Document source pixels are anchored at the surface origin; viewport
        // source pixels use the reference offscreen surface's imaginary
        // `-scroll` anchor, which the two scroll translations cancel around
        // the identity transform.
        let source_anchor = match layer.space {
            PaintCoordinateSpace::Document => surface_bounds.origin,
            PaintCoordinateSpace::Viewport => viewport_origin,
        };
        let to_source = Transform2D {
            translate_x: source_anchor.x,
            translate_y: source_anchor.y,
            ..Transform2D::default()
        };
        let to_viewport = Transform2D {
            translate_x: -viewport_origin.x,
            translate_y: -viewport_origin.y,
            ..Transform2D::default()
        };
        let base_mapped = to_viewport.then(&transform.then(&to_source));
        let Some(inverse) = base_mapped.inverse() else {
            return 0;
        };
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for (x, y) in [
            (0.0, 0.0),
            (viewport_rect.size.width, 0.0),
            (0.0, viewport_rect.size.height),
            (viewport_rect.size.width, viewport_rect.size.height),
        ] {
            let (source_x, source_y) = inverse.apply(x, y);
            min_x = min_x.min(source_x);
            min_y = min_y.min(source_y);
            max_x = max_x.max(source_x);
            max_y = max_y.max(source_y);
        }
        let source_rect = PhysicalRect::new(
            0.0,
            0.0,
            surface_bounds.size.width,
            surface_bounds.size.height,
        );
        if intersect_rect(
            PhysicalRect::new(min_x, min_y, max_x - min_x, max_y - min_y),
            source_rect,
        )
        .is_none()
        {
            return 0;
        }
        let key = (2_u8, layer_index, EFFECT_SURFACE_BAND);
        let mut rasterized = 0_u32;
        let source = if let Some(source) = state.bands.get(key) {
            Cow::Borrowed(source)
        } else {
            // Effects inside an inherited clip paint the clip into their input
            // before the filter runs, matching the reference offscreen pass.
            // The composite pass then reproduces only the offscreen's bounding
            // clip, exactly as the reference pop does.
            let Ok(raster) = self.rasterize_cache_input(
                layer.start,
                layer.end,
                surface_bounds.size,
                surface_bounds.origin,
                glyphs,
                images,
                &layer.clips,
                control,
            ) else {
                return 0;
            };
            if control.is_some_and(RasterControl::is_cancelled) {
                return 0;
            }
            let mut surface = raster.surface;
            let mask_offset = match layer.space {
                // `apply_mask_image` recovers the coordinate of pixel `(0, 0)`
                // as `-offset`, so the retained surface feeds its own origin.
                PaintCoordinateSpace::Document => PhysicalPoint {
                    x: -surface_bounds.origin.x,
                    y: -surface_bounds.origin.y,
                },
                PaintCoordinateSpace::Viewport => PhysicalPoint::default(),
            };
            apply_layer_effects(
                &mut surface,
                layer.filter.as_ref(),
                layer.mask.as_ref(),
                mask_offset,
                images,
            );
            // Filters and masks remain an atomic effect operation. Do not
            // retain the surface if cancellation arrived while that effect ran.
            if control.is_some_and(RasterControl::is_cancelled) {
                return 0;
            }
            diagnostics.extend(raster.diagnostics);
            state.stats.bands_rasterized = state.stats.bands_rasterized.saturating_add(1);
            rasterized = 1;
            state.bands.insert(
                key,
                CachedBand::new(surface, false, false),
                self.band_budget,
            )
        };
        let composite_clip = if layer.clips.is_empty() {
            viewport_rect
        } else {
            let Some(clip) = inherited_clip_bounds(&layer.clips, viewport_origin, viewport_rect)
            else {
                return rasterized;
            };
            clip
        };
        let mapped = to_viewport.then(&transform.then(&to_source));
        if !composite_surface(
            output,
            &source.surface,
            mapped,
            layer.opacity,
            Some(composite_clip),
            control,
        ) {
            return rasterized;
        }
        rasterized
    }
}

/// The single surface a filtered or masked layer is rasterized into.
///
/// Document layers use their content union grown by the filter's reach and
/// aligned to the physical pixel grid. The left/top edge is also clamped to
/// the document origin: the complete raster paints document layers into a
/// viewport-sized surface, so content left of or above the origin is clipped
/// before the effect runs.
///
/// Viewport layers keep the viewport rectangle. Their complete-raster
/// offscreen surface is exactly the viewport, so expanding it would both waste
/// memory and change a filter's edge samples.
///
/// `None` means the surface would exceed the retention budget and the caller
/// must use the complete-raster path.
#[allow(
    clippy::cast_precision_loss,
    reason = "filter reaches and layer sizes are small bounded pixel counts"
)]
fn effect_surface_bounds(
    bounds: PhysicalRect,
    space: PaintCoordinateSpace,
    filter: Option<&FilterEffect>,
    viewport: PhysicalSize,
) -> Option<PhysicalRect> {
    if space == PaintCoordinateSpace::Viewport {
        let viewport_rect = viewport_rect(viewport);
        if viewport_rect.size.width <= 0.0 || viewport_rect.size.height <= 0.0 {
            return None;
        }
        if !within_effect_budget(viewport_rect.size.width, viewport_rect.size.height) {
            return None;
        }
        return Some(viewport_rect);
    }
    let outset = filter.map_or_else(FilterOutset::default, filter_outset);
    // One transparent pixel of margin reproduces the reference surface's
    // sampling at a transformed layer edge: bilinear warping may sample just
    // outside the content bounds, and the complete raster's viewport-sized
    // offscreen surface supplies a transparent neighbor there instead of
    // rejecting the whole sample.
    let left = (bounds.origin.x - outset.left as f32 - EFFECT_SURFACE_MARGIN)
        .floor()
        .max(0.0);
    let top = (bounds.origin.y - outset.top as f32 - EFFECT_SURFACE_MARGIN)
        .floor()
        .max(0.0);
    let right = (bounds.right() + outset.right as f32 + EFFECT_SURFACE_MARGIN).ceil();
    let bottom = (bounds.bottom() + outset.bottom as f32 + EFFECT_SURFACE_MARGIN).ceil();
    if !left.is_finite()
        || !top.is_finite()
        || !right.is_finite()
        || !bottom.is_finite()
        || right <= left
        || bottom <= top
    {
        return None;
    }
    let width = right - left;
    let height = bottom - top;
    if !within_effect_budget(width, height) {
        return None;
    }
    Some(PhysicalRect::new(left, top, width, height))
}

fn within_effect_budget(width: f32, height: f32) -> bool {
    width > 0.0
        && height > 0.0
        && width <= MAX_EFFECT_SURFACE_WIDTH
        && height <= MAX_EFFECT_SURFACE_HEIGHT
        && width * height <= MAX_EFFECT_SURFACE_PIXELS
}

fn matching_pop(items: &[DisplayItem], push: usize) -> Option<usize> {
    let mut depth = 0_usize;
    for (index, item) in items.iter().enumerate().skip(push) {
        match &item.command {
            DisplayCommand::PushStackingContext(_) => depth += 1,
            DisplayCommand::PopStackingContext => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

fn matching_sticky_pop(items: &[DisplayItem], push: usize) -> Option<usize> {
    let mut depth = 0_usize;
    for (index, item) in items.iter().enumerate().skip(push) {
        match &item.command {
            DisplayCommand::PushSticky(_) => depth += 1,
            DisplayCommand::PopSticky => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// Prints the retained op order and layer metadata when
/// `RENDER_DEBUG_COMPOSITOR_OPS` is set.
fn debug_dump_structure(
    items: &[DisplayItem],
    segments: &[RootSegment],
    layers: &[CompositedLayer],
    ops: &[LayerOp],
) {
    if std::env::var_os("RENDER_DEBUG_COMPOSITOR_OPS").is_none() {
        return;
    }
    for (index, op) in ops.iter().enumerate() {
        let (start, end) = match *op {
            LayerOp::Segment(segment_index) => {
                let segment = &segments[segment_index];
                eprintln!(
                    "compositor op {index}: segment {segment_index} items={}..{} space={:?} bounds={:?} clips={}",
                    segment.start,
                    segment.end,
                    segment.space,
                    segment.bounds,
                    debug_clips(&segment.clips)
                );
                (segment.start, segment.end)
            }
            LayerOp::Layer(layer_index) => {
                let layer = &layers[layer_index];
                eprintln!(
                    "compositor op {index}: layer {layer_index} items={}..{} space={:?} bounds={:?} transform={:?} opacity={} sticky={} filter={} mask={} clips={}",
                    layer.start,
                    layer.end,
                    layer.space,
                    layer.bounds,
                    layer.transform,
                    layer.opacity,
                    layer.sticky.is_some(),
                    layer.filter.is_some(),
                    layer.mask.is_some(),
                    debug_clips(&layer.clips)
                );
                (layer.start, layer.end)
            }
        };
        if std::env::var_os("RENDER_DEBUG_COMPOSITOR_ITEMS").is_some() {
            for (item_index, item) in items.iter().enumerate().take(end).skip(start) {
                eprintln!(
                    "  item {item_index}: {:?} space={:?} bounds={:?}",
                    debug_command_label(&item.command),
                    item.coordinate_space,
                    item.bounds
                );
            }
        }
    }
}

fn debug_command_label(command: &DisplayCommand) -> &'static str {
    match command {
        DisplayCommand::SolidRect { .. } => "solid",
        DisplayCommand::Border(_) => "border",
        DisplayCommand::BoxShadow(_) => "box-shadow",
        DisplayCommand::PushClip(_) => "push-clip",
        DisplayCommand::PopClip => "pop-clip",
        DisplayCommand::PushTransform(_) => "push-transform",
        DisplayCommand::PopTransform => "pop-transform",
        DisplayCommand::GlyphRun(_) => "glyph-run",
        DisplayCommand::TextDecoration(_) => "text-decoration",
        DisplayCommand::TextShadow(_) => "text-shadow",
        DisplayCommand::ListMarker(_) => "list-marker",
        DisplayCommand::Image(_) => "image",
        DisplayCommand::LinearGradient(_) => "linear-gradient",
        DisplayCommand::RadialGradient(_) => "radial-gradient",
        DisplayCommand::ConicGradient(_) => "conic-gradient",
        DisplayCommand::PushStackingContext(_) => "push-context",
        DisplayCommand::PopStackingContext => "pop-context",
        DisplayCommand::PushSticky(_) => "push-sticky",
        DisplayCommand::PopSticky => "pop-sticky",
    }
}

fn debug_clips(clips: &[InheritedClip]) -> String {
    clips
        .iter()
        .map(|clip| format!("{:?}/{:?}", clip.shape, clip.space))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Starts a new root segment at `index` after closing the segment that ends
/// there.
#[allow(clippy::too_many_arguments)]
fn split_root_segment(
    items: &[DisplayItem],
    viewport: PhysicalSize,
    root_start: &mut usize,
    root_space: &mut Option<PaintCoordinateSpace>,
    root_clips: &[InheritedClip],
    index: usize,
    next_space: PaintCoordinateSpace,
    segments: &mut Vec<RootSegment>,
    ops: &mut Vec<LayerOp>,
) -> Option<()> {
    push_segment(
        items,
        viewport,
        *root_start,
        index,
        *root_space,
        root_clips,
        segments,
        ops,
    )?;
    *root_start = index;
    *root_space = Some(next_space);
    Some(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "the segment boundary is one parser state: source range, space, inherited clips and the two output lists"
)]
fn push_segment(
    items: &[DisplayItem],
    viewport: PhysicalSize,
    start: usize,
    end: usize,
    space: Option<PaintCoordinateSpace>,
    clips: &[InheritedClip],
    segments: &mut Vec<RootSegment>,
    ops: &mut Vec<LayerOp>,
) -> Option<()> {
    if start >= end {
        return Some(());
    }
    // Splitting around a clipped layer can leave just the ancestor's clip
    // commands on either side. The extraction walk already tracked them.
    if items[start..end].iter().all(|item| {
        matches!(
            item.command,
            DisplayCommand::PushClip(_) | DisplayCommand::PopClip
        )
    }) {
        return Some(());
    }
    let Some(space) = space else {
        compositor_refuse!("segment has no coordinate space");
    };
    let segment = make_segment(items, viewport, start, end, space, clips)?;
    ops.push(LayerOp::Segment(segments.len()));
    segments.push(segment);
    Some(())
}

fn make_segment(
    items: &[DisplayItem],
    viewport: PhysicalSize,
    start: usize,
    end: usize,
    space: PaintCoordinateSpace,
    clips: &[InheritedClip],
) -> Option<RootSegment> {
    if items[start..end]
        .iter()
        .any(|item| item.coordinate_space != space)
    {
        compositor_refuse!("segment mixes coordinate spaces");
    }
    // A viewport segment's surface is cached independently of the scroll
    // offset, so its inherited clips are applied when it is composited. That
    // only supports axis-aligned rectangles exactly; anything else keeps the
    // complete-raster fallback. A document segment replays its clips while
    // rasterizing each band, and that replay is only valid for clips that live
    // in document coordinates.
    match space {
        PaintCoordinateSpace::Viewport => {
            if clips
                .iter()
                .any(|clip| !matches!(clip.shape, ClipShape::Rect(_)))
            {
                compositor_refuse!("viewport segment has a non-rect inherited clip");
            }
        }
        PaintCoordinateSpace::Document => {
            if clips
                .iter()
                .any(|clip| clip.space != PaintCoordinateSpace::Document)
            {
                compositor_refuse!("document segment has a viewport-space inherited clip");
            }
        }
    }
    let bounds = if space == PaintCoordinateSpace::Viewport {
        viewport_rect(viewport)
    } else {
        // Anchor document bands on whole pixels. Rasterizing at a fractional
        // band origin and then resampling during the blit antialiases content
        // the complete raster paints on its absolute pixel grid.
        let Some(bounds) = item_bounds(&items[start..end]) else {
            compositor_refuse!("segment has no item bounds");
        };
        let bounds = pixel_aligned_rect(bounds);
        // The band rasterizer treats its origin as a non-negative scroll
        // offset, so a negative origin would be clamped and shift every item
        // in the segment. Document content left of or above the origin is
        // outside the complete raster's viewport for every non-negative
        // scroll, so anchor the band at zero and let those items clip.
        let left = bounds.origin.x.max(0.0);
        let top = bounds.origin.y.max(0.0);
        PhysicalRect::new(
            left,
            top,
            (bounds.right() - left).max(0.0),
            (bounds.bottom() - top).max(0.0),
        )
    };
    if bounds.size.width > 8192.0 {
        compositor_refuse!("segment is {:.0}px wide", bounds.size.width);
    }
    Some(RootSegment {
        start,
        end,
        bounds,
        space,
        clips: clips.to_vec(),
    })
}

fn viewport_rect(viewport: PhysicalSize) -> PhysicalRect {
    PhysicalRect::new(0.0, 0.0, viewport.width.max(0.0), viewport.height.max(0.0))
}

/// Grows a rectangle outward to the surrounding whole-pixel grid.
///
/// Rasterizing at a fractional origin is equivalent to rasterizing on the
/// absolute pixel grid shifted by that origin; compositing the result back at
/// an integer offset then preserves the reference pixel values. Keeping the
/// origin fractional would force every band through bilinear resampling.
fn pixel_aligned_rect(rect: PhysicalRect) -> PhysicalRect {
    let left = rect.origin.x.floor();
    let top = rect.origin.y.floor();
    let right = rect.right().ceil();
    let bottom = rect.bottom().ceil();
    PhysicalRect::new(left, top, right - left, bottom - top)
}

fn inflate_rect(rect: PhysicalRect, margin: f32) -> PhysicalRect {
    // The raster state treats its origin as a non-negative scroll offset, so a
    // negative layer origin would be clamped and shift the content. Keep the
    // padding on the side the surface can represent: a box at the document
    // origin has no reference padding to its left or above either. Content
    // wholly above or left of the origin becomes an empty layer instead of a
    // negative extent.
    let left = (rect.origin.x - margin).max(0.0);
    let top = (rect.origin.y - margin).max(0.0);
    let right = (rect.right() + margin).max(left);
    let bottom = (rect.bottom() + margin).max(top);
    PhysicalRect::new(left, top, right - left, bottom - top)
}

/// Clamps a translation-only document layer's retained source to the columns
/// that can still reach the viewport.
///
/// The source x coordinate maps to `source_x + bounds.origin.x - scroll.x +
/// translate_x`. A document clip at `C` paints at `C - scroll`, so the scroll
/// cancels: only `source_x + bounds.origin.x + translate_x` has to lie inside
/// the destination bounds. This engine has no horizontal scroll, so the
/// viewport and viewport-space clip bounds are constants too. One extra pixel
/// covers bilinear sampling at the retained edge; the source cannot supply
/// content beyond its own bounds.
fn clamp_translated_source_x(
    bounds: PhysicalRect,
    translate_x: f32,
    viewport: PhysicalSize,
    clips: &[InheritedClip],
) -> PhysicalRect {
    let mut destination_left = 0.0_f32;
    let mut destination_right = viewport.width.max(0.0);
    for clip in clips {
        let clip_bounds = clip_shape_bounds(clip.shape);
        destination_left = destination_left.max(clip_bounds.origin.x);
        destination_right = destination_right.min(clip_bounds.right());
    }
    let left = (destination_left - translate_x - bounds.origin.x).floor() - 1.0;
    let right = (destination_right - translate_x - bounds.origin.x).ceil() + 1.0;
    let left = left.max(bounds.origin.x);
    let right = right.min(bounds.right());
    if right <= left {
        return PhysicalRect::new(bounds.origin.x, bounds.origin.y, 0.0, bounds.size.height);
    }
    PhysicalRect::new(left, bounds.origin.y, right - left, bounds.size.height)
}

fn intersect_rect(first: PhysicalRect, second: PhysicalRect) -> Option<PhysicalRect> {
    let left = first.origin.x.max(second.origin.x);
    let top = first.origin.y.max(second.origin.y);
    let right = first.right().min(second.right());
    let bottom = first.bottom().min(second.bottom());
    (right > left && bottom > top).then(|| PhysicalRect::new(left, top, right - left, bottom - top))
}

/// Whether every edge of `rect` lies on the integer pixel grid.
///
/// The all-rect fast path of the complete rasterizer uses integer cell tests
/// while the retained blit uses pixel centres. Pixel-aligned clip edges make
/// the two agree exactly; a fractional edge keeps the conservative fallback
/// for an extracted scope.
#[allow(clippy::float_cmp)] // clip edges are layout coordinates, not measured values
fn rect_is_pixel_aligned(rect: PhysicalRect) -> bool {
    [rect.origin.x, rect.origin.y, rect.right(), rect.bottom()]
        .iter()
        .all(|value| value.is_finite() && value.fract() == 0.0)
}

/// Resolves inherited clips into one viewport-space rectangle.
///
/// The complete rasterizer's all-rect fast path includes integer pixel `x`
/// when `x >= left && x < right` in the clip's own coordinates. Rounding the
/// edges to `ceil(left)` / `ceil(right)` before handing them to the blit's
/// pixel-centre test preserves exactly that set of pixels.
fn inherited_viewport_clip(
    clips: &[InheritedClip],
    viewport_origin: PhysicalPoint,
    viewport: PhysicalRect,
) -> Option<PhysicalRect> {
    let mut clip = viewport;
    for inherited in clips {
        let ClipShape::Rect(rect) = inherited.shape else {
            return None;
        };
        let rect = match inherited.space {
            PaintCoordinateSpace::Document => PhysicalRect::new(
                rect.origin.x - viewport_origin.x,
                rect.origin.y - viewport_origin.y,
                rect.size.width,
                rect.size.height,
            ),
            PaintCoordinateSpace::Viewport => rect,
        };
        let left = rect.origin.x.ceil();
        let top = rect.origin.y.ceil();
        let right = rect.right().ceil();
        let bottom = rect.bottom().ceil();
        if !left.is_finite() || !top.is_finite() || !right.is_finite() || !bottom.is_finite() {
            return None;
        }
        clip = intersect_rect(
            clip,
            PhysicalRect::new(left, top, right - left, bottom - top),
        )?;
    }
    Some(clip)
}

/// Resolves inherited clips into destination-space shapes for the composite
/// blit. Document clips are anchored in document coordinates, so they move by
/// `-viewport_origin`; viewport clips already are in destination coordinates.
fn destination_clip_shapes(
    clips: &[InheritedClip],
    viewport_origin: PhysicalPoint,
) -> Vec<ClipShape> {
    clips
        .iter()
        .map(|clip| {
            let offset = match clip.space {
                PaintCoordinateSpace::Document => PhysicalPoint {
                    x: -viewport_origin.x,
                    y: -viewport_origin.y,
                },
                PaintCoordinateSpace::Viewport => PhysicalPoint::default(),
            };
            translate_clip_shape(clip.shape, offset)
        })
        .collect()
}

/// Resolves inherited clips into one raw destination-space rectangle.
///
/// Unlike [`inherited_viewport_clip`], this keeps the float edges because the
/// effect path's source was already clipped into the effect input; the
/// composite pass only reproduces the reference offscreen's bounding clip.
fn inherited_clip_bounds(
    clips: &[InheritedClip],
    viewport_origin: PhysicalPoint,
    viewport: PhysicalRect,
) -> Option<PhysicalRect> {
    let mut clip = viewport;
    for inherited in clips {
        let rect = clip_shape_bounds(inherited.shape);
        let rect = match inherited.space {
            PaintCoordinateSpace::Document => PhysicalRect::new(
                rect.origin.x - viewport_origin.x,
                rect.origin.y - viewport_origin.y,
                rect.size.width,
                rect.size.height,
            ),
            PaintCoordinateSpace::Viewport => rect,
        };
        clip = intersect_rect(clip, rect)?;
    }
    Some(clip)
}

fn item_bounds(items: &[DisplayItem]) -> Option<PhysicalRect> {
    items
        .iter()
        .filter(|item| {
            item.bounds.size.width > 0.0
                && item.bounds.size.height > 0.0
                && item.bounds.origin.x.is_finite()
                && item.bounds.origin.y.is_finite()
                && item.bounds.size.width.is_finite()
                && item.bounds.size.height.is_finite()
        })
        .fold(None, |current, item| {
            let next = item.bounds;
            Some(match current {
                Some(current) => {
                    let left = current.origin.x.min(next.origin.x);
                    let top = current.origin.y.min(next.origin.y);
                    let right = current.right().max(next.right());
                    let bottom = current.bottom().max(next.bottom());
                    PhysicalRect::new(left, top, right - left, bottom - top)
                }
                None => next,
            })
        })
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the compositor viewport and band sizes are clamped physical pixel counts"
)]
fn ceil_to_u32(value: f32) -> u32 {
    value.ceil().max(0.0) as u32
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::float_cmp,
        clippy::cast_precision_loss,
        reason = "fixture geometry and band counters are exact small integers"
    )]

    use std::sync::Arc;

    use super::CompositorCache;
    use crate::dom::DomRevision;
    use crate::layout::{PhysicalPoint, PhysicalRect, PhysicalSize};
    use crate::paint::display_list::{
        ClipShape, CornerRadii, FilterEffect, FilterOperation, GradientStop, LinearGradient,
        MaskImage, MaskLayer,
    };
    use crate::paint::{
        BlendMode, Color, CompositingReason, CpuRasterizer, DisplayCommand, DisplayItem,
        DisplayItemId, DisplayList, NoGlyphMasks, PaintCoordinateSpace, PaintPhase,
        StackingContext, Transform2D,
    };

    fn item(index: u32, bounds: PhysicalRect, command: DisplayCommand) -> DisplayItem {
        DisplayItem {
            id: DisplayItemId {
                source: None,
                fragment_hint: index,
                phase: PaintPhase::Background,
                ordinal: index,
            },
            fragment: crate::layout::FragmentId::from_index(index as usize),
            source: None,
            bounds,
            coordinate_space: PaintCoordinateSpace::Document,
            command,
        }
    }

    fn rect(x: f32, y: f32, width: f32, height: f32, color: Color) -> DisplayCommand {
        DisplayCommand::SolidRect {
            rect: PhysicalRect::new(x, y, width, height),
            color,
        }
    }

    fn context(transform: Transform2D, opacity: f32) -> StackingContext {
        context_with_effects(transform, opacity, None, None)
    }

    fn context_with_effects(
        transform: Transform2D,
        opacity: f32,
        filter: Option<FilterEffect>,
        mask: Option<MaskLayer>,
    ) -> StackingContext {
        StackingContext {
            opacity,
            transform,
            blend_mode: BlendMode::Normal,
            isolated: true,
            reason: CompositingReason::Transform,
            filter,
            mask,
        }
    }

    fn list(viewport: PhysicalSize, items: Vec<DisplayItem>) -> DisplayList {
        DisplayList::from_items(DomRevision::default(), viewport, items)
    }

    fn linear_alpha_mask(rect: PhysicalRect) -> MaskLayer {
        MaskLayer {
            image: MaskImage::Linear(LinearGradient {
                rect,
                start: PhysicalPoint {
                    x: rect.origin.x,
                    y: rect.origin.y,
                },
                end: PhysicalPoint {
                    x: rect.origin.x,
                    y: rect.bottom(),
                },
                stops: vec![
                    GradientStop {
                        offset: 0.0,
                        color: Color::rgba(0, 0, 0, 0),
                    },
                    GradientStop {
                        offset: 1.0,
                        color: Color::rgba(0, 0, 0, 255),
                    },
                ],
                repeating: false,
            }),
            tile: rect,
            clip: rect,
            repeat_x: true,
            repeat_y: true,
        }
    }

    fn blur_filter(sigma: f32) -> FilterEffect {
        FilterEffect {
            operations: vec![FilterOperation::Blur(sigma)],
        }
    }

    fn assert_matches_complete_raster(
        cache: &CompositorCache,
        display: &std::sync::Arc<DisplayList>,
        background: Color,
        offset: PhysicalPoint,
        label: &str,
    ) {
        assert_matches_complete_raster_within(cache, display, background, offset, label, 0);
    }

    fn assert_matches_complete_raster_within(
        cache: &CompositorCache,
        display: &std::sync::Arc<DisplayList>,
        background: Color,
        offset: PhysicalPoint,
        label: &str,
        tolerance: u8,
    ) {
        let composited = cache.render(offset, &NoGlyphMasks, None, None);
        let complete =
            CpuRasterizer.rasterize_viewport(display.as_ref(), background, &NoGlyphMasks, offset);
        assert_eq!(
            composited.surface.width(),
            complete.surface.width(),
            "{label} width differs at scroll ({}, {})",
            offset.x,
            offset.y
        );
        assert_eq!(
            composited.surface.height(),
            complete.surface.height(),
            "{label} height differs at scroll ({}, {})",
            offset.x,
            offset.y
        );
        for y in 0..complete.surface.height() {
            for x in 0..complete.surface.width() {
                let actual = composited.surface.pixel(x, y);
                let expected = complete.surface.pixel(x, y);
                if actual == expected {
                    continue;
                }
                let delta = actual.zip(expected).map_or(0, |(left, right)| {
                    [left.red, left.green, left.blue, left.alpha]
                        .into_iter()
                        .zip([right.red, right.green, right.blue, right.alpha])
                        .map(|(left, right)| left.abs_diff(right))
                        .max()
                        .unwrap_or(0)
                });
                assert!(
                    delta <= tolerance,
                    "{label} differs by {delta} at pixel ({x}, {y}) for scroll ({}, {}): {actual:?} != {expected:?}",
                    offset.x,
                    offset.y
                );
            }
        }
        assert_eq!(composited.diagnostics, []);
    }

    #[test]
    fn a_translated_opacity_layer_is_composited_at_its_transform() {
        let items = vec![
            item(
                0,
                PhysicalRect::new(0.0, 0.0, 40.0, 40.0),
                rect(0.0, 0.0, 40.0, 40.0, Color::WHITE),
            ),
            item(
                1,
                PhysicalRect::new(0.0, 0.0, 40.0, 40.0),
                DisplayCommand::PushStackingContext(context(
                    Transform2D {
                        translate_x: 10.0,
                        ..Transform2D::default()
                    },
                    0.5,
                )),
            ),
            item(
                2,
                PhysicalRect::new(0.0, 0.0, 10.0, 10.0),
                rect(0.0, 0.0, 10.0, 10.0, Color::BLACK),
            ),
            item(
                3,
                PhysicalRect::new(0.0, 0.0, 40.0, 40.0),
                DisplayCommand::PopStackingContext,
            ),
        ];
        let display = list(
            PhysicalSize {
                width: 40.0,
                height: 40.0,
            },
            items,
        );
        let cache = CompositorCache::from_display_list(std::sync::Arc::new(display), Color::WHITE)
            .expect("the scene is compositable");
        assert_eq!(cache.layer_count(), 2, "one root segment and one layer");
        let output = cache.render(PhysicalPoint::default(), &NoGlyphMasks, None, None);
        assert_eq!(output.surface.pixel(0, 0), Some(Color::WHITE));
        // The child moves right by 10 and is half transparent over white.
        assert_eq!(output.surface.pixel(15, 5), Some(Color::rgb(128, 128, 128)));
        assert_eq!(output.surface.pixel(5, 5), Some(Color::WHITE));
        assert_eq!(output.diagnostics, []);
    }

    #[test]
    fn scrolling_reuses_cached_bands_and_only_rasterizes_new_ones() {
        // A 600px viewport over 2048px of content: the first frame needs two
        // bands, a 16px scroll needs neither band again, and a jump to the
        // bottom exposes new bands.
        let viewport = PhysicalSize {
            width: 100.0,
            height: 600.0,
        };
        let items = vec![
            item(
                0,
                PhysicalRect::new(0.0, 0.0, 100.0, 2048.0),
                rect(0.0, 0.0, 100.0, 2048.0, Color::WHITE),
            ),
            item(
                1,
                PhysicalRect::new(0.0, 200.0, 100.0, 20.0),
                rect(0.0, 200.0, 100.0, 20.0, Color::rgb(255, 0, 0)),
            ),
        ];
        let display = list(viewport, items);
        let cache = CompositorCache::from_display_list(std::sync::Arc::new(display), Color::WHITE)
            .expect("the scene is compositable");
        let first = cache.render(PhysicalPoint::default(), &NoGlyphMasks, None, None);
        assert_eq!(first.surface.pixel(10, 210), Some(Color::rgb(255, 0, 0)));
        let first_stats = cache.stats();
        assert!(first_stats.bands_rasterized > 0);
        assert_eq!(first_stats.last_frame_bands, 2);
        assert_eq!(first_stats.frames, 1);

        let scrolled = cache.render(PhysicalPoint { x: 0.0, y: 16.0 }, &NoGlyphMasks, None, None);
        let second_stats = cache.stats();
        assert_eq!(
            second_stats.last_frame_bands, 0,
            "the same two bands cover 16px"
        );
        assert_eq!(second_stats.bands_rasterized, first_stats.bands_rasterized);
        assert_eq!(scrolled.surface.pixel(10, 194), Some(Color::rgb(255, 0, 0)));

        let _ = cache.render(
            PhysicalPoint { x: 0.0, y: 1400.0 },
            &NoGlyphMasks,
            None,
            None,
        );
        let third_stats = cache.stats();
        assert!(
            third_stats.last_frame_bands > 0,
            "the jump exposes new bands"
        );
        assert!(third_stats.cached_bands <= 4);
        assert_eq!(third_stats.frames, 3);
    }

    #[test]
    fn long_scroll_keeps_hot_bands_and_repaints_evicted_pixels() {
        let viewport = PhysicalSize {
            width: 12.0,
            height: 16.0,
        };
        let display = Arc::new(list(
            viewport,
            (0..80)
                .map(|i| {
                    let y = i as f32 * 16.0;
                    let color = Color::rgb(u8::try_from(i).unwrap(), 12, 24);
                    item(
                        i,
                        PhysicalRect::new(0.0, y, 12.0, 16.0),
                        rect(0.0, y, 12.0, 16.0, color),
                    )
                })
                .collect(),
        ));
        let mut cache = CompositorCache::from_display_list(Arc::clone(&display), Color::WHITE)
            .expect("the scene is compositable");
        cache.band_height = 16;
        cache.band_budget = 2 * 12 * 16 * size_of::<Color>();
        let scroll = |index: u32| {
            let offset = PhysicalPoint {
                x: 0.0,
                y: index as f32 * 16.0,
            };
            assert_matches_complete_raster(&cache, &display, Color::WHITE, offset, "scroll");
            let stats = cache.stats();
            assert!(stats.cached_bytes <= cache.band_budget);
            stats.last_frame_bands
        };
        assert_eq!(scroll(0), 1);
        assert_eq!(scroll(1), 1);
        assert_eq!(scroll(0), 0);
        assert_eq!(scroll(2), 1);
        assert_eq!(scroll(0), 0, "reused first band gets a second chance");
        assert_eq!(scroll(1), 1, "the cold band was evicted");
        for index in 3..80 {
            assert_eq!(scroll(index), 1);
        }
        assert_eq!(scroll(0), 1, "returning after a long scroll repaints");
        let stats = cache.stats();
        assert_eq!(stats.cached_bytes, cache.band_budget);
        assert_eq!(stats.cached_bands, 2);
        assert_eq!(stats.evicted_bands, stats.bands_rasterized - 2);
    }

    #[test]
    fn tiny_bands_are_limited_by_count_even_below_the_byte_budget() {
        let mut bands = super::BandCache::default();
        for index in 0..=super::MAX_BANDS {
            let surface = super::Surface::new(1, 1, Color::BLACK);
            let _ = bands.insert(
                (1, index, 0),
                super::CachedBand::new(surface, false, false),
                super::MAX_BAND_BYTES,
            );
        }
        assert_eq!(bands.evictions, 1);
        assert_eq!(bands.entries.len(), super::MAX_BANDS);
        assert_eq!(bands.order.len(), super::MAX_BANDS);
        assert_eq!(bands.bytes, super::MAX_BANDS * size_of::<Color>());
        assert!(bands.get((1, 0, 0)).is_none());
    }

    #[test]
    fn oversized_band_is_painted_without_displacing_smaller_bands() {
        let viewport = PhysicalSize {
            width: 16.0,
            height: 8.0,
        };
        let display = Arc::new(list(
            viewport,
            vec![item(
                0,
                PhysicalRect::new(0.0, 0.0, 16.0, 24.0),
                rect(0.0, 0.0, 16.0, 24.0, Color::BLACK),
            )],
        ));
        let mut cache = CompositorCache::from_display_list(Arc::clone(&display), Color::WHITE)
            .expect("the scene is compositable");
        cache.band_height = 16;
        cache.band_budget = 16 * 8 * size_of::<Color>();
        for y in [16.0, 0.0, 16.0] {
            assert_matches_complete_raster(
                &cache,
                &display,
                Color::WHITE,
                PhysicalPoint { x: 0.0, y },
                "oversized",
            );
            assert_eq!(cache.stats().cached_bytes, cache.band_budget);
        }
        assert_eq!(cache.stats().evicted_bands, 0);
        assert_eq!(cache.stats().last_frame_bands, 0);
        assert_eq!(cache.stats().bands_rasterized, 2);
    }

    #[test]
    fn the_composited_pixels_match_a_full_raster() {
        let viewport = PhysicalSize {
            width: 80.0,
            height: 60.0,
        };
        let items = vec![
            item(
                0,
                PhysicalRect::new(0.0, 0.0, 80.0, 60.0),
                rect(0.0, 0.0, 80.0, 60.0, Color::WHITE),
            ),
            item(
                1,
                PhysicalRect::new(0.0, 10.0, 20.0, 20.0),
                rect(0.0, 10.0, 20.0, 20.0, Color::rgb(0, 0, 255)),
            ),
            item(
                2,
                PhysicalRect::new(0.0, 0.0, 20.0, 20.0),
                DisplayCommand::PushStackingContext(context(
                    Transform2D {
                        translate_x: 5.0,
                        translate_y: 5.0,
                        ..Transform2D::default()
                    },
                    0.5,
                )),
            ),
            item(
                3,
                PhysicalRect::new(0.0, 0.0, 20.0, 20.0),
                rect(0.0, 0.0, 20.0, 20.0, Color::rgb(255, 0, 0)),
            ),
            item(
                4,
                PhysicalRect::new(0.0, 0.0, 20.0, 20.0),
                DisplayCommand::PopStackingContext,
            ),
            item(
                5,
                PhysicalRect::new(0.0, 40.0, 80.0, 10.0),
                rect(0.0, 40.0, 80.0, 10.0, Color::rgb(0, 128, 0)),
            ),
        ];
        let display = std::sync::Arc::new(list(viewport, items));
        let compositor =
            CompositorCache::from_display_list(std::sync::Arc::clone(&display), Color::BLACK)
                .expect("the scene is compositable");
        let composited = compositor.render(PhysicalPoint::default(), &NoGlyphMasks, None, None);
        let full = CpuRasterizer.rasterize(display.as_ref(), Color::BLACK, &NoGlyphMasks);
        assert_eq!(composited.surface, full.surface);
    }

    #[test]
    fn a_transformed_layer_is_not_clipped_to_its_untransformed_bounds() {
        let viewport = PhysicalSize {
            width: 80.0,
            height: 60.0,
        };
        let items = vec![
            item(
                0,
                PhysicalRect::new(0.0, 0.0, 80.0, 60.0),
                rect(0.0, 0.0, 80.0, 60.0, Color::WHITE),
            ),
            item(
                1,
                PhysicalRect::new(0.0, 0.0, 20.0, 20.0),
                DisplayCommand::PushStackingContext(context(
                    Transform2D {
                        translate_x: 50.0,
                        ..Transform2D::default()
                    },
                    1.0,
                )),
            ),
            item(
                2,
                PhysicalRect::new(0.0, 0.0, 20.0, 20.0),
                rect(0.0, 0.0, 20.0, 20.0, Color::rgb(255, 0, 0)),
            ),
            item(
                3,
                PhysicalRect::new(0.0, 0.0, 20.0, 20.0),
                DisplayCommand::PopStackingContext,
            ),
        ];
        let display = list(viewport, items);
        let cache = CompositorCache::from_display_list(std::sync::Arc::new(display), Color::BLACK)
            .expect("translation is compositable");
        let output = cache.render(PhysicalPoint::default(), &NoGlyphMasks, None, None);
        assert_eq!(output.surface.pixel(55, 5), Some(Color::rgb(255, 0, 0)));
        assert_eq!(output.surface.pixel(5, 5), Some(Color::WHITE));
    }

    #[test]
    fn twenty_sixteen_pixel_scrolls_rasterize_at_most_one_new_band() {
        let viewport = PhysicalSize {
            width: 120.0,
            height: 600.0,
        };
        let items = vec![
            item(
                0,
                PhysicalRect::new(0.0, 0.0, 120.0, 4096.0),
                rect(0.0, 0.0, 120.0, 4096.0, Color::WHITE),
            ),
            item(
                1,
                PhysicalRect::new(0.0, 100.0, 120.0, 20.0),
                rect(0.0, 100.0, 120.0, 20.0, Color::rgb(0, 0, 255)),
            ),
        ];
        let display = list(viewport, items);
        let cache = CompositorCache::from_display_list(std::sync::Arc::new(display), Color::WHITE)
            .expect("the scene is compositable");
        let _ = cache.render(PhysicalPoint::default(), &NoGlyphMasks, None, None);
        for frame in 1..=20 {
            let _ = cache.render(
                PhysicalPoint {
                    x: 0.0,
                    y: frame as f32 * 16.0,
                },
                &NoGlyphMasks,
                None,
                None,
            );
            let stats = cache.stats();
            assert_eq!(stats.frames, frame + 1);
            assert!(
                stats.last_frame_bands <= 1,
                "frame {frame} rasterized {} new bands; a 16px scroll crosses at most one 512px band boundary",
                stats.last_frame_bands
            );
        }
    }

    /// A retained scene is built from the device-scaled display list, so a
    /// CSS scroll offset has to reach the compositor as `offset * scale`.
    /// Passing CSS directly leaves the frame 2x behind (and the cached bands
    /// would stay correct but the wrong rows would be presented).
    #[test]
    fn a_two_x_scene_scrolls_by_the_scaled_origin() {
        let logical = list(
            PhysicalSize {
                width: 40.0,
                height: 60.0,
            },
            vec![
                item(
                    0,
                    PhysicalRect::new(0.0, 0.0, 40.0, 400.0),
                    rect(0.0, 0.0, 40.0, 400.0, Color::WHITE),
                ),
                item(
                    1,
                    PhysicalRect::new(0.0, 130.0, 40.0, 20.0),
                    rect(0.0, 130.0, 40.0, 20.0, Color::rgb(0, 0, 255)),
                ),
            ],
        );
        let physical = logical.scaled(2.0);
        let cache = CompositorCache::from_display_list(Arc::new(physical.clone()), Color::WHITE)
            .expect("the scaled scene is compositable");
        // 120 CSS px of scroll is 240 physical px.
        let composited = cache.render(
            PhysicalPoint { x: 0.0, y: 240.0 },
            &NoGlyphMasks,
            None,
            None,
        );
        let reference = CpuRasterizer.rasterize_viewport(
            &physical,
            Color::WHITE,
            &NoGlyphMasks,
            PhysicalPoint { x: 0.0, y: 240.0 },
        );
        assert_eq!(composited.surface, reference.surface);
        assert_eq!(composited.surface.pixel(5, 25), Some(Color::rgb(0, 0, 255)));
        let unstaled = cache.render(
            PhysicalPoint { x: 0.0, y: 120.0 },
            &NoGlyphMasks,
            None,
            None,
        );
        assert_ne!(
            unstaled.surface.pixel(5, 25),
            Some(Color::rgb(0, 0, 255)),
            "using the CSS offset directly would drift the presented frame"
        );
    }

    #[test]
    fn fixed_bands_keep_only_painted_pixels_and_reuse_empty_results() {
        let viewport = PhysicalSize {
            width: 320.0,
            height: 240.0,
        };
        for color in [
            Color::BLACK,
            Color::rgba(10, 30, 50, 123),
            Color::TRANSPARENT,
        ] {
            let mut fixed = item(
                0,
                PhysicalRect::new(0.0, 0.0, 320.0, 240.0),
                rect(271.0, 208.0, 37.0, 12.0, color),
            );
            fixed.coordinate_space = PaintCoordinateSpace::Viewport;
            let display = Arc::new(list(viewport, vec![fixed]));
            let mut cache = CompositorCache::from_display_list(Arc::clone(&display), Color::WHITE)
                .expect("fixed source");
            cache.band_budget = 37 * 12 * size_of::<Color>();
            for y in [0.0, 83.0, 300.0] {
                assert_matches_complete_raster(
                    &cache,
                    &display,
                    Color::WHITE,
                    PhysicalPoint { x: 7.0, y },
                    "fixed",
                );
                assert_eq!(
                    cache.stats().cached_bytes,
                    if color.alpha == 0 {
                        0
                    } else {
                        cache.band_budget
                    }
                );
                assert_eq!(cache.stats().bands_rasterized, 1);
            }
        }
    }

    #[test]
    fn a_trimmed_fixed_opacity_layer_keeps_its_origin_and_transparent_holes() {
        let viewport = PhysicalSize {
            width: 70.0,
            height: 60.0,
        };
        let bounds = PhysicalRect::new(9.0, 19.0, 60.0, 41.0);
        let mut items = vec![
            item(
                0,
                bounds,
                DisplayCommand::PushStackingContext(context(Transform2D::default(), 0.5)),
            ),
            item(1, bounds, rect(9.0, 19.0, 30.0, 5.0, Color::BLACK)),
            item(
                2,
                bounds,
                rect(40.0, 45.0, 29.0, 16.0, Color::rgb(20, 40, 90)),
            ),
            item(3, bounds, DisplayCommand::PopStackingContext),
        ];
        for item in &mut items {
            item.coordinate_space = PaintCoordinateSpace::Viewport;
        }
        let display = Arc::new(list(viewport, items));
        let cache = CompositorCache::from_display_list(Arc::clone(&display), Color::WHITE)
            .expect("fixed opacity layer");
        for y in [0.0, 45.0, 900.0] {
            assert_matches_complete_raster(
                &cache,
                &display,
                Color::WHITE,
                PhysicalPoint { x: 0.0, y },
                "fixed opacity",
            );
            assert_eq!(cache.stats().cached_bytes, 60 * 41 * size_of::<Color>());
        }
    }

    #[test]
    fn fixed_content_is_retained_in_viewport_space() {
        let viewport = PhysicalSize {
            width: 80.0,
            height: 60.0,
        };
        let mut fixed = item(
            1,
            PhysicalRect::new(0.0, 10.0, 20.0, 10.0),
            rect(0.0, 10.0, 20.0, 10.0, Color::rgb(255, 0, 0)),
        );
        fixed.coordinate_space = PaintCoordinateSpace::Viewport;
        let items = vec![
            item(
                0,
                PhysicalRect::new(0.0, 0.0, 80.0, 200.0),
                rect(0.0, 0.0, 80.0, 200.0, Color::WHITE),
            ),
            item(
                2,
                PhysicalRect::new(0.0, 100.0, 80.0, 10.0),
                rect(0.0, 100.0, 80.0, 10.0, Color::rgb(0, 0, 255)),
            ),
        ];
        let mut all = items;
        all.insert(1, fixed);
        let display = std::sync::Arc::new(list(viewport, all));
        let cache = CompositorCache::from_display_list(Arc::clone(&display), Color::WHITE)
            .expect("a fixed item is a viewport-space segment");
        let composited = cache.render(PhysicalPoint { x: 0.0, y: 50.0 }, &NoGlyphMasks, None, None);
        let full = CpuRasterizer.rasterize_viewport(
            display.as_ref(),
            Color::WHITE,
            &NoGlyphMasks,
            PhysicalPoint { x: 0.0, y: 50.0 },
        );
        assert_eq!(composited.surface, full.surface);
        assert_eq!(composited.surface.pixel(5, 15), Some(Color::rgb(255, 0, 0)));
        assert_eq!(composited.surface.pixel(5, 55), Some(Color::rgb(0, 0, 255)));
    }

    #[test]
    fn scaled_and_rotated_layers_match_the_full_raster() {
        let viewport = PhysicalSize {
            width: 80.0,
            height: 60.0,
        };
        let transforms = [
            Transform2D {
                scale_x: 2.0,
                scale_y: 2.0,
                ..Transform2D::default()
            },
            Transform2D {
                scale_x: 0.866_025_4,
                skew_x: -0.5,
                skew_y: 0.5,
                scale_y: 0.866_025_4,
                ..Transform2D::default()
            },
        ];
        for transform in transforms {
            let items = vec![
                item(
                    0,
                    PhysicalRect::new(0.0, 0.0, 80.0, 60.0),
                    rect(0.0, 0.0, 80.0, 60.0, Color::WHITE),
                ),
                item(
                    1,
                    PhysicalRect::new(0.0, 0.0, 20.0, 20.0),
                    DisplayCommand::PushStackingContext(context(transform, 0.75)),
                ),
                item(
                    2,
                    PhysicalRect::new(0.0, 0.0, 20.0, 20.0),
                    rect(0.0, 0.0, 20.0, 20.0, Color::rgb(255, 0, 0)),
                ),
                item(
                    3,
                    PhysicalRect::new(0.0, 0.0, 20.0, 20.0),
                    DisplayCommand::PopStackingContext,
                ),
            ];
            let display = std::sync::Arc::new(list(viewport, items));
            let cache =
                CompositorCache::from_display_list(std::sync::Arc::clone(&display), Color::WHITE)
                    .expect("an affine layer is compositable");
            let composited = cache.render(PhysicalPoint::default(), &NoGlyphMasks, None, None);
            let full = CpuRasterizer.rasterize(display.as_ref(), Color::WHITE, &NoGlyphMasks);
            assert_eq!(
                composited.surface, full.surface,
                "transform {transform:?} differs from the complete raster"
            );
        }
    }

    #[test]
    fn ancestor_clips_scroll_independently_of_a_retained_sticky_header() {
        let viewport = PhysicalSize {
            width: 80.0,
            height: 60.0,
        };
        let header = PhysicalRect::new(0.0, 20.0, 80.0, 16.0);
        let outer = PhysicalRect::new(5.0, 15.0, 68.0, 107.0);
        let inner = PhysicalRect::new(2.0, 24.0, 60.0, 90.0);
        let constraint = crate::layout::StickyConstraint {
            margin_rect: header,
            containing_block: PhysicalRect::new(0.0, 0.0, 80.0, 120.0),
            insets: crate::layout::StickyInsets {
                top: Some(0.0),
                ..crate::layout::StickyInsets::default()
            },
            scrollport: viewport,
            scrollport_origin: PhysicalPoint::default(),
            scroll_container: None,
        };
        let mut items = vec![
            item(0, outer, DisplayCommand::PushClip(ClipShape::Rect(outer))),
            item(1, inner, DisplayCommand::PushClip(ClipShape::Rect(inner))),
            item(2, header, DisplayCommand::PushSticky(Box::new(constraint))),
            item(3, header, rect(0.0, 20.0, 80.0, 16.0, Color::BLACK)),
            item(4, header, DisplayCommand::PopSticky),
            item(5, inner, DisplayCommand::PopClip),
            item(
                6,
                PhysicalRect::new(0.0, 85.0, 80.0, 4.0),
                rect(0.0, 85.0, 80.0, 4.0, Color::rgb(30, 90, 240)),
            ),
            item(7, outer, DisplayCommand::PopClip),
            item(
                8,
                PhysicalRect::new(0.0, 93.0, 80.0, 2.0),
                rect(0.0, 93.0, 80.0, 2.0, Color::BLACK),
            ),
        ];
        let display = Arc::new(list(viewport, items.clone()));
        let cache = CompositorCache::from_display_list(Arc::clone(&display), Color::WHITE)
            .expect("aligned document clips can be applied after sticky displacement");
        assert_eq!(cache.layer_count(), 2, "no surface for the clip pushes");
        for y in [0.0, 19.0, 32.0, 66.0, 103.0, 109.0, 117.0, 124.0, 0.0] {
            assert_matches_complete_raster(
                &cache,
                &display,
                Color::WHITE,
                PhysicalPoint { x: 0.0, y },
                "clipped sticky",
            );
        }
        assert_eq!(cache.stats().bands_rasterized, 2);
        items[1].command =
            DisplayCommand::PushClip(ClipShape::Rect(PhysicalRect::new(2.5, 24.0, 60.0, 90.0)));
        assert!(
            CompositorCache::from_display_list(Arc::new(list(viewport, items)), Color::WHITE)
                .is_none()
        );
    }

    #[test]
    fn a_sticky_layer_is_displaced_at_composite_time() {
        let viewport = PhysicalSize {
            width: 80.0,
            height: 60.0,
        };
        let constraint = crate::layout::StickyConstraint {
            margin_rect: PhysicalRect::new(0.0, 0.0, 80.0, 20.0),
            containing_block: PhysicalRect::new(0.0, 0.0, 80.0, 200.0),
            insets: crate::layout::StickyInsets {
                top: Some(0.0),
                ..crate::layout::StickyInsets::default()
            },
            scrollport: viewport,
            scrollport_origin: PhysicalPoint::default(),
            scroll_container: None,
        };
        let items = vec![
            item(
                0,
                PhysicalRect::new(0.0, 0.0, 80.0, 200.0),
                rect(0.0, 0.0, 80.0, 200.0, Color::WHITE),
            ),
            item(
                1,
                PhysicalRect::new(0.0, 0.0, 80.0, 20.0),
                DisplayCommand::PushSticky(Box::new(constraint)),
            ),
            item(
                2,
                PhysicalRect::new(0.0, 0.0, 80.0, 20.0),
                rect(0.0, 0.0, 80.0, 20.0, Color::rgb(255, 0, 0)),
            ),
            item(
                3,
                PhysicalRect::new(0.0, 0.0, 80.0, 20.0),
                DisplayCommand::PopSticky,
            ),
            item(
                4,
                PhysicalRect::new(0.0, 100.0, 80.0, 10.0),
                rect(0.0, 100.0, 80.0, 10.0, Color::rgb(0, 0, 255)),
            ),
        ];
        let display = std::sync::Arc::new(list(viewport, items));
        let cache =
            CompositorCache::from_display_list(std::sync::Arc::clone(&display), Color::WHITE)
                .expect("a top-level sticky scope is compositable");
        for offset in [0.0, 10.0, 50.0, 120.0, 300.0] {
            let composited = cache.render(
                PhysicalPoint { x: 0.0, y: offset },
                &NoGlyphMasks,
                None,
                None,
            );
            let full = CpuRasterizer.rasterize_viewport(
                display.as_ref(),
                Color::WHITE,
                &NoGlyphMasks,
                PhysicalPoint { x: 0.0, y: offset },
            );
            assert_eq!(
                composited.surface, full.surface,
                "sticky scene differs from the complete raster at scroll {offset}"
            );
        }
        let composited = cache.render(PhysicalPoint { x: 0.0, y: 50.0 }, &NoGlyphMasks, None, None);
        assert_eq!(composited.surface.pixel(5, 5), Some(Color::rgb(255, 0, 0)));
        assert_eq!(composited.surface.pixel(5, 55), Some(Color::rgb(0, 0, 255)));
    }

    #[test]
    fn a_blurred_layer_matches_the_complete_raster_across_band_boundaries() {
        // The layer is taller than one 512px band. A banded filter would blur
        // each half against transparent pixels at the split; the retained
        // effect surface filters the whole layer once.
        let viewport = PhysicalSize {
            width: 120.0,
            height: 700.0,
        };
        let items = vec![
            item(
                0,
                PhysicalRect::new(0.0, 0.0, 120.0, 700.0),
                rect(0.0, 0.0, 120.0, 700.0, Color::WHITE),
            ),
            item(
                1,
                PhysicalRect::new(0.0, 0.0, 120.0, 700.0),
                DisplayCommand::PushStackingContext(context_with_effects(
                    Transform2D::default(),
                    1.0,
                    Some(blur_filter(3.0)),
                    None,
                )),
            ),
            item(
                2,
                PhysicalRect::new(30.0, 50.0, 60.0, 600.0),
                rect(30.0, 50.0, 60.0, 600.0, Color::rgb(220, 30, 30)),
            ),
            item(
                3,
                PhysicalRect::new(30.0, 470.0, 60.0, 80.0),
                rect(30.0, 470.0, 60.0, 80.0, Color::rgb(30, 60, 220)),
            ),
            item(
                4,
                PhysicalRect::new(0.0, 0.0, 120.0, 700.0),
                DisplayCommand::PopStackingContext,
            ),
        ];
        let display = std::sync::Arc::new(list(viewport, items));
        let cache =
            CompositorCache::from_display_list(std::sync::Arc::clone(&display), Color::WHITE)
                .expect("a filtered top-level layer is retainable");
        assert_eq!(cache.layer_count(), 2, "one root segment and one layer");
        let blur_reach = (3.0_f32 * 3.0).ceil();
        for offset in [PhysicalPoint::default(), PhysicalPoint { x: 0.0, y: 16.0 }] {
            // Keep the fixture's whole blur support inside the complete
            // raster's viewport-sized offscreen surface so the reference does
            // not clip effect input at its own edge.
            assert!(50.0 - blur_reach >= offset.y);
            assert!(650.0 + blur_reach <= offset.y + viewport.height);
            assert_matches_complete_raster(&cache, &display, Color::WHITE, offset, "blurred layer");
        }
        let stats = cache.stats();
        assert!(
            stats.cached_bands >= 1,
            "the effect surface must be retained"
        );
    }

    #[test]
    fn a_gradient_masked_layer_matches_the_complete_raster() {
        let viewport = PhysicalSize {
            width: 120.0,
            height: 120.0,
        };
        let masked = PhysicalRect::new(20.0, 20.0, 60.0, 60.0);
        let items = vec![
            item(
                0,
                PhysicalRect::new(0.0, 0.0, 120.0, 120.0),
                rect(0.0, 0.0, 120.0, 120.0, Color::WHITE),
            ),
            item(
                1,
                masked,
                DisplayCommand::PushStackingContext(context_with_effects(
                    Transform2D::default(),
                    1.0,
                    None,
                    Some(linear_alpha_mask(masked)),
                )),
            ),
            item(
                2,
                masked,
                rect(
                    masked.origin.x,
                    masked.origin.y,
                    masked.size.width,
                    masked.size.height,
                    Color::rgb(220, 40, 40),
                ),
            ),
            item(3, masked, DisplayCommand::PopStackingContext),
        ];
        let display = std::sync::Arc::new(list(viewport, items));
        let cache =
            CompositorCache::from_display_list(std::sync::Arc::clone(&display), Color::WHITE)
                .expect("a masked top-level layer is retainable");
        for offset in [PhysicalPoint::default(), PhysicalPoint { x: 0.0, y: 37.0 }] {
            assert_matches_complete_raster(
                &cache,
                &display,
                Color::WHITE,
                offset,
                "gradient-masked layer",
            );
        }
        let output = cache.render(PhysicalPoint::default(), &NoGlyphMasks, None, None);
        let middle = output.surface.pixel(50, 50).expect("inside the mask");
        assert_ne!(middle, Color::rgb(220, 40, 40), "the mask alpha must apply");
        assert_ne!(
            middle,
            Color::WHITE,
            "the masked rect still covers the pixel"
        );
    }

    #[test]
    fn a_filtered_layer_with_opacity_and_transform_matches_the_complete_raster() {
        let viewport = PhysicalSize {
            width: 160.0,
            height: 160.0,
        };
        let filter = FilterEffect {
            operations: vec![
                FilterOperation::Brightness(1.3),
                FilterOperation::Grayscale(0.4),
            ],
        };
        let transform = Transform2D {
            scale_x: 1.25,
            scale_y: 1.25,
            translate_x: 3.0,
            translate_y: 2.0,
            ..Transform2D::default()
        };
        let items = vec![
            item(
                0,
                PhysicalRect::new(0.0, 0.0, 160.0, 160.0),
                rect(0.0, 0.0, 160.0, 160.0, Color::WHITE),
            ),
            item(
                1,
                PhysicalRect::new(30.0, 30.0, 40.0, 40.0),
                DisplayCommand::PushStackingContext(context_with_effects(
                    transform,
                    0.55,
                    Some(filter),
                    None,
                )),
            ),
            item(
                2,
                PhysicalRect::new(30.0, 30.0, 40.0, 40.0),
                rect(30.0, 30.0, 40.0, 40.0, Color::rgb(210, 60, 30)),
            ),
            item(
                3,
                PhysicalRect::new(48.0, 38.0, 18.0, 24.0),
                rect(48.0, 38.0, 18.0, 24.0, Color::rgb(20, 80, 200)),
            ),
            item(
                4,
                PhysicalRect::new(30.0, 30.0, 40.0, 40.0),
                DisplayCommand::PopStackingContext,
            ),
        ];
        let display = std::sync::Arc::new(list(viewport, items));
        let cache =
            CompositorCache::from_display_list(std::sync::Arc::clone(&display), Color::WHITE)
                .expect("a filtered transformed layer is retainable");
        for offset in [PhysicalPoint::default(), PhysicalPoint { x: 0.0, y: 16.0 }] {
            assert_matches_complete_raster(
                &cache,
                &display,
                Color::WHITE,
                offset,
                "filtered transformed layer",
            );
        }
    }

    #[test]
    fn a_viewport_space_filter_and_mask_match_the_complete_raster() {
        let viewport = PhysicalSize {
            width: 120.0,
            height: 80.0,
        };
        let masked = PhysicalRect::new(10.0, 10.0, 70.0, 50.0);
        let mut items = vec![
            item(
                0,
                PhysicalRect::new(0.0, 0.0, 120.0, 400.0),
                rect(0.0, 0.0, 120.0, 400.0, Color::WHITE),
            ),
            item(
                1,
                masked,
                DisplayCommand::PushStackingContext(context_with_effects(
                    Transform2D::default(),
                    1.0,
                    Some(FilterEffect {
                        operations: vec![FilterOperation::Brightness(0.8)],
                    }),
                    Some(linear_alpha_mask(masked)),
                )),
            ),
            item(
                2,
                masked,
                rect(10.0, 10.0, 70.0, 50.0, Color::rgb(40, 160, 60)),
            ),
            item(3, masked, DisplayCommand::PopStackingContext),
        ];
        for fixed in &mut items {
            fixed.coordinate_space = PaintCoordinateSpace::Viewport;
        }
        let display = std::sync::Arc::new(list(viewport, items));
        let cache =
            CompositorCache::from_display_list(std::sync::Arc::clone(&display), Color::WHITE)
                .expect("a fixed filtered/masked layer is retainable");
        for offset in [PhysicalPoint::default(), PhysicalPoint { x: 0.0, y: 41.0 }] {
            assert_matches_complete_raster(
                &cache,
                &display,
                Color::WHITE,
                offset,
                "viewport-space filter and mask",
            );
        }
    }

    /// A fixed-position item inside an overflow clip is legal in a display
    /// list: the complete raster applies the scrolled document clip to the
    /// viewport-space item. The retained path must keep that scene instead of
    /// rejecting it and forcing a full raster for every scroll frame.
    #[test]
    fn a_viewport_item_inside_a_document_clip_stays_retained() {
        let viewport = PhysicalSize {
            width: 120.0,
            height: 100.0,
        };
        let clip = PhysicalRect::new(8.0, 8.0, 80.0, 50.0);
        let mut fixed = item(
            2,
            PhysicalRect::new(0.0, 0.0, 40.0, 20.0),
            rect(0.0, 0.0, 40.0, 20.0, Color::rgb(200, 40, 40)),
        );
        fixed.coordinate_space = PaintCoordinateSpace::Viewport;
        let items = vec![
            item(0, clip, DisplayCommand::PushClip(ClipShape::Rect(clip))),
            item(
                1,
                clip,
                rect(0.0, 0.0, 120.0, 300.0, Color::rgb(238, 238, 238)),
            ),
            fixed,
            item(3, clip, DisplayCommand::PopClip),
            item(
                4,
                PhysicalRect::new(0.0, 60.0, 120.0, 240.0),
                rect(0.0, 60.0, 120.0, 240.0, Color::rgb(10, 120, 10)),
            ),
        ];
        let display = std::sync::Arc::new(list(viewport, items));
        let cache =
            CompositorCache::from_display_list(std::sync::Arc::clone(&display), Color::WHITE)
                .expect("a viewport item inside a document clip is retainable");
        for y in [0.0, 7.0, 30.0, 55.0, 90.0] {
            assert_matches_complete_raster(
                &cache,
                &display,
                Color::WHITE,
                PhysicalPoint { x: 0.0, y },
                "viewport item inside a document clip",
            );
        }
    }

    /// The composite-time clip only supports axis-aligned rectangles. A
    /// rounded clip around a coordinate-space boundary must keep the
    /// conservative complete-raster fallback instead of approximating it.
    #[test]
    fn a_rounded_clip_across_a_coordinate_space_boundary_falls_back() {
        let viewport = PhysicalSize {
            width: 120.0,
            height: 100.0,
        };
        let clip = ClipShape::RoundedRect {
            rect: PhysicalRect::new(8.0, 8.0, 80.0, 50.0),
            radii: crate::paint::display_list::CornerRadii {
                top_left: 6.0,
                top_right: 6.0,
                bottom_right: 6.0,
                bottom_left: 6.0,
            },
        };
        let mut fixed = item(
            2,
            PhysicalRect::new(0.0, 0.0, 40.0, 20.0),
            rect(0.0, 0.0, 40.0, 20.0, Color::rgb(200, 40, 40)),
        );
        fixed.coordinate_space = PaintCoordinateSpace::Viewport;
        let items = vec![
            item(
                0,
                PhysicalRect::new(8.0, 8.0, 80.0, 50.0),
                DisplayCommand::PushClip(clip),
            ),
            fixed,
            item(
                3,
                PhysicalRect::new(8.0, 8.0, 80.0, 50.0),
                DisplayCommand::PopClip,
            ),
        ];
        let display = list(viewport, items);
        assert!(
            CompositorCache::from_display_list(std::sync::Arc::new(display), Color::WHITE)
                .is_none(),
            "the complete-raster fallback must remain for an unsupported clip shape"
        );
    }

    /// A transformed stacking context is painted into a viewport-sized
    /// offscreen by the complete rasterizer before it is warped. Across scroll
    /// offsets that offscreen clips the source at the viewport edge, so the
    /// retained source must map the reference viewport back into layer-local
    /// coordinates and mask bilinear neighbors outside it. These cases cover
    /// the Baidu-shaped triggers: a vertical flip, a half-scale scope and an
    /// identity opacity scope, inside a document clip and outside one.
    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "the case table is one parameterized scene; splitting it would hide which transform each row covers"
    )]
    fn transformed_contexts_match_the_complete_raster_across_scroll_offsets() {
        let viewport = PhysicalSize {
            width: 100.0,
            height: 100.0,
        };
        let clip = PhysicalRect::new(0.0, 0.0, 100.0, 300.0);
        let body = PhysicalRect::new(20.0, 20.0, 40.0, 40.0);
        let cases = [
            (
                "flip",
                PaintCoordinateSpace::Document,
                Transform2D {
                    scale_x: -1.0,
                    scale_y: -1.0,
                    translate_x: 100.0,
                    translate_y: 100.0,
                    ..Transform2D::default()
                },
                1.0,
                true,
            ),
            (
                "half-scale",
                PaintCoordinateSpace::Document,
                Transform2D {
                    scale_x: 0.5,
                    scale_y: 0.5,
                    ..Transform2D::default()
                },
                1.0,
                true,
            ),
            (
                "document-opacity",
                PaintCoordinateSpace::Document,
                Transform2D::default(),
                0.85,
                true,
            ),
            (
                "viewport-opacity",
                PaintCoordinateSpace::Viewport,
                Transform2D::default(),
                0.85,
                true,
            ),
            (
                "flip-without-clip",
                PaintCoordinateSpace::Document,
                Transform2D {
                    scale_x: -1.0,
                    scale_y: -1.0,
                    translate_x: 100.0,
                    translate_y: 100.0,
                    ..Transform2D::default()
                },
                1.0,
                false,
            ),
        ];
        for (label, space, transform, opacity, clipped) in cases {
            let mut items = vec![item(
                0,
                PhysicalRect::new(0.0, 0.0, 100.0, 100.0),
                rect(0.0, 0.0, 100.0, 100.0, Color::rgb(250, 250, 250)),
            )];
            if clipped {
                items.push(item(
                    1,
                    clip,
                    DisplayCommand::PushClip(ClipShape::Rect(clip)),
                ));
            }
            let mut push = item(
                2,
                body,
                DisplayCommand::PushStackingContext(context(transform, opacity)),
            );
            push.coordinate_space = space;
            items.push(push);
            let mut content = item(
                3,
                body,
                rect(
                    body.origin.x,
                    body.origin.y,
                    40.0,
                    40.0,
                    Color::rgb(10, 120, 200),
                ),
            );
            content.coordinate_space = space;
            content.bounds = body;
            items.push(content);
            let mut pop = item(4, body, DisplayCommand::PopStackingContext);
            pop.coordinate_space = space;
            items.push(pop);
            if clipped {
                items.push(item(5, clip, DisplayCommand::PopClip));
            }
            items.push(item(
                6,
                PhysicalRect::new(0.0, 100.0, 100.0, 100.0),
                rect(0.0, 100.0, 100.0, 100.0, Color::rgb(10, 120, 10)),
            ));
            let display = std::sync::Arc::new(list(viewport, items));
            let cache =
                CompositorCache::from_display_list(std::sync::Arc::clone(&display), Color::WHITE)
                    .expect("the transformed scope is retainable");
            for y in [0.0, 10.0, 30.0, 55.0, 80.0] {
                assert_matches_complete_raster(
                    &cache,
                    &display,
                    Color::WHITE,
                    PhysicalPoint { x: 0.0, y },
                    label,
                );
            }
        }
    }

    /// The all-rect fast path of the complete rasterizer admits integer pixel
    /// `x` when `x >= left && x < right`. Rounding clip edges outward to whole
    /// pixels reproduces exactly that set when they reach the blit.
    #[test]
    fn inherited_viewport_clips_follow_the_rect_cell_rule() {
        let viewport = PhysicalRect::new(0.0, 0.0, 120.0, 100.0);
        let clips = [super::InheritedClip {
            shape: ClipShape::Rect(PhysicalRect::new(8.4, 7.6, 80.2, 50.3)),
            space: PaintCoordinateSpace::Document,
        }];
        assert_eq!(
            super::inherited_viewport_clip(&clips, PhysicalPoint { x: 0.0, y: 0.0 }, viewport),
            Some(PhysicalRect::new(9.0, 8.0, 80.0, 50.0))
        );
        assert_eq!(
            super::inherited_viewport_clip(&clips, PhysicalPoint { x: 10.0, y: 4.0 }, viewport),
            Some(PhysicalRect::new(0.0, 4.0, 79.0, 50.0))
        );
    }

    /// An empty stacking context paints no pixels anywhere. It must not force
    /// the complete-raster fallback just because its bounds are empty.
    #[test]
    fn an_empty_stacking_context_does_not_invalidate_the_scene() {
        let viewport = PhysicalSize {
            width: 80.0,
            height: 60.0,
        };
        let bounds = PhysicalRect::new(0.0, 0.0, 80.0, 60.0);
        let items = vec![
            item(0, bounds, rect(0.0, 0.0, 80.0, 60.0, Color::WHITE)),
            item(
                1,
                bounds,
                DisplayCommand::PushStackingContext(context(
                    Transform2D {
                        translate_x: 8.0,
                        ..Transform2D::default()
                    },
                    0.0,
                )),
            ),
            item(2, bounds, DisplayCommand::PopStackingContext),
            item(
                3,
                PhysicalRect::new(10.0, 10.0, 20.0, 20.0),
                rect(10.0, 10.0, 20.0, 20.0, Color::rgb(0, 0, 255)),
            ),
        ];
        let display = std::sync::Arc::new(list(viewport, items));
        let cache =
            CompositorCache::from_display_list(std::sync::Arc::clone(&display), Color::WHITE)
                .expect("an empty stacking context is retainable");
        assert_matches_complete_raster(
            &cache,
            &display,
            Color::WHITE,
            PhysicalPoint::default(),
            "empty stacking context",
        );
    }

    /// A carousel track is a translation-only stacking context far wider than
    /// the raster ceiling. Only the narrow source interval that the translation
    /// can carry into the rounded clip is visible; the retained compositor
    /// keeps that interval and applies the clip in destination coordinates.
    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "the fixture builds one wide layer plus two gradients that cover both translation axes"
    )]
    fn a_wide_translated_layer_inside_a_rounded_clip_matches_the_complete_raster() {
        let viewport = PhysicalSize {
            width: 220.0,
            height: 180.0,
        };
        let clip_rect = PhysicalRect::new(24.4, 20.6, 160.3, 119.2);
        let clip = ClipShape::RoundedRect {
            rect: clip_rect,
            radii: CornerRadii {
                top_left: 28.3,
                top_right: 24.7,
                bottom_right: 30.1,
                bottom_left: 22.9,
            },
        };
        let mut items = vec![
            item(
                0,
                PhysicalRect::new(0.0, 0.0, 220.0, 600.0),
                rect(0.0, 0.0, 220.0, 600.0, Color::rgb(245, 245, 245)),
            ),
            item(1, clip_rect, DisplayCommand::PushClip(clip)),
            item(
                2,
                PhysicalRect::new(0.0, 0.0, 9000.0, 260.0),
                DisplayCommand::PushStackingContext(context(
                    Transform2D {
                        translate_x: -3000.0,
                        ..Transform2D::default()
                    },
                    1.0,
                )),
            ),
            // Two non-overlapping gradients keep each pixel a single draw, so
            // the composite-time clip and the reference's per-item clip agree
            // even on partially covered boundary cells. The top half varies
            // horizontally and the bottom half vertically, so both a dropped
            // column and a wrong row are visible.
            item(
                3,
                PhysicalRect::new(0.0, 0.0, 9000.0, 130.0),
                DisplayCommand::LinearGradient(LinearGradient {
                    rect: PhysicalRect::new(0.0, 0.0, 9000.0, 130.0),
                    start: PhysicalPoint { x: 0.0, y: 0.0 },
                    end: PhysicalPoint { x: 9000.0, y: 0.0 },
                    stops: vec![
                        GradientStop {
                            offset: 0.0,
                            color: Color::rgb(30, 90, 200),
                        },
                        GradientStop {
                            offset: 0.35,
                            color: Color::rgb(220, 40, 30),
                        },
                        GradientStop {
                            offset: 0.72,
                            color: Color::rgb(40, 180, 80),
                        },
                        GradientStop {
                            offset: 1.0,
                            color: Color::rgb(240, 200, 20),
                        },
                    ],
                    repeating: false,
                }),
            ),
            item(
                4,
                PhysicalRect::new(0.0, 130.0, 9000.0, 130.0),
                DisplayCommand::LinearGradient(LinearGradient {
                    rect: PhysicalRect::new(0.0, 130.0, 9000.0, 130.0),
                    start: PhysicalPoint { x: 0.0, y: 130.0 },
                    end: PhysicalPoint { x: 0.0, y: 260.0 },
                    stops: vec![
                        GradientStop {
                            offset: 0.0,
                            color: Color::rgb(10, 10, 10),
                        },
                        GradientStop {
                            offset: 0.5,
                            color: Color::rgb(120, 180, 220),
                        },
                        GradientStop {
                            offset: 1.0,
                            color: Color::rgb(250, 250, 250),
                        },
                    ],
                    repeating: false,
                }),
            ),
        ];
        items.push(item(
            400,
            PhysicalRect::new(0.0, 0.0, 9000.0, 260.0),
            DisplayCommand::PopStackingContext,
        ));
        items.push(item(401, clip_rect, DisplayCommand::PopClip));
        items.push(item(
            402,
            PhysicalRect::new(0.0, 300.0, 220.0, 300.0),
            rect(0.0, 300.0, 220.0, 300.0, Color::rgb(10, 120, 10)),
        ));
        let display = std::sync::Arc::new(list(viewport, items));
        let cache =
            CompositorCache::from_display_list(std::sync::Arc::clone(&display), Color::WHITE)
                .expect("a wide translated scope inside a rounded clip is retainable");
        assert_eq!(cache.layer_count(), 3, "two root segments and one layer");
        for y in [0.0, 23.0, 60.0, 97.0] {
            assert_matches_complete_raster(
                &cache,
                &display,
                Color::WHITE,
                PhysicalPoint { x: 0.0, y },
                "wide translated layer inside a rounded clip",
            );
        }
    }

    /// The source-width clamp must also work without an inherited clip: a
    /// translated 9000px strip is visible only through the viewport, and the
    /// retained columns have to follow the translation at every scroll row.
    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "the fixture builds one wide layer plus two gradients that cover both translation axes"
    )]
    fn a_wide_translated_layer_without_a_clip_keeps_the_visible_columns() {
        let viewport = PhysicalSize {
            width: 220.0,
            height: 180.0,
        };
        let items = vec![
            item(
                0,
                PhysicalRect::new(0.0, 0.0, 220.0, 600.0),
                rect(0.0, 0.0, 220.0, 600.0, Color::rgb(245, 245, 245)),
            ),
            item(
                1,
                PhysicalRect::new(0.0, 0.0, 9000.0, 260.0),
                DisplayCommand::PushStackingContext(context(
                    Transform2D {
                        translate_x: -4500.0,
                        ..Transform2D::default()
                    },
                    1.0,
                )),
            ),
            item(
                2,
                PhysicalRect::new(0.0, 0.0, 9000.0, 130.0),
                DisplayCommand::LinearGradient(LinearGradient {
                    rect: PhysicalRect::new(0.0, 0.0, 9000.0, 130.0),
                    start: PhysicalPoint { x: 0.0, y: 0.0 },
                    end: PhysicalPoint { x: 9000.0, y: 0.0 },
                    stops: vec![
                        GradientStop {
                            offset: 0.0,
                            color: Color::rgb(240, 30, 30),
                        },
                        GradientStop {
                            offset: 0.5,
                            color: Color::rgb(30, 220, 60),
                        },
                        GradientStop {
                            offset: 1.0,
                            color: Color::rgb(30, 60, 220),
                        },
                    ],
                    repeating: false,
                }),
            ),
            item(
                3,
                PhysicalRect::new(0.0, 130.0, 9000.0, 130.0),
                DisplayCommand::LinearGradient(LinearGradient {
                    rect: PhysicalRect::new(0.0, 130.0, 9000.0, 130.0),
                    start: PhysicalPoint { x: 0.0, y: 130.0 },
                    end: PhysicalPoint { x: 0.0, y: 260.0 },
                    stops: vec![
                        GradientStop {
                            offset: 0.0,
                            color: Color::rgb(20, 20, 20),
                        },
                        GradientStop {
                            offset: 1.0,
                            color: Color::rgb(250, 250, 250),
                        },
                    ],
                    repeating: false,
                }),
            ),
            item(
                4,
                PhysicalRect::new(0.0, 0.0, 9000.0, 260.0),
                DisplayCommand::PopStackingContext,
            ),
        ];
        let display = std::sync::Arc::new(list(viewport, items));
        let cache =
            CompositorCache::from_display_list(std::sync::Arc::clone(&display), Color::WHITE)
                .expect("a wide translated layer is retainable without a clip");
        assert_eq!(cache.layer_count(), 2, "one root segment and one layer");
        for y in [0.0, 33.0, 70.0] {
            assert_matches_complete_raster(
                &cache,
                &display,
                Color::WHITE,
                PhysicalPoint { x: 0.0, y },
                "wide translated layer without a clip",
            );
        }
    }

    /// An effect inside a rounded clip must clip its *input* before the filter
    /// runs, then clip the composite result like the reference pop. Both a
    /// blur (whose support reaches the clip edge) and a per-pixel filter are
    /// covered.
    #[test]
    fn effects_inside_a_rounded_clip_match_the_complete_raster() {
        let viewport = PhysicalSize {
            width: 200.0,
            height: 200.0,
        };
        let rounded = |rect: PhysicalRect, radius: f32| ClipShape::RoundedRect {
            rect,
            radii: CornerRadii {
                top_left: radius,
                top_right: radius,
                bottom_right: radius,
                bottom_left: radius,
            },
        };
        let cases = [
            (
                "blur",
                PhysicalRect::new(30.0, 50.0, 140.0, 100.0),
                24.0,
                blur_filter(3.0),
                PhysicalRect::new(50.0, 60.0, 100.0, 70.0),
                vec![0.0, 16.0],
            ),
            (
                "brightness",
                PhysicalRect::new(30.4, 30.6, 119.3, 118.2),
                30.2,
                FilterEffect {
                    operations: vec![FilterOperation::Brightness(0.75)],
                },
                PhysicalRect::new(30.4, 30.6, 119.3, 118.2),
                vec![0.0, 15.0, 25.0],
            ),
        ];
        for (label, clip_rect, radius, filter, content, offsets) in cases {
            let clip = rounded(clip_rect, radius);
            let items = vec![
                item(
                    0,
                    PhysicalRect::new(0.0, 0.0, 200.0, 500.0),
                    rect(0.0, 0.0, 200.0, 500.0, Color::rgb(245, 245, 245)),
                ),
                item(1, clip_rect, DisplayCommand::PushClip(clip)),
                item(
                    2,
                    content,
                    DisplayCommand::PushStackingContext(context_with_effects(
                        Transform2D::default(),
                        1.0,
                        Some(filter),
                        None,
                    )),
                ),
                item(
                    3,
                    content,
                    rect(
                        content.origin.x,
                        content.origin.y,
                        content.size.width,
                        content.size.height,
                        Color::rgb(210, 50, 40),
                    ),
                ),
                item(
                    4,
                    PhysicalRect::new(content.origin.x + 10.0, content.origin.y + 12.0, 28.0, 32.0),
                    rect(
                        content.origin.x + 10.0,
                        content.origin.y + 12.0,
                        28.0,
                        32.0,
                        Color::rgb(30, 80, 210),
                    ),
                ),
                item(5, content, DisplayCommand::PopStackingContext),
                item(6, clip_rect, DisplayCommand::PopClip),
            ];
            let display = std::sync::Arc::new(list(viewport, items));
            let cache =
                CompositorCache::from_display_list(std::sync::Arc::clone(&display), Color::WHITE)
                    .expect("an effect inside a rounded clip is retainable");
            for y in offsets {
                assert_matches_complete_raster(
                    &cache,
                    &display,
                    Color::WHITE,
                    PhysicalPoint { x: 0.0, y },
                    label,
                );
            }
        }
    }

    /// A band with partially transparent pixels must paint its items over the
    /// real destination. Caching it on a transparent surface and compositing
    /// once would round the overlapping translucent rects twice and drift by a
    /// channel even though the geometry is identical.
    #[test]
    fn translucent_overlapping_bands_match_the_complete_raster() {
        let viewport = PhysicalSize {
            width: 80.0,
            height: 60.0,
        };
        let items = vec![
            item(
                0,
                PhysicalRect::new(8.0, 8.0, 40.0, 30.0),
                rect(8.0, 8.0, 40.0, 30.0, Color::rgba(220, 30, 40, 128)),
            ),
            item(
                1,
                PhysicalRect::new(24.0, 18.0, 40.0, 30.0),
                rect(24.0, 18.0, 40.0, 30.0, Color::rgba(20, 60, 220, 128)),
            ),
            item(
                2,
                PhysicalRect::new(0.0, 40.0, 80.0, 20.0),
                rect(0.0, 40.0, 80.0, 20.0, Color::rgba(10, 160, 80, 96)),
            ),
        ];
        let display = std::sync::Arc::new(list(viewport, items));
        let cache =
            CompositorCache::from_display_list(std::sync::Arc::clone(&display), Color::WHITE)
                .expect("translucent root content is retainable");
        assert_eq!(cache.layer_count(), 1, "one root segment");
        for offset in [0.0, 7.0, 23.0] {
            // A cached translucent band rounds once when it is composited over
            // the destination. The complete raster rounds after each draw, so
            // the two may differ by one channel. That is invisible and is the
            // cost of retaining the band; exact per-item replay is available
            // through `RENDER_COMPOSITOR_EXACT_ALPHA=1`.
            assert_matches_complete_raster_within(
                &cache,
                &display,
                Color::WHITE,
                PhysicalPoint { x: 0.0, y: offset },
                "translucent root band",
                1,
            );
        }
    }

    /// Item bounds can reach above the document origin (a fixed sidebar emitted
    /// in document space, for example). The band rasterizer treats its origin
    /// as a non-negative scroll offset, so the segment must anchor at zero
    /// instead of shifting every item by the negative origin.
    #[test]
    fn a_segment_with_negative_item_bounds_keeps_its_items_in_place() {
        let viewport = PhysicalSize {
            width: 80.0,
            height: 60.0,
        };
        let items = vec![
            item(
                0,
                PhysicalRect::new(0.0, -24.0, 80.0, 18.0),
                rect(0.0, -24.0, 80.0, 18.0, Color::rgb(200, 30, 30)),
            ),
            item(
                1,
                PhysicalRect::new(6.0, 10.0, 30.0, 20.0),
                rect(6.0, 10.0, 30.0, 20.0, Color::rgb(20, 160, 60)),
            ),
            item(
                2,
                PhysicalRect::new(40.0, 0.0, 30.0, 50.0),
                rect(40.0, 0.0, 30.0, 50.0, Color::rgb(30, 60, 200)),
            ),
        ];
        let display = std::sync::Arc::new(list(viewport, items));
        let cache =
            CompositorCache::from_display_list(std::sync::Arc::clone(&display), Color::WHITE)
                .expect("a segment with negative bounds is retainable");
        for offset in [0.0, 12.0] {
            assert_matches_complete_raster(
                &cache,
                &display,
                Color::WHITE,
                PhysicalPoint { x: 0.0, y: offset },
                "segment with negative item bounds",
            );
        }
    }

    /// A non-translation effect inside a clip still needs the clip applied to
    /// its input before the warp; keep the complete-raster fallback.
    #[test]
    fn a_scaled_effect_inside_a_clip_keeps_the_complete_raster_fallback() {
        let viewport = PhysicalSize {
            width: 80.0,
            height: 80.0,
        };
        let clip = PhysicalRect::new(8.0, 8.0, 60.0, 60.0);
        let items = vec![
            item(0, clip, DisplayCommand::PushClip(ClipShape::Rect(clip))),
            item(
                1,
                clip,
                DisplayCommand::PushStackingContext(context_with_effects(
                    Transform2D {
                        scale_x: 1.5,
                        scale_y: 1.5,
                        ..Transform2D::default()
                    },
                    1.0,
                    Some(blur_filter(2.0)),
                    None,
                )),
            ),
            item(2, clip, rect(8.0, 8.0, 40.0, 40.0, Color::rgb(200, 40, 40))),
            item(3, clip, DisplayCommand::PopStackingContext),
            item(4, clip, DisplayCommand::PopClip),
        ];
        let display = list(viewport, items);
        assert!(
            CompositorCache::from_display_list(std::sync::Arc::new(display), Color::WHITE)
                .is_none(),
            "a scaled effect inside a clip must keep the fallback"
        );
    }
    struct ColdCancelGlyphs {
        armed: std::sync::atomic::AtomicBool,
        cancelled: std::sync::atomic::AtomicBool,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl crate::paint::GlyphMaskProvider for ColdCancelGlyphs {
        fn mask(
            &self,
            _font: crate::paint::FontInstanceId,
            _glyph: crate::paint::GlyphId,
            _font_size: f32,
        ) -> Option<crate::paint::GlyphMask> {
            use std::sync::atomic::Ordering;
            let previous = self.calls.fetch_add(1, Ordering::Relaxed);
            if previous == 0 && self.armed.load(Ordering::Relaxed) {
                self.cancelled.store(true, Ordering::Release);
            }
            Some(crate::paint::GlyphMask {
                width: 4,
                height: 4,
                left: 0,
                top: 4,
                coverage: vec![255; 16],
            })
        }
    }

    impl crate::paint::RasterControl for ColdCancelGlyphs {
        fn is_cancelled(&self) -> bool {
            self.cancelled.load(std::sync::atomic::Ordering::Acquire)
        }
    }

    #[test]
    fn cancellation_inside_cold_band_never_caches_partial_raster() {
        use crate::paint::{FontInstanceId, GlyphId, GlyphInstance, GlyphRun};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        for effect in [false, true] {
            let viewport = PhysicalSize {
                width: 120.0,
                height: 100.0,
            };
            let bounds = PhysicalRect::new(8.0, 10.0, 100.0, 80.0);
            let glyphs = (0..128)
                .map(|index| GlyphInstance {
                    glyph: GlyphId(65),
                    position: PhysicalPoint {
                        x: 10.0 + f32::from(u16::try_from(index % 16).unwrap()) * 5.0,
                        y: 20.0 + f32::from(u16::try_from(index / 16).unwrap()) * 7.0,
                    },
                    advance: 5.0,
                })
                .collect();
            let mut items = Vec::new();
            if effect {
                items.push(item(
                    0,
                    bounds,
                    DisplayCommand::PushStackingContext(context_with_effects(
                        Transform2D::default(),
                        1.0,
                        Some(FilterEffect {
                            operations: vec![FilterOperation::Brightness(0.8)],
                        }),
                        None,
                    )),
                ));
            }
            items.push(item(
                1,
                bounds,
                DisplayCommand::GlyphRun(GlyphRun {
                    font: FontInstanceId(0),
                    font_size: 12.0,
                    color: Color::rgb(40, 100, 200),
                    glyphs,
                }),
            ));
            if effect {
                items.push(item(2, bounds, DisplayCommand::PopStackingContext));
            }
            let display = Arc::new(list(viewport, items));
            let cache = CompositorCache::from_display_list(Arc::clone(&display), Color::WHITE)
                .expect("cold glyph/effect scene is retainable");
            let backend = ColdCancelGlyphs {
                armed: AtomicBool::new(true),
                cancelled: AtomicBool::new(false),
                calls: AtomicUsize::new(0),
            };
            let _cancelled = cache.render(PhysicalPoint::default(), &backend, None, Some(&backend));
            let stats = cache.stats();
            assert!(
                backend.cancelled.load(Ordering::Acquire),
                "fixture actually cancelled inside the first glyph"
            );
            assert_eq!(
                backend.calls.load(Ordering::Relaxed),
                1,
                "newly superseded cold paint must stop at its first glyph (effect={effect})"
            );
            assert_eq!(stats.frames, 0, "cancelled frame is not completed");
            assert_eq!(stats.bands_rasterized, 0, "incomplete input is not a band");
            assert_eq!(stats.cached_bands, 0);
            assert_eq!(stats.cached_bytes, 0);

            backend.armed.store(false, Ordering::Relaxed);
            backend.cancelled.store(false, Ordering::Release);
            let expected = CpuRasterizer.rasterize_viewport(
                display.as_ref(),
                Color::WHITE,
                &backend,
                PhysicalPoint::default(),
            );
            let resumed = cache.render(PhysicalPoint::default(), &backend, None, Some(&backend));
            assert_eq!(
                resumed, expected,
                "no poisoned partial pixels (effect={effect})"
            );
            let resumed_stats = cache.stats();
            assert_eq!(resumed_stats.frames, 1);
            assert_eq!(resumed_stats.bands_rasterized, 1);
            assert_eq!(resumed_stats.cached_bands, 1);
            assert!(resumed_stats.cached_bytes > 0);

            backend.cancelled.store(true, Ordering::Release);
            let before = backend.calls.load(Ordering::Relaxed);
            let _cancelled_again =
                cache.render(PhysicalPoint::default(), &backend, None, Some(&backend));
            assert_eq!(backend.calls.load(Ordering::Relaxed), before);
            assert_eq!(cache.stats().frames, 1);
            assert_eq!(cache.stats().cached_bytes, resumed_stats.cached_bytes);
        }
    }
    struct ReadyParallelGlyphs {
        mask: Arc<crate::paint::GlyphMask>,
    }

    impl crate::paint::GlyphMaskProvider for ReadyParallelGlyphs {
        fn mask(
            &self,
            _font: crate::paint::FontInstanceId,
            glyph: crate::paint::GlyphId,
            _font_size: f32,
        ) -> Option<crate::paint::GlyphMask> {
            (glyph.0 == 65).then(|| (*self.mask).clone())
        }

        fn shared_mask(
            &self,
            _font: crate::paint::FontInstanceId,
            glyph: crate::paint::GlyphId,
            _font_size: f32,
        ) -> Option<Arc<crate::paint::GlyphMask>> {
            (glyph.0 == 65).then(|| Arc::clone(&self.mask))
        }

        fn cached_mask_for_parallel(
            &self,
            font: crate::paint::FontInstanceId,
            glyph: crate::paint::GlyphId,
            font_size: f32,
        ) -> Option<Arc<crate::paint::GlyphMask>> {
            self.shared_mask(font, glyph, font_size)
        }
    }

    fn ready_parallel_glyphs() -> ReadyParallelGlyphs {
        ReadyParallelGlyphs {
            mask: Arc::new(crate::paint::GlyphMask {
                width: 4,
                height: 4,
                left: 0,
                top: 4,
                coverage: vec![255; 16],
            }),
        }
    }

    fn parallel_glyph_item(glyph: u32, bounds: PhysicalRect) -> DisplayItem {
        use crate::paint::{FontInstanceId, GlyphId, GlyphInstance, GlyphRun};
        item(
            1,
            bounds,
            DisplayCommand::GlyphRun(GlyphRun {
                font: FontInstanceId(0),
                font_size: 12.0,
                color: Color::BLACK,
                glyphs: (0..128)
                    .map(|index| GlyphInstance {
                        glyph: GlyphId(glyph),
                        position: PhysicalPoint {
                            x: 10.0 + f32::from(u16::try_from(index % 16).unwrap()) * 5.0,
                            y: 20.0 + f32::from(u16::try_from(index / 16).unwrap()) * 120.0,
                        },
                        advance: 5.0,
                    })
                    .collect(),
            }),
        )
    }

    #[test]
    fn parallel_band_memory_cap_and_immutable_glyph_snapshot_refusals() {
        use super::{parallel_band_size_allowed, parallel_glyph_snapshot};
        assert!(parallel_band_size_allowed(PhysicalSize {
            width: 2560.0,
            height: 512.0,
        }));
        assert!(!parallel_band_size_allowed(PhysicalSize {
            width: 4096.0,
            height: 512.0,
        }));
        assert!(!parallel_band_size_allowed(PhysicalSize {
            width: 40.0,
            height: 40.0,
        }));

        let glyphs = ready_parallel_glyphs();
        let bounds = PhysicalRect::new(0.0, 0.0, 1024.0, 1000.0);
        let present = parallel_glyph_item(65, bounds);
        let snapshot = parallel_glyph_snapshot(std::slice::from_ref(&present), &glyphs, None)
            .expect("all glyph keys are already cached");
        assert_eq!(snapshot.masks.len(), 1);
        assert!(Arc::ptr_eq(
            snapshot.masks.values().next().unwrap(),
            &glyphs.mask
        ));
        assert!(parallel_glyph_snapshot(&[present], &NoGlyphMasks, None).is_none());
        assert!(
            parallel_glyph_snapshot(&[parallel_glyph_item(66, bounds)], &glyphs, None).is_none()
        );
        assert!(
            parallel_glyph_snapshot(&[item(0, bounds, DisplayCommand::PopClip)], &glyphs, None)
                .is_none()
        );
        assert!(
            parallel_glyph_snapshot(
                &[item(
                    0,
                    bounds,
                    DisplayCommand::PushStackingContext(context(Transform2D::default(), 0.5))
                )],
                &glyphs,
                None,
            )
            .is_none()
        );
    }

    #[test]
    fn paired_cold_inputs_preserve_full_pixels_cache_order_and_scroll() {
        struct SerialGlyphs<'a>(&'a ReadyParallelGlyphs);
        impl crate::paint::GlyphMaskProvider for SerialGlyphs<'_> {
            fn mask(
                &self,
                font: crate::paint::FontInstanceId,
                glyph: crate::paint::GlyphId,
                size: f32,
            ) -> Option<crate::paint::GlyphMask> {
                crate::paint::GlyphMaskProvider::mask(self.0, font, glyph, size)
            }
            fn shared_mask(
                &self,
                font: crate::paint::FontInstanceId,
                glyph: crate::paint::GlyphId,
                size: f32,
            ) -> Option<Arc<crate::paint::GlyphMask>> {
                crate::paint::GlyphMaskProvider::shared_mask(self.0, font, glyph, size)
            }
        }
        let viewport = PhysicalSize {
            width: 1024.0,
            height: 768.0,
        };
        let bounds = PhysicalRect::new(0.0, 0.0, 1024.0, 1800.0);
        let items = vec![
            item(
                0,
                bounds,
                rect(0.0, 0.0, 1024.0, 1800.0, Color::rgb(240, 245, 251)),
            ),
            parallel_glyph_item(65, bounds),
        ];
        let display = Arc::new(list(viewport, items));
        let cache = CompositorCache::from_display_list(Arc::clone(&display), Color::WHITE)
            .expect("ordinary document bands");
        let glyphs = ready_parallel_glyphs();
        let serial = CompositorCache::from_display_list(Arc::clone(&display), Color::WHITE)
            .expect("serial control");
        let serial_glyphs = SerialGlyphs(&glyphs);
        for y in [0.0, 200.0, 1024.0, 1400.0, 0.0] {
            let offset = PhysicalPoint { x: 0.0, y };
            let expected =
                CpuRasterizer.rasterize_viewport(display.as_ref(), Color::WHITE, &glyphs, offset);
            let actual = cache.render(offset, &glyphs, None, None);
            let sequential = serial.render(offset, &serial_glyphs, None, None);
            assert_eq!(actual, expected);
            assert_eq!(actual, sequential);
            let mut parallel_stats = cache.stats();
            let serial_stats = serial.stats();
            parallel_stats.parallel_band_pairs = 0;
            assert_eq!(parallel_stats, serial_stats, "exact ordered cache work");
        }
        eprintln!(
            "actual scoped cold pairs: {}",
            cache.stats().parallel_band_pairs
        );
    }

    #[test]
    fn cancellation_of_paired_cold_inputs_leaves_no_partial_band() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct CancelRows(AtomicUsize);
        impl crate::paint::RasterControl for CancelRows {
            fn is_cancelled(&self) -> bool {
                self.0.fetch_add(1, Ordering::Relaxed) >= 12
            }
            fn supports_parallel_checks(&self) -> bool {
                true
            }
        }
        let viewport = PhysicalSize {
            width: 1024.0,
            height: 768.0,
        };
        let bounds = PhysicalRect::new(0.0, 0.0, 1024.0, 1600.0);
        let display = Arc::new(list(
            viewport,
            vec![item(
                0,
                bounds,
                rect(0.0, 0.0, 1024.0, 1600.0, Color::BLACK),
            )],
        ));
        let cache = CompositorCache::from_display_list(Arc::clone(&display), Color::WHITE).unwrap();
        let control = CancelRows(AtomicUsize::new(0));
        let _cancelled = cache.render(
            PhysicalPoint::default(),
            &NoGlyphMasks,
            None,
            Some(&control),
        );
        let stats = cache.stats();
        assert_eq!(stats.frames, 0);
        assert_eq!(stats.cached_bands, 0);
        assert_eq!(stats.cached_bytes, 0);
        assert_eq!(stats.bands_rasterized, 0);
        let actual = cache.render(PhysicalPoint::default(), &NoGlyphMasks, None, None);
        let expected = CpuRasterizer.rasterize_viewport(
            display.as_ref(),
            Color::WHITE,
            &NoGlyphMasks,
            PhysicalPoint::default(),
        );
        assert_eq!(actual, expected);
    }
}
