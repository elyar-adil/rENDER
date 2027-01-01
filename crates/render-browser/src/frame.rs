//! Frame composition primitives used by the native browser shell.
//!
//! This module owns damage tracking and pixel-buffer transforms. Keeping these
//! operations separate from application orchestration makes partial redraws
//! easier to reason about and keeps layout/network state out of frame code.

use std::num::NonZeroU32;

#[cfg(test)]
use render_core::js::ElementRect;
#[cfg(test)]
use render_core::layout::FragmentTree;
use render_core::paint::Surface;
use softbuffer::Rect as SoftBufferRect;
use winit::dpi::PhysicalSize;

use render_browser::chrome::{Canvas, ChromeTheme, ScrollbarGeometry, paint_scrollbar};
use render_browser::compositor::PackedPageOverlay;

const MAX_DAMAGE_RECTS: usize = 16;
const DAMAGE_FULL_THRESHOLD_PERCENT: u64 = 75;

/// The exact current accepted page source for the small native overlay.
/// A GPU page needs only the thumb's words packed, not its whole viewport.
pub(crate) enum ScrollbarPatchPixels<'a> {
    Packed(&'a [u32]),
    Rgba(&'a [render_core::paint::Color]),
}

impl ScrollbarPatchPixels<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Packed(pixels) => pixels.len(),
            Self::Rgba(pixels) => pixels.len(),
        }
    }

    fn copy_row(&self, start: usize, destination: &mut [u32]) {
        let end = start + destination.len();
        match self {
            Self::Packed(pixels) => destination.copy_from_slice(&pixels[start..end]),
            Self::Rgba(pixels) => {
                for (destination, source) in
                    destination
                        .iter_mut()
                        .zip(pixels[start..end].iter().copied().map(|color| {
                            (u32::from(color.red) << 16)
                                | (u32::from(color.green) << 8)
                                | u32::from(color.blue)
                        }))
                {
                    *destination = source;
                }
            }
        }
    }
}

/// Reuse the existing native CPU frame only as scratch for the thumb's
/// physical rectangle. Copy its *current* underlying raw page pixels into
/// that rectangle, paint with the same global-coordinate Canvas as a full
/// compose, and return only the finished small overlay. Canonical page pixels
/// are never modified; old thumbs are replaced by the next raw page upload.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "the thumb is clipped to finite physical window dimensions before conversion"
)]
pub(crate) fn prepare_scrollbar_patch(
    scratch: &mut [u32],
    size: PhysicalSize<u32>,
    (page, page_size, page_origin_y): (ScrollbarPatchPixels<'_>, PhysicalSize<u32>, u32),
    geometry: &ScrollbarGeometry,
    (hot, dragging): (bool, bool),
    theme: ChromeTheme,
) -> Option<PackedPageOverlay> {
    let thumb = geometry.thumb;
    if ![thumb.x, thumb.y, thumb.width, thumb.height]
        .iter()
        .all(|value| value.is_finite())
        || thumb.width <= 0.0
        || thumb.height <= 0.0
        || (size.width as usize).checked_mul(size.height as usize) != Some(scratch.len())
        || (page_size.width as usize).checked_mul(page_size.height as usize) != Some(page.len())
    {
        return None;
    }
    let x = thumb.x.floor().max(0.0) as u32;
    let y = thumb.y.floor().max(0.0) as u32;
    let right = (thumb.x + thumb.width).ceil().clamp(0.0, size.width as f32) as u32;
    let bottom = (thumb.y + thumb.height)
        .ceil()
        .clamp(0.0, size.height as f32) as u32;
    if x >= right
        || y >= bottom
        || y < page_origin_y
        || right > page_size.width
        || bottom > page_origin_y.saturating_add(page_size.height)
    {
        return None;
    }
    let count = (right - x) as usize;
    for row in y..bottom {
        let destination = row as usize * size.width as usize + x as usize;
        let source = (row - page_origin_y) as usize * page_size.width as usize + x as usize;
        page.copy_row(source, &mut scratch[destination..destination + count]);
    }
    paint_scrollbar(
        &mut Canvas::new(scratch, size.width, size.height),
        geometry,
        hot,
        dragging,
        theme,
    );
    let mut pixels = Vec::with_capacity(count * (bottom - y) as usize);
    for row in y..bottom {
        let start = row as usize * size.width as usize + x as usize;
        pixels.extend_from_slice(&scratch[start..start + count]);
    }
    Some(PackedPageOverlay {
        x,
        y,
        width: right - x,
        height: bottom - y,
        pixels,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameRect {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl FrameRect {
    fn right(self) -> u32 {
        self.x.saturating_add(self.width)
    }

    fn bottom(self) -> u32 {
        self.y.saturating_add(self.height)
    }

    fn area(self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    fn touches_or_overlaps(self, other: Self) -> bool {
        self.x <= other.right()
            && other.x <= self.right()
            && self.y <= other.bottom()
            && other.y <= self.bottom()
    }

    fn union(self, other: Self) -> Self {
        let right = self.right().max(other.right());
        let bottom = self.bottom().max(other.bottom());
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Self {
            x,
            y,
            width: right.saturating_sub(x),
            height: bottom.saturating_sub(y),
        }
    }

    fn clip(self, width: u32, height: u32) -> Option<Self> {
        let right = self.right().min(width);
        let bottom = self.bottom().min(height);
        (self.x < right && self.y < bottom).then_some(Self {
            x: self.x,
            y: self.y,
            width: right.saturating_sub(self.x),
            height: bottom.saturating_sub(self.y),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct FrameDamage {
    pub(crate) full: bool,
    pub(crate) rects: Vec<FrameRect>,
}

impl FrameDamage {
    pub(crate) fn mark_full(&mut self) {
        self.full = true;
        self.rects.clear();
    }

    pub(crate) fn mark_rect(&mut self, rect: FrameRect, frame_width: u32, frame_height: u32) {
        if self.full || frame_width == 0 || frame_height == 0 {
            return;
        }
        let Some(mut merged) = rect.clip(frame_width, frame_height) else {
            return;
        };
        let mut index = 0;
        while index < self.rects.len() {
            if self.rects[index].touches_or_overlaps(merged) {
                merged = self.rects[index].union(merged);
                self.rects.swap_remove(index);
            } else {
                index += 1;
            }
        }
        self.rects.push(merged);
        let damaged_area = self.rects.iter().map(|item| item.area()).sum::<u64>();
        let frame_area = u64::from(frame_width) * u64::from(frame_height);
        if self.rects.len() > MAX_DAMAGE_RECTS
            || damaged_area.saturating_mul(100)
                >= frame_area.saturating_mul(DAMAGE_FULL_THRESHOLD_PERCENT)
        {
            self.mark_full();
        }
    }

    pub(crate) fn take_for_present(
        &mut self,
        frame_width: u32,
        frame_height: u32,
    ) -> Vec<SoftBufferRect> {
        if frame_width == 0 || frame_height == 0 {
            self.full = false;
            self.rects.clear();
            return Vec::new();
        }
        if !self.full && self.rects.is_empty() {
            return Vec::new();
        }
        let rects = if self.full || self.rects.is_empty() {
            vec![SoftBufferRect {
                x: 0,
                y: 0,
                width: NonZeroU32::new(frame_width).expect("frame width is non-zero"),
                height: NonZeroU32::new(frame_height).expect("frame height is non-zero"),
            }]
        } else {
            self.rects
                .iter()
                .filter_map(|rect| {
                    Some(SoftBufferRect {
                        x: rect.x,
                        y: rect.y,
                        width: NonZeroU32::new(rect.width)?,
                        height: NonZeroU32::new(rect.height)?,
                    })
                })
                .collect()
        };
        self.full = false;
        self.rects.clear();
        rects
    }
}

/// Compute actual changed physical tiles from two accepted packed page
/// frames. This avoids relying on the render worker's damage lineage: an
/// intervening frame could already have been committed. No extra pixel
/// buffer or hashing is necessary.
pub(crate) fn changed_page_damage(
    old: &[u32],
    new: &[u32],
    page: PhysicalSize<u32>,
    window: PhysicalSize<u32>,
    chrome: u32,
) -> Option<FrameDamage> {
    const TILE: u32 = 64;
    if page.width != window.width
        || page.height != window.height.checked_sub(chrome)?
        || page.width == 0
        || page.height == 0
    {
        return None;
    }
    let width = usize::try_from(page.width).ok()?;
    let count = width.checked_mul(usize::try_from(page.height).ok()?)?;
    if old.len() != count || new.len() != count {
        return None;
    }
    let mut damage = FrameDamage::default();
    for y in (0..page.height).step_by(TILE as usize) {
        let bottom = y.saturating_add(TILE).min(page.height);
        for x in (0..page.width).step_by(TILE as usize) {
            let right = x.saturating_add(TILE).min(page.width);
            let changed = (y..bottom).any(|row| {
                let start = row as usize * width + x as usize;
                let end = row as usize * width + right as usize;
                old[start..end] != new[start..end]
            });
            if changed {
                damage.mark_rect(
                    FrameRect {
                        x,
                        y: chrome + y,
                        width: right - x,
                        height: bottom - y,
                    },
                    window.width,
                    window.height,
                );
                if damage.full {
                    return Some(damage);
                }
            }
        }
    }
    Some(damage)
}

pub(crate) fn blit_page(
    destination: &mut [u32],
    destination_size: PhysicalSize<u32>,
    source: &[u32],
    source_size: PhysicalSize<u32>,
    destination_y: u32,
) {
    let copy_width = source_size.width.min(destination_size.width) as usize;
    let copy_height = source_size
        .height
        .min(destination_size.height.saturating_sub(destination_y));
    for row in 0..copy_height {
        let source_start = row as usize * source_size.width as usize;
        let destination_start = (row + destination_y) as usize * destination_size.width as usize;
        destination[destination_start..destination_start + copy_width]
            .copy_from_slice(&source[source_start..source_start + copy_width]);
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "native dimensions are bounded far below f32's exact integer range"
)]
pub(crate) fn viewport_dimension(value: u32) -> f32 {
    value as f32
}

pub(crate) fn surface_to_softbuffer(surface: &Surface) -> Vec<u32> {
    surface
        .pixels()
        .iter()
        .map(|color| {
            (u32::from(color.red) << 16) | (u32::from(color.green) << 8) | u32::from(color.blue)
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn geometry_from_layout(
    fragments: &FragmentTree,
) -> std::collections::BTreeMap<u64, ElementRect> {
    render_core::document::element_metrics_from_layout(fragments)
        .into_iter()
        .map(|(node, metrics)| (node, metrics.border))
        .collect()
}

#[cfg(test)]
#[test]
fn changed_page_damage_is_exact_for_disjoint_animation_regions_and_resize() {
    let page = PhysicalSize::new(512, 384);
    let window = PhysicalSize::new(512, 480);
    let old = vec![0_u32; 512 * 384];
    let mut new = old.clone();
    assert_eq!(
        changed_page_damage(&old, &new, page, window, 96)
            .unwrap()
            .rects,
        Vec::<FrameRect>::new()
    );
    new[9 * 512 + 18] = 0x0012_3456;
    new[223 * 512 + 375] = 0x0056_789a;
    let damage = changed_page_damage(&old, &new, page, window, 96).unwrap();
    assert!(!damage.full);
    assert_eq!(
        damage.rects,
        vec![
            FrameRect {
                x: 0,
                y: 96,
                width: 64,
                height: 64
            },
            FrameRect {
                x: 320,
                y: 288,
                width: 64,
                height: 64
            },
        ]
    );
    for (i, (a, b)) in old.iter().zip(&new).enumerate() {
        if a == b {
            continue;
        }
        let (x, y) = (
            u32::try_from(i % 512).unwrap(),
            u32::try_from(i / 512).unwrap() + 96,
        );
        assert!(
            damage
                .rects
                .iter()
                .any(|r| x >= r.x && x < r.right() && y >= r.y && y < r.bottom())
        );
    }
    assert!(changed_page_damage(&old, &new, page, PhysicalSize::new(500, 480), 96).is_none());
    assert!(changed_page_damage(&old, &new[..10], page, window, 96).is_none());
    assert!(
        changed_page_damage(&old, &vec![1; old.len()], page, window, 96)
            .unwrap()
            .full
    );
}

#[cfg(test)]
#[test]
fn retained_native_scrollbar_patch_matches_full_global_canvas_and_preserves_raw_page() {
    use render_browser::chrome::{Rect, scrollbar_geometry};

    for (width, height, chrome_height, scale) in [
        (257_u32, 213_u32, 47_u32, 1.0),
        (321, 266, 59, 1.25),
        (386, 319, 71, 1.5),
        (514, 426, 94, 2.0),
        (2360, 1560, 180, 2.0),
    ] {
        let size = PhysicalSize::new(width, height);
        let page_size = PhysicalSize::new(width, height - chrome_height);
        let content = Rect {
            x: 0.0,
            y: chrome_height as f32,
            width: width as f32,
            height: page_size.height as f32,
        };
        let page = (0..width * page_size.height)
            .map(|index| index.wrapping_mul(0x0013_5f7d) & 0x00ff_ffff)
            .collect::<Vec<_>>();
        let original = page.clone();
        let raw = vec![0x0011_2233; (width * height) as usize];
        for offset in [0.0, 19.375, 600.5] {
            for (hot, dragging, theme) in [
                (false, false, ChromeTheme::Light),
                (true, true, ChromeTheme::Dark),
            ] {
                let viewport = page_size.height as f32 / scale;
                let geometry =
                    scrollbar_geometry(content, viewport + 1000.0, viewport, offset, scale)
                        .expect("scrollable page");
                let mut full = raw.clone();
                blit_page(&mut full, size, &page, page_size, chrome_height);
                paint_scrollbar(
                    &mut Canvas::new(&mut full, width, height),
                    &geometry,
                    hot,
                    dragging,
                    theme,
                );
                // Scratch intentionally contains stale viewport/previous thumb
                // bytes. Only the current thumb's bounded rectangle is rebuilt.
                let mut scratch = vec![0x00ae_becf; full.len()];
                let scratch_before = scratch.clone();
                let patch = prepare_scrollbar_patch(
                    &mut scratch,
                    size,
                    (
                        ScrollbarPatchPixels::Packed(&page),
                        page_size,
                        chrome_height,
                    ),
                    &geometry,
                    (hot, dragging),
                    theme,
                )
                .expect("current thumb fits the page");
                assert!(patch.fits_page(
                    (width, height),
                    (0, chrome_height),
                    (width, page_size.height)
                ));
                assert!(patch.pixels.len() < page.len() / 15);
                let mut accepted = raw.clone();
                blit_page(&mut accepted, size, &page, page_size, chrome_height);
                for row in 0..patch.height as usize {
                    let start = (patch.y as usize + row) * width as usize + patch.x as usize;
                    let count = patch.width as usize;
                    let pixels = &patch.pixels[row * count..(row + 1) * count];
                    assert_eq!(pixels, &full[start..start + count]);
                    accepted[start..start + count].copy_from_slice(pixels);
                    assert_eq!(&scratch[start..start + count], pixels);
                }
                assert_eq!(accepted, full);
                assert_eq!(page, original);
                // No writes outside the patch, including browser chrome.
                for (index, (&before, &after)) in scratch_before.iter().zip(&scratch).enumerate() {
                    let (x, y) = (index % width as usize, index / width as usize);
                    if x < patch.x as usize
                        || x >= (patch.x + patch.width) as usize
                        || y < patch.y as usize
                        || y >= (patch.y + patch.height) as usize
                    {
                        assert_eq!(before, after);
                    }
                }
                assert!(
                    prepare_scrollbar_patch(
                        &mut scratch[..10],
                        size,
                        (
                            ScrollbarPatchPixels::Packed(&page),
                            page_size,
                            chrome_height
                        ),
                        &geometry,
                        (hot, dragging),
                        theme,
                    )
                    .is_none()
                );
            }
        }
    }
}

#[cfg(test)]
#[test]
fn rgba_native_thumb_packs_only_current_bounded_pixels_and_matches_packed_source() {
    use render_browser::chrome::{Rect, scrollbar_geometry};
    use render_core::paint::Color;

    let document = render_core::document::Document::parse(
        "<!doctype html><style>html,body{margin:0;background:linear-gradient(23deg,rgba(10,40,80,.31),#f3c474)}div{width:129px;height:121px;background:linear-gradient(107deg,#123456,rgba(233,19,95,.73))}</style><div></div>",
    );
    let mut options = render_core::document::DocumentRenderOptions::default();
    options.layout.viewport = render_core::layout::PhysicalSize {
        width: 257.0,
        height: 193.0,
    };
    let fonts = render_browser::font_backend::SystemFontBackend::load().unwrap();
    let output = document.render_with_images(
        options,
        render_core::document::DocumentBackends {
            text_measurer: &fonts,
            text_shaper: &fonts,
            glyph_masks: &fonts,
            font_face_installer: None,
        },
        &render_core::image::ImageResources::default(),
    );
    let raw = output.raster.surface;
    let original = raw.clone();
    let packed = surface_to_softbuffer(&raw);
    let page_size = PhysicalSize::new(raw.width(), raw.height());
    let chrome_height = 47;
    let size = PhysicalSize::new(page_size.width, page_size.height + chrome_height);
    let geometry = scrollbar_geometry(
        Rect {
            x: 0.0,
            y: chrome_height as f32,
            width: page_size.width as f32,
            height: page_size.height as f32,
        },
        1400.0,
        193.0,
        137.5,
        1.25,
    )
    .unwrap();
    let mut packed_scratch = vec![0x00ae_becf; (size.width * size.height) as usize];
    let mut raw_scratch = packed_scratch.clone();
    let expected = prepare_scrollbar_patch(
        &mut packed_scratch,
        size,
        (
            ScrollbarPatchPixels::Packed(&packed),
            page_size,
            chrome_height,
        ),
        &geometry,
        (true, false),
        ChromeTheme::Dark,
    )
    .unwrap();
    let actual = prepare_scrollbar_patch(
        &mut raw_scratch,
        size,
        (
            ScrollbarPatchPixels::Rgba(raw.pixels()),
            page_size,
            chrome_height,
        ),
        &geometry,
        (true, false),
        ChromeTheme::Dark,
    )
    .unwrap();
    assert_eq!(actual, expected);
    assert_eq!(raw_scratch, packed_scratch);
    assert_eq!(raw, original);
    assert!(actual.pixels.len() < raw.pixels().len() / 20);
    assert_ne!(raw.pixel(0, 0), Some(Color::TRANSPARENT));
}
