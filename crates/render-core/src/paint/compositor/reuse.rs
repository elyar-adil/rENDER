//! Proof that a new full frame owns the same immutable scroll layer sources.
//!
//! A full layout/style frame (e.g. a hover transition with no paint difference)
//! can rebuild the same physical display list while the scroll cache is warm.
//! Equality must include paint order, all actual command inputs including
//! signed zero, decoded resource identity, and the immutable glyph epoch.
//! A failed proof always falls back to constructing a fresh compositor.

use std::collections::BTreeSet;
use std::sync::{Arc, Weak};

use crate::image::{DecodedImage, ImageResources};
use crate::layout::{EdgeSizes, PhysicalPoint, PhysicalRect, PhysicalSize, StickyConstraint};

use super::super::display_list::{
    ClipShape, ConicGradient, CornerRadii, DisplayCommand, DisplayList, FilterEffect,
    FilterOperation, GradientStop, ImageResourceId, LinearGradient, MaskImage, MaskLayer,
    RadialGradient, StackingContext, Transform2D,
};

// Bound proof metadata independently of repeated display-item count.
const MAX_REUSE_IMAGES: usize = 4096;

#[derive(Debug)]
pub(super) struct ReuseSources {
    epoch: (u64, u64),
    images: Vec<(ImageResourceId, Weak<DecodedImage>)>,
}

impl ReuseSources {
    pub(super) fn capture(
        list: &DisplayList,
        images: &ImageResources,
        epoch: Option<(u64, u64)>,
    ) -> Option<Self> {
        let epoch = epoch?;
        // Check only resources the accepted display list can actually paint.
        // New, unrelated network images do not evict warm layers.
        // Retain at most the default resource-limit worth of identities,
        // even when the same image occurs in millions of display items.
        let mut ids = BTreeSet::new();
        for item in list.items() {
            let id = match &item.command {
                DisplayCommand::Image(image) => Some(image.resource),
                DisplayCommand::PushStackingContext(context) => {
                    context.mask.as_ref().and_then(|layer| match layer.image {
                        MaskImage::Raster { resource, .. } => Some(resource),
                        _ => None,
                    })
                }
                _ => None,
            };
            if let Some(id) = id {
                ids.insert(id);
                if ids.len() > MAX_REUSE_IMAGES {
                    return None;
                }
            }
        }
        let images = ids
            .into_iter()
            .map(|id| Some((id, Arc::downgrade(&images.get_shared(id)?))))
            .collect::<Option<Vec<_>>>()?;
        Some(Self { epoch, images })
    }

    pub(super) fn matches(&self, images: &ImageResources, epoch: Option<(u64, u64)>) -> bool {
        epoch == Some(self.epoch)
            && self.images.iter().all(|(id, source)| {
                // The Weak keeps the original allocation identity reserved,
                // without retaining its decoded pixel bytes.
                images
                    .get(*id)
                    .is_some_and(|current| std::ptr::eq(source.as_ptr(), current))
            })
    }
}

fn scalar(a: f32, b: f32) -> bool {
    a.to_bits() == b.to_bits() && a.is_finite()
}

macro_rules! fields {
    ($a:expr, $b:expr, $($field:ident),+ $(,)?) => {
        $(scalar($a.$field, $b.$field))&&+
    };
}

fn point(a: PhysicalPoint, b: PhysicalPoint) -> bool {
    fields!(a, b, x, y)
}

fn size(a: PhysicalSize, b: PhysicalSize) -> bool {
    fields!(a, b, width, height)
}

fn rect(a: PhysicalRect, b: PhysicalRect) -> bool {
    point(a.origin, b.origin) && size(a.size, b.size)
}

fn edges(a: EdgeSizes, b: EdgeSizes) -> bool {
    fields!(a, b, top, right, bottom, left)
}

fn radii(a: CornerRadii, b: CornerRadii) -> bool {
    fields!(a, b, top_left, top_right, bottom_right, bottom_left)
}

fn transform(a: Transform2D, b: Transform2D) -> bool {
    fields!(
        a,
        b,
        scale_x,
        skew_x,
        skew_y,
        scale_y,
        translate_x,
        translate_y
    )
}

fn clip(a: &ClipShape, b: &ClipShape) -> bool {
    match (a, b) {
        (ClipShape::Rect(a), ClipShape::Rect(b)) => rect(*a, *b),
        (
            ClipShape::RoundedRect { rect: a, radii: ar },
            ClipShape::RoundedRect { rect: b, radii: br },
        ) => rect(*a, *b) && radii(*ar, *br),
        (
            ClipShape::Circle {
                center: a,
                radius: ar,
            },
            ClipShape::Circle {
                center: b,
                radius: br,
            },
        ) => point(*a, *b) && scalar(*ar, *br),
        (
            ClipShape::Ellipse {
                center: a,
                radii: ar,
            },
            ClipShape::Ellipse {
                center: b,
                radii: br,
            },
        ) => point(*a, *b) && size(*ar, *br),
        (ClipShape::Polygon { points: a, .. }, ClipShape::Polygon { points: b, .. }) => {
            a.iter().zip(b).all(|(a, b)| point(*a, *b))
        }
        _ => false,
    }
}

fn optional_float(a: Option<f32>, b: Option<f32>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => scalar(a, b),
        (None, None) => true,
        _ => false,
    }
}

fn sticky(a: &StickyConstraint, b: &StickyConstraint) -> bool {
    rect(a.margin_rect, b.margin_rect)
        && rect(a.containing_block, b.containing_block)
        && size(a.scrollport, b.scrollport)
        && point(a.scrollport_origin, b.scrollport_origin)
        && optional_float(a.insets.top, b.insets.top)
        && optional_float(a.insets.right, b.insets.right)
        && optional_float(a.insets.bottom, b.insets.bottom)
        && optional_float(a.insets.left, b.insets.left)
}

fn stops(a: &[GradientStop], b: &[GradientStop]) -> bool {
    a.iter().zip(b).all(|(a, b)| scalar(a.offset, b.offset))
}

fn linear(a: &LinearGradient, b: &LinearGradient) -> bool {
    rect(a.rect, b.rect)
        && point(a.start, b.start)
        && point(a.end, b.end)
        && stops(&a.stops, &b.stops)
}

fn radial(a: &RadialGradient, b: &RadialGradient) -> bool {
    rect(a.rect, b.rect)
        && point(a.center, b.center)
        && fields!(a, b, radius_x, radius_y)
        && stops(&a.stops, &b.stops)
}

fn conic(a: &ConicGradient, b: &ConicGradient) -> bool {
    rect(a.rect, b.rect)
        && point(a.center, b.center)
        && scalar(a.from_angle, b.from_angle)
        && stops(&a.stops, &b.stops)
}

fn mask(a: &MaskLayer, b: &MaskLayer) -> bool {
    rect(a.tile, b.tile)
        && rect(a.clip, b.clip)
        && match (&a.image, &b.image) {
            (MaskImage::Linear(a), MaskImage::Linear(b)) => linear(a, b),
            (MaskImage::Radial(a), MaskImage::Radial(b)) => radial(a, b),
            (MaskImage::Conic(a), MaskImage::Conic(b)) => conic(a, b),
            (
                MaskImage::Raster { destination: a, .. },
                MaskImage::Raster { destination: b, .. },
            ) => rect(*a, *b),
            _ => false,
        }
}

fn filter(a: &FilterEffect, b: &FilterEffect) -> bool {
    a.operations
        .iter()
        .zip(&b.operations)
        .all(|(a, b)| match (a, b) {
            (FilterOperation::Blur(a), FilterOperation::Blur(b))
            | (FilterOperation::Brightness(a), FilterOperation::Brightness(b))
            | (FilterOperation::Grayscale(a), FilterOperation::Grayscale(b))
            | (FilterOperation::Saturate(a), FilterOperation::Saturate(b)) => scalar(*a, *b),
            (
                FilterOperation::DropShadow {
                    offset_x: ax,
                    offset_y: ay,
                    blur: ab,
                    ..
                },
                FilterOperation::DropShadow {
                    offset_x: bx,
                    offset_y: by,
                    blur: bb,
                    ..
                },
            ) => scalar(*ax, *bx) && scalar(*ay, *by) && scalar(*ab, *bb),
            _ => false,
        })
}

fn stacking_context(a: &StackingContext, b: &StackingContext) -> bool {
    scalar(a.opacity, b.opacity)
        && transform(a.transform, b.transform)
        && match (&a.filter, &b.filter) {
            (Some(a), Some(b)) => filter(a, b),
            (None, None) => true,
            _ => false,
        }
        && match (&a.mask, &b.mask) {
            (Some(a), Some(b)) => mask(a, b),
            (None, None) => true,
            _ => false,
        }
}

/// The derived equality checks every ordinary non-float field and vector
/// length. Then these exhaustive variant pairs check the exact bits of all
/// floating-point inputs. In particular -0.0 is not equivalent to +0.0 for
/// such operations as angle calculation, and non-finite geometry is refused.
fn command(a: &DisplayCommand, b: &DisplayCommand) -> bool {
    match (a, b) {
        (DisplayCommand::SolidRect { rect: a, .. }, DisplayCommand::SolidRect { rect: b, .. }) => {
            rect(*a, *b)
        }
        (DisplayCommand::Border(a), DisplayCommand::Border(b)) => {
            rect(a.rect, b.rect) && edges(a.widths, b.widths) && radii(a.radii, b.radii)
        }
        (DisplayCommand::BoxShadow(a), DisplayCommand::BoxShadow(b)) => {
            rect(a.rect, b.rect)
                && point(a.offset, b.offset)
                && fields!(a, b, blur_radius, spread_radius)
                && radii(a.radii, b.radii)
        }
        (DisplayCommand::PushClip(a), DisplayCommand::PushClip(b)) => clip(a, b),
        (DisplayCommand::PushTransform(a), DisplayCommand::PushTransform(b)) => transform(*a, *b),
        (DisplayCommand::GlyphRun(a), DisplayCommand::GlyphRun(b)) => {
            fields!(a, b, font_size)
                && a.glyphs
                    .iter()
                    .zip(&b.glyphs)
                    .all(|(a, b)| point(a.position, b.position) && fields!(a, b, advance))
        }
        (DisplayCommand::TextDecoration(a), DisplayCommand::TextDecoration(b)) => {
            rect(a.rect, b.rect) && fields!(a, b, thickness)
        }
        (DisplayCommand::TextShadow(a), DisplayCommand::TextShadow(b)) => {
            point(a.offset, b.offset) && fields!(a, b, font_size, blur_radius)
        }
        (DisplayCommand::ListMarker(a), DisplayCommand::ListMarker(b)) => rect(a.rect, b.rect),
        (DisplayCommand::Image(a), DisplayCommand::Image(b)) => {
            rect(a.destination, b.destination) && rect(a.source, b.source)
        }
        (DisplayCommand::LinearGradient(a), DisplayCommand::LinearGradient(b)) => linear(a, b),
        (DisplayCommand::RadialGradient(a), DisplayCommand::RadialGradient(b)) => radial(a, b),
        (DisplayCommand::ConicGradient(a), DisplayCommand::ConicGradient(b)) => conic(a, b),
        (DisplayCommand::PushStackingContext(a), DisplayCommand::PushStackingContext(b)) => {
            stacking_context(a, b)
        }
        (DisplayCommand::PushSticky(a), DisplayCommand::PushSticky(b)) => sticky(a, b),
        (DisplayCommand::PopClip, DisplayCommand::PopClip)
        | (DisplayCommand::PopTransform, DisplayCommand::PopTransform)
        | (DisplayCommand::PopStackingContext, DisplayCommand::PopStackingContext)
        | (DisplayCommand::PopSticky, DisplayCommand::PopSticky) => true,
        _ => false,
    }
}

pub(super) fn same_list(a: &DisplayList, b: &DisplayList) -> bool {
    size(a.viewport, b.viewport)
        // A DOM-only revision may change while leaving every item exactly
        // the same. The compositor itself reads no DOM metadata.
        && a.items().len() == b.items().len()
        && a.items().iter().zip(b.items()).all(|(a, b)| {
            a == b && rect(a.bounds, b.bounds) && command(&a.command, &b.command)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::{DomRevision, NodeId};
    use crate::image::{ImageLimits, ImageResourceKey, ImageSelectionContext, ImageSource};
    use crate::layout::FragmentId;
    use crate::paint::{
        Color, DisplayItem, DisplayItemId, ImagePaint, PaintCoordinateSpace, PaintPhase,
    };
    use url::Url;

    fn image_resources(color: Color) -> (ImageResources, ImageResourceId) {
        let mut images = ImageResources::default();
        let id = images
            .insert(
                ImageResourceKey {
                    owner: NodeId::from_u64(1),
                    requested_url: Url::parse("file:///neutral.png").unwrap(),
                    source_snapshot: "neutral.png".into(),
                    source: ImageSource::Element,
                    selection_context: ImageSelectionContext::default(),
                },
                DecodedImage::from_pixels(1, 1, vec![color]).unwrap(),
                ImageLimits::default(),
            )
            .unwrap();
        (images, id)
    }

    fn image_list(id: ImageResourceId, origin: f32) -> DisplayList {
        let viewport = PhysicalSize {
            width: 160.0,
            height: 160.0,
        };
        let bounds = PhysicalRect::new(origin, 0.0, 160.0, 640.0);
        DisplayList::from_items(
            DomRevision::default(),
            viewport,
            vec![DisplayItem {
                id: DisplayItemId {
                    source: None,
                    fragment_hint: 0,
                    phase: PaintPhase::Content,
                    ordinal: 0,
                },
                fragment: FragmentId::from_index(0),
                source: None,
                bounds,
                coordinate_space: PaintCoordinateSpace::Document,
                command: DisplayCommand::Image(ImagePaint {
                    resource: id,
                    destination: bounds,
                    source: PhysicalRect::new(0.0, 0.0, 1.0, 1.0),
                    interpolate: false,
                    content_revision: None,
                }),
            }],
        )
    }

    #[test]
    fn retained_layer_identity_refuses_signed_zero_and_same_id_replacement() {
        let (images, id) = image_resources(Color::WHITE);
        let (replacement, same_id) = image_resources(Color::BLACK);
        assert_eq!(
            id, same_id,
            "independent resource stores allocate equal ids"
        );
        let list = image_list(id, 0.0);
        assert_eq!(
            list,
            image_list(id, -0.0),
            "ordinary equality ignores signed zero"
        );
        assert!(!same_list(&list, &image_list(id, -0.0)));
        assert!(same_list(&list, &list.clone()));
        let captured = ReuseSources::capture(&list, &images, Some((3, 4))).unwrap();
        assert!(captured.matches(&images.clone(), Some((3, 4))));
        assert!(!captured.matches(&replacement, Some((3, 4))));
        assert!(!captured.matches(&images, Some((3, 5))));
        assert!(!captured.matches(&images, None));
        assert!(ReuseSources::capture(&list, &ImageResources::default(), Some((3, 4))).is_none());
    }
}
