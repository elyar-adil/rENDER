//! Shared containing-block predicates for layout and CSSOM View geometry.
//!
//! Resolve these from the computed style, not inline declarations, so a
//! stylesheet, animation or container-query choice has the same meaning to
//! positioned layout and `offsetParent`.

use crate::computed::ComputedStyle;
use crate::properties::{
    Containment, ContentVisibility, Position, TransformList, TypedPropertyValue,
};

#[must_use]
pub fn position(style: Option<&ComputedStyle>) -> Position {
    match style.and_then(|style| style.typed("position")) {
        Some(TypedPropertyValue::Position(position)) => *position,
        _ => Position::Static,
    }
}

/// The containment behavior applied to a principal box. CSS Containment 2
/// makes layout, style and paint containment active for `content-visibility`
/// `auto` and `hidden`, without changing the computed value of `contain`.
/// Hidden skips contents and therefore applies size containment too. Auto's
/// size containment depends on whether contents are skipped; this engine's
/// conservative visible-layout path does not skip offscreen auto contents.
#[must_use]
pub fn effective_containment(style: Option<&ComputedStyle>) -> Containment {
    let mut contain = match style.and_then(|style| style.typed("contain")) {
        Some(TypedPropertyValue::Contain(value)) => *value,
        _ => Containment::default(),
    };
    if let Some(TypedPropertyValue::ContentVisibility(
        visibility @ (ContentVisibility::Auto | ContentVisibility::Hidden),
    )) = style.and_then(|style| style.typed("content-visibility"))
    {
        contain.layout = true;
        contain.style = true;
        contain.paint = true;
        if *visibility == ContentVisibility::Hidden {
            contain.size = true;
            contain.inline_size = false;
        }
    }
    contain
}

/// A principal box can establish both absolute and fixed-position containing
/// blocks even with `position: static` (CSS Position 3 §2.1, CSS Contain 2).
#[must_use]
pub fn establishes_fixed_containing_block(style: Option<&ComputedStyle>) -> bool {
    let Some(style) = style else {
        return false;
    };
    let contain = effective_containment(Some(style));
    if contain.has_layout_containment()
        || contain.has_paint_containment()
        || matches!(style.typed("transform"), Some(TypedPropertyValue::Transform(TransformList(functions))) if !functions.is_empty())
    {
        return true;
    }
    // These additional containing-block creators are not inherited. Use the
    // computed value (including retained keyword/function declarations), not
    // the original rule text. Initial `none` values never create a block.
    let non_none = |name: &str| {
        style.get(name).is_some_and(|value| {
            let value = value.css_text().trim();
            !value.is_empty() && !value.eq_ignore_ascii_case("none")
        })
    };
    if non_none("filter")
        || non_none("backdrop-filter")
        || non_none("perspective")
        || non_none("translate")
        || non_none("rotate")
        || non_none("scale")
        || style
            .get("transform-style")
            .is_some_and(|value| value.css_text().trim().eq_ignore_ascii_case("preserve-3d"))
    {
        return true;
    }
    style.get("will-change").is_some_and(|value| {
        value.css_text().split(',').any(|property| {
            matches!(
                property.trim(),
                "transform"
                    | "perspective"
                    | "filter"
                    | "backdrop-filter"
                    | "translate"
                    | "rotate"
                    | "scale"
            )
        })
    })
}

/// Includes positioned ancestors, which establish an absolute containing block
/// but may not establish a fixed containing block.
#[must_use]
pub fn establishes_absolute_containing_block(style: Option<&ComputedStyle>) -> bool {
    position(style) != Position::Static || establishes_fixed_containing_block(style)
}
