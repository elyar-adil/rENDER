//! Deterministic CPU reference rasterizer.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::css::properties::BorderStyle;
use crate::image::{DecodedImage, ImageResources};
use crate::layout::{PhysicalPoint, PhysicalRect, PhysicalSize, StickyConstraint};

use super::color::{Color, clamped_rounded_u8};
use super::display_list::{
    BorderPaint, BoxShadowPaint, ClipFillRule, ClipShape, ConicGradient, CornerRadii,
    DisplayCommand, DisplayItem, DisplayItemId, DisplayList, FilterEffect, FilterOperation,
    FontInstanceId, GlyphId, GlyphRun, LinearGradient, ListMarkerPaint, ListMarkerShape, MaskImage,
    MaskLayer, PaintCoordinateSpace, PaintPhase, RadialGradient, StackingContext, TextDecoration,
    TextDecorationStyle, TextShadowPaint, Transform2D, outset_adjusted_radius,
};
use super::scene::{PaintDamage, PaintScene, PaintTile, RetainedFrame};
use super::sticky::sticky_displacement;

mod fractional_image;

/// A scaled copy of one decoded image at one destination size.
///
/// A photo-heavy page asks the rasterizer to rescale the same image on every
/// frame and every scroll step. The complete raster's cost was dominated by
/// that repeated bilinear work. The cached surface is only used when the
/// destination origin and size are whole pixels, so its sampling grid is the
/// same wherever the image is placed.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ScaledImageKey {
    image: usize,
    source: (u32, u32, u32, u32),
    width: u32,
    height: u32,
}

struct ScaledImageEntry {
    /// Weak identity reserves the allocation address while this entry exists,
    /// without retaining the full decoded pixels after the last live owner.
    image: Weak<DecodedImage>,
    surface: Arc<Surface>,
    pixels: usize,
}

#[derive(Default)]
struct ScaledImageCache {
    entries: HashMap<ScaledImageKey, ScaledImageEntry>,
    /// FIFO eviction order. `VecDeque` keeps eviction O(1) when a busy page
    /// cycles through many image sizes.
    order: VecDeque<ScaledImageKey>,
    pixels: usize,
}

const MAX_SCALED_IMAGE_ENTRIES: usize = 48;
const MAX_SCALED_IMAGE_PIXELS: usize = 8 * 1024 * 1024;
/// One cached image beyond this size is not worth retaining.
const MAX_SCALED_IMAGE_SURFACE_PIXELS: usize = 2 * 1024 * 1024;

static SCALED_IMAGE_CACHE: OnceLock<Mutex<ScaledImageCache>> = OnceLock::new();

impl ScaledImageCache {
    fn prune_unused(&mut self) {
        self.entries.retain(|_, entry| {
            if entry.image.strong_count() == 0 {
                self.pixels = self.pixels.saturating_sub(entry.pixels);
                false
            } else {
                true
            }
        });
        self.order.retain(|key| self.entries.contains_key(key));
    }
}

/// Drop derived cached still-image surfaces whose last original owner has
/// gone away. A live source keeps its original cache admission and FIFO
/// budget; an in-flight raster retains its own returned surface.
pub fn prune_unused_scaled_images() {
    if let Some(cache) = SCALED_IMAGE_CACHE.get() {
        cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prune_unused();
    }
    fractional_image::prune_unused();
}

/// Video frames change on every display tick. Unlike still-image caching,
/// retain only a few destination-sized results and weak source identities.
/// The weak identity keeps its allocation address from being reused while
/// the entry exists, without retaining full decoder planes or packed readback.
struct PlanarScaleEntry {
    _image: Weak<DecodedImage>,
    surface: Arc<Surface>,
    pixels: usize,
}
#[derive(Default)]
struct PlanarScaleCache {
    entries: HashMap<ScaledImageKey, PlanarScaleEntry>,
    /// FIFO eviction order. Avoid shifting every key on each eviction.
    order: VecDeque<ScaledImageKey>,
    pixels: usize,
}
const MAX_PLANAR_SCALE_ENTRIES: usize = 4;
const MAX_PLANAR_SCALE_PIXELS: usize = 2 * 1024 * 1024;
const MAX_PLANAR_SCALE_AXIS: u32 = 8192;
static PLANAR_SCALE_CACHE: OnceLock<Mutex<PlanarScaleCache>> = OnceLock::new();

#[derive(Clone, Copy)]
struct AxisSample {
    low: u32,
    high: u32,
    fraction: f32,
}

/// Precompute only destination-coordinate sampling, using the same f32
/// operations and edge clamping as the reference bilinear sampler. This
/// avoids recalculating x/y division and bounds for every destination pixel.
#[allow(clippy::float_cmp)] // exact zero-fraction branch matches reference sampler
fn planar_axis(origin: f32, size: f32, destination: u32) -> Option<Vec<AxisSample>> {
    if destination == 0
        || destination > MAX_PLANAR_SCALE_AXIS
        || !origin.is_finite()
        || !size.is_finite()
        || origin < 0.0
        || size <= 0.0
    {
        return None;
    }
    let max_coord = (origin + size - 1.0).max(origin);
    (0..destination)
        .map(|position| {
            let unit = (u32_to_f32(position) + 0.5) / u32_to_f32(destination);
            let coord = origin + unit * size - 0.5;
            if !coord.is_finite() {
                return None;
            }
            let coord = coord.clamp(origin, max_coord);
            let first = floor_to_u32(coord);
            let fraction = coord - u32_to_f32(first);
            let low = u32_to_f32(first).clamp(origin, max_coord) as u32;
            let high = if fraction == 0.0 {
                low
            } else {
                u32_to_f32(first.saturating_add(1)).clamp(origin, max_coord) as u32
            };
            Some(AxisSample {
                low,
                high,
                fraction,
            })
        })
        .collect()
}

#[inline]
fn rgba_color(p: [u8; 4]) -> Color {
    Color::rgba(p[0], p[1], p[2], p[3])
}

#[allow(clippy::float_cmp)] // identical to reference integer-coordinate fast path
#[inline]
fn sample_planar_axes(
    frame: &render_js::video::decoder::PlanarVideoFrame,
    x: AxisSample,
    y: AxisSample,
) -> Option<Color> {
    if x.fraction == 0.0 && y.fraction == 0.0 {
        return frame.rgba_at(x.low, y.low).map(rgba_color);
    }
    // Integer-factor video downscaling often lands at the exact center of
    // an even-aligned chroma cell. The four source RGB channels are opaque;
    // equal quarter weights and alpha 255 are exactly representable in f32,
    // so half-up integer averaging produces the reference pixel. Do not
    // approximate fractions, crop-clamped neighbors or other chroma cells.
    if x.fraction == 0.5
        && y.fraction == 0.5
        && x.high == x.low.saturating_add(1)
        && y.high == y.low.saturating_add(1)
        && let Some(pixel) = frame.rgba_cell_midpoint(x.low, y.low)
    {
        return Some(rgba_color(pixel));
    }
    let [top_left, top_right, bottom_left, bottom_right] = frame
        .rgba_quad(x.low, x.high, y.low, y.high)?
        .map(|p| premultiplied(rgba_color(p)));
    Some(unpremultiplied(PremultipliedColor::mix(
        top_left,
        top_right,
        bottom_left,
        bottom_right,
        x.fraction,
        y.fraction,
    )))
}

fn scaled_planar_surface(
    image: &Arc<DecodedImage>,
    source: PhysicalRect,
    width: u32,
    height: u32,
) -> Option<Arc<Surface>> {
    let frame = image.planar_video()?;
    let pixels = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?;
    if pixels == 0
        || pixels > MAX_PLANAR_SCALE_PIXELS
        || source.origin.x < 0.0
        || source.origin.y < 0.0
        || source.right() > u32_to_f32(image.width())
        || source.bottom() > u32_to_f32(image.height())
    {
        return None;
    }
    let key = ScaledImageKey {
        image: Arc::as_ptr(image) as usize,
        source: (
            source.origin.x.to_bits(),
            source.origin.y.to_bits(),
            source.size.width.to_bits(),
            source.size.height.to_bits(),
        ),
        width,
        height,
    };
    let cache = PLANAR_SCALE_CACHE.get_or_init(|| Mutex::new(PlanarScaleCache::default()));
    if let Some(entry) = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entries
        .get(&key)
    {
        return Some(Arc::clone(&entry.surface));
    }
    let started = std::env::var_os("RENDER_VIDEO_PROFILE")
        .is_some()
        .then(std::time::Instant::now);
    let xs = planar_axis(source.origin.x, source.size.width, width)?;
    let ys = planar_axis(source.origin.y, source.size.height, height)?;
    let mut surface = Surface::new(width, height, Color::TRANSPARENT);
    for (row, &y) in surface.pixels.chunks_exact_mut(width as usize).zip(&ys) {
        for (pixel, &x) in row.iter_mut().zip(&xs) {
            if let Some(color) = sample_planar_axes(frame, x, y) {
                *pixel = color;
            }
        }
    }
    if let Some(started) = started {
        eprintln!(
            "render-video-profile scale mode=planar width={width} height={height} sample_us={}",
            started.elapsed().as_micros()
        );
    }
    let surface = Arc::new(surface);
    let mut cache = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Another paint worker may have independently computed the same surface;
    // keep the first entry so the byte accounting is not charged twice.
    if let Some(entry) = cache.entries.get(&key) {
        return Some(Arc::clone(&entry.surface));
    }
    while cache.entries.len() >= MAX_PLANAR_SCALE_ENTRIES
        || cache.pixels.saturating_add(pixels) > MAX_PLANAR_SCALE_PIXELS
    {
        if cache.order.is_empty() {
            break;
        }
        let Some(old) = cache.order.pop_front() else {
            break;
        };
        if let Some(entry) = cache.entries.remove(&old) {
            cache.pixels = cache.pixels.saturating_sub(entry.pixels);
        }
    }
    cache.order.push_back(key);
    cache.pixels = cache.pixels.saturating_add(pixels);
    cache.entries.insert(
        key,
        PlanarScaleEntry {
            _image: Arc::downgrade(image),
            surface: Arc::clone(&surface),
            pixels,
        },
    );
    Some(surface)
}

fn log_video_scale(
    started: Option<std::time::Instant>,
    image: &DecodedImage,
    width: u32,
    height: u32,
) {
    if let Some(started) = started {
        let mode = if image.planar_video().is_some() {
            "planar-fallback"
        } else {
            "packed"
        };
        eprintln!(
            "render-video-profile scale mode={mode} width={width} height={height} sample_us={}",
            started.elapsed().as_micros()
        );
    }
}

fn scaled_image_surface(
    image: &Arc<DecodedImage>,
    source: PhysicalRect,
    width: u32,
    height: u32,
) -> Option<Arc<Surface>> {
    if width == 0
        || height == 0
        || !source.origin.x.is_finite()
        || !source.origin.y.is_finite()
        || !source.size.width.is_finite()
        || !source.size.height.is_finite()
        || source.size.width <= 0.0
        || source.size.height <= 0.0
    {
        return None;
    }
    let pixels = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?;
    if pixels == 0 || pixels > MAX_SCALED_IMAGE_SURFACE_PIXELS {
        return None;
    }
    if image.planar_video().is_some()
        && let Some(surface) = scaled_planar_surface(image, source, width, height)
    {
        return Some(surface);
    }
    let image_pixels = usize::try_from(image.width())
        .ok()?
        .checked_mul(usize::try_from(image.height()).ok()?)?;
    // Preserve the existing conservative admission and budget accounting
    // for live source pixels plus the scaled surface. The cache does not
    // own the original allocation, including after navigation or tab close.
    if image_pixels > MAX_SCALED_IMAGE_SURFACE_PIXELS {
        return None;
    }
    let retained_pixels = pixels.saturating_add(image_pixels);
    let key = ScaledImageKey {
        image: Arc::as_ptr(image) as usize,
        source: (
            source.origin.x.to_bits(),
            source.origin.y.to_bits(),
            source.size.width.to_bits(),
            source.size.height.to_bits(),
        ),
        width,
        height,
    };
    let cache = SCALED_IMAGE_CACHE.get_or_init(|| Mutex::new(ScaledImageCache::default()));
    if let Some(entry) = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entries
        .get(&key)
    {
        return Some(Arc::clone(&entry.surface));
    }
    let started = (image.is_video_frame() && std::env::var_os("RENDER_VIDEO_PROFILE").is_some())
        .then(std::time::Instant::now);
    let mut surface = Surface::new(width, height, Color::TRANSPARENT);
    for y in 0..height {
        for x in 0..width {
            let unit_x = (u32_to_f32(x) + 0.5) / u32_to_f32(width);
            let unit_y = (u32_to_f32(y) + 0.5) / u32_to_f32(height);
            let source_x = source.origin.x + unit_x * source.size.width - 0.5;
            let source_y = source.origin.y + unit_y * source.size.height - 0.5;
            if let Some(color) = sample_image_bilinear(image.as_ref(), source_x, source_y, source)
                && let Some(index) = surface.index(x, y)
            {
                surface.pixels[index] = color;
            }
        }
    }
    log_video_scale(started, image, width, height);
    let surface = Arc::new(surface);
    let mut cache = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Another raster may have inserted this exact immutable derivative
    // during our unlocked sampling. Reuse it without duplicating FIFO keys
    // or pixel accounting.
    if let Some(entry) = cache.entries.get(&key) {
        return Some(Arc::clone(&entry.surface));
    }
    cache.prune_unused();
    while cache.entries.len() >= MAX_SCALED_IMAGE_ENTRIES
        || cache.pixels.saturating_add(retained_pixels) > MAX_SCALED_IMAGE_PIXELS
    {
        let Some(evicted) = cache.order.pop_front() else {
            break;
        };
        if let Some(entry) = cache.entries.remove(&evicted) {
            cache.pixels = cache.pixels.saturating_sub(entry.pixels);
        }
    }
    cache.order.push_back(key);
    cache.pixels = cache.pixels.saturating_add(retained_pixels);
    cache.entries.insert(
        key,
        ScaledImageEntry {
            image: Arc::downgrade(image),
            surface: Arc::clone(&surface),
            pixels: retained_pixels,
        },
    );
    Some(surface)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Surface {
    width: u32,
    height: u32,
    pixels: Vec<Color>,
}

impl Surface {
    /// Allocates a surface initialized to `color`.
    ///
    /// # Panics
    ///
    /// Panics when the dimensions exceed the process's addressable memory.
    #[must_use]
    pub fn new(width: u32, height: u32, color: Color) -> Self {
        let len = usize::try_from(width)
            .ok()
            .and_then(|width| {
                usize::try_from(height)
                    .ok()
                    .and_then(|height| width.checked_mul(height))
            })
            .expect("surface dimensions exceed addressable memory");
        Self {
            width,
            height,
            // Transparent offscreen layers are often larger than their
            // painted content. Allocating zeroed storage lets the allocator
            // supply untouched zero pages instead of eagerly writing RGBA
            // to every viewport pixel. Other colors (including alpha-zero
            // colors with nonzero RGB) keep their exact byte representation.
            pixels: if color == Color::TRANSPARENT {
                bytemuck::allocation::zeroed_vec(len)
            } else {
                vec![color; len]
            },
        }
    }

    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    #[must_use]
    pub fn pixels(&self) -> &[Color] {
        &self.pixels
    }

    pub(crate) fn pixels_mut(&mut self) -> &mut [Color] {
        &mut self.pixels
    }

    /// The tight bounding box of non-transparent pixels as
    /// `(x, y, width, height)`, or `None` when the surface is fully
    /// transparent.
    ///
    /// An offscreen stacking-context layer starts transparent and usually
    /// contains one small element. Compositing it only over this box keeps a
    /// 1280x720 warp from sampling 900k transparent pixels to move a tooltip.
    #[must_use]
    fn content_bounds(&self) -> Option<(u32, u32, u32, u32)> {
        self.content_bounds_in(None)
    }

    /// Remove transparent margins from an already painted, pixel-aligned
    /// source. Derive the extent from pixels so glyph overhangs and shadows
    /// survive even when they extend beyond display-item bounds.
    pub(super) fn trim_transparent_edges(&mut self) -> PhysicalPoint {
        // Opposite nontransparent corners already prove the tight bounds
        // span the complete surface. Avoid even the edge scan for opaque
        // document backgrounds and dense image bands.
        if self.pixels.first().is_some_and(|pixel| pixel.alpha != 0)
            && self.pixels.last().is_some_and(|pixel| pixel.alpha != 0)
        {
            return PhysicalPoint::default();
        }
        let Some((x, y, width, height)) = self.content_bounds() else {
            *self = Self::new(0, 0, Color::TRANSPARENT);
            return PhysicalPoint::default();
        };
        if (width, height) == (self.width, self.height) {
            return PhysicalPoint::default();
        }
        // Move rows upwards in place. No unread row can overlap an earlier
        // destination, and copy_within handles overlap within a row.
        for row in 0..height as usize {
            let start = (y as usize + row) * self.width as usize + x as usize;
            let dest = row * width as usize;
            if start != dest {
                self.pixels.copy_within(start..start + width as usize, dest);
            }
        }
        self.pixels.truncate(width as usize * height as usize);
        self.pixels.shrink_to_fit();
        self.width = width;
        self.height = height;
        PhysicalPoint {
            x: u32_to_f32(x),
            y: u32_to_f32(y),
        }
    }

    /// Tight non-transparent bounds inside `area` (or the whole surface when
    /// `None`).
    ///
    /// A stacking context's offscreen surface is viewport-sized, but its
    /// painted content is normally a small element. Scanning only the bounds
    /// the display list already declared keeps that bookkeeping proportional
    /// to content instead of to the viewport: a page with hundreds of small
    /// opacity/transform layers otherwise scans billions of transparent
    /// pixels.
    #[must_use]
    fn content_bounds_in(&self, area: Option<PhysicalRect>) -> Option<(u32, u32, u32, u32)> {
        let width = usize::try_from(self.width).ok()?;
        if width == 0 || self.pixels.len() < width {
            return None;
        }
        let (start_x, start_y, end_x, end_y) = match area {
            Some(area) => {
                let x = area.origin.x.floor().max(0.0) as u32;
                let y = area.origin.y.floor().max(0.0) as u32;
                (
                    x.min(self.width),
                    y.min(self.height),
                    ceil_to_u32(area.right()).min(self.width),
                    ceil_to_u32(area.bottom()).min(self.height),
                )
            }
            None => (0, 0, self.width, self.height),
        };
        if start_x >= end_x || start_y >= end_y {
            return None;
        }
        let x0 = usize::try_from(start_x).ok()?;
        let x1 = usize::try_from(end_x).ok()?;
        let y0 = usize::try_from(start_y).ok()?;
        let y1 = usize::try_from(end_y).ok()?;
        let row = |y: usize| &self.pixels[y * width + x0..y * width + x1];

        // Locate the first and last nonempty rows exactly. Interior rows
        // cannot extend the vertical bounds, so only inspect their portions
        // outside the already observed horizontal extrema.
        let (top, mut left) = (y0..y1).find_map(|y| first_alpha(row(y)).map(|x| (y, x)))?;
        let (bottom, mut right) = (top..y1)
            .rev()
            .find_map(|y| last_alpha(row(y)).map(|x| (y, x)))?;
        right = right.max(last_alpha(row(top)).expect("top row contains alpha"));
        left = left.min(first_alpha(row(bottom)).expect("bottom row contains alpha"));
        for y in top + 1..bottom {
            if left == 0 && right + 1 == x1 - x0 {
                break;
            }
            let pixels = row(y);
            if let Some(x) = first_alpha(&pixels[..left]) {
                left = x;
            }
            if let Some(x) = last_alpha(&pixels[right + 1..]) {
                right += x + 1;
            }
        }
        Some((
            u32::try_from(x0 + left).ok()?,
            u32::try_from(top).ok()?,
            u32::try_from(right - left + 1).ok()?,
            u32::try_from(bottom - top + 1).ok()?,
        ))
    }

    /// Clears one rectangle to transparent. Used when a stacked surface is
    /// returned to the layer pool: only the pixels that were painted need to
    /// be reset, so reuse does not rewrite the whole viewport.
    fn clear_rect(&mut self, rect: PhysicalRect) {
        let x0 = rect.origin.x.floor().max(0.0) as u32;
        let y0 = rect.origin.y.floor().max(0.0) as u32;
        let x1 = ceil_to_u32(rect.right()).min(self.width);
        let y1 = ceil_to_u32(rect.bottom()).min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let width = usize::try_from(self.width).unwrap_or(0);
        let x0 = usize::try_from(x0).unwrap_or(0);
        let x1 = usize::try_from(x1).unwrap_or(0);
        for row in usize::try_from(y0).unwrap_or(0)..usize::try_from(y1).unwrap_or(0) {
            let start = row.saturating_mul(width).saturating_add(x0);
            let end = row.saturating_mul(width).saturating_add(x1);
            if let Some(pixels) = self.pixels.get_mut(start..end) {
                pixels.fill(Color::TRANSPARENT);
            }
        }
    }

    #[must_use]
    pub fn pixel(&self, x: u32, y: u32) -> Option<Color> {
        self.index(x, y)
            .and_then(|index| self.pixels.get(index))
            .copied()
    }

    fn index(&self, x: u32, y: u32) -> Option<usize> {
        if x >= self.width || y >= self.height {
            return None;
        }
        usize::try_from(y)
            .ok()?
            .checked_mul(usize::try_from(self.width).ok()?)?
            .checked_add(usize::try_from(x).ok()?)
    }
}

// Fixed-size reductions let the compiler inspect transparent runs in
// parallel, without assuming that transparent RGB channels are zero.
#[inline]
fn alpha_block_nonempty(block: &[Color; 16]) -> bool {
    block.iter().fold(0, |alpha, pixel| alpha | pixel.alpha) != 0
}

fn first_alpha(pixels: &[Color]) -> Option<usize> {
    let (blocks, tail) = pixels.as_chunks::<16>();
    if let Some(block) = blocks.iter().position(alpha_block_nonempty) {
        return blocks[block]
            .iter()
            .position(|pixel| pixel.alpha != 0)
            .map(|x| block * 16 + x);
    }
    tail.iter()
        .position(|pixel| pixel.alpha != 0)
        .map(|x| blocks.len() * 16 + x)
}

fn last_alpha(pixels: &[Color]) -> Option<usize> {
    let (blocks, tail) = pixels.as_chunks::<16>();
    if let Some(x) = tail.iter().rposition(|pixel| pixel.alpha != 0) {
        return Some(blocks.len() * 16 + x);
    }
    let block = blocks.iter().rposition(alpha_block_nonempty)?;
    blocks[block]
        .iter()
        .rposition(|pixel| pixel.alpha != 0)
        .map(|x| block * 16 + x)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlyphMask {
    pub width: u32,
    pub height: u32,
    pub left: i32,
    pub top: i32,
    pub coverage: Vec<u8>,
}

pub trait GlyphMaskProvider: Sync {
    fn mask(&self, font: FontInstanceId, glyph: GlyphId, font_size: f32) -> Option<GlyphMask>;

    /// Identity and revision of immutable mask data for retained damage.
    /// Providers that cannot guarantee identical masks for an unchanged
    /// (font, glyph, size) key must leave this unset.
    fn retained_mask_epoch(&self) -> Option<(u64, u64)> {
        None
    }

    /// Returns a shareable glyph mask for raster hot paths.
    ///
    /// Providers that do not maintain their own shared cache retain the
    /// original [`Self::mask`] behavior. Backends with a glyph cache can
    /// override this method to avoid cloning the coverage buffer for every
    /// painted glyph.
    fn shared_mask(
        &self,
        font: FontInstanceId,
        glyph: GlyphId,
        font_size: f32,
    ) -> Option<Arc<GlyphMask>> {
        self.mask(font, glyph, font_size).map(Arc::new)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoGlyphMasks;

impl GlyphMaskProvider for NoGlyphMasks {
    fn mask(&self, _font: FontInstanceId, _glyph: GlyphId, _font_size: f32) -> Option<GlyphMask> {
        None
    }
}

/// A small fixed header often occupies only a strip of an otherwise
/// viewport-sized retained source. Before allocating the source, prove an
/// upper bound on every pixel the supported display commands can touch.
/// Keep the original (0, 0) device grid, including negative/fractional
/// positions; cropping only the transparent right/bottom cannot rebase paint
/// calculations. Unsupported geometry uses the original full-size path.
struct FixedGlyphSnapshot<'a> {
    provider: &'a dyn GlyphMaskProvider,
    masks: HashMap<(FontInstanceId, GlyphId, u32), Option<Arc<GlyphMask>>>,
}

impl GlyphMaskProvider for FixedGlyphSnapshot<'_> {
    fn mask(&self, font: FontInstanceId, glyph: GlyphId, font_size: f32) -> Option<GlyphMask> {
        self.shared_mask(font, glyph, font_size)
            .map(|mask| mask.as_ref().clone())
    }

    fn shared_mask(
        &self,
        font: FontInstanceId,
        glyph: GlyphId,
        font_size: f32,
    ) -> Option<Arc<GlyphMask>> {
        self.masks
            .get(&(font, glyph, font_size.to_bits()))
            .map_or_else(
                || self.provider.shared_mask(font, glyph, font_size),
                Clone::clone,
            )
    }
}

/// The bounds use actual glyph masks (not the CSS line box or nominal
/// advance), including ink overhang and negative bearings. The cache holds
/// bounded Arc references only for this raster, and is discarded immediately.
#[cfg(test)]
fn fixed_crop_extent<'a>(
    items: &[DisplayItem],
    viewport: PhysicalSize,
    glyphs: &'a dyn GlyphMaskProvider,
) -> Option<(PhysicalSize, FixedGlyphSnapshot<'a>)> {
    fixed_crop_extent_with_control(items, viewport, glyphs, None)
}

fn fixed_crop_geometry(
    items: &[DisplayItem],
    max_width: u32,
    max_height: u32,
    control: Option<&dyn RasterControl>,
) -> Option<(u32, u32)> {
    const MAX_GLYPHS: usize = 256;
    let mut width = 1_u32;
    let mut height = 1_u32;
    let mut glyph_count = 0_usize;
    // Reject all commands that can expand/move ink outside simple geometry
    // (shadows, filters, moving transforms, sticky scopes, etc.) before
    // looking up a mask. Clips only remove coverage, and a nested identity
    // context at full opacity is an offset-only frame in RasterState.
    for item in items {
        if control.is_some_and(RasterControl::is_cancelled) {
            return None;
        }
        if item.coordinate_space != PaintCoordinateSpace::Viewport {
            return None;
        }
        let rect = match &item.command {
            DisplayCommand::SolidRect { rect, color } if color.alpha != 0 => *rect,
            DisplayCommand::Border(border) => border.rect,
            DisplayCommand::SolidRect { .. }
            | DisplayCommand::PushClip(_)
            | DisplayCommand::PopClip
            | DisplayCommand::PopStackingContext => continue,
            DisplayCommand::PushStackingContext(context)
                if context.transform.is_identity()
                    && context.opacity.to_bits() == 1.0_f32.to_bits()
                    && context.filter.is_none()
                    && context.mask.is_none() =>
            {
                continue;
            }
            DisplayCommand::GlyphRun(run) => {
                glyph_count = glyph_count.checked_add(run.glyphs.len())?;
                if glyph_count > MAX_GLYPHS || !run.font_size.is_finite() {
                    return None;
                }
                continue;
            }
            _ => return None,
        };
        if !rect.right().is_finite() || !rect.bottom().is_finite() {
            return None;
        }
        width = width.max(ceil_to_u32(rect.right()).min(max_width));
        height = height.max(ceil_to_u32(rect.bottom()).min(max_height));
    }
    Some((width, height))
}

fn fixed_crop_extent_with_control<'a>(
    items: &[DisplayItem],
    viewport: PhysicalSize,
    glyphs: &'a dyn GlyphMaskProvider,
    control: Option<&dyn RasterControl>,
) -> Option<(PhysicalSize, FixedGlyphSnapshot<'a>)> {
    const MAX_MASK_BYTES: usize = 512 * 1024;
    let max_width = ceil_to_u32(viewport.width);
    let max_height = ceil_to_u32(viewport.height);
    let (mut width, mut height) = fixed_crop_geometry(items, max_width, max_height, control)?;
    let full_pixels = u64::from(max_width) * u64::from(max_height);
    // A near-full-screen overlay is not worth a preflight.
    let useful = |w, h| u64::from(w) * u64::from(h) <= full_pixels / 2;
    if !useful(width, height) {
        return None;
    }
    let mut masks = HashMap::new();
    let mut mask_bytes = 0_usize;
    for item in items {
        if control.is_some_and(RasterControl::is_cancelled) {
            return None;
        }
        let DisplayCommand::GlyphRun(run) = &item.command else {
            continue;
        };
        for glyph in &run.glyphs {
            if control.is_some_and(RasterControl::is_cancelled) {
                return None;
            }
            if !glyph.position.x.is_finite() || !glyph.position.y.is_finite() {
                return None;
            }
            let key = (run.font, glyph.glyph, run.font_size.to_bits());
            let mask = match masks.entry(key) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let mask = glyphs.shared_mask(run.font, glyph.glyph, run.font_size);
                    if let Some(mask) = &mask {
                        mask_bytes = mask_bytes.checked_add(mask.coverage.len())?;
                        if mask_bytes > MAX_MASK_BYTES {
                            return None;
                        }
                    }
                    entry.insert(mask)
                }
            };
            let Some(mask) = mask else { continue };
            // These are exactly the device-pixel base coordinates used by
            // paint_glyph. An overflowing base does not paint there.
            if let Some((x, y)) = rounded_i32(glyph.position.x)
                .checked_add(mask.left)
                .zip(rounded_i32(glyph.position.y).checked_sub(mask.top))
            {
                let right = (i64::from(x) + i64::from(mask.width)).clamp(0, i64::from(max_width));
                let bottom =
                    (i64::from(y) + i64::from(mask.height)).clamp(0, i64::from(max_height));
                width = width.max(u32::try_from(right).ok()?);
                height = height.max(u32::try_from(bottom).ok()?);
            }
        }
    }
    if !useful(width, height) {
        return None;
    }
    Some((
        PhysicalSize {
            width: u32_to_f32(width),
            height: u32_to_f32(height),
        },
        FixedGlyphSnapshot {
            provider: glyphs,
            masks,
        },
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RasterDiagnosticCode {
    UnsupportedCommand,
    UnsupportedBorderStyle,
    MissingGlyph,
    UnbalancedState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RasterDiagnostic {
    pub item: DisplayItemId,
    pub code: RasterDiagnosticCode,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CpuRasterOutput {
    pub surface: Surface,
    pub diagnostics: Vec<RasterDiagnostic>,
}

/// Cooperative cancellation hook for raster work.
///
/// Render schedulers may implement this with a page epoch or work-queue
/// cancellation token. The rasterizer never assumes a particular threading
/// model, which keeps this boundary usable by future renderers as well.
pub trait RasterControl: Sync {
    #[must_use]
    fn is_cancelled(&self) -> bool;

    /// A scheduler with an independent compositor may admit one bounded
    /// helper for a large independent row paint. General raster jobs and probes
    /// remain serial to avoid nested oversubscription.
    #[must_use]
    fn allow_parallel_rows(&self) -> bool {
        false
    }
}

/// The default control used by the legacy, infallible raster APIs.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoRasterCancellation;

impl RasterControl for NoRasterCancellation {
    fn is_cancelled(&self) -> bool {
        false
    }
}

/// Returned when a caller cancels a cooperative raster request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RasterCancelled;

impl fmt::Display for RasterCancelled {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("raster request was cancelled")
    }
}

impl Error for RasterCancelled {}

/// Input to the scene-based raster path.
///
/// It uses references rather than owning page state, so callers can submit
/// immutable snapshots without cloning images, glyph providers, or retained
/// surfaces.
#[derive(Clone, Copy)]
pub struct RasterRequest<'a> {
    scene: &'a PaintScene,
    background: Color,
    glyphs: &'a dyn GlyphMaskProvider,
    viewport_origin: PhysicalPoint,
    images: Option<&'a ImageResources>,
    retained: Option<&'a RetainedFrame>,
    damage: Option<&'a PaintDamage>,
}

impl<'a> RasterRequest<'a> {
    #[must_use]
    pub fn new(
        scene: &'a PaintScene,
        background: Color,
        glyphs: &'a dyn GlyphMaskProvider,
    ) -> Self {
        Self {
            scene,
            background,
            glyphs,
            viewport_origin: PhysicalPoint::default(),
            images: None,
            retained: None,
            damage: None,
        }
    }

    #[must_use]
    pub fn with_viewport_origin(mut self, viewport_origin: PhysicalPoint) -> Self {
        self.viewport_origin = viewport_origin;
        self
    }

    #[must_use]
    pub fn with_images(mut self, images: &'a ImageResources) -> Self {
        self.images = Some(images);
        self
    }

    /// Requests a partial update against `retained` when the scene proves it
    /// is safe. Invalid or conservative damage automatically uses a complete
    /// raster, so callers never need a separate correctness fallback.
    #[must_use]
    pub fn with_retained_damage(
        mut self,
        retained: &'a RetainedFrame,
        damage: &'a PaintDamage,
    ) -> Self {
        self.retained = Some(retained);
        self.damage = Some(damage);
        self
    }

    #[must_use]
    pub fn scene(&self) -> &PaintScene {
        self.scene
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CpuRasterizer;

/// `RENDER_RASTER_PROFILE=1` diagnostic: accumulated time per display command.
/// A command's cost often belongs to a different command than the one that
/// looks expensive (`PopStackingContext` performs the offscreen composite), so
/// this reports the wall time `process_item` spent for each item kind.
#[derive(Default)]
struct RasterProfile {
    entries: std::collections::BTreeMap<&'static str, (u64, std::time::Duration)>,
}

/// Aggregate cost inside `warp_top_layer`, printed with `RENDER_RASTER_PROFILE`.
#[derive(Default)]
struct PopProfile {
    layers: u64,
    full_scans: u64,
    tentative_scans: u64,
    bounds_pixels: u64,
    claimed_pixels: u64,
    full_claimed_layers: u64,
    effects: std::time::Duration,
    bounds: std::time::Duration,
    composite: std::time::Duration,
    clear: std::time::Duration,
}

impl PopProfile {
    fn print(&self) {
        eprintln!(
            "render-raster pop layers={} full_scans={} tentative_scans={} claimed_mpix={:.2} bounds_mpix={:.2} full_claimed_layers={} effects={:?} bounds={:?} composite={:?} clear={:?}",
            self.layers,
            self.full_scans,
            self.tentative_scans,
            self.claimed_pixels as f64 / 1_000_000.0,
            self.bounds_pixels as f64 / 1_000_000.0,
            self.full_claimed_layers,
            self.effects,
            self.bounds,
            self.composite,
            self.clear,
        );
    }
}

impl RasterProfile {
    fn record(&mut self, label: &'static str, elapsed: std::time::Duration) {
        let entry = self.entries.entry(label).or_default();
        entry.0 = entry.0.saturating_add(1);
        entry.1 += elapsed;
    }

    fn print(&self) {
        let mut rows = self
            .entries
            .iter()
            .map(|(label, (count, elapsed))| (*label, *count, *elapsed))
            .collect::<Vec<_>>();
        rows.sort_by_key(|(_, _, elapsed)| std::cmp::Reverse(*elapsed));
        let total: std::time::Duration = rows.iter().map(|(_, _, elapsed)| *elapsed).sum();
        eprintln!(
            "render-raster profile total={total:?} commands={}",
            rows.len()
        );
        for (label, count, elapsed) in rows.iter().take(24) {
            let mean = elapsed
                .checked_div(u32::try_from(*count).unwrap_or(1))
                .unwrap_or_default();
            eprintln!("render-raster {label:<28} count={count:<6} total={elapsed:?} mean={mean:?}");
        }
    }
}

fn raster_profile_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("RENDER_RASTER_PROFILE").is_some())
}

fn command_label(command: &DisplayCommand) -> &'static str {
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
        DisplayCommand::PushStackingContext(_) => "push-stacking-context",
        DisplayCommand::PopStackingContext => "pop-stacking-context",
        DisplayCommand::PushSticky(_) => "push-sticky",
        DisplayCommand::PopSticky => "pop-sticky",
    }
}

impl CpuRasterizer {
    #[must_use]
    pub fn rasterize(
        &self,
        list: &DisplayList,
        background: Color,
        glyphs: &dyn GlyphMaskProvider,
    ) -> CpuRasterOutput {
        self.rasterize_viewport(list, background, glyphs, PhysicalPoint::default())
    }

    /// Full raster with the same cooperative cancellation used by retained
    /// requests. No scene clone is needed for an ordinary display list.
    ///
    /// # Errors
    /// Returns cancellation when the host supersedes this work.
    pub fn rasterize_viewport_cancellable(
        &self,
        list: &DisplayList,
        background: Color,
        glyphs: &dyn GlyphMaskProvider,
        origin: PhysicalPoint,
        images: Option<&ImageResources>,
        control: &dyn RasterControl,
    ) -> Result<CpuRasterOutput, RasterCancelled> {
        Self::rasterize_list_cancellable(list, background, glyphs, origin, images, control)
    }

    /// Rasterize a viewport-sized window whose origin is expressed in
    /// document coordinates. Document-space items are translated by the
    /// inverse origin and clipped to the unchanged surface; viewport-space
    /// items are left in place.
    #[must_use]
    pub fn rasterize_viewport(
        &self,
        list: &DisplayList,
        background: Color,
        glyphs: &dyn GlyphMaskProvider,
        viewport_origin: PhysicalPoint,
    ) -> CpuRasterOutput {
        self.rasterize_viewport_with_images(list, background, glyphs, viewport_origin, None)
    }

    #[must_use]
    pub fn rasterize_viewport_with_images(
        &self,
        list: &DisplayList,
        background: Color,
        glyphs: &dyn GlyphMaskProvider,
        viewport_origin: PhysicalPoint,
        images: Option<&ImageResources>,
    ) -> CpuRasterOutput {
        Self::rasterize_list(list, background, glyphs, viewport_origin, images)
    }

    /// Rasterizes one slice of display items into a viewport-sized surface.
    ///
    /// This is the compositor's per-band entry point: the caller has already
    /// chosen a band rectangle and the items that intersect it, and the
    /// rasterizer translates document-space items by `viewport_origin` exactly
    /// as the full-list path does.
    #[must_use]
    pub fn rasterize_item_slice(
        &self,
        items: &[DisplayItem],
        viewport: PhysicalSize,
        background: Color,
        glyphs: &dyn GlyphMaskProvider,
        viewport_origin: PhysicalPoint,
        images: Option<&ImageResources>,
    ) -> CpuRasterOutput {
        self.rasterize_item_slice_with_clips(
            items,
            viewport,
            background,
            glyphs,
            viewport_origin,
            images,
            &[],
        )
    }

    /// Rasterizes an identity viewport source onto a conservatively bounded
    /// device grid. The caller still trims the result from actual pixels, and
    /// uses the complete source when the command set cannot prove the bound.
    pub(super) fn rasterize_fixed_identity_slice(
        self,
        items: &[DisplayItem],
        viewport: PhysicalSize,
        glyphs: &dyn GlyphMaskProvider,
        images: Option<&ImageResources>,
    ) -> CpuRasterOutput {
        self.rasterize_fixed_identity_slice_controlled(items, viewport, glyphs, images, None)
            .expect("an uncontrolled raster cannot be cancelled")
    }

    pub(super) fn rasterize_fixed_identity_slice_controlled(
        self,
        items: &[DisplayItem],
        viewport: PhysicalSize,
        glyphs: &dyn GlyphMaskProvider,
        images: Option<&ImageResources>,
        control: Option<&dyn RasterControl>,
    ) -> Result<CpuRasterOutput, RasterCancelled> {
        if control.is_some_and(RasterControl::is_cancelled) {
            return Err(RasterCancelled);
        }
        if let Some((extent, masks)) =
            fixed_crop_extent_with_control(items, viewport, glyphs, control)
        {
            if raster_profile_enabled() {
                eprintln!(
                    "render-raster fixed_source full_px={} cropped_px={}",
                    u64::from(ceil_to_u32(viewport.width))
                        * u64::from(ceil_to_u32(viewport.height)),
                    u64::from(ceil_to_u32(extent.width)) * u64::from(ceil_to_u32(extent.height)),
                );
            }
            self.rasterize_item_slice_controlled(
                items,
                extent,
                Color::TRANSPARENT,
                &masks,
                PhysicalPoint::default(),
                images,
                &[],
                control,
            )
        } else {
            self.rasterize_item_slice_controlled(
                items,
                viewport,
                Color::TRANSPARENT,
                glyphs,
                PhysicalPoint::default(),
                images,
                &[],
                control,
            )
        }
    }

    /// Rasterizes a display-list slice whose owning clip commands were opened
    /// before the slice starts.
    ///
    /// The retained compositor splits a root segment when a coordinate-space
    /// change occurs inside a clip. The document side then needs the open clip
    /// replayed so its bands keep the same clip the complete raster applies.
    #[allow(
        clippy::too_many_arguments,
        reason = "the slice rasterizer carries the source range, viewport, glyph/image providers and inherited clip stack"
    )]
    pub fn rasterize_item_slice_with_clips(
        &self,
        items: &[DisplayItem],
        viewport: PhysicalSize,
        background: Color,
        glyphs: &dyn GlyphMaskProvider,
        viewport_origin: PhysicalPoint,
        images: Option<&ImageResources>,
        inherited_clips: &[(ClipShape, PaintCoordinateSpace)],
    ) -> CpuRasterOutput {
        let width = ceil_to_u32(viewport.width);
        let height = ceil_to_u32(viewport.height);
        let mut state = RasterState::new(width, height, background, viewport_origin, images);
        for (shape, space) in inherited_clips {
            let offset = state.item_offset(*space);
            state.push_clip(*shape, offset);
        }
        for (index, item) in items.iter().enumerate() {
            state.process_item(item, &items[index + 1..], glyphs, images);
        }
        state.finish()
    }

    /// Cooperatively rasterizes the entire slice or returns cancellation.
    /// A caller may cache only the complete successful output.
    #[allow(
        clippy::too_many_arguments,
        reason = "the controlled slice carries the same source and clip inputs plus cancellation"
    )]
    pub(super) fn rasterize_item_slice_controlled(
        self,
        items: &[DisplayItem],
        viewport: PhysicalSize,
        background: Color,
        glyphs: &dyn GlyphMaskProvider,
        viewport_origin: PhysicalPoint,
        images: Option<&ImageResources>,
        inherited_clips: &[(ClipShape, PaintCoordinateSpace)],
        control: Option<&dyn RasterControl>,
    ) -> Result<CpuRasterOutput, RasterCancelled> {
        let Some(control) = control else {
            return Ok(self.rasterize_item_slice_with_clips(
                items,
                viewport,
                background,
                glyphs,
                viewport_origin,
                images,
                inherited_clips,
            ));
        };
        if control.is_cancelled() {
            return Err(RasterCancelled);
        }
        let width = ceil_to_u32(viewport.width);
        let height = ceil_to_u32(viewport.height);
        let mut state = RasterState::new_with_control(
            width,
            height,
            background,
            viewport_origin,
            images,
            Some(control),
        );
        for (shape, space) in inherited_clips {
            if control.is_cancelled() {
                return Err(RasterCancelled);
            }
            let offset = state.item_offset(*space);
            state.push_clip(*shape, offset);
        }
        for (index, item) in items.iter().enumerate() {
            state.process_item(item, &items[index + 1..], glyphs, images);
            if state.was_cancelled() {
                return Err(RasterCancelled);
            }
        }
        state.finish_cancellable()
    }

    /// Rasterizes a display-list slice directly over an existing destination.
    ///
    /// The retained compositor normally caches a band on a transparent surface
    /// and composites it later. That rounds partially transparent pixels twice
    /// and can differ by one channel from painting the items in order over the
    /// real destination. When a band contains such pixels, the compositor calls
    /// this entry point instead: the items paint source-over on the destination
    /// exactly like the complete raster.
    #[allow(
        clippy::too_many_arguments,
        reason = "the direct band path carries the same slice, clips and providers as the cached band path"
    )]
    pub fn rasterize_item_slice_over(
        &self,
        destination: &mut Surface,
        items: &[DisplayItem],
        glyphs: &dyn GlyphMaskProvider,
        viewport_origin: PhysicalPoint,
        images: Option<&ImageResources>,
        inherited_clips: &[(ClipShape, PaintCoordinateSpace)],
        destination_clip: Option<(ClipShape, PaintCoordinateSpace)>,
        control: Option<&dyn RasterControl>,
    ) -> Vec<RasterDiagnostic> {
        let width = u32_to_f32(destination.width());
        let height = u32_to_f32(destination.height());
        let surface = std::mem::replace(destination, Surface::new(0, 0, Color::TRANSPARENT));
        let mut state = RasterState::from_surface(
            surface,
            viewport_origin,
            PhysicalRect::new(0.0, 0.0, width, height),
            images,
            control,
        );
        // The destination band is an outer restriction of the output surface;
        // every inherited clip was opened inside it, so it goes on the clip
        // stack first. Otherwise the slice's own `PopClip` would pop the band
        // instead of the inherited clip it belongs to.
        if let Some((shape, space)) = destination_clip {
            let offset = state.item_offset(space);
            state.push_clip(shape, offset);
        }
        for (shape, space) in inherited_clips {
            let offset = state.item_offset(*space);
            state.push_clip(*shape, offset);
        }
        for item in items {
            state.process_item(item, &[], glyphs, images);
            if state.was_cancelled() {
                break;
            }
        }
        let output = state.output();
        *destination = output.surface;
        output.diagnostics
    }

    /// Rasterizes an immutable paint scene with cooperative cancellation.
    ///
    /// The method chooses the retained damage path only when both scene and
    /// request metadata prove it can be replayed independently. All other
    /// cases use the legacy complete raster path and remain pixel-identical to
    /// [`Self::rasterize_viewport_with_images`].
    ///
    /// # Errors
    ///
    /// Returns [`RasterCancelled`] when `control` requests cancellation before
    /// the completed frame can be returned.
    pub fn rasterize_request(
        &self,
        request: RasterRequest<'_>,
        control: &dyn RasterControl,
    ) -> Result<CpuRasterOutput, RasterCancelled> {
        if control.is_cancelled() {
            return Err(RasterCancelled);
        }

        if let (Some(retained), Some(damage)) = (request.retained, request.damage)
            && Self::can_apply_damage(&request, retained, damage)
        {
            let result = Self::rasterize_damage(&request, retained, damage, control)?;
            if request
                .scene
                .glyph_epoch()
                .is_none_or(|epoch| request.glyphs.retained_mask_epoch() == Some(epoch))
            {
                return Ok(result);
            }
            // Don't publish a partial glyph frame if a concurrent font
            // table publication invalidated its retained proof.
        }

        Self::rasterize_list_cancellable(
            request.scene.display_list(),
            request.background,
            request.glyphs,
            request.viewport_origin,
            request.images,
            control,
        )
    }

    fn can_apply_damage(
        request: &RasterRequest<'_>,
        retained: &RetainedFrame,
        damage: &PaintDamage,
    ) -> bool {
        request.scene.is_tile_safe()
            && !damage.is_full_repaint()
            && retained.scene().is_tile_safe()
            && (!request.scene.needs_stable_replay() || retained.diagnostic_free())
            && request
                .scene
                .glyph_epoch()
                .is_none_or(|epoch| request.glyphs.retained_mask_epoch() == Some(epoch))
            && damage.matches_transition(retained.scene(), request.scene)
            && retained.is_compatible_with(
                request.scene,
                request.viewport_origin,
                request.background,
            )
    }

    fn rasterize_damage(
        request: &RasterRequest<'_>,
        retained: &RetainedFrame,
        damage: &PaintDamage,
        control: &dyn RasterControl,
    ) -> Result<CpuRasterOutput, RasterCancelled> {
        let Some(tiles) = request
            .scene
            .tiles_for_damage(damage, request.viewport_origin)
        else {
            return Self::rasterize_list_cancellable(
                request.scene.display_list(),
                request.background,
                request.glyphs,
                request.viewport_origin,
                request.images,
                control,
            );
        };
        if tiles.is_empty() {
            return Ok(CpuRasterOutput {
                surface: retained.surface().clone(),
                diagnostics: Vec::new(),
            });
        }
        // Merge only adjacent tiles. Unlike a single damage bounding box, no
        // distant clean region becomes part of the repaint. Integer clips
        // also replay fractional edge pixels with the full original coverage.
        let regions = if tiles.len() == 1 || damage.rects().len() == 1 {
            let viewport = PhysicalSize {
                width: retained.surface().width() as f32,
                height: retained.surface().height() as f32,
            };
            let bounds = damage
                .viewport_rects(
                    viewport,
                    request.viewport_origin,
                    request
                        .scene
                        .tile_coordinate_space()
                        .expect("tile-safe scene"),
                )
                .reduce(union_rect)
                .expect("nonempty tile has damage");
            let left = bounds.origin.x.floor();
            let top = bounds.origin.y.floor();
            vec![PhysicalRect::new(
                left,
                top,
                bounds.right().ceil() - left,
                bounds.bottom().ceil() - top,
            )]
        } else {
            contiguous_damage_regions(&tiles)
        };
        let mut state = RasterState::from_surface(
            retained.surface().clone(),
            request.viewport_origin,
            regions[0],
            request.images,
            Some(control),
        );
        for region in regions {
            if !clear_rect(
                state.current_surface(),
                region,
                request.background,
                Some(control),
            ) {
                return Err(RasterCancelled);
            }
            Self::replay_damage_region(&mut state, request, region, control)?;
        }
        state.finish_cancellable()
    }

    /// Replays one damage region in original paint order. Only the
    /// diagnostic-free stable scene proof permits skipping clipped subtrees.
    fn replay_damage_region(
        state: &mut RasterState<'_>,
        request: &RasterRequest<'_>,
        region: PhysicalRect,
        control: &dyn RasterControl,
    ) -> Result<(), RasterCancelled> {
        state.clips[0] = ClipRegion::rect(region);
        state.damage_clip = request.scene.needs_stable_replay().then_some(region);
        let mut skipped_clip_depth = 0_usize;
        let items = request.scene.display_list().items();
        for (index, item) in items.iter().enumerate() {
            if control.is_cancelled() || state.was_cancelled() {
                return Err(RasterCancelled);
            }
            if skipped_clip_depth != 0 {
                match item.command {
                    DisplayCommand::PushClip(_) => skipped_clip_depth += 1,
                    DisplayCommand::PopClip => skipped_clip_depth -= 1,
                    _ => {}
                }
                continue;
            }
            // Stable replay was admitted only for balanced, unchanged
            // finite clips, bounded direct paint, and immutable glyphs
            // from a previously diagnostic-free raster. A disjoint clip
            // subtree cannot contribute ink or a new missing-mask error.
            // Skip its entire sequence without introducing a new clip.
            if request.scene.needs_stable_replay()
                && let DisplayCommand::PushClip(shape) = item.command
                && let Some(clip) = state.current_clip()
                && intersection(
                    Some(clip.rect),
                    translate_rect(
                        clip_shape_bounds(shape),
                        state.item_offset(item.coordinate_space),
                    ),
                )
                .is_none()
            {
                skipped_clip_depth = 1;
                continue;
            }
            let bounds = translate_rect(item.bounds, state.item_offset(item.coordinate_space));
            // Clip commands maintain the real ordered stack even if
            // their rectangle misses this region. Glyph masks may
            // overhang the nominal run bounds, so replay them under the
            // damage clip rather than culling by advance/line geometry.
            let stable = request.scene.needs_stable_replay()
                && matches!(
                    item.command,
                    DisplayCommand::PushClip(_)
                        | DisplayCommand::PopClip
                        | DisplayCommand::GlyphRun(_)
                );
            if stable || intersection(Some(bounds), region).is_some() {
                state.process_item(item, &items[index + 1..], request.glyphs, request.images);
            }
        }
        Ok(())
    }

    fn rasterize_list(
        list: &DisplayList,
        background: Color,
        glyphs: &dyn GlyphMaskProvider,
        viewport_origin: PhysicalPoint,
        images: Option<&ImageResources>,
    ) -> CpuRasterOutput {
        prune_unused_scaled_images();
        let width = ceil_to_u32(list.viewport.width);
        let height = ceil_to_u32(list.viewport.height);
        let mut state = RasterState::new(width, height, background, viewport_origin, images);
        let mut profile = raster_profile_enabled().then(RasterProfile::default);
        let items = list.items();
        for (index, item) in items.iter().enumerate() {
            let started = profile.as_ref().map(|_| std::time::Instant::now());
            state.process_item(item, &items[index + 1..], glyphs, images);
            if let (Some(profile), Some(started)) = (profile.as_mut(), started) {
                profile.record(command_label(&item.command), started.elapsed());
            }
        }
        if let Some(profile) = &profile {
            profile.print();
        }
        state.finish()
    }

    fn rasterize_list_cancellable(
        list: &DisplayList,
        background: Color,
        glyphs: &dyn GlyphMaskProvider,
        viewport_origin: PhysicalPoint,
        images: Option<&ImageResources>,
        control: &dyn RasterControl,
    ) -> Result<CpuRasterOutput, RasterCancelled> {
        prune_unused_scaled_images();
        let width = ceil_to_u32(list.viewport.width);
        let height = ceil_to_u32(list.viewport.height);
        let mut state = RasterState::new_with_control(
            width,
            height,
            background,
            viewport_origin,
            images,
            Some(control),
        );
        let mut profile = raster_profile_enabled().then(RasterProfile::default);
        let items = list.items();
        for (index, item) in items.iter().enumerate() {
            if control.is_cancelled() || state.was_cancelled() {
                return Err(RasterCancelled);
            }
            let started = profile.as_ref().map(|_| std::time::Instant::now());
            state.process_item(item, &items[index + 1..], glyphs, images);
            if let (Some(profile), Some(started)) = (profile.as_mut(), started) {
                profile.record(command_label(&item.command), started.elapsed());
            }
        }
        if control.is_cancelled() || state.was_cancelled() {
            return Err(RasterCancelled);
        }
        if let Some(profile) = &profile {
            profile.print();
        }
        state.finish_cancellable()
    }
}

/// One open stacking context, tracked so a pop restores exactly what the
/// push established.
enum StackingFrame {
    /// Pure translation at full opacity: items paint through the accumulated
    /// offset and the pop only restores it. No offscreen surface exists.
    Offset { translation: PhysicalPoint },
    /// Offscreen surface that the pop warps back through `transform`, rebased
    /// around the push-time paint `offset`.
    Layer {
        transform: Transform2D,
        offset: PhysicalPoint,
        coordinate_space: PaintCoordinateSpace,
        opacity: f32,
        filter: Option<FilterEffect>,
        mask: Option<MaskLayer>,
        /// Union of the item bounds painted into this surface, in surface
        /// pixels. `None` when nothing has painted yet.
        painted: Option<PhysicalRect>,
    },
}

#[derive(Clone, Copy, Debug)]
struct ClipRegion {
    rect: PhysicalRect,
    shapes: [ClipShape; MAX_CLIP_SHAPES],
    normalized_radii: [CornerRadii; MAX_CLIP_SHAPES],
    shape_count: usize,
    reduction: Option<ClipCellReduction>,
}

const MAX_CLIP_SHAPES: usize = 16;
/// Offscreen surfaces kept for reuse between sibling stacking contexts. Each
/// is one viewport at physical resolution, so the bound is deliberately small.
const MAX_POOLED_LAYERS: usize = 4;

impl ClipRegion {
    fn rect(rect: PhysicalRect) -> Self {
        Self {
            rect,
            shapes: [ClipShape::Rect(rect); MAX_CLIP_SHAPES],
            normalized_radii: [CornerRadii {
                top_left: 0.0,
                top_right: 0.0,
                bottom_right: 0.0,
                bottom_left: 0.0,
            }; MAX_CLIP_SHAPES],
            shape_count: 1,
            reduction: Some(ClipCellReduction {
                rects: RectCellClip {
                    left: f32::MIN.max(rect.origin.x),
                    top: f32::MIN.max(rect.origin.y),
                    right: f32::MAX.min(rect.right()),
                    bottom: f32::MAX.min(rect.bottom()),
                },
                rounded: None,
            }),
        }
    }

    fn update_reduction(&mut self) {
        self.reduction = ClipCellReduction::from_shapes(self);
    }

    fn set_shape(&mut self, index: usize, shape: ClipShape) {
        self.shapes[index] = shape;
        if let ClipShape::RoundedRect { rect, radii } = shape {
            self.normalized_radii[index] = normalize_radii(radii, rect);
        }
        self.shape_count = self.shape_count.max(index + 1);
        self.update_reduction();
    }
}

struct RasterState<'a> {
    width: u32,
    height: u32,
    /// Paint surfaces, outermost first; the last entry receives all items.
    layers: Vec<Surface>,
    /// Full-viewport transparent surfaces returned by a finished stacking
    /// context. Reusing them avoids allocating and clearing a viewport-sized
    /// buffer for every small opacity/transform layer. Bounded so a deeply
    /// nested page cannot retain an unbounded amount of memory.
    pooled_layers: Vec<Surface>,
    clips: Vec<ClipRegion>,
    /// Open stacking contexts, innermost last.
    frames: Vec<StackingFrame>,
    /// Translation accumulated by open pure-translation stacking contexts,
    /// applied on top of every item offset.
    translation: PhysicalPoint,
    /// Displacement of the open sticky boxes. It moves document-space items
    /// only: a fixed-position item is placed against the viewport, which no
    /// sticky ancestor moves.
    sticky: PhysicalPoint,
    /// The `sticky` displacement each open sticky scope replaced, restored when
    /// that scope closes.
    sticky_frames: Vec<PhysicalPoint>,
    /// `text-shadow` layers seen since the last glyph run. A shadow item
    /// describes the glyph run that follows it, so the rasterizer holds the
    /// parameters until the run supplies the glyph geometry.
    pending_shadows: Vec<TextShadowPaint>,
    diagnostics: Vec<RasterDiagnostic>,
    viewport_origin: PhysicalPoint,
    images: Option<&'a ImageResources>,
    control: Option<&'a dyn RasterControl>,
    cancelled: bool,
    pop_profile: Option<PopProfile>,
    /// Exact integer damage rectangle, only on retained stable replay.
    damage_clip: Option<PhysicalRect>,
}

impl<'a> RasterState<'a> {
    fn new(
        width: u32,
        height: u32,
        background: Color,
        viewport_origin: PhysicalPoint,
        images: Option<&'a ImageResources>,
    ) -> Self {
        Self::new_with_control(width, height, background, viewport_origin, images, None)
    }

    fn new_with_control(
        width: u32,
        height: u32,
        background: Color,
        viewport_origin: PhysicalPoint,
        images: Option<&'a ImageResources>,
        control: Option<&'a dyn RasterControl>,
    ) -> Self {
        Self {
            width,
            height,
            layers: vec![Surface::new(width, height, background)],
            pooled_layers: Vec::new(),
            clips: vec![ClipRegion::rect(PhysicalRect::new(
                0.0,
                0.0,
                u32_to_f32(width),
                u32_to_f32(height),
            ))],
            frames: Vec::new(),
            translation: PhysicalPoint::default(),
            sticky: PhysicalPoint::default(),
            sticky_frames: Vec::new(),
            pending_shadows: Vec::new(),
            diagnostics: Vec::new(),
            viewport_origin: PhysicalPoint {
                x: finite_non_negative(viewport_origin.x),
                y: finite_non_negative(viewport_origin.y),
            },
            images,
            control,
            cancelled: false,
            pop_profile: raster_profile_enabled().then(PopProfile::default),
            damage_clip: None,
        }
    }

    fn from_surface(
        surface: Surface,
        viewport_origin: PhysicalPoint,
        clip: PhysicalRect,
        images: Option<&'a ImageResources>,
        control: Option<&'a dyn RasterControl>,
    ) -> Self {
        let width = surface.width();
        let height = surface.height();
        Self {
            width,
            height,
            layers: vec![surface],
            pooled_layers: Vec::new(),
            clips: vec![ClipRegion::rect(clip)],
            frames: Vec::new(),
            translation: PhysicalPoint::default(),
            sticky: PhysicalPoint::default(),
            sticky_frames: Vec::new(),
            pending_shadows: Vec::new(),
            diagnostics: Vec::new(),
            viewport_origin: PhysicalPoint {
                x: finite_non_negative(viewport_origin.x),
                y: finite_non_negative(viewport_origin.y),
            },
            images,
            control,
            cancelled: false,
            pop_profile: raster_profile_enabled().then(PopProfile::default),
            damage_clip: None,
        }
    }

    fn process_item(
        &mut self,
        item: &DisplayItem,
        following: &[DisplayItem],
        glyphs: &dyn GlyphMaskProvider,
        images: Option<&ImageResources>,
    ) {
        if self.is_cancelled() {
            self.cancelled = true;
            return;
        }
        let offset = self.item_offset(item.coordinate_space);
        if command_paints(&item.command) {
            self.note_item_bounds(item.bounds, offset);
        }
        match &item.command {
            DisplayCommand::SolidRect { rect, color } => {
                let clip = self.current_clip();
                let control = self.control;
                if !fill_rect(
                    self.current_surface(),
                    translate_rect(*rect, offset),
                    *color,
                    clip.as_ref(),
                    control,
                ) {
                    self.cancelled = true;
                }
            }
            DisplayCommand::Border(border) => self.paint_border(item.id, border, offset),
            DisplayCommand::PushClip(shape) => self.push_clip(*shape, offset),
            DisplayCommand::PopClip => self.pop_clip(item.id),
            DisplayCommand::PushStackingContext(context) => {
                self.push_stacking_context(
                    context.clone(),
                    item.coordinate_space,
                    item.bounds,
                    offset,
                );
            }
            DisplayCommand::PopStackingContext => self.pop_stacking_context(item.id),
            DisplayCommand::PushSticky(constraint) => self.push_sticky(constraint),
            DisplayCommand::PopSticky => self.pop_sticky(item.id),
            DisplayCommand::GlyphRun(run) => {
                self.paint_glyph_run(item, run, glyphs, offset);
            }
            DisplayCommand::TextDecoration(decoration) => {
                self.paint_text_decoration(decoration, offset);
            }
            DisplayCommand::TextShadow(shadow) => {
                // A shadow item describes the glyph run that follows it, so the
                // run's glyph geometry is reused instead of duplicated.
                self.pending_shadows.push(*shadow);
            }
            DisplayCommand::ListMarker(marker) => {
                self.paint_list_marker(marker, offset);
            }
            DisplayCommand::Image(image) => {
                if let Some(decoded) = images.and_then(|images| images.get_shared(image.resource)) {
                    let clip = self.current_clip();
                    let control = self.control;
                    if !paint_image(
                        self.current_surface(),
                        &decoded,
                        translate_rect(image.destination, offset),
                        image.source,
                        clip.as_ref(),
                        control,
                    ) {
                        self.cancelled = true;
                    }
                } else {
                    self.diagnostics.push(RasterDiagnostic {
                        item: item.id,
                        code: RasterDiagnosticCode::UnsupportedCommand,
                        message: "image resource is not available to the rasterizer".to_owned(),
                    });
                }
            }
            DisplayCommand::LinearGradient(_)
            | DisplayCommand::RadialGradient(_)
            | DisplayCommand::ConicGradient(_) => self.paint_gradient(item, offset),
            DisplayCommand::BoxShadow(shadow) => {
                let clip = self.current_clip();
                let opaque_cover = if shadow.inset {
                    None
                } else {
                    self.opaque_shadow_cover(item, following, offset, clip.as_ref())
                };
                let control = self.control;
                if !paint_box_shadow(
                    self.current_surface(),
                    shadow,
                    offset,
                    clip.as_ref(),
                    opaque_cover,
                    control,
                ) {
                    self.cancelled = true;
                }
            }
            DisplayCommand::PushTransform(_) | DisplayCommand::PopTransform => {
                self.diagnostics.push(RasterDiagnostic {
                    item: item.id,
                    code: RasterDiagnosticCode::UnsupportedCommand,
                    message: "display command is represented but not rasterized yet".to_owned(),
                });
            }
        }
    }

    /// Prove a region of an outer shadow will be overwritten by the same
    /// fragment's unconditional opaque background color on the current
    /// raster surface. Follow only a bounded consecutive shadow group and,
    /// optionally, the background clip push. Any other item/state change or
    /// truncated slice fails closed. The region is exactly the later fill's
    /// existing bulk-write interior, not a new approximation to its clip.
    fn opaque_shadow_cover(
        &self,
        item: &DisplayItem,
        following: &[DisplayItem],
        offset: PhysicalPoint,
        ambient: Option<&ClipRegion>,
    ) -> Option<PixelBounds> {
        let same_fragment = |other: &DisplayItem| {
            other.fragment == item.fragment
                && other.coordinate_space == item.coordinate_space
                && other.source == item.source
        };
        let mut tail = following.iter().take(12);
        let mut next = tail.next()?;
        while same_fragment(next) && matches!(next.command, DisplayCommand::BoxShadow(_)) {
            next = tail.next()?;
        }
        if !same_fragment(next) || next.id.phase != PaintPhase::Background {
            return None;
        }
        let mut background_clip = ambient.copied();
        if let DisplayCommand::PushClip(shape) = next.command {
            if !matches!(shape, ClipShape::Rect(_) | ClipShape::RoundedRect { .. }) {
                return None;
            }
            let translated = translated_clip_region(shape, offset);
            background_clip = Some(combine_clip(ambient, &translated)?);
            next = tail.next()?;
        }
        if !same_fragment(next) || next.id.phase != PaintPhase::Background {
            return None;
        }
        let DisplayCommand::SolidRect { rect, color } = &next.command else {
            return None;
        };
        // Damage and slice replay may cull by conservative bounds. Require
        // the actually filled rectangle, not an external inaccurate bound.
        if color.alpha != u8::MAX || next.bounds != *rect {
            return None;
        }
        let rect = translate_rect(*rect, offset);
        let (bounds, rect_clip) =
            solid_fill_bounds(rect, self.width, self.height, background_clip.as_ref())?;
        let cover = full_coverage_interior(background_clip.as_ref(), rect_clip, bounds);
        (cover
            .1
            .saturating_sub(cover.0)
            .saturating_mul(cover.3.saturating_sub(cover.2))
            >= 1024)
            .then_some(cover)
    }

    fn paint_gradient(&mut self, item: &DisplayItem, offset: PhysicalPoint) {
        let clip = self.current_clip();
        let control = self.control;
        let surface = self.current_surface();
        let painted = match &item.command {
            DisplayCommand::LinearGradient(gradient) => {
                paint_linear_gradient(surface, gradient, offset, clip.as_ref(), control)
            }
            DisplayCommand::RadialGradient(gradient) => {
                paint_radial_gradient(surface, gradient, offset, clip.as_ref(), control)
            }
            DisplayCommand::ConicGradient(gradient) => {
                paint_conic_gradient(surface, gradient, offset, clip.as_ref(), control)
            }
            _ => true,
        };
        if !painted {
            self.cancelled = true;
        }
    }

    fn item_offset(&self, coordinate_space: PaintCoordinateSpace) -> PhysicalPoint {
        match coordinate_space {
            // Sticky displacement belongs to document content only, and the
            // document is what the viewport origin scrolls.
            PaintCoordinateSpace::Document => PhysicalPoint {
                x: self.translation.x + self.sticky.x - self.viewport_origin.x,
                y: self.translation.y + self.sticky.y - self.viewport_origin.y,
            },
            // Fast-path stacking-context translations shift both coordinate
            // spaces: a transformed element is also the containing block for
            // its fixed descendants.
            PaintCoordinateSpace::Viewport => self.translation,
        }
    }

    /// Adds one painted rectangle to the innermost offscreen layer's tracking
    /// box. The root surface needs no tracking: it is never cropped.
    fn note_layer_bounds(&mut self, rect: PhysicalRect) {
        let surface = self
            .layers
            .last()
            .map(|layer| (layer.width(), layer.height()));
        let Some(StackingFrame::Layer {
            transform, painted, ..
        }) = self
            .frames
            .iter_mut()
            .rev()
            .find(|frame| matches!(frame, StackingFrame::Layer { .. }))
        else {
            return;
        };
        // Item bounds are in the layer's untransformed coordinates. A
        // non-identity transform (flip, scale, skew, rotation) can move them
        // anywhere in the offscreen surface, so the tight crop is only valid
        // for identity contexts. Scanning the full surface here is
        // conservative and keeps transformed content from being clipped.
        if *transform != Transform2D::default() {
            if let Some((width, height)) = surface {
                *painted = Some(PhysicalRect::new(
                    0.0,
                    0.0,
                    u32_to_f32(width),
                    u32_to_f32(height),
                ));
            }
            return;
        }
        *painted = Some(painted.map_or(rect, |current| union_rect(current, rect)));
    }

    fn note_item_bounds(&mut self, bounds: PhysicalRect, offset: PhysicalPoint) {
        self.note_layer_bounds(translate_rect(bounds, offset));
    }

    /// CSS Positioned Layout 4 §4.1: the box and its containing block are
    /// constrained where the ancestors have already placed them, so the
    /// constraint is moved by the displacement in effect here before it is
    /// resolved against the scroll offset.
    fn push_sticky(&mut self, constraint: &StickyConstraint) {
        let placed_by = PhysicalPoint {
            x: self.translation.x + self.sticky.x,
            y: self.translation.y + self.sticky.y,
        };
        let displacement = sticky_displacement(constraint, placed_by, self.viewport_origin);
        self.sticky_frames.push(self.sticky);
        self.sticky = PhysicalPoint {
            x: self.sticky.x + displacement.x,
            y: self.sticky.y + displacement.y,
        };
    }

    fn pop_sticky(&mut self, item: DisplayItemId) {
        match self.sticky_frames.pop() {
            Some(previous) => self.sticky = previous,
            None => self.diagnostics.push(RasterDiagnostic {
                item,
                code: RasterDiagnosticCode::UnbalancedState,
                message: "unbalanced sticky-position pop".to_owned(),
            }),
        }
    }

    fn paint_border(&mut self, item: DisplayItemId, border: &BorderPaint, offset: PhysicalPoint) {
        for style in border.styles {
            if !matches!(
                style,
                BorderStyle::None | BorderStyle::Hidden | BorderStyle::Solid
            ) {
                self.diagnostics.push(RasterDiagnostic {
                    item,
                    code: RasterDiagnosticCode::UnsupportedBorderStyle,
                    message: format!("{style:?} border rasterization is not implemented"),
                });
            }
        }
        let rect = translate_rect(border.rect, offset);
        let inner = PhysicalRect::new(
            rect.origin.x + border.widths.left,
            rect.origin.y + border.widths.top,
            (rect.size.width - border.widths.horizontal()).max(0.0),
            (rect.size.height - border.widths.vertical()).max(0.0),
        );
        let inner_radii = inset_radii(
            border.radii,
            border.widths.top,
            border.widths.right,
            border.widths.bottom,
            border.widths.left,
        );
        let clip = self.current_clip();
        let Some(visible) = intersection(Some(rect), clip.as_ref().map_or(rect, |c| c.rect)) else {
            return;
        };
        let left = floor_to_u32(visible.origin.x);
        let top = floor_to_u32(visible.origin.y);
        let right = ceil_to_u32(visible.right().min(u32_to_f32(self.width)));
        let bottom = ceil_to_u32(visible.bottom().min(u32_to_f32(self.height)));
        let rect_clip = clip.as_ref().and_then(RectCellClip::of);
        let inner_max_radius = max_corner_radius(inner_radii);
        let control = self.control;
        for y in top..bottom {
            if control.is_some_and(RasterControl::is_cancelled) {
                self.cancelled = true;
                return;
            }
            // The ring is `outer - inner`, so every pixel well inside the
            // inner box cannot contribute. A border on a 1200x100 box would
            // otherwise sample its whole interior: the ring is a few percent
            // of the box, and the 16-sample ring test is the expensive part of
            // painting an ordinary 1px border.
            //
            // Pixels in the middle of the inner box are skipped. Rows in the
            // inner corner bands keep `inner_max_radius` of margin so a sample
            // the rounded corner cuts away is still painted.
            let y_origin = u32_to_f32(y);
            let hole = if inner.size.width > 0.0
                && inner.size.height > 0.0
                && y_origin >= inner.origin.y
                && y_origin + 1.0 <= inner.bottom()
            {
                let margin = if y_origin < inner.origin.y + inner_max_radius
                    || y_origin + 1.0 > inner.bottom() - inner_max_radius
                {
                    inner_max_radius
                } else {
                    0.0
                };
                let start = ceil_to_u32(inner.origin.x + margin);
                let end = floor_to_u32(inner.right() - margin);
                if end > start {
                    Some((start.max(left).min(right), end.max(left).min(right)))
                } else {
                    None
                }
            } else {
                None
            };
            let (hole_start, hole_end) = hole.unwrap_or((right, right));
            for (start, end) in [(left, hole_start), (hole_end, right)] {
                for x in start..end {
                    let point = PhysicalPoint {
                        x: u32_to_f32(x) + 0.5,
                        y: y_origin + 0.5,
                    };
                    let coverage = pixel_coverage(clip.as_ref(), rect_clip, x, y);
                    if coverage <= 0.0 {
                        continue;
                    }
                    let border_coverage =
                        rounded_ring_cell_coverage(rect, border.radii, inner, inner_radii, x, y);
                    if border_coverage <= 0.0 {
                        continue;
                    }
                    let Some(edge) = border_edge_at(rect, border, point) else {
                        continue;
                    };
                    let color = border.colors[edge];
                    if let Some(index) = self.current_surface().index(x, y) {
                        self.current_surface().pixels[index] = blend(
                            self.current_surface().pixels[index],
                            color,
                            border_coverage * coverage,
                        );
                    }
                }
            }
        }
    }

    /// Paint order within CSS Text Decoration Level 3 §4: the shadow layers
    /// paint first so they stay behind the glyphs, then the glyphs, then the
    /// decoration lines.
    fn paint_glyph_run(
        &mut self,
        item: &DisplayItem,
        run: &GlyphRun,
        glyphs: &dyn GlyphMaskProvider,
        offset: PhysicalPoint,
    ) {
        let shadows = std::mem::take(&mut self.pending_shadows);
        for shadow in shadows
            .iter()
            .filter(|shadow| shadow.run == item.id.fragment_hint)
        {
            self.paint_text_shadow(item, shadow, run, glyphs, offset);
            if self.was_cancelled() {
                return;
            }
        }
        let clip = self.current_clip();
        let control = self.control;
        for glyph in &run.glyphs {
            if control.is_some_and(RasterControl::is_cancelled) {
                self.cancelled = true;
                return;
            }
            let Some(mask) = glyphs.shared_mask(run.font, glyph.glyph, run.font_size) else {
                self.diagnostics.push(RasterDiagnostic {
                    item: item.id,
                    code: RasterDiagnosticCode::MissingGlyph,
                    message: format!("no mask for glyph {}", glyph.glyph.0),
                });
                continue;
            };
            let position = translate_point(glyph.position, offset);
            if self
                .damage_clip
                .is_some_and(|region| !glyph_may_touch_damage(&mask, position, region))
            {
                continue;
            }
            if !paint_glyph(
                self.current_surface(),
                mask.as_ref(),
                position,
                run.color,
                clip.as_ref(),
                control,
            ) {
                self.cancelled = true;
                return;
            }
        }
    }

    /// Rasterizes the stroke rectangles of one text decoration line over a run
    /// (CSS Text Decoration Level 3 §3).
    fn paint_text_decoration(&mut self, decoration: &TextDecoration, offset: PhysicalPoint) {
        let thickness = decoration.thickness;
        if thickness <= 0.0 || decoration.rect.size.width <= 0.0 {
            return;
        }
        let rect = translate_rect(decoration.rect, offset);
        let left = rect.origin.x;
        let width = rect.size.width;
        let top = rect.origin.y;
        match decoration.style {
            TextDecorationStyle::Solid => {
                self.fill_decoration(left, top, width, thickness, decoration.color);
            }
            TextDecorationStyle::Double => {
                // A double line is two strokes with a gap the thickness of one
                // stroke between them (CSS Text Decoration Level 3 §3.1).
                self.fill_decoration(left, top, width, thickness, decoration.color);
                self.fill_decoration(
                    left,
                    top + thickness * 2.0,
                    width,
                    thickness,
                    decoration.color,
                );
            }
            TextDecorationStyle::Dotted => {
                let step = (thickness * 2.0).max(1.0);
                let mut x = 0.0;
                while x < width {
                    self.fill_decoration(
                        left + x,
                        top,
                        thickness.min(width - x),
                        thickness,
                        decoration.color,
                    );
                    x += step;
                }
            }
            TextDecorationStyle::Dashed => {
                let dash = (thickness * 3.0).max(3.0);
                let gap = (thickness * 3.0).max(3.0);
                let mut x = 0.0;
                while x < width {
                    self.fill_decoration(
                        left + x,
                        top,
                        dash.min(width - x),
                        thickness,
                        decoration.color,
                    );
                    x += dash + gap;
                }
            }
            TextDecorationStyle::Wavy => {
                // A wave is a sine of one period per four thicknesses; the
                // stroke follows it, so the sampled step is a quarter of the
                // shortest feature the shape has.
                let amplitude = thickness / 2.0;
                let period = (thickness * 4.0).max(4.0);
                let step = (period / 16.0).max(1.0);
                let middle = top + thickness / 2.0;
                let mut x = 0.0;
                while x < width {
                    let phase = (x / period) * std::f32::consts::TAU;
                    let y = middle - amplitude * phase.sin();
                    self.fill_decoration(
                        left + x,
                        y - thickness / 2.0,
                        step,
                        thickness,
                        decoration.color,
                    );
                    x += step;
                }
            }
        }
    }

    fn fill_decoration(&mut self, x: f32, y: f32, width: f32, height: f32, color: Color) {
        let clip = self.current_clip();
        let control = self.control;
        if !fill_rect(
            self.current_surface(),
            PhysicalRect::new(x, y, width, height),
            color,
            clip.as_ref(),
            control,
        ) {
            self.cancelled = true;
        }
    }

    /// Paints one `text-shadow` layer behind a glyph run: the same glyph
    /// outlines, displaced by the shadow offset and, when a blur radius is
    /// given, convolved with a box-blur approximation of a Gaussian of the
    /// matching standard deviation.
    ///
    /// The shadow is composed from a scratch surface the size of its own
    /// damage bounds, so the blur never allocates at viewport scale.
    fn paint_text_shadow(
        &mut self,
        item: &DisplayItem,
        shadow: &TextShadowPaint,
        run: &GlyphRun,
        glyphs: &dyn GlyphMaskProvider,
        offset: PhysicalPoint,
    ) {
        if shadow.color.alpha == 0 {
            return;
        }
        let area = translate_rect(item.bounds, offset);
        let Some(visible) = intersection(Some(area), self.current_clip().map_or(area, |c| c.rect))
        else {
            return;
        };
        let origin_x = floor_to_u32(area.origin.x);
        let origin_y = floor_to_u32(area.origin.y);
        let width = ceil_to_u32(area.right()).saturating_sub(origin_x);
        let height = ceil_to_u32(area.bottom()).saturating_sub(origin_y);
        if width == 0 || height == 0 {
            return;
        }
        let mut layer = Surface::new(width, height, Color::TRANSPARENT);
        for glyph in &run.glyphs {
            if self.is_cancelled() {
                self.cancelled = true;
                return;
            }
            let Some(mask) = glyphs.shared_mask(run.font, glyph.glyph, run.font_size) else {
                self.diagnostics.push(RasterDiagnostic {
                    item: item.id,
                    code: RasterDiagnosticCode::MissingGlyph,
                    message: format!("no mask for glyph {}", glyph.glyph.0),
                });
                continue;
            };
            let painted = translate_point(glyph.position, offset);
            let local = PhysicalPoint {
                x: painted.x + shadow.offset.x - area.origin.x,
                y: painted.y + shadow.offset.y - area.origin.y,
            };
            if !paint_glyph(
                &mut layer,
                mask.as_ref(),
                local,
                shadow.color,
                None,
                self.control,
            ) {
                self.cancelled = true;
                return;
            }
        }
        if !blur_alpha(&mut layer, shadow.blur_radius, self.control) {
            self.cancelled = true;
            return;
        }
        let left = floor_to_u32(visible.origin.x);
        let top = floor_to_u32(visible.origin.y);
        let right = ceil_to_u32(visible.right()).min(self.width);
        let bottom = ceil_to_u32(visible.bottom()).min(self.height);
        for y in top..bottom {
            if self.is_cancelled() {
                self.cancelled = true;
                return;
            }
            let clip = self.current_clip();
            let rect_clip = clip.as_ref().and_then(RectCellClip::of);
            for x in left..right {
                let alpha = layer
                    .pixel(x.saturating_sub(origin_x), y.saturating_sub(origin_y))
                    .map_or(0.0, |source| f32::from(source.alpha) / 255.0);
                if alpha <= 0.0 {
                    continue;
                }
                let coverage = pixel_coverage(clip.as_ref(), rect_clip, x, y);
                if coverage <= 0.0 {
                    continue;
                }
                if let Some(index) = self.current_surface().index(x, y) {
                    let surface = self.current_surface();
                    surface.pixels[index] = blend(
                        surface.pixels[index],
                        shadow.color.with_opacity(alpha * coverage),
                        1.0,
                    );
                }
            }
        }
    }

    /// Paints a list-item bullet. A disc and a circle are the inscribed disc
    /// of the marker box, filled and hollow respectively (CSS Lists 3 §3.1
    /// leaves their rendering to the user agent).
    fn paint_list_marker(&mut self, marker: &ListMarkerPaint, offset: PhysicalPoint) {
        let rect = translate_rect(marker.rect, offset);
        if marker.shape == ListMarkerShape::Square {
            self.fill_decoration(
                rect.origin.x,
                rect.origin.y,
                rect.size.width,
                rect.size.height,
                marker.color,
            );
            return;
        }
        let diameter = rect.size.width.min(rect.size.height);
        if diameter <= 0.0 {
            return;
        }
        let center = PhysicalPoint {
            x: rect.origin.x + rect.size.width / 2.0,
            y: rect.origin.y + rect.size.height / 2.0,
        };
        let outer = diameter / 2.0;
        let ring = (diameter * 0.2).max(1.0);
        let inner = (outer - ring).max(0.0);
        let Some(visible) = intersection(Some(rect), self.current_clip().map_or(rect, |c| c.rect))
        else {
            return;
        };
        let left = floor_to_u32(visible.origin.x);
        let top = floor_to_u32(visible.origin.y);
        let right = ceil_to_u32(visible.right().min(u32_to_f32(self.width)));
        let bottom = ceil_to_u32(visible.bottom().min(u32_to_f32(self.height)));
        let clip = self.current_clip();
        let rect_clip = clip.as_ref().and_then(RectCellClip::of);
        for y in top..bottom {
            if self.is_cancelled() {
                return;
            }
            for x in left..right {
                let point = PhysicalPoint {
                    x: u32_to_f32(x) + 0.5,
                    y: u32_to_f32(y) + 0.5,
                };
                let coverage = pixel_coverage(clip.as_ref(), rect_clip, x, y);
                if coverage <= 0.0 {
                    continue;
                }
                let distance = (point.x - center.x).hypot(point.y - center.y);
                let filled = (outer - distance).clamp(0.0, 1.0);
                let alpha = if marker.shape == ListMarkerShape::Circle {
                    (filled - (inner - distance).clamp(0.0, 1.0)).clamp(0.0, 1.0)
                } else {
                    filled
                };
                if alpha <= 0.0 {
                    continue;
                }
                if let Some(index) = self.current_surface().index(x, y) {
                    let surface = self.current_surface();
                    surface.pixels[index] = blend(
                        surface.pixels[index],
                        marker.color.with_opacity(alpha * coverage),
                        1.0,
                    );
                }
            }
        }
    }

    fn push_clip(&mut self, shape: ClipShape, offset: PhysicalPoint) {
        let clip = translated_clip_region(shape, offset);
        self.clips.push(
            combine_clip(self.current_clip().as_ref(), &clip)
                .unwrap_or_else(|| ClipRegion::rect(PhysicalRect::new(0.0, 0.0, 0.0, 0.0))),
        );
    }

    fn pop_clip(&mut self, item: DisplayItemId) {
        if self.clips.len() > 1 {
            self.clips.pop();
        } else {
            self.diagnostics.push(RasterDiagnostic {
                item,
                code: RasterDiagnosticCode::UnbalancedState,
                message: "unbalanced display-list clip pop".to_owned(),
            });
        }
    }

    #[allow(clippy::float_cmp)] // opacity arrives as an exact literal constant
    fn push_stacking_context(
        &mut self,
        context: StackingContext,
        coordinate_space: PaintCoordinateSpace,
        bounds: PhysicalRect,
        offset: PhysicalPoint,
    ) {
        // A pure translation at full opacity only shifts where items paint:
        // accumulate it into the offset instead of paying for an offscreen
        // surface. Clips pushed inside inherit the shift because push_clip
        // translates shapes by the current item offset.
        if context.transform.is_translation()
            && context.opacity == 1.0
            && context.filter.is_none()
            && context.mask.is_none()
        {
            let (translate_x, translate_y) = context.transform.translation();
            self.translation.x += translate_x;
            self.translation.y += translate_y;
            self.frames.push(StackingFrame::Offset {
                translation: PhysicalPoint {
                    x: translate_x,
                    y: translate_y,
                },
            });
            return;
        }
        // Offscreen pass: the layer stores `document point + offset` pixels,
        // so the pop can warp them back through the rebased transform. The
        // frame anchors on the actual item's coordinate space at push time.
        // Fixed viewport content has no document scroll displacement; nested
        // fast-path translations keep composing through item_offset.
        self.frames.push(StackingFrame::Layer {
            transform: context.transform,
            offset,
            coordinate_space,
            opacity: context.opacity,
            filter: context.filter,
            mask: context.mask,
            painted: Some(translate_rect(bounds, offset)),
        });
        let surface = self.take_layer_surface();
        self.layers.push(surface);
    }

    fn take_layer_surface(&mut self) -> Surface {
        self.pooled_layers
            .pop()
            .unwrap_or_else(|| Surface::new(self.width, self.height, Color::TRANSPARENT))
    }

    fn pool_layer(&mut self, layer: Surface) {
        if self.pooled_layers.len() < MAX_POOLED_LAYERS {
            self.pooled_layers.push(layer);
        }
    }

    fn pop_stacking_context(&mut self, item: DisplayItemId) {
        match self.frames.pop() {
            Some(StackingFrame::Offset { translation }) => {
                self.translation.x -= translation.x;
                self.translation.y -= translation.y;
            }
            Some(StackingFrame::Layer {
                transform,
                offset,
                coordinate_space,
                opacity,
                filter,
                mask,
                painted,
            }) => self.warp_top_layer(
                transform,
                offset,
                coordinate_space,
                opacity,
                filter.as_ref(),
                mask.as_ref(),
                painted,
            ),
            None => {
                self.diagnostics.push(RasterDiagnostic {
                    item,
                    code: RasterDiagnosticCode::UnbalancedState,
                    message: "unbalanced stacking-context pop".to_owned(),
                });
            }
        }
    }

    /// Composites the top offscreen surface into its parent through the
    /// stacking context's transform.
    ///
    /// Layer pixels hold `document point + push-time offset`, so the mapping
    /// from layer pixels to parent pixels is
    /// `T(offset) �?transform �?T(−offset)`.
    #[allow(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "compositing one layer is one ordered effects/bounds/blit/clear sequence"
    )]
    fn warp_top_layer(
        &mut self,
        transform: Transform2D,
        offset: PhysicalPoint,
        coordinate_space: PaintCoordinateSpace,
        opacity: f32,
        filter: Option<&FilterEffect>,
        mask: Option<&MaskLayer>,
        painted: Option<PhysicalRect>,
    ) {
        let mut layer = self.layers.pop().expect("layer frame has a surface");
        let mask_offset = match coordinate_space {
            PaintCoordinateSpace::Document => offset,
            PaintCoordinateSpace::Viewport => PhysicalPoint::default(),
        };
        let effects_started = std::time::Instant::now();
        apply_layer_effects(&mut layer, filter, mask, mask_offset, self.images);
        let effects_elapsed = effects_started.elapsed();
        if let Some(profile) = self.pop_profile.as_mut() {
            profile.effects += effects_elapsed;
        }
        // Effects can only add pixels where the mask/filter put them, so the
        // tight box is taken after them. Without an effect the display list's
        // own item bounds already contain every painted pixel; scan only that
        // window (plus a small antialiasing margin) instead of the whole
        // viewport. A result touching the window edge falls back to the full
        // scan, so an item whose bounds understate its paint cannot be clipped.
        let bounds_started = std::time::Instant::now();
        let claimed_pixels = painted.map_or(0, |area| {
            let width = area.size.width.max(0.0) as u64;
            let height = area.size.height.max(0.0) as u64;
            width
                .saturating_mul(height)
                .min(u64::from(layer.width()).saturating_mul(u64::from(layer.height())))
        });
        let full_scan = filter.is_some() || mask.is_some();
        let bounds = if full_scan {
            layer.content_bounds()
        } else {
            // `DisplayItem::bounds` is the paint contract: every command stays
            // inside the bounds it declared, including shadows and decorations,
            // which get their own items. The small margin absorbs antialiasing
            // and glyph overhang at the edge of a line box. A layer whose
            // content lies entirely outside the viewport therefore scans an
            // empty window and returns immediately instead of walking every
            // pixel of the surface.
            painted.and_then(|area| layer.content_bounds_in(Some(inflate_rect(area, 4.0))))
        };
        let bounds_elapsed = bounds_started.elapsed();
        if let Some(profile) = self.pop_profile.as_mut() {
            profile.layers = profile.layers.saturating_add(1);
            profile.full_scans = profile.full_scans.saturating_add(u64::from(full_scan));
            profile.tentative_scans = profile
                .tentative_scans
                .saturating_add(u64::from(!full_scan));
            profile.bounds_pixels = profile.bounds_pixels.saturating_add(if full_scan {
                u64::from(layer.width()).saturating_mul(u64::from(layer.height()))
            } else {
                claimed_pixels
            });
            profile.claimed_pixels = profile.claimed_pixels.saturating_add(claimed_pixels);
            if claimed_pixels * 2
                > u64::from(layer.width()).saturating_mul(u64::from(layer.height()))
            {
                profile.full_claimed_layers = profile.full_claimed_layers.saturating_add(1);
            }
            profile.bounds += bounds_elapsed;
        }
        let Some(bounds) = bounds else {
            self.pool_layer(layer);
            return;
        };
        let into_layer = Transform2D {
            translate_x: -offset.x,
            translate_y: -offset.y,
            ..Transform2D::default()
        };
        let into_parent = Transform2D {
            translate_x: offset.x,
            translate_y: offset.y,
            ..Transform2D::default()
        };
        let mapped = into_parent.then(&transform.then(&into_layer));
        let clip = self.current_clip().map(|clip| clip.rect);
        let control = self.control;
        let composite_started = std::time::Instant::now();
        let parent = self.layers.last_mut().expect("parent surface");
        let composited = if let Some((translate_x, translate_y)) = integer_translation(&mapped) {
            blit_translated(
                parent,
                &layer,
                bounds,
                false,
                translate_x,
                translate_y,
                opacity,
                clip,
                control,
            )
        } else {
            warp_surface(
                parent,
                &layer,
                bounds,
                mapped,
                opacity,
                clip,
                None,
                PhysicalPoint::default(),
                control,
            )
        };
        if let Some(profile) = self.pop_profile.as_mut() {
            profile.composite += composite_started.elapsed();
        }
        if !composited {
            self.cancelled = true;
        }
        let mapped_bounds = map_rect_bounds(
            &mapped,
            PhysicalRect::new(
                u32_to_f32(bounds.0),
                u32_to_f32(bounds.1),
                u32_to_f32(bounds.2),
                u32_to_f32(bounds.3),
            ),
        );
        self.note_layer_bounds(mapped_bounds);
        // The surface has served its purpose. Clearing only the tight content
        // box leaves it fully transparent for the next sibling layer while
        // touching pixels that were actually written, not the whole viewport.
        let clear_started = std::time::Instant::now();
        layer.clear_rect(PhysicalRect::new(
            u32_to_f32(bounds.0),
            u32_to_f32(bounds.1),
            u32_to_f32(bounds.2),
            u32_to_f32(bounds.3),
        ));
        if let Some(profile) = self.pop_profile.as_mut() {
            profile.clear += clear_started.elapsed();
        }
        self.pool_layer(layer);
    }

    fn current_surface(&mut self) -> &mut Surface {
        self.layers.last_mut().expect("root surface")
    }

    fn current_clip(&self) -> Option<ClipRegion> {
        self.clips.last().copied()
    }

    fn is_cancelled(&self) -> bool {
        self.control.is_some_and(RasterControl::is_cancelled)
    }

    fn was_cancelled(&self) -> bool {
        self.cancelled
    }

    fn finish(mut self) -> CpuRasterOutput {
        while let Some(frame) = self.frames.pop() {
            let StackingFrame::Layer {
                transform,
                offset,
                coordinate_space,
                opacity,
                filter,
                mask,
                painted,
            } = frame
            else {
                continue;
            };
            self.warp_top_layer(
                transform,
                offset,
                coordinate_space,
                opacity,
                filter.as_ref(),
                mask.as_ref(),
                painted,
            );
        }
        self.output()
    }

    fn finish_cancellable(mut self) -> Result<CpuRasterOutput, RasterCancelled> {
        while let Some(frame) = self.frames.pop() {
            let StackingFrame::Layer {
                transform,
                offset,
                coordinate_space,
                opacity,
                filter,
                mask,
                painted,
            } = frame
            else {
                continue;
            };
            if self.is_cancelled() {
                return Err(RasterCancelled);
            }
            self.warp_top_layer(
                transform,
                offset,
                coordinate_space,
                opacity,
                filter.as_ref(),
                mask.as_ref(),
                painted,
            );
            if self.was_cancelled() {
                return Err(RasterCancelled);
            }
        }
        if self.is_cancelled() {
            return Err(RasterCancelled);
        }
        Ok(self.output())
    }

    fn output(mut self) -> CpuRasterOutput {
        if let Some(profile) = &self.pop_profile {
            profile.print();
        }
        CpuRasterOutput {
            surface: self.layers.pop().expect("root surface"),
            diagnostics: self.diagnostics,
        }
    }
}

/// Tiles arrive in row-major order, unique. Join horizontal neighbors and
/// equal spans in consecutive rows into disjoint integer raster regions.
fn contiguous_damage_regions(tiles: &[PaintTile]) -> Vec<PhysicalRect> {
    let mut regions: Vec<PhysicalRect> = Vec::new();
    let mut spans: HashMap<(u32, u32), usize> = HashMap::new();
    let mut i = 0;
    while i < tiles.len() {
        let first = tiles[i];
        let mut last = first;
        i += 1;
        while i < tiles.len() && tiles[i].row == first.row && tiles[i].column == last.column + 1 {
            last = tiles[i];
            i += 1;
        }
        let key = (first.column, last.column);
        let bounds = PhysicalRect::new(
            first.bounds.origin.x,
            first.bounds.origin.y,
            last.bounds.right() - first.bounds.origin.x,
            first.bounds.size.height,
        );
        if let Some(&index) = spans.get(&key)
            && regions[index].bottom().to_bits() == bounds.origin.y.to_bits()
        {
            regions[index].size.height += bounds.size.height;
        } else {
            spans.insert(key, regions.len());
            regions.push(bounds);
        }
    }
    regions
}

fn translate_rect(rect: PhysicalRect, offset: PhysicalPoint) -> PhysicalRect {
    PhysicalRect::new(
        rect.origin.x + offset.x,
        rect.origin.y + offset.y,
        rect.size.width,
        rect.size.height,
    )
}

fn union_rect(left: PhysicalRect, right: PhysicalRect) -> PhysicalRect {
    let x = left.origin.x.min(right.origin.x);
    let y = left.origin.y.min(right.origin.y);
    PhysicalRect::new(
        x,
        y,
        left.right().max(right.right()) - x,
        left.bottom().max(right.bottom()) - y,
    )
}

fn inflate_rect(rect: PhysicalRect, amount: f32) -> PhysicalRect {
    PhysicalRect::new(
        rect.origin.x - amount,
        rect.origin.y - amount,
        rect.size.width + amount * 2.0,
        rect.size.height + amount * 2.0,
    )
}

/// Maps a rectangle's four corners through an affine transform and returns the
/// axis-aligned box containing them.
fn map_rect_bounds(transform: &Transform2D, rect: PhysicalRect) -> PhysicalRect {
    let corners = [
        (rect.origin.x, rect.origin.y),
        (rect.right(), rect.origin.y),
        (rect.origin.x, rect.bottom()),
        (rect.right(), rect.bottom()),
    ];
    let mapped = corners.map(|(x, y)| transform.apply(x, y));
    let min_x = mapped.iter().map(|(x, _)| *x).fold(f32::INFINITY, f32::min);
    let min_y = mapped.iter().map(|(_, y)| *y).fold(f32::INFINITY, f32::min);
    let max_x = mapped
        .iter()
        .map(|(x, _)| *x)
        .fold(f32::NEG_INFINITY, f32::max);
    let max_y = mapped
        .iter()
        .map(|(_, y)| *y)
        .fold(f32::NEG_INFINITY, f32::max);
    PhysicalRect::new(min_x, min_y, max_x - min_x, max_y - min_y)
}

/// Commands that can write pixels into the current layer. Push/pop controls
/// describe structure; `TextShadow` queues the parameters for the glyph run
/// that follows, but its bounds still describe pixels that run will paint.
fn command_paints(command: &DisplayCommand) -> bool {
    !matches!(
        command,
        DisplayCommand::PushClip(_)
            | DisplayCommand::PopClip
            | DisplayCommand::PushTransform(_)
            | DisplayCommand::PopTransform
            | DisplayCommand::PushStackingContext(_)
            | DisplayCommand::PopStackingContext
            | DisplayCommand::PushSticky(_)
            | DisplayCommand::PopSticky
    )
}

fn translate_point(point: PhysicalPoint, offset: PhysicalPoint) -> PhysicalPoint {
    PhysicalPoint {
        x: point.x + offset.x,
        y: point.y + offset.y,
    }
}

fn inset_radii(radii: CornerRadii, top: f32, right: f32, bottom: f32, left: f32) -> CornerRadii {
    CornerRadii {
        top_left: (radii.top_left - top.max(left)).max(0.0),
        top_right: (radii.top_right - top.max(right)).max(0.0),
        bottom_right: (radii.bottom_right - bottom.max(right)).max(0.0),
        bottom_left: (radii.bottom_left - bottom.max(left)).max(0.0),
    }
}

fn combine_clip(first: Option<&ClipRegion>, second: &ClipRegion) -> Option<ClipRegion> {
    let rect = intersection(first.map(|clip| clip.rect), second.rect)?;
    let mut combined = first
        .copied()
        .unwrap_or_else(|| ClipRegion::rect(second.rect));
    if first.is_none() {
        combined.set_shape(0, second.shapes[0]);
    } else if combined.shape_count < MAX_CLIP_SHAPES {
        combined.set_shape(combined.shape_count, second.shapes[0]);
    }
    combined.rect = rect;
    Some(combined)
}

fn point_in_rounded_rect(rect: PhysicalRect, radii: CornerRadii, point: PhysicalPoint) -> bool {
    if outside_rounded_rect(rect, point) {
        return false;
    }
    point_in_rounded_rect_in_bounds(rect, normalize_radii(radii, rect), point)
}

fn point_in_normalized_rounded_rect(
    rect: PhysicalRect,
    radii: CornerRadii,
    point: PhysicalPoint,
) -> bool {
    !outside_rounded_rect(rect, point) && point_in_rounded_rect_in_bounds(rect, radii, point)
}

fn outside_rounded_rect(rect: PhysicalRect, point: PhysicalPoint) -> bool {
    rect.size.width <= 0.0
        || rect.size.height <= 0.0
        || point.x < rect.origin.x
        || point.y < rect.origin.y
        || point.x >= rect.right()
        || point.y >= rect.bottom()
}

fn point_in_rounded_rect_in_bounds(
    rect: PhysicalRect,
    radii: CornerRadii,
    point: PhysicalPoint,
) -> bool {
    let top_left = radii.top_left;
    let top_right = radii.top_right;
    let bottom_right = radii.bottom_right;
    let bottom_left = radii.bottom_left;
    let (center, radius) = if point.x < rect.origin.x + top_left
        && point.y < rect.origin.y + top_left
    {
        (
            PhysicalPoint {
                x: rect.origin.x + top_left,
                y: rect.origin.y + top_left,
            },
            top_left,
        )
    } else if point.x >= rect.right() - top_right && point.y < rect.origin.y + top_right {
        (
            PhysicalPoint {
                x: rect.right() - top_right,
                y: rect.origin.y + top_right,
            },
            top_right,
        )
    } else if point.x >= rect.right() - bottom_right && point.y >= rect.bottom() - bottom_right {
        (
            PhysicalPoint {
                x: rect.right() - bottom_right,
                y: rect.bottom() - bottom_right,
            },
            bottom_right,
        )
    } else if point.x < rect.origin.x + bottom_left && point.y >= rect.bottom() - bottom_left {
        (
            PhysicalPoint {
                x: rect.origin.x + bottom_left,
                y: rect.bottom() - bottom_left,
            },
            bottom_left,
        )
    } else {
        return true;
    };
    if radius <= 0.0 {
        return true;
    }
    let distance_x = (point.x - center.x) / radius;
    let distance_y = (point.y - center.y) / radius;
    distance_x * distance_x + distance_y * distance_y <= 1.0
}

pub(super) fn normalize_radii(mut radii: CornerRadii, rect: PhysicalRect) -> CornerRadii {
    let mut scale = 1.0_f32;
    for (sum, available) in [
        (radii.top_left + radii.top_right, rect.size.width),
        (radii.bottom_left + radii.bottom_right, rect.size.width),
        (radii.top_left + radii.bottom_left, rect.size.height),
        (radii.top_right + radii.bottom_right, rect.size.height),
    ] {
        if sum > available && sum > 0.0 {
            scale = scale.min(available / sum);
        }
    }
    radii.top_left *= scale;
    radii.top_right *= scale;
    radii.bottom_right *= scale;
    radii.bottom_left *= scale;
    let maximum = (rect.size.width.min(rect.size.height) / 2.0).max(0.0);
    radii.top_left = radii.top_left.clamp(0.0, maximum);
    radii.top_right = radii.top_right.clamp(0.0, maximum);
    radii.bottom_right = radii.bottom_right.clamp(0.0, maximum);
    radii.bottom_left = radii.bottom_left.clamp(0.0, maximum);
    radii
}

pub(crate) fn clip_shape_bounds(shape: ClipShape) -> PhysicalRect {
    match shape {
        ClipShape::Rect(rect) | ClipShape::RoundedRect { rect, .. } => rect,
        ClipShape::Circle { center, radius } => PhysicalRect::new(
            center.x - radius,
            center.y - radius,
            radius * 2.0,
            radius * 2.0,
        ),
        ClipShape::Ellipse { center, radii } => PhysicalRect::new(
            center.x - radii.width,
            center.y - radii.height,
            radii.width * 2.0,
            radii.height * 2.0,
        ),
        ClipShape::Polygon { points, count, .. } => {
            let count = usize::from(count);
            if count == 0 {
                PhysicalRect::new(0.0, 0.0, 0.0, 0.0)
            } else {
                let mut minimum = points[0];
                let mut maximum = points[0];
                for point in &points[1..count] {
                    minimum.x = minimum.x.min(point.x);
                    minimum.y = minimum.y.min(point.y);
                    maximum.x = maximum.x.max(point.x);
                    maximum.y = maximum.y.max(point.y);
                }
                PhysicalRect::new(
                    minimum.x,
                    minimum.y,
                    maximum.x - minimum.x,
                    maximum.y - minimum.y,
                )
            }
        }
    }
}

pub(crate) fn translate_clip_shape(shape: ClipShape, offset: PhysicalPoint) -> ClipShape {
    match shape {
        ClipShape::Rect(rect) => ClipShape::Rect(translate_rect(rect, offset)),
        ClipShape::RoundedRect { rect, radii } => ClipShape::RoundedRect {
            rect: translate_rect(rect, offset),
            radii,
        },
        ClipShape::Circle { center, radius } => ClipShape::Circle {
            center: PhysicalPoint {
                x: center.x + offset.x,
                y: center.y + offset.y,
            },
            radius,
        },
        ClipShape::Ellipse { center, radii } => ClipShape::Ellipse {
            center: PhysicalPoint {
                x: center.x + offset.x,
                y: center.y + offset.y,
            },
            radii,
        },
        ClipShape::Polygon {
            mut points,
            count,
            fill_rule,
        } => {
            for point in &mut points[..usize::from(count)] {
                point.x += offset.x;
                point.y += offset.y;
            }
            ClipShape::Polygon {
                points,
                count,
                fill_rule,
            }
        }
    }
}

pub(super) fn clip_shape_contains(shape: ClipShape, point: PhysicalPoint) -> bool {
    match shape {
        ClipShape::Rect(rect) => point_in_rounded_rect(rect, CornerRadii::default(), point),
        ClipShape::RoundedRect { rect, radii } => point_in_rounded_rect(rect, radii, point),
        ClipShape::Circle { center, radius } => {
            let dx = point.x - center.x;
            let dy = point.y - center.y;
            dx.mul_add(dx, dy * dy) <= radius * radius
        }
        ClipShape::Ellipse { center, radii } => {
            if radii.width <= 0.0 || radii.height <= 0.0 {
                return false;
            }
            let dx = (point.x - center.x) / radii.width;
            let dy = (point.y - center.y) / radii.height;
            dx.mul_add(dx, dy * dy) <= 1.0
        }
        ClipShape::Polygon {
            points,
            count,
            fill_rule,
        } => point_in_clip_polygon(&points, usize::from(count), fill_rule, point),
    }
}

fn point_in_clip_polygon(
    points: &[PhysicalPoint],
    count: usize,
    fill_rule: ClipFillRule,
    point: PhysicalPoint,
) -> bool {
    if count < 3 {
        return false;
    }
    let mut inside = false;
    let mut winding = 0_i32;
    for index in 0..count {
        let first = points[index];
        let second = points[(index + 1) % count];
        if (first.y > point.y) != (second.y > point.y) {
            let crossing =
                (second.x - first.x) * (point.y - first.y) / (second.y - first.y) + first.x;
            if point.x < crossing {
                inside = !inside;
            }
        }
        let orientation =
            (second.x - first.x) * (point.y - first.y) - (point.x - first.x) * (second.y - first.y);
        if second.y > first.y && orientation > 0.0 {
            winding += 1;
        } else if second.y < first.y && orientation < 0.0 {
            winding -= 1;
        }
    }
    match fill_rule {
        ClipFillRule::EvenOdd => inside,
        ClipFillRule::NonZero => winding != 0,
    }
}

/// A clip built purely from axis-aligned rects, reduced to the bounds that
/// decide a pixel cell's coverage.
///
/// Intersecting the half-open rects once turns the sixteen sampled containment
/// tests of [`clip_coverage`] into four comparisons. Paint loops reduce the
/// clip once per call and answer every pixel from these bounds, so the
/// reduction is not repeated for each of a surface's pixels.
#[derive(Clone, Copy, Debug)]
struct RectCellClip {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl RectCellClip {
    /// The reduction of `clip`, or `None` when a rounded shape needs sampling.
    fn of(clip: &ClipRegion) -> Option<Self> {
        let reduced = clip.reduction?;
        reduced.rounded.is_none().then_some(reduced.rects)
    }

    /// The coverage [`clip_coverage`] gives the centre of pixel `(x, y)`.
    fn coverage(self, x: u32, y: u32) -> f32 {
        let cell_x = pixel_cell(x);
        let cell_y = pixel_cell(y);
        let inside = cell_x >= self.left
            && cell_x < self.right
            && cell_y >= self.top
            && cell_y < self.bottom;
        if inside { 1.0 } else { 0.0 }
    }

    /// Glyph masks quantize their origin to the nearest physical pixel.
    /// Test the same pixel centre against a rectangular clip so a mask
    /// starting at a fractional top or left edge is not clipped one row
    /// or column later than its raster origin.
    fn glyph_coverage(self, x: u32, y: u32) -> f32 {
        let x = u32_to_f32(x) + 0.5;
        let y = u32_to_f32(y) + 0.5;
        let inside = x >= self.left && x < self.right && y >= self.top && y < self.bottom;
        if inside { 1.0 } else { 0.0 }
    }

    /// Whether the pixel cell is wholly inside, wholly outside, or straddling
    /// the rectangle. A mixed clip can answer interior and exterior cells
    /// without sampling.
    fn relation(self, x: u32, y: u32) -> CellRelation {
        let left = u32_to_f32(x);
        let top = u32_to_f32(y);
        let right = left + 1.0;
        let bottom = top + 1.0;
        if right <= self.left || left >= self.right || bottom <= self.top || top >= self.bottom {
            CellRelation::Outside
        } else if left >= self.left
            && right <= self.right
            && top >= self.top
            && bottom <= self.bottom
        {
            CellRelation::Inside
        } else {
            CellRelation::Partial
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CellRelation {
    Inside,
    Outside,
    Partial,
}

/// Reduce a clip made of axis-aligned rectangles and at most one rounded
/// rectangle.
///
/// A card or a carousel commonly intersects the viewport rectangle with one
/// rounded container, which produced two shapes and forced every pixel of a
/// full-viewport background through the sixteen-sample path. The reduction
/// lets the interior of that clip answer from the rounded rectangle's own
/// branch and the edges alone fall back to sampling.
fn clip_shapes_are_rects_or_rounded(clip: &ClipRegion) -> bool {
    clip.shapes[..clip.shape_count]
        .iter()
        .all(|shape| matches!(shape, ClipShape::Rect(_) | ClipShape::RoundedRect { .. }))
}

/// Precompute the common clip conjunction once, at the clip-stack boundary,
/// rather than walking the clip shapes and normalizing radii for each pixel.
#[derive(Clone, Copy, Debug)]
struct ClipCellReduction {
    rects: RectCellClip,
    rounded: Option<PreparedRoundedCell>,
}

impl ClipCellReduction {
    fn from_shapes(clip: &ClipRegion) -> Option<Self> {
        let mut rects = RectCellClip {
            left: f32::MIN,
            top: f32::MIN,
            right: f32::MAX,
            bottom: f32::MAX,
        };
        let mut rounded = None;
        for (index, shape) in clip.shapes[..clip.shape_count].iter().enumerate() {
            match *shape {
                ClipShape::Rect(rect) => {
                    rects.left = rects.left.max(rect.origin.x);
                    rects.right = rects.right.min(rect.right());
                    rects.top = rects.top.max(rect.origin.y);
                    rects.bottom = rects.bottom.min(rect.bottom());
                }
                ClipShape::RoundedRect { rect, radii } => {
                    if rounded.is_some() {
                        return None;
                    }
                    rounded = Some(PreparedRoundedCell {
                        rect,
                        radii: clip.normalized_radii[index],
                        radius: max_corner_radius(clip.normalized_radii[index]),
                        original_radius: max_corner_radius(radii),
                    });
                }
                _ => return None,
            }
        }
        Some(Self { rects, rounded })
    }
}

/// The pixel cell the centre sample `index + 0.5` floors into, as a float.
fn pixel_cell(index: u32) -> f32 {
    // Below 2^23 the centre is exact in f32 and floors back to `index`, so the
    // software floor is skipped on the paint path.
    if index < 1 << 23 {
        u32_to_f32(index)
    } else {
        (u32_to_f32(index) + 0.5).floor()
    }
}

/// The coverage of pixel `(x, y)` under `clip`, with a rect-only clip answered
/// from its reduction made once by the caller. Equal to `clip_coverage` at the
/// pixel centre.
fn pixel_coverage(clip: Option<&ClipRegion>, rect: Option<RectCellClip>, x: u32, y: u32) -> f32 {
    match (clip, rect) {
        (None, _) => 1.0,
        (Some(_), Some(rect)) => rect.coverage(x, y),
        (Some(clip), None) => {
            // An axis-aligned rectangle intersected with one rounded box is the
            // common clip for a card or a carousel slide inside the viewport.
            // Cells wholly inside the rectangles take the rounded rectangle's
            // own reduction; only its edge band is sampled.
            if let Some(ClipCellReduction {
                rects,
                rounded: Some(rounded),
            }) = clip.reduction
            {
                match rects.relation(x, y) {
                    CellRelation::Outside => return 0.0,
                    CellRelation::Inside => {
                        return rounded.coverage(x, y);
                    }
                    CellRelation::Partial => {}
                }
            }
            // A single rounded rectangle is the common clip for a card or an
            // image with a border radius. Its 16 samples factor into two axis
            // tests away from the corner arcs, and the exact rounded helper
            // already implements that reduction.
            if clip.shape_count == 1 {
                match clip.shapes[0] {
                    ClipShape::Rect(rect) => rect_cell_coverage(rect, x, y),
                    ClipShape::RoundedRect { rect, radii } => {
                        rounded_rect_cell_coverage(rect, radii, x, y)
                    }
                    _ => clip_coverage(Some(clip), u32_to_f32(x) + 0.5, u32_to_f32(y) + 0.5),
                }
            } else {
                clip_coverage(Some(clip), u32_to_f32(x) + 0.5, u32_to_f32(y) + 0.5)
            }
        }
    }
}

fn clip_coverage(clip: Option<&ClipRegion>, x: f32, y: f32) -> f32 {
    let Some(clip) = clip else { return 1.0 };
    // Fast path: a clip built purely from axis-aligned rects. All sixteen
    // samples of one pixel cell share the same floor, so every sample agrees
    // with every other and coverage is exactly 0.0 or 1.0.
    if let Some(rect) = RectCellClip::of(clip) {
        let cell_x = x.floor();
        let cell_y = y.floor();
        let inside = cell_x >= rect.left
            && cell_x < rect.right
            && cell_y >= rect.top
            && cell_y < rect.bottom;
        return if inside { 1.0 } else { 0.0 };
    }
    let base_x = x.floor();
    let base_y = y.floor();
    let lo = PhysicalPoint {
        x: base_x + CELL_SAMPLES[0],
        y: base_y + CELL_SAMPLES[0],
    };
    let hi = PhysicalPoint {
        x: base_x + CELL_SAMPLES[3],
        y: base_y + CELL_SAMPLES[3],
    };
    let mut mask = u16::MAX;
    for (index, shape) in clip.shapes[..clip.shape_count].iter().enumerate() {
        // Test each shape against the same 16 points as the reference path.
        // A whole cell on the straight portion of a rounded clip requires
        // no point tests; intersect masks only at boundaries.
        if let ClipShape::Rect(rect) | ClipShape::RoundedRect { rect, .. } = *shape {
            if rect.size.width <= 0.0
                || rect.size.height <= 0.0
                || hi.x < rect.origin.x
                || hi.y < rect.origin.y
                || lo.x >= rect.right()
                || lo.y >= rect.bottom()
            {
                return 0.0;
            }
            if lo.x >= rect.origin.x
                && lo.y >= rect.origin.y
                && hi.x < rect.right()
                && hi.y < rect.bottom()
            {
                let radius = if matches!(shape, ClipShape::Rect(_)) {
                    0.0
                } else {
                    max_corner_radius(clip.normalized_radii[index])
                };
                if (lo.x >= rect.origin.x + radius && hi.x < rect.right() - radius)
                    || (lo.y >= rect.origin.y + radius && hi.y < rect.bottom() - radius)
                {
                    continue;
                }
            }
        }
        let mut remaining = mask;
        while remaining != 0 {
            let bit = remaining.trailing_zeros() as usize;
            let point = PhysicalPoint {
                x: base_x + CELL_SAMPLES[bit % 4],
                y: base_y + CELL_SAMPLES[bit / 4],
            };
            let inside = match *shape {
                ClipShape::RoundedRect { rect, .. } => {
                    point_in_normalized_rounded_rect(rect, clip.normalized_radii[index], point)
                }
                _ => clip_shape_contains(*shape, point),
            };
            if !inside {
                mask &= !(1 << bit);
            }
            remaining &= remaining - 1;
        }
        if mask == 0 {
            return 0.0;
        }
    }
    u32_to_f32(mask.count_ones()) / 16.0
}

/// The 16 sample positions of one pixel cell, as fractions of the cell.
const CELL_SAMPLES: [f32; 4] = [0.125, 0.375, 0.625, 0.875];

fn max_corner_radius(radii: CornerRadii) -> f32 {
    radii
        .top_left
        .max(radii.top_right)
        .max(radii.bottom_right)
        .max(radii.bottom_left)
}

/// How many of the four cell sample columns fall inside `[low, high)`.
fn axis_sample_count(index: u32, low: f32, high: f32) -> u32 {
    let base = u32_to_f32(index);
    let mut count = 0_u32;
    for sample in CELL_SAMPLES {
        let value = base + sample;
        if value >= low && value < high {
            count += 1;
        }
    }
    count
}

/// The exact 16-sample coverage of an axis-aligned rectangle over one pixel
/// cell. The samples are a Cartesian product, so the two axes factor.
fn rect_cell_coverage(rect: PhysicalRect, x: u32, y: u32) -> f32 {
    if rect.size.width <= 0.0 || rect.size.height <= 0.0 {
        return 0.0;
    }
    let columns = axis_sample_count(x, rect.origin.x, rect.right());
    if columns == 0 {
        return 0.0;
    }
    let rows = axis_sample_count(y, rect.origin.y, rect.bottom());
    u32_to_f32(columns * rows) / 16.0
}

/// Whether every sample of the cell is inside `rect` inset by `margin`.
fn cell_inside_inset(rect: PhysicalRect, margin: f32, x: u32, y: u32) -> bool {
    if rect.size.width <= 0.0 || rect.size.height <= 0.0 {
        return false;
    }
    let x_origin = u32_to_f32(x);
    let y_origin = u32_to_f32(y);
    x_origin >= rect.origin.x + margin
        && x_origin + 1.0 <= rect.right() - margin
        && y_origin >= rect.origin.y + margin
        && y_origin + 1.0 <= rect.bottom() - margin
}

/// Whether every sample of the cell is outside `rect`.
fn cell_outside(rect: PhysicalRect, x: u32, y: u32) -> bool {
    let x_origin = u32_to_f32(x);
    let y_origin = u32_to_f32(y);
    x_origin + 1.0 <= rect.origin.x
        || x_origin >= rect.right()
        || y_origin + 1.0 <= rect.origin.y
        || y_origin >= rect.bottom()
}

/// The 16-sample coverage of a rounded rectangle over one pixel cell.
///
/// A cell outside the corner bands is an axis-aligned rectangle test, which
/// factors into eight comparisons. Only the few cells that straddle a corner
/// arc pay for point sampling.
#[derive(Clone, Copy, Debug)]
struct PreparedRoundedCell {
    rect: PhysicalRect,
    radii: CornerRadii,
    radius: f32,
    original_radius: f32,
}

impl PreparedRoundedCell {
    fn new(rect: PhysicalRect, radii: CornerRadii) -> Self {
        let normalized = normalize_radii(radii, rect);
        Self {
            rect,
            radii: normalized,
            radius: max_corner_radius(normalized),
            original_radius: max_corner_radius(radii),
        }
    }

    fn coverage(self, x: u32, y: u32) -> f32 {
        let rect = self.rect;
        if rect.size.width <= 0.0 || rect.size.height <= 0.0 {
            return 0.0;
        }
        if self.original_radius <= 0.0 {
            return rect_cell_coverage(rect, x, y);
        }
        if cell_inside_inset(rect, self.original_radius, x, y) {
            return 1.0;
        }
        if cell_outside(rect, x, y) {
            return 0.0;
        }
        let x_origin = u32_to_f32(x);
        let y_origin = u32_to_f32(y);
        // The four corner tests depend on both axes. If all four sample
        // columns OR all four sample rows lie between the corner bands,
        // none can reach a corner, including a partially covered long edge.
        // Use the same representable sample positions as the point oracle.
        let lo_x = x_origin + CELL_SAMPLES[0];
        let hi_x = x_origin + CELL_SAMPLES[3];
        let lo_y = y_origin + CELL_SAMPLES[0];
        let hi_y = y_origin + CELL_SAMPLES[3];
        if (lo_x >= rect.origin.x + self.radius && hi_x < rect.right() - self.radius)
            || (lo_y >= rect.origin.y + self.radius && hi_y < rect.bottom() - self.radius)
        {
            if lo_x >= rect.origin.x
                && hi_x < rect.right()
                && lo_y >= rect.origin.y
                && hi_y < rect.bottom()
            {
                return 1.0;
            }
            return rect_cell_coverage(rect, x, y);
        }
        let mut covered = 0_u32;
        for sample_y in CELL_SAMPLES {
            for sample_x in CELL_SAMPLES {
                if point_in_normalized_rounded_rect(
                    rect,
                    self.radii,
                    PhysicalPoint {
                        x: x_origin + sample_x,
                        y: y_origin + sample_y,
                    },
                ) {
                    covered += 1;
                }
            }
        }
        u32_to_f32(covered) / 16.0
    }
}

fn rounded_rect_cell_coverage(rect: PhysicalRect, radii: CornerRadii, x: u32, y: u32) -> f32 {
    PreparedRoundedCell::new(rect, radii).coverage(x, y)
}

/// The 16-sample coverage of the ring between `outer` and `inner`.
fn rounded_ring_cell_coverage(
    outer: PhysicalRect,
    outer_radii: CornerRadii,
    inner: PhysicalRect,
    inner_radii: CornerRadii,
    x: u32,
    y: u32,
) -> f32 {
    let outer_coverage = rounded_rect_cell_coverage(outer, outer_radii, x, y);
    if outer_coverage <= 0.0 {
        return 0.0;
    }
    let inner_coverage = rounded_rect_cell_coverage(inner, inner_radii, x, y);
    // The inner shape lies inside the outer one. When either boundary covers
    // the whole cell, the other one alone answers the ring without sampling
    // both predicates together.
    if outer_coverage >= 1.0 {
        return (1.0 - inner_coverage).max(0.0);
    }
    if inner_coverage <= 0.0 {
        return outer_coverage;
    }
    let x_origin = u32_to_f32(x);
    let y_origin = u32_to_f32(y);
    let mut covered = 0_u32;
    for sample_y in CELL_SAMPLES {
        for sample_x in CELL_SAMPLES {
            let point = PhysicalPoint {
                x: x_origin + sample_x,
                y: y_origin + sample_y,
            };
            if point_in_rounded_rect(outer, outer_radii, point)
                && !point_in_rounded_rect(inner, inner_radii, point)
            {
                covered += 1;
            }
        }
    }
    u32_to_f32(covered) / 16.0
}

fn border_edge_at(rect: PhysicalRect, border: &BorderPaint, point: PhysicalPoint) -> Option<usize> {
    let distances = [
        point.y - rect.origin.y,
        rect.right() - point.x,
        rect.bottom() - point.y,
        point.x - rect.origin.x,
    ];
    let widths = [
        border.widths.top,
        border.widths.right,
        border.widths.bottom,
        border.widths.left,
    ];
    (0..4)
        .filter(|&index| {
            widths[index] > 0.0
                && matches!(border.styles[index], BorderStyle::Solid)
                && distances[index] >= 0.0
        })
        .min_by(|&first, &second| {
            let first_ratio = distances[first] / widths[first];
            let second_ratio = distances[second] / widths[second];
            first_ratio.total_cmp(&second_ratio)
        })
}

fn expanded_rect(rect: PhysicalRect, amount: f32) -> PhysicalRect {
    PhysicalRect::new(
        rect.origin.x - amount,
        rect.origin.y - amount,
        (rect.size.width + amount * 2.0).max(0.0),
        (rect.size.height + amount * 2.0).max(0.0),
    )
}

fn shifted_rect(rect: PhysicalRect, offset: PhysicalPoint, spread: f32) -> PhysicalRect {
    PhysicalRect::new(
        rect.origin.x + offset.x - spread,
        rect.origin.y + offset.y - spread,
        (rect.size.width + spread * 2.0).max(0.0),
        (rect.size.height + spread * 2.0).max(0.0),
    )
}

fn shifted_radii(radii: CornerRadii, shape: PhysicalRect, spread: f32, inset: bool) -> CornerRadii {
    if !inset && spread > 0.0 {
        let radii = normalize_radii(radii, shape);
        return CornerRadii {
            top_left: outset_adjusted_radius(shape.size, radii.top_left, spread),
            top_right: outset_adjusted_radius(shape.size, radii.top_right, spread),
            bottom_right: outset_adjusted_radius(shape.size, radii.bottom_right, spread),
            bottom_left: outset_adjusted_radius(shape.size, radii.bottom_left, spread),
        };
    }
    CornerRadii {
        top_left: (radii.top_left + spread).max(0.0),
        top_right: (radii.top_right + spread).max(0.0),
        bottom_right: (radii.bottom_right + spread).max(0.0),
        bottom_left: (radii.bottom_left + spread).max(0.0),
    }
}

fn distance_to_rect(rect: PhysicalRect, point: PhysicalPoint) -> f32 {
    let horizontal = if point.x < rect.origin.x {
        rect.origin.x - point.x
    } else if point.x > rect.right() {
        point.x - rect.right()
    } else {
        0.0
    };
    let vertical = if point.y < rect.origin.y {
        rect.origin.y - point.y
    } else if point.y > rect.bottom() {
        point.y - rect.bottom()
    } else {
        0.0
    };
    (horizontal * horizontal + vertical * vertical).sqrt()
}

fn distance_to_rect_edge(rect: PhysicalRect, point: PhysicalPoint) -> f32 {
    (point.x - rect.origin.x)
        .min(rect.right() - point.x)
        .min(point.y - rect.origin.y)
        .min(rect.bottom() - point.y)
        .max(0.0)
}

fn distance_inside_to_rounded_edge(
    rect: PhysicalRect,
    radii: CornerRadii,
    point: PhysicalPoint,
) -> f32 {
    if !point_in_rounded_rect(rect, radii, point) {
        return 0.0;
    }
    let radii = normalize_radii(radii, rect);
    let (center_x, center_y, radius) = if point.x < rect.origin.x + radii.top_left
        && point.y < rect.origin.y + radii.top_left
    {
        (
            rect.origin.x + radii.top_left,
            rect.origin.y + radii.top_left,
            radii.top_left,
        )
    } else if point.x >= rect.right() - radii.top_right && point.y < rect.origin.y + radii.top_right
    {
        (
            rect.right() - radii.top_right,
            rect.origin.y + radii.top_right,
            radii.top_right,
        )
    } else if point.x >= rect.right() - radii.bottom_right
        && point.y >= rect.bottom() - radii.bottom_right
    {
        (
            rect.right() - radii.bottom_right,
            rect.bottom() - radii.bottom_right,
            radii.bottom_right,
        )
    } else if point.x < rect.origin.x + radii.bottom_left
        && point.y >= rect.bottom() - radii.bottom_left
    {
        (
            rect.origin.x + radii.bottom_left,
            rect.bottom() - radii.bottom_left,
            radii.bottom_left,
        )
    } else {
        return distance_to_rect_edge(rect, point);
    };
    if radius <= 0.0 {
        distance_to_rect_edge(rect, point)
    } else {
        radius - ((point.x - center_x).powi(2) + (point.y - center_y).powi(2)).sqrt()
    }
}

fn distance_to_rounded_rect(rect: PhysicalRect, radii: CornerRadii, point: PhysicalPoint) -> f32 {
    if point_in_rounded_rect(rect, radii, point) {
        return 0.0;
    }
    let radii = normalize_radii(radii, rect);
    let top_left = radii.top_left;
    let top_right = radii.top_right;
    let bottom_right = radii.bottom_right;
    let bottom_left = radii.bottom_left;
    let corner = if point.x < rect.origin.x + top_left && point.y < rect.origin.y + top_left {
        Some((rect.origin.x + top_left, rect.origin.y + top_left, top_left))
    } else if point.x >= rect.right() - top_right && point.y < rect.origin.y + top_right {
        Some((
            rect.right() - top_right,
            rect.origin.y + top_right,
            top_right,
        ))
    } else if point.x >= rect.right() - bottom_right && point.y >= rect.bottom() - bottom_right {
        Some((
            rect.right() - bottom_right,
            rect.bottom() - bottom_right,
            bottom_right,
        ))
    } else if point.x < rect.origin.x + bottom_left && point.y >= rect.bottom() - bottom_left {
        Some((
            rect.origin.x + bottom_left,
            rect.bottom() - bottom_left,
            bottom_left,
        ))
    } else {
        None
    };
    if let Some((center_x, center_y, radius)) = corner
        && radius > 0.0
    {
        return ((point.x - center_x).powi(2) + (point.y - center_y).powi(2)).sqrt() - radius;
    }
    distance_to_rect(rect, point)
}

struct RoundedShape {
    rect: PhysicalRect,
    radii: CornerRadii,
}

/// A rounded rectangle with its radii already normalized against its own
/// bounds.
///
/// Box shadows evaluate a signed distance for every mask pixel. Hoisting the
/// radius normalization out of that loop keeps interior pixels to one distance
/// evaluation instead of one point-in-shape plus two distance evaluations.
#[derive(Clone, Copy)]
struct PreparedRoundedShape {
    rect: PhysicalRect,
    radii: CornerRadii,
    rounded: bool,
}

impl PreparedRoundedShape {
    fn new(rect: PhysicalRect, radii: CornerRadii) -> Self {
        let radii = normalize_radii(radii, rect);
        Self {
            rect,
            radii,
            rounded: radii.top_left > 0.0
                || radii.top_right > 0.0
                || radii.bottom_right > 0.0
                || radii.bottom_left > 0.0,
        }
    }

    /// Signed Euclidean distance from `point` to the rounded boundary:
    /// positive inside the shape and negative outside it.
    fn signed_distance(&self, point: PhysicalPoint) -> f32 {
        let rect = self.rect;
        let radii = self.radii;
        let corner = if !self.rounded {
            None
        } else if point.x < rect.origin.x + radii.top_left
            && point.y < rect.origin.y + radii.top_left
        {
            Some((
                rect.origin.x + radii.top_left,
                rect.origin.y + radii.top_left,
                radii.top_left,
            ))
        } else if point.x >= rect.right() - radii.top_right
            && point.y < rect.origin.y + radii.top_right
        {
            Some((
                rect.right() - radii.top_right,
                rect.origin.y + radii.top_right,
                radii.top_right,
            ))
        } else if point.x >= rect.right() - radii.bottom_right
            && point.y >= rect.bottom() - radii.bottom_right
        {
            Some((
                rect.right() - radii.bottom_right,
                rect.bottom() - radii.bottom_right,
                radii.bottom_right,
            ))
        } else if point.x < rect.origin.x + radii.bottom_left
            && point.y >= rect.bottom() - radii.bottom_left
        {
            Some((
                rect.origin.x + radii.bottom_left,
                rect.bottom() - radii.bottom_left,
                radii.bottom_left,
            ))
        } else {
            None
        };
        if let Some((center_x, center_y, radius)) = corner
            && radius > 0.0
        {
            return radius - (point.x - center_x).hypot(point.y - center_y);
        }
        let left = point.x - rect.origin.x;
        let top = point.y - rect.origin.y;
        let right = rect.right() - point.x;
        let bottom = rect.bottom() - point.y;
        if left >= 0.0 && top >= 0.0 && right >= 0.0 && bottom >= 0.0 {
            left.min(top).min(right).min(bottom)
        } else {
            -distance_to_rect(rect, point)
        }
    }

    /// Coverage of one pixel square.
    ///
    /// Interior and exterior pixels use the signed distance at the pixel
    /// center. Only pixels within a pixel of the boundary pay for the 4x4
    /// sample grid that matches the rest of the rasterizer's antialiasing.
    fn coverage(&self, x: i64, y: i64) -> f32 {
        let x = i64_to_f32(x);
        let y = i64_to_f32(y);
        let distance = self.signed_distance(PhysicalPoint {
            x: x + 0.5,
            y: y + 0.5,
        });
        if distance >= 0.75 {
            return 1.0;
        }
        if distance <= -0.75 {
            return 0.0;
        }
        let samples = [0.125_f32, 0.375, 0.625, 0.875];
        let mut covered = 0_u32;
        for sample_y in samples {
            for sample_x in samples {
                if self.signed_distance(PhysicalPoint {
                    x: x + sample_x,
                    y: y + sample_y,
                }) >= 0.0
                {
                    covered += 1;
                }
            }
        }
        u32_to_f32(covered) / 16.0
    }
}

fn box_shadow_alpha(
    shape: &RoundedShape,
    shadow: &RoundedShape,
    blur: f32,
    inset: bool,
    point: PhysicalPoint,
) -> f32 {
    if inset {
        if !point_in_rounded_rect(shape.rect, shape.radii, point) || blur <= 0.0 {
            return 0.0;
        }
        return (1.0 - distance_inside_to_rounded_edge(shadow.rect, shadow.radii, point) / blur)
            .clamp(0.0, 1.0)
            .powi(2);
    }
    let distance = distance_to_rounded_rect(shadow.rect, shadow.radii, point);
    if distance <= 0.0 {
        return 0.0;
    }
    if blur <= 0.0 {
        1.0
    } else {
        (1.0 - distance / blur).clamp(0.0, 1.0).powi(2)
    }
}

fn box_shadow_coverage(
    shape: &RoundedShape,
    shadow: &RoundedShape,
    blur: f32,
    inset: bool,
    x: f32,
    y: f32,
) -> f32 {
    let samples = [0.125_f32, 0.375, 0.625, 0.875];
    let mut alpha = 0.0;
    for sample_y in samples {
        for sample_x in samples {
            alpha += box_shadow_alpha(
                shape,
                shadow,
                blur,
                inset,
                PhysicalPoint {
                    x: x.floor() + sample_x,
                    y: y.floor() + sample_y,
                },
            );
        }
    }
    alpha / 16.0
}

/// Number of pixels in one box-shadow coverage mask, capped so a pathological
/// shadow cannot allocate without bound. Masks larger than this fall back to
/// the bounded analytic path.
const MAX_BOX_SHADOW_MASK_PIXELS: usize = 16 * 1024 * 1024;

// Keep the reusable coverage masks small and bounded independently of the
// transient blur scratch memory. No decoded images or page state are retained.
const BOX_SHADOW_CACHE_BYTES: usize = 8 * 1024 * 1024;
const BOX_SHADOW_CACHE_ENTRIES: usize = 64;
const BOX_SHADOW_CACHE_MASK_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct BoxShadowMaskKey {
    geometry: [u32; 8],
    mask_origin: (i64, i64),
    dimensions: (usize, usize),
    radius: usize,
    inset: bool,
    translated: bool,
}

impl BoxShadowMaskKey {
    fn new(
        shape: &PreparedRoundedShape,
        origin: (i64, i64),
        dimensions: (usize, usize),
        radius: usize,
        inset: bool,
    ) -> Self {
        const LIMIT: i64 = 65_536;
        let rect = shape.rect;
        let radii = shape.radii;
        let values = [
            rect.origin.x,
            rect.origin.y,
            rect.size.width,
            rect.size.height,
            radii.top_left,
            radii.top_right,
            radii.bottom_right,
            radii.bottom_left,
            rect.right(),
            rect.bottom(),
        ];
        // Only normalize translation when the original floating-point
        // computations stay exact on the 1/64 device-pixel grid. CSS layout
        // commonly uses this grid; 4x4 coverage points also lie on it.
        // With all inputs, edges, and mask samples inside +/-65536px,
        // their sums/differences fit exactly in the f32 mantissa. The same
        // corner-distance operands therefore reach hypot, regardless of
        // integral translation. Other geometry keeps its absolute key.
        let (left, top) = origin;
        let translated = (-LIMIT..=LIMIT).contains(&left)
            && (-LIMIT..=LIMIT).contains(&top)
            && i64::try_from(dimensions.0)
                .ok()
                .and_then(|n| left.checked_add(n))
                .is_some_and(|right| (-LIMIT..=LIMIT).contains(&right))
            && i64::try_from(dimensions.1)
                .ok()
                .and_then(|n| top.checked_add(n))
                .is_some_and(|bottom| (-LIMIT..=LIMIT).contains(&bottom))
            && values.iter().all(|value| {
                value.is_finite() && value.abs() <= 65_536.0 && (value * 64.0).fract() == 0.0
            });
        let (x, y, mask_origin) = if translated {
            (
                rect.origin.x - i64_to_f32(left),
                rect.origin.y - i64_to_f32(top),
                (0, 0),
            )
        } else {
            (rect.origin.x, rect.origin.y, origin)
        };
        Self {
            geometry: [
                x.to_bits(),
                y.to_bits(),
                rect.size.width.to_bits(),
                rect.size.height.to_bits(),
                radii.top_left.to_bits(),
                radii.top_right.to_bits(),
                radii.bottom_right.to_bits(),
                radii.bottom_left.to_bits(),
            ],
            mask_origin,
            dimensions,
            radius,
            inset,
            translated,
        }
    }
}

/// The straight portion between a rounded rectangle's corners has repeated
/// coverage along an axis. The three separable passes have support 3*radius
/// on each axis: retain that much identical input on either side of a single
/// representative cell and omit redundant cells in the middle. Every
/// intermediate convolution retains the same input and rounding, including
/// when both axes are compressed.
#[derive(Clone, Copy, Debug, Default)]
struct ShadowAxisPlan {
    pivot: usize,
    omitted: usize,
}

impl ShadowAxisPlan {
    fn for_rows(shape: &PreparedRoundedShape, top: i64, height: usize, radius: usize) -> Self {
        let rect = shape.rect;
        let radii = shape.radii;
        Self::for_span(
            rect.origin.y + radii.top_left.max(radii.top_right) + 2.0,
            rect.bottom() - radii.bottom_left.max(radii.bottom_right) - 2.0,
            top,
            height,
            radius,
        )
    }

    fn for_columns(shape: &PreparedRoundedShape, left: i64, width: usize, radius: usize) -> Self {
        let rect = shape.rect;
        let radii = shape.radii;
        Self::for_span(
            rect.origin.x + radii.top_left.max(radii.bottom_left) + 2.0,
            rect.right() - radii.top_right.max(radii.bottom_right) - 2.0,
            left,
            width,
            radius,
        )
    }

    fn for_span(first: f32, last: f32, origin: i64, length: usize, radius: usize) -> Self {
        if ![first, last]
            .iter()
            .all(|v| v.is_finite() && v.abs() <= 65_536.0)
        {
            return Self::default();
        }
        // Stay two physical pixels inside the straight edge, preserving AA
        // samples and the signed-distance fast path.
        let begin = usize::try_from(floor_to_i64(first.ceil()).saturating_sub(origin).max(0))
            .unwrap_or(usize::MAX)
            .min(length);
        let end = usize::try_from(floor_to_i64(last.floor()).saturating_sub(origin).max(0))
            .unwrap_or(usize::MAX)
            .min(length);
        let support = radius.saturating_mul(3);
        let keep = support.saturating_mul(2).saturating_add(1);
        let omit = end.saturating_sub(begin).saturating_sub(keep);
        if omit < 32 {
            return Self::default();
        }
        Self {
            pivot: begin + support,
            omitted: omit,
        }
    }

    fn retained_length(self, original_length: usize) -> usize {
        original_length - self.omitted
    }

    fn original_index(self, retained: usize) -> usize {
        if retained > self.pivot {
            retained + self.omitted
        } else {
            retained
        }
    }

    fn retained_index(self, original: usize) -> usize {
        if original <= self.pivot {
            original
        } else if original <= self.pivot + self.omitted {
            self.pivot
        } else {
            original - self.omitted
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct ShadowMaskPlan {
    rows: ShadowAxisPlan,
    columns: ShadowAxisPlan,
}

impl ShadowMaskPlan {
    fn for_shape(
        shape: &PreparedRoundedShape,
        origin: (i64, i64),
        dimensions: (usize, usize),
        radius: usize,
    ) -> Self {
        let rect = shape.rect;
        let radii = shape.radii;
        let values = [
            rect.origin.x,
            rect.origin.y,
            rect.right(),
            rect.bottom(),
            radii.top_left,
            radii.top_right,
            radii.bottom_left,
            radii.bottom_right,
        ];
        if !values.iter().all(|v| v.is_finite() && v.abs() <= 65_536.0)
            || rect.size.width <= 0.0
            || rect.size.height <= 0.0
        {
            return Self::default();
        }
        Self {
            rows: ShadowAxisPlan::for_rows(shape, origin.1, dimensions.1, radius),
            columns: ShadowAxisPlan::for_columns(shape, origin.0, dimensions.0, radius),
        }
    }

    fn dimensions(self, (width, height): (usize, usize)) -> (usize, usize) {
        (
            self.columns.retained_length(width),
            self.rows.retained_length(height),
        )
    }
}

#[derive(Debug)]
struct BoxShadowCoverageMask {
    pixels: Vec<u8>,
    width: usize,
    plan: ShadowMaskPlan,
}

impl BoxShadowCoverageMask {
    fn len(&self) -> usize {
        self.pixels.len()
    }
    fn row(&self, y: usize) -> Option<&[u8]> {
        let start = self.plan.rows.retained_index(y).checked_mul(self.width)?;
        self.pixels.get(start..start.checked_add(self.width)?)
    }
}

/// Paint a range of a compact row as contiguous edge slices plus the
/// representative middle alpha. The uncompressed path is a single slice.
fn paint_compact_shadow_row(
    destination: &mut [Color],
    row: &[u8],
    start: usize,
    columns: ShadowAxisPlan,
    table: &[FullCoverageAlpha; 256],
) {
    let end = start + destination.len();
    if columns.omitted == 0 || end <= columns.pivot {
        paint_full_shadow_row(destination, &row[start..end], table);
        return;
    }
    let before = columns.pivot.saturating_sub(start);
    let middle_end = columns.pivot + columns.omitted + 1;
    let middle = end.min(middle_end).saturating_sub(start + before);
    let (left, rest) = destination.split_at_mut(before);
    let (center, right) = rest.split_at_mut(middle);
    if !left.is_empty() {
        paint_full_shadow_row(left, &row[start..start + before], table);
    }
    if !center.is_empty() {
        let mask_alpha = row[columns.pivot];
        if mask_alpha != 0 {
            let alpha = &table[usize::from(mask_alpha)];
            for pixel in center {
                *pixel = if pixel.alpha == u8::MAX {
                    alpha.over_opaque(*pixel)
                } else {
                    blend(*pixel, alpha.source, 1.0)
                };
            }
        }
    }
    if !right.is_empty() {
        let first = columns.retained_index(start + before + middle);
        paint_full_shadow_row(right, &row[first..first + right.len()], table);
    }
}

#[derive(Default)]
struct BoxShadowMaskCache {
    entries: HashMap<BoxShadowMaskKey, Arc<BoxShadowCoverageMask>>,
    order: VecDeque<BoxShadowMaskKey>,
    bytes: usize,
}

impl BoxShadowMaskCache {
    fn insert(
        &mut self,
        key: BoxShadowMaskKey,
        mask: Arc<BoxShadowCoverageMask>,
    ) -> Arc<BoxShadowCoverageMask> {
        // Concurrent raster jobs may have completed an identical mask while
        // this job was building it outside the mutex.
        if let Some(existing) = self.entries.get(&key) {
            return Arc::clone(existing);
        }
        if mask.len() > BOX_SHADOW_CACHE_MASK_BYTES {
            return mask;
        }
        while self.entries.len() >= BOX_SHADOW_CACHE_ENTRIES
            || self.bytes.saturating_add(mask.len()) > BOX_SHADOW_CACHE_BYTES
        {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&old) {
                self.bytes = self.bytes.saturating_sub(evicted.len());
            }
        }
        self.bytes = self.bytes.saturating_add(mask.len());
        self.order.push_back(key);
        self.entries.insert(key, Arc::clone(&mask));
        mask
    }
}

static BOX_SHADOW_MASK_CACHE: OnceLock<Mutex<BoxShadowMaskCache>> = OnceLock::new();

fn make_box_shadow_mask(
    shape: &PreparedRoundedShape,
    key: BoxShadowMaskKey,
    origin: (i64, i64),
    control: Option<&dyn RasterControl>,
) -> Option<Arc<BoxShadowCoverageMask>> {
    if control.is_some_and(RasterControl::is_cancelled) {
        return None;
    }
    let (width, height) = key.dimensions;
    let plan = ShadowMaskPlan::for_shape(shape, origin, key.dimensions, key.radius);
    let (retained_width, retained_height) = plan.dimensions((width, height));
    let area = retained_width.checked_mul(retained_height)?;
    let cache = (area <= BOX_SHADOW_CACHE_MASK_BYTES)
        .then(|| BOX_SHADOW_MASK_CACHE.get_or_init(|| Mutex::new(BoxShadowMaskCache::default())));
    if let Some(cache) = cache
        && let Some(mask) = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .get(&key)
            .cloned()
    {
        return Some(mask);
    }
    let mask = build_box_shadow_mask(
        shape,
        origin,
        key.dimensions,
        key.radius,
        key.inset,
        plan,
        control,
    )?;
    let mask = Arc::new(mask);
    if control.is_some_and(RasterControl::is_cancelled) {
        return None;
    }
    Some(if let Some(cache) = cache {
        cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, mask)
    } else {
        mask
    })
}

#[allow(
    clippy::too_many_arguments,
    reason = "same shadow inputs, with a two-axis reuse plan"
)]
fn build_box_shadow_mask(
    shape: &PreparedRoundedShape,
    (left, top): (i64, i64),
    (width, height): (usize, usize),
    radius: usize,
    inset: bool,
    plan: ShadowMaskPlan,
    control: Option<&dyn RasterControl>,
) -> Option<BoxShadowCoverageMask> {
    let (width, height) = plan.dimensions((width, height));
    let mut mask = vec![0_u8; width.checked_mul(height)?];
    for y in 0..height {
        if control.is_some_and(RasterControl::is_cancelled) {
            return None;
        }
        let world_y = top + i64::try_from(plan.rows.original_index(y)).unwrap_or(i64::MAX);
        let row = y * width;
        for x in 0..width {
            let world_x = left + i64::try_from(plan.columns.original_index(x)).unwrap_or(i64::MAX);
            let coverage = shape.coverage(world_x, world_y);
            let coverage = if inset { 1.0 - coverage } else { coverage };
            mask[row + x] = clamped_rounded_u8(coverage * 255.0);
        }
    }
    if !blur_alpha_channel(&mut mask, width, height, radius, true, control) {
        return None;
    }
    Some(BoxShadowCoverageMask {
        pixels: mask,
        width,
        plan,
    })
}

/// Radius of each of the three box-blur passes used to approximate the
/// `box-shadow` Gaussian.
///
/// Three box filters of width `w` have variance `(w² − 1) / 4`. Matching the
/// CSS `sigma = blur / 2` therefore needs `w = sqrt(blur² + 1)`, or a radius
/// of `(w − 1) / 2`.
fn box_shadow_blur_radius(blur_radius: f32) -> usize {
    if !blur_radius.is_finite() || blur_radius <= 0.0 {
        return 0;
    }
    let box_width = blur_radius.mul_add(blur_radius, 1.0).sqrt();
    let radius = ((box_width - 1.0) / 2.0).round();
    usize::try_from(blur_radius_in_pixels(radius).max(0)).unwrap_or(0)
}

#[allow(
    clippy::too_many_lines,
    reason = "the mask build, blur, and composite steps share one bounds computation"
)]
fn paint_box_shadow(
    surface: &mut Surface,
    shadow: &BoxShadowPaint,
    offset: PhysicalPoint,
    clip: Option<&ClipRegion>,
    opaque_cover: Option<PixelBounds>,
    control: Option<&dyn RasterControl>,
) -> bool {
    let shape_rect = translate_rect(shadow.rect, offset);
    let shadow_rect = shifted_rect(shape_rect, shadow.offset, shadow.spread_radius);
    let shadow_radii = shifted_radii(shadow.radii, shape_rect, shadow.spread_radius, shadow.inset);
    let blur = shadow.blur_radius.max(0.0);
    let bounds = if shadow.inset {
        shape_rect
    } else {
        expanded_rect(shadow_rect, blur)
    };
    let Some(visible) = intersection(Some(bounds), clip.map_or(bounds, |c| c.rect)) else {
        return true;
    };
    let left = floor_to_u32(visible.origin.x);
    let top = floor_to_u32(visible.origin.y);
    let right = ceil_to_u32(visible.right().min(u32_to_f32(surface.width)));
    let bottom = ceil_to_u32(visible.bottom().min(u32_to_f32(surface.height)));
    if left >= right
        || top >= bottom
        || opaque_cover
            .is_some_and(|(l, r, t, b)| l <= left && r >= right && t <= top && b >= bottom)
    {
        return true;
    }
    let box_shape = PreparedRoundedShape::new(shape_rect, shadow.radii);
    let shadow_shape = PreparedRoundedShape::new(shadow_rect, shadow_radii);
    let radius = box_shadow_blur_radius(blur);
    if radius == 0 {
        return paint_box_shadow_exact(
            surface,
            shadow,
            &box_shape,
            &shadow_shape,
            (left, top, right, bottom),
            clip,
            control,
        );
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "the box-blur radius is clamped to MAX_BLUR_RADIUS before this conversion"
    )]
    let support = 3.0 * radius as f32;
    let surface_rect = PhysicalRect::new(
        0.0,
        0.0,
        u32_to_f32(surface.width),
        u32_to_f32(surface.height),
    );
    let Some(mask_region) = intersection(
        Some(expanded_rect(visible, support)),
        expanded_rect(surface_rect, support),
    ) else {
        return true;
    };
    // An outer shadow is only nonzero over its own damage bounds, so cropping
    // the mask there merely replaces the zero padding the blur would use. An
    // inset shadow needs the inverse mask outside the border box before it is
    // clipped to the border box during compositing.
    let mask_region = if shadow.inset {
        mask_region
    } else {
        let Some(mask_region) = intersection(Some(mask_region), bounds) else {
            return true;
        };
        mask_region
    };
    let mask_left = floor_to_i64(mask_region.origin.x);
    let mask_top = floor_to_i64(mask_region.origin.y);
    let mask_right = ceil_to_i64(mask_region.right());
    let mask_bottom = ceil_to_i64(mask_region.bottom());
    let Ok(mask_width) = usize::try_from(mask_right.saturating_sub(mask_left)) else {
        return true;
    };
    let Ok(mask_height) = usize::try_from(mask_bottom.saturating_sub(mask_top)) else {
        return true;
    };
    if mask_width == 0 || mask_height == 0 {
        return true;
    }
    let Some(area) = mask_width.checked_mul(mask_height) else {
        return paint_box_shadow_analytic(surface, shadow, offset, clip, control);
    };
    if area > MAX_BOX_SHADOW_MASK_PIXELS {
        return paint_box_shadow_analytic(surface, shadow, offset, clip, control);
    }

    let mask_origin = (mask_left, mask_top);
    let dimensions = (mask_width, mask_height);
    let key = BoxShadowMaskKey::new(&shadow_shape, mask_origin, dimensions, radius, shadow.inset);
    let Some(mask) = make_box_shadow_mask(&shadow_shape, key, mask_origin, control) else {
        return false;
    };

    let mask_height_i64 = i64::try_from(mask_height).unwrap_or(i64::MAX);
    let mask_width_i64 = i64::try_from(mask_width).unwrap_or(i64::MAX);
    let rect_clip = clip.and_then(RectCellClip::of);
    // The original opacity multiplication quantizes each mask sample to a
    // source alpha. Precompute exactly that conversion, and use the already
    // exhaustively verified integer blend where the destination is opaque.
    // Only fully covered cells of rectangular clips qualify; retain the
    // original sampled path for inset shadows and all other edges.
    let full_bounds = if shadow.inset {
        None
    } else if let Some(rect) = rect_clip {
        Some((
            left.max(ceil_to_u32(rect.left)),
            right.min(floor_to_u32(rect.right)),
            top.max(ceil_to_u32(rect.top)),
            bottom.min(floor_to_u32(rect.bottom)),
        ))
    } else if clip.is_none() {
        Some((left, right, top, bottom))
    } else {
        None
    };
    let full_bounds = full_bounds
        .filter(|(l, r, t, b)| r.saturating_sub(*l).saturating_mul(b.saturating_sub(*t)) >= 1024);
    let alpha_table: Option<[FullCoverageAlpha; 256]> = full_bounds.map(|_| {
        std::array::from_fn(|alpha| {
            FullCoverageAlpha::new(
                shadow
                    .color
                    .with_opacity(f32::from(u8::try_from(alpha).unwrap()) / 255.0),
            )
        })
    });
    for y in top..bottom {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        let mask_y = i64::from(y) - mask_top;
        if mask_y < 0 || mask_y >= mask_height_i64 {
            continue;
        }
        let Some(row) = mask.row(usize::try_from(mask_y).unwrap_or(0)) else {
            continue;
        };
        let spans = shadow_visible_spans(left, right, y, opaque_cover);
        for (span_left, span_right) in spans {
            if span_left >= span_right {
                continue;
            }
            let mut fast_range = (span_right, span_right);
            if let Some((fast_left, fast_right, fast_top, fast_bottom)) = full_bounds
                && y >= fast_top
                && y < fast_bottom
                && let Some(table) = &alpha_table
            {
                let first = fast_left
                    .max(span_left)
                    .max(u32::try_from(mask_left.max(0)).unwrap_or(u32::MAX));
                let last = fast_right
                    .min(span_right)
                    .min(u32::try_from(mask_right.max(0)).unwrap_or(u32::MAX));
                if first < last
                    && let (Some(mask_start), Some(mask_end)) = (
                        usize::try_from(i64::from(first) - mask_left).ok(),
                        usize::try_from(i64::from(last) - mask_left).ok(),
                    )
                    && mask_end <= mask_width
                    && let Some(dest_start) = surface.index(first, y)
                    && let Some(destination) = surface
                        .pixels
                        .get_mut(dest_start..dest_start + mask_end - mask_start)
                {
                    paint_compact_shadow_row(
                        destination,
                        row,
                        mask_start,
                        mask.plan.columns,
                        table,
                    );
                    fast_range = (first, last);
                }
            }
            for x in (span_left..fast_range.0).chain(fast_range.1..span_right) {
                let mask_x = i64::from(x) - mask_left;
                if mask_x < 0 || mask_x >= mask_width_i64 {
                    continue;
                }
                let Some(mask_alpha) = usize::try_from(mask_x)
                    .ok()
                    .and_then(|mask_x| row.get(mask.plan.columns.retained_index(mask_x)))
                    .copied()
                else {
                    continue;
                };
                let mut alpha = f32::from(mask_alpha) / 255.0;
                if shadow.inset {
                    alpha *= box_shape.coverage(i64::from(x), i64::from(y));
                }
                if alpha <= 0.0 {
                    continue;
                }
                let clip_alpha = pixel_coverage(clip, rect_clip, x, y);
                if clip_alpha <= 0.0 {
                    continue;
                }
                if let Some(index) = surface.index(x, y) {
                    surface.pixels[index] = blend(
                        surface.pixels[index],
                        shadow.color.with_opacity(alpha * clip_alpha),
                        1.0,
                    );
                }
            }
        }
    }
    true
}

/// At most two remaining horizontal spans after an opaque fill's proven
/// write rectangle is removed. Never widen the original shadow damage.
fn shadow_visible_spans(
    left: u32,
    right: u32,
    y: u32,
    cover: Option<PixelBounds>,
) -> [(u32, u32); 2] {
    if let Some((cover_left, cover_right, top, bottom)) = cover
        && y >= top
        && y < bottom
        && left < cover_right
        && right > cover_left
    {
        [
            (left, cover_left.clamp(left, right)),
            (cover_right.clamp(left, right), right),
        ]
    } else {
        [(left, right), (right, right)]
    }
}

fn paint_full_shadow_row(
    destination: &mut [Color],
    source: &[u8],
    alpha_table: &[FullCoverageAlpha; 256],
) {
    for (pixel, &mask_alpha) in destination.iter_mut().zip(source) {
        if mask_alpha != 0 {
            let alpha = &alpha_table[usize::from(mask_alpha)];
            *pixel = if pixel.alpha == u8::MAX {
                alpha.over_opaque(*pixel)
            } else {
                blend(*pixel, alpha.source, 1.0)
            };
        }
    }
}

/// Paints the exact rounded-shape coverage with no convolution. This is the
/// `blur-radius: 0` fast path, and it also covers radii too small for the
/// three-pass box approximation.
fn paint_box_shadow_exact(
    surface: &mut Surface,
    shadow: &BoxShadowPaint,
    box_shape: &PreparedRoundedShape,
    shadow_shape: &PreparedRoundedShape,
    (left, top, right, bottom): (u32, u32, u32, u32),
    clip: Option<&ClipRegion>,
    control: Option<&dyn RasterControl>,
) -> bool {
    let rect_clip = clip.and_then(RectCellClip::of);
    for y in top..bottom {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        for x in left..right {
            let mut alpha = shadow_shape.coverage(i64::from(x), i64::from(y));
            if shadow.inset {
                alpha = (1.0 - alpha) * box_shape.coverage(i64::from(x), i64::from(y));
            }
            if alpha <= 0.0 {
                continue;
            }
            let clip_alpha = pixel_coverage(clip, rect_clip, x, y);
            if clip_alpha <= 0.0 {
                continue;
            }
            if let Some(index) = surface.index(x, y) {
                surface.pixels[index] = blend(
                    surface.pixels[index],
                    shadow.color.with_opacity(alpha * clip_alpha),
                    1.0,
                );
            }
        }
    }
    true
}

/// Bounded analytic fallback used only when a coverage mask would exceed
/// [`MAX_BOX_SHADOW_MASK_PIXELS`]. The normal path above is the CSS blur model;
/// this path keeps pathological shadows from allocating without bound.
fn paint_box_shadow_analytic(
    surface: &mut Surface,
    shadow: &BoxShadowPaint,
    offset: PhysicalPoint,
    clip: Option<&ClipRegion>,
    control: Option<&dyn RasterControl>,
) -> bool {
    let shape_rect = translate_rect(shadow.rect, offset);
    let shadow_rect = shifted_rect(shape_rect, shadow.offset, shadow.spread_radius);
    let shadow_radii = shifted_radii(shadow.radii, shape_rect, shadow.spread_radius, shadow.inset);
    let blur = shadow.blur_radius.max(0.0);
    let bounds = if shadow.inset {
        shape_rect
    } else {
        expanded_rect(shadow_rect, blur)
    };
    let Some(visible) = intersection(Some(bounds), clip.map_or(bounds, |c| c.rect)) else {
        return true;
    };
    let left = floor_to_u32(visible.origin.x);
    let top = floor_to_u32(visible.origin.y);
    let right = ceil_to_u32(visible.right().min(u32_to_f32(surface.width)));
    let bottom = ceil_to_u32(visible.bottom().min(u32_to_f32(surface.height)));
    let shape = RoundedShape {
        rect: shape_rect,
        radii: shadow.radii,
    };
    let shadow_shape = RoundedShape {
        rect: shadow_rect,
        radii: shadow_radii,
    };
    let rect_clip = clip.and_then(RectCellClip::of);
    for y in top..bottom {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        for x in left..right {
            let point = PhysicalPoint {
                x: u32_to_f32(x) + 0.5,
                y: u32_to_f32(y) + 0.5,
            };
            let clip_alpha = pixel_coverage(clip, rect_clip, x, y);
            if clip_alpha <= 0.0 {
                continue;
            }
            let alpha =
                box_shadow_coverage(&shape, &shadow_shape, blur, shadow.inset, point.x, point.y);
            if alpha <= 0.0 {
                continue;
            }
            if let Some(index) = surface.index(x, y) {
                surface.pixels[index] = blend(
                    surface.pixels[index],
                    shadow.color.with_opacity(alpha * clip_alpha),
                    1.0,
                );
            }
        }
    }
    true
}

fn finite_non_negative(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

/// Source-over for the existing full-coverage row branch. Opaque destination
/// math is exact for each 8-bit channel; translucent destinations still use
/// the original float implementation (including its alpha denominator).
struct FullCoverageAlpha {
    source: Color,
    inverse: u16,
    weighted: [u16; 3],
}

impl FullCoverageAlpha {
    fn new(source: Color) -> Self {
        let alpha = u16::from(source.alpha);
        Self {
            source,
            inverse: 255 - alpha,
            weighted: [
                u16::from(source.red) * alpha,
                u16::from(source.green) * alpha,
                u16::from(source.blue) * alpha,
            ],
        }
    }

    #[inline]
    fn channel(&self, weighted_source: u16, destination: u8) -> u8 {
        // weighted_source + dst * inverse <= 65025. The exact nearest
        // integer quotient by 255 never has a half-integer tie; the +128
        // shift form equals (numerator + 127) / 255 for this whole range.
        let weighted = weighted_source + u16::from(destination) * self.inverse + 128;
        ((weighted + (weighted >> 8)) >> 8).to_le_bytes()[0]
    }

    #[inline]
    fn over_opaque(&self, destination: Color) -> Color {
        Color::rgb(
            self.channel(self.weighted[0], destination.red),
            self.channel(self.weighted[1], destination.green),
            self.channel(self.weighted[2], destination.blue),
        )
    }

    fn paint_row(&self, row: &mut [Color]) {
        for pixel in row {
            *pixel = if pixel.alpha == u8::MAX {
                self.over_opaque(*pixel)
            } else {
                blend(*pixel, self.source, 1.0)
            };
        }
    }
}

type PixelBounds = (u32, u32, u32, u32);

fn translated_clip_region(shape: ClipShape, offset: PhysicalPoint) -> ClipRegion {
    let bounds = translate_rect(clip_shape_bounds(shape), offset);
    let mut clip = ClipRegion::rect(bounds);
    clip.set_shape(0, translate_clip_shape(shape, offset));
    clip
}

fn solid_fill_bounds(
    rect: PhysicalRect,
    surface_width: u32,
    surface_height: u32,
    clip: Option<&ClipRegion>,
) -> Option<(PixelBounds, Option<RectCellClip>)> {
    if rect.size.width <= 0.0 || rect.size.height <= 0.0 {
        return None;
    }
    let rect = intersection(Some(rect), clip.map_or(rect, |c| c.rect))?;
    let rect_clip = clip.and_then(RectCellClip::of);
    let mut left = floor_to_u32(rect.origin.x);
    let mut top = floor_to_u32(rect.origin.y);
    let mut right = ceil_to_u32(rect.right().min(u32_to_f32(surface_width)));
    let mut bottom = ceil_to_u32(rect.bottom().min(u32_to_f32(surface_height)));
    if let Some(rect_clip) = rect_clip {
        left = left.max(floor_to_u32(rect_clip.left));
        top = top.max(floor_to_u32(rect_clip.top));
        right = right.min(ceil_to_u32(rect_clip.right));
        bottom = bottom.min(ceil_to_u32(rect_clip.bottom));
    }
    Some(((left, right, top, bottom), rect_clip))
}

/// Solid fills retain their usual pixel-snapped rectangular interior. At a
/// partially covered shaped clip, however, the primitive and clip must share
/// the same covered subpixel samples; filling the entire rounded clip cell
/// can paint where the two shapes never intersect.
fn solid_clip_coverage(
    rect: PhysicalRect,
    clip: Option<&ClipRegion>,
    rect_clip: Option<RectCellClip>,
    x: u32,
    y: u32,
) -> f32 {
    let coverage = pixel_coverage(clip, rect_clip, x, y);
    let Some(clip) = clip else { return coverage };
    if coverage <= 0.0 || coverage >= 1.0 || cell_inside_inset(rect, 0.0, x, y) {
        return coverage;
    }
    let mut samples = 0;
    for dy in CELL_SAMPLES {
        for dx in CELL_SAMPLES {
            let point = PhysicalPoint {
                x: u32_to_f32(x) + dx,
                y: u32_to_f32(y) + dy,
            };
            if point.x >= rect.origin.x
                && point.x < rect.right()
                && point.y >= rect.origin.y
                && point.y < rect.bottom()
                && clip.shapes[..clip.shape_count]
                    .iter()
                    .enumerate()
                    .all(|(i, shape)| match *shape {
                        ClipShape::RoundedRect { rect, .. } => {
                            point_in_normalized_rounded_rect(rect, clip.normalized_radii[i], point)
                        }
                        _ => clip_shape_contains(*shape, point),
                    })
            {
                samples += 1;
            }
        }
    }
    u32_to_f32(samples) / 16.0
}

fn fill_rect(
    surface: &mut Surface,
    rect: PhysicalRect,
    color: Color,
    clip: Option<&ClipRegion>,
    control: Option<&dyn RasterControl>,
) -> bool {
    if color.alpha == 0 || rect.size.width <= 0.0 || rect.size.height <= 0.0 {
        return true;
    }
    let Some(((left, right, top, bottom), rect_clip)) =
        solid_fill_bounds(rect, surface.width, surface.height, clip)
    else {
        return true;
    };
    let (fast_left, fast_right, fast_top, fast_bottom) =
        full_coverage_interior(clip, rect_clip, (left, right, top, bottom));
    let width = usize::try_from(surface.width).unwrap_or(usize::MAX);
    let alpha = (color.alpha != u8::MAX).then(|| FullCoverageAlpha::new(color));
    for y in fast_top..fast_bottom {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        let Some(start) = usize::try_from(y)
            .ok()
            .and_then(|row| row.checked_mul(width))
            .and_then(|row| row.checked_add(usize::try_from(fast_left).ok()?))
        else {
            continue;
        };
        let Some(end) = usize::try_from(y)
            .ok()
            .and_then(|row| row.checked_mul(width))
            .and_then(|row| row.checked_add(usize::try_from(fast_right).ok()?))
        else {
            continue;
        };
        let Some(row) = surface.pixels.get_mut(start..end) else {
            continue;
        };
        if let Some(alpha) = &alpha {
            alpha.paint_row(row);
        } else {
            row.fill(color);
        }
    }
    // The clip edge cells, plus everything when the clip is not rect-only.
    for y in top..bottom {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        let interior_row = y >= fast_top && y < fast_bottom;
        let (first_end, second_start) = if interior_row {
            (fast_left, fast_right)
        } else {
            (right, right)
        };
        for (start, end) in [(left, first_end), (second_start, right)] {
            for x in start..end {
                let coverage = solid_clip_coverage(rect, clip, rect_clip, x, y);
                if coverage <= 0.0 {
                    continue;
                }
                if let Some(index) = surface.index(x, y) {
                    surface.pixels[index] = blend(surface.pixels[index], color, coverage);
                }
            }
        }
    }
    true
}

/// The pixel-aligned rectangle every cell of which is fully covered by `clip`.
///
/// A rectangle clip answers coverage 0 or 1 per cell, and a clip made of
/// rectangles plus rounded rectangles keeps that property inside every rounded
/// corner's inset. Painting that interior as row slices is the difference
/// between a bounds check per pixel and a memory fill. Any other shape leaves
/// the interior empty, so the sampled edge path owns the whole paint rectangle.
fn full_coverage_interior(
    clip: Option<&ClipRegion>,
    rect_clip: Option<RectCellClip>,
    bounds: (u32, u32, u32, u32),
) -> (u32, u32, u32, u32) {
    let (left, right, top, bottom) = bounds;
    let Some(clip) = clip else {
        return bounds;
    };
    if rect_clip.is_some() {
        // The caller narrowed the sampled bounds to the clip; every cell in them
        // is fully covered.
        return bounds;
    }
    if !clip_shapes_are_rects_or_rounded(clip) {
        return (left, left, top, top);
    }
    let mut fast = bounds;
    for shape in &clip.shapes[..clip.shape_count] {
        match shape {
            ClipShape::Rect(shape_rect) => {
                fast.0 = fast.0.max(floor_to_u32(shape_rect.origin.x));
                fast.1 = fast.1.min(ceil_to_u32(shape_rect.right()));
                fast.2 = fast.2.max(floor_to_u32(shape_rect.origin.y));
                fast.3 = fast.3.min(ceil_to_u32(shape_rect.bottom()));
            }
            ClipShape::RoundedRect {
                rect: shape_rect,
                radii,
            } => {
                let radius = max_corner_radius(*radii);
                fast.0 = fast.0.max(floor_to_u32(shape_rect.origin.x));
                fast.1 = fast.1.min(ceil_to_u32(shape_rect.right()));
                fast.2 = fast.2.max(floor_to_u32(shape_rect.origin.y));
                fast.3 = fast.3.min(ceil_to_u32(shape_rect.bottom()));
                if radius > 0.0 {
                    fast.0 = fast.0.max(ceil_to_u32(shape_rect.origin.x + radius));
                    fast.1 = fast.1.min(ceil_to_u32(shape_rect.right() - radius));
                    fast.2 = fast.2.max(ceil_to_u32(shape_rect.origin.y + radius));
                    fast.3 = fast.3.min(ceil_to_u32(shape_rect.bottom() - radius));
                }
            }
            _ => return (left, left, top, top),
        }
    }
    // An inverted or out-of-range inset means there is no full-coverage
    // interior. Keeping the fast region empty rather than clipped also prevents
    // the two sampled edge ranges from overlapping and painting a pixel twice.
    let (fast_left, fast_right) = if fast.0 < fast.1 {
        (fast.0.min(right), fast.1.min(right))
    } else {
        (left, left)
    };
    let (fast_top, fast_bottom) = if fast.2 < fast.3 {
        (fast.2.min(bottom), fast.3.min(bottom))
    } else {
        (top, top)
    };
    (fast_left, fast_right, fast_top, fast_bottom)
}

/// A conservative intersection of fully covered rectangular interiors, each
/// inset by its original maximum corner radius. Only finite rect/rounded
/// clips may use this proof; every other cell uses the existing exact path.
#[derive(Clone, Copy)]
struct GradientClipInterior {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl GradientClipInterior {
    #[inline(never)]
    fn new(clip: Option<&ClipRegion>, rect_clip: Option<RectCellClip>) -> Option<Self> {
        let clip = clip?;
        // Pure rect and single rounded clips already have direct reductions.
        if rect_clip.is_some() || clip.shape_count < 2 {
            return None;
        }
        let mut bounds = Self {
            left: f32::MIN,
            top: f32::MIN,
            right: f32::MAX,
            bottom: f32::MAX,
        };
        for shape in &clip.shapes[..clip.shape_count] {
            let (rect, margin) = match *shape {
                ClipShape::Rect(rect) => (rect, 0.0),
                ClipShape::RoundedRect { rect, radii } => {
                    if ![
                        radii.top_left,
                        radii.top_right,
                        radii.bottom_left,
                        radii.bottom_right,
                    ]
                    .iter()
                    .all(|radius| radius.is_finite() && *radius >= 0.0)
                    {
                        return None;
                    }
                    // Normalization only shrinks nonnegative finite radii.
                    (rect, max_corner_radius(radii))
                }
                _ => return None,
            };
            if rect.size.width <= 0.0
                || rect.size.height <= 0.0
                || ![
                    rect.origin.x,
                    rect.origin.y,
                    rect.size.width,
                    rect.size.height,
                    rect.right(),
                    rect.bottom(),
                ]
                .iter()
                .all(|value| value.is_finite())
            {
                return None;
            }
            let left = rect.origin.x + margin;
            let top = rect.origin.y + margin;
            let right = rect.right() - margin;
            let bottom = rect.bottom() - margin;
            if ![left, top, right, bottom]
                .iter()
                .all(|value| value.is_finite())
            {
                return None;
            }
            bounds.left = bounds.left.max(left);
            bounds.top = bounds.top.max(top);
            bounds.right = bounds.right.min(right);
            bounds.bottom = bounds.bottom.min(bottom);
        }
        (bounds.left < bounds.right && bounds.top < bounds.bottom).then_some(bounds)
    }

    fn covers_x(self, x: u32) -> bool {
        // The old centre sample floors back to x below 2^23. Samples at
        // large coordinates can round up to x + 1, so the far edge is strict
        // (unlike a purely real-valued unit-cell inset).
        x < 1 << 23 && {
            let cell = u32_to_f32(x);
            cell >= self.left && cell + 1.0 < self.right
        }
    }

    fn covers_y(self, y: u32) -> bool {
        y < 1 << 23 && {
            let cell = u32_to_f32(y);
            cell >= self.top && cell + 1.0 < self.bottom
        }
    }

    fn covers(self, x: u32, y: u32) -> bool {
        self.covers_x(x) && self.covers_y(y)
    }

    #[inline(never)]
    fn paint(
        self,
        surface: &mut Surface,
        gradient: &LinearGradient,
        (left, right, top, bottom): (u32, u32, u32, u32),
        (start, direction_x, direction_y, length_squared): (PhysicalPoint, f32, f32, f32),
        clip: Option<&ClipRegion>,
        control: Option<&dyn RasterControl>,
    ) -> bool {
        // Entered only when the original RectCellClip reduction was absent.
        for y in top..bottom {
            if control.is_some_and(RasterControl::is_cancelled) {
                return false;
            }
            for x in left..right {
                let coverage = if self.covers(x, y) {
                    1.0
                } else {
                    pixel_coverage(clip, None, x, y)
                };
                if coverage <= 0.0 {
                    continue;
                }
                let point_x = u32_to_f32(x) + 0.5 - start.x;
                let point_y = u32_to_f32(y) + 0.5 - start.y;
                let progress = (point_x * direction_x + point_y * direction_y) / length_squared;
                let color = gradient_sample_at(
                    &gradient.stops,
                    progress,
                    gradient.repeating,
                    gradient.interpolation.as_deref().map(Vec::as_slice),
                );
                if let Some(index) = surface.index(x, y) {
                    surface.pixels[index] = color.over(surface.pixels[index], coverage);
                }
            }
        }
        if raster_profile_enabled() {
            let columns = (left..right).filter(|&x| self.covers_x(x)).count();
            let rows = (top..bottom).filter(|&y| self.covers_y(y)).count();
            let proven = columns.saturating_mul(rows);
            eprintln!("render-raster gradient-interior eligible=true proven_cells={proven}");
        }
        true
    }
}

/// The independent compositor borrows two persistent, bounded row workers.
/// Reusing workers avoids creating an OS thread for each large gradient or
/// composited layer. The submitting render thread waits rather than competing
/// with these workers, and other raster jobs retain their serial row path.
fn compositor_row_pool() -> Option<&'static rayon_core::ThreadPool> {
    static POOL: std::sync::OnceLock<Option<rayon_core::ThreadPool>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        rayon_core::ThreadPoolBuilder::new()
            .num_threads(2)
            .thread_name(|index| format!("render-rows-{index}"))
            .build()
            .ok()
    })
    .as_ref()
}

/// Paint disjoint complete destination rows on the bounded pool when the
/// scheduler admits parallelism. Both tasks borrow their original slices;
/// neither the source nor the destination is cloned or retained across jobs.
fn paint_independent_rows(
    rows: &mut [Color],
    stride: usize,
    first: usize,
    parallel: bool,
    paint: impl Fn(&mut [Color], usize) -> bool + Sync,
) -> bool {
    if parallel && let Some(pool) = compositor_row_pool() {
        let upper_count = rows.len() / stride / 2;
        let (upper, lower) = rows.split_at_mut(upper_count * stride);
        let (top, bottom) = pool.install(|| {
            rayon_core::join(|| paint(upper, first), || paint(lower, first + upper_count))
        });
        return top && bottom;
    }
    paint(rows, first)
}

/// Rectangular gradient coverage can be reduced once to an exact cell
/// rectangle. Axis gradients evaluate their original floating-point color
/// only once per column or row, including translucent and repeating stops.
/// Diagonal gradients reuse the exact projected horizontal terms. Complex
/// clips still use the sampled reference path.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn paint_rect_linear_gradient(
    surface: &mut Surface,
    gradient: &LinearGradient,
    (mut left, mut right, top, bottom): (u32, u32, u32, u32),
    clip: Option<RectCellClip>,
    (start, direction_x, direction_y, length_squared): (PhysicalPoint, f32, f32, f32),
    control: Option<&dyn RasterControl>,
) -> bool {
    if left >= right || top >= bottom {
        return true;
    }
    if let Some(clip) = clip {
        while left < right && pixel_cell(left) < clip.left {
            left += 1;
        }
        while left < right && pixel_cell(right - 1) >= clip.right {
            right -= 1;
        }
    }
    // Do not trim the original row iteration: a cancellation token must
    // observe the same row boundaries, including rows with zero coverage.
    // This also preserves partial output for cancellation/probe clients.
    let covered = |y| {
        clip.is_none_or(|clip| {
            let cell = pixel_cell(y);
            cell >= clip.top && cell < clip.bottom
        })
    };
    if left >= right {
        return (top..bottom).all(|_| !control.is_some_and(RasterControl::is_cancelled));
    }
    let stride = usize::try_from(surface.width).expect("surface width fits usize");
    let range = usize::try_from(left).expect("column fits usize")
        ..usize::try_from(right).expect("column fits usize");
    let first = usize::try_from(top).expect("row fits usize");
    let last = usize::try_from(bottom).expect("row fits usize");
    let color = |x, y| {
        let point_x = u32_to_f32(x) + 0.5 - start.x;
        let point_y = u32_to_f32(y) + 0.5 - start.y;
        let progress = (point_x * direction_x + point_y * direction_y) / length_squared;
        gradient_sample_at(
            &gradient.stops,
            progress,
            gradient.repeating,
            gradient.interpolation.as_deref().map(Vec::as_slice),
        )
    };
    let rows = &mut surface.pixels[first * stride..last * stride];
    let opaque = gradient
        .stops
        .iter()
        .all(|stop| stop.color.alpha == u8::MAX);
    let parallel = last - first >= 64
        && range.len().saturating_mul(last - first) >= 262_144
        && control.is_some_and(RasterControl::allow_parallel_rows);
    if direction_y == 0.0 {
        let colors = (left..right).map(|x| color(x, top)).collect::<Vec<_>>();
        if opaque {
            let colors = colors
                .iter()
                .map(|sample| sample.color())
                .collect::<Vec<_>>();
            for (y, row) in (top..bottom).zip(rows.chunks_exact_mut(stride)) {
                if control.is_some_and(RasterControl::is_cancelled) {
                    return false;
                }
                if covered(y) {
                    row[range.clone()].copy_from_slice(&colors);
                }
            }
            return true;
        }
        let alpha = colors
            .iter()
            .copied()
            .map(GradientBlend::new)
            .collect::<Vec<_>>();
        return paint_independent_rows(rows, stride, first, parallel, |rows, first| {
            for (y, row) in (first..).zip(rows.chunks_exact_mut(stride)) {
                if control.is_some_and(RasterControl::is_cancelled) {
                    return false;
                }
                if !covered(u32::try_from(y).expect("row fits u32")) {
                    continue;
                }
                for (pixel, alpha) in row[range.clone()].iter_mut().zip(&alpha) {
                    *pixel = alpha.over(*pixel);
                }
            }
            true
        });
    }
    if direction_x == 0.0 {
        if opaque {
            for (y, row) in (top..bottom).zip(rows.chunks_exact_mut(stride)) {
                if control.is_some_and(RasterControl::is_cancelled) {
                    return false;
                }
                if covered(y) {
                    row[range.clone()].fill(color(left, y).color());
                }
            }
            return true;
        }
        return paint_independent_rows(rows, stride, first, parallel, |rows, first| {
            for (y, row) in (first..).zip(rows.chunks_exact_mut(stride)) {
                if control.is_some_and(RasterControl::is_cancelled) {
                    return false;
                }
                let y = u32::try_from(y).expect("row fits u32");
                if !covered(y) {
                    continue;
                }
                let color = color(left, y);
                GradientBlend::new(color).paint_row(&mut row[range.clone()]);
            }
            true
        });
    }

    // Keep the same two multiplications and the same addition/division as
    // the scalar gradient; never accumulate a rounded per-pixel increment.
    let columns = (left..right)
        .map(|x| (u32_to_f32(x) + 0.5 - start.x) * direction_x)
        .collect::<Vec<_>>();
    paint_independent_rows(rows, stride, first, parallel, |rows, first| {
        for (y, row) in (first..).zip(rows.chunks_exact_mut(stride)) {
            if control.is_some_and(RasterControl::is_cancelled) {
                return false;
            }
            let y = u32::try_from(y).expect("row fits u32");
            if !covered(y) {
                continue;
            }
            let dy = (u32_to_f32(y) + 0.5 - start.y) * direction_y;
            let dst = &mut row[range.clone()];
            let evaluate = |dx| {
                gradient_sample_at(
                    &gradient.stops,
                    (dx + dy) / length_squared,
                    gradient.repeating,
                    gradient.interpolation.as_deref().map(Vec::as_slice),
                )
            };
            if opaque {
                for (pixel, &dx) in dst.iter_mut().zip(&columns) {
                    *pixel = evaluate(dx).color();
                }
            } else {
                for (pixel, &dx) in dst.iter_mut().zip(&columns) {
                    let src = evaluate(dx);
                    *pixel = GradientBlend::new(src).over(*pixel);
                }
            }
        }
        true
    })
}

fn paint_linear_gradient(
    surface: &mut Surface,
    gradient: &LinearGradient,
    offset: PhysicalPoint,
    clip: Option<&ClipRegion>,
    control: Option<&dyn RasterControl>,
) -> bool {
    let rect = translate_rect(gradient.rect, offset);
    let Some(visible) = intersection(Some(rect), clip.map_or(rect, |c| c.rect)) else {
        return true;
    };
    let start = translate_point(gradient.start, offset);
    let end = translate_point(gradient.end, offset);
    let direction_x = end.x - start.x;
    let direction_y = end.y - start.y;
    let length_squared = direction_x * direction_x + direction_y * direction_y;
    if length_squared <= f32::EPSILON {
        return fill_rect(surface, visible, gradient.stops[0].color, clip, control);
    }
    let left = floor_to_u32(visible.origin.x);
    let top = floor_to_u32(visible.origin.y);
    let right = ceil_to_u32(visible.right().min(u32_to_f32(surface.width)));
    let bottom = ceil_to_u32(visible.bottom().min(u32_to_f32(surface.height)));
    let rect_clip = clip.and_then(RectCellClip::of);
    if (clip.is_none()
        || rect_clip.is_some_and(|rect| {
            [rect.left, rect.top, rect.right, rect.bottom]
                .iter()
                .all(|edge| edge.is_finite())
        }))
        && length_squared.is_finite()
        && start.x.is_finite()
        && start.y.is_finite()
        && !gradient.stops.is_empty()
    {
        return paint_rect_linear_gradient(
            surface,
            gradient,
            (left, right, top, bottom),
            rect_clip,
            (start, direction_x, direction_y, length_squared),
            control,
        );
    }
    if let Some(interior) = GradientClipInterior::new(clip, rect_clip) {
        return interior.paint(
            surface,
            gradient,
            (left, right, top, bottom),
            (start, direction_x, direction_y, length_squared),
            clip,
            control,
        );
    }
    if left >= right || top >= bottom {
        return true;
    }
    let stride = usize::try_from(surface.width).expect("surface width fits usize");
    let first = usize::try_from(top).expect("row fits usize");
    let count = usize::try_from(bottom - top).expect("height fits usize");
    let rows = &mut surface.pixels[first * stride..(first + count) * stride];
    let range = usize::try_from(left).expect("column fits usize")
        ..usize::try_from(right).expect("column fits usize");
    let paint = |rows: &mut [Color], first: usize| {
        for (y, row) in (first..).zip(rows.chunks_exact_mut(stride)) {
            if control.is_some_and(RasterControl::is_cancelled) {
                return false;
            }
            let y = u32::try_from(y).expect("surface row fits u32");
            let point_y = u32_to_f32(y) + 0.5 - start.y;
            for (x, pixel) in (left..right).zip(&mut row[range.clone()]) {
                let coverage = pixel_coverage(clip, rect_clip, x, y);
                if coverage <= 0.0 {
                    continue;
                }
                // Preserve the original operation order, including division
                // and rounding at every stop; only independent rows move.
                let point_x = u32_to_f32(x) + 0.5 - start.x;
                let progress = (point_x * direction_x + point_y * direction_y) / length_squared;
                let color = gradient_sample_at(
                    &gradient.stops,
                    progress,
                    gradient.repeating,
                    gradient.interpolation.as_deref().map(Vec::as_slice),
                );
                *pixel = color.over(*pixel, coverage);
            }
        }
        true
    };
    let parallel = count >= 64
        && usize::try_from(right - left)
            .unwrap_or(0)
            .saturating_mul(count)
            >= 262_144
        && control.is_some_and(RasterControl::allow_parallel_rows);
    let done = paint_independent_rows(rows, stride, first, parallel, paint);
    if !done {
        return false;
    }
    if raster_profile_enabled() {
        eprintln!("render-raster gradient-interior eligible=false proven_cells=0");
    }
    true
}

fn paint_radial_gradient(
    surface: &mut Surface,
    gradient: &RadialGradient,
    offset: PhysicalPoint,
    clip: Option<&ClipRegion>,
    control: Option<&dyn RasterControl>,
) -> bool {
    let rect = translate_rect(gradient.rect, offset);
    let Some(visible) = intersection(Some(rect), clip.map_or(rect, |c| c.rect)) else {
        return true;
    };
    if gradient.radius_x <= 0.0 || gradient.radius_y <= 0.0 {
        return fill_rect(surface, visible, gradient.stops[0].color, clip, control);
    }
    let center = translate_point(gradient.center, offset);
    let left = floor_to_u32(visible.origin.x);
    let top = floor_to_u32(visible.origin.y);
    let right = ceil_to_u32(visible.right().min(u32_to_f32(surface.width)));
    let bottom = ceil_to_u32(visible.bottom().min(u32_to_f32(surface.height)));
    let rect_clip = clip.and_then(RectCellClip::of);
    for y in top..bottom {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        for x in left..right {
            let coverage = pixel_coverage(clip, rect_clip, x, y);
            if coverage <= 0.0 {
                continue;
            }
            let point_x = (u32_to_f32(x) + 0.5 - center.x) / gradient.radius_x;
            let point_y = (u32_to_f32(y) + 0.5 - center.y) / gradient.radius_y;
            let progress = point_x.mul_add(point_x, point_y * point_y).sqrt();
            let color = gradient_sample_at(
                &gradient.stops,
                progress,
                gradient.repeating,
                gradient.interpolation.as_deref().map(Vec::as_slice),
            );
            if let Some(index) = surface.index(x, y) {
                surface.pixels[index] = color.over(surface.pixels[index], coverage);
            }
        }
    }
    true
}

fn paint_conic_gradient(
    surface: &mut Surface,
    gradient: &ConicGradient,
    offset: PhysicalPoint,
    clip: Option<&ClipRegion>,
    control: Option<&dyn RasterControl>,
) -> bool {
    let rect = translate_rect(gradient.rect, offset);
    let Some(visible) = intersection(Some(rect), clip.map_or(rect, |c| c.rect)) else {
        return true;
    };
    let center = translate_point(gradient.center, offset);
    let left = floor_to_u32(visible.origin.x);
    let top = floor_to_u32(visible.origin.y);
    let right = ceil_to_u32(visible.right().min(u32_to_f32(surface.width)));
    let bottom = ceil_to_u32(visible.bottom().min(u32_to_f32(surface.height)));
    let rect_clip = clip.and_then(RectCellClip::of);
    for y in top..bottom {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        for x in left..right {
            let coverage = pixel_coverage(clip, rect_clip, x, y);
            if coverage <= 0.0 {
                continue;
            }
            let progress = conic_progress(
                center,
                gradient.from_angle,
                u32_to_f32(x) + 0.5,
                u32_to_f32(y) + 0.5,
            );
            let color = gradient_sample_at(
                &gradient.stops,
                progress,
                gradient.repeating,
                gradient.interpolation.as_deref().map(Vec::as_slice),
            );
            if let Some(index) = surface.index(x, y) {
                surface.pixels[index] = color.over(surface.pixels[index], coverage);
            }
        }
    }
    true
}

/// Fraction of a full turn between the gradient's `from` angle and the ray
/// through `(x, y)`, clockwise with 0 at up.
fn conic_progress(center: PhysicalPoint, from_angle: f32, x: f32, y: f32) -> f32 {
    let angle = (x - center.x).atan2(center.y - y);
    ((angle - from_angle) / std::f32::consts::TAU).rem_euclid(1.0)
}

#[cfg(test)]
fn gradient_color_at(
    stops: &[super::display_list::GradientStop],
    progress: f32,
    repeating: bool,
) -> Color {
    gradient_sample_at(stops, progress, repeating, None).color()
}

/// Authored colors preserve their continuous alpha through coverage and
/// source-over. Legacy device-color samples retain their exact old row path.
#[derive(Clone, Copy)]
enum GradientSample {
    Device(Color),
    Precise(crate::css::color::Rgba),
}

impl GradientSample {
    fn color(self) -> Color {
        match self {
            Self::Device(color) => color,
            Self::Precise(c) => Color::rgba(
                clamped_rounded_u8(c.red * 255.0),
                clamped_rounded_u8(c.green * 255.0),
                clamped_rounded_u8(c.blue * 255.0),
                clamped_rounded_u8(c.alpha * 255.0),
            ),
        }
    }

    fn alpha(self) -> f32 {
        match self {
            Self::Device(color) => f32::from(color.alpha) / 255.0,
            Self::Precise(color) => color.alpha,
        }
    }

    fn over(self, destination: Color, opacity: f32) -> Color {
        match self {
            Self::Device(color) => blend(destination, color, opacity),
            Self::Precise(color) => blend_precise_gradient(destination, color, opacity),
        }
    }
}

enum GradientBlend {
    Device(FullCoverageAlpha),
    Precise(crate::css::color::Rgba),
}

impl GradientBlend {
    fn new(sample: GradientSample) -> Self {
        match sample {
            GradientSample::Device(c) => Self::Device(FullCoverageAlpha::new(c)),
            GradientSample::Precise(c) => Self::Precise(c),
        }
    }

    fn over(&self, destination: Color) -> Color {
        match self {
            Self::Device(c) if destination.alpha == u8::MAX => c.over_opaque(destination),
            Self::Device(c) => blend(destination, c.source, 1.0),
            Self::Precise(c) => blend_precise_gradient(destination, *c, 1.0),
        }
    }

    fn paint_row(&self, row: &mut [Color]) {
        match self {
            Self::Device(c) if c.source.alpha == u8::MAX => row.fill(c.source),
            Self::Device(c) => c.paint_row(row),
            Self::Precise(c) if c.alpha >= 1.0 => row.fill(GradientSample::Precise(*c).color()),
            Self::Precise(c) => {
                for pixel in row {
                    *pixel = blend_precise_gradient(*pixel, *c, 1.0);
                }
            }
        }
    }
}

fn blend_precise_gradient(
    destination: Color,
    source: crate::css::color::Rgba,
    opacity: f32,
) -> Color {
    let source_alpha = source.alpha * opacity.clamp(0.0, 1.0);
    let destination_weight = f32::from(destination.alpha) / 255.0 * (1.0 - source_alpha);
    let alpha = source_alpha + destination_weight;
    if alpha <= f32::EPSILON {
        return Color::TRANSPARENT;
    }
    let channel = |src: f32, dst: u8| {
        clamped_rounded_u8(
            (src * 255.0 * source_alpha + f32::from(dst) * destination_weight) / alpha,
        )
    };
    Color::rgba(
        channel(source.red, destination.red),
        channel(source.green, destination.green),
        channel(source.blue, destination.blue),
        clamped_rounded_u8(alpha * 255.0),
    )
}

fn gradient_sample_at(
    stops: &[super::display_list::GradientStop],
    progress: f32,
    repeating: bool,
    interpolation: Option<&[super::display_list::GradientSegment]>,
) -> GradientSample {
    if !repeating {
        return gradient_color(stops, progress, interpolation);
    }
    let (Some(first), Some(last)) = (stops.first(), stops.last()) else {
        return GradientSample::Device(Color::TRANSPARENT);
    };
    // CSS Images 3 §3.5.1: the repeating period is the distance between the
    // first and last stop, not necessarily the whole gradient line.
    let period = last.offset - first.offset;
    if period <= f32::EPSILON {
        return interpolation
            .and_then(|s| s.last())
            .map_or(GradientSample::Device(last.color), |s| {
                GradientSample::Precise(s.sample(1.0))
            });
    }
    gradient_color(
        stops,
        first.offset + (progress - first.offset).rem_euclid(period),
        interpolation,
    )
}

fn gradient_color(
    stops: &[super::display_list::GradientStop],
    progress: f32,
    interpolation: Option<&[super::display_list::GradientSegment]>,
) -> GradientSample {
    let Some(first) = stops.first() else {
        return GradientSample::Device(Color::TRANSPARENT);
    };
    if progress <= first.offset {
        return interpolation
            .and_then(|s| s.first())
            .map_or(GradientSample::Device(first.color), |s| {
                GradientSample::Precise(s.sample(0.0))
            });
    }
    for (index, pair) in stops.windows(2).enumerate() {
        let [start, end] = pair else { continue };
        if progress <= end.offset {
            let span = (end.offset - start.offset).max(f32::EPSILON);
            let local = ((progress - start.offset) / span).clamp(0.0, 1.0);
            if let Some(prepared) = interpolation.and_then(|segments| segments.get(index)) {
                return GradientSample::Precise(prepared.sample(local));
            }
            return GradientSample::Device(interpolate_color(start.color, end.color, local));
        }
    }
    interpolation.and_then(|s| s.last()).map_or_else(
        || GradientSample::Device(stops.last().map_or(Color::TRANSPARENT, |stop| stop.color)),
        |s| GradientSample::Precise(s.sample(1.0)),
    )
}

fn interpolate_color(start: Color, end: Color, progress: f32) -> Color {
    let channel = |start: u8, end: u8| {
        clamped_rounded_u8(f32::from(start) + (f32::from(end) - f32::from(start)) * progress)
    };
    if start.alpha == end.alpha {
        // Constant alpha needs no division; preserve the ordinary hot path.
        return Color::rgba(
            channel(start.red, end.red),
            channel(start.green, end.green),
            channel(start.blue, end.blue),
            start.alpha,
        );
    }
    // CSS Color 4 requires premultiplication even in legacy sRGB.
    let left = f32::from(start.alpha) * (1.0 - progress);
    let right = f32::from(end.alpha) * progress;
    let alpha = left + right;
    let mixed = |a: u8, b: u8| {
        if alpha > f32::EPSILON {
            clamped_rounded_u8((f32::from(a) * left + f32::from(b) * right) / alpha)
        } else {
            0
        }
    };
    Color::rgba(
        mixed(start.red, end.red),
        mixed(start.green, end.green),
        mixed(start.blue, end.blue),
        clamped_rounded_u8(alpha),
    )
}

fn clear_rect(
    surface: &mut Surface,
    rect: PhysicalRect,
    color: Color,
    control: Option<&dyn RasterControl>,
) -> bool {
    if rect.size.width <= 0.0 || rect.size.height <= 0.0 {
        return true;
    }
    let left = floor_to_u32(rect.origin.x);
    let top = floor_to_u32(rect.origin.y);
    let right = ceil_to_u32(rect.right().min(u32_to_f32(surface.width)));
    let bottom = ceil_to_u32(rect.bottom().min(u32_to_f32(surface.height)));
    for y in top..bottom {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        for x in left..right {
            if let Some(index) = surface.index(x, y) {
                surface.pixels[index] = color;
            }
        }
    }
    true
}

/// The widest blur radius the box-blur approximation will rasterize. A larger
/// declared radius is already far wider than any shadow a page can show, and
/// the convolution is separable, so clamping keeps the pass bounded.
const MAX_BLUR_RADIUS: f32 = 1024.0;

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is clamped into a small non-negative pixel radius first"
)]
fn blur_radius_in_pixels(radius: f32) -> i32 {
    radius.round().clamp(0.0, MAX_BLUR_RADIUS) as i32
}

/// Convolves a scratch surface's alpha channel with a Gaussian of the given
/// standard deviation.
///
/// CSS defines a `text-shadow` blur as a two-dimensional Gaussian with
/// `sigma = blur / 2` (CSS Text Decoration Level 3 §4.2). A Gaussian is
/// approximated here by three successive box blurs, whose combined variance
/// matches a single box of `sqrt(3) * sigma`; three passes make the kernel
/// close enough to Gaussian for a shadow while staying separable, so the cost
/// stays linear in the area.
fn blur_alpha(
    surface: &mut Surface,
    blur_radius: f32,
    control: Option<&dyn RasterControl>,
) -> bool {
    if !blur_radius.is_finite() || blur_radius <= 0.0 {
        return !control.is_some_and(RasterControl::is_cancelled);
    }
    let sigma = blur_radius / 2.0;
    let box_width = (3.0_f32).sqrt() * sigma;
    if box_width < 1.0 {
        return !control.is_some_and(RasterControl::is_cancelled);
    }
    let radius = blur_radius_in_pixels(box_width / 2.0);
    let Ok(radius) = usize::try_from(radius) else {
        return !control.is_some_and(RasterControl::is_cancelled);
    };
    if radius < 1 {
        return !control.is_some_and(RasterControl::is_cancelled);
    }
    let width = usize::try_from(surface.width()).unwrap_or(0);
    let height = usize::try_from(surface.height()).unwrap_or(0);
    let mut alpha: Vec<u8> = surface.pixels.iter().map(|pixel| pixel.alpha).collect();
    if !blur_alpha_channel(&mut alpha, width, height, radius, false, control) {
        return false;
    }
    for (pixel, value) in surface.pixels.iter_mut().zip(alpha) {
        pixel.alpha = value;
    }
    !control.is_some_and(RasterControl::is_cancelled)
}

/// Three separable box-blur passes over a single-channel coverage buffer.
///
/// Each pass uses a prefix sum, so its cost is linear in the number of pixels
/// instead of proportional to the radius. `zero_padding` treats samples beyond
/// the buffer as transparent; otherwise the window average uses only the
/// samples that exist, preserving the legacy text-shadow edge behavior.
fn blur_alpha_channel(
    alpha: &mut [u8],
    width: usize,
    height: usize,
    radius: usize,
    zero_padding: bool,
    control: Option<&dyn RasterControl>,
) -> bool {
    if radius == 0 || width == 0 || height == 0 || alpha.len() < width.saturating_mul(height) {
        return !control.is_some_and(RasterControl::is_cancelled);
    }
    let window = radius.saturating_mul(2).saturating_add(1);
    if zero_padding && radius <= 1024 {
        return blur_zero_padded(alpha, width, height, radius, control);
    }
    // A fixed full-window denominator can be applied with a reciprocal, which
    // keeps the box-shadow hot path off the integer divider. The approximate
    // quotient can differ from exact division by one alpha step, well below
    // the resolution of the final 8-bit composite.
    let reciprocal = zero_padding.then(|| {
        let window = u64::try_from(window).unwrap_or(u64::MAX).max(1);
        ((1_u64 << 32) / window).saturating_add(1)
    });
    let mut line = vec![0_u8; alpha.len()];
    for _ in 0..3 {
        for y in 0..height {
            if control.is_some_and(RasterControl::is_cancelled) {
                return false;
            }
            let base = y * width;
            blur_alpha_row(
                &alpha[base..base + width],
                &mut line[base..base + width],
                radius,
                reciprocal,
            );
        }
        if !blur_alpha_columns(&line, alpha, width, height, radius, reciprocal, control) {
            return false;
        }
    }
    !control.is_some_and(RasterControl::is_cancelled)
}

/// Fixed zero-padded kernels have at most 2049 samples of an 8-bit channel.
/// The legacy 32-bit reciprocal rounded up cannot cross an integer quotient:
/// its error is < 255*w/2^32, less than 1/w for w<=2049. Thus it is exactly
/// floor(sum/w). Use a 24-bit reciprocal rounded DOWN and a single correction.
/// Its product is <=255*2^24, which fits u32, and its error is <1. The
/// contiguous u32 column operations can vectorize on common CPUs, without
/// target-specific instructions or changing the filter/rounding.
#[derive(Clone, Copy)]
struct ZeroPaddedKernel {
    window: u32,
    reciprocal: u32,
}

impl ZeroPaddedKernel {
    fn new(radius: usize) -> Self {
        debug_assert!((1..=1024).contains(&radius));
        let window = u32::try_from(2 * radius + 1).expect("bounded radius");
        Self {
            window,
            reciprocal: (1_u32 << 24) / window,
        }
    }

    #[inline]
    fn average(self, sum: u32) -> u8 {
        let q = (sum * self.reciprocal) >> 24;
        let exact = q + u32::from((q + 1) * self.window <= sum);
        exact.to_le_bytes()[0]
    }
}

fn blur_zero_padded(
    alpha: &mut [u8],
    width: usize,
    height: usize,
    radius: usize,
    control: Option<&dyn RasterControl>,
) -> bool {
    let kernel = ZeroPaddedKernel::new(radius);
    let mut line = vec![0_u8; alpha.len()];
    for _ in 0..3 {
        for (source, target) in alpha
            .chunks_exact(width)
            .zip(line.chunks_exact_mut(width))
            .take(height)
        {
            if control.is_some_and(RasterControl::is_cancelled) {
                return false;
            }
            blur_zero_row(source, target, radius, kernel);
        }
        if !blur_zero_columns(&line, alpha, width, height, radius, kernel, control) {
            return false;
        }
    }
    !control.is_some_and(RasterControl::is_cancelled)
}

fn blur_zero_row(source: &[u8], target: &mut [u8], radius: usize, kernel: ZeroPaddedKernel) {
    let width = source.len();
    let first_high = radius.min(width - 1);
    let mut sum = source[..=first_high]
        .iter()
        .map(|&value| u32::from(value))
        .sum::<u32>();
    for (x, slot) in target.iter_mut().enumerate() {
        *slot = kernel.average(sum);
        if x + radius + 1 < width {
            sum += u32::from(source[x + radius + 1]);
        }
        if x >= radius {
            sum -= u32::from(source[x - radius]);
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "carry the fixed kernel and independent mask bounds"
)]
fn blur_zero_columns(
    source: &[u8],
    target: &mut [u8],
    width: usize,
    height: usize,
    radius: usize,
    kernel: ZeroPaddedKernel,
    control: Option<&dyn RasterControl>,
) -> bool {
    const COLUMNS: usize = 512;
    let mut workspace = [0_u32; COLUMNS];
    let first_high = radius.min(height - 1);
    for left in (0..width).step_by(COLUMNS) {
        let count = (width - left).min(COLUMNS);
        let sums = &mut workspace[..count];
        sums.fill(0);
        for row in 0..=first_high {
            if control.is_some_and(RasterControl::is_cancelled) {
                return false;
            }
            let base = row * width + left;
            for (sum, &alpha) in sums.iter_mut().zip(&source[base..base + count]) {
                *sum += u32::from(alpha);
            }
        }
        for y in 0..height {
            if control.is_some_and(RasterControl::is_cancelled) {
                return false;
            }
            let base = y * width + left;
            for (slot, &sum) in target[base..base + count].iter_mut().zip(sums.iter()) {
                *slot = kernel.average(sum);
            }
            if y + radius + 1 < height {
                let row = (y + radius + 1) * width + left;
                for (sum, &alpha) in sums.iter_mut().zip(&source[row..row + count]) {
                    *sum += u32::from(alpha);
                }
            }
            if y >= radius {
                let row = (y - radius) * width + left;
                for (sum, &alpha) in sums.iter_mut().zip(&source[row..row + count]) {
                    *sum -= u32::from(alpha);
                }
            }
        }
    }
    true
}

/// The vertical box pass uses a bounded block of rolling column sums. The
/// old column-at-a-time loop repeatedly crossed a full row stride, defeating
/// cache lines on ordinary wide shadows. Walk short contiguous row slices
/// while preserving each column's integer sum and exact rounding.
fn blur_alpha_columns(
    source: &[u8],
    target: &mut [u8],
    width: usize,
    height: usize,
    radius: usize,
    reciprocal: Option<u64>,
    control: Option<&dyn RasterControl>,
) -> bool {
    const COLUMNS: usize = 512;
    let mut workspace = [0_u64; COLUMNS];
    let first_high = radius.min(height - 1);
    for left in (0..width).step_by(COLUMNS) {
        let count = (width - left).min(COLUMNS);
        let sums = &mut workspace[..count];
        sums.fill(0);
        for row in 0..=first_high {
            if control.is_some_and(RasterControl::is_cancelled) {
                return false;
            }
            let base = row * width + left;
            for (sum, &alpha) in sums.iter_mut().zip(&source[base..base + count]) {
                *sum += u64::from(alpha);
            }
        }
        for y in 0..height {
            if control.is_some_and(RasterControl::is_cancelled) {
                return false;
            }
            let low = y.saturating_sub(radius);
            let high = y.saturating_add(radius).min(height - 1);
            let base = y * width + left;
            let denominator = high - low + 1;
            for (slot, &sum) in target[base..base + count].iter_mut().zip(sums.iter()) {
                *slot = average_channel(sum, denominator, reciprocal);
            }
            if y + 1 == height {
                break;
            }
            let next_high = (y + 1).saturating_add(radius).min(height - 1);
            if next_high > high {
                let row = next_high * width + left;
                for (sum, &alpha) in sums.iter_mut().zip(&source[row..row + count]) {
                    *sum += u64::from(alpha);
                }
            }
            if low < (y + 1).saturating_sub(radius) {
                let row = low * width + left;
                for (sum, &alpha) in sums.iter_mut().zip(&source[row..row + count]) {
                    *sum -= u64::from(alpha);
                }
            }
        }
    }
    true
}

/// One horizontally separable box-blur pass over one row.
fn blur_alpha_row(source: &[u8], target: &mut [u8], radius: usize, reciprocal: Option<u64>) {
    let width = source.len();
    let first_high = radius.min(width.saturating_sub(1));
    let mut sum = 0_u64;
    for value in &source[..=first_high] {
        sum += u64::from(*value);
    }
    for (x, slot) in target.iter_mut().enumerate() {
        let low = x.saturating_sub(radius);
        let high = x.saturating_add(radius).min(width - 1);
        *slot = average_channel(sum, high - low + 1, reciprocal);
        let next_x = x + 1;
        if next_x < width {
            let next_high = next_x.saturating_add(radius).min(width - 1);
            if next_high > high {
                sum += u64::from(source[next_high]);
            }
            if low < next_x.saturating_sub(radius) {
                sum -= u64::from(source[low]);
            }
        }
    }
}

fn average_channel(sum: u64, count: usize, reciprocal: Option<u64>) -> u8 {
    let average = if let Some(reciprocal) = reciprocal {
        (sum.saturating_mul(reciprocal) >> 32).min(255)
    } else {
        sum / u64::try_from(count).unwrap_or(1)
    };
    u8::try_from(average).unwrap_or(0)
}

// Intersect in mask coordinates, preserving the original row stride. Ink can
// extend outside the run's logical bounds, especially for negative bearings.
fn visible_mask_axis(origin: i32, size: u32, limit: u32) -> std::ops::Range<usize> {
    let start = -i64::from(origin);
    let end = start + i64::from(limit);
    let index = |n: i64| usize::try_from(n.clamp(0, i64::from(size))).unwrap_or(0);
    index(start)..index(end)
}

// Damage tiles are integer device cells; actual glyph ink can extend
// beyond the line rect. Resolve the precise mask bearing before skipping
// any drawing, preserving missing-mask diagnostics in the caller.
fn glyph_may_touch_damage(mask: &GlyphMask, position: PhysicalPoint, region: PhysicalRect) -> bool {
    let Some(x) = rounded_i32(position.x).checked_add(mask.left) else {
        return false;
    };
    let Some(y) = rounded_i32(position.y).checked_sub(mask.top) else {
        return false;
    };
    let left = f64::from(x);
    let top = f64::from(y);
    left + f64::from(mask.width) > f64::from(region.origin.x)
        && top + f64::from(mask.height) > f64::from(region.origin.y)
        && left < f64::from(region.right())
        && top < f64::from(region.bottom())
}

fn paint_glyph(
    surface: &mut Surface,
    mask: &GlyphMask,
    position: PhysicalPoint,
    color: Color,
    clip: Option<&ClipRegion>,
    control: Option<&dyn RasterControl>,
) -> bool {
    let Some(base_x) = rounded_i32(position.x).checked_add(mask.left) else {
        return true;
    };
    let Some(base_y) = rounded_i32(position.y).checked_sub(mask.top) else {
        return true;
    };
    let rows = visible_mask_axis(base_y, mask.height, surface.height);
    let columns = visible_mask_axis(base_x, mask.width, surface.width);
    if rows.is_empty() || columns.is_empty() || color.alpha == 0 {
        return !control.is_some_and(RasterControl::is_cancelled);
    }
    let mask_width = usize::try_from(mask.width).unwrap_or(usize::MAX / 2);
    let rect_clip = clip.and_then(RectCellClip::of);
    for y in rows {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        let row_offset = y.checked_mul(mask_width);
        let target_y = i32::try_from(y).ok().and_then(|y| base_y.checked_add(y));
        for x in columns.clone() {
            let Some(index) = row_offset.and_then(|offset| offset.checked_add(x)) else {
                continue;
            };
            let Some(coverage) = mask.coverage.get(index).copied() else {
                continue;
            };
            // A blank mask cell cannot change the destination; skipping it
            // before resolving the target avoids the blend for the majority
            // of a glyph mask, whose box is mostly empty.
            if coverage == 0 {
                continue;
            }
            let Some(target_x) = i32::try_from(x).ok().and_then(|x| base_x.checked_add(x)) else {
                continue;
            };
            let Some(target_y) = target_y else {
                continue;
            };
            let Some((target_x, target_y)) = u32::try_from(target_x)
                .ok()
                .zip(u32::try_from(target_y).ok())
            else {
                continue;
            };
            let clip_alpha = rect_clip.map_or_else(
                || pixel_coverage(clip, None, target_x, target_y),
                |rect| rect.glyph_coverage(target_x, target_y),
            );
            if clip_alpha <= 0.0 {
                continue;
            }
            let opacity = f32::from(coverage) / 255.0 * clip_alpha;
            if let Some(surface_index) = surface.index(target_x, target_y) {
                if opacity >= 1.0 && color.alpha == u8::MAX {
                    surface.pixels[surface_index] = color;
                } else {
                    surface.pixels[surface_index] = blend(
                        surface.pixels[surface_index],
                        color.with_opacity(opacity),
                        1.0,
                    );
                }
            }
        }
    }
    true
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    reason = "the cached path is entered only for finite, positive, whole-pixel destinations"
)]
fn paint_image(
    surface: &mut Surface,
    image: &Arc<DecodedImage>,
    destination: PhysicalRect,
    source: PhysicalRect,
    clip: Option<&ClipRegion>,
    control: Option<&dyn RasterControl>,
) -> bool {
    if destination.size.width <= 0.0
        || destination.size.height <= 0.0
        || source.size.width <= 0.0
        || source.size.height <= 0.0
    {
        return true;
    }
    let Some(visible) = intersection(Some(destination), clip.map_or(destination, |c| c.rect))
    else {
        return true;
    };
    let left = floor_to_u32(visible.origin.x);
    let top = floor_to_u32(visible.origin.y);
    let right = ceil_to_u32(visible.right().min(u32_to_f32(surface.width)));
    let bottom = ceil_to_u32(visible.bottom().min(u32_to_f32(surface.height)));
    let rect_clip = clip.and_then(RectCellClip::of);
    let whole_pixels = destination.origin.x.fract() == 0.0
        && destination.origin.y.fract() == 0.0
        && destination.size.width.fract() == 0.0
        && destination.size.height.fract() == 0.0;
    if whole_pixels {
        let width = destination.size.width as u32;
        let height = destination.size.height as u32;
        if let Some(cached) = scaled_image_surface(image, source, width, height) {
            let origin_x = destination.origin.x as i64;
            let origin_y = destination.origin.y as i64;
            for y in top..bottom {
                if control.is_some_and(RasterControl::is_cancelled) {
                    return false;
                }
                let Some(source_y) = i64::from(y).checked_sub(origin_y) else {
                    continue;
                };
                if source_y < 0 || source_y >= i64::from(height) {
                    continue;
                }
                for x in left..right {
                    let coverage = pixel_coverage(clip, rect_clip, x, y);
                    if coverage <= 0.0 {
                        continue;
                    }
                    let Some(source_x) = i64::from(x).checked_sub(origin_x) else {
                        continue;
                    };
                    if source_x < 0 || source_x >= i64::from(width) {
                        continue;
                    }
                    if let (Some(color), Some(index)) = (
                        cached.pixel(source_x as u32, source_y as u32),
                        surface.index(x, y),
                    ) {
                        surface.pixels[index] = blend(surface.pixels[index], color, coverage);
                    }
                }
            }
            return true;
        }
    } else if let Some(result) = fractional_image::try_paint(
        surface,
        image,
        destination,
        source,
        fractional_image::PixelRect {
            left,
            top,
            right,
            bottom,
        },
        clip,
        rect_clip,
        control,
    ) {
        return result;
    }
    for y in top..bottom {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        for x in left..right {
            let coverage = pixel_coverage(clip, rect_clip, x, y);
            if coverage <= 0.0 {
                continue;
            }
            let unit_x = (u32_to_f32(x) + 0.5 - destination.origin.x) / destination.size.width;
            let unit_y = (u32_to_f32(y) + 0.5 - destination.origin.y) / destination.size.height;
            // Pixel centres sit half a unit inside a source pixel in the
            // bilinear sampler's coordinate system.
            let source_x = source.origin.x + unit_x * source.size.width - 0.5;
            let source_y = source.origin.y + unit_y * source.size.height - 0.5;
            if let (Some(color), Some(index)) = (
                sample_image_bilinear(image.as_ref(), source_x, source_y, source),
                surface.index(x, y),
            ) {
                surface.pixels[index] = blend(surface.pixels[index], color, coverage);
            }
        }
    }
    true
}

/// Sample a decoded image at a fractional source coordinate.
///
/// `clip` is the source rectangle the paint command selected; sampling clamps
/// to its edges, so an `object-fit: cover` crop cannot read pixels that were
/// excluded from the source rect. Interpolation happens in premultiplied
/// alpha, so transparent edges do not darken the result.
#[allow(
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)] // integer coordinates are an exact bit-pattern test; clamped source coordinates are non-negative
fn sample_image_bilinear(
    image: &crate::image::DecodedImage,
    x: f32,
    y: f32,
    clip: PhysicalRect,
) -> Option<Color> {
    if !x.is_finite() || !y.is_finite() || clip.size.width <= 0.0 || clip.size.height <= 0.0 {
        return None;
    }
    let right = clip.right();
    let bottom = clip.bottom();
    let max_x = (right - 1.0).max(clip.origin.x);
    let max_y = (bottom - 1.0).max(clip.origin.y);
    let x = x.clamp(clip.origin.x, max_x);
    let y = y.clamp(clip.origin.y, max_y);
    let left = floor_to_u32(x);
    let top = floor_to_u32(y);
    let fraction_x = x - u32_to_f32(left);
    let fraction_y = y - u32_to_f32(top);
    if fraction_x == 0.0 && fraction_y == 0.0 {
        return image.pixel(left, top);
    }
    if let Some(frame) = image.planar_video() {
        let col = |column: u32| u32_to_f32(column).clamp(clip.origin.x, max_x) as u32;
        let row = |line: u32| u32_to_f32(line).clamp(clip.origin.y, max_y) as u32;
        let x0 = col(left);
        let y0 = row(top);
        let x1 = if fraction_x == 0.0 {
            x0
        } else {
            col(left.saturating_add(1))
        };
        let y1 = if fraction_y == 0.0 {
            y0
        } else {
            row(top.saturating_add(1))
        };
        if let Some([a, b, c, d]) = frame
            .rgba_quad(x0, x1, y0, y1)
            .map(|quad| quad.map(|p| premultiplied(rgba_color(p))))
        {
            return Some(unpremultiplied(PremultipliedColor::mix(
                a, b, c, d, fraction_x, fraction_y,
            )));
        }
    }
    // Outside the selected source rectangle, clamp to its edge. That is the
    // texture behavior images use; returning transparent would fade the last
    // destination pixel of an upscaled image.
    let sample = |column: u32, row: u32| {
        let column = u32_to_f32(column).clamp(clip.origin.x, max_x);
        let row = u32_to_f32(row).clamp(clip.origin.y, max_y);
        image
            .pixel(column as u32, row as u32)
            .map_or(PREMULTIPLIED_TRANSPARENT, premultiplied)
    };
    Some(unpremultiplied(PremultipliedColor::mix(
        sample(left, top),
        sample(left + 1, top),
        sample(left, top + 1),
        sample(left + 1, top + 1),
        fraction_x,
        fraction_y,
    )))
}

/// The number of physical pixels a filter can add on each side of its input.
///
/// A retained layer rasterizes only the element's content, so the surface has
/// to grow by this outset before the effect runs; otherwise a blur or shadow
/// would be clipped at the content edge where the complete raster leaves
/// transparent space.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct FilterOutset {
    pub(super) left: u32,
    pub(super) right: u32,
    pub(super) top: u32,
    pub(super) bottom: u32,
}

/// The greatest distance a blur can move a nonzero pixel.
///
/// This mirrors [`blur_surface`] and [`blur_axis`]: a sigma below `0.05` is a
/// no-op, the sigma is clamped to 64, and the kernel radius is
/// `ceil(3 * sigma)` clamped to `1..=64`.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the radius is a bounded whole-pixel count"
)]
fn blur_reach(sigma: f32) -> u32 {
    let sigma = sigma.clamp(0.0, 64.0);
    if sigma < 0.05 {
        return 0;
    }
    (sigma * 3.0).ceil().clamp(1.0, 64.0) as u32
}

/// The integer boundary shift a drop shadow applies, matching
/// [`apply_drop_shadow`]'s rounding.
#[allow(
    clippy::cast_possible_truncation,
    reason = "the shift is rounded to whole pixels; non-finite values saturate exactly as the paint pass does"
)]
fn drop_shadow_shift(offset: f32) -> i64 {
    offset.round() as i64
}

/// Returns how far each side of the input can gain nonzero pixels after
/// `effect` runs.
///
/// Sequential operations compose: a blur adds its kernel radius to every
/// side, and a drop shadow adds its shift in the direction it moves plus the
/// blur radius. Non-spatial operations (brightness, grayscale, saturation)
/// cannot move pixels and add nothing.
pub(super) fn filter_outset(effect: &FilterEffect) -> FilterOutset {
    let mut outset = FilterOutset::default();
    for operation in &effect.operations {
        match operation {
            FilterOperation::Blur(sigma) => {
                let reach = blur_reach(*sigma);
                outset.left = outset.left.saturating_add(reach);
                outset.right = outset.right.saturating_add(reach);
                outset.top = outset.top.saturating_add(reach);
                outset.bottom = outset.bottom.saturating_add(reach);
            }
            FilterOperation::DropShadow {
                offset_x,
                offset_y,
                blur,
                ..
            } => {
                let shift_x = drop_shadow_shift(*offset_x);
                let shift_y = drop_shadow_shift(*offset_y);
                let reach = i64::from(blur_reach(*blur));
                // The shadow occupies the input shifted by `shift` and then
                // blurred by `reach`; its union with the unshifted input adds
                // this much on each side.
                outset.left = outset
                    .left
                    .saturating_add(u32_from_i64(reach.saturating_sub(shift_x).max(0)));
                outset.right = outset
                    .right
                    .saturating_add(u32_from_i64(reach.saturating_add(shift_x).max(0)));
                outset.top = outset
                    .top
                    .saturating_add(u32_from_i64(reach.saturating_sub(shift_y).max(0)));
                outset.bottom = outset
                    .bottom
                    .saturating_add(u32_from_i64(reach.saturating_add(shift_y).max(0)));
            }
            FilterOperation::Brightness(_)
            | FilterOperation::Grayscale(_)
            | FilterOperation::Invert(_)
            | FilterOperation::Saturate(_) => {}
        }
    }
    outset
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "non-negative pixel distances are clamped to u32"
)]
fn u32_from_i64(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// Applies a stacking context's filter and then its mask to a finished layer
/// surface.
///
/// Both the complete-raster offscreen pass and the retained effect layer use
/// this function so the operation order and coordinate handling cannot drift.
/// `mask_offset` is the document/viewport coordinate of surface pixel `(0, 0)`
/// negated, matching [`apply_mask_image`]'s sampling contract.
pub(super) fn apply_layer_effects(
    surface: &mut Surface,
    filter: Option<&FilterEffect>,
    mask: Option<&MaskLayer>,
    mask_offset: PhysicalPoint,
    images: Option<&ImageResources>,
) {
    if let Some(filter) = filter {
        apply_filter_effect(surface, filter);
    }
    if let Some(mask) = mask {
        apply_mask_image(surface, mask, mask_offset, images);
    }
}

/// Offscreen layers are often viewport-sized even when their content is a
/// small icon. Work on an exact integer sub-surface only when all operations
/// have finite support and transparent pixels outside it stay transparent.
/// The original surface edge still clips every intermediate blur and shadow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FilterWorkRegion {
    Full,
    Empty,
    Crop {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
}

fn filter_work_region(surface: &Surface, effect: &FilterEffect) -> FilterWorkRegion {
    // Small or purely component-wise filters do not justify an extra scan
    // and copy. Avoid optimizing any uncertain or extreme parameters.
    if surface.pixels.len() < 4096 {
        return FilterWorkRegion::Full;
    }
    let mut spatial = false;
    for op in &effect.operations {
        match op {
            FilterOperation::Blur(sigma) => {
                if !sigma.is_finite() {
                    return FilterWorkRegion::Full;
                }
                spatial |= blur_reach(*sigma) > 0;
            }
            FilterOperation::DropShadow {
                offset_x,
                offset_y,
                blur,
                ..
            } => {
                if !offset_x.is_finite()
                    || !offset_y.is_finite()
                    || !blur.is_finite()
                    || offset_x.abs() > 1_000_000.0
                    || offset_y.abs() > 1_000_000.0
                {
                    return FilterWorkRegion::Full;
                }
                spatial = true;
            }
            // Inverting canonical transparent pixels creates hidden RGB, so
            // sparse spatial cropping would no longer preserve raw pixels.
            FilterOperation::Invert(_) => return FilterWorkRegion::Full,
            FilterOperation::Brightness(amount)
            | FilterOperation::Grayscale(amount)
            | FilterOperation::Saturate(amount) => {
                if !amount.is_finite() {
                    return FilterWorkRegion::Full;
                }
            }
        }
    }
    if !spatial {
        return FilterWorkRegion::Full;
    }

    // Unlike a compositor's alpha bounds, this includes noncanonical
    // transparent RGBA pixels. Outside these bounds every bit is zero, so
    // preserving the original raw surface (including hidden RGB) is exact.
    let mut left = surface.width();
    let mut top = surface.height();
    let mut right = 0;
    let mut bottom = 0;
    let stride = surface.width() as usize;
    for (y, row) in surface.pixels.chunks_exact(stride).enumerate() {
        let Some(first) = row.iter().position(|pixel| *pixel != Color::TRANSPARENT) else {
            continue;
        };
        let last = row
            .iter()
            .rposition(|pixel| *pixel != Color::TRANSPARENT)
            .unwrap_or(first);
        let y = u32::try_from(y).expect("row is bounded by the surface height");
        left = left.min(u32::try_from(first).expect("column is bounded by the surface width"));
        right = right.max(u32::try_from(last + 1).expect("column is bounded by the surface width"));
        top = top.min(y);
        bottom = bottom.max(y + 1);
    }
    if left >= right || top >= bottom {
        return FilterWorkRegion::Empty;
    }

    // Outsets are nonnegative and compose in operation order. Their union
    // contains the input, every possible intermediate translated shadow and
    // both separable blur passes. Clamping to the original surface keeps the
    // exact same zero-padding behavior at edges.
    let halo = filter_outset(effect);
    let x = left.saturating_sub(halo.left);
    let y = top.saturating_sub(halo.top);
    let width = right.saturating_add(halo.right).min(surface.width()) - x;
    let height = bottom.saturating_add(halo.bottom).min(surface.height()) - y;
    let pixels = u64::from(width) * u64::from(height);
    let full = u64::from(surface.width()) * u64::from(surface.height());
    // On a nearly full surface, the existing allocation/loops are cheaper
    // than copying a large crop. The threshold selects work, not quality.
    if pixels.saturating_mul(2) >= full {
        FilterWorkRegion::Full
    } else {
        FilterWorkRegion::Crop {
            x,
            y,
            width,
            height,
        }
    }
}

// Test-only switch for an actual document renderer A/B against the original
// full-surface effect implementation. It never enters a production build.
#[cfg(test)]
thread_local! {
    static REFERENCE_FILTER_EFFECTS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FILTER_CROP_COUNT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn apply_filter_effect(surface: &mut Surface, effect: &FilterEffect) {
    #[cfg(test)]
    if REFERENCE_FILTER_EFFECTS.with(std::cell::Cell::get) {
        apply_filter_effect_full(surface, effect);
        return;
    }
    match filter_work_region(surface, effect) {
        FilterWorkRegion::Full => apply_filter_effect_full(surface, effect),
        FilterWorkRegion::Empty => {}
        FilterWorkRegion::Crop {
            x,
            y,
            width,
            height,
        } => {
            #[cfg(test)]
            FILTER_CROP_COUNT.with(|count| count.set(count.get().saturating_add(1)));
            let original_stride = surface.width() as usize;
            let crop_stride = width as usize;
            let mut crop = Surface::new(width, height, Color::TRANSPARENT);
            for (row, target) in crop.pixels.chunks_exact_mut(crop_stride).enumerate() {
                let start = (y as usize + row) * original_stride + x as usize;
                target.copy_from_slice(&surface.pixels[start..start + crop_stride]);
            }
            // The old algorithm, accumulation order, premultiplied color and
            // filter ordering remain identical. Only proven zero cells are
            // omitted; the mask still uses its original coordinate system.
            apply_filter_effect_full(&mut crop, effect);
            for (row, source) in crop.pixels.chunks_exact(crop_stride).enumerate() {
                let start = (y as usize + row) * original_stride + x as usize;
                surface.pixels[start..start + crop_stride].copy_from_slice(source);
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    // The unchanged full-loop behavior is kept only for exact A/B tests.
    static REFERENCE_COLOR_FILTERS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn apply_filter_effect_full(surface: &mut Surface, effect: &FilterEffect) {
    // A canonical zero RGBA pixel stays exactly zero under these three
    // component-wise operations, including saturating NaN/overflow casts.
    // Never skip alpha-zero pixels carrying hidden RGB: their raw channels
    // still have to be transformed in operation order.
    #[cfg(test)]
    let skip_transparent = !REFERENCE_COLOR_FILTERS.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let skip_transparent = true;
    for operation in &effect.operations {
        match operation {
            FilterOperation::Blur(sigma) => blur_surface(surface, *sigma),
            FilterOperation::Brightness(amount) => {
                for pixel in surface.pixels_mut() {
                    if skip_transparent && *pixel == Color::TRANSPARENT {
                        continue;
                    }
                    let scale =
                        |channel: u8| -> u8 { clamped_rounded_u8(f32::from(channel) * amount) };
                    *pixel = Color::rgba(
                        scale(pixel.red),
                        scale(pixel.green),
                        scale(pixel.blue),
                        pixel.alpha,
                    );
                }
            }
            FilterOperation::Grayscale(amount) => {
                let amount = amount.clamp(0.0, 1.0);
                for pixel in surface.pixels_mut() {
                    if skip_transparent && *pixel == Color::TRANSPARENT {
                        continue;
                    }
                    let red = f32::from(pixel.red);
                    let green = f32::from(pixel.green);
                    let blue = f32::from(pixel.blue);
                    let luminance = 0.2126 * red + 0.7152 * green + 0.0722 * blue;
                    *pixel = Color::rgba(
                        clamped_rounded_u8(red + (luminance - red) * amount),
                        clamped_rounded_u8(green + (luminance - green) * amount),
                        clamped_rounded_u8(blue + (luminance - blue) * amount),
                        pixel.alpha,
                    );
                }
            }
            FilterOperation::Invert(amount) => {
                let amount = amount.clamp(0.0, 1.0);
                for pixel in surface.pixels_mut() {
                    let invert = |channel: u8| {
                        let channel = f32::from(channel);
                        clamped_rounded_u8(channel + (255.0 - 2.0 * channel) * amount)
                    };
                    *pixel = Color::rgba(
                        invert(pixel.red),
                        invert(pixel.green),
                        invert(pixel.blue),
                        pixel.alpha,
                    );
                }
            }
            FilterOperation::Saturate(amount) => {
                let saturation = amount.max(0.0);
                for pixel in surface.pixels_mut() {
                    if skip_transparent && *pixel == Color::TRANSPARENT {
                        continue;
                    }
                    let red = f32::from(pixel.red);
                    let green = f32::from(pixel.green);
                    let blue = f32::from(pixel.blue);
                    *pixel = Color::rgba(
                        clamped_rounded_u8(
                            (0.213 + 0.787 * saturation) * red
                                + (0.715 - 0.715 * saturation) * green
                                + (0.072 - 0.072 * saturation) * blue,
                        ),
                        clamped_rounded_u8(
                            (0.213 - 0.213 * saturation) * red
                                + (0.715 + 0.285 * saturation) * green
                                + (0.072 - 0.072 * saturation) * blue,
                        ),
                        clamped_rounded_u8(
                            (0.213 - 0.213 * saturation) * red
                                + (0.715 - 0.715 * saturation) * green
                                + (0.072 + 0.928 * saturation) * blue,
                        ),
                        pixel.alpha,
                    );
                }
            }
            FilterOperation::DropShadow {
                offset_x,
                offset_y,
                blur,
                color,
            } => apply_drop_shadow(surface, *offset_x, *offset_y, *blur, *color),
        }
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_lossless,
    clippy::cast_sign_loss,
    reason = "the shadow offset is rounded to whole pixels and bounded by the surface"
)]
fn apply_drop_shadow(surface: &mut Surface, offset_x: f32, offset_y: f32, blur: f32, color: Color) {
    let width = surface.width();
    let height = surface.height();
    let mut shadow = vec![Color::TRANSPARENT; surface.pixels().len()];
    for (index, pixel) in surface.pixels().iter().enumerate() {
        shadow[index] = color.with_opacity(f32::from(pixel.alpha) / 255.0);
    }
    let shift_x = offset_x.round() as i64;
    let shift_y = offset_y.round() as i64;
    let mut shifted = vec![Color::TRANSPARENT; shadow.len()];
    if shift_x != 0 || shift_y != 0 {
        for y in 0..height as i64 {
            for x in 0..width as i64 {
                let source_x = x - shift_x;
                let source_y = y - shift_y;
                if source_x < 0
                    || source_y < 0
                    || source_x >= width as i64
                    || source_y >= height as i64
                {
                    continue;
                }
                shifted[y as usize * width as usize + x as usize] =
                    shadow[source_y as usize * width as usize + source_x as usize];
            }
        }
    } else {
        shifted = shadow;
    }
    if blur > 0.0 {
        let mut shadow_surface = Surface {
            width,
            height,
            pixels: shifted,
        };
        blur_surface(&mut shadow_surface, blur);
        shifted = shadow_surface.pixels;
    }
    for (pixel, shadow) in surface.pixels_mut().iter_mut().zip(shifted) {
        *pixel = source_over(*pixel, shadow);
    }
}

fn source_over(source: Color, backdrop: Color) -> Color {
    let source_alpha = f32::from(source.alpha) / 255.0;
    let backdrop_alpha = f32::from(backdrop.alpha) / 255.0;
    let output_alpha = source_alpha + backdrop_alpha * (1.0 - source_alpha);
    if output_alpha <= 0.0001 {
        return Color::TRANSPARENT;
    }
    let channel = |source: u8, backdrop: u8| -> u8 {
        let value = (f32::from(source) * source_alpha
            + f32::from(backdrop) * backdrop_alpha * (1.0 - source_alpha))
            / (output_alpha * 255.0);
        clamped_rounded_u8(value * 255.0)
    };
    Color::rgba(
        channel(source.red, backdrop.red),
        channel(source.green, backdrop.green),
        channel(source.blue, backdrop.blue),
        clamped_rounded_u8(output_alpha * 255.0),
    )
}

#[cfg(test)]
thread_local! {
    static REFERENCE_MASK_ALPHA_ZERO: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the sampled image coordinates are clamped to the tile"
)]
fn apply_mask_image(
    surface: &mut Surface,
    mask: &MaskLayer,
    offset: PhysicalPoint,
    images: Option<&ImageResources>,
) {
    #[cfg(test)]
    if REFERENCE_MASK_ALPHA_ZERO.with(std::cell::Cell::get) {
        mask_alpha_zero_tests::original_mask_image(surface, mask, offset, images);
        return;
    }
    let tile = mask.tile;
    if tile.size.width <= 0.0 || tile.size.height <= 0.0 {
        return;
    }
    for y in 0..surface.height() {
        for x in 0..surface.width() {
            let Some(index) = surface.index(x, y) else {
                continue;
            };
            let pixel = &mut surface.pixels[index];
            // Mask coverage can only multiply alpha by a finite value in
            // [0, 1]. It preserves RGB, including hidden RGB at alpha zero.
            // Its gradient/image samplers are read-only, so such pixels
            // need no coverage evaluation at all.
            if pixel.alpha == 0 {
                continue;
            }
            let document_x = u32_to_f32(x) + 0.5 - offset.x;
            let document_y = u32_to_f32(y) + 0.5 - offset.y;
            let mut coverage = 0.0;
            if document_x >= mask.clip.origin.x
                && document_y >= mask.clip.origin.y
                && document_x < mask.clip.origin.x + mask.clip.size.width
                && document_y < mask.clip.origin.y + mask.clip.size.height
            {
                let local_x = tile_axis(document_x, tile.origin.x, tile.size.width, mask.repeat_x);
                let local_y = tile_axis(document_y, tile.origin.y, tile.size.height, mask.repeat_y);
                if let (Some(local_x), Some(local_y)) = (local_x, local_y) {
                    coverage = mask_coverage(&mask.image, tile, local_x, local_y, images);
                }
            }
            *pixel = pixel.with_opacity(coverage);
        }
    }
}

fn tile_axis(value: f32, origin: f32, size: f32, repeat: bool) -> Option<f32> {
    let local = value - origin;
    if repeat {
        Some(local.rem_euclid(size))
    } else if local < 0.0 || local >= size {
        None
    } else {
        Some(local)
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the sampled image coordinates are clamped to the tile"
)]
fn mask_coverage(
    image: &MaskImage,
    tile: PhysicalRect,
    local_x: f32,
    local_y: f32,
    images: Option<&ImageResources>,
) -> f32 {
    match image {
        MaskImage::Linear(gradient) => {
            linear_mask_coverage(gradient, tile.origin.x + local_x, tile.origin.y + local_y)
        }
        MaskImage::Radial(gradient) => {
            radial_mask_coverage(gradient, tile.origin.x + local_x, tile.origin.y + local_y)
        }
        MaskImage::Conic(gradient) => {
            conic_mask_coverage(gradient, tile.origin.x + local_x, tile.origin.y + local_y)
        }
        MaskImage::Raster { resource, .. } => {
            let Some(decoded) = images.and_then(|images| images.get(*resource)) else {
                return 0.0;
            };
            let (image_width, image_height) = decoded.intrinsic_size();
            if image_width == 0 || image_height == 0 {
                return 0.0;
            }
            let u = local_x / tile.size.width;
            let v = local_y / tile.size.height;
            let source_x = (u * u32_to_f32(image_width)).floor();
            let source_y = (v * u32_to_f32(image_height)).floor();
            decoded
                .pixel(source_x as u32, source_y as u32)
                .map_or(0.0, |pixel| f32::from(pixel.alpha) / 255.0)
        }
    }
}

fn linear_mask_coverage(mask: &LinearGradient, x: f32, y: f32) -> f32 {
    let dx = mask.end.x - mask.start.x;
    let dy = mask.end.y - mask.start.y;
    let denominator = dx.mul_add(dx, dy * dy);
    if denominator <= f32::EPSILON {
        return 0.0;
    }
    let progress = (x - mask.start.x).mul_add(dx, (y - mask.start.y) * dy) / denominator;
    gradient_sample_at(
        &mask.stops,
        progress,
        mask.repeating,
        mask.interpolation.as_deref().map(Vec::as_slice),
    )
    .alpha()
}

fn radial_mask_coverage(mask: &RadialGradient, x: f32, y: f32) -> f32 {
    if mask.radius_x <= 0.0 || mask.radius_y <= 0.0 {
        return 0.0;
    }
    let dx = (x - mask.center.x) / mask.radius_x;
    let dy = (y - mask.center.y) / mask.radius_y;
    let progress = dx.mul_add(dx, dy * dy).sqrt();
    gradient_sample_at(
        &mask.stops,
        progress,
        mask.repeating,
        mask.interpolation.as_deref().map(Vec::as_slice),
    )
    .alpha()
}

fn conic_mask_coverage(mask: &ConicGradient, x: f32, y: f32) -> f32 {
    let progress = conic_progress(mask.center, mask.from_angle, x, y);
    gradient_sample_at(
        &mask.stops,
        progress,
        mask.repeating,
        mask.interpolation.as_deref().map(Vec::as_slice),
    )
    .alpha()
}

#[cfg(test)]
fn apply_mask_coverage(surface: &mut Surface, x: u32, y: u32, coverage: f32) {
    if let Some(index) = surface.index(x, y) {
        surface.pixels[index] = surface.pixels[index].with_opacity(coverage);
    }
}

#[allow(
    clippy::cast_possible_wrap,
    reason = "image dimensions are bounded by ImageLimits"
)]
fn blur_surface(surface: &mut Surface, sigma: f32) {
    let sigma = sigma.clamp(0.0, 64.0);
    if sigma < 0.05 {
        return;
    }
    let width = surface.width();
    let height = surface.height();
    let mut premultiplied: Vec<[f32; 4]> = surface
        .pixels()
        .iter()
        .map(|pixel| {
            let alpha = f32::from(pixel.alpha) / 255.0;
            [
                f32::from(pixel.red) / 255.0 * alpha,
                f32::from(pixel.green) / 255.0 * alpha,
                f32::from(pixel.blue) / 255.0 * alpha,
                alpha,
            ]
        })
        .collect();
    premultiplied = blur_axis(&premultiplied, width, height, sigma, true);
    premultiplied = blur_axis(&premultiplied, width, height, sigma, false);
    for (pixel, source) in surface.pixels_mut().iter_mut().zip(premultiplied) {
        let alpha = source[3].clamp(0.0, 1.0);
        if alpha <= 0.0001 {
            *pixel = Color::TRANSPARENT;
        } else {
            *pixel = Color::rgba(
                clamped_rounded_u8(source[0] / alpha * 255.0),
                clamped_rounded_u8(source[1] / alpha * 255.0),
                clamped_rounded_u8(source[2] / alpha * 255.0),
                clamped_rounded_u8(alpha * 255.0),
            );
        }
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "the kernel radius and image dimensions are bounded"
)]
fn blur_axis(
    source: &[[f32; 4]],
    width: u32,
    height: u32,
    sigma: f32,
    horizontal: bool,
) -> Vec<[f32; 4]> {
    let radius = (sigma * 3.0).ceil().clamp(1.0, 64.0) as i32;
    let mut weights = Vec::with_capacity((radius * 2 + 1) as usize);
    let mut total = 0.0_f32;
    for offset in -radius..=radius {
        let weight = (-(offset as f32).powi(2) / (2.0 * sigma * sigma)).exp();
        weights.push(weight);
        total += weight;
    }
    for weight in &mut weights {
        *weight /= total;
    }
    let mut output = vec![[0.0_f32; 4]; source.len()];
    for y in 0..height as i32 {
        for x in 0..width as i32 {
            let mut sum = [0.0_f32; 4];
            for (index, offset) in (-radius..=radius).enumerate() {
                let (sample_x, sample_y) = if horizontal {
                    (x + offset, y)
                } else {
                    (x, y + offset)
                };
                if sample_x < 0
                    || sample_y < 0
                    || sample_x >= width as i32
                    || sample_y >= height as i32
                {
                    continue;
                }
                let pixel = source[sample_y as usize * width as usize + sample_x as usize];
                for channel in 0..4 {
                    sum[channel] += pixel[channel] * weights[index];
                }
            }
            output[y as usize * width as usize + x as usize] = sum;
        }
    }
    output
}

/// Composites one cached layer surface into a destination surface.
///
/// `transform` maps source pixel `(0, 0)` to a destination pixel, so the
/// compositor folds the band origin and the viewport scroll into one affine
/// matrix. `opacity` multiplies the layer's alpha, and `clip` is a
/// destination-space rectangle. A singular transform paints nothing and
/// returns `true`, matching the offscreen path's `scale(0)` behavior.
pub fn composite_surface(
    destination: &mut Surface,
    source: &Surface,
    transform: Transform2D,
    opacity: f32,
    clip: Option<PhysicalRect>,
    control: Option<&dyn RasterControl>,
) -> bool {
    composite_surface_with_source_clip(
        destination,
        source,
        transform,
        opacity,
        clip,
        None,
        PhysicalPoint::default(),
        control,
    )
}

/// A retained band can prove opacity once when it enters the cache. Only
/// whole-pixel translations at full opacity can skip checking each row.
pub(super) fn composite_cached_surface(
    destination: &mut Surface,
    source: &Surface,
    opaque: bool,
    transform: Transform2D,
    opacity: f32,
    clip: Option<PhysicalRect>,
    control: Option<&dyn RasterControl>,
) -> bool {
    if opaque
        && opacity >= 1.0
        && let Some((x, y)) = integer_translation(&transform)
    {
        return blit_translated(
            destination,
            source,
            (0, 0, source.width(), source.height()),
            true,
            x,
            y,
            opacity,
            clip,
            control,
        );
    }
    composite_surface(destination, source, transform, opacity, clip, control)
}

/// Composites one cached layer surface and limits bilinear sampling to
/// `source_clip`, a rectangle in the reference offscreen's coordinates.
///
/// The complete rasterizer paints a stacking context into a viewport-sized
/// offscreen surface, so content that was outside the viewport when the scope
/// was pushed never participates in the warp. A retained layer keeps its whole
/// document-anchored source. `transform` maps reference-surface coordinates to
/// the destination and `source_offset` converts a reference coordinate into
/// the layer surface's own pixel coordinates. Neighboring texels outside the
/// clip read as transparent, matching the reference offscreen's boundary.
#[allow(
    clippy::too_many_arguments,
    clippy::cast_possible_truncation,
    reason = "the layer compositor carries source, transform, destination clip and reference clip; the offset is integral at this call site"
)]
pub fn composite_surface_with_source_clip(
    destination: &mut Surface,
    source: &Surface,
    transform: Transform2D,
    opacity: f32,
    clip: Option<PhysicalRect>,
    source_clip: Option<PhysicalRect>,
    source_offset: PhysicalPoint,
    control: Option<&dyn RasterControl>,
) -> bool {
    let bounds = (0, 0, source.width(), source.height());
    if let Some((x, y)) = integer_translation(&transform)
        && source_offset.x.fract() == 0.0
        && source_offset.y.fract() == 0.0
    {
        // The transform maps reference-surface coordinates to the
        // destination; the layer's own pixel baseline is shifted by
        // `source_offset`, so compose both translations into one blit.
        return blit_translated(
            destination,
            source,
            bounds,
            false,
            x + source_offset.x as i64,
            y + source_offset.y as i64,
            opacity,
            clip,
            control,
        );
    }
    warp_surface(
        destination,
        source,
        bounds,
        transform,
        opacity,
        clip,
        source_clip,
        source_offset,
        control,
    )
}

/// Composites one cached surface through `transform` and a destination-space
/// clip made of rectangles and rounded rectangles.
///
/// The retained compositor rasterizes an identity or translation-only layer
/// without its inherited clips, because the reference rasterizer folds the
/// translation into the paint offset and applies an ancestor clip *after* that
/// translation. The clip therefore has to run here, in destination pixels,
/// against the finished layer.
///
/// A rectangle-only clip reuses the exact integer-cell blit. A rounded clip
/// paints guaranteed fully covered strips with the same blit and samples the
/// remaining boundary with the reference rasterizer's own 16-sample coverage.
/// Shapes other than [`ClipShape::Rect`] and [`ClipShape::RoundedRect`] are not
/// representable here; the caller keeps the complete-raster fallback for them.
pub fn composite_surface_with_clip_shapes(
    destination: &mut Surface,
    source: &Surface,
    transform: Transform2D,
    opacity: f32,
    shapes: &[ClipShape],
    control: Option<&dyn RasterControl>,
) -> bool {
    let Some(clip) = composite_clip_region(shapes) else {
        return true;
    };
    // An all-rectangle clip is an integer-cell test in the reference rasterizer.
    // Reducing it here keeps the established exact blit (and its fractional
    // edge rule) instead of going through area coverage.
    if let Some(rect) = rectangle_clip_cells(&clip) {
        return composite_surface(destination, source, transform, opacity, Some(rect), control);
    }
    if let Some((translate_x, translate_y)) = integer_translation(&transform) {
        composite_clip_shapes_translated(
            destination,
            source,
            translate_x,
            translate_y,
            opacity,
            &clip,
            control,
        )
    } else {
        composite_clip_shapes_warped(destination, source, transform, opacity, &clip, control)
    }
}

/// Builds the conjunction of destination-space clip shapes.
///
/// The reference clip stack keeps at most [`MAX_CLIP_SHAPES`] shapes but still
/// intersects every shape's bounds, so deeper nesting is represented the same
/// way here. An empty slice has no clip and returns `None`.
fn composite_clip_region(shapes: &[ClipShape]) -> Option<ClipRegion> {
    let mut rect = clip_shape_bounds(*shapes.first()?);
    for shape in &shapes[1..] {
        rect = intersection(Some(rect), clip_shape_bounds(*shape))?;
    }
    let count = shapes.len().min(MAX_CLIP_SHAPES);
    let mut clip = ClipRegion::rect(rect);
    for (index, shape) in shapes[..count].iter().copied().enumerate() {
        clip.set_shape(index, shape);
    }
    Some(clip)
}

/// The integer pixel cells covered by an all-rectangle clip.
///
/// The reference painting path tests the pixel cell (`floor(center)`) against
/// the float rectangle, so a cell is included exactly when its index lies in
/// `[ceil(left), ceil(right))`. This is the same reduction the compositor uses
/// for a single inherited rectangle.
fn rectangle_clip_cells(clip: &ClipRegion) -> Option<PhysicalRect> {
    let shapes = &clip.shapes[..clip.shape_count];
    if !shapes
        .iter()
        .all(|shape| matches!(shape, ClipShape::Rect(_)))
    {
        return None;
    }
    let left = clip.rect.origin.x.ceil();
    let top = clip.rect.origin.y.ceil();
    let rect = PhysicalRect::new(
        left,
        top,
        clip.rect.right().ceil() - left,
        clip.rect.bottom().ceil() - top,
    );
    (rect.size.width > 0.0 && rect.size.height > 0.0).then_some(rect)
}

/// The largest rectangle every cell of which is fully covered by `clip`.
///
/// Cells inside the bounds but within a rounded corner's radius band are
/// excluded, so only whole cells for which a row copy is provably exact reach
/// the fast blit. A non-rectangle, non-rounded shape has no such guarantee.
fn composite_clip_interior(clip: &ClipRegion) -> Option<PhysicalRect> {
    let mut left = f32::NEG_INFINITY;
    let mut top = f32::NEG_INFINITY;
    let mut right = f32::INFINITY;
    let mut bottom = f32::INFINITY;
    for shape in &clip.shapes[..clip.shape_count] {
        let (rect, radius) = match shape {
            ClipShape::Rect(rect) => (*rect, 0.0),
            ClipShape::RoundedRect { rect, radii } => (*rect, max_corner_radius(*radii).max(0.0)),
            _ => return None,
        };
        left = left.max(rect.origin.x + radius);
        top = top.max(rect.origin.y + radius);
        right = right.min(rect.right() - radius);
        bottom = bottom.min(rect.bottom() - radius);
    }
    (right > left && bottom > top).then(|| PhysicalRect::new(left, top, right - left, bottom - top))
}

/// Guaranteed fully covered horizontal and vertical strips of a conjunction
/// of rectangular/rounded clips. Excluding the maximum radius on either
/// axis avoids *every* rounded corner, while preserving the long straight
/// sides for fast blits. The strips overlap, so partition their union into
/// disjoint rectangles before compositing.
fn composite_clip_safe_strips(clip: &ClipRegion) -> [(u32, u32, u32, u32); 3] {
    let rect = clip.rect;
    // Begin with the aggregate clip bounds: even shapes beyond the bounded
    // clip stack contribute to these bounds. Keep edges directly, avoiding
    // a right/bottom reconstruction that could round a fractional edge out.
    let mut h = (rect.origin.x, rect.origin.y, rect.right(), rect.bottom());
    let mut v = h;
    for shape in &clip.shapes[..clip.shape_count] {
        let (rect, radius) = match shape {
            ClipShape::Rect(rect) => (*rect, 0.0),
            ClipShape::RoundedRect { rect, radii } => (*rect, max_corner_radius(*radii).max(0.0)),
            _ => return [(0, 0, 0, 0); 3],
        };
        h.0 = h.0.max(rect.origin.x);
        h.1 = h.1.max(rect.origin.y + radius);
        h.2 = h.2.min(rect.right());
        h.3 = h.3.min(rect.bottom() - radius);
        v.0 = v.0.max(rect.origin.x + radius);
        v.1 = v.1.max(rect.origin.y);
        v.2 = v.2.min(rect.right() - radius);
        v.3 = v.3.min(rect.bottom());
    }
    let cells = |(l, t, r, b)| {
        (
            ceil_to_u32(l),
            ceil_to_u32(t),
            floor_to_u32(r),
            floor_to_u32(b),
        )
    };
    let h = cells(h);
    let v = cells(v);
    if h.0 >= h.2 || h.1 >= h.3 {
        return [v, (0, 0, 0, 0), (0, 0, 0, 0)];
    }
    if v.0 >= v.2 || v.1 >= v.3 {
        return [h, (0, 0, 0, 0), (0, 0, 0, 0)];
    }
    // The horizontal strip has the wider x interval and the narrower y
    // interval. Split the vertical strip at the horizontal strip's y edges.
    [
        h,
        (v.0, v.1, v.2, v.3.min(h.1)),
        (v.0, v.1.max(h.3), v.2, v.3),
    ]
}

/// The whole cells inside `rect`, as `(left, top, right, bottom)` indices.
fn whole_cell_bounds(rect: PhysicalRect) -> (u32, u32, u32, u32) {
    let left = ceil_to_u32(rect.origin.x);
    let top = ceil_to_u32(rect.origin.y);
    let right = floor_to_u32(rect.right()).max(left);
    let bottom = floor_to_u32(rect.bottom()).max(top);
    (left, top, right, bottom)
}

/// Composites a pure integer translation of `source` with a shape clip.
///
/// Guaranteed fully covered strips use disjoint fast row-copy blits; only
/// the remaining clip boundary pays for per-pixel coverage.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clip cell indices are bounded physical pixels on a destination surface"
)]
fn composite_clip_shapes_translated(
    destination: &mut Surface,
    source: &Surface,
    translate_x: i64,
    translate_y: i64,
    opacity: f32,
    clip: &ClipRegion,
    control: Option<&dyn RasterControl>,
) -> bool {
    let destination_width = i64::from(destination.width());
    let destination_height = i64::from(destination.height());
    let source_width = i64::from(source.width());
    let source_height = i64::from(source.height());
    // A rounded clip is sampled by area, so a cell whose centre lies just
    // outside the shape bounds can still be partially covered. Expand the
    // destination range to whole cells that intersect the bounds, then
    // intersect it with the translated source and the surface.
    let left = (clip.rect.origin.x.floor() as i64).max(translate_x).max(0);
    let top = (clip.rect.origin.y.floor() as i64).max(translate_y).max(0);
    let right = (clip.rect.right().ceil() as i64)
        .min(translate_x + source_width)
        .min(destination_width);
    let bottom = (clip.rect.bottom().ceil() as i64)
        .min(translate_y + source_height)
        .min(destination_height);
    let column_start = (left - translate_x).max(0);
    let column_end = (right - translate_x).min(source_width);
    let row_start = (top - translate_y).max(0);
    let row_end = (bottom - translate_y).min(source_height);
    if column_start >= column_end || row_start >= row_end {
        return true;
    }

    let strips = composite_clip_safe_strips(clip);
    for (fast_left, fast_top, fast_right, fast_bottom) in strips {
        if fast_left >= fast_right || fast_top >= fast_bottom {
            continue;
        }
        if !blit_translated(
            destination,
            source,
            (0, 0, source.width(), source.height()),
            false,
            translate_x,
            translate_y,
            opacity,
            Some(PhysicalRect::new(
                u32_to_f32(fast_left),
                u32_to_f32(fast_top),
                u32_to_f32(fast_right - fast_left),
                u32_to_f32(fast_bottom - fast_top),
            )),
            control,
        ) {
            return false;
        }
    }

    let source_strips = strips.map(|(l, t, r, b)| {
        (
            usize::try_from((i64::from(l) - translate_x).clamp(column_start, column_end))
                .expect("clip column fits"),
            i64::from(t),
            usize::try_from((i64::from(r) - translate_x).clamp(column_start, column_end))
                .expect("clip column fits"),
            i64::from(b),
        )
    });
    let destination_width =
        usize::try_from(destination_width).expect("destination width fits usize");
    let source_width = usize::try_from(source_width).expect("source width fits usize");
    let row_start = usize::try_from(row_start).expect("source row fits usize");
    let row_end = usize::try_from(row_end).expect("source row fits usize");
    let column_start = usize::try_from(column_start).expect("source column fits usize");
    let column_end = usize::try_from(column_end).expect("source column fits usize");
    for source_y in row_start..row_end {
        if control.is_some_and(|control| control.is_cancelled() && source_y % 64 == 0) {
            return false;
        }
        let destination_y = i64::try_from(source_y).expect("row fits i64") + translate_y;
        let dest_row = usize::try_from(destination_y).expect("visible row is non-negative");
        let source_row = source_y * source_width;
        let destination_row = dest_row * destination_width;
        // At most one disjoint fast strip covers this row. Skip its interior
        // as a pair of ranges instead of testing every already-copied pixel.
        let (left_end, right_start) = source_strips
            .iter()
            .find(|&&(l, t, r, b)| l < r && destination_y >= t && destination_y < b)
            .map_or((column_end, column_end), |&(l, _, r, _)| (l, r));
        for source_x in (column_start..left_end).chain(right_start..column_end) {
            let destination_x = i64::try_from(source_x).expect("column fits i64") + translate_x;
            let dest_column =
                usize::try_from(destination_x).expect("visible column is non-negative");
            let coverage = pixel_coverage(
                Some(clip),
                None,
                u32::try_from(dest_column).expect("destination column fits u32"),
                u32::try_from(dest_row).expect("destination row fits u32"),
            );
            if coverage <= 0.0 {
                continue;
            }
            let source_color = source.pixels()[source_row + source_x];
            if source_color.alpha == 0 {
                continue;
            }
            let destination_index = destination_row + dest_column;
            destination.pixels[destination_index] = blend(
                destination.pixels[destination_index],
                source_color,
                opacity * coverage,
            );
        }
    }
    true
}

/// Composites a fractional or affine transform with a shape clip.
///
/// The covered interior still uses the established warp; the boundary band
/// inverse-maps each destination pixel and applies the clip coverage to the
/// bilinearly sampled source color.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::too_many_arguments,
    reason = "the warped clip path mirrors the reference warp's coordinate mapping"
)]
fn composite_clip_shapes_warped(
    destination: &mut Surface,
    source: &Surface,
    transform: Transform2D,
    opacity: f32,
    clip: &ClipRegion,
    control: Option<&dyn RasterControl>,
) -> bool {
    let Some(inverse) = transform.inverse() else {
        return true;
    };
    let mapped = map_rect_bounds(
        &transform,
        PhysicalRect::new(
            0.0,
            0.0,
            u32_to_f32(source.width()),
            u32_to_f32(source.height()),
        ),
    );
    let destination_bounds = PhysicalRect::new(
        0.0,
        0.0,
        u32_to_f32(destination.width()),
        u32_to_f32(destination.height()),
    );
    let Some(visible) = intersection(Some(mapped), clip.rect)
        .and_then(|rect| intersection(Some(rect), destination_bounds))
    else {
        return true;
    };
    let left = floor_to_u32(visible.origin.x);
    let top = floor_to_u32(visible.origin.y);
    let right = ceil_to_u32(visible.right().min(u32_to_f32(destination.width())));
    let bottom = ceil_to_u32(visible.bottom().min(u32_to_f32(destination.height())));
    if left >= right || top >= bottom {
        return true;
    }

    let (fast_left, fast_top, fast_right, fast_bottom) =
        composite_clip_interior(clip).map_or((0, 0, 0, 0), whole_cell_bounds);
    let has_fast = fast_left < fast_right && fast_top < fast_bottom;
    if has_fast
        && !warp_surface(
            destination,
            source,
            (0, 0, source.width(), source.height()),
            transform,
            opacity,
            Some(PhysicalRect::new(
                u32_to_f32(fast_left),
                u32_to_f32(fast_top),
                u32_to_f32(fast_right - fast_left),
                u32_to_f32(fast_bottom - fast_top),
            )),
            None,
            PhysicalPoint::default(),
            control,
        )
    {
        return false;
    }

    for y in top..bottom {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        let base_x = inverse.scale_x * u32_to_f32(left)
            + inverse.skew_x * u32_to_f32(y)
            + inverse.translate_x;
        let base_y = inverse.skew_y * u32_to_f32(left)
            + inverse.scale_y * u32_to_f32(y)
            + inverse.translate_y;
        for x in left..right {
            if has_fast && x >= fast_left && x < fast_right && y >= fast_top && y < fast_bottom {
                continue;
            }
            let coverage = pixel_coverage(Some(clip), None, x, y);
            if coverage <= 0.0 {
                continue;
            }
            let source_x = base_x + inverse.scale_x * u32_to_f32(x - left);
            let source_y = base_y + inverse.skew_y * u32_to_f32(x - left);
            let Some(color) = sample_bilinear(source, source_x, source_y, None) else {
                continue;
            };
            if color.alpha == 0 {
                continue;
            }
            if let Some(index) = destination.index(x, y) {
                destination.pixels[index] =
                    blend(destination.pixels[index], color, opacity * coverage);
            }
        }
    }
    true
}

#[allow(clippy::float_cmp)] // integer translation is an exact bit-pattern test
#[allow(
    clippy::cast_possible_truncation,
    reason = "the fractional part was checked, so the f32-to-i64 conversion is exact"
)]
fn integer_translation(transform: &Transform2D) -> Option<(i64, i64)> {
    if transform.scale_x != 1.0
        || transform.skew_x != 0.0
        || transform.skew_y != 0.0
        || transform.scale_y != 1.0
        || transform.translate_x.fract() != 0.0
        || transform.translate_y.fract() != 0.0
    {
        return None;
    }
    Some((transform.translate_x as i64, transform.translate_y as i64))
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "blit coordinates are bounded by the u32 surface dimensions"
)]
#[allow(clippy::too_many_arguments)]
fn blit_translated(
    destination: &mut Surface,
    source: &Surface,
    source_bounds: (u32, u32, u32, u32),
    known_opaque: bool,
    translate_x: i64,
    translate_y: i64,
    opacity: f32,
    clip: Option<PhysicalRect>,
    control: Option<&dyn RasterControl>,
) -> bool {
    let destination_width = i64::from(destination.width());
    let destination_height = i64::from(destination.height());
    let (left, top, right, bottom) =
        integer_clip_bounds(clip, destination_width, destination_height);
    if left >= right || top >= bottom {
        return true;
    }
    let (source_left, source_top, bounds_width, bounds_height) = source_bounds;
    let source_right = i64::from(source_left) + i64::from(bounds_width);
    let source_bottom = i64::from(source_top) + i64::from(bounds_height);
    let source_width = i64::from(source.width());
    let source_height = i64::from(source.height());
    // The destination range that both remains inside the clip and has a
    // corresponding source texel. The source layer may be smaller than the
    // full surface, so its bounds are part of the same intersection; computing
    // it once removes every per-pixel bounds test from the row loop below.
    let column_start = (left - translate_x).max(i64::from(source_left)).max(0);
    let column_end = (right - translate_x).min(source_right).min(source_width);
    let row_start = (top - translate_y).max(i64::from(source_top)).max(0);
    let row_end = (bottom - translate_y).min(source_bottom).min(source_height);
    if column_start >= column_end || row_start >= row_end {
        return true;
    }
    let destination_left = usize::try_from(column_start + translate_x)
        .expect("clipped destination column fits the surface");
    let destination_width =
        usize::try_from(destination_width).expect("destination width fits usize");
    let source_width = usize::try_from(source_width).expect("source width fits usize");
    let copy_width = usize::try_from(column_end - column_start).expect("blit width fits usize");
    let row_count = usize::try_from(row_end - row_start).expect("blit height fits usize");
    let source_col = usize::try_from(column_start).expect("source column fits usize");
    let source_row = usize::try_from(row_start).expect("source row fits usize");
    let dest_row = usize::try_from(row_start + translate_y).expect("destination row fits usize");
    // Borrow disjoint complete destination rows; each row retains the exact
    // same source samples, clipping and source-over order as the serial path.
    let destination_rows = &mut destination.pixels_mut()
        [dest_row * destination_width..(dest_row + row_count) * destination_width];
    let config = BlitRows {
        source: source.pixels(),
        source_width,
        destination_width,
        source_col,
        destination_left,
        copy_width,
        opacity,
        known_opaque,
        control,
    };
    let parallel = row_count >= 128
        && copy_width.saturating_mul(row_count) >= 524_288
        && !(known_opaque && opacity >= 1.0)
        && control.is_some_and(RasterControl::allow_parallel_rows)
        && config.has_mixed_work(source_row, row_count);
    paint_independent_rows(
        destination_rows,
        destination_width,
        source_row,
        parallel,
        |rows, first| config.paint(rows, first),
    )
}

struct BlitRows<'a> {
    source: &'a [Color],
    source_width: usize,
    destination_width: usize,
    source_col: usize,
    destination_left: usize,
    copy_width: usize,
    opacity: f32,
    known_opaque: bool,
    control: Option<&'a dyn RasterControl>,
}

impl BlitRows<'_> {
    // Sampling affects only scheduling: every pixel is always replayed.
    // Avoid spawning for the usual mostly-opaque memcpy/sparse bands.
    fn has_mixed_work(&self, first: usize, rows: usize) -> bool {
        let mut blended = 0;
        for y in 0..8 {
            let base = (first + (rows - 1) * y / 7) * self.source_width + self.source_col;
            for x in 0..16 {
                let alpha = self.source[base + (self.copy_width - 1) * x / 15].alpha;
                if alpha != 0 && (alpha != u8::MAX || self.opacity < 1.0) {
                    blended += 1;
                }
            }
        }
        blended >= 16
    }

    fn paint(&self, destination_rows: &mut [Color], first: usize) -> bool {
        for (source_y, dest) in
            (first..).zip(destination_rows.chunks_exact_mut(self.destination_width))
        {
            if source_y % 64 == 0 && self.control.is_some_and(RasterControl::is_cancelled) {
                return false;
            }
            let source_start = source_y * self.source_width + self.source_col;
            let source = &self.source[source_start..source_start + self.copy_width];
            let destination =
                &mut dest[self.destination_left..self.destination_left + self.copy_width];
            if self.opacity >= 1.0 && self.known_opaque {
                destination.copy_from_slice(source);
            } else {
                blend_translated_row(destination, source, self.opacity);
            }
        }
        true
    }
}

// A retained layer's destination is commonly the opaque document backdrop.
// At full layer opacity, source-over onto that backdrop is exactly the
// exhaustively verified 8-bit weighted sum by 255. Keep float blending
// unchanged for non-opaque destinations or partial layer opacity.
fn blend_translated_row(destination: &mut [Color], source: &[Color], opacity: f32) {
    if opacity >= 1.0 {
        // Moving a retained layer usually encounters large spans of opaque
        // background and transparent padding, with small mixed-alpha edges.
        // Classify fixed blocks rather than probing each row once and then
        // branching on every pixel when one edge is translucent. Both
        // reductions are exact for all alpha byte values; RGB bytes of
        // transparent pixels are never copied to the destination.
        let (sources, source_tail) = source.as_chunks::<16>();
        let (destinations, destination_tail) = destination.as_chunks_mut::<16>();
        for (dest, src) in destinations.iter_mut().zip(sources) {
            let (any, all) = src.iter().fold((0, u8::MAX), |(any, all), pixel| {
                (any | pixel.alpha, all & pixel.alpha)
            });
            if all == u8::MAX {
                *dest = *src;
            } else if any != 0 {
                if dest.iter().fold(u8::MAX, |all, pixel| all & pixel.alpha) == u8::MAX {
                    // Every destination alpha is 255, so the exact integer
                    // source-over formula also covers alpha 0 (unchanged
                    // destination) and 255 (source). Avoid data-dependent
                    // per-pixel branches across fully opaque backdrops.
                    for (dest, src) in dest.iter_mut().zip(src) {
                        *dest = FullCoverageAlpha::new(*src).over_opaque(*dest);
                    }
                } else {
                    blend_full_opacity_row(dest, src);
                }
            }
        }
        blend_full_opacity_row(destination_tail, source_tail);
    } else {
        for (destination, source) in destination.iter_mut().zip(source) {
            if source.alpha != 0 {
                *destination = blend(*destination, *source, opacity);
            }
        }
    }
}

#[inline]
fn blend_full_opacity_row(destination: &mut [Color], source: &[Color]) {
    for (destination, source) in destination.iter_mut().zip(source) {
        match source.alpha {
            0 => {}
            u8::MAX => *destination = *source,
            _ if destination.alpha == u8::MAX => {
                *destination = FullCoverageAlpha::new(*source).over_opaque(*destination);
            }
            _ => *destination = blend(*destination, *source, 1.0),
        }
    }
}

/// Integer half-open destination bounds for the reference blit clip test.
///
/// The reference test samples the pixel center (`x + 0.5`) against the float
/// clip, so a fractional clip edge still includes exactly the integer columns
/// whose centers lie inside it.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "clip coordinates are bounded surface dimensions; negative values are clamped below"
)]
fn integer_clip_bounds(
    clip: Option<PhysicalRect>,
    width: i64,
    height: i64,
) -> (i64, i64, i64, i64) {
    let Some(clip) = clip else {
        return (0, 0, width, height);
    };
    let left = ((f64::from(clip.origin.x) - 0.5).ceil() as i64).max(0);
    let top = ((f64::from(clip.origin.y) - 0.5).ceil() as i64).max(0);
    let right = ((f64::from(clip.right()) - 0.5).ceil() as i64).min(width);
    let bottom = ((f64::from(clip.bottom()) - 0.5).ceil() as i64).min(height);
    (left, top, right, bottom)
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "the generic warp and its fast-path dispatch share one clipped target range"
)]
fn warp_surface(
    destination: &mut Surface,
    source: &Surface,
    source_bounds: (u32, u32, u32, u32),
    transform: Transform2D,
    opacity: f32,
    clip: Option<PhysicalRect>,
    source_clip: Option<PhysicalRect>,
    source_offset: PhysicalPoint,
    control: Option<&dyn RasterControl>,
) -> bool {
    let Some(inverse) = transform.inverse() else {
        // A singular matrix (for example scale(0)) collapses the layer onto a
        // point or line, which has no area to paint.
        return true;
    };
    // A destination sample is bilinearly interpolated from the four source
    // pixels around it, so one transparent pixel beyond the tight content box
    // still carries weight for a sample outside it. Grow the box by one pixel
    // and let the surface bounds clamp it. When a reference source clip is
    // present, the reference surface is exactly that clip, so the pinned clip
    // corners are used instead; growing would exceed the reference surface.
    let corners = if let Some(source_clip) = source_clip {
        [
            (source_clip.origin.x, source_clip.origin.y),
            (source_clip.right(), source_clip.origin.y),
            (source_clip.origin.x, source_clip.bottom()),
            (source_clip.right(), source_clip.bottom()),
        ]
    } else {
        let (source_left, source_top, source_width, source_height) = source_bounds;
        let source_left = source_left.saturating_sub(1);
        let source_top = source_top.saturating_sub(1);
        let source_right = (source_left + source_width + 2).min(source.width);
        let source_bottom = (source_top + source_height + 2).min(source.height);
        [
            (u32_to_f32(source_left), u32_to_f32(source_top)),
            (u32_to_f32(source_right), u32_to_f32(source_top)),
            (u32_to_f32(source_left), u32_to_f32(source_bottom)),
            (u32_to_f32(source_right), u32_to_f32(source_bottom)),
        ]
    };
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for (x, y) in corners {
        let (mapped_x, mapped_y) = transform.apply(x, y);
        min_x = min_x.min(mapped_x);
        min_y = min_y.min(mapped_y);
        max_x = max_x.max(mapped_x);
        max_y = max_y.max(mapped_y);
    }
    let warped = PhysicalRect::new(min_x, min_y, max_x - min_x, max_y - min_y);
    let clipped = clip.map_or(Some(warped), |rect| intersection(Some(warped), rect));
    let destination_bounds = PhysicalRect::new(
        0.0,
        0.0,
        u32_to_f32(destination.width),
        u32_to_f32(destination.height),
    );
    let Some(visible) = intersection(clipped, destination_bounds) else {
        return true;
    };
    let left = floor_to_u32(visible.origin.x);
    let top = floor_to_u32(visible.origin.y);
    let right = ceil_to_u32(visible.right().min(u32_to_f32(destination.width)));
    let bottom = ceil_to_u32(visible.bottom().min(u32_to_f32(destination.height)));
    // Trackpad scrolling normally changes only the vertical translation, and
    // its physical-pixel offset is often fractional on HiDPI screens. Every
    // column then samples the same two rows with identical weights. Avoid
    // running the four-tap affine sampler and bounds checks for every pixel.
    if source_clip.is_none()
        && source_offset == PhysicalPoint::default()
        && inverse.is_translation()
        && inverse.translate_x.fract() == 0.0
        && inverse.translate_x.abs() < 4_194_304.0
        && right < 4_194_304
    {
        return warp_vertical_translation(
            destination,
            source,
            (left, top, right, bottom),
            inverse,
            opacity,
            control,
        );
    }
    // The reference clip is stored in reference-surface coordinates; the
    // source surface's own pixels are offset from them by `source_offset`.
    let local_source_clip = source_clip.map(|clip| {
        PhysicalRect::new(
            clip.origin.x - source_offset.x,
            clip.origin.y - source_offset.y,
            clip.size.width,
            clip.size.height,
        )
    });
    for y in top..bottom {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        // Inverse-map the row start once, then step along the row with the x
        // coefficients; moving down a row only advances the y coefficients.
        let mut reference_x = inverse.scale_x * u32_to_f32(left)
            + inverse.skew_x * u32_to_f32(y)
            + inverse.translate_x;
        let mut reference_y = inverse.skew_y * u32_to_f32(left)
            + inverse.scale_y * u32_to_f32(y)
            + inverse.translate_y;
        for x in left..right {
            let inside_source = source_clip.is_none_or(|clip| {
                reference_x >= clip.origin.x
                    && reference_x < clip.right()
                    && reference_y >= clip.origin.y
                    && reference_y < clip.bottom()
            });
            if inside_source
                && let Some(color) = sample_bilinear(
                    source,
                    reference_x - source_offset.x,
                    reference_y - source_offset.y,
                    local_source_clip,
                )
                && let Some(index) = destination.index(x, y)
                && color.alpha != 0
            {
                destination.pixels[index] = if color.alpha == u8::MAX && opacity >= 1.0 {
                    color
                } else {
                    blend(destination.pixels[index], color, opacity)
                };
            }
            reference_x += inverse.scale_x;
            reference_y += inverse.skew_y;
        }
    }
    true
}

/// Samples `surface` at a fractional coordinate with bilinear interpolation.
///
/// Neighbors outside the surface read as transparent black, and the four
/// samples combine in premultiplied form so transparent edges do not darken
/// the interpolated color. Integer coordinates shortcut to the exact pixel,
/// which keeps identity and whole-pixel warps lossless.
/// The vertical translation case of `warp_surface`. The horizontal range is
/// intersected once, and the fractional source row and weights once per row.
/// Fall back to the generic warp for rotated, scaled or reference-clipped
/// sources. The caller bounds integer translations so advancing the reference
/// x coordinate and indexing directly describe precisely the same pixels.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the caller bounds integer translation; all slice ranges are clipped to both surfaces"
)]
fn warp_vertical_translation(
    destination: &mut Surface,
    source: &Surface,
    visible: (u32, u32, u32, u32),
    inverse: Transform2D,
    opacity: f32,
    control: Option<&dyn RasterControl>,
) -> bool {
    let (left, top, right, bottom) = visible;
    let offset_x = inverse.translate_x as i64;
    let left = i64::from(left).max(-offset_x);
    let right = i64::from(right).min(i64::from(source.width()) - offset_x);
    if left >= right {
        return true;
    }
    let source_width = source.width() as usize;
    let destination_width = destination.width() as usize;
    let source_column = (left + offset_x) as usize;
    let destination_column = left as usize;
    let count = (right - left) as usize;
    for y in top..bottom {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        let reference_y = u32_to_f32(y) + inverse.translate_y;
        if !reference_y.is_finite()
            || reference_y < 0.0
            || reference_y >= u32_to_f32(source.height())
        {
            continue;
        }
        let source_y = floor_to_u32(reference_y);
        let fraction_y = reference_y - u32_to_f32(source_y);
        let start = source_y as usize * source_width + source_column;
        let source_row = &source.pixels()[start..start + count];
        let next_row = if source_y + 1 < source.height() {
            Some(&source.pixels()[start + source_width..start + source_width + count])
        } else {
            None
        };
        let start = y as usize * destination_width + destination_column;
        let destination_row = &mut destination.pixels_mut()[start..start + count];
        for (column, (destination, &above)) in
            destination_row.iter_mut().zip(source_row).enumerate()
        {
            let below = next_row.map_or(Color::TRANSPARENT, |row| row[column]);
            // Equal neighbouring pixels (notably page backgrounds) need no
            // interpolation. Otherwise retain the reference's premultiplied
            // alpha and arithmetic order, with the two zero-weight x taps
            // omitted.
            let color = if fraction_y == 0.0 || above == below {
                above
            } else {
                let above = premultiplied(above);
                let below = premultiplied(below);
                let top_weight = 1.0 - fraction_y;
                unpremultiplied(PremultipliedColor {
                    red: above.red * top_weight + below.red * fraction_y,
                    green: above.green * top_weight + below.green * fraction_y,
                    blue: above.blue * top_weight + below.blue * fraction_y,
                    alpha: above.alpha * top_weight + below.alpha * fraction_y,
                })
            };
            match color.alpha {
                0 => {}
                u8::MAX if opacity >= 1.0 => *destination = color,
                _ => *destination = blend(*destination, color, opacity),
            }
        }
    }
    true
}

#[allow(clippy::float_cmp)] // integer coordinates are an exact bit-pattern test
fn sample_bilinear(
    surface: &Surface,
    x: f32,
    y: f32,
    source_clip: Option<PhysicalRect>,
) -> Option<Color> {
    let width = u32_to_f32(surface.width);
    let height = u32_to_f32(surface.height);
    // The range test also rejects NaN, which would poison the weights.
    if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 || x >= width || y >= height {
        return None;
    }
    if let Some(clip) = source_clip
        && (x < clip.origin.x || x >= clip.right() || y < clip.origin.y || y >= clip.bottom())
    {
        return None;
    }
    let left = floor_to_u32(x);
    let top = floor_to_u32(y);
    let fraction_x = x - u32_to_f32(left);
    let fraction_y = y - u32_to_f32(top);
    if fraction_x == 0.0 && fraction_y == 0.0 {
        return surface.pixel(left, top);
    }
    let sample = |column: u32, row: u32| {
        if let Some(clip) = source_clip {
            let column = u32_to_f32(column);
            let row = u32_to_f32(row);
            if column < clip.origin.x
                || column >= clip.right()
                || row < clip.origin.y
                || row >= clip.bottom()
            {
                return PREMULTIPLIED_TRANSPARENT;
            }
        }
        surface
            .pixel(column, row)
            .map_or(PREMULTIPLIED_TRANSPARENT, premultiplied)
    };
    let mixed = PremultipliedColor::mix(
        sample(left, top),
        sample(left + 1, top),
        sample(left, top + 1),
        sample(left + 1, top + 1),
        fraction_x,
        fraction_y,
    );
    Some(unpremultiplied(mixed))
}

/// Color stored in premultiplied-alpha form, the space where linear
/// interpolation between a color and transparent black never darkens the
/// surviving color.
#[derive(Clone, Copy)]
struct PremultipliedColor {
    red: f32,
    green: f32,
    blue: f32,
    alpha: f32,
}

const PREMULTIPLIED_TRANSPARENT: PremultipliedColor = PremultipliedColor {
    red: 0.0,
    green: 0.0,
    blue: 0.0,
    alpha: 0.0,
};

fn premultiplied(color: Color) -> PremultipliedColor {
    let alpha = f32::from(color.alpha);
    PremultipliedColor {
        red: f32::from(color.red) * alpha / 255.0,
        green: f32::from(color.green) * alpha / 255.0,
        blue: f32::from(color.blue) * alpha / 255.0,
        alpha,
    }
}

fn unpremultiplied(color: PremultipliedColor) -> Color {
    if color.alpha <= 0.0 {
        return Color::TRANSPARENT;
    }
    let channel = |value: f32| clamped_rounded_u8(value * 255.0 / color.alpha);
    Color::rgba(
        channel(color.red),
        channel(color.green),
        channel(color.blue),
        clamped_rounded_u8(color.alpha),
    )
}

impl PremultipliedColor {
    /// Bilinear combination of the four neighbors around a sample point,
    /// weighted by the fractional offsets into the pixel cell.
    fn mix(
        top_left: Self,
        top_right: Self,
        bottom_left: Self,
        bottom_right: Self,
        fraction_x: f32,
        fraction_y: f32,
    ) -> Self {
        let neighbors = [
            (top_left, (1.0 - fraction_x) * (1.0 - fraction_y)),
            (top_right, fraction_x * (1.0 - fraction_y)),
            (bottom_left, (1.0 - fraction_x) * fraction_y),
            (bottom_right, fraction_x * fraction_y),
        ];
        let mut mixed = PREMULTIPLIED_TRANSPARENT;
        for (color, weight) in neighbors {
            mixed.red += color.red * weight;
            mixed.green += color.green * weight;
            mixed.blue += color.blue * weight;
            mixed.alpha += color.alpha * weight;
        }
        mixed
    }
}

fn blend(destination: Color, source: Color, opacity: f32) -> Color {
    // An opaque source at full opacity covers the destination completely. The
    // formula below reduces to `source` for that input (alpha 1, every channel
    // multiplied by 1 and the destination term by 0), so the shortcut returns
    // the same pixel without the per-channel float work.
    if source.alpha == u8::MAX && opacity >= 1.0 {
        return source;
    }
    let source_alpha = f32::from(source.alpha) / 255.0 * opacity.clamp(0.0, 1.0);
    let destination_alpha = f32::from(destination.alpha) / 255.0;
    let output_alpha = source_alpha + destination_alpha * (1.0 - source_alpha);
    if output_alpha <= f32::EPSILON {
        return Color::TRANSPARENT;
    }
    let channel = |source: u8, destination: u8| {
        clamped_rounded_u8(
            (f32::from(source) * source_alpha
                + f32::from(destination) * destination_alpha * (1.0 - source_alpha))
                / output_alpha,
        )
    };
    Color::rgba(
        channel(source.red, destination.red),
        channel(source.green, destination.green),
        channel(source.blue, destination.blue),
        clamped_rounded_u8(output_alpha * 255.0),
    )
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is rounded and the float-to-integer cast saturates to u32"
)]
fn ceil_to_u32(value: f32) -> u32 {
    value.ceil().max(0.0) as u32
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is rounded and the float-to-integer cast saturates to u32"
)]
fn floor_to_u32(value: f32) -> u32 {
    value.floor().max(0.0) as u32
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "glyph device coordinates intentionally use saturating float-to-i32 conversion"
)]
fn rounded_i32(value: f32) -> i32 {
    value.round() as i32
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "mask bounds intentionally use saturating float-to-i64 conversion"
)]
fn floor_to_i64(value: f32) -> i64 {
    value.floor() as i64
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "mask bounds intentionally use saturating float-to-i64 conversion"
)]
fn ceil_to_i64(value: f32) -> i64 {
    value.ceil() as i64
}

#[allow(
    clippy::cast_precision_loss,
    reason = "raster geometry uses f32 and surfaces cannot exceed u32 dimensions"
)]
fn u32_to_f32(value: u32) -> f32 {
    value as f32
}

#[allow(
    clippy::cast_precision_loss,
    reason = "mask pixel indexes derive from surface-sized geometry"
)]
fn i64_to_f32(value: i64) -> f32 {
    value as f32
}

fn intersection(first: Option<PhysicalRect>, second: PhysicalRect) -> Option<PhysicalRect> {
    let first = first?;
    let left = first.origin.x.max(second.origin.x);
    let top = first.origin.y.max(second.origin.y);
    let right = first.right().min(second.right());
    let bottom = first.bottom().min(second.bottom());
    (right > left && bottom > top).then(|| PhysicalRect::new(left, top, right - left, bottom - top))
}

#[cfg(test)]
mod color_filter_sparse_tests;
#[cfg(test)]
mod gradient_clip_interior_tests;
#[cfg(test)]
mod mask_alpha_zero_tests;
#[cfg(test)]
mod opaque_row_tests;
#[cfg(test)]
mod prepared_clip_bench;
#[cfg(test)]
mod prepared_clip_tests;
#[cfg(test)]
mod shadow_blur_tests;

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::css::properties::BorderStyle;
    use crate::dom::Dom;
    use crate::layout::{EdgeSizes, FragmentId, PhysicalPoint, PhysicalRect, PhysicalSize};
    use crate::paint::display_list::{
        BlendMode, BorderPaint, BoxShadowPaint, ClipShape, CompositingReason, ConicGradient,
        CornerRadii, DisplayCommand, DisplayItem, DisplayItemId, DisplayList, FontInstanceId,
        GlyphId, GlyphInstance, GlyphRun, GradientStop, LinearGradient, ListMarkerPaint,
        ListMarkerShape, PaintCoordinateSpace, PaintPhase, RadialGradient, StackingContext,
        TextDecoration, TextDecorationLine, TextDecorationStyle, TextShadowPaint, Transform2D,
    };
    use crate::paint::{
        GlyphMask, GlyphMaskProvider, PaintScene, RasterControl, RasterRequest, RetainedFrame,
    };

    use super::{
        ClipRegion, Color, CpuRasterizer, NoGlyphMasks, NoRasterCancellation, PreparedRoundedShape,
        RasterCancelled, Surface, paint_box_shadow, paint_box_shadow_analytic,
        sample_image_bilinear,
    };

    #[test]
    fn translated_alpha_blocks_match_scalar_source_over() {
        // Nonzero RGB on transparent pixels, opaque and mixed blocks,
        // unaligned tails and varying destination alpha all matter.
        let source: Vec<_> = (0_u8..95)
            .map(|i| {
                Color::rgba(
                    i,
                    173,
                    54,
                    match i / 16 {
                        0 | 3 => 0,
                        1 | 4 => u8::MAX,
                        2 => i.wrapping_mul(31),
                        _ => i.wrapping_mul(19),
                    },
                )
            })
            .collect();
        let destination: Vec<_> = (0_u8..95)
            .map(|i| Color::rgba(41, i, 97, if i % 3 == 0 { 255 } else { i.wrapping_mul(13) }))
            .collect();
        for opaque_backdrop in [false, true] {
            for len in 0..=source.len() {
                for opacity in [0.0, 0.125, 0.5, 0.999, 1.0] {
                    let mut actual = destination[..len].to_vec();
                    if opaque_backdrop {
                        for color in &mut actual {
                            color.alpha = u8::MAX;
                        }
                    }
                    let mut expected = actual.clone();
                    super::blend_translated_row(&mut actual, &source[..len], opacity);
                    for (dest, src) in expected.iter_mut().zip(&source[..len]) {
                        if src.alpha != 0 {
                            *dest = super::blend(*dest, *src, opacity);
                        }
                    }
                    assert_eq!(
                        actual, expected,
                        "{len} pixels, alpha={opacity}, opaque={opaque_backdrop}"
                    );
                }
            }
        }
    }

    #[test]
    fn transparent_surface_initialization_preserves_rgb_and_zero_dimensions() {
        for color in [
            Color::TRANSPARENT,
            Color::rgba(1, 2, 3, 0),
            Color::rgba(20, 30, 40, 128),
            Color::WHITE,
        ] {
            for (width, height) in [(0, 0), (0, 2), (1, 1), (31, 17)] {
                let surface = Surface::new(width, height, color);
                assert_eq!((surface.width(), surface.height()), (width, height));
                assert_eq!(surface.pixels(), vec![color; (width * height) as usize]);
            }
        }
    }

    #[test]
    fn tight_alpha_bounds_match_scalar_scan_for_sparse_dense_and_clipped_layers() {
        let mut seed = 0x8410_a5f3_u32;
        for (width, height) in [(1, 1), (15, 7), (16, 17), (17, 19), (63, 49), (2360, 47)] {
            let mut surface = Surface::new(width, height, Color::rgba(10, 30, 70, 0));
            for density in [0, 1, 17, 255] {
                for pixel in surface.pixels_mut() {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    pixel.alpha = u8::from(seed % 256 < density);
                }
                for (x0, y0, x1, y1) in [
                    (0, 0, width, height),
                    (width / 4, height / 4, width / 2, height / 2),
                    (width / 3, 0, width, height),
                    (width, height, width, height),
                ] {
                    let mut expected: Option<(u32, u32, u32, u32)> = None;
                    for y in y0..y1 {
                        for x in x0..x1 {
                            if surface.pixel(x, y).expect("in bounds").alpha != 0 {
                                expected = Some(expected.map_or((x, y, x, y), |(l, t, r, b)| {
                                    (l.min(x), t.min(y), r.max(x), b.max(y))
                                }));
                            }
                        }
                    }
                    let expected = expected.map(|(l, t, r, b)| (l, t, r - l + 1, b - t + 1));
                    let rect = PhysicalRect::new(
                        super::u32_to_f32(x0),
                        super::u32_to_f32(y0),
                        super::u32_to_f32(x1 - x0),
                        super::u32_to_f32(y1 - y0),
                    );
                    assert_eq!(surface.content_bounds_in(Some(rect)), expected);
                }
            }
        }
    }

    #[test]
    fn box_blur_interrupts_between_rows_and_columns_without_changing_complete_output() {
        struct StopAfter(AtomicUsize);
        impl RasterControl for StopAfter {
            fn is_cancelled(&self) -> bool {
                self.0.fetch_add(1, Ordering::Relaxed) >= 70
            }
        }
        let original: Vec<u8> = (0..64 * 64)
            .map(|index| u8::try_from(index % 211).expect("test alpha"))
            .collect();
        for zero_padding in [false, true] {
            let mut expected = original.clone();
            assert!(super::blur_alpha_channel(
                &mut expected,
                64,
                64,
                9,
                zero_padding,
                None,
            ));
            let mut interrupted = original.clone();
            let control = StopAfter(AtomicUsize::new(0));
            assert!(!super::blur_alpha_channel(
                &mut interrupted,
                64,
                64,
                9,
                zero_padding,
                Some(&control),
            ));
            assert_eq!(control.0.load(Ordering::Relaxed), 71);
            let mut retried = original.clone();
            assert!(super::blur_alpha_channel(
                &mut retried,
                64,
                64,
                9,
                zero_padding,
                Some(&NoRasterCancellation),
            ));
            assert_eq!(retried, expected);
        }
    }

    fn assert_surface_bytes_eq(actual: &Surface, expected: &Surface, context: &str) {
        assert_eq!(
            (actual.width(), actual.height()),
            (expected.width(), expected.height()),
            "{context}"
        );
        let mismatch = actual
            .pixels()
            .iter()
            .zip(expected.pixels())
            .position(|(left, right)| left != right);
        assert!(
            mismatch.is_none(),
            "{context}: first raw RGBA pixel difference at {mismatch:?}"
        );
    }

    #[test]
    fn invert_filter_preserves_alpha_and_composes_in_source_order() {
        use super::{FilterWorkRegion, apply_filter_effect, filter_work_region};
        use crate::paint::display_list::{FilterEffect, FilterOperation};
        let original = Surface::new(2, 1, Color::rgba(44, 155, 240, 128));
        let mut actual = original.clone();
        actual.pixels[1] = Color::TRANSPARENT;
        let effect = FilterEffect {
            operations: vec![
                FilterOperation::Brightness(0.0),
                FilterOperation::Invert(1.0),
            ],
        };
        assert_eq!(filter_work_region(&actual, &effect), FilterWorkRegion::Full);
        apply_filter_effect(&mut actual, &effect);
        assert_eq!(actual.pixels[0], Color::rgba(255, 255, 255, 128));
        assert_eq!(actual.pixels[1], Color::rgba(255, 255, 255, 0));
        let mut actual = original.clone();
        apply_filter_effect(
            &mut actual,
            &FilterEffect {
                operations: vec![
                    FilterOperation::Invert(1.0),
                    FilterOperation::Brightness(0.0),
                ],
            },
        );
        assert_eq!(actual.pixels[0], Color::rgba(0, 0, 0, 128));
        let mut actual = original;
        apply_filter_effect(
            &mut actual,
            &FilterEffect {
                operations: vec![FilterOperation::Invert(0.5)],
            },
        );
        assert_eq!(actual.pixels[0], Color::rgba(128, 128, 128, 128));
    }

    #[test]
    fn outer_shadow_spread_preserves_sharp_corner_and_shapes_small_radius() {
        let shape = PhysicalRect::new(0.0, 0.0, 100.0, 100.0);
        assert_eq!(
            super::shifted_radii(CornerRadii::default(), shape, 20.0, false),
            CornerRadii::default()
        );
        let radii = CornerRadii {
            top_left: 2.0,
            top_right: 50.0,
            bottom_right: 0.0,
            bottom_left: 0.0,
        };
        let shifted = super::shifted_radii(radii, shape, 20.0, false);
        assert!((shifted.top_left - 7.420_933).abs() < 0.001);
        assert!((shifted.top_right - 70.0).abs() < 0.001);
        assert!(shifted.bottom_right.abs() < 0.001 && shifted.bottom_left.abs() < 0.001);
    }

    #[test]
    fn sparse_filter_work_preserves_transparent_rgb_and_every_pixel() {
        use super::{
            FilterWorkRegion, apply_filter_effect, apply_filter_effect_full, filter_work_region,
        };
        use crate::paint::display_list::{FilterEffect, FilterOperation};
        let effects = [
            FilterEffect {
                operations: vec![FilterOperation::Blur(1.75)],
            },
            FilterEffect {
                operations: vec![FilterOperation::DropShadow {
                    offset_x: -7.4,
                    offset_y: 4.6,
                    blur: 2.2,
                    color: Color::rgba(24, 66, 180, 137),
                }],
            },
            FilterEffect {
                operations: vec![
                    FilterOperation::Brightness(1.15),
                    FilterOperation::DropShadow {
                        offset_x: 8.5,
                        offset_y: -6.5,
                        blur: 1.3,
                        color: Color::rgba(32, 120, 60, 211),
                    },
                    FilterOperation::Grayscale(0.45),
                    FilterOperation::Blur(2.3),
                    FilterOperation::DropShadow {
                        offset_x: -5.0,
                        offset_y: 7.0,
                        blur: 0.0,
                        color: Color::rgba(160, 0, 90, 99),
                    },
                    FilterOperation::Saturate(1.4),
                ],
            },
        ];
        // Center, both clipped edges and a corner. The hidden RGB pixel is
        // part of the exact input, even though it contributes no visible alpha.
        for (x, y) in [(90, 55), (0, 0), (171, 103), (0, 103)] {
            let mut original = Surface::new(180, 112, Color::TRANSPARENT);
            for row in y..y + 9 {
                for col in x..x + 9 {
                    let index = original.index(col, row).unwrap();
                    original.pixels[index] = if (col + row) % 3 == 0 {
                        Color::rgba(215, 38, 76, 77)
                    } else {
                        Color::rgba(43, 158, 221, 255)
                    };
                }
            }
            let hidden = original.index(x + 2, y + 2).unwrap();
            original.pixels[hidden] = Color::rgba(91, 14, 208, 0);
            if x == 90 {
                // Hidden RGB outside the alpha bounds must be included too.
                let isolated = original.index(70, 44).unwrap();
                original.pixels[isolated] = Color::rgba(222, 51, 77, 0);
            }
            for effect in &effects {
                assert!(matches!(
                    filter_work_region(&original, effect),
                    FilterWorkRegion::Crop { .. }
                ));
                let mut expected = original.clone();
                apply_filter_effect_full(&mut expected, effect);
                let mut actual = original.clone();
                apply_filter_effect(&mut actual, effect);
                assert_surface_bytes_eq(
                    &actual,
                    &expected,
                    &format!("effect={effect:?}, origin=({x},{y})"),
                );
            }
        }
    }

    #[test]
    fn filter_work_handles_empty_and_full_fallback_without_approximating() {
        use super::{
            FilterWorkRegion, apply_filter_effect, apply_filter_effect_full, filter_work_region,
        };
        use crate::paint::display_list::{FilterEffect, FilterOperation};
        let effect = FilterEffect {
            operations: vec![
                FilterOperation::Blur(3.3),
                FilterOperation::DropShadow {
                    offset_x: 0.0,
                    offset_y: -2.0,
                    blur: 1.0,
                    color: Color::rgba(20, 80, 140, 180),
                },
            ],
        };
        let empty = Surface::new(128, 96, Color::TRANSPARENT);
        assert_eq!(filter_work_region(&empty, &effect), FilterWorkRegion::Empty);
        let mut hidden_only = empty.clone();
        let index = hidden_only.index(10, 20).unwrap();
        hidden_only.pixels[index] = Color::rgba(204, 9, 75, 0);
        assert!(matches!(
            filter_work_region(&hidden_only, &effect),
            FilterWorkRegion::Crop { .. }
        ));
        for original in [
            empty,
            hidden_only,
            Surface::new(128, 96, Color::rgba(45, 65, 190, 140)),
        ] {
            let mut expected = original.clone();
            apply_filter_effect_full(&mut expected, &effect);
            let mut actual = original;
            apply_filter_effect(&mut actual, &effect);
            assert_surface_bytes_eq(&actual, &expected, "empty or full filter fallback");
        }
        let full = Surface::new(128, 96, Color::WHITE);
        assert_eq!(filter_work_region(&full, &effect), FilterWorkRegion::Full);
        let invalid = FilterEffect {
            operations: vec![FilterOperation::Blur(f32::NAN)],
        };
        assert_eq!(filter_work_region(&full, &invalid), FilterWorkRegion::Full);
    }

    #[test]
    fn sparse_filter_before_fractional_repeating_mask_matches_full_reference() {
        use super::{apply_filter_effect_full, apply_layer_effects, apply_mask_image};
        use crate::paint::display_list::{FilterEffect, FilterOperation, MaskImage, MaskLayer};
        let mut original = Surface::new(160, 128, Color::TRANSPARENT);
        for y in 35..48 {
            for x in 57..68 {
                let index = original.index(x, y).unwrap();
                original.pixels[index] = Color::rgba(160, 30, 200, 140);
            }
        }
        let filter = FilterEffect {
            operations: vec![
                FilterOperation::Blur(2.5),
                FilterOperation::DropShadow {
                    offset_x: 3.75,
                    offset_y: -2.25,
                    blur: 0.7,
                    color: Color::rgba(0, 100, 190, 210),
                },
            ],
        };
        let tile = PhysicalRect::new(42.25, 30.5, 19.75, 13.5);
        let mask = MaskLayer {
            image: MaskImage::Linear(LinearGradient {
                rect: tile,
                start: tile.origin,
                end: PhysicalPoint {
                    x: tile.right(),
                    y: tile.bottom(),
                },
                stops: vec![
                    GradientStop {
                        offset: 0.0,
                        color: Color::TRANSPARENT,
                    },
                    GradientStop {
                        offset: 1.0,
                        color: Color::WHITE,
                    },
                ],
                interpolation: None,
                repeating: false,
            }),
            tile,
            clip: PhysicalRect::new(30.5, 24.25, 85.5, 60.25),
            repeat_x: true,
            repeat_y: true,
        };
        let offset = PhysicalPoint { x: -0.75, y: 1.25 };
        let mut expected = original.clone();
        apply_filter_effect_full(&mut expected, &filter);
        apply_mask_image(&mut expected, &mask, offset, None);
        apply_layer_effects(&mut original, Some(&filter), Some(&mask), offset, None);
        assert_surface_bytes_eq(&original, &expected, "fractional repeating mask");
    }

    /// Independent authored geometry: small composited shapes with clipping,
    /// masks, fractional translation and a full-area fallback control.
    fn filter_fixture(name: &str) -> String {
        use std::fmt::Write;

        let style = r"<!doctype html><style>
            *{box-sizing:border-box} html,body{margin:0}
            body{background:#f5f6fa}
            .stage{position:relative;width:100%;height:600px;overflow:hidden}
            .tile{position:absolute;width:52px;height:44px;border-radius:9px;
                background:linear-gradient(135deg,#8bd2f0,#445ba8);opacity:.82}
            .a{filter:blur(3.25px)}
            .b{filter:drop-shadow(6px -3px 4px #263e83aa)}
            .c{filter:brightness(1.1) drop-shadow(-5px 7px 2px #48296999)
                blur(1.4px) saturate(1.2)}
            .mask{mask-image:repeating-linear-gradient(37deg,transparent 0px,
                #000 15px,transparent 27px);mask-repeat:repeat;
                transform:translate(.5px,1.25px) rotate(7deg)}
            .outer{position:absolute;left:34px;top:275px;width:120px;height:96px;
                overflow:hidden;opacity:.7;transform:rotate(-8deg);background:#fff}
            .edge{left:-18px;top:18px;filter:drop-shadow(10px 0 5px #0009)
                blur(2.5px)}
            .nested{left:83px;top:56px;filter:blur(4px);opacity:.8}
            .off{left:1600px;top:90px;filter:blur(8px)}
            .full{position:absolute;inset:0;background:linear-gradient(110deg,
                #c5d1e4,#f8eee7);filter:blur(6px)}
            .back{backdrop-filter:blur(8px);position:absolute;left:20px;top:20px;
                width:190px;height:80px;background:#fff7}
            </style><div class=stage>";
        let mut html = String::from(style);
        match name {
            "sparse" | "ordinary" => {
                for i in 0..9 {
                    let x = 24 + (i % 5) * 157;
                    let y = 36 + (i / 5) * 122;
                    let class = if name == "ordinary" {
                        ""
                    } else {
                        ["a", "b", "c"][i % 3]
                    };
                    let mask = if name == "sparse" && i % 4 == 0 {
                        "mask"
                    } else {
                        ""
                    };
                    write!(
                        html,
                        "<div class='tile {class} {mask}' style='left:{x}px;top:{y}px'></div>"
                    )
                    .expect("writing to a String is infallible");
                }
                if name == "sparse" {
                    html.push_str("<div class=outer><div class='tile edge'></div><div class='tile nested'></div></div><div class='tile off'></div>");
                }
            }
            "full" => html.push_str("<div class=full></div>"),
            "backdrop" => html.push_str("<div class=back></div>"),
            _ => panic!("unknown independent filter fixture"),
        }
        html.push_str("</div>");
        html
    }

    fn render_filter_fixture(
        name: &str,
        viewport: PhysicalSize,
        dpr: f32,
        reference: bool,
    ) -> (Surface, u64, u32) {
        use crate::document::{Document, DocumentRenderOptions};

        // Restore even on an unwind so an independent test never inherits an
        // old reference-path override on the same test harness thread.
        struct RestoreReference(bool);
        impl Drop for RestoreReference {
            fn drop(&mut self) {
                super::REFERENCE_FILTER_EFFECTS.with(|flag| flag.set(self.0));
            }
        }
        let doc = Document::parse(&filter_fixture(name));
        let mut options = DocumentRenderOptions::default();
        options.layout.viewport = viewport;
        options.device_scale = dpr;
        super::FILTER_CROP_COUNT.with(|count| count.set(0));
        let _restore =
            RestoreReference(super::REFERENCE_FILTER_EFFECTS.with(|flag| flag.replace(reference)));
        let output = doc.render_reference(options);
        let count = super::FILTER_CROP_COUNT.with(std::cell::Cell::get);
        assert!(
            output.diagnostics.raster.is_empty(),
            "{:?}",
            output.diagnostics.raster
        );
        (output.raster.surface, output.stage_timings.raster, count)
    }

    #[test]
    fn sparse_filter_document_matches_original_full_path_at_fractional_dpr() {
        // Normal debug CI stays bounded. The explicit release benchmark below
        // independently checks the larger DPR1 and DPR2 surfaces.
        let viewport = PhysicalSize {
            width: 384.0,
            height: 240.0,
        };
        let dpr = 1.25;
        let (expected, _, reference_count) = render_filter_fixture("sparse", viewport, dpr, true);
        let (actual, _, crop_count) = render_filter_fixture("sparse", viewport, dpr, false);
        assert_eq!(reference_count, 0);
        assert!(
            crop_count > 0,
            "fixture did not exercise the cropped effect path"
        );
        assert_surface_bytes_eq(&actual, &expected, "fractional DPR document");
        // Backdrop-filter parsing/painting is not a capability claim; this
        // control only ensures that the optimization does not change pixels.
        let (expected, _, _) = render_filter_fixture("backdrop", viewport, dpr, true);
        let (actual, _, _) = render_filter_fixture("backdrop", viewport, dpr, false);
        assert_surface_bytes_eq(&actual, &expected, "backdrop control");
    }

    /// Explicit release-only benchmark arm. Each invocation is a fresh test
    /// process for separate peak RSS, and writes its complete raw RGBA surface
    /// after timing. The paired driver hashes the full bytes independently.
    #[test]
    #[ignore = "explicit paired release filter profile; ordinary correctness tests run above"]
    #[allow(
        clippy::assertions_on_constants,
        reason = "only a release binary may profile"
    )]
    fn filter_work_release_benchmark_arm() {
        use std::io::Write;
        assert!(
            !cfg!(debug_assertions),
            "benchmark must use the optimized release profile"
        );
        let fixture = std::env::var("RENDER_FILTER_BENCH_FIXTURE").expect("fixture");
        let dpr = match std::env::var("RENDER_FILTER_BENCH_DPR").as_deref() {
            Ok("1") => 1.0,
            Ok("2") => 2.0,
            _ => panic!("unsupported benchmark DPR"),
        };
        let reference = match std::env::var("RENDER_FILTER_BENCH_REFERENCE").as_deref() {
            Ok("1") => true,
            Ok("0") => false,
            _ => panic!("explicit benchmark arm required"),
        };
        let output_path = std::env::var_os("RENDER_FILTER_BENCH_RGBA").expect("raw RGBA path");
        let start = std::time::Instant::now();
        let viewport = PhysicalSize {
            width: 1024.0,
            height: 600.0,
        };
        let (surface, raster_us, crop_count) =
            render_filter_fixture(&fixture, viewport, dpr, reference);
        let elapsed = start.elapsed().as_micros();
        if reference || fixture == "ordinary" || fixture == "full" {
            assert_eq!(crop_count, 0, "control should not enter the cropped path");
        } else {
            assert!(crop_count > 0, "sparse candidate must exercise the crop");
        }
        let file = std::fs::File::create(output_path).expect("create raw RGBA");
        let mut writer = std::io::BufWriter::new(file);
        for pixel in surface.pixels() {
            writer
                .write_all(&[pixel.red, pixel.green, pixel.blue, pixel.alpha])
                .expect("write raw RGBA");
        }
        writer.flush().expect("flush raw RGBA");
        println!(
            "filter-bench raster_us={raster_us} total_us={elapsed} crop_count={crop_count} width={} height={}",
            surface.width(),
            surface.height()
        );
    }

    #[derive(Clone, Copy, Debug)]
    struct Cancelled;

    impl RasterControl for Cancelled {
        fn is_cancelled(&self) -> bool {
            true
        }
    }

    #[derive(Default)]
    struct SharedMasks {
        legacy_calls: AtomicUsize,
        shared_calls: AtomicUsize,
    }

    impl GlyphMaskProvider for SharedMasks {
        fn mask(
            &self,
            _font: FontInstanceId,
            _glyph: GlyphId,
            _font_size: f32,
        ) -> Option<GlyphMask> {
            self.legacy_calls.fetch_add(1, Ordering::Relaxed);
            None
        }

        fn shared_mask(
            &self,
            _font: FontInstanceId,
            _glyph: GlyphId,
            _font_size: f32,
        ) -> Option<Arc<GlyphMask>> {
            self.shared_calls.fetch_add(1, Ordering::Relaxed);
            Some(Arc::new(GlyphMask {
                width: 1,
                height: 1,
                left: 0,
                top: 1,
                coverage: vec![255],
            }))
        }
    }

    fn solid_list(color: Color) -> DisplayList {
        let dom = Dom::new();
        let rect = PhysicalRect::new(1.0, 1.0, 2.0, 2.0);
        DisplayList {
            dom_revision: dom.revision(),
            viewport: PhysicalSize {
                width: 4.0,
                height: 4.0,
            },
            items: vec![DisplayItem {
                id: DisplayItemId {
                    source: None,
                    fragment_hint: 0,
                    phase: PaintPhase::Background,
                    ordinal: 0,
                },
                fragment: FragmentId::from_index(0),
                source: None,
                bounds: rect,
                coordinate_space: PaintCoordinateSpace::Document,
                command: DisplayCommand::SolidRect { rect, color },
            }],
        }
    }

    struct OverhangMasks;
    impl GlyphMaskProvider for OverhangMasks {
        fn mask(&self, _font: FontInstanceId, glyph: GlyphId, _size: f32) -> Option<GlyphMask> {
            (glyph.0 != 3).then(|| GlyphMask {
                width: 7,
                height: 9,
                left: -3,
                top: -2,
                coverage: (0..63).map(|i| ((i * 53) % 256) as u8).collect(),
            })
        }
    }

    #[test]
    fn fixed_source_crop_matches_full_ink_and_diagnostics() {
        let viewport = PhysicalSize {
            width: 128.0,
            height: 200.0,
        };
        for alpha in [0, 123, 255] {
            for offset in [-2.5, 0.0, 0.25, 0.75] {
                let rect = PhysicalRect::new(-3.0 + offset, 4.0, 105.0, 20.25);
                let mut list = command_items(
                    viewport,
                    rect,
                    vec![
                        (
                            0,
                            DisplayCommand::PushClip(ClipShape::Rect(PhysicalRect::new(
                                0.25, 1.0, 118.5, 42.5,
                            ))),
                        ),
                        (
                            0,
                            DisplayCommand::PushStackingContext(StackingContext {
                                transform: Transform2D::default(),
                                opacity: 1.0,
                                blend_mode: super::super::display_list::BlendMode::Normal,
                                isolated: false,
                                reason: super::super::display_list::CompositingReason::Transform,
                                filter: None,
                                mask: None,
                            }),
                        ),
                        (
                            1,
                            DisplayCommand::SolidRect {
                                rect,
                                color: Color::rgba(40, 70, 90, alpha),
                            },
                        ),
                        (
                            2,
                            DisplayCommand::GlyphRun(GlyphRun {
                                font: FontInstanceId(1),
                                font_size: 14.0,
                                color: Color::rgba(120, 40, 70, 197),
                                glyphs: [
                                    (1, offset, 28.25),
                                    (1, 106.5 + offset, 29.75),
                                    (2, 73.25, 39.25),
                                    (3, 74.0, 31.0),
                                ]
                                .into_iter()
                                .map(|(id, x, y)| super::super::display_list::GlyphInstance {
                                    glyph: GlyphId(id),
                                    position: PhysicalPoint { x, y },
                                    advance: 1.0,
                                })
                                .collect(),
                            }),
                        ),
                        (3, DisplayCommand::PopStackingContext),
                        (4, DisplayCommand::PopClip),
                    ],
                );
                for item in &mut list.items {
                    item.coordinate_space = PaintCoordinateSpace::Viewport;
                }
                let mut full = CpuRasterizer.rasterize_item_slice(
                    &list.items,
                    viewport,
                    Color::TRANSPARENT,
                    &OverhangMasks,
                    PhysicalPoint::default(),
                    None,
                );
                let mut crop = CpuRasterizer.rasterize_fixed_identity_slice(
                    &list.items,
                    viewport,
                    &OverhangMasks,
                    None,
                );
                assert!(crop.surface.height() <= 50);
                assert!(
                    crop.surface.height() > 39,
                    "ink extends beyond CSS line box"
                );
                assert_eq!(
                    full.surface.trim_transparent_edges(),
                    crop.surface.trim_transparent_edges()
                );
                assert_eq!(full, crop);
            }
        }
    }

    #[test]
    fn fixed_source_crop_falls_back_for_moving_or_unbounded_ink() {
        let viewport = PhysicalSize {
            width: 128.0,
            height: 200.0,
        };
        let rect = PhysicalRect::new(1.0, 3.0, 90.0, 10.0);
        for command in [
            DisplayCommand::BoxShadow(BoxShadowPaint {
                rect,
                offset: PhysicalPoint { x: 1.0, y: 60.0 },
                blur_radius: 9.0,
                spread_radius: 8.0,
                color: Color::BLACK,
                inset: false,
                radii: CornerRadii::default(),
            }),
            DisplayCommand::PushTransform(Transform2D {
                translate_y: 80.0,
                ..Transform2D::default()
            }),
            DisplayCommand::SolidRect {
                rect: PhysicalRect::new(0.0, 0.0, viewport.width, viewport.height),
                color: Color::BLACK,
            },
        ] {
            let mut list = command_items(viewport, rect, vec![(0, command)]);
            list.items[0].coordinate_space = PaintCoordinateSpace::Viewport;
            assert!(super::fixed_crop_extent(&list.items, viewport, &NoGlyphMasks).is_none());
            let crop = CpuRasterizer.rasterize_fixed_identity_slice(
                &list.items,
                viewport,
                &NoGlyphMasks,
                None,
            );
            let full = CpuRasterizer.rasterize_item_slice(
                &list.items,
                viewport,
                Color::TRANSPARENT,
                &NoGlyphMasks,
                PhysicalPoint::default(),
                None,
            );
            assert_eq!(full, crop);
        }
    }

    /// A block of solid coverage used to stand in for a glyph outline.
    fn block_masks() -> BlockMasks {
        BlockMasks
    }

    #[derive(Clone, Copy, Debug)]
    struct BlockMasks;

    impl GlyphMaskProvider for BlockMasks {
        fn mask(
            &self,
            _font: FontInstanceId,
            _glyph: GlyphId,
            _font_size: f32,
        ) -> Option<GlyphMask> {
            Some(GlyphMask {
                width: 4,
                height: 4,
                left: 0,
                top: 4,
                coverage: vec![255; 16],
            })
        }
    }

    fn command_items(
        viewport: PhysicalSize,
        bounds: PhysicalRect,
        commands: Vec<(u32, DisplayCommand)>,
    ) -> DisplayList {
        let dom = Dom::new();
        DisplayList {
            dom_revision: dom.revision(),
            viewport,
            items: commands
                .into_iter()
                .enumerate()
                .map(|(ordinal, (fragment_hint, command))| DisplayItem {
                    id: DisplayItemId {
                        source: None,
                        fragment_hint,
                        phase: PaintPhase::Content,
                        ordinal: u32::try_from(ordinal).unwrap_or(0),
                    },
                    fragment: FragmentId::from_index(0),
                    source: None,
                    bounds,
                    coordinate_space: PaintCoordinateSpace::Document,
                    command,
                })
                .collect(),
        }
    }

    #[test]
    fn solid_underline_paints_one_stroke_row() {
        let rect = PhysicalRect::new(2.0, 5.0, 6.0, 1.0);
        let list = command_items(
            PhysicalSize {
                width: 16.0,
                height: 12.0,
            },
            rect,
            vec![(
                0,
                DisplayCommand::TextDecoration(TextDecoration {
                    rect,
                    color: Color::rgb(0, 0, 255),
                    line: TextDecorationLine::Underline,
                    style: TextDecorationStyle::Solid,
                    thickness: 1.0,
                }),
            )],
        );
        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &NoGlyphMasks);
        assert_eq!(output.diagnostics, []);
        assert_eq!(output.surface.pixel(2, 5), Some(Color::rgb(0, 0, 255)));
        assert_eq!(output.surface.pixel(7, 5), Some(Color::rgb(0, 0, 255)));
        assert_eq!(output.surface.pixel(8, 5), Some(Color::WHITE));
        assert_eq!(output.surface.pixel(2, 4), Some(Color::WHITE));
    }

    #[test]
    fn dashed_underline_paints_gaps() {
        let rect = PhysicalRect::new(1.0, 4.0, 20.0, 1.0);
        let list = command_items(
            PhysicalSize {
                width: 24.0,
                height: 8.0,
            },
            rect,
            vec![(
                0,
                DisplayCommand::TextDecoration(TextDecoration {
                    rect,
                    color: Color::rgb(255, 0, 0),
                    line: TextDecorationLine::Underline,
                    style: TextDecorationStyle::Dashed,
                    thickness: 1.0,
                }),
            )],
        );
        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &NoGlyphMasks);
        // A one-pixel stroke dashes three pixels on and three off.
        assert_eq!(output.surface.pixel(1, 4), Some(Color::rgb(255, 0, 0)));
        assert_eq!(output.surface.pixel(3, 4), Some(Color::rgb(255, 0, 0)));
        assert_eq!(output.surface.pixel(4, 4), Some(Color::WHITE));
        assert_eq!(output.surface.pixel(7, 4), Some(Color::rgb(255, 0, 0)));
    }

    #[test]
    fn double_decoration_paints_two_strokes() {
        let rect = PhysicalRect::new(1.0, 2.0, 4.0, 1.0);
        let list = command_items(
            PhysicalSize {
                width: 8.0,
                height: 8.0,
            },
            rect,
            vec![(
                0,
                DisplayCommand::TextDecoration(TextDecoration {
                    rect,
                    color: Color::rgb(0, 128, 0),
                    line: TextDecorationLine::Overline,
                    style: TextDecorationStyle::Double,
                    thickness: 1.0,
                }),
            )],
        );
        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &NoGlyphMasks);
        assert_eq!(output.surface.pixel(2, 2), Some(Color::rgb(0, 128, 0)));
        assert_eq!(output.surface.pixel(2, 3), Some(Color::WHITE));
        assert_eq!(output.surface.pixel(2, 4), Some(Color::rgb(0, 128, 0)));
    }

    #[test]
    fn text_shadow_offsets_the_glyph_outline_behind_the_text() {
        let run = GlyphRun {
            font: FontInstanceId(0),
            font_size: 8.0,
            color: Color::rgb(0, 0, 0),
            glyphs: vec![GlyphInstance {
                glyph: GlyphId(65),
                position: PhysicalPoint { x: 4.0, y: 8.0 },
                advance: 4.0,
            }],
        };
        let shadow = TextShadowPaint {
            run: 7,
            font: FontInstanceId(0),
            font_size: 8.0,
            offset: PhysicalPoint { x: 3.0, y: 0.0 },
            blur_radius: 0.0,
            color: Color::rgb(0, 0, 255),
        };
        let bounds = PhysicalRect::new(1.0, 4.0, 12.0, 8.0);
        let list = command_items(
            PhysicalSize {
                width: 20.0,
                height: 14.0,
            },
            bounds,
            vec![
                (7, DisplayCommand::TextShadow(shadow)),
                (7, DisplayCommand::GlyphRun(run)),
            ],
        );
        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &block_masks());
        assert!(output.diagnostics.is_empty(), "{:?}", output.diagnostics);
        // The glyph itself covers x = 4..8 and y = 4..8.
        assert_eq!(output.surface.pixel(4, 7), Some(Color::rgb(0, 0, 0)));
        // The shadow repeats it three pixels to the right, so x = 7..11 is
        // blue where the glyph does not cover it. The shadow item comes
        // before the run, so the two overlap in the text's favour.
        assert_eq!(output.surface.pixel(7, 7), Some(Color::rgb(0, 0, 0)));
        assert_eq!(output.surface.pixel(8, 7), Some(Color::rgb(0, 0, 255)));
        assert_eq!(output.surface.pixel(10, 7), Some(Color::rgb(0, 0, 255)));
        assert_eq!(output.surface.pixel(11, 7), Some(Color::WHITE));
    }

    #[test]
    fn text_shadow_blur_spreads_beyond_the_glyph_outline() {
        let run = GlyphRun {
            font: FontInstanceId(0),
            font_size: 8.0,
            color: Color::rgb(0, 0, 0),
            glyphs: vec![GlyphInstance {
                glyph: GlyphId(65),
                position: PhysicalPoint { x: 8.0, y: 8.0 },
                advance: 4.0,
            }],
        };
        let shadow = TextShadowPaint {
            run: 3,
            font: FontInstanceId(0),
            font_size: 8.0,
            offset: PhysicalPoint { x: 0.0, y: 0.0 },
            blur_radius: 4.0,
            color: Color::rgb(0, 0, 0),
        };
        let bounds = PhysicalRect::new(4.0, 4.0, 16.0, 8.0);
        let list = command_items(
            PhysicalSize {
                width: 24.0,
                height: 16.0,
            },
            bounds,
            vec![
                (3, DisplayCommand::TextShadow(shadow)),
                (3, DisplayCommand::GlyphRun(run)),
            ],
        );
        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &block_masks());
        // Four pixels outside the four-pixel glyph the shadow has faded, but
        // not to nothing.
        let faded = output.surface.pixel(6, 7).expect("shadow pixel");
        assert!(
            faded.red < 255 && faded.red > 0,
            "the blur should have left partial coverage, found {faded:?}"
        );
        // And at the very edge of the shadow's own damage bounds the blur has
        // decayed to nothing.
        let edge = output.surface.pixel(4, 7).expect("shadow edge pixel");
        assert!(
            edge.red > 200,
            "expected the blur to have faded out, {edge:?}"
        );
    }

    #[test]
    fn disc_marker_fills_and_circle_marker_hollows_the_same_box() {
        let rect = PhysicalRect::new(2.0, 2.0, 8.0, 8.0);
        let viewport = PhysicalSize {
            width: 12.0,
            height: 12.0,
        };
        let disc_list = command_items(
            viewport,
            rect,
            vec![(
                0,
                DisplayCommand::ListMarker(ListMarkerPaint {
                    rect,
                    color: Color::rgb(0, 0, 0),
                    shape: ListMarkerShape::Disc,
                }),
            )],
        );
        let circle_list = command_items(
            viewport,
            rect,
            vec![(
                0,
                DisplayCommand::ListMarker(ListMarkerPaint {
                    rect,
                    color: Color::rgb(0, 0, 0),
                    shape: ListMarkerShape::Circle,
                }),
            )],
        );
        let disc = CpuRasterizer.rasterize(&disc_list, Color::WHITE, &NoGlyphMasks);
        let circle = CpuRasterizer.rasterize(&circle_list, Color::WHITE, &NoGlyphMasks);
        let center = disc.surface.pixel(5, 5).expect("disc centre");
        assert_eq!(center.alpha, 255, "the disc centre must be solid");
        assert_eq!(
            circle.surface.pixel(5, 5),
            Some(Color::WHITE),
            "the circle centre must stay hollow"
        );
        assert_eq!(
            circle.surface.pixel(2, 5).map(|color| color.alpha > 0),
            Some(true),
            "the circle ring must be painted"
        );
        assert_eq!(
            disc.surface.pixel(0, 0),
            Some(Color::WHITE),
            "paint must stay inside the marker box"
        );
    }

    #[test]
    fn square_marker_fills_its_rect() {
        let rect = PhysicalRect::new(3.0, 3.0, 2.0, 2.0);
        let list = command_items(
            PhysicalSize {
                width: 8.0,
                height: 8.0,
            },
            rect,
            vec![(
                0,
                DisplayCommand::ListMarker(ListMarkerPaint {
                    rect,
                    color: Color::rgb(255, 0, 255),
                    shape: ListMarkerShape::Square,
                }),
            )],
        );
        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &NoGlyphMasks);
        assert_eq!(output.surface.pixel(3, 3), Some(Color::rgb(255, 0, 255)));
        assert_eq!(output.surface.pixel(4, 4), Some(Color::rgb(255, 0, 255)));
        assert_eq!(output.surface.pixel(5, 4), Some(Color::WHITE));
    }

    #[test]
    fn glyph_mask_cropping_preserves_bearings_stride_and_coverage() {
        let mask = GlyphMask {
            width: 4,
            height: 3,
            left: -2,
            top: 1,
            coverage: vec![0, 55, 133, 255, 255, 90, 35, 0, 123, 200, 255, 128],
        };
        let paint = |surface: &mut Surface, x: f32, y: f32| {
            assert!(super::paint_glyph(
                surface,
                &mask,
                PhysicalPoint { x, y },
                Color::BLACK,
                None,
                None
            ));
        };
        let mut reference = Surface::new(16, 16, Color::WHITE);
        paint(&mut reference, 8.0, 8.0);
        for x in -3_i16..=6 {
            for y in -3_i16..=6 {
                let mut surface = Surface::new(4, 4, Color::WHITE);
                paint(&mut surface, f32::from(x) + 0.25, f32::from(y) - 0.25);
                for row in 0..4 {
                    for col in 0..4 {
                        assert_eq!(
                            surface.pixel(col, row),
                            reference.pixel(
                                col + u32::try_from(8 - x).unwrap(),
                                row + u32::try_from(8 - y).unwrap(),
                            ),
                            "glyph at {x},{y}, pixel {col},{row}"
                        );
                    }
                }
            }
        }
        assert!(!super::paint_glyph(
            &mut reference,
            &mask,
            PhysicalPoint { x: 1.0, y: -100.0 },
            Color::BLACK,
            None,
            Some(&Cancelled)
        ));
        assert!(super::visible_mask_axis(i32::MIN, 4, 10).is_empty());
        assert!(super::visible_mask_axis(i32::MAX, 4, 10).is_empty());
    }

    #[test]
    fn rasterizer_uses_shared_glyph_masks() {
        let dom = Dom::new();
        let list = DisplayList {
            dom_revision: dom.revision(),
            viewport: PhysicalSize {
                width: 4.0,
                height: 4.0,
            },
            items: vec![DisplayItem {
                id: DisplayItemId {
                    source: None,
                    fragment_hint: 0,
                    phase: PaintPhase::Content,
                    ordinal: 0,
                },
                fragment: FragmentId::from_index(0),
                source: None,
                bounds: PhysicalRect::new(1.0, 1.0, 1.0, 1.0),
                coordinate_space: PaintCoordinateSpace::Document,
                command: DisplayCommand::GlyphRun(GlyphRun {
                    font: FontInstanceId(0),
                    font_size: 1.0,
                    color: Color::BLACK,
                    glyphs: vec![GlyphInstance {
                        glyph: GlyphId(1),
                        position: crate::layout::PhysicalPoint { x: 1.0, y: 2.0 },
                        advance: 1.0,
                    }],
                }),
            }],
        };
        let provider = SharedMasks::default();

        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &provider);

        assert_eq!(output.diagnostics, []);
        assert_eq!(provider.shared_calls.load(Ordering::Relaxed), 1);
        assert_eq!(provider.legacy_calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn cpu_reference_rasterizer_blends_solid_rectangles() {
        let dom = Dom::new();
        let item = DisplayItem {
            id: DisplayItemId {
                source: None,
                fragment_hint: 0,
                phase: PaintPhase::Background,
                ordinal: 0,
            },
            fragment: FragmentId::from_index(0),
            source: None,
            bounds: PhysicalRect::new(1.0, 1.0, 2.0, 2.0),
            coordinate_space: PaintCoordinateSpace::Document,
            command: DisplayCommand::SolidRect {
                rect: PhysicalRect::new(1.0, 1.0, 2.0, 2.0),
                color: Color::rgba(255, 0, 0, 128),
            },
        };
        let list = DisplayList {
            dom_revision: dom.revision(),
            viewport: PhysicalSize {
                width: 4.0,
                height: 4.0,
            },
            items: vec![item],
        };
        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &NoGlyphMasks);
        assert_eq!(output.surface.pixel(0, 0), Some(Color::WHITE));
        assert_eq!(output.surface.pixel(1, 1), Some(Color::rgb(255, 127, 127)));
        assert_eq!(output.diagnostics, []);
    }

    fn reference_axis_gradient(
        reference: &mut Surface,
        gradient: &LinearGradient,
        device_offset: PhysicalPoint,
        clip: Option<&ClipRegion>,
    ) -> bool {
        let rect = super::translate_rect(gradient.rect, device_offset);
        let Some(visible) = super::intersection(Some(rect), clip.map_or(rect, |c| c.rect)) else {
            return false;
        };
        let start = super::translate_point(gradient.start, device_offset);
        let end = super::translate_point(gradient.end, device_offset);
        let dx = end.x - start.x;
        let dy = end.y - start.y;
        let squared = dx * dx + dy * dy;
        for y in super::floor_to_u32(visible.origin.y)
            ..super::ceil_to_u32(visible.bottom().min(super::u32_to_f32(reference.height())))
        {
            for x in super::floor_to_u32(visible.origin.x)
                ..super::ceil_to_u32(visible.right().min(super::u32_to_f32(reference.width())))
            {
                let coverage =
                    super::pixel_coverage(clip, clip.and_then(super::RectCellClip::of), x, y);
                if coverage > 0.0 {
                    let point_x = super::u32_to_f32(x) + 0.5 - start.x;
                    let point_y = super::u32_to_f32(y) + 0.5 - start.y;
                    let progress = (point_x * dx + point_y * dy) / squared;
                    let color =
                        super::gradient_color_at(&gradient.stops, progress, gradient.repeating);
                    let index = reference.index(x, y).unwrap();
                    reference.pixels[index] =
                        super::blend(reference.pixels[index], color, coverage);
                }
            }
        }
        true
    }

    #[test]
    fn persistent_compositor_row_workers_keep_disjoint_output_and_failure() {
        let Some(pool) = super::compositor_row_pool() else {
            // Restricted platforms may refuse native helper threads; the
            // serial fallback remains required and is tested below.
            let mut pixels = [Color::BLACK; 16];
            assert!(super::paint_independent_rows(
                &mut pixels,
                4,
                0,
                true,
                |rows, _| {
                    rows.fill(Color::WHITE);
                    true
                }
            ));
            assert_eq!(pixels, [Color::WHITE; 16]);
            return;
        };
        assert_eq!(pool.current_num_threads(), 2);
        let mut pixels = [Color::BLACK; 16];
        let calls = AtomicUsize::new(0);
        for pass in 0..4 {
            let done = super::paint_independent_rows(&mut pixels, 4, 0, true, |rows, first| {
                assert!(
                    std::thread::current()
                        .name()
                        .is_some_and(|name| name.starts_with("render-rows-"))
                );
                calls.fetch_add(1, Ordering::Relaxed);
                let color = if first == 0 {
                    Color::WHITE
                } else {
                    Color::rgb(7, 11, 13)
                };
                rows.fill(color);
                pass != 3 || first != 0
            });
            assert_eq!(done, pass != 3);
            assert_eq!(&pixels[..8], &[Color::WHITE; 8]);
            assert_eq!(&pixels[8..], &[Color::rgb(7, 11, 13); 8]);
        }
        assert_eq!(calls.load(Ordering::Relaxed), 8);
        assert!(std::ptr::eq(pool, super::compositor_row_pool().unwrap()));
    }

    #[test]
    fn opaque_axis_gradient_matches_independent_per_pixel_reference() {
        for vertical in [false, true] {
            for reverse in [false, true] {
                for repeating in [false, true] {
                    for region in [
                        None,
                        Some(ClipRegion::rect(PhysicalRect::new(2.25, 3.75, 18.0, 11.5))),
                        Some(ClipRegion::rect(PhysicalRect::new(-0.75, 0.25, 39.0, 20.0))),
                        Some(ClipRegion::rect(PhysicalRect::new(12.4, 4.25, 0.25, 13.0))),
                    ] {
                        let (start_axis, end_axis) = if reverse {
                            (24.25, -0.75)
                        } else {
                            (-0.75, 24.25)
                        };
                        let axis = |a| {
                            if vertical {
                                PhysicalPoint { x: 2.5, y: a }
                            } else {
                                PhysicalPoint { x: a, y: 2.5 }
                            }
                        };
                        let gradient = LinearGradient {
                            rect: PhysicalRect::new(0.75, 1.25, 33.5, 19.25),
                            start: axis(start_axis),
                            end: axis(end_axis),
                            stops: vec![
                                GradientStop {
                                    offset: 0.125,
                                    color: Color::rgb(13, 66, 255),
                                },
                                GradientStop {
                                    offset: 0.5,
                                    color: Color::rgb(255, 32, 6),
                                },
                                GradientStop {
                                    offset: 0.5,
                                    color: Color::rgb(255, 255, 33),
                                },
                                GradientStop {
                                    offset: 0.875,
                                    color: Color::rgb(9, 40, 88),
                                },
                            ],
                            interpolation: None,
                            repeating,
                        };
                        let mut actual = Surface::new(40, 24, Color::rgb(77, 2, 99));
                        let mut reference = actual.clone();
                        let clip = region.as_ref();
                        let device_offset = PhysicalPoint { x: 0.25, y: -0.5 };
                        let visible =
                            reference_axis_gradient(&mut reference, &gradient, device_offset, clip);
                        assert!(super::paint_linear_gradient(
                            &mut actual,
                            &gradient,
                            device_offset,
                            clip,
                            None
                        ));
                        assert_eq!(
                            actual.pixels(),
                            reference.pixels(),
                            "axis={vertical} reverse={reverse} repeat={repeating}"
                        );
                        let before_cancelled = actual.clone();
                        if visible && region.is_none() {
                            assert!(!super::paint_linear_gradient(
                                &mut actual,
                                &gradient,
                                device_offset,
                                clip,
                                Some(&Cancelled)
                            ));
                            assert_eq!(actual.pixels(), before_cancelled.pixels());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn rectangular_translucent_and_diagonal_gradients_match_scalar_sources() {
        let directions = [
            PhysicalPoint { x: 56.75, y: 0.0 },
            PhysicalPoint { x: 0.0, y: 47.25 },
            PhysicalPoint { x: 49.75, y: 39.5 },
            PhysicalPoint { x: -51.0, y: 43.25 },
        ];
        for direction in directions {
            for repeating in [false, true] {
                for alpha in [255, 127, 0] {
                    for backdrop in [
                        Color::WHITE,
                        Color::rgba(19, 33, 67, 127),
                        Color::rgba(23, 17, 189, 0),
                    ] {
                        let gradient = LinearGradient {
                            rect: PhysicalRect::new(1.25, 0.75, 77.5, 67.25),
                            start: PhysicalPoint { x: 1.25, y: 3.25 },
                            end: PhysicalPoint {
                                x: 1.25 + direction.x,
                                y: 3.25 + direction.y,
                            },
                            stops: vec![
                                GradientStop {
                                    offset: 0.125,
                                    color: Color::rgba(11, 22, 200, alpha),
                                },
                                GradientStop {
                                    offset: 0.5,
                                    color: Color::rgba(255, 1, 88, 255),
                                },
                                GradientStop {
                                    offset: 0.5,
                                    color: Color::rgba(71, 255, 31, alpha),
                                },
                                GradientStop {
                                    offset: 0.875,
                                    color: Color::rgba(255, 81, 33, alpha),
                                },
                            ],
                            interpolation: None,
                            repeating,
                        };
                        let mut actual = Surface::new(80, 70, backdrop);
                        let mut reference = actual.clone();
                        let offset = PhysicalPoint { x: -0.25, y: 0.5 };
                        let clip = ClipRegion::rect(PhysicalRect::new(3.5, 4.25, 72.5, 53.75));
                        assert!(reference_axis_gradient(
                            &mut reference,
                            &gradient,
                            offset,
                            Some(&clip)
                        ));
                        assert!(super::paint_linear_gradient(
                            &mut actual,
                            &gradient,
                            offset,
                            Some(&clip),
                            None
                        ));
                        assert_eq!(
                            actual.pixels(),
                            reference.pixels(),
                            "direction={direction:?} repeat={repeating} alpha={alpha} backdrop={backdrop:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn gradients_use_legacy_premultiplication_and_authored_color_functions() {
        use crate::document::{Document, DocumentRenderOptions};
        let document = Document::parse(
            r"<!doctype html><style>
            body{margin:0;background:white}div{width:201px;height:21px}
            .a{background:linear-gradient(to right in hsl longer hue,red 0px,blue 201px)}
            .b{background:linear-gradient(to right in hsl,red 0px,color-mix(in hsl longer hue,red,blue),blue 201px)}
            .c{background:linear-gradient(to right,red,transparent)}
            .d{background:linear-gradient(to right,rgb(none 255 0),red)}
            .e{background:linear-gradient(to right in oklab,rgb(0 255 0),red)}
            .f{background:linear-gradient(red)}
            </style><div class=a></div><div class=b></div><div class=c></div><div class=d></div><div class=e></div><div class=f></div>",
        );
        let mut options = DocumentRenderOptions::default();
        options.layout.viewport = PhysicalSize {
            width: 201.0,
            height: 126.0,
        };
        let output = document.render_reference(options);
        assert_eq!(output.diagnostics.raster, []);
        let surface = output.raster.surface;
        for x in 0..201 {
            let a = surface.pixel(x, 10).unwrap();
            let b = surface.pixel(x, 31).unwrap();
            assert!(
                a.red.abs_diff(b.red) <= 1
                    && a.green.abs_diff(b.green) <= 1
                    && a.blue.abs_diff(b.blue) <= 1,
                "authored longer hue and equivalent midpoint differ at {x}: {a:?} {b:?}"
            );
            assert_eq!(
                surface.pixel(x, 73),
                surface.pixel(x, 94),
                "missing analogous channel/default Oklab mismatch"
            );
        }
        assert_eq!(surface.pixel(100, 52), Some(Color::rgb(255, 128, 128)));
        assert_eq!(surface.pixel(100, 115), Some(Color::rgb(255, 0, 0)));
    }

    #[test]
    fn explicit_gradient_interpolation_samples_color_spaces_and_geometry() {
        use crate::document::{Document, DocumentRenderOptions};
        let doc = Document::parse(
            r"<!doctype html><style>
            html,body{margin:0;background:white} div{width:201px;height:21px}
            #a{background-image:linear-gradient(90deg in srgb,red,blue)}
            #b{background-image:linear-gradient(in srgb-linear 90deg,red,blue)}
            #c{background-image:linear-gradient(to right in hsl shorter hue,red,blue)}
            #d{background-image:linear-gradient(in hsl longer hue to right,red,blue)}
            #e{background-image:linear-gradient(90deg in oklab,red,blue)}
            #f{background-image:linear-gradient(90deg in oklch,red,blue)}
            #g{background-image:linear-gradient(90deg in srgb,rgba(255,0,0,0),blue)}
            #h{background-image:repeating-linear-gradient(90deg in hsl,red 0%,blue 50%)}
            #i{background-image:radial-gradient(circle 100px at center in srgb-linear,red,blue)}
            #j{background-image:conic-gradient(from 90deg in hsl,red,blue)}
            #k{background-image:linear-gradient(90deg,red,blue)}
            #l{background-image:radial-gradient(ellipse in srgb-linear at center,red,blue)}
            #m{background-image:linear-gradient(90deg in oklch,rgb(120,80,80),rgb(90,100,150))}
            </style><div id=a></div><div id=b></div><div id=c></div><div id=d></div><div id=e></div><div id=f></div><div id=g></div><div id=h></div><div id=i></div><div id=j></div><div id=k></div><div id=l></div><div id=m></div>",
        );
        let mut options = DocumentRenderOptions::default();
        options.layout.viewport = PhysicalSize {
            width: 201.0,
            height: 273.0,
        };
        let out = doc.render_reference(options);
        assert_eq!(out.diagnostics.raster, []);
        let surface = out.raster.surface;
        // At the exact middle of a 201px horizontal gradient, independent
        // CSS color-space mathematics and Chrome159 give these colors.
        // Device rounding/dithering can differ by one channel value.
        for (row, x, expected) in [
            (0, 100, Color::rgb(128, 0, 128)),
            (1, 100, Color::rgb(188, 0, 188)),
            (2, 100, Color::rgb(255, 0, 255)),
            (3, 100, Color::rgb(0, 255, 0)),
            (4, 100, Color::rgb(140, 83, 162)),
            // Independent double-precision CSS Color 4 Local MINDE gives
            // (183,0,190). Chrome159 instead clips the negative raw green,
            // yielding (186,0,194). Preserve standards gamut mapping rather
            // than weakening this test to accept arbitrary differences.
            (5, 100, Color::rgb(183, 0, 190)),
            (6, 100, Color::rgb(128, 128, 255)),
            (7, 100, Color::rgb(255, 0, 0)),
            (8, 150, Color::rgb(188, 0, 188)),
            (9, 25, Color::rgb(255, 0, 255)),
            (10, 100, Color::rgb(128, 0, 128)),
            (11, 100, Color::WHITE),
            (12, 100, Color::rgb(118, 84, 118)),
        ] {
            let actual = surface.pixel(x, row * 21 + 10).unwrap();
            assert!(
                actual.red.abs_diff(expected.red) <= 1
                    && actual.green.abs_diff(expected.green) <= 1
                    && actual.blue.abs_diff(expected.blue) <= 1
                    && actual.alpha == expected.alpha,
                "row {row}: {actual:?} versus {expected:?}"
            );
        }
        let linear = out
            .display
            .list
            .items()
            .iter()
            .find_map(|item| {
                if let DisplayCommand::LinearGradient(g) = &item.command {
                    Some(g)
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(
            linear.start.y.to_bits(),
            linear.end.y.to_bits(),
            "90deg is a true horizontal axis"
        );
    }

    #[test]
    fn cpu_reference_rasterizer_paints_linear_gradients() {
        let dom = Dom::new();
        let rect = PhysicalRect::new(0.0, 0.0, 4.0, 1.0);
        let gradient = LinearGradient {
            rect,
            start: PhysicalPoint { x: 0.0, y: 0.0 },
            end: PhysicalPoint { x: 4.0, y: 0.0 },
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    color: Color::rgb(255, 0, 0),
                },
                GradientStop {
                    offset: 1.0,
                    color: Color::rgb(0, 0, 255),
                },
            ],
            interpolation: None,
            repeating: false,
        };
        let list = DisplayList {
            dom_revision: dom.revision(),
            viewport: PhysicalSize {
                width: 4.0,
                height: 1.0,
            },
            items: vec![DisplayItem {
                id: DisplayItemId {
                    source: None,
                    fragment_hint: 0,
                    phase: PaintPhase::Background,
                    ordinal: 0,
                },
                fragment: FragmentId::from_index(0),
                source: None,
                bounds: rect,
                coordinate_space: PaintCoordinateSpace::Document,
                command: DisplayCommand::LinearGradient(gradient),
            }],
        };

        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &NoGlyphMasks);
        let left = output.surface.pixel(0, 0).expect("left gradient pixel");
        let right = output.surface.pixel(3, 0).expect("right gradient pixel");
        assert!(left.red > left.blue);
        assert!(right.blue > right.red);
        assert_eq!(output.diagnostics, []);
    }

    #[test]
    fn cpu_reference_rasterizer_paints_conic_gradients() {
        let dom = Dom::new();
        let rect = PhysicalRect::new(0.0, 0.0, 4.0, 4.0);
        let gradient = ConicGradient {
            rect,
            center: PhysicalPoint { x: 2.0, y: 2.0 },
            from_angle: 0.0,
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    color: Color::rgb(255, 0, 0),
                },
                GradientStop {
                    offset: 0.5,
                    color: Color::rgb(0, 0, 255),
                },
                GradientStop {
                    offset: 1.0,
                    color: Color::rgb(255, 0, 0),
                },
            ],
            interpolation: None,
            repeating: false,
        };
        let list = DisplayList {
            dom_revision: dom.revision(),
            viewport: PhysicalSize {
                width: 4.0,
                height: 4.0,
            },
            items: vec![DisplayItem {
                id: DisplayItemId {
                    source: None,
                    fragment_hint: 0,
                    phase: PaintPhase::Background,
                    ordinal: 0,
                },
                fragment: FragmentId::from_index(0),
                source: None,
                bounds: rect,
                coordinate_space: PaintCoordinateSpace::Document,
                command: DisplayCommand::ConicGradient(gradient),
            }],
        };

        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &NoGlyphMasks);
        let top_right = output.surface.pixel(3, 0).expect("top-right cone");
        let bottom_right = output.surface.pixel(3, 3).expect("bottom-right cone");
        let top_left = output.surface.pixel(0, 0).expect("top-left cone");
        // 0deg points up and angles grow clockwise: the top-right ray is
        // nearest red, the bottom-right ray is nearest blue, and the seam at
        // 360deg returns to red.
        assert!(top_right.red > top_right.blue);
        assert!(bottom_right.blue > bottom_right.red);
        assert!(top_left.red > top_left.blue);
        assert_eq!(output.diagnostics, []);
    }

    #[test]
    fn cpu_reference_rasterizer_repeats_linear_gradient_stops() {
        let dom = Dom::new();
        let rect = PhysicalRect::new(0.0, 0.0, 8.0, 1.0);
        let gradient = LinearGradient {
            rect,
            start: PhysicalPoint { x: 0.0, y: 0.0 },
            end: PhysicalPoint { x: 8.0, y: 0.0 },
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    color: Color::rgb(255, 0, 0),
                },
                GradientStop {
                    offset: 0.25,
                    color: Color::rgb(0, 0, 255),
                },
            ],
            interpolation: None,
            repeating: true,
        };
        let list = DisplayList {
            dom_revision: dom.revision(),
            viewport: PhysicalSize {
                width: 8.0,
                height: 1.0,
            },
            items: vec![DisplayItem {
                id: DisplayItemId {
                    source: None,
                    fragment_hint: 0,
                    phase: PaintPhase::Background,
                    ordinal: 0,
                },
                fragment: FragmentId::from_index(0),
                source: None,
                bounds: rect,
                coordinate_space: PaintCoordinateSpace::Document,
                command: DisplayCommand::LinearGradient(gradient),
            }],
        };

        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &NoGlyphMasks);
        let first = output.surface.pixel(0, 0).expect("first period");
        let second = output.surface.pixel(2, 0).expect("second period");
        let third = output.surface.pixel(3, 0).expect("third period");
        assert_eq!(first, Color::rgb(191, 0, 64));
        assert_eq!(second, first);
        assert_eq!(third, Color::rgb(64, 0, 191));
        assert_eq!(output.diagnostics, []);
    }

    #[test]
    fn cpu_reference_rasterizer_repeats_radial_gradient_stops() {
        let dom = Dom::new();
        let rect = PhysicalRect::new(0.0, 0.0, 12.0, 1.0);
        let gradient = RadialGradient {
            rect,
            center: PhysicalPoint { x: 0.0, y: 0.5 },
            radius_x: 4.0,
            radius_y: 4.0,
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    color: Color::rgb(255, 0, 0),
                },
                GradientStop {
                    offset: 0.5,
                    color: Color::rgb(0, 0, 255),
                },
            ],
            interpolation: None,
            repeating: true,
        };
        let list = DisplayList {
            dom_revision: dom.revision(),
            viewport: PhysicalSize {
                width: 12.0,
                height: 1.0,
            },
            items: vec![DisplayItem {
                id: DisplayItemId {
                    source: None,
                    fragment_hint: 0,
                    phase: PaintPhase::Background,
                    ordinal: 0,
                },
                fragment: FragmentId::from_index(0),
                source: None,
                bounds: rect,
                coordinate_space: PaintCoordinateSpace::Document,
                command: DisplayCommand::RadialGradient(gradient),
            }],
        };

        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &NoGlyphMasks);
        let first = output.surface.pixel(0, 0).expect("first ring");
        let second = output.surface.pixel(4, 0).expect("second ring");
        let third = output.surface.pixel(8, 0).expect("third ring");
        let opposite = output.surface.pixel(1, 0).expect("opposite phase");
        assert_eq!(first, Color::rgb(191, 0, 64));
        assert_eq!(second, first);
        assert_eq!(third, first);
        assert_eq!(opposite, Color::rgb(64, 0, 191));
        assert_eq!(output.diagnostics, []);
    }

    #[test]
    fn cpu_reference_rasterizer_clips_rounded_boxes_and_paints_shadows() {
        let dom = Dom::new();
        let rect = PhysicalRect::new(2.0, 2.0, 6.0, 4.0);
        let id = |phase, ordinal| DisplayItemId {
            source: None,
            fragment_hint: 0,
            phase,
            ordinal,
        };
        let list = DisplayList {
            dom_revision: dom.revision(),
            viewport: PhysicalSize {
                width: 12.0,
                height: 10.0,
            },
            items: vec![
                DisplayItem {
                    id: id(PaintPhase::BoxShadow, 0),
                    fragment: FragmentId::from_index(0),
                    source: None,
                    bounds: PhysicalRect::new(0.0, 0.0, 12.0, 10.0),
                    coordinate_space: PaintCoordinateSpace::Document,
                    command: DisplayCommand::BoxShadow(BoxShadowPaint {
                        rect,
                        offset: PhysicalPoint { x: 0.0, y: 1.0 },
                        blur_radius: 2.0,
                        spread_radius: 0.0,
                        color: Color::rgba(0, 0, 0, 128),
                        inset: false,
                        radii: CornerRadii {
                            top_left: 2.0,
                            top_right: 2.0,
                            bottom_right: 2.0,
                            bottom_left: 2.0,
                        },
                    }),
                },
                DisplayItem {
                    id: id(PaintPhase::Background, 1),
                    fragment: FragmentId::from_index(0),
                    source: None,
                    bounds: rect,
                    coordinate_space: PaintCoordinateSpace::Document,
                    command: DisplayCommand::PushClip(ClipShape::RoundedRect {
                        rect,
                        radii: CornerRadii {
                            top_left: 2.0,
                            top_right: 2.0,
                            bottom_right: 2.0,
                            bottom_left: 2.0,
                        },
                    }),
                },
                DisplayItem {
                    id: id(PaintPhase::Background, 2),
                    fragment: FragmentId::from_index(0),
                    source: None,
                    bounds: rect,
                    coordinate_space: PaintCoordinateSpace::Document,
                    command: DisplayCommand::SolidRect {
                        rect,
                        color: Color::rgb(30, 120, 220),
                    },
                },
                DisplayItem {
                    id: id(PaintPhase::Background, 3),
                    fragment: FragmentId::from_index(0),
                    source: None,
                    bounds: rect,
                    coordinate_space: PaintCoordinateSpace::Document,
                    command: DisplayCommand::PopClip,
                },
            ],
        };

        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &NoGlyphMasks);

        assert_eq!(output.surface.pixel(4, 3), Some(Color::rgb(30, 120, 220)));
        assert_ne!(output.surface.pixel(2, 2), Some(Color::rgb(30, 120, 220)));
        assert_ne!(output.surface.pixel(4, 7), Some(Color::WHITE));
        assert_eq!(output.diagnostics, []);
    }

    /// A clip made of a rectangle and one or more rounded rectangles keeps the
    /// row-copy fast path for the fully covered interior, and every cell is
    /// still painted exactly once: overlapping edge bands must not blend the
    /// same translucent fill twice.
    #[test]
    fn translated_rounded_clip_strips_match_per_cell_coverage() {
        use super::{
            blend, composite_clip_region, composite_surface_with_clip_shapes, pixel_coverage,
        };

        let rounded =
            |rect, top_left, top_right, bottom_right, bottom_left| ClipShape::RoundedRect {
                rect,
                radii: CornerRadii {
                    top_left,
                    top_right,
                    bottom_right,
                    bottom_left,
                },
            };
        let cases = [
            vec![rounded(
                PhysicalRect::new(1.25, 2.5, 126.5, 86.25),
                4.0,
                16.0,
                24.0,
                11.0,
            )],
            vec![
                rounded(
                    PhysicalRect::new(-4.25, 1.25, 130.25, 86.5),
                    14.0,
                    16.0,
                    9.0,
                    5.0,
                ),
                rounded(
                    PhysicalRect::new(7.5, -1.75, 105.25, 91.75),
                    22.0,
                    11.0,
                    19.0,
                    15.0,
                ),
                ClipShape::Rect(PhysicalRect::new(4.75, 3.5, 119.0, 78.75)),
            ],
            vec![rounded(
                PhysicalRect::new(45.5, 21.5, 31.0, 31.0),
                15.5,
                15.5,
                15.5,
                15.5,
            )],
        ];
        let mut source = Surface::new(150, 90, Color::TRANSPARENT);
        for (i, pixel) in source.pixels_mut().iter_mut().enumerate() {
            *pixel = Color::rgba(
                u8::try_from(i % 251).unwrap(),
                88,
                157,
                [0, 32, 128, 255][i % 4],
            );
        }
        for shapes in cases {
            let clip = composite_clip_region(&shapes).unwrap();
            for (dx, dy) in [(-25, -11), (0, 0), (16, 7), (90, 72)] {
                for opacity in [1.0, 0.37] {
                    let background = Color::rgba(19, 65, 123, 240);
                    let mut expected = Surface::new(140, 100, background);
                    let mut actual = expected.clone();
                    for y in 0..expected.height() {
                        for x in 0..expected.width() {
                            let Ok(sx) = u32::try_from(i64::from(x) - dx) else {
                                continue;
                            };
                            let Ok(sy) = u32::try_from(i64::from(y) - dy) else {
                                continue;
                            };
                            let Some(color) = source.pixel(sx, sy) else {
                                continue;
                            };
                            let coverage = pixel_coverage(Some(&clip), None, x, y);
                            if coverage > 0.0 && color.alpha != 0 {
                                let index = expected.index(x, y).unwrap();
                                expected.pixels[index] =
                                    blend(background, color, opacity * coverage);
                            }
                        }
                    }
                    assert!(composite_surface_with_clip_shapes(
                        &mut actual,
                        &source,
                        Transform2D {
                            translate_x: super::i64_to_f32(dx),
                            translate_y: super::i64_to_f32(dy),
                            ..Transform2D::default()
                        },
                        opacity,
                        &shapes,
                        Some(&NoRasterCancellation),
                    ));
                    assert_eq!(
                        actual, expected,
                        "shape clip {shapes:?}, translation ({dx},{dy}), opacity {opacity}"
                    );
                }
            }
        }
    }

    #[test]
    fn nested_rect_and_rounded_clips_paint_each_cell_once() {
        let dom = Dom::new();
        let id = |ordinal| DisplayItemId {
            source: None,
            fragment_hint: 0,
            phase: PaintPhase::Background,
            ordinal,
        };
        let shape = |ordinal: usize, command| DisplayItem {
            id: id(u32::try_from(ordinal).expect("test ordinal fits")),
            fragment: FragmentId::from_index(0),
            source: None,
            bounds: PhysicalRect::new(0.0, 0.0, 16.0, 16.0),
            coordinate_space: PaintCoordinateSpace::Document,
            command,
        };
        let radii = |radius| CornerRadii {
            top_left: radius,
            top_right: radius,
            bottom_right: radius,
            bottom_left: radius,
        };
        let color = Color::rgba(255, 0, 0, 128);
        let list = DisplayList {
            dom_revision: dom.revision(),
            viewport: PhysicalSize {
                width: 16.0,
                height: 16.0,
            },
            items: vec![
                shape(
                    0,
                    DisplayCommand::PushClip(ClipShape::Rect(PhysicalRect::new(
                        0.0, 0.0, 16.0, 16.0,
                    ))),
                ),
                shape(
                    1,
                    DisplayCommand::PushClip(ClipShape::RoundedRect {
                        rect: PhysicalRect::new(2.0, 2.0, 10.0, 10.0),
                        radii: radii(3.0),
                    }),
                ),
                shape(
                    2,
                    DisplayCommand::PushClip(ClipShape::RoundedRect {
                        rect: PhysicalRect::new(3.0, 3.0, 8.0, 8.0),
                        radii: radii(2.0),
                    }),
                ),
                shape(
                    3,
                    DisplayCommand::SolidRect {
                        rect: PhysicalRect::new(0.0, 0.0, 16.0, 16.0),
                        color,
                    },
                ),
                shape(4, DisplayCommand::PopClip),
                shape(5, DisplayCommand::PopClip),
                shape(6, DisplayCommand::PopClip),
            ],
        };
        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &NoGlyphMasks);
        let once = super::blend(Color::WHITE, color, 1.0);
        assert_eq!(output.surface.pixel(7, 7), Some(once), "interior fill");
        assert_eq!(
            output.surface.pixel(7, 3),
            Some(once),
            "an edge-band cell fully inside every shape must still blend once"
        );
        assert_eq!(
            output.surface.pixel(2, 2),
            Some(Color::WHITE),
            "the outer rounded corner is outside the clip"
        );
        assert_eq!(
            output.surface.pixel(2, 8),
            Some(Color::WHITE),
            "the inner rounded clip excludes this cell"
        );
        assert_eq!(
            output.surface.pixel(14, 8),
            Some(Color::WHITE),
            "the rectangle and rounded clips exclude this cell"
        );
        assert_eq!(output.diagnostics, []);
    }

    fn black_box_shadow(
        rect: PhysicalRect,
        offset: PhysicalPoint,
        blur_radius: f32,
        spread_radius: f32,
        inset: bool,
        radii: CornerRadii,
    ) -> BoxShadowPaint {
        BoxShadowPaint {
            rect,
            offset,
            blur_radius,
            spread_radius,
            color: Color::rgb(0, 0, 0),
            inset,
            radii,
        }
    }

    #[test]
    fn tall_shadow_compacted_rows_match_every_dense_blur_pixel() {
        use super::{PreparedRoundedShape, ShadowAxisPlan, ShadowMaskPlan, build_box_shadow_mask};
        for (x, y, w, h, top, bottom, radius) in [
            (10.25, 5.5, 85.75, 560.5, -8, 600, 1),
            (10.25, -115.25, 85.75, 560.5, -12, 310, 9),
            (-23.3125, -17.875, 103.75, 801.5, -25, 824, 20),
            (4.0, 10.0, 100.0, 320.0, 50, 280, 5),
            (4.5, 10.125, 55.25, 90.0, 0, 110, 22),
        ] {
            let shape = PreparedRoundedShape::new(
                PhysicalRect::new(x, y, w, h),
                CornerRadii {
                    top_left: 3.75,
                    top_right: 12.5,
                    bottom_left: 17.0,
                    bottom_right: 1.0,
                },
            );
            let width = 150;
            let height = usize::try_from(bottom - top).unwrap();
            let plan = ShadowAxisPlan::for_rows(&shape, top, height, radius);
            if h > 110.0 {
                assert!(plan.omitted > 0);
            }
            for inset in [false, true] {
                let dense = build_box_shadow_mask(
                    &shape,
                    (-30, top),
                    (width, height),
                    radius,
                    inset,
                    ShadowMaskPlan::default(),
                    None,
                )
                .unwrap();
                let compact = build_box_shadow_mask(
                    &shape,
                    (-30, top),
                    (width, height),
                    radius,
                    inset,
                    ShadowMaskPlan {
                        rows: plan,
                        columns: ShadowAxisPlan::default(),
                    },
                    None,
                )
                .unwrap();
                assert_eq!(compact.len(), width * plan.retained_length(height));
                for row in 0..height {
                    assert_eq!(
                        compact.row(row),
                        dense.row(row),
                        "row {row}, radius {radius}, inset {inset}"
                    );
                }
            }
        }
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "compare the admitted and refused ordered background proofs against full original pixel replay"
    )]
    fn outer_shadow_opaque_background_lookahead_is_bit_exact() {
        let rect = PhysicalRect::new(61.25, 43.625, 233.5, 149.125);
        let radii = CornerRadii {
            top_left: 12.75,
            top_right: 24.25,
            bottom_right: 6.0,
            bottom_left: 18.375,
        };
        let ambient = PhysicalRect::new(28.5, 20.75, 314.0, 219.25);
        let origin = PhysicalPoint { x: 3.25, y: 5.5 };
        let rasterizer = CpuRasterizer;
        for case in 0..10 {
            let mut items = Vec::new();
            if case == 8 {
                items.push(command_item(
                    0,
                    DisplayCommand::PushStackingContext(stacking_context(
                        Transform2D::default(),
                        0.72,
                    )),
                ));
            }
            if case == 4 || case == 9 {
                let shape = if case == 9 {
                    ClipShape::RoundedRect {
                        rect: ambient,
                        radii,
                    }
                } else {
                    ClipShape::Rect(ambient)
                };
                items.push(command_item(1, DisplayCommand::PushClip(shape)));
            }
            let shadow_position = items.len();
            for (ordinal, offset, blur, spread) in [
                (2, PhysicalPoint { x: -3.5, y: 6.25 }, 24.0, 3.5),
                (3, PhysicalPoint { x: 1.0, y: 5.5 }, 9.5, -1.75),
            ] {
                let mut item = command_item(
                    ordinal,
                    DisplayCommand::BoxShadow(BoxShadowPaint {
                        rect,
                        offset,
                        blur_radius: blur,
                        spread_radius: spread,
                        color: Color::rgba(35, 60, 100, 149),
                        inset: false,
                        radii,
                    }),
                );
                item.bounds = PhysicalRect::new(0.0, 0.0, 360.0, 360.0);
                item.id.phase = PaintPhase::BoxShadow;
                items.push(item);
            }
            let rounded = matches!(case, 1 | 4 | 8 | 9);
            if case == 5 {
                items.push(command_item(
                    4,
                    DisplayCommand::SolidRect {
                        rect: PhysicalRect::new(0.0, 0.0, 8.0, 8.0),
                        color: Color::BLACK,
                    },
                ));
                // An unrelated paint command must not become the pair.
                items.last_mut().unwrap().fragment = FragmentId::from_index(1);
            }
            if rounded {
                let mut clip = command_item(
                    5,
                    DisplayCommand::PushClip(ClipShape::RoundedRect { rect, radii }),
                );
                clip.bounds = rect;
                items.push(clip);
            }
            if case != 7 {
                let mut fill = command_item(
                    6,
                    DisplayCommand::SolidRect {
                        rect,
                        color: if case == 2 {
                            Color::rgba(244, 231, 207, 123)
                        } else {
                            Color::rgb(244, 231, 207)
                        },
                    },
                );
                fill.bounds = rect;
                if case == 3 {
                    fill.fragment = FragmentId::from_index(1);
                } else if case == 6 {
                    fill.coordinate_space = PaintCoordinateSpace::Viewport;
                }
                items.push(fill);
            }
            if rounded {
                items.push(command_item(7, DisplayCommand::PopClip));
            }
            if case == 4 || case == 9 {
                items.push(command_item(8, DisplayCommand::PopClip));
            }
            if case == 8 {
                items.push(command_item(9, DisplayCommand::PopStackingContext));
            }
            let list = item_list(360.0, items);
            for background in [
                Color::WHITE,
                Color::TRANSPARENT,
                Color::rgba(50, 80, 110, 130),
            ] {
                let mut reference = super::RasterState::new(360, 360, background, origin, None);
                for (index, item) in list.items().iter().enumerate() {
                    if index == shadow_position {
                        let cover = reference.opaque_shadow_cover(
                            item,
                            &list.items()[index + 1..],
                            reference.item_offset(item.coordinate_space),
                            reference.current_clip().as_ref(),
                        );
                        if matches!(case, 0 | 1 | 4 | 8 | 9) {
                            assert!(cover.is_some(), "admissible case {case}");
                        } else {
                            assert!(cover.is_none(), "refused case {case}");
                        }
                        assert!(
                            reference
                                .opaque_shadow_cover(
                                    item,
                                    &[],
                                    reference.item_offset(item.coordinate_space),
                                    reference.current_clip().as_ref()
                                )
                                .is_none()
                        );
                    }
                    // Empty suffix is the original complete per-item raster.
                    reference.process_item(item, &[], &NoGlyphMasks, None);
                }
                let expected = reference.finish();
                let actual =
                    rasterizer.rasterize_viewport(&list, background, &NoGlyphMasks, origin);
                assert_eq!(actual, expected, "case {case}, background {background:?}");
                let slice = rasterizer.rasterize_item_slice(
                    list.items(),
                    list.viewport,
                    background,
                    &NoGlyphMasks,
                    origin,
                    None,
                );
                assert_eq!(
                    slice, expected,
                    "slice case {case}, background {background:?}"
                );
            }
        }
    }

    #[test]
    fn box_shadow_offset_moves_the_painted_shape_behind_the_element() {
        let rect = PhysicalRect::new(10.0, 10.0, 20.0, 20.0);
        let shadow = black_box_shadow(
            rect,
            PhysicalPoint { x: 30.0, y: 0.0 },
            0.0,
            0.0,
            false,
            CornerRadii::default(),
        );
        let list = command_items(
            PhysicalSize {
                width: 70.0,
                height: 40.0,
            },
            PhysicalRect::new(0.0, 0.0, 70.0, 40.0),
            vec![
                (0, DisplayCommand::BoxShadow(shadow)),
                (
                    1,
                    DisplayCommand::SolidRect {
                        rect,
                        color: Color::rgb(30, 120, 220),
                    },
                ),
            ],
        );
        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &NoGlyphMasks);
        // The element covers its own box; the shadow is displaced far enough
        // that it paints a separate shape over the background.
        assert_eq!(output.surface.pixel(15, 15), Some(Color::rgb(30, 120, 220)));
        assert_eq!(output.surface.pixel(45, 15), Some(Color::BLACK));
        assert_eq!(output.surface.pixel(35, 15), Some(Color::WHITE));
        assert_eq!(output.diagnostics, []);
    }

    #[test]
    fn box_shadow_spread_expands_the_painted_shape() {
        let rect = PhysicalRect::new(20.0, 20.0, 20.0, 20.0);
        let shadow = black_box_shadow(
            rect,
            PhysicalPoint::default(),
            0.0,
            5.0,
            false,
            CornerRadii::default(),
        );
        let list = command_items(
            PhysicalSize {
                width: 50.0,
                height: 50.0,
            },
            rect,
            vec![(0, DisplayCommand::BoxShadow(shadow))],
        );
        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &NoGlyphMasks);
        assert_eq!(output.surface.pixel(17, 30), Some(Color::BLACK));
        assert_eq!(output.surface.pixel(30, 17), Some(Color::BLACK));
        assert_eq!(output.surface.pixel(13, 30), Some(Color::WHITE));
        assert_eq!(output.surface.pixel(25, 25), Some(Color::BLACK));
    }

    #[test]
    fn box_shadow_rounded_corners_clip_the_shape() {
        let rect = PhysicalRect::new(10.0, 10.0, 40.0, 40.0);
        let radii = CornerRadii {
            top_left: 20.0,
            top_right: 20.0,
            bottom_right: 20.0,
            bottom_left: 20.0,
        };
        let shadow = black_box_shadow(rect, PhysicalPoint::default(), 0.0, 0.0, false, radii);
        let list = command_items(
            PhysicalSize {
                width: 60.0,
                height: 60.0,
            },
            rect,
            vec![(0, DisplayCommand::BoxShadow(shadow))],
        );
        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &NoGlyphMasks);
        assert_eq!(output.surface.pixel(30, 30), Some(Color::BLACK));
        assert_eq!(output.surface.pixel(30, 12), Some(Color::BLACK));
        assert_eq!(output.surface.pixel(11, 11), Some(Color::WHITE));
        assert_eq!(output.surface.pixel(12, 12), Some(Color::WHITE));
        assert_eq!(output.surface.pixel(17, 17), Some(Color::BLACK));

        let shape = PreparedRoundedShape::new(rect, radii);
        for x in 5..55 {
            for y in 5..55 {
                let coverage = shape.coverage(i64::from(x), i64::from(y));
                assert!(
                    (0.0..=1.0).contains(&coverage),
                    "coverage {coverage} at ({x}, {y})"
                );
            }
        }
    }

    #[test]
    fn inset_box_shadow_paints_only_inside_the_border_box() {
        let rect = PhysicalRect::new(10.0, 10.0, 30.0, 30.0);
        let shadow = black_box_shadow(
            rect,
            PhysicalPoint::default(),
            6.0,
            0.0,
            true,
            CornerRadii::default(),
        );
        let list = command_items(
            PhysicalSize {
                width: 60.0,
                height: 60.0,
            },
            rect,
            vec![(0, DisplayCommand::BoxShadow(shadow))],
        );
        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &NoGlyphMasks);
        // Outside the border box stays untouched.
        assert_eq!(output.surface.pixel(5, 25), Some(Color::WHITE));
        assert_eq!(output.surface.pixel(9, 25), Some(Color::WHITE));
        assert_eq!(output.surface.pixel(25, 5), Some(Color::WHITE));
        // The inner edge is shadowed, the blurred band reaches a few pixels
        // inward, and the middle of the box stays clear.
        assert_ne!(output.surface.pixel(10, 25), Some(Color::WHITE));
        assert_ne!(output.surface.pixel(35, 35), Some(Color::WHITE));
        assert_eq!(output.surface.pixel(25, 25), Some(Color::WHITE));
    }

    #[test]
    fn box_shadow_blur_fades_monotonically_and_stays_inside_damage_bounds() {
        let rect = PhysicalRect::new(10.0, 10.0, 20.0, 20.0);
        let shadow = black_box_shadow(
            rect,
            PhysicalPoint::default(),
            12.0,
            0.0,
            false,
            CornerRadii::default(),
        );
        let list = command_items(
            PhysicalSize {
                width: 64.0,
                height: 64.0,
            },
            rect,
            vec![(0, DisplayCommand::BoxShadow(shadow))],
        );
        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &NoGlyphMasks);
        let mut previous_red = 0_u8;
        for x in 30..42 {
            let pixel = output.surface.pixel(x, 20).expect("shadow falloff pixel");
            assert!(
                pixel.red >= previous_red,
                "falloff increased red at x={x}: {pixel:?}"
            );
            previous_red = pixel.red;
        }
        // The damage bounds end exactly 12px beyond the shadow shape.
        assert_eq!(output.surface.pixel(42, 20), Some(Color::WHITE));
        assert_eq!(output.surface.pixel(43, 20), Some(Color::WHITE));
        assert_eq!(output.surface.pixel(20, 42), Some(Color::WHITE));
    }

    #[test]
    #[ignore = "manual performance check: rasterizes a large blurred box shadow"]
    fn box_shadow_raster_benchmark() {
        use std::time::Instant;

        let rect = PhysicalRect::new(100.0, 100.0, 1000.0, 100.0);
        let shadow = black_box_shadow(
            rect,
            PhysicalPoint::default(),
            40.0,
            0.0,
            false,
            CornerRadii::default(),
        );
        let runs = 3;

        let mut new_surface = Surface::new(1200, 800, Color::WHITE);
        let start = Instant::now();
        for _ in 0..runs {
            assert!(paint_box_shadow(
                &mut new_surface,
                &shadow,
                PhysicalPoint::default(),
                None,
                None,
                None
            ));
        }
        let new_elapsed = start.elapsed() / runs;

        let mut old_surface = Surface::new(1200, 800, Color::WHITE);
        let start = Instant::now();
        for _ in 0..runs {
            assert!(paint_box_shadow_analytic(
                &mut old_surface,
                &shadow,
                PhysicalPoint::default(),
                None,
                None
            ));
        }
        let old_elapsed = start.elapsed() / runs;

        println!(
            "box-shadow 1000x100 blur 40 on 1200x800: old analytic={old_elapsed:?}, new mask={new_elapsed:?}"
        );
    }

    /// The ring fast path skips the inner box and still classifies each edge
    /// with the per-pixel miter rule.
    #[test]
    fn solid_border_paints_edges_and_leaves_the_interior_untouched() {
        let rect = PhysicalRect::new(4.0, 4.0, 12.0, 10.0);
        let border = BorderPaint {
            rect,
            widths: EdgeSizes {
                top: 2.0,
                right: 2.0,
                bottom: 2.0,
                left: 2.0,
            },
            colors: [
                Color::rgb(220, 30, 30),
                Color::rgb(30, 180, 60),
                Color::rgb(40, 70, 220),
                Color::rgb(20, 20, 20),
            ],
            styles: [BorderStyle::Solid; 4],
            radii: CornerRadii::default(),
        };
        let list = item_list(24.0, vec![command_item(0, DisplayCommand::Border(border))]);

        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &NoGlyphMasks);

        // Top, right, bottom and left bands each carry their own colour.
        assert_eq!(output.surface.pixel(9, 4), Some(Color::rgb(220, 30, 30)));
        assert_eq!(output.surface.pixel(15, 9), Some(Color::rgb(30, 180, 60)));
        assert_eq!(output.surface.pixel(9, 13), Some(Color::rgb(40, 70, 220)));
        assert_eq!(output.surface.pixel(4, 9), Some(Color::rgb(20, 20, 20)));
        // The whole inner box stays background; the ring pass must not have
        // painted the interior it skips.
        for y in 6..12 {
            for x in 6..14 {
                assert_eq!(
                    output.surface.pixel(x, y),
                    Some(Color::WHITE),
                    "interior ({x}, {y})"
                );
            }
        }
        // Outside the border box is untouched.
        assert_eq!(output.surface.pixel(2, 2), Some(Color::WHITE));
        assert_eq!(output.surface.pixel(17, 9), Some(Color::WHITE));
    }

    #[test]
    fn cpu_reference_rasterizer_paints_continuous_rounded_border_rings() {
        let dom = Dom::new();
        // Fractional origin and a large radius relative to a thin border
        // width reproduce the sub-pixel geometry of real page borders.
        let rect = PhysicalRect::new(2.6, 2.7, 60.0, 24.0);
        let radii = CornerRadii {
            top_left: 12.0,
            top_right: 12.0,
            bottom_right: 12.0,
            bottom_left: 12.0,
        };
        let border = BorderPaint {
            rect,
            widths: EdgeSizes {
                top: 1.5,
                right: 1.5,
                bottom: 1.5,
                left: 1.5,
            },
            colors: [Color::rgb(30, 120, 220); 4],
            styles: [BorderStyle::Solid; 4],
            radii,
        };
        let list = DisplayList {
            dom_revision: dom.revision(),
            viewport: PhysicalSize {
                width: 66.0,
                height: 30.0,
            },
            items: vec![DisplayItem {
                id: DisplayItemId {
                    source: None,
                    fragment_hint: 0,
                    phase: PaintPhase::Border,
                    ordinal: 0,
                },
                fragment: FragmentId::from_index(0),
                source: None,
                bounds: rect,
                coordinate_space: PaintCoordinateSpace::Document,
                command: DisplayCommand::Border(border),
            }],
        };

        let output = CpuRasterizer.rasterize(&list, Color::WHITE, &NoGlyphMasks);

        // The outer corner stays outside the rounded ring.
        assert_eq!(output.surface.pixel(2, 2), Some(Color::WHITE));
        // Straight edge pixels inside the band are strongly border-colored.
        for x in 16..48 {
            let pixel = output.surface.pixel(x, 2).expect("top edge pixel");
            assert!(
                pixel.blue > 200 && pixel.red < 200,
                "top edge at {x}: {pixel:?}"
            );
        }
        // The arc of the top-left corner must not fade out: walk the
        // mid-band circle (radius = radii - width / 2 around the corner
        // center) and require every touched pixel to carry strong border
        // coverage.
        let center = (rect.origin.x + 12.0, rect.origin.y + 12.0);
        let mid_radius = 12.0 - 0.75;
        let steps = 64_u32;
        for step in 0..steps {
            #[allow(
                clippy::cast_precision_loss,
                reason = "sample indices are small; f32 precision is sufficient"
            )]
            let fraction = step as f32 / steps as f32;
            let angle = std::f32::consts::PI + std::f32::consts::FRAC_PI_2 * fraction;
            let x = center.0 + mid_radius * angle.cos();
            let y = center.1 + mid_radius * angle.sin();
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "arc sample coordinates are non-negative and far below u32::MAX"
            )]
            let (px, py) = (x.floor().max(0.0) as u32, y.floor().max(0.0) as u32);
            let pixel = output.surface.pixel(px, py).expect("arc pixel");
            assert!(
                pixel.red < 180,
                "rounded border ring fades out at ({x:.2},{y:.2}): {pixel:?}"
            );
        }
        assert_eq!(output.diagnostics, []);
    }

    #[test]
    fn viewport_origin_scrolls_document_items_but_not_viewport_items() {
        let dom = Dom::new();
        let make_item = |ordinal, y, size, color, coordinate_space| DisplayItem {
            id: DisplayItemId {
                source: None,
                fragment_hint: ordinal,
                phase: PaintPhase::Background,
                ordinal,
            },
            fragment: FragmentId::from_index(0),
            source: None,
            bounds: PhysicalRect::new(0.0, y, size, size),
            coordinate_space,
            command: DisplayCommand::SolidRect {
                rect: PhysicalRect::new(0.0, y, size, size),
                color,
            },
        };
        let list = DisplayList {
            dom_revision: dom.revision(),
            viewport: PhysicalSize {
                width: 2.0,
                height: 2.0,
            },
            items: vec![
                make_item(
                    0,
                    2.0,
                    2.0,
                    Color::rgb(0, 0, 255),
                    PaintCoordinateSpace::Document,
                ),
                make_item(
                    1,
                    0.0,
                    1.0,
                    Color::rgb(255, 0, 0),
                    PaintCoordinateSpace::Viewport,
                ),
            ],
        };

        let output = CpuRasterizer.rasterize_viewport(
            &list,
            Color::WHITE,
            &NoGlyphMasks,
            crate::layout::PhysicalPoint { x: 0.0, y: 2.0 },
        );

        // The document item moved into view, then the viewport-attached item
        // painted over it without moving.
        assert_eq!(output.surface.pixel(0, 0), Some(Color::rgb(255, 0, 0)));
        assert_eq!(output.surface.pixel(1, 1), Some(Color::rgb(0, 0, 255)));
    }

    #[test]
    fn retained_damage_matches_a_complete_raster_for_direct_paint() {
        let previous = PaintScene::from_display_list(solid_list(Color::BLACK));
        let current = PaintScene::from_display_list(solid_list(Color::rgb(0, 0, 255)));
        let rasterizer = CpuRasterizer;
        let previous_output =
            rasterizer.rasterize(previous.display_list(), Color::WHITE, &NoGlyphMasks);
        let retained = RetainedFrame::new(
            previous.clone(),
            crate::layout::PhysicalPoint::default(),
            Color::WHITE,
            previous_output.surface,
        );
        let damage = current.damage_from(&previous);
        let partial = rasterizer
            .rasterize_request(
                RasterRequest::new(&current, Color::WHITE, &NoGlyphMasks)
                    .with_retained_damage(&retained, &damage),
                &NoRasterCancellation,
            )
            .expect("safe direct-paint damage should rasterize");
        let complete = rasterizer.rasterize(current.display_list(), Color::WHITE, &NoGlyphMasks);

        assert_eq!(partial, complete);
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "one independent retained/full oracle covers clip, overhang and epoch invalidation"
    )]
    fn retained_stable_clip_and_glyph_damage_matches_full_and_rejects_epoch_change() {
        struct StableMasks(u64, u8);
        impl GlyphMaskProvider for StableMasks {
            fn retained_mask_epoch(&self) -> Option<(u64, u64)> {
                Some((71, self.0))
            }
            fn mask(&self, _: FontInstanceId, _: GlyphId, _: f32) -> Option<GlyphMask> {
                Some(GlyphMask {
                    width: 16,
                    height: 12,
                    left: -7,
                    top: 9,
                    coverage: vec![self.1; 16 * 12],
                })
            }
        }
        let clip = PhysicalRect::new(5.25, 5.75, 70.5, 50.25);
        let rect = PhysicalRect::new(9.5, 8.25, 15.0, 16.0);
        let build = |color, epoch, clip_rect| {
            let mut list = item_list(
                120.0,
                vec![
                    command_item(
                        0,
                        DisplayCommand::PushClip(ClipShape::RoundedRect {
                            rect: clip_rect,
                            radii: CornerRadii {
                                top_left: 8.5,
                                top_right: 5.0,
                                bottom_left: 10.0,
                                bottom_right: 6.0,
                            },
                        }),
                    ),
                    command_item(1, DisplayCommand::SolidRect { rect, color }),
                    command_item(
                        2,
                        DisplayCommand::GlyphRun(GlyphRun {
                            font: FontInstanceId(1),
                            font_size: 15.0,
                            color: Color::BLACK,
                            glyphs: vec![
                                GlyphInstance {
                                    glyph: GlyphId(5),
                                    position: PhysicalPoint { x: 20.0, y: 18.0 },
                                    advance: 2.0,
                                },
                                GlyphInstance {
                                    glyph: GlyphId(6),
                                    position: PhysicalPoint { x: 58.0, y: 31.0 },
                                    advance: 2.0,
                                },
                            ],
                        }),
                    ),
                    command_item(3, DisplayCommand::PopClip),
                ],
            );
            list.items[1].bounds = rect;
            // Deliberately put the run's logical bounds outside the dirty
            // region: its negative bearing still reaches the changed box.
            list.items[2].bounds = PhysicalRect::new(25.0, 16.0, 1.0, 1.0);
            PaintScene::from_display_list(list)
                .direct_damage_scene_with_glyphs(PhysicalPoint::default(), epoch)
        };
        let old = build(Color::WHITE, Some((71, 1)), clip).unwrap();
        let new = build(Color::rgb(20, 110, 190), Some((71, 1)), clip).unwrap();
        assert!(build(Color::WHITE, None, clip).is_none());
        assert!(
            build(Color::WHITE, Some((71, 2)), clip)
                .unwrap()
                .damage_from(&old)
                .is_full_repaint()
        );
        let changed_clip = PhysicalRect::new(7.0, 8.0, 60.0, 60.0);
        assert!(
            build(Color::WHITE, Some((71, 1)), changed_clip)
                .unwrap()
                .damage_from(&old)
                .is_full_repaint()
        );
        let raster = CpuRasterizer;
        let masks = StableMasks(1, 127);
        let retained = RetainedFrame::from_complete_raster(
            old.clone(),
            PhysicalPoint::default(),
            Color::WHITE,
            raster.rasterize(old.display_list(), Color::WHITE, &masks),
        )
        .unwrap();
        let damage = new.damage_from(&old);
        assert!(!damage.is_full_repaint());
        assert_eq!(
            new.tiles_for_damage(&damage, PhysicalPoint::default())
                .unwrap()
                .len(),
            1
        );
        for provider in [&masks, &StableMasks(2, 250)] {
            let partial = raster
                .rasterize_request(
                    RasterRequest::new(&new, Color::WHITE, provider)
                        .with_retained_damage(&retained, &damage),
                    &NoRasterCancellation,
                )
                .unwrap();
            let full = raster.rasterize(new.display_list(), Color::WHITE, provider);
            assert_eq!(partial, full);
        }
    }

    #[test]
    fn sparse_damage_matches_full_raster_on_fractional_translucent_edges() {
        let first = PhysicalRect::new(7.25, 8.5, 39.5, 40.25);
        let distant = PhysicalRect::new(680.25, 371.5, 39.5, 40.25);
        let middle = PhysicalRect::new(100.5, 20.25, 599.1, 400.5);
        let make = |color| {
            let mut list = item_list(800.5, vec![]);
            for (ordinal, rect, col) in [
                (
                    0,
                    middle,
                    Color {
                        red: 31,
                        green: 53,
                        blue: 83,
                        alpha: 130,
                    },
                ),
                (1, first, color),
                (2, distant, color),
            ] {
                let mut item =
                    command_item(ordinal, DisplayCommand::SolidRect { rect, color: col });
                item.bounds = rect;
                list.items.push(item);
            }
            PaintScene::from_display_list(list)
        };
        let old = make(Color {
            red: 255,
            green: 0,
            blue: 0,
            alpha: 140,
        });
        let new = make(Color {
            red: 0,
            green: 0,
            blue: 255,
            alpha: 170,
        });
        let rasterizer = CpuRasterizer;
        let origin = PhysicalPoint::default();
        let retained = RetainedFrame::new(
            old.clone(),
            origin,
            Color::WHITE,
            rasterizer
                .rasterize(old.display_list(), Color::WHITE, &NoGlyphMasks)
                .surface,
        );
        let damage = new.damage_from(&old);
        let tiles = new.tiles_for_damage(&damage, origin).unwrap();
        assert_eq!(
            tiles
                .iter()
                .map(|tile| (tile.row, tile.column))
                .collect::<Vec<_>>(),
            [(0, 0), (2, 5), (3, 5)]
        );
        let partial = rasterizer
            .rasterize_request(
                RasterRequest::new(&new, Color::WHITE, &NoGlyphMasks)
                    .with_retained_damage(&retained, &damage),
                &NoRasterCancellation,
            )
            .unwrap();
        let full = rasterizer.rasterize(new.display_list(), Color::WHITE, &NoGlyphMasks);
        assert_eq!(partial, full);
    }

    #[test]
    fn single_damage_uses_integer_edges_without_fractional_double_blending() {
        let rect = PhysicalRect::new(7.25, 8.5, 39.5, 40.25);
        let make = |color| {
            let mut item = command_item(0, DisplayCommand::SolidRect { rect, color });
            item.bounds = rect;
            PaintScene::from_display_list(item_list(256.5, vec![item]))
        };
        let old = make(Color::rgba(255, 0, 0, 140));
        let new = make(Color::rgba(0, 0, 255, 170));
        let rasterizer = CpuRasterizer;
        let origin = PhysicalPoint::default();
        let retained = RetainedFrame::new(
            old.clone(),
            origin,
            Color::WHITE,
            rasterizer
                .rasterize(old.display_list(), Color::WHITE, &NoGlyphMasks)
                .surface,
        );
        let damage = new.damage_from(&old);
        assert_eq!(new.tiles_for_damage(&damage, origin).unwrap().len(), 1);
        let partial = rasterizer
            .rasterize_request(
                RasterRequest::new(&new, Color::WHITE, &NoGlyphMasks)
                    .with_retained_damage(&retained, &damage),
                &NoRasterCancellation,
            )
            .unwrap();
        assert_eq!(
            partial,
            rasterizer.rasterize(new.display_list(), Color::WHITE, &NoGlyphMasks)
        );
    }

    #[test]
    fn cancelled_request_does_not_create_a_frame() {
        let scene = PaintScene::from_display_list(solid_list(Color::BLACK));
        let result = CpuRasterizer.rasterize_request(
            RasterRequest::new(&scene, Color::WHITE, &NoGlyphMasks),
            &Cancelled,
        );

        assert_eq!(result, Err(RasterCancelled));
    }

    fn stacking_context(transform: Transform2D, opacity: f32) -> StackingContext {
        StackingContext {
            opacity,
            transform,
            blend_mode: BlendMode::Normal,
            isolated: true,
            reason: CompositingReason::Transform,
            filter: None,
            mask: None,
        }
    }

    fn command_item(ordinal: u32, command: DisplayCommand) -> DisplayItem {
        DisplayItem {
            id: DisplayItemId {
                source: None,
                fragment_hint: 0,
                phase: PaintPhase::Background,
                ordinal,
            },
            fragment: FragmentId::from_index(0),
            source: None,
            bounds: PhysicalRect::new(0.0, 0.0, 16.0, 16.0),
            coordinate_space: PaintCoordinateSpace::Document,
            command,
        }
    }

    fn item_list(side: f32, items: Vec<DisplayItem>) -> DisplayList {
        let dom = Dom::new();
        DisplayList {
            dom_revision: dom.revision(),
            viewport: PhysicalSize {
                width: side,
                height: side,
            },
            items,
        }
    }

    #[test]
    fn pooled_stacking_context_surfaces_do_not_leak_sibling_pixels() {
        // The first context paints a red box outside the clip that is active
        // when it composites, so the red never reaches the root. The second
        // context reuses the pooled surface: if the red pixels survived the
        // reuse, its content box would include them and composite red into the
        // final image.
        let items = vec![
            command_item(
                0,
                DisplayCommand::PushStackingContext(stacking_context(Transform2D::default(), 0.5)),
            ),
            command_item(
                1,
                DisplayCommand::SolidRect {
                    rect: PhysicalRect::new(1.0, 1.0, 4.0, 4.0),
                    color: Color::rgb(255, 0, 0),
                },
            ),
            command_item(
                2,
                DisplayCommand::PushClip(ClipShape::Rect(PhysicalRect::new(10.0, 10.0, 5.0, 5.0))),
            ),
            command_item(3, DisplayCommand::PopStackingContext),
            command_item(4, DisplayCommand::PopClip),
            command_item(
                5,
                DisplayCommand::PushStackingContext(stacking_context(Transform2D::default(), 0.5)),
            ),
            command_item(
                6,
                DisplayCommand::SolidRect {
                    rect: PhysicalRect::new(9.0, 9.0, 4.0, 4.0),
                    color: Color::rgb(0, 255, 0),
                },
            ),
            command_item(7, DisplayCommand::PopStackingContext),
        ];
        let output = CpuRasterizer.rasterize(&item_list(20.0, items), Color::WHITE, &block_masks());
        let surface = &output.surface;
        assert_eq!(
            surface.pixel(1, 1),
            Some(Color::WHITE),
            "the second layer must not see the first layer's clipped red pixels"
        );
        let green = surface.pixel(11, 11).expect("second box pixel");
        assert_eq!((green.green, green.alpha), (255, 255));
        assert!(green.red < 200, "second box is green: {green:?}");
    }

    #[test]
    fn translation_stacking_context_shifts_rects_without_offscreen_pass() {
        let translation = Transform2D {
            translate_x: 3.0,
            translate_y: 2.0,
            ..Transform2D::default()
        };
        let translated = item_list(
            8.0,
            vec![
                command_item(
                    0,
                    DisplayCommand::PushStackingContext(stacking_context(translation, 1.0)),
                ),
                command_item(
                    1,
                    DisplayCommand::SolidRect {
                        rect: PhysicalRect::new(1.0, 1.0, 2.0, 2.0),
                        color: Color::rgb(0, 0, 255),
                    },
                ),
                command_item(2, DisplayCommand::PopStackingContext),
                // Painted after the pop, so it must not inherit the shift.
                command_item(
                    3,
                    DisplayCommand::SolidRect {
                        rect: PhysicalRect::new(0.0, 0.0, 1.0, 1.0),
                        color: Color::rgb(0, 255, 0),
                    },
                ),
            ],
        );
        let direct = item_list(
            8.0,
            vec![
                command_item(
                    0,
                    DisplayCommand::SolidRect {
                        rect: PhysicalRect::new(4.0, 3.0, 2.0, 2.0),
                        color: Color::rgb(0, 0, 255),
                    },
                ),
                command_item(
                    1,
                    DisplayCommand::SolidRect {
                        rect: PhysicalRect::new(0.0, 0.0, 1.0, 1.0),
                        color: Color::rgb(0, 255, 0),
                    },
                ),
            ],
        );

        let shifted = CpuRasterizer.rasterize(&translated, Color::WHITE, &NoGlyphMasks);
        let expected = CpuRasterizer.rasterize(&direct, Color::WHITE, &NoGlyphMasks);

        assert_eq!(shifted.surface, expected.surface);
        assert_eq!(shifted.diagnostics, []);
    }

    #[test]
    fn identity_stacking_context_with_opacity_matches_direct_alpha_paint() {
        let opacity = f32::from(128_u8) / 255.0;
        let grouped = item_list(
            6.0,
            vec![
                command_item(
                    0,
                    DisplayCommand::PushStackingContext(stacking_context(
                        Transform2D::default(),
                        opacity,
                    )),
                ),
                command_item(
                    1,
                    DisplayCommand::SolidRect {
                        rect: PhysicalRect::new(1.0, 1.0, 2.0, 2.0),
                        color: Color::rgb(255, 0, 0),
                    },
                ),
                command_item(2, DisplayCommand::PopStackingContext),
            ],
        );
        let direct = item_list(
            6.0,
            vec![command_item(
                0,
                DisplayCommand::SolidRect {
                    rect: PhysicalRect::new(1.0, 1.0, 2.0, 2.0),
                    color: Color::rgba(255, 0, 0, 128),
                },
            )],
        );

        let grouped_output = CpuRasterizer.rasterize(&grouped, Color::WHITE, &NoGlyphMasks);
        let direct_output = CpuRasterizer.rasterize(&direct, Color::WHITE, &NoGlyphMasks);

        assert_eq!(grouped_output.surface, direct_output.surface);
        assert_eq!(grouped_output.diagnostics, []);
    }

    #[test]
    fn scale_stacking_context_magnifies_content() {
        let scale = Transform2D {
            scale_x: 2.0,
            scale_y: 2.0,
            ..Transform2D::default()
        };
        let scaled = item_list(
            24.0,
            vec![
                command_item(
                    0,
                    DisplayCommand::PushStackingContext(stacking_context(scale, 1.0)),
                ),
                command_item(
                    1,
                    DisplayCommand::SolidRect {
                        rect: PhysicalRect::new(0.0, 0.0, 10.0, 10.0),
                        color: Color::rgb(255, 0, 0),
                    },
                ),
                command_item(2, DisplayCommand::PopStackingContext),
            ],
        );

        let output = CpuRasterizer.rasterize(&scaled, Color::WHITE, &NoGlyphMasks);

        // Interior samples land fully inside the magnified rectangle.
        assert_eq!(output.surface.pixel(0, 0), Some(Color::rgb(255, 0, 0)));
        assert_eq!(output.surface.pixel(5, 5), Some(Color::rgb(255, 0, 0)));
        assert_eq!(output.surface.pixel(4, 6), Some(Color::rgb(255, 0, 0)));
        // The rectangle doubles to 20x20; beyond it the background stays.
        assert_eq!(output.surface.pixel(21, 21), Some(Color::WHITE));
        assert_eq!(output.surface.pixel(23, 0), Some(Color::WHITE));
        // The boundary pixel is a quarter-covered blend of red and
        // transparency.
        assert_eq!(
            output.surface.pixel(19, 19),
            Some(Color::rgb(255, 191, 191))
        );
        assert_eq!(output.diagnostics, []);
    }

    #[test]
    fn rotate_stacking_context_turns_a_horizontal_bar_upright() {
        // rotate(90deg) about the document origin, shifted back into view:
        // p' = (16 - y, x).
        let rotation = Transform2D {
            scale_x: 0.0,
            skew_x: -1.0,
            skew_y: 1.0,
            scale_y: 0.0,
            translate_x: 16.0,
            translate_y: 0.0,
        };
        let rotated = item_list(
            16.0,
            vec![
                command_item(
                    0,
                    DisplayCommand::PushStackingContext(stacking_context(rotation, 1.0)),
                ),
                command_item(
                    1,
                    DisplayCommand::SolidRect {
                        rect: PhysicalRect::new(2.0, 6.0, 8.0, 2.0),
                        color: Color::rgb(255, 0, 0),
                    },
                ),
                command_item(2, DisplayCommand::PopStackingContext),
            ],
        );

        let output = CpuRasterizer.rasterize(&rotated, Color::WHITE, &NoGlyphMasks);

        // The horizontal bar (x 2..10, y 6..8) becomes a vertical bar at
        // columns 9-10 and rows 2..10.
        assert_eq!(output.surface.pixel(9, 5), Some(Color::rgb(255, 0, 0)));
        assert_eq!(output.surface.pixel(10, 8), Some(Color::rgb(255, 0, 0)));
        assert_eq!(output.surface.pixel(8, 5), Some(Color::WHITE));
        assert_eq!(output.surface.pixel(11, 5), Some(Color::WHITE));
        assert_eq!(output.surface.pixel(9, 1), Some(Color::WHITE));
        assert_eq!(output.diagnostics, []);
    }

    #[test]
    fn scaled_stacking_context_blends_with_layer_opacity() {
        let scale = Transform2D {
            scale_x: 2.0,
            scale_y: 2.0,
            ..Transform2D::default()
        };
        let scaled = item_list(
            24.0,
            vec![
                command_item(
                    0,
                    DisplayCommand::PushStackingContext(stacking_context(scale, 0.5)),
                ),
                command_item(
                    1,
                    DisplayCommand::SolidRect {
                        rect: PhysicalRect::new(0.0, 0.0, 10.0, 10.0),
                        color: Color::rgb(255, 0, 0),
                    },
                ),
                command_item(2, DisplayCommand::PopStackingContext),
            ],
        );

        let output = CpuRasterizer.rasterize(&scaled, Color::WHITE, &NoGlyphMasks);

        // Interior samples are pure red, blended at half opacity over white.
        assert_eq!(output.surface.pixel(5, 5), Some(Color::rgb(255, 128, 128)));
        assert_eq!(output.surface.pixel(0, 0), Some(Color::rgb(255, 128, 128)));
        // Outside the magnified rectangle the background is untouched.
        assert_eq!(output.surface.pixel(21, 21), Some(Color::WHITE));
        assert_eq!(output.diagnostics, []);
    }

    #[test]
    fn nested_vertical_flips_compose_through_their_pivots() {
        let outer = Transform2D {
            scale_y: -1.0,
            translate_y: 130.0,
            ..Transform2D::default()
        };
        let inner = Transform2D {
            scale_y: -1.0,
            translate_y: 90.0,
            ..Transform2D::default()
        };
        let nested = item_list(
            120.0,
            vec![
                command_item(
                    0,
                    DisplayCommand::PushStackingContext(stacking_context(outer, 1.0)),
                ),
                command_item(
                    1,
                    DisplayCommand::PushStackingContext(stacking_context(inner, 1.0)),
                ),
                command_item(
                    2,
                    DisplayCommand::SolidRect {
                        rect: PhysicalRect::new(1.0, 40.0, 2.0, 10.0),
                        color: Color::rgb(255, 0, 0),
                    },
                ),
                command_item(3, DisplayCommand::PopStackingContext),
                command_item(4, DisplayCommand::PopStackingContext),
            ],
        );
        let output = CpuRasterizer.rasterize(&nested, Color::WHITE, &NoGlyphMasks);
        // inner: y -> 90 - y (40..50 -> 40..50); outer: y -> 130 - y (-> 80..90).
        assert_eq!(output.surface.pixel(1, 80), Some(Color::rgb(255, 0, 0)));
        assert_eq!(output.surface.pixel(1, 89), Some(Color::rgb(255, 0, 0)));
        assert_eq!(output.surface.pixel(1, 40), Some(Color::WHITE));
        assert_eq!(output.diagnostics, []);
    }

    #[test]
    fn nested_translation_and_scale_contexts_compose() {
        let translate = Transform2D {
            translate_x: 4.0,
            ..Transform2D::default()
        };
        let scale = Transform2D {
            scale_x: 2.0,
            scale_y: 2.0,
            ..Transform2D::default()
        };
        let nested = item_list(
            16.0,
            vec![
                command_item(
                    0,
                    DisplayCommand::PushStackingContext(stacking_context(translate, 1.0)),
                ),
                command_item(
                    1,
                    DisplayCommand::PushStackingContext(stacking_context(scale, 1.0)),
                ),
                command_item(
                    2,
                    DisplayCommand::SolidRect {
                        rect: PhysicalRect::new(1.0, 1.0, 2.0, 2.0),
                        color: Color::rgb(255, 0, 0),
                    },
                ),
                command_item(3, DisplayCommand::PopStackingContext),
                command_item(4, DisplayCommand::PopStackingContext),
            ],
        );

        let output = CpuRasterizer.rasterize(&nested, Color::WHITE, &NoGlyphMasks);

        // The rect (1,1)-(3,3) doubles to (2,2)-(6,6), then the outer
        // translation shifts it to (6,2)-(10,6).
        assert_eq!(output.surface.pixel(6, 2), Some(Color::rgb(255, 0, 0)));
        assert_eq!(output.surface.pixel(7, 3), Some(Color::rgb(255, 0, 0)));
        assert_eq!(output.surface.pixel(8, 4), Some(Color::rgb(255, 0, 0)));
        assert_eq!(output.surface.pixel(4, 2), Some(Color::WHITE));
        assert_eq!(output.surface.pixel(10, 3), Some(Color::WHITE));
        assert_eq!(output.diagnostics, []);
    }

    #[test]
    fn singular_transform_stacking_context_paints_nothing() {
        let collapse = Transform2D {
            scale_x: 0.0,
            scale_y: 0.0,
            ..Transform2D::default()
        };
        let collapsed = item_list(
            6.0,
            vec![
                command_item(
                    0,
                    DisplayCommand::PushStackingContext(stacking_context(collapse, 1.0)),
                ),
                command_item(
                    1,
                    DisplayCommand::SolidRect {
                        rect: PhysicalRect::new(1.0, 1.0, 2.0, 2.0),
                        color: Color::rgb(0, 0, 255),
                    },
                ),
                command_item(2, DisplayCommand::PopStackingContext),
            ],
        );

        let output = CpuRasterizer.rasterize(&collapsed, Color::WHITE, &NoGlyphMasks);

        assert_eq!(output.surface, Surface::new(6, 6, Color::WHITE));
        assert_eq!(output.diagnostics, []);
    }

    #[test]
    fn warped_stacking_context_respects_enclosing_clip() {
        let scale = Transform2D {
            scale_x: 2.0,
            scale_y: 2.0,
            ..Transform2D::default()
        };
        let clipped = item_list(
            16.0,
            vec![
                command_item(
                    0,
                    DisplayCommand::PushClip(ClipShape::Rect(PhysicalRect::new(
                        0.0, 0.0, 8.0, 16.0,
                    ))),
                ),
                command_item(
                    1,
                    DisplayCommand::PushStackingContext(stacking_context(scale, 1.0)),
                ),
                command_item(
                    2,
                    DisplayCommand::SolidRect {
                        rect: PhysicalRect::new(2.0, 2.0, 4.0, 4.0),
                        color: Color::rgb(255, 0, 0),
                    },
                ),
                command_item(3, DisplayCommand::PopStackingContext),
                command_item(4, DisplayCommand::PopClip),
            ],
        );

        let output = CpuRasterizer.rasterize(&clipped, Color::WHITE, &NoGlyphMasks);

        // The rect doubles to (4,4)-(12,12), but only the half inside the
        // clip (x < 8) survives the composite.
        assert_eq!(output.surface.pixel(4, 4), Some(Color::rgb(255, 0, 0)));
        assert_eq!(output.surface.pixel(5, 5), Some(Color::rgb(255, 0, 0)));
        assert_eq!(output.surface.pixel(7, 7), Some(Color::rgb(255, 0, 0)));
        // Red source pixels warp here too, but the clip cuts them off.
        assert_eq!(output.surface.pixel(9, 9), Some(Color::WHITE));
        assert_eq!(output.diagnostics, []);
    }

    #[test]
    fn image_sampling_interpolates_between_source_pixels() {
        let image = crate::image::DecodedImage::from_pixels(
            2,
            2,
            vec![Color::BLACK, Color::WHITE, Color::WHITE, Color::BLACK],
        )
        .expect("2x2 image");
        let source = PhysicalRect::new(0.0, 0.0, 2.0, 2.0);
        assert_eq!(
            sample_image_bilinear(&image, 0.0, 0.0, source),
            Some(Color::BLACK)
        );
        assert_eq!(
            sample_image_bilinear(&image, 1.0, 0.0, source),
            Some(Color::WHITE)
        );
        let middle = sample_image_bilinear(&image, 0.5, 0.5, source).expect("midpoint");
        assert_eq!(middle, Color::rgb(128, 128, 128));

        // A source crop clamps to its own edge rather than reading pixels the
        // paint command excluded.
        let crop = PhysicalRect::new(0.0, 0.0, 1.0, 1.0);
        assert_eq!(
            sample_image_bilinear(&image, 0.75, 0.75, crop),
            Some(Color::BLACK)
        );
    }

    #[test]
    fn planar_destination_sampling_matches_packed_reference_for_fractional_crops_and_scales() {
        use std::sync::Arc;
        let (width, height) = (128u32, 72u32);
        let count = (width * height) as usize;
        for full_range in [false, true] {
            for matrix in [1, 2, 5, 6] {
                let frame = Arc::new(
                    render_js::video::decoder::PlanarVideoFrame::from_planes(
                        width,
                        height,
                        (0..count)
                            .map(|i| (i * 37 + i / 103) % 256)
                            .map(|i| i as u8)
                            .collect(),
                        (0..count / 4).map(|i| ((i * 13 + 1) % 256) as u8).collect(),
                        (0..count / 4)
                            .map(|i| ((i * 71 + 255) % 256) as u8)
                            .collect(),
                        full_range,
                        matrix,
                    )
                    .unwrap(),
                );
                let planar = Arc::new(crate::image::DecodedImage::from_planar_video(Arc::clone(
                    &frame,
                )));
                let packed =
                    crate::image::DecodedImage::from_rgba8(width, height, &frame.to_rgba())
                        .unwrap();
                for (source, dw, dh) in [
                    (PhysicalRect::new(0.0, 0.0, 128.0, 72.0), 128u32, 72u32),
                    (PhysicalRect::new(0.0, 0.0, 128.0, 72.0), 43, 24),
                    (PhysicalRect::new(0.0, 0.0, 128.0, 72.0), 64, 36),
                    (PhysicalRect::new(0.0, 0.0, 128.0, 72.0), 32, 18),
                    (PhysicalRect::new(0.0, 0.0, 120.0, 72.0), 20, 12),
                    (PhysicalRect::new(1.0, 1.0, 120.0, 66.0), 20, 11),
                    (PhysicalRect::new(2.25, 3.5, 89.75, 58.25), 57, 31),
                    (PhysicalRect::new(10.125, 15.75, 17.25, 12.5), 65, 48),
                    (PhysicalRect::new(1.25, 2.5, 0.5, 0.75), 7, 9),
                ] {
                    let surface = super::scaled_planar_surface(&planar, source, dw, dh)
                        .expect("bounded destination surface");
                    for y in 0..dh {
                        for x in 0..dw {
                            let sx = source.origin.x
                                + ((x as f32 + 0.5) / dw as f32) * source.size.width
                                - 0.5;
                            let sy = source.origin.y
                                + ((y as f32 + 0.5) / dh as f32) * source.size.height
                                - 0.5;
                            let expected = sample_image_bilinear(&packed, sx, sy, source).unwrap();
                            assert_eq!(
                                surface.pixels()[(y * dw + x) as usize],
                                expected,
                                "scaled {source:?} {dw}x{dh} at {x},{y}, matrix {matrix}/{full_range}"
                            );
                            assert_eq!(
                                sample_image_bilinear(&planar, sx, sy, source),
                                Some(expected),
                                "direct planar fractional sample"
                            );
                        }
                    }
                }
                // Retaining a destination surface must not pin a decoder frame.
                let weak = Arc::downgrade(&planar);
                drop(planar);
                assert!(weak.upgrade().is_none());
            }
        }
        let cache = super::PLANAR_SCALE_CACHE
            .get()
            .unwrap()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(cache.entries.len() <= super::MAX_PLANAR_SCALE_ENTRIES);
        assert!(cache.pixels <= super::MAX_PLANAR_SCALE_PIXELS);
    }

    #[test]
    fn planar_uhd_to_640x360_matches_previous_opaque_sampler_at_every_pixel() {
        let (width, height) = (3840u32, 2160u32);
        let count = (width * height) as usize;
        // Independent deterministic varied YUV samples, including saturation
        // and clipping extremes. Compare against the original four-neighbor
        // premultiplied float expression, not against the new integer kernel.
        let bytes = |len, mut state: u32| {
            (0..len)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    state as u8
                })
                .collect()
        };
        let frame = Arc::new(
            render_js::video::decoder::PlanarVideoFrame::from_planes(
                width,
                height,
                bytes(count, 12345),
                bytes(count / 4, 67890),
                bytes(count / 4, 24680),
                false,
                1,
            )
            .unwrap(),
        );
        assert!(frame.rgba_cell_midpoint(1, 0).is_none());
        assert!(frame.rgba_cell_midpoint(width, 0).is_none());
        assert!(frame.rgba_cell_midpoint(0, height).is_none());
        let image = Arc::new(crate::image::DecodedImage::from_planar_video(Arc::clone(
            &frame,
        )));
        let source = PhysicalRect::new(0.0, 0.0, 3840.0, 2160.0);
        let out = super::scaled_planar_surface(&image, source, 640, 360).unwrap();
        let xs = super::planar_axis(0.0, 3840.0, 640).unwrap();
        let ys = super::planar_axis(0.0, 2160.0, 360).unwrap();
        let mut exact_cells = 0;
        let (rows, remainder) = out.pixels().as_chunks::<640>();
        assert_eq!(remainder, []);
        for (row, y) in rows.iter().zip(ys) {
            for (&actual, &x) in row.iter().zip(&xs) {
                let [a, b, c, d] = frame
                    .rgba_quad(x.low, x.high, y.low, y.high)
                    .unwrap()
                    .map(|p| super::premultiplied(super::rgba_color(p)));
                let expected = super::unpremultiplied(super::PremultipliedColor::mix(
                    a, b, c, d, x.fraction, y.fraction,
                ));
                assert_eq!(actual, expected, "source {},{}", x.low, y.low);
                if x.fraction.to_bits() == 0.5f32.to_bits()
                    && y.fraction.to_bits() == 0.5f32.to_bits()
                    && x.low.is_multiple_of(2)
                    && y.low.is_multiple_of(2)
                {
                    exact_cells += 1;
                }
            }
        }
        assert!(exact_cells > 640 * 360 / 2);
    }

    #[test]
    fn fractional_vertical_blit_matches_general_warp() {
        let mut source = Surface::new(7, 9, Color::TRANSPARENT);
        for (index, pixel) in source.pixels_mut().iter_mut().enumerate() {
            let index = u8::try_from(index).unwrap();
            *pixel = Color::rgba(
                index.wrapping_mul(37),
                index.wrapping_mul(59),
                index.wrapping_mul(71),
                match index % 4 {
                    0 => 0,
                    1 => 255,
                    _ => index.wrapping_mul(19),
                },
            );
        }
        // Equal neighbors take the no-interpolation path, including the
        // translucent and opaque regions typical of flat page backgrounds.
        for index in 0..7 {
            source.pixels_mut()[7 + index] = source.pixels()[index];
        }
        for x_offset in [-3.0, 0.0, 2.0] {
            for y_offset in [-6.75, -1.5, -0.0625, 0.25, 3.875] {
                for opacity in [0.25, 1.0] {
                    for clip in [None, Some(PhysicalRect::new(0.25, 1.75, 6.5, 7.0))] {
                        let transform = Transform2D {
                            translate_x: x_offset,
                            translate_y: y_offset,
                            ..Transform2D::default()
                        };
                        let mut actual = Surface::new(9, 11, Color::rgb(24, 102, 211));
                        let mut reference = actual.clone();
                        assert!(super::composite_surface(
                            &mut actual,
                            &source,
                            transform,
                            opacity,
                            clip,
                            None
                        ));
                        // The explicit source clip disables the optimized
                        // vertical path, while retaining the same pixels.
                        assert!(super::warp_surface(
                            &mut reference,
                            &source,
                            (0, 0, 7, 9),
                            transform,
                            opacity,
                            clip,
                            Some(PhysicalRect::new(0.0, 0.0, 7.0, 9.0)),
                            PhysicalPoint::default(),
                            None,
                        ));
                        assert_eq!(
                            actual.pixels(),
                            reference.pixels(),
                            "{transform:?}, {clip:?}, opacity={opacity}"
                        );
                    }
                }
            }
        }
        let mut destination = Surface::new(7, 9, Color::WHITE);
        assert!(!super::composite_surface(
            &mut destination,
            &source,
            Transform2D {
                translate_y: 0.5,
                ..Transform2D::default()
            },
            1.0,
            None,
            Some(&Cancelled),
        ));
        assert!(
            destination
                .pixels()
                .iter()
                .all(|pixel| *pixel == Color::WHITE)
        );
    }

    #[test]
    fn deferred_rectangle_clips_round_each_original_edge_independently() {
        let source = Surface::new(10, 10, Color::BLACK);
        let mut destination = Surface::new(10, 10, Color::WHITE);
        let shapes = [ClipShape::Rect(PhysicalRect::new(1.25, 2.25, 4.5, 3.5))];
        assert!(super::composite_surface_with_clip_shapes(
            &mut destination,
            &source,
            Transform2D::default(),
            1.0,
            &shapes,
            None,
        ));
        for y in 0..10 {
            for x in 0..10 {
                let inside = (2..6).contains(&x) && (3..6).contains(&y);
                assert_eq!(
                    destination.pixel(x, y),
                    Some(if inside { Color::BLACK } else { Color::WHITE })
                );
            }
        }
    }

    /// An integer translation is blitted directly, so the fast row path must
    /// preserve the reference clip test for fractional clip edges: a pixel is
    /// visible exactly when its centre lies inside the clip.
    #[test]
    fn a_translated_blit_uses_pixel_centre_clip_testing() {
        let source = Surface::new(4, 4, Color::rgb(255, 0, 0));
        let mut destination = Surface::new(4, 4, Color::WHITE);
        let transform = Transform2D {
            translate_x: 1.0,
            ..Transform2D::default()
        };
        let clip = PhysicalRect::new(1.5, 0.5, 1.5, 3.0);
        assert!(super::composite_surface(
            &mut destination,
            &source,
            transform,
            1.0,
            Some(clip),
            None
        ));
        for y in 0..4 {
            for x in 0..4 {
                let expected = if (1..=2).contains(&x) && y < 3 {
                    Color::rgb(255, 0, 0)
                } else {
                    Color::WHITE
                };
                assert_eq!(destination.pixel(x, y), Some(expected), "pixel ({x}, {y})");
            }
        }
    }
}

#[cfg(test)]
mod scaled_image_lifetime_tests {
    use super::*;

    #[test]
    fn scaled_cache_does_not_own_original_after_last_scene() {
        let image = Arc::new(
            DecodedImage::from_pixels(1024, 768, vec![Color::rgb(17, 83, 149); 1024 * 768])
                .unwrap(),
        );
        let weak = Arc::downgrade(&image);
        let bounds = PhysicalRect::new(0.0, 0.0, 1024.0, 768.0);
        let first = scaled_image_surface(&image, bounds, 160, 120).unwrap();
        let second = scaled_image_surface(&image, bounds, 160, 120).unwrap();
        assert!(Arc::ptr_eq(&first, &second), "active source cache hit");
        assert_eq!(first.pixel(0, 0), Some(Color::rgb(17, 83, 149)));
        drop(image);
        assert_eq!(
            weak.strong_count(),
            0,
            "cache kept the full source allocation"
        );
        let surface = Arc::downgrade(&first);
        prune_unused_scaled_images();
        assert_eq!(
            surface.strong_count(),
            2,
            "only two callers own the derivative"
        );
        // An already returned derivative is independently usable after
        // source disposal, including while a render worker finishes.
        assert_eq!(second.pixel(159, 119), Some(Color::rgb(17, 83, 149)));
        drop(first);
        drop(second);
        assert_eq!(surface.strong_count(), 0);
        let replacement = Arc::new(
            DecodedImage::from_pixels(1024, 768, vec![Color::rgb(180, 26, 31); 1024 * 768])
                .unwrap(),
        );
        let new = scaled_image_surface(&replacement, bounds, 160, 120).unwrap();
        assert_eq!(new.pixel(0, 0), Some(Color::rgb(180, 26, 31)));
    }
}

#[cfg(test)]
mod fractional_solid_clip_tests {
    use super::*;

    #[test]
    fn rounded_tangent_solid_edges_only_cover_shared_samples() {
        let circle = PhysicalRect::new(8.0, 50.398_438, 100.0, 100.0);
        let radius = CornerRadii {
            top_left: 50.0,
            top_right: 50.0,
            bottom_left: 50.0,
            bottom_right: 50.0,
        };
        let clip = translated_clip_region(
            ClipShape::RoundedRect {
                rect: circle,
                radii: radius,
            },
            PhysicalPoint { x: 0.0, y: 0.0 },
        );
        for x in [21, 94] {
            let tangent =
                PhysicalRect::new(if x == 21 { 4.0 } else { 94.0 }, 47.398_438, 18.0, 18.0);
            assert!(pixel_coverage(Some(&clip), None, x, 65) > 0.0);
            assert!(solid_clip_coverage(tangent, Some(&clip), None, x, 65) <= 0.0);
            let overlap = PhysicalRect::new(tangent.origin.x, tangent.origin.y, 18.0, 19.0);
            assert!(solid_clip_coverage(overlap, Some(&clip), None, x, 65) > 0.0);
        }
    }
}

#[cfg(test)]
mod fractional_glyph_clip_tests {
    use super::*;

    #[test]
    fn rectangular_clip_matches_nearest_pixel_glyph_mask_origin() {
        let mask = GlyphMask {
            width: 4,
            height: 4,
            left: 0,
            top: 0,
            coverage: vec![255; 16],
        };
        for (origin, first) in [(1.398_437_5, 1), (1.625, 2)] {
            let clip = ClipRegion::rect(PhysicalRect::new(origin, origin, 2.0, 2.0));
            let mut surface = Surface::new(4, 4, Color::WHITE);
            assert!(paint_glyph(
                &mut surface,
                &mask,
                PhysicalPoint { x: 0.0, y: 0.0 },
                Color::BLACK,
                Some(&clip),
                None,
            ));
            for y in 0..4 {
                for x in 0..4 {
                    let inside = (first..first + 2).contains(&x) && (first..first + 2).contains(&y);
                    assert_eq!(
                        surface.pixel(x, y),
                        Some(if inside { Color::BLACK } else { Color::WHITE }),
                        "fractional clip {origin}: pixel {x},{y}",
                    );
                }
            }
        }
    }
}
