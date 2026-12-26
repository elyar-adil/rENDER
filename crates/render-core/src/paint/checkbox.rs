//! Small, device-independent checkbox widget using the existing paint primitives.
//!
//! This is a UA visual, not a platform theme. The ordinary CSS box is left
//! untouched for `appearance: none`, and no new raster or compositor command
//! is required for a native check mark.

use crate::css::computed::ComputedStyle;
use crate::css::properties::{AccentColor, Appearance, BorderStyle, TypedPropertyValue};
use crate::dom::{Dom, NodeId};
use crate::layout::{EdgeSizes, PhysicalPoint, PhysicalRect};

use super::color::{Color, SystemPalette};
use super::display_list::{
    BorderPaint, ClipFillRule, ClipShape, CornerRadii, DisplayCommand, PaintPhase,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
    None,
    Check,
    Indeterminate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CheckboxVisual {
    fill: Color,
    border: Color,
    mark: Mark,
    mark_color: Color,
}

impl CheckboxVisual {
    pub(super) fn from_dom(
        dom: &Dom,
        node: NodeId,
        style: &ComputedStyle,
        palette: SystemPalette,
        current_color: Color,
    ) -> Option<Self> {
        if !dom.is_checkbox(node)
            || !matches!(
                style.typed("appearance"),
                Some(TypedPropertyValue::Appearance(
                    Appearance::Auto | Appearance::Checkbox
                ))
            )
        {
            return None;
        }
        let mark = if dom.input_indeterminate(node) {
            Mark::Indeterminate
        } else if dom.input_checked(node) {
            Mark::Check
        } else {
            Mark::None
        };
        let disabled = dom.is_disabled_form_control(node);
        let active = mark != Mark::None;
        let default_accent = if palette.dark {
            Color::rgb(99, 161, 255)
        } else {
            Color::rgb(0, 104, 215)
        };
        let accent = match style.typed("accent-color") {
            Some(TypedPropertyValue::AccentColor(AccentColor::Color(color))) => over_opaque(
                palette.resolve(color.clone(), current_color),
                palette.canvas,
            ),
            _ => default_accent,
        };
        let outline = if palette.dark {
            Color::rgb(170, 170, 170)
        } else {
            Color::rgb(118, 118, 118)
        };
        let (fill, border) = match (disabled, active, palette.dark) {
            (false, true, _) => (accent, active_outline(accent, palette.canvas, outline)),
            (true, true, false) => (Color::rgb(178, 178, 178), Color::rgb(160, 160, 160)),
            (true, true, true) => (Color::rgb(85, 85, 85), Color::rgb(108, 108, 108)),
            (false, false, false) => (palette.canvas, Color::rgb(118, 118, 118)),
            (false, false, true) => (palette.canvas, Color::rgb(170, 170, 170)),
            (true, false, false) => (Color::rgb(240, 240, 240), Color::rgb(176, 176, 176)),
            (true, false, true) => (Color::rgb(49, 49, 49), Color::rgb(100, 100, 100)),
        };
        Some(Self {
            fill,
            border,
            mark,
            mark_color: contrasting_mark(fill),
        })
    }

    /// Emit a bounded square visual centered within the existing border box.
    /// Layout, hit testing, the surrounding transform and opacity group, and
    /// author clipping remain owned by the principal element fragment.
    pub(super) fn paint(
        self,
        box_rect: PhysicalRect,
        mut emit: impl FnMut(PaintPhase, PhysicalRect, DisplayCommand),
    ) {
        let width = box_rect.size.width;
        let height = box_rect.size.height;
        if !width.is_finite()
            || !height.is_finite()
            || !box_rect.origin.x.is_finite()
            || !box_rect.origin.y.is_finite()
            || width <= 0.0
            || height <= 0.0
        {
            return;
        }
        let side = width.min(height);
        let rect = PhysicalRect::new(
            box_rect.origin.x + (width - side) * 0.5,
            box_rect.origin.y + (height - side) * 0.5,
            side,
            side,
        );
        let radius = side * 0.12;
        let radii = CornerRadii {
            top_left: radius,
            top_right: radius,
            bottom_right: radius,
            bottom_left: radius,
        };
        emit(
            PaintPhase::Background,
            rect,
            DisplayCommand::PushClip(ClipShape::RoundedRect { rect, radii }),
        );
        emit(
            PaintPhase::Background,
            rect,
            DisplayCommand::SolidRect {
                rect,
                color: self.fill,
            },
        );
        emit(PaintPhase::Background, rect, DisplayCommand::PopClip);
        let stroke = (side / 13.0).max(0.5).min(side * 0.2);
        emit(
            PaintPhase::Border,
            rect,
            DisplayCommand::Border(BorderPaint {
                rect,
                widths: EdgeSizes {
                    top: stroke,
                    right: stroke,
                    bottom: stroke,
                    left: stroke,
                },
                colors: [self.border; 4],
                styles: [BorderStyle::Solid; 4],
                radii,
            }),
        );
        self.paint_mark(rect, side, &mut emit);
    }

    fn paint_mark(
        self,
        rect: PhysicalRect,
        side: f32,
        emit: &mut impl FnMut(PaintPhase, PhysicalRect, DisplayCommand),
    ) {
        match self.mark {
            Mark::None => {}
            Mark::Indeterminate => {
                let bar = PhysicalRect::new(
                    rect.origin.x + side * 0.22,
                    rect.origin.y + side * 0.43,
                    side * 0.56,
                    side * 0.14,
                );
                emit(
                    PaintPhase::Content,
                    bar,
                    DisplayCommand::SolidRect {
                        rect: bar,
                        color: self.mark_color,
                    },
                );
            }
            Mark::Check => {
                // A six-vertex check polygon in normalized widget coordinates.
                // The existing polygon coverage handles device scale and
                // transforms; no bitmap, font or platform dependency.
                let points = [
                    (0.19, 0.49),
                    (0.30, 0.38),
                    (0.44, 0.52),
                    (0.72, 0.24),
                    (0.83, 0.35),
                    (0.44, 0.74),
                ]
                .map(|(x, y)| PhysicalPoint {
                    x: rect.origin.x + side * x,
                    y: rect.origin.y + side * y,
                });
                emit(
                    PaintPhase::Content,
                    rect,
                    DisplayCommand::PushClip(ClipShape::polygon(points, ClipFillRule::NonZero)),
                );
                emit(
                    PaintPhase::Content,
                    rect,
                    DisplayCommand::SolidRect {
                        rect,
                        color: self.mark_color,
                    },
                );
                emit(PaintPhase::Content, rect, DisplayCommand::PopClip);
            }
        }
    }
}

/// Resolve translucent authored accent colors onto the UA's widget canvas.
fn over_opaque(accent: Color, canvas: Color) -> Color {
    fn component(foreground: u8, background: u8, alpha: u8) -> u8 {
        let alpha = u16::from(alpha);
        let value =
            (u16::from(foreground) * alpha + u16::from(background) * (255 - alpha) + 127) / 255;
        u8::try_from(value).unwrap_or(255)
    }
    Color::rgb(
        component(accent.red, canvas.red, accent.alpha),
        component(accent.green, canvas.green, accent.alpha),
        component(accent.blue, canvas.blue, accent.alpha),
    )
}

fn relative_luminance(color: Color) -> f32 {
    fn linear(channel: u8) -> f32 {
        let value = f32::from(channel) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * linear(color.red) + 0.7152 * linear(color.green) + 0.0722 * linear(color.blue)
}

/// Select black or white by relative luminance for a high contrast mark.
fn contrasting_mark(fill: Color) -> Color {
    if relative_luminance(fill) > 0.179 {
        Color::BLACK
    } else {
        Color::WHITE
    }
}

/// Retain the author's accent fill, but keep an ordinary high-contrast
/// outline when that fill would disappear into the widget canvas.
fn active_outline(accent: Color, canvas: Color, fallback: Color) -> Color {
    let accent_luminance = relative_luminance(accent);
    let canvas_luminance = relative_luminance(canvas);
    let contrast = (accent_luminance.max(canvas_luminance) + 0.05)
        / (accent_luminance.min(canvas_luminance) + 0.05);
    if contrast < 3.0 { fallback } else { accent }
}

#[cfg(test)]
mod tests {
    use super::{Color, active_outline, contrasting_mark, over_opaque};

    #[test]
    fn widget_mark_uses_contrast_and_translucent_accents_use_canvas() {
        assert_eq!(contrasting_mark(Color::WHITE), Color::BLACK);
        assert_eq!(contrasting_mark(Color::BLACK), Color::WHITE);
        assert_eq!(contrasting_mark(Color::rgb(0, 104, 215)), Color::WHITE);
        let outline = Color::rgb(118, 118, 118);
        assert_eq!(active_outline(Color::WHITE, Color::WHITE, outline), outline);
        assert_eq!(
            active_outline(Color::rgb(0, 104, 215), Color::WHITE, outline),
            Color::rgb(0, 104, 215)
        );
        assert_eq!(
            over_opaque(Color::rgba(255, 0, 0, 128), Color::WHITE),
            Color::rgb(255, 127, 127)
        );
    }
}
