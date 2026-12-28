//! Hit testing through the same nested paint transform and clip scopes.
use super::raster::clip_shape_contains;
use super::{DisplayCommand, DisplayList, PaintCoordinateSpace, Transform2D};
use crate::dom::NodeId;
use crate::layout::PhysicalPoint;

/// Return the topmost source whose paint bounds and every active clip admit
/// the point. The same clip predicate as the rasterizer handles clip shapes.
#[must_use]
pub fn hit_test_scoped_display_list(
    list: &DisplayList,
    point: PhysicalPoint,
    root_offset: PhysicalPoint,
) -> Option<NodeId> {
    let mut transforms = vec![Transform2D::default()];
    let mut clips = Vec::new();
    let mut hit = None;
    for item in list.items() {
        let raw = if item.coordinate_space == PaintCoordinateSpace::Document {
            PhysicalPoint {
                x: point.x + root_offset.x,
                y: point.y + root_offset.y,
            }
        } else {
            point
        };
        let transform = *transforms.last().unwrap_or(&Transform2D::default());
        let local = transform.inverse().map(|inverse| {
            let (x, y) = inverse.apply(raw.x, raw.y);
            PhysicalPoint { x, y }
        });
        match &item.command {
            DisplayCommand::PushClip(shape) => {
                clips.push(local.is_some_and(|p| clip_shape_contains(*shape, p)));
            }
            DisplayCommand::PopClip => {
                clips.pop();
            }
            DisplayCommand::PushTransform(matrix) => transforms.push(transform.then(matrix)),
            DisplayCommand::PushStackingContext(context) => {
                transforms.push(transform.then(&context.transform));
            }
            DisplayCommand::PushSticky(constraint) => {
                let displacement = super::sticky::sticky_geometry_displacement(
                    constraint,
                    PhysicalPoint::default(),
                    root_offset,
                );
                transforms.push(transform.then(&Transform2D {
                    translate_x: displacement.x,
                    translate_y: displacement.y,
                    ..Transform2D::default()
                }));
            }
            DisplayCommand::PopTransform
            | DisplayCommand::PopStackingContext
            | DisplayCommand::PopSticky => {
                if transforms.len() > 1 {
                    transforms.pop();
                }
            }
            _ => {
                if clips.iter().all(|&clip| clip)
                    && local.is_some_and(|p| {
                        p.x >= item.bounds.origin.x
                            && p.x < item.bounds.right()
                            && p.y >= item.bounds.origin.y
                            && p.y < item.bounds.bottom()
                    })
                    && item.source.is_some()
                {
                    hit = item.source;
                }
            }
        }
    }
    hit
}
