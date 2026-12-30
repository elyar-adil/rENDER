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
        let started = Instant::now();
        if self.width == 0 || self.height == 0 || self.base.is_empty() {
            return Err("no full window frame has been presented yet".to_owned());
        }
        let page_pixels = surface_to_softbuffer(page);
        let page_width = page.width() as usize;
        let copy_width = page_width.min((self.width.saturating_sub(origin_x)) as usize);
        let copy_height =
            (page.height() as usize).min((self.height.saturating_sub(origin_y)) as usize);
        for row in 0..copy_height {
            let source_start = row * page_width;
            let destination_start =
                (origin_y as usize + row) * self.width as usize + origin_x as usize;
            self.base[destination_start..destination_start + copy_width]
                .copy_from_slice(&page_pixels[source_start..source_start + copy_width]);
        }
        self.write_base()?;
        Ok(started.elapsed())
    }
}
