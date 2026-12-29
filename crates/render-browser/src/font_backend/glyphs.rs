//! Keep large installed fonts in sfnt form and rasterize only requested glyphs.
//! The engine's path rasterizer handles quadratic and cubic contours together.

use fontdue::{Font, FontSettings, LineMetrics, Metrics};
use render_core::canvas::OutlinePath;
use render_core::js::canvas::FillRule;
use render_core::paint::polygon_coverage;
use std::sync::Arc;
use ttf_parser::{Face, GlyphId, OutlineBuilder};

pub(super) enum RasterFace {
    Compiled(Arc<Font>),
    Indexed(IndexedFace),
}

pub(super) struct IndexedFace {
    data: Vec<u8>,
    index: u32,
    units: f32,
    lines: [f32; 3],
    advances: Vec<u16>,
    mappings: Vec<(char, u16)>,
    x_height: f32,
}

impl RasterFace {
    pub(super) fn installed(bytes: Vec<u8>, index: u32) -> Option<Arc<Self>> {
        let face = Face::parse(&bytes, index).ok()?;
        if face.number_of_glyphs() < 12_000 {
            // Keep installed small fonts in the same fontdue rasterizer, but
            // defer geometry until glyph paint (or a true outline metric).
            // Large/other paths and untrusted downloaded fonts are unchanged.
            if bytes.len() <= 2 * 1_024 * 1_024 {
                let settings = FontSettings {
                    collection_index: index,
                    load_substitutions: false,
                    ..FontSettings::default()
                };
                return Font::from_bytes_lazy(bytes, settings)
                    .ok()
                    .map(|font| Arc::new(Self::Compiled(Arc::new(font))));
            }
            return super::font_from_bytes(&bytes, index)
                .map(|font| Arc::new(Self::Compiled(font)));
        }
        let mut mappings = Vec::new();
        for table in face.tables().cmap?.subtables {
            table.codepoints(|code| {
                if let Some(ch) = char::from_u32(code)
                    && let Some(glyph) = table.glyph_index(code)
                    && glyph.0 != 0
                    && glyph.0 < face.number_of_glyphs()
                {
                    mappings.push((ch, glyph.0));
                }
            });
        }
        // fontdue visits subtables in file order. The last nonzero mapping wins.
        mappings.reverse();
        mappings.sort_by_key(|pair| pair.0);
        mappings.dedup_by_key(|pair| pair.0);
        mappings.shrink_to_fit();
        let advances = (0..face.number_of_glyphs())
            .map(|id| face.glyph_hor_advance(GlyphId(id)).unwrap_or(0))
            .collect();
        let x_height = mappings
            .binary_search_by_key(&'x', |pair| pair.0)
            .ok()
            .and_then(|pos| face.glyph_bounding_box(GlyphId(mappings[pos].1)))
            .map_or(0.0, |r| f32::from(r.y_max) - f32::from(r.y_min));
        Some(Arc::new(Self::Indexed(IndexedFace {
            units: f32::from(face.units_per_em()),
            lines: [face.ascender(), face.descender(), face.line_gap()].map(f32::from),
            advances,
            mappings,
            x_height,
            data: bytes,
            index,
        })))
    }

    pub(super) fn lookup_glyph_index(&self, ch: char) -> u16 {
        match self {
            Self::Compiled(font) => font.lookup_glyph_index(ch),
            Self::Indexed(font) => font
                .mappings
                .binary_search_by_key(&ch, |pair| pair.0)
                .map_or(0, |i| font.mappings[i].1),
        }
    }

    pub(super) fn horizontal_line_metrics(&self, size: f32) -> Option<LineMetrics> {
        match self {
            Self::Compiled(font) => font.horizontal_line_metrics(size),
            Self::Indexed(font) => {
                let scale = size / font.units;
                let [ascent, descent, gap] = font.lines;
                Some(LineMetrics {
                    ascent: ascent * scale,
                    descent: descent * scale,
                    line_gap: gap * scale,
                    new_line_size: (ascent - descent + gap) * scale,
                })
            }
        }
    }

    pub(super) fn x_height(&self, size: f32) -> f32 {
        match self {
            Self::Compiled(font) => font.metrics('x', size).bounds.height,
            Self::Indexed(font) => font.x_height * (size / font.units),
        }
    }

    pub(super) fn advance_width(&self, ch: char, size: f32) -> f32 {
        self.advance_width_indexed(self.lookup_glyph_index(ch), size)
    }

    pub(super) fn advance_width_indexed(&self, id: u16, size: f32) -> f32 {
        match self {
            Self::Compiled(font) => font.advance_width_indexed(id, size),
            Self::Indexed(font) => f32::from(font.advances[usize::from(id)]) * (size / font.units),
        }
    }

    pub(super) fn lazy_outline_counts(&self) -> Option<(usize, usize)> {
        match self {
            Self::Compiled(font) => font.lazy_outline_counts(),
            Self::Indexed(_) => None,
        }
    }

    #[cfg(test)]
    pub(super) fn metrics(&self, ch: char, size: f32) -> Metrics {
        self.metrics_indexed(self.lookup_glyph_index(ch), size)
    }

    pub(super) fn metrics_indexed(&self, id: u16, size: f32) -> Metrics {
        match self {
            Self::Compiled(font) => font.metrics_indexed(id, size),
            Self::Indexed(font) => Metrics {
                advance_width: f32::from(font.advances[usize::from(id)]) * (size / font.units),
                ..Metrics::default()
            },
        }
    }

    pub(super) fn rasterize(&self, ch: char, size: f32) -> (Metrics, Vec<u8>) {
        self.rasterize_indexed(self.lookup_glyph_index(ch), size)
    }

    pub(super) fn rasterize_indexed(&self, id: u16, size: f32) -> (Metrics, Vec<u8>) {
        match self {
            Self::Compiled(font) => font.rasterize_indexed(id, size),
            Self::Indexed(font) => {
                let metrics = self.metrics_indexed(id, size);
                font.draw(GlyphId(id), size, metrics)
                    .unwrap_or_else(|| (metrics, Vec::new()))
            }
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn name(&self) -> Option<String> {
        match self {
            Self::Compiled(font) => font.name().map(str::to_owned),
            Self::Indexed(font) => {
                let face = Face::parse(&font.data, font.index).ok()?;
                let name = face
                    .names()
                    .into_iter()
                    .find(|n| n.name_id == ttf_parser::name_id::FULL_NAME && n.is_unicode())?;
                String::from_utf16(
                    &name
                        .name
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .copied()
                        .map(u16::from_be_bytes)
                        .collect::<Vec<_>>(),
                )
                .ok()
            }
        }
    }
}

impl IndexedFace {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "Pixel extents are rounded outwards and checked before allocating a mask"
    )]
    fn draw(&self, id: GlyphId, size: f32, mut metrics: Metrics) -> Option<(Metrics, Vec<u8>)> {
        if !size.is_finite() || size <= 0.0 {
            return None;
        }
        let face = Face::parse(&self.data, self.index).ok()?;
        let rect = face.glyph_bounding_box(id)?;
        let scale = f64::from(size / self.units);
        let left = (f64::from(rect.x_min) * scale).floor();
        let top = (f64::from(rect.y_max) * scale).ceil();
        let bottom = (f64::from(rect.y_min) * scale).floor();
        let width = ((f64::from(rect.x_max) * scale).ceil() - left) as u32;
        let height = (top - bottom) as u32;
        if width.checked_mul(height)? > 4_194_304 || width == 0 || height == 0 {
            return None;
        }
        let mut glyph = Contours {
            path: OutlinePath::default(),
            scale,
            left,
            top,
        };
        face.outline_glyph(id, &mut glyph)?;
        let mask = polygon_coverage(&glyph.path.polygons(), FillRule::NonZero, width, height)?;
        metrics.xmin = left as i32;
        metrics.ymin = bottom as i32;
        metrics.width = width as usize;
        metrics.height = height as usize;
        let mut pixels = Vec::with_capacity(metrics.width * metrics.height);
        for y in 0..height {
            for x in 0..width {
                pixels.push((mask.at(x, y) * 255.0).round() as u8);
            }
        }
        Some((metrics, pixels))
    }
}

struct Contours {
    path: OutlinePath,
    scale: f64,
    left: f64,
    top: f64,
}

impl Contours {
    fn point(&self, x: f32, y: f32) -> (f64, f64) {
        (
            f64::from(x) * self.scale - self.left,
            self.top - f64::from(y) * self.scale,
        )
    }
}

impl OutlineBuilder for Contours {
    fn move_to(&mut self, x: f32, y: f32) {
        self.path.move_to(self.point(x, y));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.path.line_to(self.point(x, y));
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.path.quadratic_to(self.point(x1, y1), self.point(x, y));
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.path
            .cubic_to(self.point(x1, y1), self.point(x2, y2), self.point(x, y));
    }
    fn close(&mut self) {
        self.path.close();
    }
}
