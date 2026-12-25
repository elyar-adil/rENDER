//! Exact integer source-over candidate for opaque destinations only.
//!
//! This is a test-only mathematical and CPU-raster oracle, not a GPU or live
//! renderer. Every individual blend rounds before the next source draw.
//! For 8-bit source/destination channels and source alpha, the numerator is
//! at most 65025. The divisor 255 is odd, so an exact half-integer tie cannot
//! occur. Nearest integer is therefore (numerator + 127) / 255, with bounded
//! integer arithmetic and no hardware blend or floating-point approximation.

use super::{MAX_COMMANDS, clip_to_viewport, viewport_axis};
use render_core::paint::{Color, DisplayCommand, DisplayList};

fn channel_over_opaque(destination: u8, source: u8, alpha: u8) -> u8 {
    let alpha = u32::from(alpha);
    let numerator = u32::from(source) * alpha + u32::from(destination) * (255 - alpha);
    u8::try_from((numerator + 127) / 255).expect("bounded opaque channel")
}

fn over_opaque(destination: Color, source: Color) -> Option<Color> {
    if destination.alpha != u8::MAX {
        return None;
    }
    Some(Color::rgb(
        channel_over_opaque(destination.red, source.red, source.alpha),
        channel_over_opaque(destination.green, source.green, source.alpha),
        channel_over_opaque(destination.blue, source.blue, source.alpha),
    ))
}

/// Scope of the proposed future integer compute raster, not a live dispatch.
/// Alpha rects with full pixel coverage over an opaque background only.
/// Reject all other commands rather than approximating antialiasing, source
/// alpha in images or the transparent-destination source-over denominator.
fn eligible(list: &DisplayList, background: Color) -> bool {
    if background.alpha != u8::MAX || list.items().len() > MAX_COMMANDS {
        return false;
    }
    let Some(width) = viewport_axis(list.viewport.width) else {
        return false;
    };
    let Some(height) = viewport_axis(list.viewport.height) else {
        return false;
    };
    let space = list.items().first().map(|item| item.coordinate_space);
    list.items().iter().all(|item| {
        if Some(item.coordinate_space) != space {
            return false;
        }
        match &item.command {
            DisplayCommand::SolidRect { rect, .. } => {
                item.bounds == *rect && clip_to_viewport(*rect, width, height).is_ok()
            }
            _ => false,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graphics::tests::{item, list};
    use render_core::layout::PhysicalRect;
    use render_core::paint::{
        ClipShape, CpuRasterizer, ImagePaint, ImageResourceId, NoGlyphMasks, PaintCoordinateSpace,
    };

    /// Copy the existing render-core blend formula for one channel exactly
    /// under its opaque destination and opacity=1 preconditions. The real
    /// raster test below independently exercises the actual private blend.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "existing CPU rounding clamps to the complete u8 range"
    )]
    fn cpu_formula(destination: u8, source: u8, alpha: u8) -> (u8, u8) {
        if alpha == u8::MAX {
            return (source, u8::MAX);
        }
        let source_alpha = f32::from(alpha) / 255.0;
        let destination_alpha = f32::from(u8::MAX) / 255.0;
        let output_alpha = source_alpha + destination_alpha * (1.0 - source_alpha);
        let channel = (f32::from(source) * source_alpha
            + f32::from(destination) * destination_alpha * (1.0 - source_alpha))
            / output_alpha;
        (
            channel.round().clamp(0.0, 255.0) as u8,
            (output_alpha * 255.0).round().clamp(0.0, 255.0) as u8,
        )
    }

    #[test]
    fn exhaustive_integer_channel_matches_existing_cpu_formula() {
        let mut combinations = 0u32;
        for alpha in 0..=u8::MAX {
            for source in 0..=u8::MAX {
                for destination in 0..=u8::MAX {
                    let integer = channel_over_opaque(destination, source, alpha);
                    let cpu = cpu_formula(destination, source, alpha);
                    assert_eq!(
                        (integer, 255),
                        cpu,
                        "dst={destination} src={source} alpha={alpha}"
                    );
                    combinations += 1;
                }
            }
        }
        assert_eq!(combinations, 16_777_216);
        eprintln!("ALPHA_CHANNEL_PASS {combinations} exact combinations at opacity=1");
    }

    fn fixture_channel(value: u32) -> u8 {
        u8::try_from(value % 256).expect("fixture channel")
    }

    #[test]
    fn layered_rect_grid_matches_actual_cpu_raster_including_endpoints_and_order() {
        let side = 32u32;
        let mut commands = Vec::new();
        let mut expected = Vec::new();
        for y in 0..side {
            for x in 0..side {
                let index = y * side + x;
                let base = Color::rgb(
                    fixture_channel(index * 71),
                    fixture_channel(index * 17 + 31),
                    fixture_channel(index * 113 + 213),
                );
                let first = Color::rgba(
                    fixture_channel(index * 13 + 16),
                    fixture_channel(index * 43 + 73),
                    fixture_channel(index * 97 + 11),
                    fixture_channel(index),
                );
                let second = Color::rgba(
                    fixture_channel(index * 29 + 255),
                    fixture_channel(index * 17 + 3),
                    fixture_channel(index * 59 + 72),
                    fixture_channel(index * 53 + 127),
                );
                let rect = PhysicalRect::new(
                    f32::from(u16::try_from(x).unwrap()),
                    f32::from(u16::try_from(y).unwrap()),
                    1.0,
                    1.0,
                );
                commands.push(item(rect, base, index * 3));
                commands.push(item(rect, first, index * 3 + 1));
                commands.push(item(rect, second, index * 3 + 2));
                let composed = over_opaque(over_opaque(base, first).unwrap(), second).unwrap();
                expected.push(composed);
            }
        }
        let display = list(32.0, 32.0, commands);
        assert!(eligible(&display, Color::WHITE));
        let actual = CpuRasterizer.rasterize(&display, Color::WHITE, &NoGlyphMasks);
        assert_eq!(
            actual.diagnostics,
            [] as [render_core::paint::RasterDiagnostic; 0]
        );
        assert_eq!(actual.surface.pixels(), expected.as_slice());
        let a = Color::rgba(255, 0, 0, 128);
        let b = Color::rgba(0, 0, 255, 128);
        assert_ne!(
            over_opaque(over_opaque(Color::BLACK, a).unwrap(), b),
            over_opaque(over_opaque(Color::BLACK, b).unwrap(), a)
        );
        assert_eq!(
            over_opaque(Color::WHITE, Color::TRANSPARENT),
            Some(Color::WHITE)
        );
        assert_eq!(over_opaque(Color::WHITE, Color::BLACK), Some(Color::BLACK));
        eprintln!(
            "ALPHA_CPU_RASTER_PASS {} exact pixels and ordered repeated blending",
            expected.len()
        );
    }

    #[test]
    fn alpha_scope_rejects_transparent_backdrop_and_unproved_commands() {
        let rect = PhysicalRect::new(0.0, 0.0, 2.0, 2.0);
        let solid = item(rect, Color::rgba(1, 2, 3, 128), 0);
        assert!(!eligible(
            &list(4.0, 4.0, vec![solid.clone()]),
            Color::TRANSPARENT
        ));
        assert_eq!(over_opaque(Color::TRANSPARENT, Color::WHITE), None);
        let fractional = item(PhysicalRect::new(0.5, 0.0, 2.0, 2.0), Color::WHITE, 1);
        assert!(!eligible(&list(4.0, 4.0, vec![fractional]), Color::WHITE));
        let mut viewport = solid.clone();
        viewport.coordinate_space = PaintCoordinateSpace::Viewport;
        assert!(!eligible(
            &list(4.0, 4.0, vec![solid.clone(), viewport]),
            Color::WHITE
        ));
        #[allow(
            clippy::default_trait_access,
            reason = "the CornerRadii type is not re-exported by render-core"
        )]
        let rounded_clip = DisplayCommand::PushClip(ClipShape::RoundedRect {
            rect,
            radii: Default::default(),
        });
        for command in [
            DisplayCommand::PushClip(ClipShape::Rect(rect)),
            rounded_clip,
            DisplayCommand::PopClip,
            DisplayCommand::Image(ImagePaint {
                resource: ImageResourceId(1),
                source: rect,
                destination: rect,
                interpolate: false,
                content_revision: None,
            }),
            DisplayCommand::PopTransform,
            DisplayCommand::PopStackingContext,
        ] {
            let mut unsupported = solid.clone();
            unsupported.command = command;
            assert!(!eligible(
                &list(4.0, 4.0, vec![solid.clone(), unsupported]),
                Color::WHITE
            ));
        }
    }
}
