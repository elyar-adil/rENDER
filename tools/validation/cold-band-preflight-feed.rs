//! Local measurement-only cold band profile.
use super::*;
use crate::layout::{PhysicalPoint, PhysicalSize, SimpleTextMeasurer};
use crate::paint::{
    CompositorCache, CpuRasterizer, FontInstanceId, GlyphId, GlyphMask, GlyphMaskProvider,
    NoRasterCancellation, PaintScene, RasterRequest, ReferenceTextShaper, Surface,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

struct RealMasks {
    font: fontdue::Font,
    cache: Mutex<HashMap<(FontInstanceId, GlyphId, u32), Arc<GlyphMask>>>,
}
impl RealMasks {
    fn load() -> Self {
        let path = std::env::var_os("RENDER_GRID_PROFILE_FONT").expect("explicit neutral font");
        Self {
            font: fontdue::Font::from_bytes(
                std::fs::read(path).expect("font"),
                fontdue::FontSettings::default(),
            )
            .expect("font"),
            cache: Mutex::new(HashMap::new()),
        }
    }
}
impl GlyphMaskProvider for RealMasks {
    fn mask(&self, font: FontInstanceId, glyph: GlyphId, size: f32) -> Option<GlyphMask> {
        self.shared_mask(font, glyph, size)
            .map(|mask| mask.as_ref().clone())
    }
    // CANDIDATE_ONLY_BEGIN
    fn cached_mask_for_parallel(&self, font: FontInstanceId, glyph: GlyphId, size: f32) -> Option<Arc<GlyphMask>> {
        self.cache.lock().ok()?.get(&(font, glyph, size.to_bits())).map(Arc::clone)
    }
    // CANDIDATE_ONLY_END
    fn shared_mask(
        &self,
        font: FontInstanceId,
        glyph: GlyphId,
        size: f32,
    ) -> Option<Arc<GlyphMask>> {
        let key = (font, glyph, size.to_bits());
        let mut cache = self.cache.lock().unwrap();
        if let Some(mask) = cache.get(&key) {
            return Some(Arc::clone(mask));
        }
        let (metrics, coverage) = self.font.rasterize(char::from_u32(glyph.0)?, size);
        let mask = Arc::new(GlyphMask {
            width: u32::try_from(metrics.width).ok()?,
            height: u32::try_from(metrics.height).ok()?,
            left: metrics.xmin,
            top: metrics
                .ymin
                .checked_add(i32::try_from(metrics.height).ok()?)?,
            coverage,
        });
        cache.insert(key, Arc::clone(&mask));
        Some(mask)
    }
}
#[test]
#[ignore = "local cold band input attribution only"]
fn cold_band_input_attribution() {
    let font = RealMasks::load();
    let out = std::path::PathBuf::from(std::env::var_os("COLD_BAND_RAW_DIR").expect("raw evidence"));
    let css = "*{box-sizing:border-box}html,body{margin:0;background:#f8f9fb;color:#243046;font:14px sans-serif}
        .feed{max-width:1100px;margin:auto;padding:12px}
        .row{min-height:92px;margin:8px 0;padding:12px;background:white;border:1px solid #e2e6eb}
        h2{margin:0 0 6px;font-size:18px} p{margin:2px 0}
        .gradient .row{background:linear-gradient(37deg,#edf4ff,#bcd1e8)}
        .meta{color:#64768c;font-size:12px}";
    let rows = (0..160).map(|i| format!("<article class=row><h2>Project report {i}</h2><p>New activity and ordinary updates for the next release.</p><p class=meta>Design review and documentation</p></article>")).collect::<String>();
    for (name, class) in [("text-feed", ""), ("gradient-feed", "gradient")] {
        let html = format!("<!doctype html><style>{css}</style><main class='feed {class}'>{rows}</main>");
        for dpr in [1.0, 2.0] {
            eprintln!("PREFETCH_PAGE_BEGIN case={name} dpr={dpr}");
            let document = Document::parse(&html);
            let mut options = DocumentRenderOptions::default();
            options.layout.viewport = PhysicalSize { width: 1280.0, height: 800.0 };
            options.device_scale = dpr;
            let started = std::time::Instant::now();
            let rendered = document.render(options, DocumentBackends {
                text_measurer: &SimpleTextMeasurer,
                text_shaper: &ReferenceTextShaper,
                glyph_masks: &font,
                font_face_installer: None,
            });
            eprintln!("PREFETCH_PAGE_RESULT case={name} dpr={dpr} wall_us={} items={} layout_us={} raster_us={} layout_diag={} raster_diag={}",
                started.elapsed().as_micros(), rendered.display.list.items().len(),
                rendered.stage_timings.layout, rendered.stage_timings.raster,
                rendered.layout.diagnostics.len(),rendered.raster.diagnostics.len());
            let list = Arc::new(rendered.display.list.scaled(dpr));
            // Both arms start retained scroll with the exact same warmed immutable glyph masks,
            // as after the document typography has been seen. This is not first navigation.
            for item in list.items() {
                if let crate::paint::DisplayCommand::GlyphRun(run) = &item.command {
                    for glyph in &run.glyphs {
                        assert!(font.shared_mask(run.font, glyph.glyph, run.font_size).is_some());
                    }
                }
            }
            let cache = CompositorCache::from_display_list(Arc::clone(&list),options.raster_background)
                .expect("generic feed is retained");
            let scene = PaintScene::from_shared_display_list(list);
            let mut previous_pairs = 0_u64;
            for offset in [0.0,200.0,960.0,1920.0,3600.0] {
                eprintln!("PREFETCH_FRAME_BEGIN case={name} dpr={dpr} offset={offset}");
                let physical=PhysicalPoint{x:0.0,y:offset*dpr};
                let started=std::time::Instant::now();
                let actual=cache.render(physical,&font,None,Some(&NoRasterCancellation));
                let elapsed=started.elapsed().as_micros();
                let expected=CpuRasterizer.rasterize_request(
                    RasterRequest::new(&scene,options.raster_background,&font)
                        .with_viewport_origin(physical),&NoRasterCancellation).unwrap();
                let differences=actual.surface.pixels().iter().zip(expected.surface.pixels())
                    .filter(|(a,b)|a!=b).count();
                let stats=cache.stats();
                assert_eq!(differences,0,"exact generic feed raw reference");
                assert_eq!(actual.diagnostics,expected.diagnostics);
                // PAIR_COUNTER_BEGIN
                let pairs = stats.parallel_band_pairs;
                // PAIR_COUNTER_END
                let pair_delta = pairs - previous_pairs;
                previous_pairs = pairs;
                eprintln!("PREFETCH_FRAME_END case={name} dpr={dpr} offset={offset} wall_us={elapsed} bands={} cached_bytes={} rasterized={} cached_bands={} evicted={} pair_delta={pair_delta} exact_pixels={differences}", stats.last_frame_bands, stats.cached_bytes, stats.bands_rasterized, stats.cached_bands, stats.evicted_bands);
                use std::io::Write;
                let file = std::fs::File::create(out.join(format!("{name}-{dpr}-{offset}.rgba"))).unwrap();
                let mut writer = std::io::BufWriter::new(file);
                for pixel in actual.surface.pixels() {
                    writer.write_all(&[pixel.red,pixel.green,pixel.blue,pixel.alpha]).unwrap();
                }
                writer.flush().unwrap();
            }
        }
    }
}
