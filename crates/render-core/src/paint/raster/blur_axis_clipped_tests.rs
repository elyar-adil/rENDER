//! Generic bit-level regression oracle for clipped Gaussian taps.

use super::blur_axis;

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "the kernel radius and image dimensions are bounded"
)]
fn original_blur_axis(
    source: &[[f32; 4]],
    width: u32,
    height: u32,
    sigma: f32,
    horizontal: bool,
) -> Vec<[f32; 4]> {
    let radius = (sigma * 3.0).ceil().clamp(1.0, 64.0) as i32;
    let mut weights = Vec::with_capacity((radius * 2 + 1) as usize);
    let mut total = 0.0_f32;
    for offset in -radius..=radius {
        let weight = (-(offset as f32).powi(2) / (2.0 * sigma * sigma)).exp();
        weights.push(weight);
        total += weight;
    }
    for weight in &mut weights {
        *weight /= total;
    }
    let mut output = vec![[0.0_f32; 4]; source.len()];
    for y in 0..height as i32 {
        for x in 0..width as i32 {
            let mut sum = [0.0_f32; 4];
            for (index, offset) in (-radius..=radius).enumerate() {
                let (sample_x, sample_y) = if horizontal {
                    (x + offset, y)
                } else {
                    (x, y + offset)
                };
                if sample_x < 0
                    || sample_y < 0
                    || sample_x >= width as i32
                    || sample_y >= height as i32
                {
                    continue;
                }
                let pixel = source[sample_y as usize * width as usize + sample_x as usize];
                for channel in 0..4 {
                    sum[channel] += pixel[channel] * weights[index];
                }
            }
            output[y as usize * width as usize + x as usize] = sum;
        }
    }
    output
}

fn assert_axis_equal(source: &[[f32; 4]], width: u32, height: u32, sigma: f32) {
    for horizontal in [true, false] {
        let actual = blur_axis(source, width, height, sigma, horizontal);
        let expected = original_blur_axis(source, width, height, sigma, horizontal);
        assert_eq!(actual.len(), expected.len());
        for (index, (actual, expected)) in actual.iter().zip(&expected).enumerate() {
            assert_eq!(
                actual.map(f32::to_bits),
                expected.map(f32::to_bits),
                "{width}x{height} sigma={sigma} horizontal={horizontal} index={index}"
            );
        }
    }
}

#[test]
fn clipped_taps_match_original_at_every_edge_and_kernel_radius() {
    for (width, height) in [(1, 1), (1, 19), (17, 1), (2, 3), (9, 7), (67, 9), (5, 71)] {
        let source: Vec<_> = (0..width * height)
            .map(|i| {
                let a = f32::from(u8::try_from(i % 255).unwrap()) / 255.0;
                [a, 1.0 - a, a * 0.37, a * 0.63]
            })
            .collect();
        for sigma in [0.05, 0.125, 0.333, 1.0, 2.25, 5.5, 21.33, 64.0] {
            assert_axis_equal(&source, width, height, sigma);
        }
    }
}

#[test]
fn clipped_taps_preserve_empty_dimensions_and_nonfinite_sigma() {
    let source = [[0.0, -0.0, f32::MIN_POSITIVE, 1.0]; 12];
    for sigma in [
        -f32::MAX,
        -0.0,
        0.0,
        f32::MIN_POSITIVE,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
    ] {
        assert_axis_equal(&source, 4, 3, sigma);
        assert_axis_equal(&[], 0, 0, sigma);
        assert_axis_equal(&[], 0, 4, sigma);
        assert_axis_equal(&[], 4, 0, sigma);
    }
}

#[test]
fn clipped_taps_preserve_zero_and_nonfinite_channel_operations() {
    let source = [
        [0.0, -0.0, 0.0, -0.0],
        [f32::INFINITY, f32::NEG_INFINITY, 0.0, 1.0],
        [f32::MIN_POSITIVE, f32::MAX, -f32::MAX, 0.0],
        [f32::NAN, 0.0, 1.0, -0.0],
        [0.125, 0.375, 0.625, 0.875],
        [1.0, 0.25, 0.5, 0.75],
    ];
    for sigma in [0.05, 0.5, 3.0, 64.0] {
        assert_axis_equal(&source, 3, 2, sigma);
    }
}
