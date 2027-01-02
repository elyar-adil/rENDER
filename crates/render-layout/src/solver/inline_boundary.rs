//! Out-of-band boundaries for genuinely empty/collapsible non-replaced
//! inline boxes. These events are indexed by the real layout atom cursor;
//! they are deliberately not characters in UAX14, bidi, or text shaping.
use super::{FormattingNodeId, FragmentId, Solver};
use crate::fragment::InlineBoxSegment;
use crate::geometry::PhysicalRect;
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
pub(super) struct BoundaryCandidate {
    pub owner: FormattingNodeId,
    pub before_atom: usize,
}

#[derive(Clone, Copy)]
struct Marker {
    owner: FormattingNodeId,
    x: f32,
    after_pending_space: bool,
    ambiguous: bool,
}

#[derive(Clone, Copy)]
struct LineMetrics {
    top: f32,
    baseline: f32,
    ascent: f32,
    height: f32,
    visible: bool,
}

#[derive(Default)]
struct BoundaryLine {
    markers: Vec<Marker>,
    metrics: Option<LineMetrics>,
}

/// Sparse within one inline formatting context. With no empty/collapsible
/// owners, each operation is an early return or an empty map lookup.
#[derive(Default)]
pub(super) struct BoundaryTracker {
    candidates: Vec<BoundaryCandidate>,
    next: usize,
    lines: BTreeMap<usize, BoundaryLine>,
}

impl BoundaryTracker {
    pub fn new(mut candidates: Vec<BoundaryCandidate>, enabled: bool) -> Self {
        if !enabled || candidates.is_empty() {
            return Self::default();
        }
        candidates.sort_by_key(|candidate| candidate.before_atom);
        Self {
            candidates,
            next: 0,
            lines: BTreeMap::new(),
        }
    }

    /// An empty inline occupies the position *before* a following unit
    /// wraps. The pending space isn't materialized yet; keep its conditional
    /// advance separate until the actual line filler emits or discards it.
    pub fn place(&mut self, atom: usize, line: usize, x: f32, after_pending_space: bool) {
        while let Some(&candidate) = self.candidates.get(self.next) {
            if candidate.before_atom > atom {
                break;
            }
            self.next += 1;
            self.lines.entry(line).or_default().markers.push(Marker {
                owner: candidate.owner,
                x,
                after_pending_space,
                ambiguous: false,
            });
        }
    }

    /// Resolve the actual space advance. A discarded trailing or wrapped
    /// space has zero advance. Preserve the marker on its original line.
    pub fn resolve_pending(&mut self, line: usize, width: f32) {
        if let Some(line) = self.lines.get_mut(&line) {
            for marker in &mut line.markers {
                if marker.after_pending_space {
                    marker.x += width;
                    marker.after_pending_space = false;
                }
            }
        }
    }

    /// Adjacent collapsible units can have different inline owners. The
    /// engine currently retains only the last atom of a collapse sequence;
    /// don't manufacture a boundary between multiple discarded units.
    pub fn ambiguous_pending(&mut self, line: usize) {
        if let Some(line) = self.lines.get_mut(&line) {
            for marker in &mut line.markers {
                if marker.after_pending_space {
                    marker.ambiguous = true;
                }
            }
        }
    }

    pub fn line(&mut self, line: usize, top: f32, ascent: f32, height: f32, visible: bool) {
        if let Some(line) = self.lines.get_mut(&line) {
            line.metrics = Some(LineMetrics {
                top,
                baseline: top + ascent,
                ascent,
                height,
                visible,
            });
        }
    }

    pub fn shift_line(&mut self, line: usize, dx: f32) {
        if let Some(line) = self.lines.get_mut(&line) {
            for marker in &mut line.markers {
                marker.x += dx;
            }
        }
    }
}

/// Only CSS-collapsible whitespace for this restricted stage, not NBSP or
/// arbitrary Unicode whitespace. Preserved preformatted spaces are real runs.
pub(super) use crate::linebreak::collapsible_character;

pub(super) fn collapsible(text: &str) -> bool {
    text.chars().all(collapsible_character)
}

impl Solver<'_> {
    pub(super) fn store_inline_boundaries(
        &mut self,
        container: FragmentId,
        containing: PhysicalRect,
        boundaries: BoundaryTracker,
    ) {
        if boundaries.lines.is_empty() {
            return;
        }
        let mut segments = Vec::new();
        for line in boundaries.lines.into_values() {
            let Some(metrics) = line.metrics else {
                continue;
            };
            for marker in line.markers {
                if marker.ambiguous || marker.after_pending_space {
                    continue;
                }
                let Some(node) = self.formatting.get(marker.owner) else {
                    continue;
                };
                let Some(source) = node.source else { continue };
                let style_source = node.style_source;
                let (top, height) = if metrics.visible {
                    let style = self.inline_text_style(style_source).style;
                    let measure = self.text_measurer.measure("", style);
                    let (ascent, descent) = self
                        .text_measurer
                        .line_box_metrics(style.line_height, measure);
                    // A boundary with a larger strut would itself increase
                    // the line's height. That requires a real line item, not
                    // a post-layout geometry adjustment. Only expose a marker
                    // whose own strut fits the actual existing line.
                    if ascent > metrics.ascent || descent > metrics.height - metrics.ascent {
                        continue;
                    }
                    (
                        metrics.baseline - measure.ascent,
                        measure.ascent + measure.descent,
                    )
                } else {
                    // Invisible line boxes have a real zero-height cursor
                    // rectangle, not a missing element or a fabricated strut.
                    (metrics.top, 0.0)
                };
                segments.push(InlineBoxSegment {
                    source,
                    rect: PhysicalRect::new(
                        marker.x - containing.origin.x,
                        top - containing.origin.y,
                        0.0,
                        height,
                    ),
                });
            }
        }
        if !segments.is_empty() {
            self.inline_boundary_anchors.insert(container, segments);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        FormattingLimits, LayoutOptions, PhysicalSize, SimpleTextMeasurer, build_formatting_tree,
        layout_formatting_tree,
    };
    use render_css::cascade::{CascadeInput, CascadeOrigin};
    use render_css::computed::{ComputationLimits, PropertyRegistry, compute_document_styles};
    use render_css::selector::MatchContext;
    use render_css::stylesheet::parse_stylesheet;
    use render_html::parse_document;

    #[test]
    fn empty_and_collapsed_inline_boxes_use_actual_line_cursor_and_alignment() {
        let parsed = parse_document(
            "<!doctype html><div><span id=leading> </span><span id=reference>AB</span><span id=trailing> </span></div><div><span>AA</span><span id=middle> </span><span>BB</span></div><div style='width:32px'><span>AA</span> <span id=wrap></span><span id=next>BB</span></div><div style='text-align:center'><span>AA</span><span id=center></span><span>BB</span></div><div><span id=empty></span></div>",
        );
        let sheet = parse_stylesheet(
            "html,body,div{display:block;margin:0;padding:0;font-size:16px;line-height:24px}span{display:inline}",
        );
        let styles = compute_document_styles(
            &parsed.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&parsed.dom, &styles, &FormattingLimits::default());
        let output = layout_formatting_tree(
            &parsed.dom,
            &formatting,
            &styles,
            LayoutOptions {
                viewport: PhysicalSize {
                    width: 200.0,
                    height: 250.0,
                },
                ..LayoutOptions::default()
            },
            &SimpleTextMeasurer,
        );
        let segment = |id: &str| {
            let node = super::super::tests::find(&parsed.dom, id);
            let segments = output
                .fragments
                .reachable_fragments()
                .flat_map(|fragment| output.fragments.inline_boxes(fragment.id))
                .filter(|segment| segment.source == node)
                .collect::<Vec<_>>();
            assert_eq!(segments.len(), 1, "{id} must have exactly one real segment");
            segments[0].rect
        };
        let a = segment("#leading");
        let b = segment("#reference");
        let c = segment("#trailing");
        assert_eq!(a.origin, b.origin);
        assert_eq!(c.origin.x.to_bits(), b.right().to_bits());
        assert_eq!(c.origin.y.to_bits(), b.origin.y.to_bits());
        assert_eq!(a.size.width.to_bits(), 0.0_f32.to_bits());
        assert_eq!(c.size.width.to_bits(), 0.0_f32.to_bits());
        assert_eq!(a.size.height.to_bits(), b.size.height.to_bits());
        assert_eq!(c.size.height.to_bits(), b.size.height.to_bits());
        assert!(
            segment("#middle").size.width > 0.0,
            "surviving space owns actual run, not an extra marker"
        );
        let wrap = segment("#wrap");
        let next = segment("#next");
        assert!(
            wrap.origin.y < next.origin.y,
            "marker stays on previous line after collapsed pending space"
        );
        assert!(wrap.origin.x > next.origin.x);
        assert_eq!(segment("#center").origin.x.to_bits(), 100.0_f32.to_bits());
        let empty = segment("#empty");
        assert_eq!(empty.size.width.to_bits(), 0.0_f32.to_bits());
        assert_eq!(empty.size.height.to_bits(), 0.0_f32.to_bits());
    }
}
