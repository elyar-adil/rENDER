//! Geometry of actual non-replaced inline segments.
//!
//! The line solver already lays text runs in content order, wraps them and
//! assigns their final baselines/positions. Preserve the formatting ancestor
//! membership of these real runs so CSSOM can expose their owner boxes without
//! changing paint. Decoration boundaries, empty inline anchors, atomic
//! children, explicit line breaks and complex bidi need actual inline boundary
//! units in the line solver; they are intentionally not fabricated here.
use super::{FormattingNodeKind, FragmentId, FragmentKind, Solver};
use crate::fragment::{InlineBoxSegment, InlineBoxSegments};
use crate::geometry::PhysicalRect;
use render_css::computed::ComputedStyle;
use render_css::properties::{
    AutoLengthPercentage, BorderStyle, LengthPercentage, Position, TypedPropertyValue,
    VerticalAlign,
};
use std::collections::HashMap;
use unicode_bidi::{BidiClass, bidi_class};

fn zero(value: &LengthPercentage) -> bool {
    match value {
        LengthPercentage::Zero => true,
        LengthPercentage::Length(length) => length.value == 0.0,
        LengthPercentage::Percentage(value) => *value == 0.0,
        LengthPercentage::Calculation(_) => false,
    }
}

pub(super) fn plain_inline_style(style: &ComputedStyle) -> bool {
    // Until start/end boundary atoms exist, no nonzero decoration or margin
    // may be omitted from the computed inline box. Vertical margins do not
    // participate in inline physical geometry.
    if ![
        ("border-top-style", "padding-top"),
        ("border-right-style", "padding-right"),
        ("border-bottom-style", "padding-bottom"),
        ("border-left-style", "padding-left"),
    ]
    .iter()
    .all(|(border, padding)| {
        matches!(
            style.typed(border),
            None | Some(TypedPropertyValue::BorderStyle(
                BorderStyle::None | BorderStyle::Hidden
            ))
        ) && match style.typed(padding) {
            None => true,
            Some(TypedPropertyValue::Padding(value)) => zero(value),
            _ => false,
        }
    }) || !["margin-left", "margin-right"]
        .iter()
        .all(|margin| match style.typed(margin) {
            None | Some(TypedPropertyValue::Margin(AutoLengthPercentage::Auto)) => true,
            Some(TypedPropertyValue::Margin(AutoLengthPercentage::LengthPercentage(value))) => {
                zero(value)
            }
            _ => false,
        })
    {
        return false;
    }
    matches!(
        style.typed("position"),
        None | Some(TypedPropertyValue::Position(Position::Static))
    ) && matches!(
        style.typed("vertical-align"),
        None | Some(TypedPropertyValue::VerticalAlign(VerticalAlign::Baseline))
    ) && !super::resolve::is_rtl(Some(style))
        && style
            .get("writing-mode")
            .is_none_or(|value| value.css_text().trim() == "horizontal-tb")
}

fn plain_text(text: &str, collapses_breaks: bool) -> bool {
    if !text.is_empty() && super::inline_boundary::collapsible(text) {
        return true;
    }
    text.chars()
        .any(|character| !super::inline_boundary::collapsible_character(character))
        && !text.chars().any(|character| {
            // A collapsed source newline is not a paragraph break in the
            // line solver's final visual geometry. Preserved line breaks
            // and directional controls still require their boundary units.
            if collapses_breaks && matches!(character, '\r' | '\n') {
                return false;
            }
            matches!(
                bidi_class(character),
                BidiClass::AL
                    | BidiClass::AN
                    | BidiClass::R
                    | BidiClass::RLE
                    | BidiClass::RLI
                    | BidiClass::RLO
                    | BidiClass::LRE
                    | BidiClass::LRI
                    | BidiClass::LRO
                    | BidiClass::FSI
                    | BidiClass::PDI
                    | BidiClass::PDF
                    | BidiClass::B
            )
        })
}

pub(super) fn clips_or_reorders_line(style: &ComputedStyle) -> bool {
    super::resolve::is_rtl(Some(style))
        || style
            .get("writing-mode")
            .is_some_and(|value| value.css_text().trim() != "horizontal-tb")
        || style
            .get("text-overflow")
            .is_some_and(|value| value.css_text().trim() != "clip")
        || style
            .get("-webkit-line-clamp")
            .is_some_and(|value| value.css_text().trim() != "none")
}

impl Solver<'_> {
    #[allow(
        clippy::too_many_lines,
        reason = "Keep final owner membership and reachable run segment ordering in one auditable geometry pass"
    )]
    pub(super) fn finalized_inline_boxes(&mut self, root: FragmentId) -> InlineBoxSegments {
        if !self
            .formatting
            .iter()
            .any(|node| matches!(node.kind, FormattingNodeKind::Inline))
        {
            return InlineBoxSegments::default();
        }
        // Formatting parents, not DOM ancestors: display:contents is flattened,
        // split anonymous blocks and atomic boxes establish their own contexts.
        let count = self.formatting.iter().count();
        let mut parent = vec![None; count];
        let mut order = Vec::with_capacity(count);
        let mut stack = vec![self.formatting.root()];
        while let Some(id) = stack.pop() {
            let Some(node) = self.formatting.get(id) else {
                continue;
            };
            order.push(id);
            for &child in &node.children {
                parent[child.as_u32() as usize] = Some(id);
                stack.push(child);
            }
        }
        let mut eligible = vec![false; count];
        for id in order.into_iter().rev() {
            let Some(node) = self.formatting.get(id) else {
                continue;
            };
            eligible[id.as_u32() as usize] = match &node.kind {
                FormattingNodeKind::Text(text) => {
                    parent[id.as_u32() as usize]
                        .and_then(|id| self.formatting.get(id))
                        .is_some_and(|parent| matches!(parent.kind, FormattingNodeKind::Inline))
                        && plain_text(
                            text,
                            node.style_source
                                .and_then(|source| self.styles.get(&source))
                                .and_then(|style| style.get("white-space"))
                                .is_none_or(|value| {
                                    matches!(value.css_text().trim(), "normal" | "nowrap")
                                }),
                        )
                }
                FormattingNodeKind::Inline => {
                    node.source.is_some()
                        && !node.children.is_empty()
                        && node
                            .children
                            .iter()
                            .all(|child| eligible[child.as_u32() as usize])
                        && node
                            .style_source
                            .and_then(|source| self.styles.get(&source))
                            .is_some_and(plain_inline_style)
                }
                _ => false,
            };
        }
        // Inspect only reachable post-layout fragments. Tentative flex/grid
        // measurements leave abandoned allocations in the arena and may not
        // publish geometry. Text baselines have already received all line,
        // block and flex translations at this point.
        let mut boxes = InlineBoxSegments::default();
        let boundary_sources: std::collections::HashSet<_> = self
            .inline_boundary_anchors
            .values()
            .flatten()
            .map(|segment| segment.source)
            .collect();
        let mut emitted_boundary_sources = std::collections::HashSet::new();
        let mut metrics = HashMap::new();
        let mut visited = vec![false; self.fragments.len()];
        let mut stack = vec![root];
        let mut segment_count = 0;
        while let Some(anchor) = stack.pop() {
            let index = anchor.as_u32() as usize;
            if std::mem::replace(&mut visited[index], true) {
                continue;
            }
            let fragment = &self.fragments[index];
            stack.extend(fragment.children.iter().rev().copied());
            let FragmentKind::Text(text) = &fragment.kind else {
                continue;
            };
            if text.text.is_empty() || fragment.rect.size.width <= 0.0 {
                continue;
            }
            let formatting_node = fragment.formatting_node;
            let rect = fragment.rect;
            let baseline = text.baseline;
            let mut owners = Vec::new();
            let mut containing = parent[formatting_node.as_u32() as usize];
            while let Some(id) = containing {
                let Some(node) = self.formatting.get(id) else {
                    break;
                };
                if !matches!(node.kind, FormattingNodeKind::Inline) {
                    break;
                }
                if eligible[id.as_u32() as usize] {
                    owners.push(id);
                }
                containing = parent[id.as_u32() as usize];
            }
            if owners.is_empty() {
                continue;
            }
            // Current ellipsis/clamp and complex bidi units do not retain
            // their pre-clipping inline segment geometry. No partial result.
            if containing
                .and_then(|id| self.formatting.get(id))
                .and_then(|node| node.style_source)
                .and_then(|source| self.styles.get(&source))
                .is_some_and(clips_or_reorders_line)
            {
                continue;
            }
            for owner in owners {
                let Some(node) = self.formatting.get(owner) else {
                    continue;
                };
                let Some(source) = node.source else { continue };
                let style_source = node.style_source;
                // Own font metrics, not the descendant text's height or the
                // line-height: a span's content area can be shorter than the
                // line box and nested fonts can have different ascents.
                let (ascent, descent) = *metrics.entry(owner).or_insert_with(|| {
                    let style = self.inline_text_style(style_source).style;
                    let measure = self.text_measurer.measure("", style);
                    (measure.ascent, measure.descent)
                });
                if !ascent.is_finite() || !descent.is_finite() || ascent + descent <= 0.0 {
                    continue;
                }
                if !boundary_sources.is_empty() && boundary_sources.contains(&source) {
                    emitted_boundary_sources.insert(source);
                }
                segment_count += 1;
                if segment_count > self.options.limits.max_fragments {
                    // Bound deeply nested text metadata by the existing layout
                    // fragment limit rather than exposing an incomplete owner.
                    return InlineBoxSegments::default();
                }
                boxes.push(
                    anchor,
                    InlineBoxSegment {
                        source,
                        rect: PhysicalRect::new(
                            rect.origin.x,
                            baseline - ascent,
                            rect.size.width,
                            ascent + descent,
                        ),
                    },
                );
            }
        }
        for (&anchor, segments) in &self.inline_boundary_anchors {
            let index = anchor.as_u32() as usize;
            if !visited.get(index).copied().unwrap_or(false) {
                continue;
            }
            let origin = self.fragments[index].rect.origin;
            for segment in segments {
                if emitted_boundary_sources.contains(&segment.source) {
                    // The collapsed space survived as actual text. Its own
                    // run geometry already represents this owner.
                    continue;
                }
                segment_count += 1;
                if segment_count > self.options.limits.max_fragments {
                    return InlineBoxSegments::default();
                }
                let mut segment = *segment;
                segment.rect.origin.x += origin.x;
                segment.rect.origin.y += origin.y;
                boxes.push(anchor, segment);
            }
        }
        boxes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FormattingLimits, build_formatting_tree, layout_formatting_tree};
    use crate::{LayoutOptions, PhysicalSize, SimpleTextMeasurer, TextMeasurer, TextStyle};
    use render_css::cascade::{CascadeInput, CascadeOrigin};
    use render_css::computed::{ComputationLimits, PropertyRegistry, compute_document_styles};
    use render_css::selector::MatchContext;
    use render_css::stylesheet::parse_stylesheet;
    use render_html::parse_document;

    #[test]
    fn collapsed_source_newlines_and_noncollapsible_unicode_spaces_have_actual_inline_geometry() {
        let parsed = parse_document(
            "<!doctype html><div><span id=wrapped>AA\nBB</span></div><div><span id=reference>AA BB</span></div><div><span id=nbsp>A&nbsp;&nbsp;B</span></div><div><span id=spaces>A  B</span></div><div><span id=wide>A&#x3000;&#x3000;B</span></div><div style='width:8px'><span id=glued>A&nbsp;B</span></div><div><span id=gluedref>A&nbsp;B</span></div><div><span id=only>&nbsp;</span></div>",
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
                    width: 320.0,
                    height: 240.0,
                },
                ..LayoutOptions::default()
            },
            &SimpleTextMeasurer,
        );
        let geometry = |id: &str| {
            let node = super::super::tests::find(&parsed.dom, id);
            let segments = output
                .fragments
                .reachable_fragments()
                .flat_map(|anchor| output.fragments.inline_boxes(anchor.id).iter())
                .filter(|segment| segment.source == node)
                .map(|segment| segment.rect)
                .collect::<Vec<_>>();
            assert!(!segments.is_empty(), "missing actual inline geometry: {id}");
            let left = segments
                .iter()
                .map(|r| r.origin.x)
                .reduce(f32::min)
                .unwrap();
            let right = segments.iter().map(|r| r.right()).reduce(f32::max).unwrap();
            let top = segments
                .iter()
                .map(|r| r.origin.y)
                .reduce(f32::min)
                .unwrap();
            let bottom = segments
                .iter()
                .map(|r| r.bottom())
                .reduce(f32::max)
                .unwrap();
            (right - left, bottom - top)
        };
        assert_eq!(
            geometry("#wrapped").0.to_bits(),
            geometry("#reference").0.to_bits()
        );
        assert!(geometry("#wrapped").0 > 0.0);
        assert!(geometry("#nbsp").0 > geometry("#spaces").0);
        assert!(geometry("#wide").0 > geometry("#spaces").0);
        assert!(
            geometry("#glued").0 > 8.0,
            "NBSP prevents a normal wrapping opportunity"
        );
        assert_eq!(
            geometry("#glued").0.to_bits(),
            geometry("#gluedref").0.to_bits(),
            "same unbreakable content overflows rather than wrapping"
        );
        assert_eq!(
            geometry("#glued").1.to_bits(),
            geometry("#gluedref").1.to_bits(),
            "one actual line"
        );
        assert!(
            geometry("#only").0 > 0.0,
            "a single nonbreaking space is not an empty box"
        );
    }

    #[test]
    fn normal_trailing_space_separators_hang_in_intrinsic_width_but_not_nbsp() {
        let parsed = parse_document(
            "<!doctype html><div id=min>A&#x3000;</div><div id=max class=max>A&#x3000;&#x2002;</div><div id=control>A</div><div id=only>&#x3000;</div><div id=nbsp>A&nbsp;</div><div id=preserve style='white-space:pre'>A&#x3000;</div><div id=break style='white-space:break-spaces'>A&#x3000;</div><div id=middle class=max>A&#x3000;B</div><div id=joined class=max>AB</div>",
        );
        let sheet = parse_stylesheet(
            "html,body,div{display:block;margin:0;padding:0;font-size:16px;line-height:24px}div{width:min-content}.max{width:max-content}",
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
                    width: 320.0,
                    height: 240.0,
                },
                ..LayoutOptions::default()
            },
            &SimpleTextMeasurer,
        );
        let width = |id: &str| {
            let node = super::super::tests::find(&parsed.dom, id);
            output
                .fragments
                .reachable_fragments()
                .find_map(|fragment| {
                    if fragment.source != Some(node) {
                        return None;
                    }
                    if let crate::FragmentKind::Box(geometry) = &fragment.kind {
                        Some(geometry.content_rect.size.width)
                    } else {
                        None
                    }
                })
                .expect("actual box")
        };
        assert_eq!(width("#min").to_bits(), width("#control").to_bits());
        assert_eq!(width("#max").to_bits(), width("#control").to_bits());
        assert_eq!(width("#only").to_bits(), 0.0_f32.to_bits());
        assert!(width("#nbsp") > width("#control"));
        assert!(width("#preserve") > width("#control"));
        assert!(width("#break") > width("#control"));
        assert!(width("#middle") > width("#joined"));
    }

    #[test]
    fn actual_finalized_text_runs_publish_plain_inline_segments_in_content_order() {
        let parsed = parse_document(
            "<!doctype html><div><span id=outer>AB<span id=inner>CD</span></span></div><div style='width:32px'><span id=wrap>AA BB CC</span></div><div><span id=decorated style='padding:3px'>bad</span><span id=empty></span><span id=atomic>one<i style='display:inline-block;width:10px'></i>two</span></div><div dir=rtl><span id=rtl>abc אבג</span></div>",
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
        let segments = |id: &str| {
            let node = super::super::tests::find(&parsed.dom, id);
            output
                .fragments
                .reachable_fragments()
                .flat_map(|anchor| {
                    output
                        .fragments
                        .inline_boxes(anchor.id)
                        .iter()
                        .filter(move |segment| segment.source == node)
                        .map(move |segment| (anchor, segment.rect))
                })
                .collect::<Vec<_>>()
        };
        let outer = segments("#outer");
        let inner = segments("#inner");
        assert_eq!(outer.len(), 2);
        assert_eq!(inner.len(), 1);
        assert_eq!(outer[1].1, inner[0].1);
        let text = TextStyle {
            font_size: 16.0,
            line_height: 24.0,
            ..TextStyle::default()
        };
        let metrics = SimpleTextMeasurer.measure("", text);
        for (anchor, rect) in &outer {
            let FragmentKind::Text(data) = &anchor.kind else {
                panic!("inline segment has a text anchor")
            };
            assert_eq!(rect.size.width.to_bits(), anchor.rect.size.width.to_bits());
            assert_eq!(rect.origin.x.to_bits(), anchor.rect.origin.x.to_bits());
            assert_eq!(
                rect.origin.y.to_bits(),
                (data.baseline - metrics.ascent).to_bits()
            );
            assert_eq!(
                rect.size.height.to_bits(),
                (metrics.ascent + metrics.descent).to_bits()
            );
        }
        let wrapped = segments("#wrap");
        assert!(wrapped.len() >= 2);
        assert!(
            wrapped
                .windows(2)
                .any(|pair| pair[0].1.origin.y < pair[1].1.origin.y)
        );
        for id in ["#decorated", "#empty", "#atomic", "#rtl"] {
            assert!(
                segments(id).is_empty(),
                "unsupported boundary geometry must not fabricate segments: {id}"
            );
        }
    }
}
