//! Compact viewport-dependent CSSOM geometry. Layout and paint remain immutable.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use render_js::{ElementMetrics, ElementRect, ElementScrollOffsets, ViewportGeometryProjection};

use super::display_list::{PaintCoordinateSpace, fixed_is_viewport, fragment_coordinate_space};
use super::sticky::sticky_geometry_displacement;
use crate::css::computed::ComputedStyle;
use crate::css::properties::{Position, TypedPropertyValue};
use crate::dom::{Dom, NodeId};
use crate::layout::{
    FormattingTree, FragmentId, FragmentKind, FragmentTree, PhysicalPoint, StickyConstraint,
};

#[derive(Debug)]
struct StickyStep {
    parent: Option<usize>,
    constraint: StickyConstraint,
}

#[derive(Clone, Copy, Debug, Default)]
struct Placement {
    space: PaintCoordinateSpace,
    sticky: Option<usize>,
    scroll: Option<usize>,
}

#[derive(Debug)]
struct ProjectedBox {
    border: ElementRect,
    placement: Placement,
}

#[derive(Debug)]
struct ScrollStep {
    parent: Option<usize>,
    node: NodeId,
    max: PhysicalPoint,
    clip: ElementRect,
    space: PaintCoordinateSpace,
}

#[derive(Debug)]
struct Projection {
    sticky: Vec<StickyStep>,
    scroll: Vec<ScrollStep>,
    boxes: BTreeMap<u64, Vec<ProjectedBox>>,
}

impl ViewportGeometryProjection for Projection {
    fn project(&self, viewport: ElementRect) -> BTreeMap<u64, ElementMetrics> {
        self.project_with_scroll(viewport, &ElementScrollOffsets::new())
    }
    fn project_with_scroll(
        &self,
        viewport: ElementRect,
        offsets: &ElementScrollOffsets,
    ) -> BTreeMap<u64, ElementMetrics> {
        let mut scroll_displacements: Vec<PhysicalPoint> = Vec::with_capacity(self.scroll.len());
        let mut scroll_clips: Vec<ElementRect> = Vec::with_capacity(self.scroll.len());
        for step in &self.scroll {
            let inherited = step.parent.map_or(PhysicalPoint::default(), |index| {
                scroll_displacements[index]
            });
            let mut clip = step.clip;
            clip.x -= inherited.x;
            clip.y -= inherited.y;
            if step.space == PaintCoordinateSpace::Document {
                clip.x -= viewport.x;
                clip.y -= viewport.y;
            }
            if let Some(parent) = step.parent {
                let outer = scroll_clips[parent];
                let right = (clip.x + clip.width).min(outer.x + outer.width);
                let bottom = (clip.y + clip.height).min(outer.y + outer.height);
                clip.x = clip.x.max(outer.x);
                clip.y = clip.y.max(outer.y);
                clip.width = (right - clip.x).max(0.0);
                clip.height = (bottom - clip.y).max(0.0);
            }
            scroll_clips.push(clip);
            let (x, y) = offsets.get(&step.node).copied().unwrap_or_default();
            scroll_displacements.push(PhysicalPoint {
                x: inherited.x + x.clamp(0.0, step.max.x),
                y: inherited.y + y.clamp(0.0, step.max.y),
            });
        }
        let origin = PhysicalPoint {
            x: viewport.x,
            y: viewport.y,
        };
        let mut displacements: Vec<PhysicalPoint> = Vec::with_capacity(self.sticky.len());
        for step in &self.sticky {
            let inherited = step
                .parent
                .map_or(PhysicalPoint::default(), |index| displacements[index]);
            let own = sticky_geometry_displacement(&step.constraint, inherited, origin);
            displacements.push(PhysicalPoint {
                x: inherited.x + own.x,
                y: inherited.y + own.y,
            });
        }
        self.boxes
            .iter()
            .filter_map(|(&node, boxes)| {
                let mut rects = boxes.iter().map(|item| {
                    let mut rect = item.border;
                    if let Some(index) = item.placement.sticky {
                        rect.x += displacements[index].x;
                        rect.y += displacements[index].y;
                    }
                    if let Some(index) = item.placement.scroll {
                        rect.x -= scroll_displacements[index].x;
                        rect.y -= scroll_displacements[index].y;
                    }
                    if item.placement.space == PaintCoordinateSpace::Document {
                        rect.x -= origin.x;
                        rect.y -= origin.y;
                    }
                    rect
                });
                let border = rects.next()?;
                let mut metrics = ElementMetrics {
                    border,
                    hit_clip: boxes
                        .first()
                        .and_then(|item| item.placement.scroll)
                        .map(|index| scroll_clips[index]),
                    ..ElementMetrics::default()
                };
                for rect in rects {
                    metrics.add_border_fragment(rect);
                }
                Some((node, metrics))
            })
            .collect()
    }
}

pub(crate) fn build(
    dom: &Dom,
    formatting: &FormattingTree,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    fragments: &FragmentTree,
) -> Option<Arc<dyn ViewportGeometryProjection>> {
    if fragments.sticky_fragments().next().is_none()
        && fragments.scrollports().all(|(_, p)| !p.clips_content)
        && !styles.values().any(|style| {
            matches!(
                style.typed("position"),
                Some(TypedPropertyValue::Position(Position::Fixed))
            )
        })
    {
        return None;
    }
    let mut sticky = Vec::new();
    let mut scroll = Vec::new();
    let mut affected = BTreeSet::new();
    let mut placements: BTreeMap<FragmentId, Placement> = BTreeMap::new();
    let mut stack = vec![(fragments.root(), Placement::default())];
    while let Some((id, inherited)) = stack.pop() {
        let Some(fragment) = fragments.get(id) else {
            continue;
        };
        let style = formatting
            .get(fragment.formatting_node)
            .and_then(|node| node.style_source)
            .and_then(|node| styles.get(&node));
        let fixed = matches!(
            style.and_then(|s| s.typed("position")),
            Some(TypedPropertyValue::Position(Position::Fixed))
        );
        let space = fragment_coordinate_space(
            style,
            inherited.space,
            fixed && fixed_is_viewport(Some(dom), styles, fragment.source),
        );
        let sticky_index = if let Some(constraint) = fragments.sticky_constraint(id) {
            let index = sticky.len();
            sticky.push(StickyStep {
                parent: inherited.sticky,
                constraint: *constraint,
            });
            Some(index)
        } else {
            inherited.sticky
        };
        let scroll_index = if fixed && fixed_is_viewport(Some(dom), styles, fragment.source) {
            None
        } else {
            inherited.scroll
        };
        let placement = Placement {
            space,
            sticky: sticky_index,
            scroll: scroll_index,
        };
        if matches!(fragment.kind, FragmentKind::Box(_))
            && (space == PaintCoordinateSpace::Viewport
                || sticky_index.is_some()
                || scroll_index.is_some())
            && let Some(source) = fragment.source
        {
            affected.insert(source.as_u64());
            placements.insert(id, placement);
        }
        let mut child_placement = placement;
        if let (Some(node), Some(port)) = (fragment.source, fragments.scrollport(id)) {
            let max = port.max_programmatic_offset();
            if port.clips_content {
                child_placement.scroll = Some(scroll.len());
                scroll.push(ScrollStep {
                    parent: scroll_index,
                    node,
                    max,
                    clip: ElementRect {
                        x: port.clip.origin.x,
                        y: port.clip.origin.y,
                        width: port.clip.size.width,
                        height: port.clip.size.height,
                    },
                    space,
                });
            }
        }
        stack.extend(
            fragment
                .children
                .iter()
                .rev()
                .map(|child| (*child, child_placement)),
        );
    }
    if affected.is_empty() {
        return None;
    }
    let boxes = collect_projected_boxes(fragments, &affected, &placements);
    Some(Arc::new(Projection {
        sticky,
        scroll,
        boxes,
    }))
}

fn collect_projected_boxes(
    fragments: &FragmentTree,
    affected: &BTreeSet<u64>,
    placements: &BTreeMap<FragmentId, Placement>,
) -> BTreeMap<u64, Vec<ProjectedBox>> {
    // Keep all fragments of an affected source, including any ordinary fragment,
    // so the union and client rect list use the same order and empty-box rules.
    let mut boxes: BTreeMap<u64, Vec<ProjectedBox>> = BTreeMap::new();
    for fragment in fragments.reachable_fragments() {
        let (FragmentKind::Box(geometry), Some(source)) = (&fragment.kind, fragment.source) else {
            continue;
        };
        let node = source.as_u64();
        if !affected.contains(&node) {
            continue;
        }
        let border = geometry.border_rect();
        boxes.entry(node).or_default().push(ProjectedBox {
            border: ElementRect {
                x: border.origin.x,
                y: border.origin.y,
                width: border.size.width,
                height: border.size.height,
            },
            placement: placements.get(&fragment.id).copied().unwrap_or_default(),
        });
    }
    boxes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{Document, DocumentBackends, DocumentRenderOptions};
    use crate::layout::SimpleTextMeasurer;
    use crate::paint::{NoGlyphMasks, ReferenceTextShaper};

    #[test]
    fn actual_root_fixed_and_sticky_projection_leaves_document_metrics_unchanged() {
        let document = Document::parse(
            "<!doctype html><style>html,body{margin:0}body{height:1600px}
             #fixed{position:fixed;top:0;left:0;width:280px;height:40px}
             #child{position:absolute;top:8px;left:8px;width:40px;height:24px}
             #section{height:480px;padding-top:130px;box-sizing:border-box}
             #sticky{position:sticky;top:48px;width:280px;height:30px}
             #sticky-child{position:absolute;top:4px;left:8px;width:40px;height:24px}
             #host{position:absolute;top:170px;left:380px;transform:translate(0px,0px);width:180px;height:160px}
             #transformed{position:fixed;top:10px;left:20px;width:60px;height:40px}
             </style><div id=fixed><div id=child></div></div>
             <section id=section><div id=sticky><div id=sticky-child></div></div></section>
             <div id=host><div id=transformed></div></div>",
        );
        let backends = DocumentBackends {
            text_measurer: &SimpleTextMeasurer,
            text_shaper: &ReferenceTextShaper,
            glyph_masks: &NoGlyphMasks,
            font_face_installer: None,
        };
        let output = document.render(DocumentRenderOptions::default(), backends);
        let metrics = crate::document::element_metrics_from_layout(&output.layout.fragments);
        let projection = build(
            document.dom(),
            &output.formatting,
            &output.styles,
            &output.layout.fragments,
        )
        .unwrap();
        let by_id = |name: &str| -> u64 {
            output
                .layout
                .fragments
                .reachable_fragments()
                .filter_map(|fragment| fragment.source)
                .find(|node| document.dom().attribute(*node, "id").ok().flatten() == Some(name))
                .unwrap()
                .as_u64()
        };
        let fixed = by_id("fixed");
        let child = by_id("child");
        let sticky = by_id("sticky");
        let sticky_child = by_id("sticky-child");
        let transformed = by_id("transformed");
        assert_offscreen_release(&output.layout.fragments, sticky);
        for (y, expected_sticky) in [
            (0.0_f32, 130.0_f32),
            (80.0, 50.0),
            (200.0, 48.0),
            (600.0, -150.0),
            (200.0, 48.0),
            (0.0, 130.0),
        ] {
            let projected = projection.project(ElementRect {
                y,
                width: 640.0,
                height: 480.0,
                ..ElementRect::default()
            });
            assert_eq!(projected[&fixed].border.y.to_bits(), 0.0_f32.to_bits());
            assert_eq!(projected[&child].border.y.to_bits(), 8.0_f32.to_bits());
            assert_eq!(
                projected[&sticky].border.y.to_bits(),
                expected_sticky.to_bits()
            );
            assert_eq!(
                projected[&sticky_child].border.y.to_bits(),
                (expected_sticky + 4.0).to_bits()
            );
            assert!(!projected.contains_key(&transformed));
            assert_eq!(metrics[&sticky].border.y.to_bits(), 130.0_f32.to_bits());
        }
    }

    fn assert_offscreen_release(fragments: &FragmentTree, sticky: u64) {
        let sticky_fragment = fragments
            .reachable_fragments()
            .find(|fragment| {
                matches!(fragment.kind, FragmentKind::Box(_))
                    && fragment.source.is_some_and(|node| node.as_u64() == sticky)
            })
            .unwrap();
        let constraint = fragments.sticky_constraint(sticky_fragment.id).unwrap();
        let offscreen = PhysicalPoint { x: 0.0, y: 600.0 };
        let paint = super::super::sticky::sticky_displacement(
            constraint,
            PhysicalPoint::default(),
            offscreen,
        );
        assert_eq!(
            paint.y.to_bits(),
            0.0_f32.to_bits(),
            "paint cull is unchanged"
        );
        let geometry =
            sticky_geometry_displacement(constraint, PhysicalPoint::default(), offscreen);
        assert_eq!(
            geometry.y.to_bits(),
            320.0_f32.to_bits(),
            "CSSOM reports the constrained release"
        );
    }

    #[test]
    fn ordinary_document_needs_no_projection() {
        let document = Document::parse("<!doctype html><p>ordinary</p>");
        let output = document.render(
            DocumentRenderOptions::default(),
            DocumentBackends {
                text_measurer: &SimpleTextMeasurer,
                text_shaper: &ReferenceTextShaper,
                glyph_masks: &NoGlyphMasks,
                font_face_installer: None,
            },
        );
        assert!(
            build(
                document.dom(),
                &output.formatting,
                &output.styles,
                &output.layout.fragments
            )
            .is_none()
        );
    }
}
