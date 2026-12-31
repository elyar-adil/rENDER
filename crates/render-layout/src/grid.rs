//! Bounded, deterministic helpers for the first Grid layout slice.
//!
//! DOM/style access and fragment construction stay in the reference solver;
//! this module owns track repetition, row-major placement and axis sizing so
//! those algorithms can be tested independently.

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TrackSizing {
    /// An unoccupied explicit auto-fit track, retained for grid-line indexing.
    Collapsed,
    Fixed(f32),
    Flexible {
        minimum: f32,
        factor: f32,
    },
    /// A resolved auto maximum can stretch under Grid content alignment.
    Auto {
        minimum: f32,
    },
    /// minmax(<definite length>, auto): the authored minimum, not the
    /// item's automatic minimum, is the available-space shrink floor.
    AutoFixedMinimum {
        minimum: f32,
    },
    /// An intrinsic min-content or max-content track. A standalone
    /// keyword has the same intrinsic minimum and maximum and cannot
    /// shrink below its contribution. A definite `minmax()` minimum can.
    Content {
        minimum: f32,
        min_content: bool,
        fixed_minimum: bool,
    },
    /// An unresolved length fallback is not an authored auto maximum.
    Intrinsic {
        minimum: f32,
    },
}

impl TrackSizing {
    pub(crate) fn minimum(self) -> f32 {
        match self {
            Self::Collapsed => 0.0,
            Self::Fixed(value) => value,
            Self::Flexible { minimum, .. }
            | Self::Auto { minimum }
            | Self::AutoFixedMinimum { minimum }
            | Self::Content { minimum, .. }
            | Self::Intrinsic { minimum } => minimum,
        }
        .max(0.0)
    }
    pub(crate) const fn is_auto_max(self) -> bool {
        matches!(self, Self::Auto { .. } | Self::AutoFixedMinimum { .. })
    }

    fn shrink_floor(self, item_minimum: Option<f32>) -> Option<f32> {
        match self {
            Self::Auto { minimum } => item_minimum.map(|item| minimum.max(item)),
            Self::AutoFixedMinimum { minimum }
            | Self::Content {
                minimum,
                fixed_minimum: true,
                ..
            } => Some(minimum),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SizedAxis {
    sizes: Vec<f32>,
    offsets: Vec<f32>,
    extent: f32,
    // Only needed when there are collapsed tracks; ordinary grids use their indices.
    active_ordinals: Option<Vec<usize>>,
    active_count: usize,
}

impl SizedAxis {
    pub(crate) fn size(&self, index: usize) -> f32 {
        self.sizes.get(index).copied().unwrap_or(0.0)
    }

    pub(crate) fn offset(&self, index: usize) -> f32 {
        self.offsets.get(index).copied().unwrap_or(0.0)
    }

    pub(crate) fn active_ordinal(&self, index: usize) -> usize {
        self.active_ordinals
            .as_ref()
            .map_or(index, |ordinals| ordinals[index])
    }

    pub(crate) const fn active_count(&self) -> usize {
        self.active_count
    }

    pub(crate) const fn extent(&self) -> f32 {
        self.extent
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GridLimitError {
    TrackLimit,
}

/// Expand a standalone auto-repeat once the available size is definite.
/// Both auto-fit and auto-fill establish all fitting explicit grid lines before
/// placement; auto-fit emptiness is resolved only after placement.
/// The expansion is checked before allocating.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub(crate) fn expand_auto_repeat(
    pattern: &[TrackSizing],
    available: f32,
    gap: f32,
    max_tracks: usize,
) -> Result<Vec<TrackSizing>, GridLimitError> {
    if pattern.is_empty() {
        return Ok(vec![TrackSizing::Flexible {
            minimum: 0.0,
            factor: 1.0,
        }]);
    }
    let pattern_minimum = pattern.iter().map(|track| track.minimum()).sum::<f32>();
    let pattern_gaps = gap.max(0.0) * count_as_f32(pattern.len().saturating_sub(1));
    let denominator = pattern_minimum + pattern_gaps + gap.max(0.0);
    let fitting_repetitions = if denominator > 0.0 {
        (((available.max(0.0) + gap.max(0.0)) / denominator).floor() as usize).max(1)
    } else {
        1
    };
    let repetitions = fitting_repetitions;
    let track_count = repetitions
        .checked_mul(pattern.len())
        .filter(|count| *count <= max_tracks)
        .ok_or(GridLimitError::TrackLimit)?;
    let mut expanded = Vec::with_capacity(track_count);
    for _ in 0..repetitions {
        expanded.extend_from_slice(pattern);
    }
    Ok(expanded)
}

/// Collapse only unoccupied explicit auto-fit tracks. A placed item occupies
/// every track in its span, including when it has a zero-size box. Implicit
/// tracks after the repeated template never collapse.
pub(crate) fn collapse_auto_fit_tracks(
    tracks: &mut [TrackSizing],
    explicit_count: usize,
    spans: impl Iterator<Item = (usize, usize)>,
) {
    // Difference counts make overlapping spans O(items + explicit tracks),
    // without visiting each spanned track again.
    let mut endpoints = vec![(0usize, 0usize); explicit_count + 1];
    for (start, span) in spans {
        let end = start.saturating_add(span).min(explicit_count);
        if start < end {
            endpoints[start].0 += 1;
            endpoints[end].1 += 1;
        }
    }
    let mut occupied = 0usize;
    for (track, (starts, ends)) in tracks.iter_mut().take(explicit_count).zip(endpoints) {
        occupied = occupied - ends + starts;
        if occupied == 0 {
            *track = TrackSizing::Collapsed;
        }
    }
}

pub(crate) fn required_rows(item_count: usize, column_count: usize) -> usize {
    item_count.div_ceil(column_count.max(1))
}

pub(crate) fn automatic_position(index: usize, column_count: usize) -> (usize, usize) {
    let columns = column_count.max(1);
    (index / columns, index % columns)
}

/// Size tracks against either a definite available size or intrinsic item
/// contributions. Fixed tracks do not grow for content; intrinsic tracks do.
/// Flexible tracks take their base size from their minimum and divide the
/// remaining definite space by their flex factors (CSS Grid §12.5.1); their
/// content contributions are only a max-content fallback for an indefinite
/// container, never a floor that can push `1fr` tracks past the container.
pub(crate) fn size_axis(
    tracks: &[TrackSizing],
    available: Option<f32>,
    gap: f32,
    contributions: &[f32],
    stretch_auto: bool,
) -> SizedAxis {
    size_axis_with_minimums(tracks, available, gap, contributions, None, stretch_auto)
}

/// An auto maximum has a preferred contribution and a minimum contribution.
/// The latter matters only if preferred sizes cannot fit a definite axis.
/// Existing tracks without a separately measured minimum retain their
/// previous contribution as a floor; fixed and intrinsic tracks never shrink.
#[allow(
    clippy::too_many_lines,
    reason = "Keep base sizing, constrained growth, flex distribution and final track offsets in one deterministic pipeline"
)]
pub(crate) fn size_axis_with_minimums(
    tracks: &[TrackSizing],
    available: Option<f32>,
    gap: f32,
    contributions: &[f32],
    minimums: Option<&[f32]>,
    stretch_auto: bool,
) -> SizedAxis {
    let gap = gap.max(0.0);
    let active = |track: &TrackSizing| *track != TrackSizing::Collapsed;
    let active_count = tracks.iter().filter(|track| active(track)).count();
    let has_collapsed = active_count != tracks.len();
    let gaps = gap * count_as_f32(active_count.saturating_sub(1));
    let mut sizes = tracks
        .iter()
        .enumerate()
        .map(|(index, track)| {
            let contribution = contributions.get(index).copied().unwrap_or(0.0).max(0.0);
            match *track {
                TrackSizing::Collapsed => 0.0,
                TrackSizing::Fixed(value) => value.max(0.0),
                TrackSizing::Auto { minimum }
                | TrackSizing::AutoFixedMinimum { minimum }
                | TrackSizing::Content { minimum, .. }
                | TrackSizing::Intrinsic { minimum } => minimum.max(contribution).max(0.0),
                TrackSizing::Flexible { minimum, .. } => {
                    if available.is_some() {
                        minimum.max(0.0)
                    } else {
                        minimum.max(contribution).max(0.0)
                    }
                }
            }
        })
        .collect::<Vec<_>>();

    if let Some(available) = available {
        if sizes.iter().sum::<f32>() + gaps > available.max(0.0)
            && (minimums.is_some()
                || tracks
                    .iter()
                    .any(|track| track.shrink_floor(None).is_some()))
        {
            let mut capacity = Vec::new();
            for (index, track) in tracks.iter().enumerate() {
                if let Some(floor) =
                    track.shrink_floor(minimums.and_then(|values| values.get(index).copied()))
                {
                    let preferred = sizes[index];
                    let floor = floor.max(0.0).min(preferred);
                    if floor < preferred {
                        sizes[index] = floor;
                        capacity.push((index, preferred - floor));
                    }
                }
            }
            // Grow the auto bases equally towards their preferred limits.
            // This never shrinks unrelated tracks, or goes below an authored
            // track/item minimum when the grid itself must overflow.
            let mut free = (available.max(0.0) - gaps - sizes.iter().sum::<f32>()).max(0.0);
            capacity.sort_by(|a, b| a.1.total_cmp(&b.1));
            let mut level = 0.0;
            for (index, &(_, limit)) in capacity.iter().enumerate() {
                let count = count_as_f32(capacity.len() - index);
                let needed = (limit - level) * count;
                if needed > free {
                    level += free / count;
                    break;
                }
                free -= needed;
                level = limit;
            }
            for (index, limit) in capacity {
                sizes[index] += limit.min(level);
            }
        }
        let base = sizes.iter().sum::<f32>() + gaps;
        let free = (available.max(0.0) - base).max(0.0);
        let factor_sum = tracks
            .iter()
            .map(|track| match track {
                TrackSizing::Flexible { factor, .. } => factor.max(0.0),
                TrackSizing::Collapsed
                | TrackSizing::Fixed(_)
                | TrackSizing::Auto { .. }
                | TrackSizing::AutoFixedMinimum { .. }
                | TrackSizing::Content { .. }
                | TrackSizing::Intrinsic { .. } => 0.0,
            })
            .sum::<f32>();
        if free > 0.0 && factor_sum > 0.0 {
            for (size, track) in sizes.iter_mut().zip(tracks) {
                if let TrackSizing::Flexible { factor, .. } = track {
                    *size += free * factor.max(0.0) / factor_sum;
                }
            }
        } else if free > 0.0 && stretch_auto {
            // CSS Grid §12.8: after intrinsic and flexible sizing, divide
            // remaining definite free space equally among tracks with an
            // auto max track sizing function. Collapsed tracks have been
            // replaced by fixed zero tracks and never participate.
            let auto_count = tracks.iter().filter(|track| track.is_auto_max()).count();
            if auto_count > 0 {
                let additional = free / count_as_f32(auto_count);
                for (size, track) in sizes.iter_mut().zip(tracks) {
                    if track.is_auto_max() {
                        *size += additional;
                    }
                }
            }
        }
    }

    let mut cursor = 0.0;
    if has_collapsed {
        let mut active_count = 0;
        let mut active_ordinals = Vec::with_capacity(tracks.len());
        let mut offsets = Vec::with_capacity(tracks.len());
        for (index, track) in tracks.iter().enumerate() {
            // Collapsed runs do not allocate their own gutters. Successive
            // noncollapsed tracks retain the normal single grid gutter.
            if active(track) && active_count > 0 {
                cursor += gap;
            }
            offsets.push(cursor);
            active_ordinals.push(active_count);
            if active(track) {
                active_count += 1;
                cursor += sizes[index];
            }
        }
        return SizedAxis {
            sizes,
            offsets,
            extent: cursor,
            active_ordinals: Some(active_ordinals),
            active_count,
        };
    }
    let offsets = sizes
        .iter()
        .map(|size| {
            let offset = cursor;
            cursor += *size + gap;
            offset
        })
        .collect::<Vec<_>>();
    let extent = if sizes.is_empty() { 0.0 } else { cursor - gap };
    SizedAxis {
        sizes,
        offsets,
        extent,
        active_ordinals: None,
        active_count: tracks.len(),
    }
}

#[allow(clippy::cast_precision_loss)]
fn count_as_f32(count: usize) -> f32 {
    u32::try_from(count).map_or(u32::MAX as f32, |count| count as f32)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp)]

    use super::{
        GridLimitError, TrackSizing, automatic_position, collapse_auto_fit_tracks,
        expand_auto_repeat, required_rows, size_axis,
    };

    #[test]
    fn definite_axis_distributes_remaining_space_after_fixed_tracks_and_gaps() {
        let axis = size_axis(
            &[
                TrackSizing::Fixed(100.0),
                TrackSizing::Flexible {
                    minimum: 0.0,
                    factor: 1.0,
                },
                TrackSizing::Flexible {
                    minimum: 0.0,
                    factor: 2.0,
                },
            ],
            Some(430.0),
            15.0,
            &[],
            false,
        );
        assert_eq!(axis.size(0), 100.0);
        assert_eq!(axis.size(1), 100.0);
        assert_eq!(axis.size(2), 200.0);
        assert_eq!(axis.offset(2), 230.0);
        assert_eq!(axis.extent(), 430.0);
    }

    #[test]
    fn definite_flexible_tracks_ignore_max_content_and_share_the_container() {
        // CSS Grid §12.5.1: the base size of a flexible track is its minimum;
        // max-content contributions must not push `1fr` tracks past a definite
        // container (an overflowing item overflows the track instead).
        let axis = size_axis(
            &[
                TrackSizing::Flexible {
                    minimum: 0.0,
                    factor: 1.0,
                },
                TrackSizing::Flexible {
                    minimum: 0.0,
                    factor: 1.0,
                },
                TrackSizing::Flexible {
                    minimum: 0.0,
                    factor: 1.0,
                },
                TrackSizing::Flexible {
                    minimum: 0.0,
                    factor: 1.0,
                },
            ],
            Some(1060.0),
            20.0,
            &[590.0, 590.0, 590.0, 590.0],
            false,
        );
        assert_eq!(axis.size(0), 250.0);
        assert_eq!(axis.size(3), 250.0);
        assert_eq!(axis.offset(1), 270.0);
        assert_eq!(axis.extent(), 1060.0);
    }

    #[test]
    fn indefinite_flexible_tracks_fall_back_to_max_content() {
        let axis = size_axis(
            &[TrackSizing::Flexible {
                minimum: 0.0,
                factor: 1.0,
            }],
            None,
            0.0,
            &[321.0],
            false,
        );
        assert_eq!(axis.size(0), 321.0);
        assert_eq!(axis.extent(), 321.0);
    }

    #[test]
    fn auto_repeat_establishes_all_fitting_explicit_lines_before_placement() {
        let pattern = [TrackSizing::Flexible {
            minimum: 140.0,
            factor: 1.0,
        }];
        assert_eq!(
            expand_auto_repeat(&pattern, 620.0, 10.0, 32).unwrap().len(),
            4
        );
        assert_eq!(
            expand_auto_repeat(&pattern, 100_000.0, 0.0, 8),
            Err(GridLimitError::TrackLimit)
        );
    }

    #[test]
    fn auto_fit_retains_explicit_lines_spans_implicit_tracks_and_active_gutters() {
        let mut tracks = vec![TrackSizing::Fixed(20.0); 8];
        collapse_auto_fit_tracks(&mut tracks, 7, [(1, 2), (5, 1), (7, 1)].into_iter());
        assert_eq!(
            tracks,
            [
                TrackSizing::Collapsed,
                TrackSizing::Fixed(20.0),
                TrackSizing::Fixed(20.0),
                TrackSizing::Collapsed,
                TrackSizing::Collapsed,
                TrackSizing::Fixed(20.0),
                TrackSizing::Collapsed,
                TrackSizing::Fixed(20.0),
            ]
        );
        let axis = size_axis(&tracks, Some(200.0), 10.0, &[100.0; 8], false);
        assert_eq!(axis.active_count(), 4);
        assert_eq!(axis.active_ordinal(5), 2);
        assert_eq!(axis.offset(1), 0.0);
        assert_eq!(axis.offset(2), 30.0);
        assert_eq!(axis.offset(5), 60.0);
        assert_eq!(axis.offset(7), 90.0);
        assert_eq!(axis.extent(), 110.0);
    }

    #[test]
    fn auto_fit_collapsed_fractions_do_not_consume_free_space_or_gap() {
        let mut tracks = vec![
            TrackSizing::Flexible {
                minimum: 20.0,
                factor: 1.0
            };
            5
        ];
        collapse_auto_fit_tracks(&mut tracks, 5, [(0, 1), (3, 1)].into_iter());
        let axis = size_axis(&tracks, Some(200.0), 15.0, &[], false);
        assert_eq!(axis.size(0), 92.5);
        assert_eq!(axis.size(3), 92.5);
        assert_eq!(axis.offset(3), 107.5);
        assert_eq!(axis.extent(), 200.0);
    }

    #[test]
    fn content_stretch_only_expands_resolved_auto_maximum_tracks() {
        let tracks = [
            TrackSizing::Auto { minimum: 20.0 },
            TrackSizing::Fixed(40.0),
            TrackSizing::Auto { minimum: 30.0 },
            TrackSizing::Intrinsic { minimum: 10.0 },
            TrackSizing::Collapsed,
        ];
        let contributions = [35.0, 0.0, 30.0, 10.0, 500.0];
        let axis = size_axis(&tracks, Some(200.0), 5.0, &contributions, true);
        assert_eq!(axis.size(0), 70.0);
        assert_eq!(axis.size(1), 40.0);
        assert_eq!(axis.size(2), 65.0);
        assert_eq!(axis.size(3), 10.0);
        assert_eq!(axis.size(4), 0.0);
        assert_eq!(axis.extent(), 200.0);
        let axis = size_axis(&tracks, Some(200.0), 5.0, &contributions, false);
        assert_eq!(axis.extent(), 130.0);
        let axis = size_axis(&tracks, None, 5.0, &contributions, true);
        assert_eq!(axis.extent(), 130.0);
    }

    #[test]
    fn flexible_tracks_consume_free_space_before_auto_maximum_stretch() {
        let tracks = [
            TrackSizing::Auto { minimum: 30.0 },
            TrackSizing::Fixed(50.0),
            TrackSizing::Flexible {
                minimum: 60.0,
                factor: 1.0,
            },
        ];
        let axis = size_axis(&tracks, Some(300.0), 10.0, &[], true);
        assert_eq!(axis.size(0), 30.0);
        assert_eq!(axis.size(1), 50.0);
        assert_eq!(axis.size(2), 200.0);
        assert_eq!(axis.extent(), 300.0);
    }

    #[test]
    fn automatic_placement_is_bounded_row_major_arithmetic() {
        assert_eq!(required_rows(7, 3), 3);
        assert_eq!(automatic_position(0, 3), (0, 0));
        assert_eq!(automatic_position(4, 3), (1, 1));
        assert_eq!(automatic_position(6, 3), (2, 0));
    }
}

#[cfg(test)]
mod independent_auto_minimum_tests {
    #![allow(clippy::float_cmp)]
    use super::*;

    #[test]
    fn auto_bases_grow_equally_toward_limits_without_shrinking_fixed_or_intrinsic() {
        let tracks = [
            TrackSizing::Fixed(40.0),
            TrackSizing::Auto { minimum: 20.0 },
            TrackSizing::Auto { minimum: 10.0 },
            TrackSizing::Intrinsic { minimum: 30.0 },
        ];
        let axis = size_axis_with_minimums(
            &tracks,
            Some(220.0),
            0.0,
            &[0.0, 200.0, 140.0, 30.0],
            Some(&[0.0, 20.0, 40.0, 0.0]),
            false,
        );
        assert_eq!(
            [axis.size(0), axis.size(1), axis.size(2), axis.size(3)],
            [40.0, 65.0, 85.0, 30.0]
        );
    }
}
