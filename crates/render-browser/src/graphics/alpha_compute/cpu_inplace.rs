//! Test-only CPU in-place ordered replay. The retained surface has one owner;
//! only repair rectangles are reconstructed and no viewport clone is needed.
//! Use the same bounded `AlphaPlan` admission and exact integer rounding.
use super::*;
use std::sync::Arc;

pub(super) mod uniform;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct CpuStats {
    pub(super) dirty_pixels: u64,
    pub(super) initialized_pixels: u64,
    pub(super) opaque_pixels: u64,
    pub(super) blended_pixels: u64,
    pub(super) surface_allocations: u32,
}

#[derive(Default)]
pub(super) struct CpuResidentAlpha {
    pixels: Vec<Color>,
    previous: Option<Arc<AlphaPlan>>,
}

fn color(rgba: [u8; 4]) -> Color {
    Color::rgba(rgba[0], rgba[1], rgba[2], rgba[3])
}

// Exact rounded division by 255, no floating point. The bounded numerator
// `src*a + dst*(255-a)` is at most 65025; +128 and +shift fit u16.
#[inline]
fn rounded_channel(source_weighted: u16, destination: u8, inverse: u16) -> u8 {
    let weighted = source_weighted + u16::from(destination) * inverse + 128;
    ((weighted + (weighted >> 8)) >> 8).to_le_bytes()[0]
}

fn row_range(bounds: PixelRect, y: u32, width: usize) -> std::ops::Range<usize> {
    let start = usize::try_from(y).expect("bounded y") * width;
    start + usize::try_from(bounds.left).expect("bounded x")
        ..start + usize::try_from(bounds.right).expect("bounded x")
}

fn fill(pixels: &mut [Color], width: usize, bounds: PixelRect, c: Color) {
    for y in bounds.top..bounds.bottom {
        pixels[row_range(bounds, y, width)].fill(c);
    }
}

fn paint(
    pixels: &mut [Color],
    width: usize,
    bounds: PixelRect,
    rgba: [u8; 4],
    stats: &mut CpuStats,
) {
    let alpha = u16::from(rgba[3]);
    if alpha == 0 {
        return;
    }
    if alpha == 255 {
        fill(pixels, width, bounds, color(rgba));
        stats.opaque_pixels += area(bounds);
        return;
    }
    let inverse = 255 - alpha;
    let r = u16::from(rgba[0]) * alpha;
    let g = u16::from(rgba[1]) * alpha;
    let b = u16::from(rgba[2]) * alpha;
    for y in bounds.top..bounds.bottom {
        for dst in &mut pixels[row_range(bounds, y, width)] {
            *dst = Color::rgb(
                rounded_channel(r, dst.red, inverse),
                rounded_channel(g, dst.green, inverse),
                rounded_channel(b, dst.blue, inverse),
            );
        }
    }
    stats.blended_pixels += area(bounds);
}

impl CpuResidentAlpha {
    pub(super) fn pixels(&self) -> &[Color] {
        &self.pixels
    }

    pub(super) fn render(&mut self, current: Arc<AlphaPlan>) -> Result<CpuStats, Ineligible> {
        let mut stats = CpuStats::default();
        let width = usize::try_from(current.width).map_err(|_| Ineligible::Budget)?;
        let height = usize::try_from(current.height).map_err(|_| Ineligible::Budget)?;
        let len = width.checked_mul(height).ok_or(Ineligible::Budget)?;
        let dirty = current.dirty_indices(self.previous.as_deref());
        let compatible = self.previous.as_ref().filter(|previous| {
            previous.width == current.width
                && previous.height == current.height
                && previous.background == current.background
        });
        // Prove all repair geometry and bound work before modifying live pixels.
        let mut repairs = Vec::with_capacity(dirty.len());
        let mut work = 0u64;
        for index in dirty {
            let tile = &current.tiles[index];
            let repair = if let Some(previous) = compatible {
                repair_bounds(&previous.tiles[index], tile).ok_or(Ineligible::Geometry)?
            } else {
                tile.bounds
            };
            if repair.intersect(tile.bounds) != Some(repair) {
                return Err(Ineligible::Geometry);
            }
            work = work
                .checked_add(
                    area(repair)
                        .checked_mul(
                            u64::try_from(tile.commands.len()).map_err(|_| Ineligible::Budget)? + 1,
                        )
                        .ok_or(Ineligible::Budget)?,
                )
                .ok_or(Ineligible::Budget)?;
            if work > MAX_PIXEL_WORK {
                return Err(Ineligible::Budget);
            }
            repairs.push((index, repair));
        }
        if self
            .previous
            .as_ref()
            .is_none_or(|old| old.width != current.width || old.height != current.height)
        {
            self.pixels = vec![color(current.background); len];
            stats.surface_allocations = 1;
        }
        for (index, repair) in repairs {
            let tile = &current.tiles[index];
            stats.dirty_pixels += area(repair);
            fill(&mut self.pixels, width, repair, color(current.background));
            stats.initialized_pixels += area(repair);
            for rect in &tile.commands {
                if let Some(clipped) = rect.bounds.intersect(repair) {
                    paint(&mut self.pixels, width, clipped, rect.rgba, &mut stats);
                }
            }
        }
        self.previous = Some(current);
        Ok(stats)
    }
}

#[cfg(test)]
mod controls {
    use super::*;
    use crate::graphics::tests::{item, list};
    use render_core::layout::PhysicalRect;
    use render_core::paint::{CpuRasterizer, NoGlyphMasks};

    #[test]
    fn integer_shift_rounding_matches_division_exhaustively() {
        for alpha in 0..=255u16 {
            for src in 0..=255u16 {
                for dst in 0..=255u16 {
                    let weighted = src * alpha + dst * (255 - alpha);
                    assert_eq!(
                        u16::from(rounded_channel(
                            src * alpha,
                            u8::try_from(dst).unwrap(),
                            255 - alpha
                        )),
                        (weighted + 127) / 255
                    );
                }
            }
        }
    }

    #[test]
    fn all_256_alpha_values_match_actual_cpu_pixels_and_order() {
        let mut items = Vec::new();
        for a in 0..=255u16 {
            let x = f32::from(a);
            let alpha = u8::try_from(a).unwrap();
            let ordinal = u32::from(a) * 3;
            let bounds = PhysicalRect::new(x, 0.0, 1.0, 4.0);
            items.push(item(bounds, Color::rgb(alpha, 255 - alpha, 133), ordinal));
            items.push(item(bounds, Color::rgba(11, 202, 37, alpha), ordinal + 1));
            items.push(item(
                bounds,
                Color::rgba(191, 17, 245, 255 - alpha),
                ordinal + 2,
            ));
        }
        let display = list(256.0, 4.0, items);
        let expected = CpuRasterizer.rasterize(&display, Color::WHITE, &NoGlyphMasks);
        assert_eq!(expected.diagnostics, []);
        let mut resident = CpuResidentAlpha::default();
        let stats = resident
            .render(Arc::new(AlphaPlan::lower(&display, Color::WHITE).unwrap()))
            .unwrap();
        assert_eq!(resident.pixels(), expected.surface.pixels());
        assert_eq!(stats.dirty_pixels, 1024);
        assert!(stats.blended_pixels > 0 && stats.opaque_pixels > 0);
        eprintln!(
            "CPU_INPLACE_ALPHA_PASS all 256 alpha values, 1024 exact ordered CPU pixels {stats:?}"
        );
    }

    #[test]
    fn inplace_matches_cpu_reorder_move_remove_resize_noop_and_backdrop() {
        let rect = |x, y, w, h| PhysicalRect::new(x, y, w, h);
        let a = item(
            rect(120.0, 120.0, 20.0, 24.0),
            Color::rgba(45, 67, 89, 127),
            0,
        );
        let b = item(
            rect(125.0, 126.0, 16.0, 14.0),
            Color::rgba(9, 33, 211, 128),
            1,
        );
        let c = item(rect(0.0, 0.0, 257.0, 129.0), Color::rgb(18, 99, 123), 2);
        let z = item(rect(0.0, 0.0, 257.0, 129.0), Color::rgba(33, 200, 5, 0), 3);
        let make = |w, h, items| list(w, h, items);
        let scenes = [
            (
                make(
                    257.0,
                    129.0,
                    vec![c.clone(), a.clone(), b.clone(), z.clone()],
                ),
                Color::WHITE,
            ),
            (
                make(
                    257.0,
                    129.0,
                    vec![c.clone(), b.clone(), a.clone(), z.clone()],
                ),
                Color::WHITE,
            ),
            (make(257.0, 129.0, vec![c.clone(), b.clone()]), Color::WHITE),
            (
                make(
                    257.0,
                    129.0,
                    vec![
                        b.clone(),
                        item(rect(245.0, 120.0, 11.0, 9.0), Color::rgba(1, 2, 3, 128), 0),
                    ],
                ),
                Color::WHITE,
            ),
            (
                make(
                    257.0,
                    129.0,
                    vec![
                        b.clone(),
                        item(rect(245.0, 120.0, 11.0, 9.0), Color::rgba(1, 2, 3, 128), 0),
                    ],
                ),
                Color::WHITE,
            ),
            (make(257.0, 129.0, vec![b.clone()]), Color::BLACK),
            (make(65.0, 3.0, vec![]), Color::WHITE),
        ];
        let mut resident = CpuResidentAlpha::default();
        let mut pointer = std::ptr::null();
        for (i, (display, background)) in scenes.iter().enumerate() {
            let expected = CpuRasterizer.rasterize(display, *background, &NoGlyphMasks);
            assert_eq!(expected.diagnostics, []);
            let plan = Arc::new(AlphaPlan::lower(display, *background).unwrap());
            let stats = resident.render(plan).unwrap();
            assert_eq!(resident.pixels(), expected.surface.pixels());
            if i == 0 || i == 6 {
                assert_eq!(stats.surface_allocations, 1);
                pointer = resident.pixels().as_ptr();
            } else {
                assert_eq!(stats.surface_allocations, 0);
                assert_eq!(resident.pixels().as_ptr(), pointer);
            }
            if i == 4 {
                assert_eq!(stats, CpuStats::default());
            }
            if i == 5 {
                assert_eq!(stats.dirty_pixels, 257 * 129);
            }
        }
        eprintln!(
            "CPU_INPLACE_PASS seven independent full CPU pixel controls with retained pointer, no-op and backdrop/resize"
        );
    }
}
