//! The softbuffer fallback for the compositor's platform presenter.
//!
//! The shell prefers the wgpu swapchain presenter. When no adapter, surface or
//! device is available, this sink writes the CPU buffer to the window's
//! platform surface instead. The important architectural property is the
//! thread, not the raster API: the compositor worker calls the installed sink
//! directly, so a scroll frame reaches the window without returning through the
//! render worker or waiting for the event-loop thread.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use render_browser::compositor::PlatformPresenter;
use render_core::paint::Surface;
use softbuffer::{Context, Surface as WindowSurface};
use winit::window::Window;

use crate::frame::surface_to_softbuffer;

/// Presents composed frames to the winit window through softbuffer.
///
/// `base` is the last complete window frame, including chrome. A scroll frame
/// replaces only its page rectangle and presents the whole base, so the
/// compositor worker never has to know how the chrome was painted.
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

    fn write_packed_page(
        &mut self,
        page: &Surface,
        packed: &[u32],
        origin: (u32, u32),
    ) -> Result<(), String> {
        if self.width == 0 || self.height == 0 || self.base.is_empty() {
            return Err("no full window frame has been presented yet".to_owned());
        }
        copy_packed_page(
            &mut self.base,
            (self.width, self.height),
            packed,
            (page.width(), page.height()),
            origin,
        )?;
        self.write_base()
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
        if frame.len() != width as usize * height as usize || self.base.len() != frame.len() {
            return self.present_full(frame, width, height);
        }
        for &(x, y, region_width, region_height) in damage {
            let right = x.saturating_add(region_width).min(width);
            let bottom = y.saturating_add(region_height).min(height);
            if x >= right || y >= bottom {
                continue;
            }
            let region_width = (right - x) as usize;
            for row in y..bottom {
                let start = row as usize * width as usize + x as usize;
                self.base[start..start + region_width]
                    .copy_from_slice(&frame[start..start + region_width]);
            }
        }
        self.width = width;
        self.height = height;
        self.write_base()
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
        let started = Instant::now();
        let packed = surface_to_softbuffer(page);
        self.write_packed_page(page, &packed, (origin_x, origin_y))?;
        Ok(started.elapsed())
    }

    fn present_page_with_packed(
        &mut self,
        page: &Surface,
        packed: &[u32],
        origin_x: u32,
        origin_y: u32,
    ) -> Result<Duration, String> {
        let started = Instant::now();
        self.write_packed_page(page, packed, (origin_x, origin_y))?;
        Ok(started.elapsed())
    }
}

/// Copies the clipped page rectangle, preserving every untouched chrome pixel.
fn copy_packed_page(
    base: &mut [u32],
    window: (u32, u32),
    packed: &[u32],
    page: (u32, u32),
    origin: (u32, u32),
) -> Result<(), String> {
    let (width, height) = (window.0 as usize, window.1 as usize);
    let (page_width, page_height) = (page.0 as usize, page.1 as usize);
    let (origin_x, origin_y) = (origin.0 as usize, origin.1 as usize);
    if width.checked_mul(height) != Some(base.len())
        || page_width.checked_mul(page_height) != Some(packed.len())
    {
        return Err("packed page and frame sizes differ".to_owned());
    }
    let copy_width = page_width.min(width.saturating_sub(origin_x));
    let copy_height = page_height.min(height.saturating_sub(origin_y));
    if copy_width == 0 || copy_height == 0 {
        return Ok(());
    }
    for row in 0..copy_height {
        let source_start = row * page_width;
        let destination_start = (origin_y + row) * width + origin_x;
        base[destination_start..destination_start + copy_width]
            .copy_from_slice(&packed[source_start..source_start + copy_width]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::copy_packed_page;

    #[test]
    fn packed_page_clips_rows_and_keeps_chrome() {
        let mut base = [99; 20];
        let page = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        copy_packed_page(&mut base, (5, 4), &page, (4, 3), (3, 2)).unwrap();
        assert_eq!(
            base,
            [
                99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 1, 2, 99, 99, 99, 5, 6
            ]
        );
        let previous = base;
        assert!(copy_packed_page(&mut base, (5, 4), &page[..11], (4, 3), (3, 2)).is_err());
        assert_eq!(base, previous);
        copy_packed_page(&mut base, (5, 4), &page, (4, 3), (6, 2)).unwrap();
        assert_eq!(base, previous);
    }
}
