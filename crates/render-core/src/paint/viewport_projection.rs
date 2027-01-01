//! Compact viewport-dependent CSSOM geometry. Layout and paint remain immutable.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use render_js::{ElementMetrics, ElementRect, ElementScrollOffsets, ViewportGeometryProjection};

use super::display_list::{
    PaintCoordinateSpace, Transform2D, fixed_is_viewport, fragment_coordinate_space,
    used_fragment_transform,
};
use super::sticky::sticky_geometry_displacement;
use crate::css::computed::ComputedStyle;
use crate::css::container::{ContainerContext, container_geometry_for_style};
use crate::css::properties::{IndividualTranslate, Position, TransformList, TypedPropertyValue};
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
    transform: Option<usize>,
    affine: bool,
}

/// Geometry scopes are composed in paint order. In particular, ancestor
/// transforms precede child transforms and an element's scroll translation
/// is inside its own transform. Transformed subtrees share this projection
/// with paint; unrelated geometry remains on the ordinary fast path.
#[derive(Clone, Copy, Debug)]
enum GeometryTransform {
    Affine(Transform2D),
    Sticky(usize),
    Scroll(usize),
}

#[derive(Debug)]
struct TransformStep {
    parent: Option<usize>,
    transform: GeometryTransform,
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
    transform: Option<usize>,
}

#[derive(Debug)]
struct Projection {
    sticky: Vec<StickyStep>,
    scroll: Vec<ScrollStep>,
    transforms: Vec<TransformStep>,
    boxes: BTreeMap<u64, Vec<ProjectedBox>>,
}

impl ViewportGeometryProjection for Projection {
    fn project(&self, viewport: ElementRect) -> BTreeMap<u64, ElementMetrics> {
        self.project_with_scroll(viewport, &ElementScrollOffsets::new())
    }
    #[allow(
        clippy::too_many_lines,
        reason = "projection must traverse paint-order scopes and scroll/transform composition together"
    )]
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
        let mut matrices: Vec<Transform2D> = Vec::with_capacity(self.transforms.len());
        for step in &self.transforms {
            let parent = step
                .parent
                .map_or_else(Transform2D::default, |i| matrices[i]);
            let own = match step.transform {
                GeometryTransform::Affine(matrix) => matrix,
                GeometryTransform::Sticky(i) => {
                    let inherited = self.sticky[i]
                        .parent
                        .map_or(PhysicalPoint::default(), |p| displacements[p]);
                    Transform2D {
                        translate_x: displacements[i].x - inherited.x,
                        translate_y: displacements[i].y - inherited.y,
                        ..Transform2D::default()
                    }
                }
                GeometryTransform::Scroll(i) => {
                    let inherited = self.scroll[i]
                        .parent
                        .map_or(PhysicalPoint::default(), |p| scroll_displacements[p]);
                    Transform2D {
                        translate_x: inherited.x - scroll_displacements[i].x,
                        translate_y: inherited.y - scroll_displacements[i].y,
                        ..Transform2D::default()
                    }
                }
            };
            matrices.push(parent.then(&own));
        }
        let mut transformed_scroll_clips: Vec<ElementRect> = Vec::new();
        if !self.transforms.is_empty() {
            transformed_scroll_clips.reserve(self.scroll.len());
            for step in &self.scroll {
                let mut clip = step
                    .transform
                    .map_or(step.clip, |i| transformed_rect(step.clip, matrices[i]));
                if step.space == PaintCoordinateSpace::Document {
                    clip.x -= origin.x;
                    clip.y -= origin.y;
                }
                if let Some(parent) = step.parent {
                    let outer = transformed_scroll_clips[parent];
                    let right = (clip.x + clip.width).min(outer.x + outer.width);
                    let bottom = (clip.y + clip.height).min(outer.y + outer.height);
                    clip.x = clip.x.max(outer.x);
                    clip.y = clip.y.max(outer.y);
                    clip.width = (right - clip.x).max(0.0);
                    clip.height = (bottom - clip.y).max(0.0);
                }
                transformed_scroll_clips.push(clip);
            }
        }
        self.boxes
            .iter()
            .filter_map(|(&node, boxes)| {
                let mut rects = boxes.iter().map(|item| {
                    let mut rect = item.border;
                    if item.placement.affine {
                        if let Some(index) = item.placement.transform {
                            rect = transformed_rect(rect, matrices[index]);
                        }
                    } else {
                        if let Some(index) = item.placement.sticky {
                            rect.x += displacements[index].x;
                            rect.y += displacements[index].y;
                        }
                        if let Some(index) = item.placement.scroll {
                            rect.x -= scroll_displacements[index].x;
                            rect.y -= scroll_displacements[index].y;
                        }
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
                    hit_clip: boxes.first().and_then(|item| {
                        item.placement.scroll.map(|index| {
                            if item.placement.affine {
                                transformed_scroll_clips[index]
                            } else {
                                scroll_clips[index]
                            }
                        })
                    }),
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

fn transformed_rect(rect: ElementRect, transform: Transform2D) -> ElementRect {
    let points = [
        transform.apply(rect.x, rect.y),
        transform.apply(rect.x + rect.width, rect.y),
        transform.apply(rect.x, rect.y + rect.height),
        transform.apply(rect.x + rect.width, rect.y + rect.height),
    ];
    let left = points.iter().map(|p| p.0).fold(f32::INFINITY, f32::min);
    let top = points.iter().map(|p| p.1).fold(f32::INFINITY, f32::min);
    let right = points.iter().map(|p| p.0).fold(f32::NEG_INFINITY, f32::max);
    let bottom = points.iter().map(|p| p.1).fold(f32::NEG_INFINITY, f32::max);
    ElementRect {
        x: left,
        y: top,
        width: right - left,
        height: bottom - top,
    }
}

fn push_transform(
    steps: &mut Vec<TransformStep>,
    parent: Option<usize>,
    transform: GeometryTransform,
) -> usize {
    let index = steps.len();
    steps.push(TransformStep { parent, transform });
    index
}

fn has_affine_transform(style: &ComputedStyle) -> bool {
    matches!(
        style.typed("translate"),
        Some(TypedPropertyValue::Translate(IndividualTranslate::Offset(
            ..
        )))
    ) || matches!(
        style.typed("transform"),
        Some(TypedPropertyValue::Transform(TransformList(functions))) if !functions.is_empty()
    )
}

#[allow(
    clippy::too_many_lines,
    reason = "the build pass maps fragment ancestry, transform scopes, and scroll ownership as one consistent projection"
)]
pub(crate) fn build(
    dom: &Dom,
    formatting: &FormattingTree,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    fragments: &FragmentTree,
) -> Option<Arc<dyn ViewportGeometryProjection>> {
    let uses_affine = styles.values().any(has_affine_transform);
    if !uses_affine
        && fragments.sticky_fragments().next().is_none()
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
    let mut transforms = Vec::new();
    let containers = uses_affine.then(|| {
        let mut containers = BTreeMap::new();
        for fragment in fragments.iter() {
            if let (Some(source), FragmentKind::Box(geometry)) = (fragment.source, &fragment.kind)
                && let Some(style) = styles.get(&source)
                && let Some(container) = container_geometry_for_style(
                    style,
                    geometry.content_rect.size.width,
                    geometry.content_rect.size.height,
                )
            {
                containers.entry(source).or_insert(container);
            }
        }
        ContainerContext {
            containers,
            viewport_width: fragments.viewport.width,
            viewport_height: fragments.viewport.height,
            root_font_size: 16.0,
        }
    });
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
        let fixed_viewport = fixed && fixed_is_viewport(Some(dom), styles, fragment.source);
        let space = fragment_coordinate_space(style, inherited.space, fixed_viewport);
        let mut chain = if fixed_viewport {
            None
        } else {
            inherited.transform
        };
        let mut affine = !fixed_viewport && inherited.affine;
        let sticky_index = if let Some(constraint) = fragments.sticky_constraint(id) {
            let index = sticky.len();
            sticky.push(StickyStep {
                parent: inherited.sticky,
                constraint: *constraint,
            });
            if uses_affine {
                chain = Some(push_transform(
                    &mut transforms,
                    chain,
                    GeometryTransform::Sticky(index),
                ));
            }
            Some(index)
        } else {
            inherited.sticky
        };
        let scroll_index = if fixed_viewport {
            None
        } else {
            inherited.scroll
        };
        if uses_affine
            && let (FragmentKind::Box(geometry), Some(source), Some(style)) =
                (&fragment.kind, fragment.source, style)
        {
            affine |= has_affine_transform(style);
            if let Some(matrix) = used_fragment_transform(
                style,
                geometry.border_rect(),
                fragments.viewport,
                Some(source),
                Some(dom),
                containers.as_ref(),
            ) {
                chain = Some(push_transform(
                    &mut transforms,
                    chain,
                    GeometryTransform::Affine(matrix),
                ));
            }
        }
        let placement = Placement {
            space,
            sticky: sticky_index,
            scroll: scroll_index,
            transform: chain,
            affine,
        };
        if matches!(fragment.kind, FragmentKind::Box(_))
            && (space == PaintCoordinateSpace::Viewport
                || sticky_index.is_some()
                || scroll_index.is_some()
                || affine)
            && let Some(source) = fragment.source
        {
            affected.insert(source.as_u64());
            placements.insert(id, placement);
        }
        if space == PaintCoordinateSpace::Viewport
            || sticky_index.is_some()
            || scroll_index.is_some()
            || affine
        {
            let segments = fragments.inline_boxes(id);
            if !segments.is_empty() {
                placements.insert(id, placement);
                affected.extend(segments.iter().map(|segment| segment.source.as_u64()));
            }
        }
        let mut child_placement = placement;
        if let (Some(node), Some(port)) = (fragment.source, fragments.scrollport(id)) {
            let max = port.max_programmatic_offset();
            if port.clips_content {
                let paint_clip = port.paint_clip_rect();
                let index = scroll.len();
                child_placement.scroll = Some(index);
                scroll.push(ScrollStep {
                    parent: scroll_index,
                    node,
                    max,
                    clip: ElementRect {
                        x: paint_clip.origin.x,
                        y: paint_clip.origin.y,
                        width: paint_clip.size.width,
                        height: paint_clip.size.height,
                    },
                    space,
                    transform: chain,
                });
                if uses_affine {
                    child_placement.transform = Some(push_transform(
                        &mut transforms,
                        chain,
                        GeometryTransform::Scroll(index),
                    ));
                }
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
        transforms,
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
        for segment in fragments.inline_boxes(fragment.id) {
            let node = segment.source.as_u64();
            if affected.contains(&node) {
                boxes.entry(node).or_default().push(ProjectedBox {
                    border: ElementRect {
                        x: segment.rect.origin.x,
                        y: segment.rect.origin.y,
                        width: segment.rect.size.width,
                        height: segment.rect.size.height,
                    },
                    placement: placements.get(&fragment.id).copied().unwrap_or_default(),
                });
            }
        }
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
    fn ordinary_transform_projects_client_rects_and_descendants() {
        let document = Document::parse(
            r"<!doctype html><style>
html,body{margin:0}body{height:1600px}
#host{position:absolute;left:200px;top:100px;width:100px;height:60px;
      transform:translate(-50%,10px) scale(2);transform-origin:0 0}
#child{position:absolute;left:20px;top:10px;width:20px;height:10px}
#contained-fixed{position:fixed;left:5px;top:7px;width:10px;height:10px}
#viewport-fixed{position:fixed;left:12px;top:8px;width:10px;height:10px}
</style><div id=host><div id=child></div><div id=contained-fixed></div></div>
<div id=viewport-fixed></div>",
        );
        let output = document.render(
            DocumentRenderOptions::default(),
            DocumentBackends {
                text_measurer: &SimpleTextMeasurer,
                text_shaper: &ReferenceTextShaper,
                glyph_masks: &NoGlyphMasks,
                font_face_installer: None,
            },
        );
        let projection = build(
            document.dom(),
            &output.formatting,
            &output.styles,
            &output.layout.fragments,
        )
        .expect("ordinary transform needs viewport geometry");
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
        for y in [0.0, 80.0] {
            let projected = projection.project(ElementRect {
                y,
                width: 800.0,
                height: 600.0,
                ..ElementRect::default()
            });
            for (name, expected) in [
                ("host", [150.0, 110.0 - y, 200.0, 120.0]),
                ("child", [190.0, 130.0 - y, 40.0, 20.0]),
                ("contained-fixed", [160.0, 124.0 - y, 20.0, 20.0]),
                ("viewport-fixed", [12.0, 8.0, 10.0, 10.0]),
            ] {
                let rect = projected[&by_id(name)].border;
                assert_eq!(
                    [rect.x, rect.y, rect.width, rect.height],
                    expected,
                    "{name}"
                );
            }
        }
        let raw = crate::document::element_metrics_from_layout(&output.layout.fragments);
        assert_eq!(raw[&by_id("host")].border.x, 200.0);
        assert_eq!(raw[&by_id("host")].border.width, 100.0);
    }

    #[test]
    fn non_replaced_inline_segments_share_actual_transformed_viewport_placement() {
        let document = Document::parse(
            "<!doctype html><style>html,body{margin:0}#host{position:absolute;left:30px;top:40px;width:100px;transform:translate(12px,5px)}span{font-size:16px;line-height:24px}</style><div id=host><span id=outer>AB<span id=inner>CD</span></span></div>",
        );
        let output = document.render(
            DocumentRenderOptions::default(),
            DocumentBackends {
                text_measurer: &SimpleTextMeasurer,
                text_shaper: &ReferenceTextShaper,
                glyph_masks: &NoGlyphMasks,
                font_face_installer: None,
            },
        );
        let owner = |name: &str| {
            output
                .layout
                .fragments
                .reachable_fragments()
                .flat_map(|fragment| output.layout.fragments.inline_boxes(fragment.id))
                .find(|segment| {
                    document
                        .dom()
                        .attribute(segment.source, "id")
                        .ok()
                        .flatten()
                        == Some(name)
                })
                .expect("actual inline geometry")
                .source
                .as_u64()
        };
        let raw = crate::document::element_metrics_from_layout(&output.layout.fragments);
        let projection = build(
            document.dom(),
            &output.formatting,
            &output.styles,
            &output.layout.fragments,
        )
        .expect("ancestor transform");
        let viewport = ElementRect {
            x: 3.0,
            y: 11.0,
            width: 800.0,
            height: 600.0,
        };
        let projected = projection.project(viewport);
        for (name, count) in [("outer", 2), ("inner", 1)] {
            let base = &raw[&owner(name)];
            let moved = &projected[&owner(name)];
            assert!(base.non_replaced_inline);
            assert_eq!(base.client_width.to_bits(), 0.0_f32.to_bits());
            assert_eq!(base.client_height.to_bits(), 0.0_f32.to_bits());
            let before = base
                .fragmented_borders
                .clone()
                .unwrap_or_else(|| vec![base.border]);
            let after = moved
                .fragmented_borders
                .clone()
                .unwrap_or_else(|| vec![moved.border]);
            assert_eq!(before.len(), count);
            assert_eq!(after.len(), count);
            for (a, b) in before.iter().zip(after) {
                assert_eq!(b.x.to_bits(), (a.x + 12.0 - viewport.x).to_bits());
                assert_eq!(b.y.to_bits(), (a.y + 5.0 - viewport.y).to_bits());
                assert_eq!(b.width.to_bits(), a.width.to_bits());
                assert_eq!(b.height.to_bits(), a.height.to_bits());
            }
        }
    }

    #[test]
    fn individual_translate_projects_border_box_and_nested_transform_order() {
        let document = Document::parse(
            r"<!doctype html><style>
html,body{margin:0}#host{position:absolute;left:20px;top:40px;width:200px;height:140px;background:#eee}
#box{position:absolute;left:10px;top:50%;width:80px;height:20px;border:2px solid red;padding:4px;
     --dy:-50%;translate:0 var(--dy);background:lime}
#combined{position:absolute;left:300px;top:80px;width:40px;height:20px;
    translate:10px 20px;transform-origin:0 0;transform:scale(2);background:blue}
#parent{position:absolute;left:500px;top:20px;width:60px;height:60px;translate:0;background:#eee}
#fixed{position:fixed;left:5px;top:7px;width:10px;height:10px;background:red}
</style><div id=host><div id=box></div></div><div id=combined></div>
<div id=parent><div id=fixed></div></div>",
        );
        let backends = DocumentBackends {
            text_measurer: &SimpleTextMeasurer,
            text_shaper: &ReferenceTextShaper,
            glyph_masks: &NoGlyphMasks,
            font_face_installer: None,
        };
        let out = document.render(DocumentRenderOptions::default(), backends);
        let by_id = |name: &str| -> NodeId {
            out.layout
                .fragments
                .reachable_fragments()
                .filter_map(|fragment| fragment.source)
                .find(|node| document.dom().attribute(*node, "id").ok().flatten() == Some(name))
                .unwrap()
        };
        let projection = build(
            document.dom(),
            &out.formatting,
            &out.styles,
            &out.layout.fragments,
        )
        .unwrap();
        let projected = projection.project(ElementRect {
            width: 800.0,
            height: 600.0,
            ..ElementRect::default()
        });
        for (name, expected) in [
            ("box", [30.0, 94.0, 92.0, 32.0]),
            ("combined", [310.0, 100.0, 80.0, 40.0]),
            ("parent", [500.0, 20.0, 60.0, 60.0]),
            ("fixed", [505.0, 27.0, 10.0, 10.0]),
        ] {
            let rect = projected[&by_id(name).as_u64()].border;
            assert_eq!(
                [rect.x, rect.y, rect.width, rect.height],
                expected,
                "{name}"
            );
        }
        let metrics = crate::document::element_metrics_from_layout(&out.layout.fragments);
        assert_eq!(metrics[&by_id("box").as_u64()].border.y, 110.0);
        assert_eq!(
            crate::paint::hit_test_scoped_display_list(
                &out.display.list,
                PhysicalPoint { x: 35.0, y: 100.0 },
                PhysicalPoint::default()
            ),
            Some(by_id("box"))
        );
        assert_eq!(
            crate::paint::hit_test_scoped_display_list(
                &out.display.list,
                PhysicalPoint { x: 385.0, y: 130.0 },
                PhysicalPoint::default()
            ),
            Some(by_id("combined"))
        );
        // An identity individual translation still creates a paint scope.
        assert!(out.display.list.items().iter().any(|item|
            item.source==Some(by_id("parent")) &&
            matches!(&item.command, crate::paint::DisplayCommand::PushStackingContext(context)
                if context.reason == crate::paint::CompositingReason::Transform && context.transform.is_identity())
        ));
    }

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
            // An identity transform still establishes the fixed child's
            // containing block. Projecting it must preserve the previous
            // document-relative fallback, not anchor it to the viewport.
            let raw = metrics[&transformed].border;
            assert_eq!(
                projected[&transformed].border,
                ElementRect {
                    y: raw.y - y,
                    ..raw
                }
            );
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
