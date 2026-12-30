//! Opt-in authored physical-size raster workload (not a website capture).
use super::*;
use crate::dom::{Dom, NodeId};
use crate::image::{ImageLimits, ImageResourceKey, ImageSelectionContext, ImageSource};
use crate::layout::FragmentId;
use crate::paint::display_list::{ImagePaint, PaintPhase};
use std::time::Instant;

#[test]
#[ignore = "representative CPU raster timing and byte parity"]
#[allow(
    clippy::too_many_lines,
    reason = "one deterministic authored fixture and its paired measurement"
)]
fn prepared_clip_retina_raster_bench() {
    let width = 2360.0;
    let height = 1380.0;
    let dom = Dom::new();
    let mut items = Vec::new();
    let mut images = ImageResources::default();
    let image = DecodedImage::from_pixels(
        91,
        67,
        (0..91 * 67)
            .map(|i| {
                Color::rgba(
                    i as u8,
                    (i * 29) as u8,
                    (i * 47) as u8,
                    (128 + i % 128) as u8,
                )
            })
            .collect(),
    )
    .unwrap();
    let resource = images
        .insert(
            ImageResourceKey {
                owner: NodeId::from_u64(1),
                requested_url: url::Url::parse("https://example.test/authored.png").unwrap(),
                source_snapshot: String::new(),
                source: ImageSource::Element,
                selection_context: ImageSelectionContext::default(),
            },
            image,
            ImageLimits::default(),
        )
        .unwrap();
    let mut add = |bounds: PhysicalRect, command: DisplayCommand| {
        let ordinal = items.len() as u32;
        items.push(DisplayItem {
            id: DisplayItemId {
                source: None,
                fragment_hint: 0,
                phase: PaintPhase::Background,
                ordinal,
            },
            fragment: FragmentId::from_index(0),
            source: None,
            bounds,
            coordinate_space: PaintCoordinateSpace::Document,
            command,
        });
    };
    let screen = PhysicalRect::new(0.0, 0.0, width, height);
    add(
        screen,
        DisplayCommand::SolidRect {
            rect: screen,
            color: Color::rgb(245, 246, 248),
        },
    );
    for card in 0..15 {
        let x = 32.125 + (card % 5) as f32 * 463.0;
        let y = 28.375 + (card / 5) as f32 * 450.0;
        let rect = PhysicalRect::new(x, y, 438.5, 418.25);
        let radii = CornerRadii {
            top_left: 26.25,
            top_right: 20.5,
            bottom_right: 24.0,
            bottom_left: 18.5,
        };
        add(
            rect,
            DisplayCommand::BoxShadow(BoxShadowPaint {
                rect,
                offset: PhysicalPoint { x: 1.0, y: 5.0 },
                blur_radius: 15.0,
                spread_radius: 1.0,
                color: Color::rgba(0, 0, 0, 52),
                inset: false,
                radii,
            }),
        );
        add(
            rect,
            DisplayCommand::PushClip(ClipShape::RoundedRect { rect, radii }),
        );
        let inside = PhysicalRect::new(x + 1.5, y + 1.75, 435.5, 414.75);
        add(
            inside,
            DisplayCommand::PushClip(ClipShape::RoundedRect {
                rect: inside,
                radii,
            }),
        );
        add(
            rect,
            DisplayCommand::SolidRect {
                rect,
                color: Color::WHITE,
            },
        );
        for tile in 0..13 {
            let dest = PhysicalRect::new(
                x + 8.75 + (tile % 4) as f32 * 106.5,
                y + 8.125 + (tile / 4) as f32 * 100.75,
                101.125,
                92.625,
            );
            let tile_radii = CornerRadii {
                top_left: 9.5,
                top_right: 8.75,
                bottom_right: 11.25,
                bottom_left: 7.25,
            };
            add(
                dest,
                DisplayCommand::PushClip(ClipShape::RoundedRect {
                    rect: dest,
                    radii: tile_radii,
                }),
            );
            add(
                dest,
                DisplayCommand::Image(ImagePaint {
                    resource,
                    destination: dest,
                    source: PhysicalRect::new(0.0, 0.0, 91.0, 67.0),
                    interpolate: true,
                    content_revision: None,
                }),
            );
            add(dest, DisplayCommand::PopClip);
        }
        add(inside, DisplayCommand::PopClip);
        add(rect, DisplayCommand::PopClip);
    }
    let list = DisplayList::from_items(dom.revision(), PhysicalSize { width, height }, items);
    let mut digest = None;
    let runs = std::env::var("CLIP_BENCH_RUNS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(9);
    let mut times = Vec::new();
    let mut reference = Vec::new();
    for i in 0..runs {
        let origin = PhysicalPoint { x: 0.25, y: 0.375 };
        let start = Instant::now();
        let output = CpuRasterizer.rasterize_viewport_with_images(
            &list,
            Color::WHITE,
            &NoGlyphMasks,
            origin,
            Some(&images),
        );
        times.push(start.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(output.diagnostics, [] as [RasterDiagnostic; 0]);
        let pixels: &[u8] = bytemuck::cast_slice(output.surface.pixels());
        let hash = pixels.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
        });
        if i == 0 {
            digest = Some(hash);
            reference.extend_from_slice(pixels);
            if let Some(path) = std::env::var_os("CLIP_BENCH_RAW") {
                std::fs::write(path, pixels).unwrap();
            }
        } else {
            assert_eq!(Some(hash), digest);
            assert_eq!(pixels, &reference);
        }
    }
    times.sort_by(f64::total_cmp);
    eprintln!(
        "CLIP_BENCH physical={}x{}, items={} images=195 shadows=15 raw_fnv={:x} median_ms={} range={:?}",
        width,
        height,
        list.items().len(),
        digest.unwrap(),
        times[times.len() / 2],
        times
    );
}
