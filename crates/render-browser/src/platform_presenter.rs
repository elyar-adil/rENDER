//! The softbuffer fallback for the compositor's platform presenter.
//!
//! The shell prefers the wgpu swapchain presenter. When no adapter, surface or
//! device is available, this sink writes the CPU buffer to the window's
//! platform surface instead. The important architectural property is the
//! worker: rasterization is separate from the full render queue, and the app
//! accepts the current identity before the installed native sink presents it.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use render_browser::compositor::{PackedPageOverlay, PlatformPresenter};
use render_core::paint::Surface;
use softbuffer::{Context, Surface as WindowSurface};
use winit::window::Window;

use crate::frame::surface_to_softbuffer;

/// Presents composed frames to the winit window through softbuffer.
///
/// `base` is the last complete window frame, including chrome. A scroll frame
/// replaces only its page rectangle and presents the whole base, so the
/// scroll worker never has to know how the chrome was painted.
pub(super) struct SoftbufferPresenter {
    surface: WindowSurface<Arc<Window>, Arc<Window>>,
    base: Vec<u32>,
    width: u32,
    height: u32,
}

impl SoftbufferPresenter {
    pub(super) fn new(context: &Context<Arc<Window>>, window: Arc<Window>) -> Result<Self, String> {
        let surface = WindowSurface::new(context, window).map_err(|error| error.to_string())?;
        Ok(Self {
            surface,
            base: Vec::new(),
            width: 0,
            height: 0,
        })
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
        let width = NonZeroU32::new(width).ok_or_else(|| "zero-width frame".to_owned())?;
        let height = NonZeroU32::new(height).ok_or_else(|| "zero-height frame".to_owned())?;
        self.surface
            .resize(width, height)
            .map_err(|error| error.to_string())
    }

    fn write_base_damage(&mut self, damage: &[softbuffer::Rect]) -> Result<(), String> {
        if damage.is_empty() {
            return self.write_base();
        }
        let mut buffer = self
            .surface
            .buffer_mut()
            .map_err(|error| error.to_string())?;
        if buffer.len() != self.base.len() {
            return Err("native surface and base frame sizes differ".to_owned());
        }
        if buffer.age() == 1 {
            // The back buffer already contains the last accepted frame.
            // Update only changed rows. Any other age requires the complete
            // canonical base (including pixels outside this damage set).
            let stride = self.width as usize;
            for rect in damage {
                let count = rect.width.get() as usize;
                for y in rect.y..rect.y + rect.height.get() {
                    let start = y as usize * stride + rect.x as usize;
                    buffer[start..start + count].copy_from_slice(&self.base[start..start + count]);
                }
            }
        } else {
            buffer.copy_from_slice(&self.base);
        }
        buffer
            .present_with_damage(damage)
            .map_err(|error| error.to_string())
    }

    fn write_base(&mut self) -> Result<(), String> {
        let mut buffer = self
            .surface
            .buffer_mut()
            .map_err(|error| error.to_string())?;
        if buffer.len() != self.base.len() {
            return Err("native surface and base frame sizes differ".to_owned());
        }
        buffer.copy_from_slice(&self.base);
        buffer.present().map_err(|error| error.to_string())
    }
}

impl PlatformPresenter for SoftbufferPresenter {
    fn present_frame(
        &mut self,
        frame: &[u32],
        width: u32,
        height: u32,
        damage: &[(u32, u32, u32, u32)],
    ) -> Result<(), String> {
        if frame.len() != width as usize * height as usize
            || self.base.len() != frame.len()
            || self.width != width
            || self.height != height
            || damage.is_empty()
        {
            return self.present_full(frame, width, height);
        }
        let mut clipped = Vec::with_capacity(damage.len());
        for &(x, y, region_width, region_height) in damage {
            let right = x.saturating_add(region_width).min(width);
            let bottom = y.saturating_add(region_height).min(height);
            if x >= right || y >= bottom {
                continue;
            }
            clipped.push(softbuffer::Rect {
                x,
                y,
                width: NonZeroU32::new(right - x).expect("non-empty clipped width"),
                height: NonZeroU32::new(bottom - y).expect("non-empty clipped height"),
            });
            let region_width = (right - x) as usize;
            for row in y..bottom {
                let start = row as usize * width as usize + x as usize;
                self.base[start..start + region_width]
                    .copy_from_slice(&frame[start..start + region_width]);
            }
        }
        self.width = width;
        self.height = height;
        self.write_base_damage(&clipped)
    }

    fn present_full(&mut self, frame: &[u32], width: u32, height: u32) -> Result<(), String> {
        self.resize(width, height)?;
        self.base.clear();
        self.base.extend_from_slice(frame);
        self.width = width;
        self.height = height;
        self.write_base()
    }

    fn present_page(
        &mut self,
        page: &Surface,
        origin_x: u32,
        origin_y: u32,
    ) -> Result<Duration, String> {
        // Preserve the legacy timing contract for callers which do not
        // already own packed pixels (including the standalone presenter bench).
        let started = Instant::now();
        let page_pixels = surface_to_softbuffer(page);
        self.present_packed_page(page, &page_pixels, origin_x, origin_y)?;
        Ok(started.elapsed())
    }

    fn present_packed_page(
        &mut self,
        page: &Surface,
        packed_rgb: &[u32],
        origin_x: u32,
        origin_y: u32,
    ) -> Result<Duration, String> {
        self.present_packed_page_with_overlay(page, packed_rgb, origin_x, origin_y, None)
    }

    fn present_packed_page_with_overlay(
        &mut self,
        page: &Surface,
        packed_rgb: &[u32],
        origin_x: u32,
        origin_y: u32,
        overlay: Option<&PackedPageOverlay>,
    ) -> Result<Duration, String> {
        let started = Instant::now();
        if self.width == 0 || self.height == 0 || self.base.is_empty() {
            return Err("no full window frame has been presented yet".to_owned());
        }
        if overlay.is_some_and(|patch| {
            !patch.fits_page(
                (self.width, self.height),
                (origin_x, origin_y),
                (page.width(), page.height()),
            )
        }) {
            return Err("native overlay exceeds current page".to_owned());
        }
        let damage = replace_page_pixels(
            &mut self.base,
            (self.width, self.height),
            packed_rgb,
            (page.width(), page.height()),
            (origin_x, origin_y),
        )?;
        if let Some(patch) = overlay {
            replace_overlay_pixels(&mut self.base, self.width, patch);
        }
        if let Some(damage) = damage {
            self.write_base_damage(&[damage])?;
        } else {
            self.write_base()?;
        }
        Ok(started.elapsed())
    }
}

fn replace_overlay_pixels(base: &mut [u32], width: u32, patch: &PackedPageOverlay) {
    let count = patch.width as usize;
    for (row, pixels) in patch.pixels.chunks_exact(count).enumerate() {
        let start = (patch.y as usize + row) * width as usize + patch.x as usize;
        base[start..start + count].copy_from_slice(pixels);
    }
}

/// Copy only the accepted page rectangle into the canonical window buffer.
/// Untouched chrome and pixels outside a clipped page retain their old value.
fn replace_page_pixels(
    base: &mut [u32],
    window: (u32, u32),
    page: &[u32],
    page_size: (u32, u32),
    origin: (u32, u32),
) -> Result<Option<softbuffer::Rect>, String> {
    let (width, height) = window;
    let (page_width, page_height) = page_size;
    let (origin_x, origin_y) = origin;
    if (width as usize).checked_mul(height as usize) != Some(base.len())
        || (page_width as usize).checked_mul(page_height as usize) != Some(page.len())
    {
        return Err("native page and base frame sizes differ".to_owned());
    }
    let copy_width = page_width.min(width.saturating_sub(origin_x));
    let copy_height = page_height.min(height.saturating_sub(origin_y));
    let (Some(copy_width), Some(copy_height)) =
        (NonZeroU32::new(copy_width), NonZeroU32::new(copy_height))
    else {
        return Ok(None);
    };
    let count = copy_width.get() as usize;
    for row in 0..copy_height.get() as usize {
        let source_start = row * page_width as usize;
        let destination_start = (origin_y as usize + row) * width as usize + origin_x as usize;
        base[destination_start..destination_start + count]
            .copy_from_slice(&page[source_start..source_start + count]);
    }
    Ok(Some(softbuffer::Rect {
        x: origin_x,
        y: origin_y,
        width: copy_width,
        height: copy_height,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepted_packed_page_only_replaces_the_clipped_page_rectangle() {
        let mut window = vec![0x00ab_cdef; 30];
        let page = (0..12).collect::<Vec<_>>();
        let damage = replace_page_pixels(&mut window, (6, 5), &page, (4, 3), (3, 3))
            .unwrap()
            .unwrap();
        assert_eq!(
            (damage.x, damage.y, damage.width.get(), damage.height.get()),
            (3, 3, 3, 2)
        );
        assert_eq!(&window[..21], &[0x00ab_cdef; 21]);
        assert_eq!(&window[21..24], &[0, 1, 2]);
        assert_eq!(&window[24..27], &[0x00ab_cdef; 3]);
        assert_eq!(&window[27..30], &[4, 5, 6]);
        let unchanged = window.clone();
        assert!(
            replace_page_pixels(&mut window, (6, 5), &page, (4, 3), (6, 0))
                .unwrap()
                .is_none()
        );
        assert!(replace_page_pixels(&mut window, (6, 5), &page[..11], (4, 3), (0, 0)).is_err());
        assert_eq!(window, unchanged);
    }

    #[test]
    fn accepted_overlay_replaces_only_current_thumb_and_rejects_bad_bounds() {
        let mut window = vec![0x00ab_cdef; 40];
        let page = (0..30).collect::<Vec<_>>();
        let patch = PackedPageOverlay {
            x: 3,
            y: 2,
            width: 2,
            height: 3,
            pixels: vec![0x42; 6],
        };
        assert!(patch.fits_page((5, 8), (0, 2), (5, 6)));
        replace_page_pixels(&mut window, (5, 8), &page, (5, 6), (0, 2)).unwrap();
        replace_overlay_pixels(&mut window, 5, &patch);
        assert_eq!(&window[..10], &[0x00ab_cdef; 10]);
        for (index, pixel) in page.iter().enumerate() {
            let y = index / 5 + 2;
            let x = index % 5;
            assert_eq!(
                window[index + 10],
                if (3..5).contains(&x) && (2..5).contains(&y) {
                    0x42
                } else {
                    *pixel
                }
            );
        }
        let moved = PackedPageOverlay {
            y: 5,
            ..patch.clone()
        };
        replace_page_pixels(&mut window, (5, 8), &page, (5, 6), (0, 2)).unwrap();
        replace_overlay_pixels(&mut window, 5, &moved);
        // Replacing raw page pixels removed the previous thumb before the new
        // one was composited. Nothing stale remains under the old rectangle.
        assert_eq!(&window[13..15], &[3, 4]);
        assert!(
            !PackedPageOverlay {
                y: 6,
                ..patch.clone()
            }
            .fits_page((5, 8), (0, 2), (5, 6))
        );
        assert!(
            !PackedPageOverlay {
                pixels: vec![],
                ..patch
            }
            .fits_page((5, 8), (0, 2), (5, 6))
        );
    }
}
