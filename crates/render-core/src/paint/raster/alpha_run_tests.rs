//! Exact cached alpha-run blits and bounded metadata.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

fn striped_source() -> Surface {
    let mut source = Surface::new(1024, 128, Color::TRANSPARENT);
    for (y, row) in source
        .pixels_mut()
        .as_chunks_mut::<1024>()
        .0
        .iter_mut()
        .enumerate()
    {
        for (x, pixel) in row.iter_mut().enumerate() {
            let alpha = match y % 4 {
                0 => 0,
                1 => 255,
                2 if x < 128 => 0,
                2 if x < 896 => 255,
                2 => 123,
                _ if (x / 32).is_multiple_of(2) => 0,
                _ => 255,
            };
            *pixel = Color::rgba(43, 151, 229, alpha);
        }
    }
    source
}

fn planned(source: &Surface) -> AlphaRunPlan {
    *AlphaRunPlan::for_surface(source, usize::MAX, None).expect("long sparse/opaque runs")
}

#[test]
fn cached_alpha_runs_match_integer_blits_clips_and_warp_fallback() {
    let source = striped_source();
    let plan = planned(&source);
    assert!(plan.retained_bytes() <= size_of_val(source.pixels()) / 16);
    assert!(plan.retained_bytes() <= MAX_ALPHA_RUN_BYTES);
    for (x, y) in [(0.0, 0.0), (-37.0, 19.0), (18.0, -45.0), (0.25, 1.5)] {
        let transform = Transform2D {
            translate_x: x,
            translate_y: y,
            ..Transform2D::default()
        };
        for clip in [
            None,
            Some(PhysicalRect::new(89.25, 5.75, 713.5, 104.5)),
            Some(PhysicalRect::new(302.5, 19.5, 190.0, 41.0)),
        ] {
            for opacity in [1.0, 1.5, 0.6] {
                let mut old = Surface::new(900, 120, Color::rgba(91, 37, 172, 183));
                let mut new = old.clone();
                assert!(composite_cached_surface(
                    &mut old,
                    &source,
                    CachedAlpha::Unknown,
                    transform,
                    opacity,
                    clip,
                    None,
                ));
                assert!(composite_cached_surface(
                    &mut new,
                    &source,
                    CachedAlpha::Runs(&plan),
                    transform,
                    opacity,
                    clip,
                    None,
                ));
                assert_eq!(
                    old.pixels(),
                    new.pixels(),
                    "transform={transform:?} clip={clip:?} opacity={opacity}"
                );
            }
        }
    }
}

#[test]
fn alpha_run_metadata_skips_low_benefit_small_and_budget_limited_surfaces() {
    let small = Surface::new(37, 12, Color::TRANSPARENT);
    assert!(AlphaRunPlan::for_surface(&small, usize::MAX, None).is_none());
    let uniform_partial = Surface::new(1024, 128, Color::rgba(0, 0, 0, 123));
    assert!(AlphaRunPlan::for_surface(&uniform_partial, usize::MAX, None).is_none());
    let mut alternating = Surface::new(1024, 128, Color::TRANSPARENT);
    for (i, pixel) in alternating.pixels_mut().iter_mut().enumerate() {
        if i.is_multiple_of(2) {
            *pixel = Color::BLACK;
        }
    }
    assert!(AlphaRunPlan::for_surface(&alternating, usize::MAX, None).is_none());
    let source = striped_source();
    let plan = planned(&source);
    assert!(AlphaRunPlan::for_surface(&source, plan.retained_bytes() - 1, None).is_none());
}

struct CancelAfter {
    checks: AtomicUsize,
    allowed: usize,
}

impl RasterControl for CancelAfter {
    fn is_cancelled(&self) -> bool {
        self.checks.fetch_add(1, Ordering::Relaxed) >= self.allowed
    }
}

#[test]
fn cached_alpha_runs_preserve_cancelled_blit_and_stop_building_plan() {
    let source = striped_source();
    let canceled = CancelAfter {
        checks: AtomicUsize::new(0),
        allowed: 0,
    };
    assert!(AlphaRunPlan::for_surface(&source, usize::MAX, Some(&canceled)).is_none());
    let plan = planned(&source);
    let mut old = Surface::new(1024, 128, Color::WHITE);
    let mut new = old.clone();
    let old_control = CancelAfter {
        checks: AtomicUsize::new(0),
        allowed: 1,
    };
    let new_control = CancelAfter {
        checks: AtomicUsize::new(0),
        allowed: 1,
    };
    assert!(!composite_cached_surface(
        &mut old,
        &source,
        CachedAlpha::Unknown,
        Transform2D::default(),
        1.0,
        None,
        Some(&old_control),
    ));
    assert!(!composite_cached_surface(
        &mut new,
        &source,
        CachedAlpha::Runs(&plan),
        Transform2D::default(),
        1.0,
        None,
        Some(&new_control),
    ));
    assert_eq!(old.pixels(), new.pixels());
    assert_eq!(
        old_control.checks.load(Ordering::Relaxed),
        new_control.checks.load(Ordering::Relaxed)
    );
}

#[test]
fn retained_alpha_plan_counts_long_copy_skip_and_mixed_work() {
    let source = striped_source();
    let plan = planned(&source);
    let mut copied = 0_usize;
    let mut skipped = 0_usize;
    let mut mixed = 0_usize;
    for row in plan.row_offsets.windows(2) {
        let mut start = 0;
        let spans = &plan.runs[row[0] as usize..row[1] as usize];
        assert!(spans.len() <= MAX_ALPHA_RUNS_PER_ROW);
        for run in spans {
            let len = run.end as usize - start;
            match run.kind {
                AlphaRunKind::Transparent => skipped += len,
                AlphaRunKind::Opaque => copied += len,
                AlphaRunKind::Mixed => mixed += len,
            }
            start = run.end as usize;
        }
        assert_eq!(start, 1024);
    }
    assert_eq!(copied, 32 * (1024 + 768));
    assert_eq!(skipped, 32 * (1024 + 128));
    assert_eq!(mixed, 32 * (1024 + 128));
    assert_eq!(copied + skipped + mixed, source.pixels().len());
    // The previous path classified every pixel in the three nonopaque row
    // kinds. The run path classifies only the mixed spans at render time.
    assert!(mixed * 2 < 32 * 1024 * 3);
    eprintln!(
        "CACHED_ALPHA_WORK pixels={} old_mixed_pixel_branches={} new_mixed_pixel_branches={mixed} bulk_copy_pixels={copied} skipped_pixels={skipped} retained_metadata_bytes={}",
        source.pixels().len(),
        32 * 1024 * 3,
        plan.retained_bytes()
    );
}
