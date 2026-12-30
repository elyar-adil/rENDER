use super::*;

fn frozen_clip_coverage(clip: &ClipRegion, x: f32, y: f32) -> f32 {
    if let Some(rect) = RectCellClip::of(clip) {
        let cell_x = x.floor();
        let cell_y = y.floor();
        return if cell_x >= rect.left
            && cell_x < rect.right
            && cell_y >= rect.top
            && cell_y < rect.bottom
        {
            1.0
        } else {
            0.0
        };
    }
    let mut covered = 0;
    for sample_y in CELL_SAMPLES {
        for sample_x in CELL_SAMPLES {
            let point = PhysicalPoint {
                x: x.floor() + sample_x,
                y: y.floor() + sample_y,
            };
            if clip.shapes[..clip.shape_count]
                .iter()
                .all(|shape| clip_shape_contains(*shape, point))
            {
                covered += 1;
            }
        }
    }
    u32_to_f32(covered) / 16.0
}

#[test]
fn prepared_clip_matches_frozen_subpixel_samples() {
    let mut count = 0;
    for base in [-20.0, 0.0, 2_097_149.0, 4_194_301.0, 8_388_603.0] {
        for offset in [0.0, 0.125, 0.375, 0.75] {
            for radius in [0.0, 0.25, 5.0, 70.0] {
                let rect = PhysicalRect::new(base + offset, base + 0.375, 28.5, 20.25);
                let rounded = ClipShape::RoundedRect {
                    rect,
                    radii: CornerRadii {
                        top_left: radius,
                        top_right: radius * 0.5,
                        bottom_right: radius * 0.2,
                        bottom_left: radius * 2.0,
                    },
                };
                let rect2 = PhysicalRect::new(base + 2.25, base + 1.875, 22.5, 19.25);
                let outer = ClipShape::Rect(rect);
                let inner = ClipShape::RoundedRect {
                    rect: rect2,
                    radii: CornerRadii {
                        top_left: radius * 0.2,
                        top_right: radius * 2.0,
                        bottom_right: radius * 1.2,
                        bottom_left: radius * 0.5,
                    },
                };
                let polygon = ClipShape::polygon(
                    [
                        PhysicalPoint {
                            x: base + 2.0,
                            y: base + 2.0,
                        },
                        PhysicalPoint {
                            x: base + 26.0,
                            y: base + 5.0,
                        },
                        PhysicalPoint {
                            x: base + 21.0,
                            y: base + 19.0,
                        },
                        PhysicalPoint {
                            x: base + 7.0,
                            y: base + 17.0,
                        },
                    ],
                    ClipFillRule::EvenOdd,
                );
                let circle = ClipShape::Circle {
                    center: PhysicalPoint {
                        x: base + 13.0,
                        y: base + 9.0,
                    },
                    radius: 10.5,
                };
                let ellipse = ClipShape::Ellipse {
                    center: PhysicalPoint {
                        x: base + 13.0,
                        y: base + 9.0,
                    },
                    radii: PhysicalSize {
                        width: 11.5,
                        height: 7.25,
                    },
                };
                for shapes in [
                    vec![outer, rounded],
                    vec![rounded, inner],
                    vec![outer, rounded, inner, polygon],
                    vec![rounded, inner, circle],
                    vec![outer, rounded, ellipse],
                    vec![rounded; 18],
                ] {
                    let clip = composite_clip_region(&shapes).unwrap();
                    for y in -1..23 {
                        for x in -1..31 {
                            let x = base + x as f32 + 0.5;
                            let y = base + y as f32 + 0.5;
                            assert_eq!(
                                clip_coverage(Some(&clip), x, y),
                                frozen_clip_coverage(&clip, x, y),
                                "{shapes:?} ({x}, {y})"
                            );
                            count += 1;
                        }
                    }
                }
            }
        }
    }
    eprintln!("PREPARED_CLIP_EXACT {count} cells");
}
