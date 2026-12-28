#![cfg(all(feature = "lazy-glyphs", target_os = "linux"))]

use fontdue::{Font, FontSettings};

#[test]
fn all_installed_glyphs_preserve_metrics_raster_and_outline_cap() {
    // Public platform fonts, independently decoded through the original eager
    // constructor and the candidate demand constructor. No proprietary files.
    let liberation = [
        "/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
    ]
    .iter()
    .copied()
    .find(|path| std::path::Path::new(path).is_file())
    .expect("installed Liberation Sans");
    for file in [
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Oblique.ttf",
        liberation,
    ] {
        let bytes = std::fs::read(file).expect(file);
        let settings = FontSettings {
            load_substitutions: false,
            ..FontSettings::default()
        };
        let eager = Font::from_bytes(bytes.as_slice(), settings).unwrap();
        let demand = Font::from_bytes_lazy(bytes.as_slice(), settings).unwrap();
        assert_eq!(eager.glyph_count(), demand.glyph_count());
        assert_eq!(eager.chars(), demand.chars());
        assert_eq!(eager.name(), demand.name());
        let (resident, supported) = demand.lazy_outline_counts().unwrap();
        assert_eq!(resident, 0);
        assert!(supported > 1000);
        for index in 0..demand.glyph_count() {
            for size in [7.25, 16.0, 31.5] {
                let expected = eager.metrics_indexed(index, size);
                assert_eq!(
                    demand.advance_width_indexed(index, size).to_bits(),
                    expected.advance_width.to_bits(),
                    "{file} {index} {size}"
                );
            }
        }
        assert_eq!(
            demand.lazy_outline_counts(),
            Some((0, supported)),
            "advance-only never compiles an outline"
        );
        // Race first demand on the very same immutable cell.
        let index = eager.lookup_glyph_index('A');
        let expected = eager.rasterize_indexed(index, 16.0);
        std::thread::scope(|scope| {
            let results: Vec<_> =
                (0..8).map(|_| scope.spawn(|| demand.rasterize_indexed(index, 16.0))).collect();
            for result in results {
                assert_eq!(result.join().unwrap(), expected);
            }
        });
        assert_eq!(demand.lazy_outline_counts(), Some((1, supported)));
        for index in 0..demand.glyph_count() {
            for size in [7.25, 16.0, 31.5] {
                assert_eq!(
                    demand.metrics_indexed(index, size),
                    eager.metrics_indexed(index, size),
                    "{file} {index} metrics"
                );
                assert_eq!(
                    demand.rasterize_indexed(index, size),
                    eager.rasterize_indexed(index, size),
                    "{file} {index} pixels"
                );
            }
            assert_eq!(
                demand.rasterize_indexed_subpixel(index, 13.5),
                eager.rasterize_indexed_subpixel(index, 13.5),
                "{file} {index} subpixel"
            );
        }
        assert_eq!(demand.lazy_outline_counts(), Some((supported.min(2048), supported)));
        // Clone shares the exact demand cache, not another resident copy.
        assert_eq!(demand.clone().lazy_outline_counts(), demand.lazy_outline_counts());
        for character in ['x', '0', 'A', 'é', '中', '🦉'] {
            assert_eq!(demand.metrics(character, 20.0), eager.metrics(character, 20.0));
            assert_eq!(demand.rasterize(character, 20.0), eager.rasterize(character, 20.0));
        }
        eprintln!(
            "{file} glyphs={} mapped={} resident={}",
            demand.glyph_count(),
            supported,
            supported.min(2048)
        );
    }
}
