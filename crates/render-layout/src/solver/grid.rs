//! Deterministic reference layout for block and inline formatting contexts.

use crate::fragment::{FragmentId, FragmentKind};
use crate::geometry::PhysicalRect;
use crate::grid::GridLimitError;
use crate::grid::TrackSizing;
use crate::grid::automatic_position;
use crate::grid::collapse_auto_fit_tracks;
use crate::grid::expand_auto_repeat;
use crate::grid::required_rows;
use crate::grid::{size_axis, size_axis_with_minimums};
use crate::solver::GridItem;
use crate::solver::LayoutDiagnostic;
use crate::solver::LayoutDiagnosticCode;
use crate::solver::Solver;
use crate::solver::block::FlexHeight;
use crate::solver::resolve::count_as_f32;
use crate::solver::resolve::is_rtl;
use crate::solver::resolve::length_depends_on_percentage;
use crate::tree::FormattingNodeKind;
use crate::tree::{FormattingContextKind, FormattingNodeId};
use render_css::computed::ComputedStyle;
use render_css::properties::GridAutoFlow;
use render_css::properties::GridAutoRepeat;
use render_css::properties::GridLine;
use render_css::properties::GridTemplate;
use render_css::properties::GridTrack;
use render_css::properties::GridTrackBreadth;
use render_css::properties::JustifyContent;
use render_css::properties::LengthPercentage;
use render_css::properties::MarginTrim;
use render_css::properties::Size;
use render_css::properties::TypedPropertyValue;
use render_css::properties::{
    AlignContent, AlignItems, AlignSelf, AutoLengthPercentage, BoxSizing, FlexBasis, Gap,
    InlineAlignmentPosition, InlineSelfAlignment, MaxSize,
};
use render_dom::NodeId;
use std::collections::{HashMap, HashSet, VecDeque};

/// One child's declared placement before the auto-placement pass resolves the
/// automatic axes. Spans are already normalized to at least one track.
#[derive(Clone, Copy)]
struct GridItemSpec {
    node: FormattingNodeId,
    explicit_row: Option<usize>,
    row_span: usize,
    explicit_column: Option<usize>,
    column_span: usize,
}

pub(super) fn grid_template(style: Option<&ComputedStyle>, property: &str) -> GridTemplate {
    match style.and_then(|style| style.typed(property)) {
        Some(TypedPropertyValue::GridTemplate(template)) => template.clone(),
        _ => GridTemplate::None,
    }
}

/// The outer block-axis basis and box edges needed to resolve an auto
/// grid's used size without treating its intrinsic size as an input constraint.
#[derive(Clone, Copy)]
pub(super) struct GridBlockConstraints {
    pub outer_basis: f32,
    pub outer_basis_definite: bool,
    pub non_content: f32,
    pub box_sizing: BoxSizing,
}

impl<'a> Solver<'a> {
    /// Fixed explicit columns contribute their track widths (even if
    /// every item is empty), plus intrinsic gutters evaluated with cyclic
    /// percentages zero. Other/implicit column sizing remains on its
    /// existing intrinsic measurement path until its contributions are
    /// solved independently of the used grid size.
    fn grid_fixed_intrinsic_width(&mut self, node: FormattingNodeId) -> Option<f32> {
        let entry = self.formatting.get(node)?;
        let source = entry.source;
        let style = self.grid_item_style(node);
        if matches!(
            style.and_then(|s| s.typed("grid-auto-flow")),
            Some(TypedPropertyValue::GridAutoFlow(flow)) if flow.is_column()
        ) {
            return None;
        }
        let GridTemplate::Tracks(tracks) = grid_template(style, "grid-template-columns") else {
            return None;
        };
        if tracks.is_empty() || tracks.len() > self.options.limits.max_grid_tracks {
            return None;
        }
        // An implicit column may be needed when a child has an out-of-range
        // line, or when an explicit-row placement collides with its peers.
        // Do not approximate such placement using only the explicit widths.
        for child in &entry.children {
            if self.is_out_of_flow(*child) {
                continue;
            }
            let (start, span) = grid_axis_placement(
                self.grid_item_style(*child),
                "grid-column-start",
                "grid-column-end",
                tracks.len(),
            );
            let (row, _) = grid_axis_placement(
                self.grid_item_style(*child),
                "grid-row-start",
                "grid-row-end",
                1,
            );
            if row.is_some()
                || span > tracks.len()
                || start.is_some_and(|i| i.saturating_add(span) > tracks.len())
            {
                return None;
            }
        }
        let mut width = 0.0;
        for track in &tracks {
            let GridTrack::Breadth(GridTrackBreadth::LengthPercentage(value)) = track else {
                return None;
            };
            width += self.resolve_grid_length(value, None, "grid-template-columns", source)?;
        }
        let gap = self.resolve_gap(style, "column-gap", 0.0, source);
        Some(width + gap * count_as_f32(tracks.len().saturating_sub(1)))
    }

    /// Intrinsic sizing for ordinary row-major grids with auto and definite
    /// columns. The same cells that will be used by layout contribute to
    /// each column, rather than ordinary block flow's widest-child fallback.
    /// Complex placement and flexible/percentage track sizing keep their old
    /// path until the corresponding intrinsic track algorithm is implemented.
    pub(super) fn grid_intrinsic_width(
        &mut self,
        node: FormattingNodeId,
        minimum: bool,
    ) -> Option<f32> {
        if !matches!(
            self.formatting.get(node)?.kind,
            FormattingNodeKind::BlockContainer {
                context: FormattingContextKind::Grid
            } | FormattingNodeKind::AtomicInline {
                context: FormattingContextKind::Grid
            }
        ) {
            return None;
        }
        if let Some(width) = self.grid_intrinsic_widths.get(&(node, minimum)) {
            return *width;
        }
        let gutter = self.intrinsic_classic_width(node);
        if let Some(width) = self.grid_fixed_intrinsic_width(node) {
            let width = width + gutter;
            self.grid_intrinsic_widths
                .insert((node, false), Some(width));
            self.grid_intrinsic_widths.insert((node, true), Some(width));
            return Some(width);
        }
        let width = self
            .grid_auto_intrinsic_width(node, minimum)
            .map(|width| width + gutter);
        self.grid_intrinsic_widths.insert((node, minimum), width);
        width
    }

    fn grid_auto_intrinsic_width(&mut self, node: FormattingNodeId, minimum: bool) -> Option<f32> {
        let entry = self.formatting.get(node)?;
        let source = entry.source;
        let style = self.grid_item_style(node);
        if matches!(
            style.and_then(|s| s.typed("grid-auto-flow")),
            Some(TypedPropertyValue::GridAutoFlow(flow)) if flow.is_column()
        ) || matches!(
            style.and_then(|s| s.typed("margin-trim")),
            Some(TypedPropertyValue::MarginTrim(trim)) if *trim != MarginTrim::default()
        ) {
            return None;
        }
        let children = entry
            .children
            .iter()
            .copied()
            .filter(|child| !self.is_out_of_flow(*child))
            .collect::<Vec<_>>();
        for child in &children {
            let style = self.grid_item_style(*child);
            if [
                "grid-column-start",
                "grid-column-end",
                "grid-row-start",
                "grid-row-end",
            ]
            .into_iter()
            .any(|property| {
                matches!(style.and_then(|s| s.typed(property)),
                    Some(TypedPropertyValue::GridLine(line)) if *line != GridLine::Auto)
            }) || matches!(style.and_then(|s| s.typed("order")), Some(TypedPropertyValue::Order(order)) if *order != 0)
            {
                return None;
            }
        }
        let tracks = match grid_template(style, "grid-template-columns") {
            GridTemplate::Tracks(tracks) => tracks,
            GridTemplate::None => {
                if children.is_empty() {
                    return Some(0.0);
                }
                // With row auto-placement and no explicit columns, the
                // first implicit column has the first auto-track function.
                let track = match style.and_then(|s| s.typed("grid-auto-columns")) {
                    Some(TypedPropertyValue::GridAutoTracks(tracks)) => tracks.0.first()?.clone(),
                    _ => GridTrack::Breadth(GridTrackBreadth::Auto),
                };
                vec![track]
            }
            GridTemplate::AutoRepeat { .. } => return None,
        };
        if tracks.is_empty() || tracks.len() > self.options.limits.max_grid_tracks {
            return None;
        }
        let mut resolved = Vec::with_capacity(tracks.len());
        for track in &tracks {
            let allowed = match track {
                GridTrack::Breadth(
                    GridTrackBreadth::Auto
                    | GridTrackBreadth::MinContent
                    | GridTrackBreadth::MaxContent,
                ) => true,
                GridTrack::Breadth(GridTrackBreadth::LengthPercentage(value)) => {
                    !length_depends_on_percentage(value)
                }
                GridTrack::MinMax {
                    minimum,
                    maximum:
                        GridTrackBreadth::Auto
                        | GridTrackBreadth::MinContent
                        | GridTrackBreadth::MaxContent,
                } => !length_depends_on_percentage(minimum),
                _ => false,
            };
            if !allowed {
                return None;
            }
            resolved.push(self.resolve_grid_track(track, None, "grid-template-columns", source));
        }
        let count = resolved.len();
        let mut widths = vec![0.0_f32; count];
        for (index, child) in children.into_iter().enumerate() {
            let column = index % count;
            let measurement_minimum = match resolved[column] {
                // A definite minmax() minimum is the min-content size
                // of the track even when its growth limit is intrinsic.
                TrackSizing::AutoFixedMinimum { .. }
                | TrackSizing::Content {
                    fixed_minimum: true,
                    ..
                } if minimum => continue,
                TrackSizing::Auto { .. } | TrackSizing::AutoFixedMinimum { .. } => minimum,
                TrackSizing::Content { min_content, .. } => min_content,
                _ => continue,
            };
            widths[column] =
                widths[column].max(self.block_intrinsic_width(&[child], measurement_minimum, 0));
        }
        let gap = self.resolve_gap(style, "column-gap", 0.0, source);
        Some(size_axis(&resolved, None, gap, &widths, false).extent())
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub(super) fn layout_grid_children(
        &mut self,
        children: &[FormattingNodeId],
        containing: PhysicalRect,
        positioning_containing: PhysicalRect,
        positioning_containing_rtl: bool,
        specified_height: Option<f32>,
        block_constraints: GridBlockConstraints,
        depth: usize,
        container_style: Option<&ComputedStyle>,
        container_source: Option<NodeId>,
    ) -> (Vec<FragmentId>, f32) {
        let container_rtl = is_rtl(container_style);
        let column_gap = self.resolve_gap(
            container_style,
            "column-gap",
            containing.size.width,
            container_source,
        );
        let row_gap = self.resolve_gap(
            container_style,
            "row-gap",
            specified_height.unwrap_or(0.0),
            container_source,
        );
        let column_template = grid_template(container_style, "grid-template-columns");
        let row_template = grid_template(container_style, "grid-template-rows");
        let flow = match container_style.and_then(|style| style.typed("grid-auto-flow")) {
            Some(TypedPropertyValue::GridAutoFlow(flow)) => *flow,
            _ => GridAutoFlow::Row,
        };
        let auto_columns = match container_style.and_then(|style| style.typed("grid-auto-columns"))
        {
            Some(TypedPropertyValue::GridAutoTracks(tracks)) => tracks
                .0
                .iter()
                .map(|track| {
                    self.resolve_grid_track(
                        track,
                        Some(containing.size.width),
                        "grid-auto-columns",
                        container_source,
                    )
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        };
        let Ok(mut columns) = self.expand_grid_template(
            &column_template,
            Some(containing.size.width),
            column_gap,
            "grid-template-columns",
            container_source,
        ) else {
            return (Vec::new(), 0.0);
        };
        // The number of explicit tracks before any implicit column is added.
        // `grid-auto-columns` cycles over the implicit tracks after this point.
        let template_column_count = columns.len();
        // Positive grid-line starts may create implicit columns beyond the
        // explicit template. Account for those before sizing the column axis.
        let mut required_columns = columns.len();
        for node in children.iter().copied() {
            let style = self.grid_item_style(node);
            let (start, span) = grid_axis_placement(
                style,
                "grid-column-start",
                "grid-column-end",
                template_column_count,
            );
            if let Some(start) = start {
                required_columns = required_columns.max(start.saturating_add(span));
            }
        }
        if required_columns > self.options.limits.max_grid_tracks {
            self.report_grid_track_limit(container_source);
            return (Vec::new(), 0.0);
        }
        grow_grid_tracks(
            &mut columns,
            required_columns,
            template_column_count,
            &auto_columns,
        );
        // A row-flow grid with no explicit columns still has one implicit
        // column, whose sizing is the authored grid-auto-columns or auto.
        // Default normal content alignment supplies any definite stretch.
        if columns.is_empty() && !flow.is_column() {
            grow_grid_tracks(&mut columns, 1, template_column_count, &auto_columns);
        }

        let auto_rows = match container_style.and_then(|style| style.typed("grid-auto-rows")) {
            Some(TypedPropertyValue::GridAutoTracks(tracks)) => tracks
                .0
                .iter()
                .map(|track| {
                    self.resolve_grid_track(
                        track,
                        specified_height,
                        "grid-auto-rows",
                        container_source,
                    )
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        };
        let Ok(mut rows) = self.expand_grid_template(
            &row_template,
            specified_height,
            row_gap,
            "grid-template-rows",
            container_source,
        ) else {
            return (Vec::new(), 0.0);
        };
        let template_row_count = rows.len();

        let mut specs = Vec::with_capacity(children.len());
        for node in children.iter().copied() {
            let style = self.grid_item_style(node);
            let (explicit_column, column_span) = grid_axis_placement(
                style,
                "grid-column-start",
                "grid-column-end",
                template_column_count,
            );
            let (explicit_row, row_span) =
                grid_axis_placement(style, "grid-row-start", "grid-row-end", template_row_count);
            if row_span
                .checked_mul(column_span)
                .is_none_or(|area| area > self.options.limits.max_grid_tracks)
            {
                self.report_grid_track_limit(container_source);
                return (Vec::new(), 0.0);
            }
            specs.push(GridItemSpec {
                node,
                explicit_row,
                row_span,
                explicit_column,
                column_span,
            });
        }

        let mut row_count = rows.len();
        for spec in &specs {
            if let Some(row) = spec.explicit_row {
                row_count = row_count.max(row.saturating_add(spec.row_span));
            }
        }
        if !specs.is_empty() {
            row_count = row_count.max(if flow.is_column() {
                1
            } else {
                required_rows(children.len(), columns.len())
            });
        }
        if columns.len().saturating_add(row_count) > self.options.limits.max_grid_tracks {
            self.report_grid_track_limit(container_source);
            return (Vec::new(), 0.0);
        }
        grow_grid_tracks(&mut rows, row_count, template_row_count, &auto_rows);

        let Some(placements) = self.auto_place_grid_items(
            &specs,
            &mut columns,
            template_column_count,
            &auto_columns,
            rows.len(),
            flow,
            container_source,
        ) else {
            return (Vec::new(), 0.0);
        };
        // Placement can create tracks in either axis (an auto item may land
        // past the rows sized for the explicit tracks, and a column-flow item
        // may need another implicit column).
        let mut final_columns = columns.len();
        let mut final_rows = rows.len();
        for (spec, placement) in specs.iter().zip(&placements) {
            let Some((row, column)) = placement else {
                continue;
            };
            final_columns = final_columns.max(column.saturating_add(spec.column_span));
            final_rows = final_rows.max(row.saturating_add(spec.row_span));
        }
        if final_columns > self.options.limits.max_grid_tracks
            || final_columns.saturating_add(final_rows) > self.options.limits.max_grid_tracks
        {
            self.report_grid_track_limit(container_source);
            return (Vec::new(), 0.0);
        }
        grow_grid_tracks(
            &mut columns,
            final_columns,
            template_column_count,
            &auto_columns,
        );
        grow_grid_tracks(&mut rows, final_rows, template_row_count, &auto_rows);

        // Grid line placement must see the full explicit auto-fit template.
        // Only now can empty repeated tracks and their neighboring gutters
        // collapse. In-flow spans keep every track they cross noncollapsed.
        if matches!(
            column_template,
            GridTemplate::AutoRepeat {
                kind: GridAutoRepeat::Fit,
                ..
            }
        ) {
            collapse_auto_fit_tracks(
                &mut columns,
                template_column_count,
                specs
                    .iter()
                    .zip(&placements)
                    .filter_map(|(spec, placement)| {
                        placement.map(|(_, column)| (column, spec.column_span))
                    }),
            );
        }
        if matches!(
            row_template,
            GridTemplate::AutoRepeat {
                kind: GridAutoRepeat::Fit,
                ..
            }
        ) {
            collapse_auto_fit_tracks(
                &mut rows,
                template_row_count,
                specs
                    .iter()
                    .zip(&placements)
                    .filter_map(|(spec, placement)| placement.map(|(row, _)| (row, spec.row_span))),
            );
        }

        // CSS Box 4: determine edge adjacency after placement and auto-fit
        // collapse, before sizing. A spanning item's end is its last track.
        let requested = match container_style.and_then(|s| s.typed("margin-trim")) {
            Some(TypedPropertyValue::MarginTrim(trim)) => *trim,
            _ => MarginTrim::default(),
        };
        let edges = |tracks: &[TrackSizing]| {
            let active = |track: &TrackSizing| *track != TrackSizing::Collapsed;
            (
                tracks.iter().position(active),
                tracks.iter().rposition(active),
            )
        };
        let (first_row, last_row) = edges(&rows);
        let (first_column, last_column) = edges(&columns);
        let item_trim = |spec: &GridItemSpec, row: usize, column: usize| {
            let mut trim = requested;
            if Some(row) != first_row {
                trim.remove(MarginTrim::BLOCK_START);
            }
            if Some(row + spec.row_span - 1) != last_row {
                trim.remove(MarginTrim::BLOCK_END);
            }
            if Some(column) != first_column {
                trim.remove(MarginTrim::INLINE_START);
            }
            if Some(column + spec.column_span - 1) != last_column {
                trim.remove(MarginTrim::INLINE_END);
            }
            trim
        };
        // Auto-sized implicit columns take their width from the largest item
        // in the column, exactly as the row axis takes its height from the
        // row's tallest item.
        let mut column_contributions = vec![0.0_f32; columns.len()];
        let mut column_minimums = vec![0.0_f32; columns.len()];
        let mut has_separate_minimum = false;
        for (spec, placement) in specs.iter().zip(&placements) {
            let Some((row, column)) = *placement else {
                continue;
            };
            let trim = item_trim(spec, row, column);
            let (preferred, minimum) = if spec.column_span == 1 {
                if let TrackSizing::Content { min_content, .. } = columns[column] {
                    // Intrinsic keyword tracks use the matching outer
                    // contribution, including definite width, margins and
                    // box-sizing. The track's own minimum controls shrink.
                    let value = self.grid_content_track_contribution(
                        spec.node,
                        min_content,
                        trim,
                        container_rtl,
                    );
                    (value, value)
                } else {
                    self.grid_item_outer_width_contributions(
                        spec.node,
                        containing.size.width,
                        trim,
                        container_rtl,
                    )
                }
            } else {
                self.grid_item_outer_width_contributions(
                    spec.node,
                    containing.size.width,
                    trim,
                    container_rtl,
                )
            };
            has_separate_minimum |= minimum < preferred;
            let column_end = column.saturating_add(spec.column_span);
            for (contributions, contribution) in [
                (&mut column_contributions, preferred),
                (&mut column_minimums, minimum),
            ] {
                let current = contributions[column..column_end].iter().sum::<f32>()
                    + column_gap * count_as_f32(spec.column_span.saturating_sub(1));
                if contribution > current {
                    let additional = (contribution - current) / count_as_f32(spec.column_span);
                    for track in &mut contributions[column..column_end] {
                        *track += additional;
                    }
                }
            }
        }

        // CSS Grid §12.2: `justify-content` aligns the grid inside the grid
        // container along the inline axis. `start`/`end` name writing-mode
        // edges, so the free space moves to the other side under RTL.
        let justify = match container_style.and_then(|style| style.typed("justify-content")) {
            Some(TypedPropertyValue::JustifyContent(value)) => *value,
            _ => JustifyContent::Normal,
        };
        for (preferred, minimum) in column_contributions.iter_mut().zip(&column_minimums) {
            *preferred = preferred.max(*minimum);
        }
        let column_axis = size_axis_with_minimums(
            &columns,
            Some(containing.size.width),
            column_gap,
            &column_contributions,
            has_separate_minimum.then_some(column_minimums.as_slice()),
            matches!(justify, JustifyContent::Normal | JustifyContent::Stretch),
        );
        let free_inline = (containing.size.width - column_axis.extent()).max(0.0);
        let (justify_offset, extra_column_gap) =
            grid_content_offsets(justify, free_inline, column_axis.active_count());
        let column_width = |column: usize, span: usize| -> f32 {
            (column..column.saturating_add(span))
                .map(|column| column_axis.size(column))
                .sum::<f32>()
                + (column_gap + extra_column_gap) * count_as_f32(span.saturating_sub(1))
        };
        let column_origin = |column: usize, span: usize| -> f32 {
            let logical = column_axis.offset(column)
                + extra_column_gap * count_as_f32(column_axis.active_ordinal(column));
            let width = column_width(column, span);
            if container_rtl {
                // Positive grid line numbers count from the inline-start edge
                // (CSS Grid §8.3), which is the right edge under RTL.
                containing.origin.x + containing.size.width - justify_offset - logical - width
            } else {
                containing.origin.x + justify_offset + logical
            }
        };
        let block_align = match container_style.and_then(|s| s.typed("align-items")) {
            Some(TypedPropertyValue::AlignItems(align)) => *align,
            _ => AlignItems::Normal,
        };
        let inline_align = match container_style.and_then(|s| s.typed("justify-items")) {
            Some(TypedPropertyValue::JustifyItems(InlineSelfAlignment::Legacy(Some(pos)))) => {
                InlineSelfAlignment::Position(*pos, None)
            }
            Some(TypedPropertyValue::JustifyItems(InlineSelfAlignment::Legacy(None))) => {
                InlineSelfAlignment::Normal
            }
            Some(TypedPropertyValue::JustifyItems(align)) => *align,
            _ => InlineSelfAlignment::Normal,
        };
        let mut row_contributions = vec![0.0_f32; rows.len()];
        let mut items = Vec::with_capacity(children.len());
        for (spec, placement) in specs.iter().zip(&placements) {
            let Some((row, column)) = *placement else {
                continue;
            };
            let node = spec.node;
            let row_span = spec.row_span;
            let column_span = spec.column_span;
            let item_style = self.grid_item_style(node);
            let row_end = row.saturating_add(row_span);
            let track_width = column_width(column, column_span);
            let track_x = column_origin(column, column_span);
            let item_source = self.formatting.get(node).and_then(|node| node.source);
            let trim = item_trim(spec, row, column);
            // Track stretch enlarges the grid area, not an item's authored
            // width. A definite item width is resolved by the block solver
            // against its grid area, retaining box-sizing and inline margins.
            // Only an auto-width item uses the existing stretch path.
            let inline_align = self.grid_item_inline_align(node, inline_align);
            let (auto_left, auto_right) =
                Self::grid_auto_inline_margins(item_style, trim, container_rtl);
            let forced_content_width = self.grid_item_axis_is_auto(node, "width").then(|| {
                let extras =
                    self.flex_non_margin_extras(item_style, true, track_width, item_source);
                let margins = self.grid_inline_margins(
                    item_style,
                    track_width,
                    item_source,
                    trim,
                    container_rtl,
                );
                let available = (track_width - extras - margins).max(0.0);
                if matches!(
                    inline_align,
                    InlineSelfAlignment::Normal | InlineSelfAlignment::Stretch
                ) && !auto_left
                    && !auto_right
                {
                    available
                } else {
                    self.max_content_width(node)
                        .min(self.min_content_width(node).max(available))
                }
            });
            // Fixed tracks already have a definite grid area; otherwise
            // measuring against the whole container height incorrectly
            // resolves cyclic percentages before row sizing.
            let tentative_height = rows[row..row_end]
                .iter()
                .try_fold(0.0, |sum, track| {
                    if let TrackSizing::Fixed(height) = track {
                        Some(sum + height)
                    } else {
                        None
                    }
                })
                .map(|height| height + row_gap * count_as_f32(row_span.saturating_sub(1)));
            let align = self.grid_item_block_align(node, block_align);
            let auto_block_start = !trim.contains(MarginTrim::BLOCK_START)
                && Self::margin_is_auto(item_style, "margin-top");
            let auto_block_end = !trim.contains(MarginTrim::BLOCK_END)
                && Self::margin_is_auto(item_style, "margin-bottom");
            let stretch_height = self.grid_item_axis_is_auto(node, "height")
                && matches!(align, AlignItems::Normal | AlignItems::Stretch)
                && !auto_block_start
                && !auto_block_end;
            let sticky_start = self.sticky_boxes.len();
            let clipping_start = self.clipping_boxes.len();
            let result = match self.formatting.get(node).map(|node| &node.kind) {
                Some(FormattingNodeKind::BlockContainer { .. }) => self
                    .layout_block_with_containing_height(
                        node,
                        PhysicalRect::new(
                            track_x,
                            containing.origin.y,
                            track_width,
                            tentative_height.unwrap_or(0.0),
                        ),
                        container_rtl,
                        positioning_containing,
                        positioning_containing_rtl,
                        containing.origin.y,
                        depth,
                        forced_content_width,
                        // Grid items are in-flow: their percentage heights are
                        // definite only against a definite grid height
                        // (CSS 2 §10.5).
                        // Grid items establish independent formatting
                        // contexts; their margins do not collapse with their
                        // children (CSS Grid §6).
                        tentative_height.is_some(),
                        false,
                        tentative_height
                            .filter(|_| stretch_height)
                            .map(FlexHeight::StretchMarginBox),
                        None,
                        trim,
                    ),
                _ => self.layout_anonymous_block(
                    node,
                    PhysicalRect::new(
                        track_x,
                        containing.origin.y,
                        track_width,
                        tentative_height.unwrap_or(0.0),
                    ),
                    container_rtl,
                    positioning_containing,
                    positioning_containing_rtl,
                    containing.origin.y,
                    depth,
                    tentative_height,
                ),
            };
            let Some(result) = result else {
                continue;
            };
            let current_height = row_contributions[row..row_end].iter().sum::<f32>()
                + row_gap * count_as_f32(row_span.saturating_sub(1));
            if result.outer_height > current_height {
                let additional = (result.outer_height - current_height) / count_as_f32(row_span);
                for contribution in &mut row_contributions[row..row_end] {
                    *contribution += additional;
                }
            }
            items.push(GridItem {
                fragment: result.fragment,
                node,
                trim,
                forced_content_width,
                tentative_height,
                align,
                inline_align,
                auto_block_start,
                auto_block_end,
                sticky_range: sticky_start..self.sticky_boxes.len(),
                clipping_range: clipping_start..self.clipping_boxes.len(),
                row,
                row_span,
                column,
                column_span,
                natural_outer_height: result.outer_height,
                stretch_height,
            });
        }

        // CSS Grid §12.2: align-content distributes the block-axis free space
        // after track sizing, just as justify-content does on the inline axis.
        // An auto-height grid has no definite remaining space to distribute.
        // Normal/stretch's auto-track growth is a distinct sizing operation;
        // do not stretch fixed, min-content or fractional tracks here.
        let align = match container_style.and_then(|style| style.typed("align-content")) {
            Some(TypedPropertyValue::AlignContent(value)) => match value {
                AlignContent::End | AlignContent::FlexEnd => JustifyContent::End,
                AlignContent::Center => JustifyContent::Center,
                AlignContent::SpaceBetween => JustifyContent::SpaceBetween,
                AlignContent::SpaceAround => JustifyContent::SpaceAround,
                AlignContent::SpaceEvenly => JustifyContent::SpaceEvenly,
                AlignContent::Normal => JustifyContent::Normal,
                AlignContent::Stretch => JustifyContent::Stretch,
                AlignContent::Start | AlignContent::FlexStart => JustifyContent::Start,
            },
            _ => JustifyContent::Normal,
        };
        let row_axis = size_axis(
            &rows,
            specified_height,
            row_gap,
            &row_contributions,
            matches!(align, JustifyContent::Normal | JustifyContent::Stretch),
        );
        // CSS Align §8.3: resolve cyclic percentage gutters against zero
        // during intrinsic sizing, and against the used content-box height
        // during layout. Fixed tracks do not depend on gutters; auto tracks
        // also have gap-independent contributions when no item spans rows.
        // Shared multi-row contributions and cyclic percentage/flex tracks
        // require a separate re-measurement algorithm.
        let intrinsic_extent = row_axis.extent();
        let fixed_rows = rows
            .iter()
            .all(|r| matches!(r, TrackSizing::Fixed(_) | TrackSizing::Collapsed));
        let independent_auto_rows = items.iter().all(|item| item.row_span == 1)
            && rows.iter().all(|r| {
                matches!(
                    r,
                    TrackSizing::Fixed(_)
                        | TrackSizing::Collapsed
                        | TrackSizing::Auto { .. }
                        | TrackSizing::AutoFixedMinimum { .. }
                        | TrackSizing::Content { .. }
                )
            });
        let cyclic_gap = specified_height.is_none()
            && (fixed_rows || independent_auto_rows)
            && matches!(
                container_style.and_then(|style| style.typed("row-gap")),
                Some(TypedPropertyValue::Gap(Gap::LengthPercentage(value))) if length_depends_on_percentage(value)
            );
        let (row_axis, row_gap, alignment_height) = if cyclic_gap {
            let intrinsic = self
                .contained_intrinsic_size(container_style, container_source, false)
                .unwrap_or(intrinsic_extent);
            let used = self.apply_min_max_height(
                container_style,
                intrinsic,
                intrinsic,
                block_constraints.outer_basis,
                block_constraints.outer_basis_definite,
                container_source,
                block_constraints.non_content,
                block_constraints.box_sizing,
            );
            let gap = self.resolve_gap(container_style, "row-gap", used, container_source);
            // The intrinsic extent still determines the container's auto
            // height. Re-size the tracks against its used height so a
            // min-height can stretch auto rows; a max-height may instead
            // leave them overflowing. Never increase the intrinsic extent.
            (
                size_axis(
                    &rows,
                    Some(used),
                    gap,
                    &row_contributions,
                    matches!(align, JustifyContent::Normal | JustifyContent::Stretch),
                ),
                gap,
                Some(used),
            )
        } else {
            (row_axis, row_gap, specified_height)
        };
        let free_block =
            alignment_height.map_or(0.0, |height| (height - row_axis.extent()).max(0.0));
        let (align_offset, extra_row_gap) =
            grid_content_offsets(align, free_block, row_axis.active_count());
        let mut fragments = Vec::with_capacity(items.len());
        for item in items {
            let row_height = (item.row..item.row.saturating_add(item.row_span))
                .map(|row| row_axis.size(row))
                .sum::<f32>()
                + (row_gap + extra_row_gap) * count_as_f32(item.row_span.saturating_sub(1));
            let track_x = column_origin(item.column, item.column_span);
            let row_y = containing.origin.y
                + align_offset
                + row_axis.offset(item.row)
                + extra_row_gap * count_as_f32(row_axis.active_ordinal(item.row));
            let track_width = column_width(item.column, item.column_span);
            let basis_changed = item
                .tentative_height
                .is_none_or(|height| (height - row_height).abs() > 0.01);
            let is_block = matches!(
                self.formatting.get(item.node).map(|node| &node.kind),
                Some(FormattingNodeKind::BlockContainer { .. })
            );
            let changed_stretch = item.stretch_height
                && basis_changed
                && (item.natural_outer_height - row_height).abs() > 0.01;
            let needs_definite_descendants = !changed_stretch
                && item.stretch_height
                && basis_changed
                && self.grid_height_sensitive_subtree(item.node);
            let own_percent = basis_changed && self.grid_height_uses_percentage(item.node);
            let mut laid_out_at_row = false;
            let fragment = if changed_stretch || needs_definite_descendants || own_percent {
                let fragment_start = self.fragments.len();
                let sticky_start = self.sticky_boxes.len();
                let clipping_start = self.clipping_boxes.len();
                let area = PhysicalRect::new(track_x, row_y, track_width, row_height);
                let result = match self.formatting.get(item.node).map(|node| &node.kind) {
                    Some(FormattingNodeKind::BlockContainer { .. }) => self
                        .layout_block_with_containing_height(
                            item.node,
                            area,
                            container_rtl,
                            positioning_containing,
                            positioning_containing_rtl,
                            row_y,
                            depth,
                            item.forced_content_width,
                            true,
                            false,
                            item.stretch_height
                                .then_some(FlexHeight::StretchMarginBox(row_height)),
                            None,
                            item.trim,
                        ),
                    _ => self.layout_anonymous_block(
                        item.node,
                        area,
                        container_rtl,
                        positioning_containing,
                        positioning_containing_rtl,
                        row_y,
                        depth,
                        Some(row_height),
                    ),
                };
                if let Some(result) = result {
                    self.replace_grid_item_fragments(
                        item.fragment,
                        result.fragment,
                        item.sticky_range,
                        item.clipping_range,
                        sticky_start,
                        clipping_start,
                    );
                    laid_out_at_row = true;
                    item.fragment
                } else {
                    self.remove_fragment_subtree(FragmentId::from_index(fragment_start));
                    self.sticky_boxes.truncate(sticky_start);
                    self.clipping_boxes.truncate(clipping_start);
                    self.inline_bidi
                        .retain(|id, _| (id.as_u32() as usize) < fragment_start);
                    item.fragment
                }
            } else {
                // No second layout when the used height did not change and
                // no descendant depends on a newly definite block size.
                item.fragment
            };
            // Anonymous grid line wrappers do not run the block solver;
            // their inline contents already used the correct available area.
            if item.stretch_height && !is_block {
                self.resize_fragment_outer_height(fragment, row_height);
            }
            let outer = self
                .fragment_outer_rect(fragment)
                .unwrap_or(PhysicalRect::new(
                    track_x,
                    row_y,
                    track_width,
                    item.natural_outer_height,
                ));
            let free = (row_height - outer.size.height).max(0.0);
            let offset = match (item.auto_block_start, item.auto_block_end) {
                (true, true) => free / 2.0,
                (true, false) => free,
                (false, true) => 0.0,
                _ => match item.align {
                    AlignItems::End | AlignItems::FlexEnd => free,
                    AlignItems::Center => free / 2.0,
                    _ => 0.0,
                },
            };
            // Both passes use the resolved track x; translate only the row
            // origin/alignment delta, preserving authored relative offsets.
            let inline_offset = self.align_grid_item_inline(
                fragment,
                item.node,
                item.inline_align,
                track_width,
                item.trim,
                container_rtl,
            );
            self.translate_fragment_subtree_for_margin(
                fragment,
                inline_offset,
                offset
                    + if laid_out_at_row {
                        0.0
                    } else {
                        row_y - containing.origin.y
                    },
            );
            fragments.push(fragment);
        }
        (fragments, intrinsic_extent)
    }

    fn grid_item_inline_align(
        &self,
        node: FormattingNodeId,
        inherited: InlineSelfAlignment,
    ) -> InlineSelfAlignment {
        if self
            .formatting
            .get(node)
            .is_some_and(|node| node.source.is_none())
        {
            return inherited;
        }
        match self
            .grid_item_style(node)
            .and_then(|s| s.typed("justify-self"))
        {
            Some(TypedPropertyValue::JustifySelf(align)) if *align != InlineSelfAlignment::Auto => {
                *align
            }
            _ => inherited,
        }
    }

    fn grid_auto_inline_margins(
        style: Option<&ComputedStyle>,
        trim: MarginTrim,
        rtl: bool,
    ) -> (bool, bool) {
        let (left, right) = if rtl {
            (MarginTrim::INLINE_END, MarginTrim::INLINE_START)
        } else {
            (MarginTrim::INLINE_START, MarginTrim::INLINE_END)
        };
        (
            !trim.contains(left) && Self::margin_is_auto(style, "margin-left"),
            !trim.contains(right) && Self::margin_is_auto(style, "margin-right"),
        )
    }

    /// Grid self-alignment uses the margin box, not the content box.
    /// Correct the block solver's direction/auto margin placement without
    /// overwriting relative positioning or moving viewport-fixed descendants.
    fn align_grid_item_inline(
        &mut self,
        id: FragmentId,
        node: FormattingNodeId,
        align: InlineSelfAlignment,
        width: f32,
        trim: MarginTrim,
        rtl: bool,
    ) -> f32 {
        let style = self.grid_item_style(node);
        let source = self.formatting.get(node).and_then(|n| n.source);
        let (auto_left, auto_right) = Self::grid_auto_inline_margins(style, trim, rtl);
        if matches!(
            align,
            InlineSelfAlignment::Normal | InlineSelfAlignment::Stretch
        ) && !auto_left
            && !auto_right
        {
            return 0.;
        }
        let (lt, rt) = if rtl {
            (MarginTrim::INLINE_END, MarginTrim::INLINE_START)
        } else {
            (MarginTrim::INLINE_START, MarginTrim::INLINE_END)
        };
        let left = if trim.contains(lt) || auto_left {
            0.
        } else {
            self.resolve_edge(style, "margin-left", width, source)
        };
        let right = if trim.contains(rt) || auto_right {
            0.
        } else {
            self.resolve_edge(style, "margin-right", width, source)
        };
        let Some(f) = self.fragments.get_mut(id.as_u32() as usize) else {
            return 0.;
        };
        let FragmentKind::Box(geometry) = &mut f.kind else {
            return 0.;
        };
        let old_left = geometry.margin.left;
        let free = width - geometry.border_rect().size.width - left - right;
        let mut actual_left = left;
        let mut actual_right = right;
        let offset = if (auto_left || auto_right) && free > 0. {
            let share = if auto_left && auto_right {
                free / 2.
            } else {
                free
            };
            if auto_left {
                actual_left += share;
            }
            if auto_right {
                actual_right += share;
            }
            0.
        } else if auto_left || auto_right {
            if rtl { free } else { 0. }
        } else {
            grid_inline_alignment_offset(align, style, rtl, free)
        };
        geometry.margin.left = actual_left;
        geometry.margin.right = actual_right;
        actual_left - old_left + offset
    }

    pub(super) fn grid_item_block_align(
        &self,
        node: FormattingNodeId,
        inherited: AlignItems,
    ) -> AlignItems {
        match self
            .grid_item_style(node)
            .and_then(|s| s.typed("align-self"))
        {
            Some(TypedPropertyValue::AlignSelf(AlignSelf::Normal)) => AlignItems::Normal,
            Some(TypedPropertyValue::AlignSelf(AlignSelf::Stretch)) => AlignItems::Stretch,
            Some(TypedPropertyValue::AlignSelf(
                AlignSelf::Start | AlignSelf::FlexStart | AlignSelf::SelfStart,
            )) => AlignItems::Start,
            Some(TypedPropertyValue::AlignSelf(
                AlignSelf::End | AlignSelf::FlexEnd | AlignSelf::SelfEnd,
            )) => AlignItems::End,
            Some(TypedPropertyValue::AlignSelf(AlignSelf::Center)) => AlignItems::Center,
            _ => inherited,
        }
    }

    fn grid_height_uses_percentage(&self, node: FormattingNodeId) -> bool {
        let Some(style) = self.grid_item_style(node) else {
            return false;
        };
        [
            "height",
            "min-height",
            "max-height",
            "flex-basis",
            "row-gap",
            "top",
            "bottom",
        ]
        .iter()
        .any(|property| match style.typed(property) {
            Some(
                TypedPropertyValue::Size(Size::LengthPercentage(value))
                | TypedPropertyValue::MaxSize(MaxSize::Size(Size::LengthPercentage(value)))
                | TypedPropertyValue::FlexBasis(FlexBasis::LengthPercentage(value))
                | TypedPropertyValue::Gap(Gap::LengthPercentage(value))
                | TypedPropertyValue::Inset(AutoLengthPercentage::LengthPercentage(value)),
            ) => length_depends_on_percentage(value),
            _ => false,
        }) || ["grid-template-rows", "grid-auto-rows"]
            .iter()
            .any(|property| {
                let breadth = |breadth: &GridTrackBreadth| {
                    matches!(breadth,
                GridTrackBreadth::LengthPercentage(value) if length_depends_on_percentage(value))
                };
                let track = |track: &GridTrack| match track {
                    GridTrack::Breadth(value) => breadth(value),
                    GridTrack::MinMax { minimum, maximum } => {
                        length_depends_on_percentage(minimum) || breadth(maximum)
                    }
                };
                match style.typed(property) {
                    Some(TypedPropertyValue::GridTemplate(
                        GridTemplate::Tracks(tracks) | GridTemplate::AutoRepeat { tracks, .. },
                    )) => tracks.iter().any(track),
                    Some(TypedPropertyValue::GridAutoTracks(tracks)) => tracks.0.iter().any(track),
                    _ => false,
                }
            })
    }

    /// The equal-height case usually needs no second layout. A percentage in
    /// the item's formatting subtree is an exception: stretch makes its
    /// containing height definite even if the numerical height stayed equal.
    fn grid_height_sensitive_subtree(&self, node: FormattingNodeId) -> bool {
        let mut stack = vec![node];
        while let Some(current) = stack.pop() {
            if self.grid_height_uses_percentage(current) {
                return true;
            }
            if let Some(node) = self.formatting.get(current) {
                stack.extend(node.children.iter().copied());
            }
        }
        false
    }

    /// Reuse the measuring pass's logical fragment identities where the
    /// same formatting node appears in the final pass. Abandoned edges
    /// cannot form a second paint tree or override sticky parent links.
    fn replace_grid_item_fragments(
        &mut self,
        previous: FragmentId,
        replacement: FragmentId,
        sticky_range: std::ops::Range<usize>,
        clipping_range: std::ops::Range<usize>,
        sticky_start: usize,
        clipping_start: usize,
    ) {
        let old = self.fragment_subtree_ids(previous);
        let new = self.fragment_subtree_ids(replacement);
        let mut slots: HashMap<_, VecDeque<_>> = HashMap::new();
        for id in &old {
            let fragment = &mut self.fragments[id.as_u32() as usize];
            let key = (
                fragment.formatting_node,
                matches!(fragment.kind, FragmentKind::Text(_)),
            );
            slots.entry(key).or_default().push_back(*id);
            fragment.children.clear();
            self.inline_bidi.remove(id);
        }
        let mut remap = HashMap::new();
        for id in &new {
            let fragment = &self.fragments[id.as_u32() as usize];
            let key = (
                fragment.formatting_node,
                matches!(fragment.kind, FragmentKind::Text(_)),
            );
            if let Some(target) = slots.get_mut(&key).and_then(VecDeque::pop_front) {
                remap.insert(*id, target);
                let a = id.as_u32() as usize;
                let b = target.as_u32() as usize;
                self.fragments.swap(a, b);
                self.fragments[a].id = *id;
                self.fragments[b].id = target;
                if let Some(placement) = self.inline_bidi.remove(id) {
                    self.inline_bidi.insert(target, placement);
                }
            }
        }
        debug_assert_eq!(remap.get(&replacement), Some(&previous));
        self.remap_fixed_fragment_metadata(&old, &remap);
        for id in new {
            let target = remap.get(&id).copied().unwrap_or(id);
            for child in &mut self.fragments[target.as_u32() as usize].children {
                if let Some(new_id) = remap.get(child) {
                    *child = *new_id;
                }
            }
        }
        // Keep recording ranges stable for other measuring-pass items. An
        // invalid id is never reachable and sticky resolution skips it.
        let abandoned = FragmentId::from_index(u32::MAX as usize);
        self.sticky_boxes[sticky_range].fill(abandoned);
        for record in &mut self.clipping_boxes[clipping_range] {
            record.0 = abandoned;
        }
        for id in &mut self.sticky_boxes[sticky_start..] {
            if let Some(new_id) = remap.get(id) {
                *id = *new_id;
            }
        }
        for (id, _) in &mut self.clipping_boxes[clipping_start..] {
            if let Some(new_id) = remap.get(id) {
                *id = *new_id;
            }
        }
    }

    pub(super) fn expand_grid_template(
        &mut self,
        template: &GridTemplate,
        available: Option<f32>,
        gap: f32,
        property: &str,
        source: Option<NodeId>,
    ) -> Result<Vec<TrackSizing>, ()> {
        let resolved = match template {
            GridTemplate::None => return Ok(Vec::new()),
            GridTemplate::Tracks(tracks) => tracks
                .iter()
                .map(|track| self.resolve_grid_track(track, available, property, source))
                .collect(),
            GridTemplate::AutoRepeat { tracks, .. } => {
                let pattern = tracks
                    .iter()
                    .map(|track| self.resolve_grid_track(track, available, property, source))
                    .collect::<Vec<_>>();
                match expand_auto_repeat(
                    &pattern,
                    available.unwrap_or(0.0),
                    gap,
                    self.options.limits.max_grid_tracks,
                ) {
                    Ok(tracks) => tracks,
                    Err(GridLimitError::TrackLimit) => {
                        self.report_grid_track_limit(source);
                        return Err(());
                    }
                }
            }
        };
        if resolved.len() > self.options.limits.max_grid_tracks {
            self.report_grid_track_limit(source);
            Err(())
        } else {
            Ok(resolved)
        }
    }

    pub(super) fn resolve_grid_track(
        &mut self,
        track: &GridTrack,
        available: Option<f32>,
        property: &str,
        source: Option<NodeId>,
    ) -> TrackSizing {
        match track {
            GridTrack::Breadth(GridTrackBreadth::Fraction(factor)) => TrackSizing::Flexible {
                minimum: 0.0,
                factor: *factor,
            },
            GridTrack::Breadth(GridTrackBreadth::Auto) => TrackSizing::Auto { minimum: 0.0 },
            GridTrack::Breadth(GridTrackBreadth::MinContent | GridTrackBreadth::MaxContent) => {
                TrackSizing::Content {
                    minimum: 0.0,
                    min_content: matches!(track, GridTrack::Breadth(GridTrackBreadth::MinContent)),
                    fixed_minimum: false,
                }
            }
            GridTrack::Breadth(GridTrackBreadth::LengthPercentage(value)) => self
                .resolve_grid_length(value, available, property, source)
                .map_or(TrackSizing::Intrinsic { minimum: 0.0 }, TrackSizing::Fixed),
            GridTrack::MinMax { minimum, maximum } => {
                let resolved_minimum =
                    self.resolve_grid_length(minimum, available, property, source);
                let minimum = resolved_minimum.unwrap_or(0.0);
                match maximum {
                    GridTrackBreadth::Fraction(factor) => TrackSizing::Flexible {
                        minimum,
                        factor: *factor,
                    },
                    GridTrackBreadth::Auto => {
                        if resolved_minimum.is_some() {
                            TrackSizing::AutoFixedMinimum { minimum }
                        } else {
                            TrackSizing::Auto { minimum }
                        }
                    }
                    GridTrackBreadth::MinContent | GridTrackBreadth::MaxContent => {
                        TrackSizing::Content {
                            minimum,
                            min_content: matches!(maximum, GridTrackBreadth::MinContent),
                            fixed_minimum: resolved_minimum.is_some(),
                        }
                    }
                    GridTrackBreadth::LengthPercentage(maximum) => self
                        .resolve_grid_length(maximum, available, property, source)
                        .map_or(TrackSizing::Intrinsic { minimum }, |maximum| {
                            TrackSizing::Fixed(maximum.max(minimum))
                        }),
                }
            }
        }
    }

    pub(super) fn resolve_grid_length(
        &mut self,
        value: &LengthPercentage,
        available: Option<f32>,
        property: &str,
        source: Option<NodeId>,
    ) -> Option<f32> {
        if available.is_none() && length_depends_on_percentage(value) {
            None
        } else {
            Some(
                self.resolve_length(value, available.unwrap_or(0.0), source, property)
                    .max(0.0),
            )
        }
    }

    pub(super) fn grid_item_axis_is_auto(&self, node: FormattingNodeId, property: &str) -> bool {
        let style = self.grid_item_style(node);
        matches!(
            style.and_then(|style| style.typed(property)),
            Some(TypedPropertyValue::Size(Size::Auto)) | None
        )
    }

    /// The computed style of a grid item. The returned reference borrows the
    /// document's style map, not `self`, so callers may measure or lay out the
    /// item while holding it.
    pub(super) fn grid_item_style(&self, node: FormattingNodeId) -> Option<&'a ComputedStyle> {
        self.formatting
            .get(node)
            .and_then(|node| node.style_source)
            .and_then(|source| self.styles.get(&source))
    }

    fn grid_inline_margins(
        &mut self,
        style: Option<&ComputedStyle>,
        basis: f32,
        source: Option<NodeId>,
        trim: MarginTrim,
        rtl: bool,
    ) -> f32 {
        let (start, end) = if rtl {
            ("margin-right", "margin-left")
        } else {
            ("margin-left", "margin-right")
        };
        [
            (MarginTrim::INLINE_START, start),
            (MarginTrim::INLINE_END, end),
        ]
        .into_iter()
        .filter(|(edge, _)| !trim.contains(*edge))
        .map(|(_, name)| self.resolve_edge(style, name, basis, source))
        .sum()
    }

    fn grid_content_track_contribution(
        &mut self,
        node: FormattingNodeId,
        minimum: bool,
        trim: MarginTrim,
        rtl: bool,
    ) -> f32 {
        let width = self.block_intrinsic_width(&[node], minimum, 0);
        if trim == MarginTrim::default() {
            return width;
        }
        let source = self.formatting.get(node).and_then(|entry| entry.source);
        let style = self.grid_item_style(node);
        let trimmed = self.grid_inline_margins(style, 0.0, source, MarginTrim::default(), rtl)
            - self.grid_inline_margins(style, 0.0, source, trim, rtl);
        (width - trimmed).max(0.0)
    }

    /// Track preferred and minimum outer contributions. Keep the existing
    /// preferred sizing for auto minima and intrinsic keywords. A length
    /// minimum on an auto-sized item, notably min-width:0, explicitly allows
    /// an auto track to be narrower than its unbreakable max-content.
    fn grid_item_outer_width_contributions(
        &mut self,
        node: FormattingNodeId,
        available: f32,
        trim: MarginTrim,
        rtl: bool,
    ) -> (f32, f32) {
        use render_css::properties::BoxSizing;
        let source = self.formatting.get(node).and_then(|node| node.source);
        let style = self.grid_item_style(node);
        let content = self.max_content_width(node);
        let margin = self.grid_inline_margins(style, available, source, trim, rtl);
        let padding = self.resolve_edge(style, "padding-left", available, source)
            + self.resolve_edge(style, "padding-right", available, source);
        let border = self.resolve_border(style, "border-left-width", available, source)
            + self.resolve_border(style, "border-right-width", available, source);
        let width_is_auto = self.grid_item_axis_is_auto(node, "width");
        let sizing = match style.and_then(|style| style.typed("box-sizing")) {
            Some(TypedPropertyValue::BoxSizing(value)) => *value,
            _ => BoxSizing::ContentBox,
        };
        let extras = margin
            + if width_is_auto || sizing != BoxSizing::BorderBox {
                padding + border
            } else {
                0.0
            };
        if width_is_auto
            && let Some(TypedPropertyValue::Size(Size::LengthPercentage(minimum))) =
                style.and_then(|style| style.typed("min-width"))
            && !length_depends_on_percentage(minimum)
        {
            let non_content = padding + border;
            let minimum = self
                .resolve_length(minimum, 0.0, source, "min-width")
                .max(0.0);
            let minimum_content = if sizing == BoxSizing::BorderBox {
                (minimum - non_content).max(0.0)
            } else {
                minimum
            };
            let preferred = self.apply_min_max_width(
                style,
                content,
                None,
                source,
                non_content,
                sizing,
                Some(node),
            );
            return (
                (preferred + extras).max(0.0),
                (minimum_content + extras).max(0.0),
            );
        }
        let preferred = (content + extras).max(0.0);
        (preferred, preferred)
    }

    /// CSS Grid §8.5 auto-placement. Items with a definite placement are fixed
    /// first, then items locked to one axis fill the other, then the remaining
    /// items walk a sparse cursor (or restart at the grid origin for `dense`).
    /// The returned position is the zero-based (row, column) of each item's
    /// start cell.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn auto_place_grid_items(
        &mut self,
        specs: &[GridItemSpec],
        columns: &mut Vec<TrackSizing>,
        template_column_count: usize,
        auto_columns: &[TrackSizing],
        row_count: usize,
        flow: GridAutoFlow,
        container_source: Option<NodeId>,
    ) -> Option<Vec<Option<(usize, usize)>>> {
        let max_tracks = self.options.limits.max_grid_tracks;
        let mut occupied = HashSet::new();
        let mut placements = vec![None; specs.len()];

        // 1. Definite row and column.
        for (index, spec) in specs.iter().enumerate() {
            if let (Some(row), Some(column)) = (spec.explicit_row, spec.explicit_column) {
                placements[index] = Some((row, column));
                occupy_grid_area(row, column, spec.row_span, spec.column_span, &mut occupied);
            }
        }

        // 2. Definite row, automatic column: the first free column in that row.
        for (index, spec) in specs.iter().enumerate() {
            let Some(row) = spec.explicit_row else {
                continue;
            };
            if spec.explicit_column.is_some() {
                continue;
            }
            let mut column = 0usize;
            loop {
                if column.saturating_add(spec.column_span) > max_tracks {
                    self.report_grid_track_limit(container_source);
                    return None;
                }
                grow_grid_tracks(
                    columns,
                    column.saturating_add(spec.column_span),
                    template_column_count,
                    auto_columns,
                );
                if grid_area_is_free(row, column, spec.row_span, spec.column_span, &occupied) {
                    break;
                }
                column = column.saturating_add(1);
            }
            placements[index] = Some((row, column));
            occupy_grid_area(row, column, spec.row_span, spec.column_span, &mut occupied);
        }

        // 3. Definite column, automatic row: the first free row in that column.
        for (index, spec) in specs.iter().enumerate() {
            let Some(column) = spec.explicit_column else {
                continue;
            };
            if spec.explicit_row.is_some() {
                continue;
            }
            let mut row = 0usize;
            loop {
                if row.saturating_add(spec.row_span) > max_tracks {
                    self.report_grid_track_limit(container_source);
                    return None;
                }
                if grid_area_is_free(row, column, spec.row_span, spec.column_span, &occupied) {
                    break;
                }
                row = row.saturating_add(1);
            }
            placements[index] = Some((row, column));
            occupy_grid_area(row, column, spec.row_span, spec.column_span, &mut occupied);
        }

        let automatic = specs.iter().enumerate().filter_map(|(index, spec)| {
            (spec.explicit_row.is_none() && spec.explicit_column.is_none()).then_some(index)
        });

        if flow.is_column() {
            // In column flow the explicit rows define one column's height. An
            // item spanning more rows than the template gets a taller flow
            // cell, matching the implicit-row growth the row axis would do.
            let flow_rows = row_count
                .max(
                    automatic
                        .clone()
                        .map(|index| specs[index].row_span)
                        .max()
                        .unwrap_or(1),
                )
                .max(1);
            let mut cursor = 0usize;
            for index in automatic {
                let spec = specs[index];
                let mut scan = if flow.is_dense() { 0 } else { cursor };
                loop {
                    let row = scan % flow_rows;
                    let column = scan / flow_rows;
                    if column.saturating_add(spec.column_span) > max_tracks {
                        self.report_grid_track_limit(container_source);
                        return None;
                    }
                    grow_grid_tracks(
                        columns,
                        column.saturating_add(spec.column_span),
                        template_column_count,
                        auto_columns,
                    );
                    if row.saturating_add(spec.row_span) <= flow_rows
                        && grid_area_is_free(
                            row,
                            column,
                            spec.row_span,
                            spec.column_span,
                            &occupied,
                        )
                    {
                        break;
                    }
                    scan = scan.saturating_add(1);
                    if scan > flow_rows.saturating_mul(max_tracks) {
                        self.report_grid_track_limit(container_source);
                        return None;
                    }
                }
                let row = scan % flow_rows;
                let column = scan / flow_rows;
                placements[index] = Some((row, column));
                occupy_grid_area(row, column, spec.row_span, spec.column_span, &mut occupied);
                if !flow.is_dense() {
                    cursor = scan.saturating_add(spec.row_span);
                }
            }
        } else {
            let column_count = columns.len().max(1);
            let mut cursor = 0usize;
            for index in automatic {
                let spec = specs[index];
                let mut scan = if flow.is_dense() { 0 } else { cursor };
                loop {
                    let (row, column) = automatic_position(scan, column_count);
                    if row.saturating_add(spec.row_span) > max_tracks {
                        self.report_grid_track_limit(container_source);
                        return None;
                    }
                    if column.saturating_add(spec.column_span) <= column_count
                        && grid_area_is_free(
                            row,
                            column,
                            spec.row_span,
                            spec.column_span,
                            &occupied,
                        )
                    {
                        break;
                    }
                    scan = scan.saturating_add(1);
                    if scan > max_tracks.saturating_mul(column_count) {
                        self.report_grid_track_limit(container_source);
                        return None;
                    }
                }
                let row = scan / column_count;
                let column = scan % column_count;
                placements[index] = Some((row, column));
                occupy_grid_area(row, column, spec.row_span, spec.column_span, &mut occupied);
                if !flow.is_dense() {
                    cursor = scan.saturating_add(spec.column_span);
                }
            }
        }

        Some(placements)
    }

    pub(super) fn report_grid_track_limit(&mut self, source: Option<NodeId>) {
        self.diagnostics.push(LayoutDiagnostic {
            node: source,
            code: LayoutDiagnosticCode::GridTrackLimit,
            message: "grid track limit exceeded".to_owned(),
        });
    }
}

/// Resolve the item's physical inline-alignment offset within a horizontal
/// grid area. CSS Align §4.2 mandates safe self-start/end when baseline
/// alignment falls back. Full shared orthogonal-text baselines still
/// require vertical writing metrics.
fn grid_inline_alignment_offset(
    align: InlineSelfAlignment,
    style: Option<&ComputedStyle>,
    rtl: bool,
    free: f32,
) -> f32 {
    use InlineAlignmentPosition::{Center, End, FlexEnd, Left, Right, SelfEnd, SelfStart, Start};
    // For an orthogonal subject its horizontal start is the block-start
    // side, not the direction in which characters are read.
    let inline_rtl = match style
        .and_then(|s| s.get("writing-mode"))
        .map(render_css::computed::ComputedValue::css_text)
    {
        Some("vertical-rl" | "sideways-rl") => true,
        Some("vertical-lr" | "sideways-lr") => false,
        _ => style.is_some_and(|s| s.get("direction").is_some_and(|v| v.css_text() == "rtl")),
    };
    let (position, safe) = match align {
        InlineSelfAlignment::Baseline => (SelfStart, true),
        InlineSelfAlignment::LastBaseline => (SelfEnd, true),
        InlineSelfAlignment::Position(pos, safe) => (pos, safe == Some(true)),
        _ => (Start, false),
    };
    if safe && free < 0. {
        return if rtl { free } else { 0. };
    }
    match position {
        Center => free / 2.,
        Right => free,
        Left => 0.,
        End | FlexEnd => {
            if rtl {
                0.
            } else {
                free
            }
        }
        SelfEnd => {
            if inline_rtl {
                0.
            } else {
                free
            }
        }
        SelfStart => {
            if inline_rtl {
                free
            } else {
                0.
            }
        }
        _ => {
            if rtl {
                free
            } else {
                0.
            }
        }
    }
}

/// Append implicit tracks until an axis has `target` tracks. Each new track
/// cycles through the authored auto-track list; an absent list means the initial `auto`,
/// which is an intrinsic track with no fixed minimum.
fn grow_grid_tracks(
    columns: &mut Vec<TrackSizing>,
    target: usize,
    template_column_count: usize,
    auto_columns: &[TrackSizing],
) {
    while columns.len() < target {
        let implicit_index = columns.len().saturating_sub(template_column_count);
        let track = if auto_columns.is_empty() {
            TrackSizing::Auto { minimum: 0.0 }
        } else {
            auto_columns[implicit_index % auto_columns.len()]
        };
        columns.push(track);
    }
}

fn grid_area_is_free(
    row: usize,
    column: usize,
    row_span: usize,
    column_span: usize,
    occupied: &HashSet<(usize, usize)>,
) -> bool {
    (row..row.saturating_add(row_span)).all(|row| {
        (column..column.saturating_add(column_span))
            .all(|column| !occupied.contains(&(row, column)))
    })
}

fn occupy_grid_area(
    row: usize,
    column: usize,
    row_span: usize,
    column_span: usize,
    occupied: &mut HashSet<(usize, usize)>,
) {
    for row in row..row.saturating_add(row_span) {
        for column in column..column.saturating_add(column_span) {
            occupied.insert((row, column));
        }
    }
}

/// CSS Grid §12.2 / CSS Box Alignment §5: distribute definite free space
/// around the grid tracks. Returns the offset from the axis-start edge and
/// any extra gap between tracks.
fn grid_content_offsets(justify: JustifyContent, free: f32, count: usize) -> (f32, f32) {
    let slots = count_as_f32(count.saturating_sub(1));
    match justify {
        JustifyContent::End | JustifyContent::FlexEnd => (free, 0.0),
        JustifyContent::Center => (free / 2.0, 0.0),
        JustifyContent::SpaceBetween if count > 1 && free > 0.0 => (0.0, free / slots),
        JustifyContent::SpaceAround if count > 0 && free > 0.0 => {
            let distributed = free / count_as_f32(count);
            (distributed / 2.0, distributed)
        }
        JustifyContent::SpaceEvenly if count > 0 && free > 0.0 => {
            let distributed = free / count_as_f32(count.saturating_add(1));
            (distributed, distributed)
        }
        // `normal` stretches auto tracks; the track sizer already gives
        // flexible tracks the remaining space, so it resolves to `start` here.
        JustifyContent::Normal
        | JustifyContent::Stretch
        | JustifyContent::FlexStart
        | JustifyContent::Start
        | JustifyContent::SpaceBetween
        | JustifyContent::SpaceAround
        | JustifyContent::SpaceEvenly => (0.0, 0.0),
    }
}

/// Resolve numbered grid lines to zero-based boundaries. `-1` is the line
/// after the final explicit track; named lines need separate line metadata.
fn explicit_grid_line(
    style: Option<&ComputedStyle>,
    property: &str,
    track_count: usize,
) -> Option<usize> {
    let Some(TypedPropertyValue::GridLine(line)) = style.and_then(|style| style.typed(property))
    else {
        return None;
    };
    let index = match line {
        render_css::properties::GridLine::Line(value) if *value > 0 => {
            usize::try_from(*value - 1).ok()?
        }
        render_css::properties::GridLine::Line(value) if *value < 0 => {
            let offset = usize::try_from(value.unsigned_abs()).ok()?;
            track_count.checked_add(1)?.checked_sub(offset)?
        }
        _ => return None,
    };
    Some(index)
}

fn grid_axis_placement(
    style: Option<&ComputedStyle>,
    start_property: &str,
    end_property: &str,
    track_count: usize,
) -> (Option<usize>, usize) {
    let start = explicit_grid_line(style, start_property, track_count);
    let end = explicit_grid_line(style, end_property, track_count);
    let start_span = match style.and_then(|style| style.typed(start_property)) {
        Some(TypedPropertyValue::GridLine(GridLine::Span(value))) => usize::try_from(*value).ok(),
        _ => None,
    };
    let end_span = match style.and_then(|style| style.typed(end_property)) {
        Some(TypedPropertyValue::GridLine(GridLine::Span(value))) => usize::try_from(*value).ok(),
        _ => None,
    };
    match (start, end) {
        (Some(start), Some(end)) if end > start => (Some(start), end - start),
        (Some(start), _) => (Some(start), end_span.unwrap_or(1).max(1)),
        (_, Some(end)) => {
            let span = start_span.unwrap_or(1).max(1);
            (Some(end.saturating_sub(span)), span)
        }
        _ => (None, start_span.or(end_span).unwrap_or(1).max(1)),
    }
}
