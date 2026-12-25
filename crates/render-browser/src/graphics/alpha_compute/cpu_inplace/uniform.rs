//! Test-only uniform coverage folding for bounded CPU damage replay.
//! A uniform state is a proof about EVERY pixel in one repair rectangle,
//! never an estimate from sampled pixels. Each covered translucent source is
//! rounded individually in original order. A partial command materializes the
//! state before writing; a later full opaque command restores uniformity.
use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::graphics::alpha_compute) struct UniformStats {
    pub(in crate::graphics::alpha_compute) dirty_pixels: u64,
    pub(in crate::graphics::alpha_compute) materialized_pixels: u64,
    pub(in crate::graphics::alpha_compute) folded_alpha_commands: u64,
    pub(in crate::graphics::alpha_compute) avoided_pixel_blends: u64,
    pub(in crate::graphics::alpha_compute) restored_uniform: u64,
    pub(in crate::graphics::alpha_compute) actual_blended_pixels: u64,
    pub(in crate::graphics::alpha_compute) actual_opaque_pixels: u64,
    pub(in crate::graphics::alpha_compute) surface_allocations: u32,
}

#[derive(Default)]
pub(in crate::graphics::alpha_compute) struct UniformResidentAlpha {
    pixels: Vec<Color>,
    previous: Option<Arc<AlphaPlan>>,
}

fn blend_once(destination: Color, rgba: [u8; 4]) -> Color {
    let alpha = u16::from(rgba[3]);
    let inverse = 255 - alpha;
    Color::rgb(
        rounded_channel(u16::from(rgba[0]) * alpha, destination.red, inverse),
        rounded_channel(u16::from(rgba[1]) * alpha, destination.green, inverse),
        rounded_channel(u16::from(rgba[2]) * alpha, destination.blue, inverse),
    )
}

fn materialize(
    pixels: &mut [Color],
    width: usize,
    repair: PixelRect,
    c: Color,
    stats: &mut UniformStats,
) {
    fill(pixels, width, repair, c);
    stats.materialized_pixels += area(repair);
}

fn replay(
    pixels: &mut [Color],
    width: usize,
    tile: &AlphaTile,
    repair: PixelRect,
    background: Color,
    stats: &mut UniformStats,
) {
    // Ignore stale surface bytes until the proof is materialized. The repair
    // starts from the exact opaque background, never the old retained frame.
    let mut uniform = Some(background);
    let pixels_in_repair = area(repair);
    let mut direct_stats = CpuStats::default();
    for rect in &tile.commands {
        let Some(clipped) = rect.bounds.intersect(repair) else {
            continue;
        };
        if rect.rgba[3] == 0 {
            continue;
        }
        if clipped == repair {
            if rect.rgba[3] == 255 {
                // A full opaque source erases all earlier histories, even if
                // a partial command previously forced materialized pixels.
                if uniform.is_none() {
                    stats.restored_uniform += 1;
                }
                uniform = Some(color(rect.rgba));
                continue;
            }
            if let Some(backdrop) = uniform {
                uniform = Some(blend_once(backdrop, rect.rgba));
                stats.folded_alpha_commands += 1;
                // Relative operation count, not a timing prediction. One
                // scalar blend replaces exactly one per covered pixel.
                stats.avoided_pixel_blends += pixels_in_repair - 1;
                continue;
            }
        }
        // Partial coverage cannot prove uniform output. Materialize all old
        // uniform state before the first nonuniform operation. Once unknown,
        // every intersecting command is replayed until full opaque reset.
        if let Some(c) = uniform.take() {
            materialize(pixels, width, repair, c, stats);
        }
        paint(pixels, width, clipped, rect.rgba, &mut direct_stats);
    }
    if let Some(c) = uniform {
        materialize(pixels, width, repair, c, stats);
    }
    stats.actual_blended_pixels += direct_stats.blended_pixels;
    stats.actual_opaque_pixels += direct_stats.opaque_pixels;
}

impl UniformResidentAlpha {
    pub(in crate::graphics::alpha_compute) fn pixels(&self) -> &[Color] {
        &self.pixels
    }

    pub(in crate::graphics::alpha_compute) fn render(
        &mut self,
        current: Arc<AlphaPlan>,
    ) -> Result<UniformStats, Ineligible> {
        let mut stats = UniformStats::default();
        let width = usize::try_from(current.width).map_err(|_| Ineligible::Budget)?;
        let height = usize::try_from(current.height).map_err(|_| Ineligible::Budget)?;
        let len = width.checked_mul(height).ok_or(Ineligible::Budget)?;
        let dirty = current.dirty_indices(self.previous.as_deref());
        let compatible = self.previous.as_ref().filter(|previous| {
            previous.width == current.width
                && previous.height == current.height
                && previous.background == current.background
        });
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
            stats.dirty_pixels += area(repair);
            replay(
                &mut self.pixels,
                width,
                &current.tiles[index],
                repair,
                color(current.background),
                &mut stats,
            );
        }
        self.previous = Some(current);
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graphics::tests::{item, list};
    use render_core::layout::PhysicalRect;
    use render_core::paint::{CpuRasterizer, NoGlyphMasks};

    fn check(
        resident: &mut UniformResidentAlpha,
        direct: &mut CpuResidentAlpha,
        display: &DisplayList,
        background: Color,
    ) -> UniformStats {
        let output = CpuRasterizer.rasterize(display, background, &NoGlyphMasks);
        assert_eq!(output.diagnostics, []);
        let plan = Arc::new(AlphaPlan::lower(display, background).unwrap());
        let stats = resident.render(Arc::clone(&plan)).unwrap();
        direct.render(plan).unwrap();
        assert_eq!(resident.pixels(), output.surface.pixels());
        assert_eq!(resident.pixels(), direct.pixels());
        stats
    }
    #[test]
    fn uniform_full_coverage_partial_materialization_opaque_reset_and_no_stale_pixels() {
        let full = PhysicalRect::new(0.0, 0.0, 65.0, 33.0);
        let small = PhysicalRect::new(7.0, 8.0, 13.0, 11.0);
        let base = item(full, Color::rgba(11, 201, 37, 128), 0);
        let partial = item(small, Color::rgba(201, 19, 111, 127), 1);
        let opaque = item(full, Color::rgb(15, 38, 222), 2);
        let alpha = item(full, Color::rgba(33, 122, 42, 173), 3);
        let invisible = item(small, Color::rgba(250, 1, 1, 0), 4);
        let final_partial = item(
            PhysicalRect::new(62.0, 29.0, 8.0, 8.0),
            Color::rgba(15, 29, 154, 91),
            5,
        );
        let a = list(
            65.0,
            33.0,
            vec![
                base.clone(),
                partial.clone(),
                opaque.clone(),
                alpha.clone(),
                invisible.clone(),
                final_partial.clone(),
            ],
        );
        let b = list(
            65.0,
            33.0,
            vec![
                base.clone(),
                opaque.clone(),
                alpha.clone(),
                partial.clone(),
                invisible.clone(),
                final_partial.clone(),
            ],
        );
        let removed = list(65.0, 33.0, vec![base.clone(), alpha.clone()]);
        let mut resident = UniformResidentAlpha::default();
        let mut direct = CpuResidentAlpha::default();
        let first = check(&mut resident, &mut direct, &a, Color::WHITE);
        assert_eq!(first.restored_uniform, 1);
        assert_eq!(first.folded_alpha_commands, 2);
        assert_eq!(first.avoided_pixel_blends, 2 * (65 * 33 - 1));
        assert_eq!(first.actual_blended_pixels, 13 * 11 + 3 * 4);
        assert_eq!(first.materialized_pixels, 2 * 65 * 33);
        let pointer = resident.pixels().as_ptr();
        let reorder = check(&mut resident, &mut direct, &b, Color::WHITE);
        assert_eq!(reorder.surface_allocations, 0);
        assert_eq!(resident.pixels().as_ptr(), pointer);
        let noop = check(&mut resident, &mut direct, &b, Color::WHITE);
        assert_eq!(noop, UniformStats::default());
        check(&mut resident, &mut direct, &removed, Color::WHITE);
        check(&mut resident, &mut direct, &removed, Color::BLACK);
        assert_eq!(resident.pixels().as_ptr(), pointer);
        let resized = list(129.0, 257.0, vec![base, alpha]);
        assert_eq!(
            check(&mut resident, &mut direct, &resized, Color::WHITE).surface_allocations,
            1
        );
        eprintln!(
            "CPU_UNIFORM_CONTROL_PASS full uniform proof, partial materialization, opaque reset, reorder/removal/noop/backdrop/resize, exact independent pixels"
        );
    }
    #[test]
    fn varied_clipped_partial_and_transparent_sequences_match_direct_and_full_cpu() {
        let mut seed = 0x9e37_79b9u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut resident = UniformResidentAlpha::default();
        let mut direct = CpuResidentAlpha::default();
        let mut pixels = 0u64;
        for frame in 0..64u32 {
            let mut commands = Vec::new();
            for ordinal in 0..12u32 {
                let full = next().is_multiple_of(3);
                let x = if full { 0 } else { next() % 151 };
                let y = if full { 0 } else { next() % 135 };
                let w = if full { 151 } else { 1 + next() % 87 };
                let h = if full { 135 } else { 1 + next() % 79 };
                let word = next().to_le_bytes();
                let alpha = match next() % 4 {
                    0 => 0,
                    1 => 255,
                    _ => word[3],
                };
                let coord = |value: u32| f32::from(u16::try_from(value).unwrap());
                commands.push(item(
                    PhysicalRect::new(coord(x), coord(y), coord(w), coord(h)),
                    Color::rgba(word[0], word[1], word[2], alpha),
                    ordinal,
                ));
            }
            if frame.is_multiple_of(2) {
                commands.reverse();
            }
            let display = list(151.0, 135.0, commands);
            let background = if frame.is_multiple_of(5) {
                Color::BLACK
            } else {
                Color::WHITE
            };
            check(&mut resident, &mut direct, &display, background);
            pixels += 151 * 135;
        }
        eprintln!(
            "CPU_UNIFORM_RANDOM_PASS 64 exact ordered transitions, {pixels} pixels, multi-tile edge clipping and varying transparent sources"
        );
    }
}
