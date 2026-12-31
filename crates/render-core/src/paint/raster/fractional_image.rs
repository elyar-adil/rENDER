//! Packed still-image sampling on the actual fractional destination grid.
//!
//! A destination translation is NOT assumed to preserve its sampling phase:
//! the exact reference f32 expression is evaluated at every actual integer
//! coordinate. Cache equality compares all source-coordinate bits, including
//! the source crop. Reused derivatives omit clip/coverage by design: those are
//! applied each time at the destination, through the existing raster path.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use super::{
    ClipRegion, Color, DecodedImage, PhysicalRect, PremultipliedColor, RasterControl, RectCellClip,
    Surface, blend, floor_to_u32, i64_to_f32, pixel_coverage, premultiplied, u32_to_f32,
    unpremultiplied,
};

/// Bound actual retained derivative pixels plus key-axis words, separately
/// from the existing integer/planar surface caches. Source allocations are
/// weakly referenced, not owned. Key vectors are shared with FIFO metadata.
const MAX_CACHE_WORDS: usize = 4 * 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 256;
const MAX_DERIVATIVE_PIXELS: usize = 512 * 1024;
/// Limit parallel cold derivative generation as well as retained cache
/// storage. A worker unable to reserve scratch space paints directly.
const MAX_IN_FLIGHT_WORDS: usize = 2 * 1024 * 1024;
static IN_FLIGHT_WORDS: AtomicUsize = AtomicUsize::new(0);

struct BuildPermit(usize);

impl BuildPermit {
    fn acquire(grid: Grid, key: &Key) -> Option<Self> {
        let pixels = grid.width() as usize * grid.height() as usize;
        let axes = key.xs.capacity() + key.ys.capacity();
        let sample_words =
            std::mem::size_of::<PackedSample>().div_ceil(std::mem::size_of::<Color>());
        let words = pixels + axes * (sample_words + 1);
        let mut active = IN_FLIGHT_WORDS.load(Ordering::Relaxed);
        loop {
            let next = active
                .checked_add(words)
                .filter(|next| *next <= MAX_IN_FLIGHT_WORDS)?;
            match IN_FLIGHT_WORDS.compare_exchange_weak(
                active,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self(words)),
                Err(observed) => active = observed,
            }
        }
    }
}

impl Drop for BuildPermit {
    fn drop(&mut self) {
        IN_FLIGHT_WORDS.fetch_sub(self.0, Ordering::Relaxed);
    }
}

const MAX_SAMPLING_AXIS: i64 = 8192;
/// Restrict signed destination grid positions to exactly representable f32
/// integers; giant/offscreen geometry stays on the scalar reference path.
const MAX_GRID_COORD: f32 = 16_777_216.0;

#[derive(Clone, Copy)]
pub(super) struct PixelRect {
    pub(super) left: u32,
    pub(super) top: u32,
    pub(super) right: u32,
    pub(super) bottom: u32,
}

impl PixelRect {
    fn width(self) -> u32 {
        self.right.saturating_sub(self.left)
    }

    fn height(self) -> u32 {
        self.bottom.saturating_sub(self.top)
    }

    fn pixels(self) -> usize {
        (self.width() as usize).saturating_mul(self.height() as usize)
    }
}

#[derive(Clone, Copy)]
struct Grid {
    left: i64,
    top: i64,
    right: i64,
    bottom: i64,
}

impl Grid {
    fn new(destination: PhysicalRect) -> Option<Self> {
        let bounds = [
            destination.origin.x.floor(),
            destination.origin.y.floor(),
            destination.right().ceil(),
            destination.bottom().ceil(),
        ];
        if !bounds
            .iter()
            .all(|v| v.is_finite() && v.abs() <= MAX_GRID_COORD)
        {
            return None;
        }
        let [left, top, right, bottom] = bounds.map(|v| v as i64);
        let width = right - left;
        let height = bottom - top;
        if width <= 0 || height <= 0 || width > MAX_SAMPLING_AXIS || height > MAX_SAMPLING_AXIS {
            return None;
        }
        Some(Self {
            left,
            top,
            right,
            bottom,
        })
    }

    fn width(self) -> u32 {
        (self.right - self.left) as u32
    }

    fn height(self) -> u32 {
        (self.bottom - self.top) as u32
    }

    fn contains(self, visible: PixelRect) -> bool {
        i64::from(visible.left) >= self.left
            && i64::from(visible.top) >= self.top
            && i64::from(visible.right) <= self.right
            && i64::from(visible.bottom) <= self.bottom
    }

    fn key(
        self,
        image: &Arc<DecodedImage>,
        destination: PhysicalRect,
        source: PhysicalRect,
    ) -> Key {
        Key {
            image: Arc::as_ptr(image) as usize,
            source: [
                source.origin.x.to_bits(),
                source.origin.y.to_bits(),
                source.size.width.to_bits(),
                source.size.height.to_bits(),
            ],
            xs: coordinate_bits(
                self.left..self.right,
                destination.origin.x,
                destination.size.width,
                source.origin.x,
                source.size.width,
            ),
            ys: coordinate_bits(
                self.top..self.bottom,
                destination.origin.y,
                destination.size.height,
                source.origin.y,
                source.size.height,
            ),
        }
    }
}

#[derive(Debug, Eq, Hash, PartialEq)]
struct Key {
    image: usize,
    source: [u32; 4],
    xs: Vec<u32>,
    ys: Vec<u32>,
}

/// Exactly the old scalar calculation, including the bias of the actual f32
/// pixel centre and subtraction of the absolute destination origin. Never
/// replace this with a modulo/relative translation or an incrementing float.
fn coordinate_bits(
    positions: std::ops::Range<i64>,
    destination_origin: f32,
    destination_size: f32,
    source_origin: f32,
    source_size: f32,
) -> Vec<u32> {
    positions
        .map(|position| {
            let unit = (i64_to_f32(position) + 0.5 - destination_origin) / destination_size;
            let coordinate = source_origin + unit * source_size - 0.5;
            coordinate.to_bits()
        })
        .collect()
}

struct Entry {
    image: Weak<DecodedImage>,
    surface: Arc<Surface>,
    words: usize,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<Arc<Key>, Entry>,
    order: VecDeque<Arc<Key>>,
    words: usize,
    #[cfg(test)]
    peak_words: usize,
    #[cfg(test)]
    peak_entries: usize,
}

static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();

impl Cache {
    fn prune_unused(&mut self) {
        self.entries.retain(|_, entry| {
            if entry.image.strong_count() == 0 {
                self.words = self.words.saturating_sub(entry.words);
                false
            } else {
                true
            }
        });
        self.order.retain(|key| self.entries.contains_key(key));
    }

    fn insert(
        &mut self,
        key: Key,
        image: &Arc<DecodedImage>,
        surface: Arc<Surface>,
    ) -> Arc<Surface> {
        if let Some(entry) = self.entries.get(&key) {
            return Arc::clone(&entry.surface);
        }
        let words = surface.pixels.capacity() + key.xs.capacity() + key.ys.capacity();
        if words > MAX_CACHE_WORDS {
            return surface;
        }
        self.prune_unused();
        while self.entries.len() >= MAX_CACHE_ENTRIES
            || self.words.saturating_add(words) > MAX_CACHE_WORDS
        {
            let Some(old) = self.order.pop_front() else {
                return surface;
            };
            if let Some(entry) = self.entries.remove(&old) {
                self.words = self.words.saturating_sub(entry.words);
            }
        }
        let key = Arc::new(key);
        self.words += words;
        self.order.push_back(Arc::clone(&key));
        self.entries.insert(
            key,
            Entry {
                image: Arc::downgrade(image),
                surface: Arc::clone(&surface),
                words,
            },
        );
        #[cfg(test)]
        {
            self.peak_words = self.peak_words.max(self.words);
            self.peak_entries = self.peak_entries.max(self.entries.len());
        }
        surface
    }
}

pub(super) fn prune_unused() {
    if let Some(cache) = CACHE.get() {
        cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prune_unused();
    }
}

#[derive(Clone, Copy)]
struct PackedSample {
    low: usize,
    high: usize,
    fraction: f32,
}

/// Precompute the exact coordinate clamp, floor, selected-crop neighbour
/// clamps and fractional weights used by [`super::sample_image_bilinear`]. Still-image
/// source rectangles admitted here are entirely inside the decoded pixels.
#[allow(clippy::float_cmp)] // zero fractions match the exact scalar branch
fn packed_axis(
    coordinates: &[u32],
    origin: f32,
    size: f32,
    image_size: u32,
) -> Option<Vec<PackedSample>> {
    let maximum = (origin + size - 1.0).max(origin);
    let mut result = Vec::with_capacity(coordinates.len());
    for &bits in coordinates {
        let value = f32::from_bits(bits);
        if !value.is_finite() {
            return None;
        }
        let coordinate = value.clamp(origin, maximum);
        let first = floor_to_u32(coordinate);
        let fraction = coordinate - u32_to_f32(first);
        let low = u32_to_f32(first).clamp(origin, maximum) as u32;
        let high = u32_to_f32(first.checked_add(1)?).clamp(origin, maximum) as u32;
        if low >= image_size || high >= image_size || (fraction == 0.0 && low != first) {
            return None;
        }
        result.push(PackedSample {
            low: low as usize,
            high: high as usize,
            fraction,
        });
    }
    Some(result)
}

#[allow(clippy::float_cmp)] // exact scalar integer-coordinate fast path
#[inline]
fn sample_packed(top: &[Color], bottom: &[Color], x: PackedSample, y: PackedSample) -> Color {
    if x.fraction == 0.0 && y.fraction == 0.0 {
        return top[x.low];
    }
    unpremultiplied(PremultipliedColor::mix(
        premultiplied(top[x.low]),
        premultiplied(top[x.high]),
        premultiplied(bottom[x.low]),
        premultiplied(bottom[x.high]),
        x.fraction,
        y.fraction,
    ))
}

fn source_is_supported(image: &DecodedImage, source: PhysicalRect) -> bool {
    // Packed or planar decoder video must continue through its existing
    // specialized/fallback path. In particular do not materialize planes.
    !image.is_video_frame()
        && image.planar_video().is_none()
        && image.width() > 0
        && image.height() > 0
        && source.origin.x.is_finite()
        && source.origin.y.is_finite()
        && source.size.width.is_finite()
        && source.size.height.is_finite()
        && source.origin.x >= 0.0
        && source.origin.y >= 0.0
        && source.size.width > 0.0
        && source.size.height > 0.0
        && source.right() <= u32_to_f32(image.width())
        && source.bottom() <= u32_to_f32(image.height())
}

fn packed_rows(pixels: &[Color], stride: usize, y: PackedSample) -> (&[Color], &[Color]) {
    (
        &pixels[y.low * stride..(y.low + 1) * stride],
        &pixels[y.high * stride..(y.high + 1) * stride],
    )
}

fn build_derivative(
    image: &DecodedImage,
    grid: Grid,
    xs: &[PackedSample],
    ys: &[PackedSample],
    control: Option<&dyn RasterControl>,
) -> Option<Arc<Surface>> {
    let stride = image.width() as usize;
    let pixels = image.pixels();
    let mut surface = Surface::new(grid.width(), grid.height(), Color::TRANSPARENT);
    for (row, &y) in surface
        .pixels
        .chunks_exact_mut(grid.width() as usize)
        .zip(ys)
    {
        if control.is_some_and(RasterControl::is_cancelled) {
            return None;
        }
        let (top, bottom) = packed_rows(pixels, stride, y);
        for (output, &x) in row.iter_mut().zip(xs) {
            *output = sample_packed(top, bottom, x, y);
        }
    }
    if control.is_some_and(RasterControl::is_cancelled) {
        return None;
    }
    Some(Arc::new(surface))
}

fn paint_derivative(
    surface: &mut Surface,
    derivative: &Surface,
    grid: Grid,
    visible: PixelRect,
    clip: Option<&ClipRegion>,
    rect_clip: Option<RectCellClip>,
    control: Option<&dyn RasterControl>,
) -> bool {
    for y in visible.top..visible.bottom {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        let source_y = (i64::from(y) - grid.top) as usize;
        let source_x = (i64::from(visible.left) - grid.left) as usize;
        let start = source_y * derivative.width as usize + source_x;
        let source_row = &derivative.pixels[start..start + visible.width() as usize];
        let start = y as usize * surface.width as usize + visible.left as usize;
        let destination_row = &mut surface.pixels[start..start + visible.width() as usize];
        for ((x, destination), &sample) in (visible.left..visible.right)
            .zip(destination_row)
            .zip(source_row)
        {
            let coverage = pixel_coverage(clip, rect_clip, x, y);
            if coverage <= 0.0 {
                continue;
            }
            *destination = blend(*destination, sample, coverage);
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn paint_direct(
    surface: &mut Surface,
    image: &DecodedImage,
    xs: &[PackedSample],
    ys: &[PackedSample],
    visible: PixelRect,
    clip: Option<&ClipRegion>,
    rect_clip: Option<RectCellClip>,
    control: Option<&dyn RasterControl>,
) -> bool {
    let stride = image.width() as usize;
    let pixels = image.pixels();
    for (y, &sy) in (visible.top..visible.bottom).zip(ys) {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        let (top, bottom) = packed_rows(pixels, stride, sy);
        let start = y as usize * surface.width as usize + visible.left as usize;
        let destination_row = &mut surface.pixels[start..start + visible.width() as usize];
        for ((x, destination), &sx) in (visible.left..visible.right).zip(destination_row).zip(xs) {
            let coverage = pixel_coverage(clip, rect_clip, x, y);
            if coverage <= 0.0 {
                continue;
            }
            *destination = blend(*destination, sample_packed(top, bottom, sx, sy), coverage);
        }
    }
    true
}

/// Returns `None` to preserve the legacy scalar path for unsupported geometry,
/// video and out-of-bounds source crops. `Some(false)` observes cancellation.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_paint(
    surface: &mut Surface,
    image: &Arc<DecodedImage>,
    destination: PhysicalRect,
    source: PhysicalRect,
    visible: PixelRect,
    clip: Option<&ClipRegion>,
    rect_clip: Option<RectCellClip>,
    control: Option<&dyn RasterControl>,
) -> Option<bool> {
    if control.is_some_and(RasterControl::is_cancelled) {
        return Some(false);
    }
    if visible.width() == 0 || visible.height() == 0 {
        return Some(true);
    }
    if !source_is_supported(image, source) {
        return None;
    }
    let grid = Grid::new(destination)?;
    if !grid.contains(visible) || visible.right > surface.width || visible.bottom > surface.height {
        return None;
    }

    let full_pixels = grid.width() as usize * grid.height() as usize;
    if full_pixels <= MAX_DERIVATIVE_PIXELS {
        let key = grid.key(image, destination, source);
        let cache = CACHE.get_or_init(|| Mutex::new(Cache::default()));
        let hit = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .get(&key)
            .map(|entry| Arc::clone(&entry.surface));
        if let Some(derivative) = hit {
            return Some(paint_derivative(
                surface,
                &derivative,
                grid,
                visible,
                clip,
                rect_clip,
                control,
            ));
        }
        // Avoid generating large hidden portions of an image on a cold miss.
        // An existing exact derivative can still serve a smaller visible crop.
        if visible.pixels().saturating_mul(2) >= full_pixels
            && let Some(_permit) = BuildPermit::acquire(grid, &key)
        {
            let xs = packed_axis(&key.xs, source.origin.x, source.size.width, image.width())?;
            let ys = packed_axis(&key.ys, source.origin.y, source.size.height, image.height())?;
            let Some(derivative) = build_derivative(image, grid, &xs, &ys, control) else {
                return Some(false);
            };
            // Do not publish an incompletely rendered or cancelled derivative.
            if control.is_some_and(RasterControl::is_cancelled) {
                return Some(false);
            }
            let derivative = {
                let mut cache = cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if control.is_some_and(RasterControl::is_cancelled) {
                    return Some(false);
                }
                cache.insert(key, image, derivative)
            };
            return Some(paint_derivative(
                surface,
                &derivative,
                grid,
                visible,
                clip,
                rect_clip,
                control,
            ));
        }
    }

    // Even when a full derivative is not worthwhile, amortize the reference
    // f32 sampling calculations over each axis of the actually painted region.
    let xs = packed_axis(
        &coordinate_bits(
            i64::from(visible.left)..i64::from(visible.right),
            destination.origin.x,
            destination.size.width,
            source.origin.x,
            source.size.width,
        ),
        source.origin.x,
        source.size.width,
        image.width(),
    )?;
    let ys = packed_axis(
        &coordinate_bits(
            i64::from(visible.top)..i64::from(visible.bottom),
            destination.origin.y,
            destination.size.height,
            source.origin.y,
            source.size.height,
        ),
        source.origin.y,
        source.size.height,
        image.height(),
    )?;
    Some(paint_direct(
        surface, image, &xs, &ys, visible, clip, rect_clip, control,
    ))
}

#[cfg(test)]
mod tests;
