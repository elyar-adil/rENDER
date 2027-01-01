#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    clippy::if_not_else,
    clippy::manual_let_else,
    clippy::map_unwrap_or,
    clippy::match_same_arms,
    clippy::needless_ifs,
    clippy::too_many_lines,
    clippy::wrong_self_convention
)]

use crate::JsError;
use crate::JsValue;
use crate::ObjectId;
use crate::runtime::JsRuntime;
use crate::runtime::builtins::dom::canonical_property_name;
use crate::runtime::builtins::dom_exception::DomExceptionName;
use crate::runtime::convert::required_argument;
use crate::value::ComputedPseudo;
use crate::value::CssomRuleCache;
use crate::value::NativeFunction;
use crate::value::ObjectHost;
use render_css::cascade::expand_shorthand;
use render_css::computed::ComputedStyle;
use render_css::computed::PropertyRegistry;
use render_css::cssom::{single_rule, split_rule_list};
use render_css::pseudo::PseudoElement;
use render_css::pseudo::style_source;
use render_css::stylesheet::parse_declaration_list;
use render_css::supports::{cssom_property_name_supported, cssom_value_supported};
use render_dom::Dom;
use render_dom::DomError;
use render_dom::NodeId;
use std::sync::{Arc, OnceLock};

const MAX_CACHED_CSSOM_BYTES: usize = 512 * 1024;
const MAX_CACHED_CSSOM_RULES: usize = 8192;

// At most one inline declaration block can be retained by a runtime, and
// very large style attributes always use the uncached path. This cap bounds
// duplicated source/value storage independently of document/node count.
const MAX_CACHED_INLINE_CSSOM_BYTES: usize = 16 * 1024;
const MAX_CACHED_INLINE_CSSOM_DECLARATIONS: usize = 128;

pub(in crate::runtime) struct InlineCssomCache {
    node: NodeId,
    source: String,
    declarations: Vec<(String, String, bool)>,
}

impl std::fmt::Debug for InlineCssomCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InlineCssomCache")
            .field("node", &self.node)
            .field("source_bytes", &self.source.len())
            .field("declaration_count", &self.declarations.len())
            .finish_non_exhaustive()
    }
}

/// Canonicalize aliased property names and collapse declarations of the same
/// property the way CSSOM's declaration block does: an important declaration
/// beats a normal one, and among equal importance the later declaration wins.
fn normalize_declarations(
    declarations: Vec<(String, String, bool)>,
) -> Vec<(String, String, bool)> {
    let mut normalized: Vec<(String, String, bool)> = Vec::with_capacity(declarations.len());
    for (name, value, important) in declarations {
        let name = cssom_property_name(&name);
        if !cssom_value_supported(&name, &value) {
            continue;
        }
        if name == "contain-intrinsic-size" {
            let expanded = expand_shorthand(&name, &value);
            if !expanded.is_empty() {
                for (longhand, value) in expanded {
                    insert_normalized_declaration(&mut normalized, longhand, value, important);
                }
                continue;
            }
            // Keep pending substitution as a shorthand until the cascade can
            // resolve its custom property, rather than expanding invalid text.
        }
        let value = if is_intrinsic_size_member(&name) {
            canonical_intrinsic_declaration(&name, &value)
        } else if is_scrollbar_declaration(&name) {
            canonical_scrollbar_declaration(&name, &value)
        } else {
            value
        };
        insert_normalized_declaration(&mut normalized, name, value, important);
    }
    normalized
}

fn insert_normalized_declaration(
    normalized: &mut Vec<(String, String, bool)>,
    name: String,
    value: String,
    important: bool,
) {
    if let Some(existing) = normalized
        .iter_mut()
        .find(|(existing, _, _)| *existing == name)
    {
        if !existing.2 || important {
            existing.1 = value;
            existing.2 = important;
        }
    } else {
        normalized.push((name, value, important));
    }
}

/// Ordinary property names are ASCII case-insensitive; custom properties
/// retain their precise spelling, including case.
fn is_intrinsic_size_member(property: &str) -> bool {
    matches!(
        property,
        "contain-intrinsic-size"
            | "contain-intrinsic-width"
            | "contain-intrinsic-height"
            | "contain-intrinsic-inline-size"
            | "contain-intrinsic-block-size"
    )
}

fn canonical_intrinsic_declaration(property: &str, text: &str) -> String {
    if !is_intrinsic_size_member(property) {
        return text.to_owned();
    }
    if property == "contain-intrinsic-size" {
        let values = expand_shorthand(property, text)
            .into_iter()
            .map(|(_, value)| value)
            .collect::<Vec<_>>();
        return serialize_shorthand(property, &values).unwrap_or_else(|| text.to_owned());
    }
    render_css::properties::parse_typed_property(property, text)
        .and_then(Result::ok)
        .map_or_else(|| text.to_owned(), |typed| typed.to_css())
}

fn is_scrollbar_declaration(property: &str) -> bool {
    matches!(
        property,
        "scrollbar-gutter" | "scrollbar-width" | "overflow-clip-margin"
    )
}

/// Canonical specified keyword order follows the actual typed grammar, not a
/// textual substitution. CSS-wide keywords and pending `var()` keep their text.
fn canonical_scrollbar_declaration(property: &str, text: &str) -> String {
    render_css::properties::parse_typed_property(property, text)
        .and_then(Result::ok)
        .map_or_else(|| text.to_owned(), |typed| typed.to_css())
}

fn cssom_property_name(name: &str) -> String {
    if name.starts_with("--") {
        name.to_owned()
    } else {
        canonical_property_name(&name.to_ascii_lowercase())
    }
}

/// Only resolve units whose bases are actually available to the CSSOM
/// style snapshot. In particular, `cqw` is not automatically the viewport
/// size when the actual page may have a query container.
fn length_has_independent_cssom_metrics(length: &render_css::properties::LengthPercentage) -> bool {
    use render_css::properties::{CalcNode, CalcValue, LengthPercentage, LengthUnit};
    fn known_unit(unit: LengthUnit) -> bool {
        matches!(
            unit,
            LengthUnit::Px
                | LengthUnit::Cm
                | LengthUnit::Mm
                | LengthUnit::Q
                | LengthUnit::In
                | LengthUnit::Pt
                | LengthUnit::Pc
                | LengthUnit::Em
                | LengthUnit::Rem
                | LengthUnit::Vw
                | LengthUnit::Vh
                | LengthUnit::Vmin
                | LengthUnit::Vmax
                | LengthUnit::Svw
                | LengthUnit::Svh
                | LengthUnit::Svmin
                | LengthUnit::Svmax
                | LengthUnit::Lvw
                | LengthUnit::Lvh
                | LengthUnit::Lvmin
                | LengthUnit::Lvmax
                | LengthUnit::Dvw
                | LengthUnit::Dvh
                | LengthUnit::Dvmin
                | LengthUnit::Dvmax
        )
    }
    fn known_calc(node: &CalcNode) -> bool {
        match node {
            CalcNode::Value(CalcValue::Number(_)) => true,
            CalcNode::Value(CalcValue::Length(length)) => known_unit(length.unit),
            CalcNode::Value(CalcValue::Percentage(_)) => false,
            CalcNode::Parentheses(node) => known_calc(node),
            CalcNode::Sum { first, rest } => {
                known_calc(first) && rest.iter().all(|(_, n)| known_calc(n))
            }
            CalcNode::Product { first, rest } => {
                known_calc(first) && rest.iter().all(|(_, n)| known_calc(n))
            }
            CalcNode::Min(nodes) | CalcNode::Max(nodes) => nodes.iter().all(known_calc),
            CalcNode::Clamp {
                minimum,
                preferred,
                maximum,
            } => known_calc(minimum) && known_calc(preferred) && known_calc(maximum),
        }
    }
    match length {
        LengthPercentage::Zero => true,
        LengthPercentage::Length(length) => known_unit(length.unit),
        LengthPercentage::Percentage(_) => false,
        LengthPercentage::Calculation(calc) => known_calc(&calc.expression),
    }
}

impl JsRuntime {
    pub(in crate::runtime) fn dispatch_style_native(
        &mut self,
        dom: &mut Dom,
        function: NativeFunction,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        match function {
            NativeFunction::StyleGetProperty => self.style_get_property(dom, receiver, arguments),
            NativeFunction::StyleGetPropertyPriority => {
                self.style_get_property_priority(dom, receiver, arguments)
            }
            NativeFunction::StyleSetProperty => self.style_set_property(dom, receiver, arguments),
            NativeFunction::StyleRemoveProperty => {
                self.style_remove_property(dom, receiver, arguments)
            }
            NativeFunction::StyleItem => self.style_item(dom, receiver, arguments),
            NativeFunction::StyleSheetInsertRule => {
                self.style_sheet_insert_rule(dom, receiver, arguments)
            }
            NativeFunction::StyleSheetDeleteRule => {
                self.style_sheet_delete_rule(dom, receiver, arguments)
            }
            NativeFunction::StyleSheetReplaceSync => {
                self.style_sheet_replace_sync(dom, receiver, arguments)
            }
            NativeFunction::StyleSheetReplace => self.style_sheet_replace(dom, receiver, arguments),
            NativeFunction::CssRuleListItem => self.css_rule_list_item(dom, receiver, arguments),
            NativeFunction::StyleSheetListItem => {
                self.style_sheet_list_item(dom, receiver, arguments)
            }
            other => self.dispatch_observers_native(dom, other, receiver, arguments),
        }
    }
}

/// The `CSSRule.type` constant for a top-level rule's text (CSSOM §6.3):
/// at-rules are recognised by their name, and anything else is a style rule.
pub(in crate::runtime) fn css_rule_type_code(rule: &str) -> f64 {
    match rule.trim_start().to_ascii_lowercase() {
        text if text.starts_with("@import") => 3.0,
        text if text.starts_with("@media") => 4.0,
        text if text.starts_with("@font-face") => 5.0,
        text if text.starts_with("@page") => 6.0,
        text if text.starts_with("@keyframes") || text.starts_with("@-webkit-keyframes") => 7.0,
        text if text.starts_with("@supports") => 12.0,
        text if text.starts_with("@namespace") => 10.0,
        text if text.starts_with('@') => 0.0,
        _ => 1.0,
    }
}

/// The CSSOM interface name for a top-level rule's text (CSSOM §6.3). The
/// numeric type above is the compatibility surface; the interface name is what
/// `rule instanceof CSSStyleRule` and the global constructor table need.
pub(in crate::runtime) fn css_rule_interface(rule: &str) -> &'static str {
    match css_rule_type_code(rule) as u8 {
        3 => "CSSImportRule",
        4 => "CSSMediaRule",
        5 => "CSSFontFaceRule",
        6 => "CSSPageRule",
        7 => "CSSKeyframesRule",
        10 => "CSSNamespaceRule",
        12 => "CSSSupportsRule",
        1 => "CSSStyleRule",
        _ => "CSSRule",
    }
}

/// Whether `rule` is one complete top-level rule: a qualified rule with a
/// closed block, or an at-rule statement ending in `;` (CSS Syntax §5.4).
fn is_complete_rule(rule: &str) -> bool {
    let rule = rule.trim();
    if rule.starts_with('@') {
        return rule.ends_with(';') || (rule.contains('{') && rule.ends_with('}'));
    }
    rule.contains('{') && rule.ends_with('}')
}

/// Members of the `CSSStyleDeclaration` interface that are methods rather
/// than camelCase mirrors of CSS properties; they must never be treated as
/// inline declarations.
pub(in crate::runtime) const STYLE_METHOD_PROPERTIES: [&str; 5] = [
    "getPropertyValue",
    "getPropertyPriority",
    "setProperty",
    "removeProperty",
    "item",
];

/// Parse the second argument of `getComputedStyle`. The legacy single-colon
/// spellings are accepted for compatibility; every other selector is a
/// pseudo-element this engine does not generate, and gets an empty
/// declaration rather than the element's values.
pub(in crate::runtime) fn computed_pseudo_from_text(text: &str) -> ComputedPseudo {
    match text.trim().to_ascii_lowercase().as_str() {
        "" => ComputedPseudo::Element,
        "::before" | ":before" => ComputedPseudo::Before,
        "::after" | ":after" => ComputedPseudo::After,
        _ => ComputedPseudo::Unsupported,
    }
}

/// The longhands a computed shorthand is serialized from. A shorthand the
/// cascade expanded has no stored value of its own, so CSSOM's getter has to
/// put the parts back together. Shorthands whose serialization is not a plain
/// joining of longhands (`border`, `background`, `font`, ...) are deliberately
/// absent and return the inline declaration, or the empty string.
fn shorthand_longhands(property: &str) -> Option<&'static [&'static str]> {
    match property {
        "margin" => Some(&["margin-top", "margin-right", "margin-bottom", "margin-left"]),
        "padding" => Some(&[
            "padding-top",
            "padding-right",
            "padding-bottom",
            "padding-left",
        ]),
        "border-width" => Some(&[
            "border-top-width",
            "border-right-width",
            "border-bottom-width",
            "border-left-width",
        ]),
        "border-style" => Some(&[
            "border-top-style",
            "border-right-style",
            "border-bottom-style",
            "border-left-style",
        ]),
        "border-color" => Some(&[
            "border-top-color",
            "border-right-color",
            "border-bottom-color",
            "border-left-color",
        ]),
        "inset" => Some(&["top", "right", "bottom", "left"]),
        "overflow" => Some(&["overflow-x", "overflow-y"]),
        "contain-intrinsic-size" => Some(&["contain-intrinsic-width", "contain-intrinsic-height"]),
        "gap" => Some(&["row-gap", "column-gap"]),
        "grid-gap" => Some(&["row-gap", "column-gap"]),
        "flex-flow" => Some(&["flex-direction", "flex-wrap"]),
        "flex" => Some(&["flex-grow", "flex-shrink", "flex-basis"]),
        "grid-column" => Some(&["grid-column-start", "grid-column-end"]),
        "grid-row" => Some(&["grid-row-start", "grid-row-end"]),
        "grid-area" => Some(&[
            "grid-row-start",
            "grid-column-start",
            "grid-row-end",
            "grid-column-end",
        ]),
        "columns" => Some(&["column-width", "column-count"]),
        _ => None,
    }
}

/// Serialize longhand values as a CSS shorthand. `values` is in the order
/// [`shorthand_longhands`] returns; only properties that function names reach
/// here.
fn serialize_shorthand(property: &str, values: &[String]) -> Option<String> {
    if values.iter().any(String::is_empty) {
        return None;
    }
    match property {
        "overflow" | "gap" | "grid-gap" | "flex-flow" | "contain-intrinsic-size" => {
            let [first, second] = values else {
                return None;
            };
            Some(if first == second {
                first.clone()
            } else {
                format!("{first} {second}")
            })
        }
        "flex" => Some(values.join(" ")),
        "grid-column" | "grid-row" => {
            let [start, end] = values else {
                return None;
            };
            let start = start.trim();
            let end = end.trim();
            Some(if end.eq_ignore_ascii_case("auto") {
                start.to_owned()
            } else {
                format!("{start} / {end}")
            })
        }
        "grid-area" => {
            let [row_start, column_start, row_end, column_end] = values else {
                return None;
            };
            let mut parts = [
                row_start.trim(),
                column_start.trim(),
                row_end.trim(),
                column_end.trim(),
            ]
            .to_vec();
            while parts.len() > 1
                && parts
                    .last()
                    .is_some_and(|part| part.eq_ignore_ascii_case("auto"))
            {
                parts.pop();
            }
            Some(parts.join(" / "))
        }
        "columns" => {
            let [width, count] = values else {
                return None;
            };
            if width.eq_ignore_ascii_case("auto") && count.eq_ignore_ascii_case("auto") {
                Some("auto".to_owned())
            } else if width.eq_ignore_ascii_case("auto") {
                Some(count.clone())
            } else if count.eq_ignore_ascii_case("auto") {
                Some(width.clone())
            } else {
                Some(format!("{width} {count}"))
            }
        }
        _ => {
            let [top, right, bottom, left] = values else {
                return None;
            };
            Some(if top == right && right == bottom && bottom == left {
                top.clone()
            } else if top == bottom && right == left {
                format!("{top} {right}")
            } else {
                format!("{top} {right} {bottom} {left}")
            })
        }
    }
}

/// The property registry's initial values, keyed by name. These are the values
/// `getComputedStyle` answers before a page has rendered, and for a property
/// the computed snapshot does not contain. Built once: the registry is
/// immutable and the map is the same for every realm.
fn property_initial_values() -> &'static std::collections::BTreeMap<String, String> {
    static INITIAL: OnceLock<std::collections::BTreeMap<String, String>> = OnceLock::new();
    INITIAL.get_or_init(|| {
        PropertyRegistry::standard_baseline()
            .iter()
            .map(|(name, definition)| {
                // `font-size: medium` is the user's default font size. The
                // engine's root default is 16px (`root_font_size`), and a
                // browser's computed style reports an absolute length, so the
                // pre-render fallback does too.
                let value = if name == "font-size" && definition.initial_value == "medium" {
                    "16px".to_owned()
                } else {
                    definition.initial_value.clone()
                };
                (name.clone(), value)
            })
            .collect()
    })
}

impl JsRuntime {
    /// Declarations of the element's inline `style` attribute, in source order.
    pub(in crate::runtime) fn inline_declarations(
        dom: &Dom,
        node: NodeId,
    ) -> Vec<(String, String, bool)> {
        let Ok(Some(source)) = dom.attribute(node, "style") else {
            return Vec::new();
        };
        Self::parse_inline_css_text(source)
    }

    /// Only expose a cached value when the actual current DOM attribute is
    /// byte-identical. Attribute changes via setAttribute, parser insertion,
    /// removeAttribute or any observer callback cannot expose a stale block.
    pub(in crate::runtime) fn inline_declarations_cached(
        &self,
        dom: &Dom,
        node: NodeId,
    ) -> Vec<(String, String, bool)> {
        let Ok(Some(source)) = dom.attribute(node, "style") else {
            *self.inline_cssom_cache.borrow_mut() = None;
            return Vec::new();
        };
        {
            let cache = self.inline_cssom_cache.borrow();
            if let Some(cache) = cache.as_ref()
                && cache.node == node
                && cache.source == source
            {
                return cache.declarations.clone();
            }
        }
        let declarations = Self::parse_inline_css_text(source);
        self.remember_inline_cssom(node, source, &declarations);
        declarations
    }

    fn inline_cssom_cache_fits(source: &str, declarations: &[(String, String, bool)]) -> bool {
        source.len() <= MAX_CACHED_INLINE_CSSOM_BYTES
            && declarations.len() <= MAX_CACHED_INLINE_CSSOM_DECLARATIONS
    }

    fn remember_inline_cssom(
        &self,
        node: NodeId,
        source: &str,
        declarations: &[(String, String, bool)],
    ) {
        let entry = Self::inline_cssom_cache_fits(source, declarations).then(|| InlineCssomCache {
            node,
            source: source.to_owned(),
            declarations: declarations.to_vec(),
        });
        *self.inline_cssom_cache.borrow_mut() = entry;
    }

    fn parse_inline_css_text(source: &str) -> Vec<(String, String, bool)> {
        normalize_declarations(
            parse_declaration_list(source)
                .0
                .into_iter()
                .map(|declaration| (declaration.name, declaration.value, declaration.important))
                .collect(),
        )
    }

    /// Replacing `cssText` and `Element.style`’s `PutForwards` property use the
    /// same validated declaration-block parser as the inline style reader.
    pub(in crate::runtime) fn replace_inline_css_text(
        &self,
        dom: &mut Dom,
        node: NodeId,
        source: &str,
    ) -> Result<(), DomError> {
        let declarations = Self::parse_inline_css_text(source);
        self.write_inline_declarations(dom, node, &declarations)
    }

    /// Apply the CSSOM set-property algorithm to the element's declaration
    /// block, including the IDL property setters. Invalid assignments must
    /// leave the old declaration, ordering and attribute text untouched.
    pub(in crate::runtime) fn set_inline_property(
        &self,
        dom: &mut Dom,
        node: NodeId,
        name: &str,
        value: &str,
        priority: &str,
    ) -> Result<(), DomError> {
        let name = cssom_property_name(name);
        if !cssom_property_name_supported(&name) {
            return Ok(());
        }
        // Empty CSSOMString means removeProperty, before the priority check.
        if value.is_empty() {
            let mut declarations = self.inline_declarations_cached(dom, node);
            let count = declarations.len();
            declarations.retain(|(existing, _, _)| {
                *existing != name
                    && !(name == "contain-intrinsic-size"
                        && matches!(
                            existing.as_str(),
                            "contain-intrinsic-width" | "contain-intrinsic-height"
                        ))
            });
            if declarations.len() != count {
                self.write_inline_declarations(dom, node, &declarations)?;
            }
            return Ok(());
        }
        let important = priority.eq_ignore_ascii_case("important");
        let value = value.trim();
        if (!priority.is_empty() && !important) || !cssom_value_supported(&name, value) {
            return Ok(());
        }
        let mut declarations = self.inline_declarations_cached(dom, node);
        if name == "contain-intrinsic-size" {
            let expanded = expand_shorthand(&name, value);
            declarations.retain(|(existing, _, _)| {
                !matches!(
                    existing.as_str(),
                    "contain-intrinsic-size"
                        | "contain-intrinsic-width"
                        | "contain-intrinsic-height"
                )
            });
            if expanded.is_empty() {
                declarations.push((name, value.to_owned(), important));
            } else {
                declarations.extend(
                    expanded
                        .into_iter()
                        .map(|(longhand, value)| (longhand, value, important)),
                );
            }
            return self.write_inline_declarations(dom, node, &declarations);
        }
        if is_intrinsic_size_member(&name) {
            let value = canonical_intrinsic_declaration(&name, value);
            declarations.retain(|(existing, _, _)| *existing != name);
            declarations.push((name, value, important));
            return self.write_inline_declarations(dom, node, &declarations);
        }
        let canonical =
            is_scrollbar_declaration(&name).then(|| canonical_scrollbar_declaration(&name, value));
        let value = canonical.as_deref().unwrap_or(value);
        if let Some(existing) = declarations
            .iter_mut()
            .find(|(existing, _, _)| *existing == name)
        {
            if existing.1 == value && existing.2 == important {
                return Ok(());
            }
            value.clone_into(&mut existing.1);
            existing.2 = important;
        } else {
            declarations.push((name, value.to_owned(), important));
        }
        self.write_inline_declarations(dom, node, &declarations)
    }

    /// Serialize already-validated declarations. Do not parse the same
    /// property grammar a second time on each successful setter mutation.
    fn write_inline_declarations(
        &self,
        dom: &mut Dom,
        node: NodeId,
        declarations: &[(String, String, bool)],
    ) -> Result<(), DomError> {
        if declarations.is_empty() {
            dom.remove_attribute(node, "style")?;
            *self.inline_cssom_cache.borrow_mut() = None;
            Ok(())
        } else {
            let source = declarations
                .iter()
                .map(|(name, value, important)| {
                    if *important {
                        format!("{name}: {value} !important;")
                    } else {
                        format!("{name}: {value};")
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            dom.set_attribute(node, "style", &source)?;
            // Setters already grammar-validated each value. Verify an exact
            // syntax-only round trip before reusing that result; unusual
            // comments/implicit EOF closures may change parser serialization.
            // A mismatch discards the cache (the next access fully reparses
            // and validates), never presumes equivalence.
            if Self::inline_cssom_cache_fits(&source, declarations) {
                let parsed = parse_declaration_list(&source).0;
                let exact = parsed.len() == declarations.len()
                    && parsed
                        .iter()
                        .zip(declarations)
                        .all(|(parsed, (name, value, important))| {
                            parsed.name == *name
                                && parsed.value == *value
                                && parsed.important == *important
                        });
                if exact {
                    self.remember_inline_cssom(node, &source, declarations);
                } else {
                    *self.inline_cssom_cache.borrow_mut() = None;
                }
            } else {
                *self.inline_cssom_cache.borrow_mut() = None;
            }
            Ok(())
        }
    }

    /// The computed style of `node` or one of its generated pseudo-elements,
    /// or `None` when the last committed render produced no entry.
    pub(in crate::runtime) fn computed_style_for(
        &self,
        node: NodeId,
        pseudo: ComputedPseudo,
    ) -> Option<&ComputedStyle> {
        match pseudo {
            ComputedPseudo::Element => self.computed_styles.get(&node),
            ComputedPseudo::Before => self
                .computed_styles
                .get(&style_source(node, PseudoElement::Before)),
            ComputedPseudo::After => self
                .computed_styles
                .get(&style_source(node, PseudoElement::After)),
            ComputedPseudo::Unsupported => None,
        }
    }

    /// The property names a computed declaration enumerates, in the order
    /// `length`/`item` expose them.
    ///
    /// A rendered element answers every property the registry defines (the
    /// computed style's own map already includes the shared initial values),
    /// plus any custom or unregistered property the document wrote inline. A
    /// generated pseudo-element enumerates only the style the cascade actually
    /// produced. Before the first render the element's inline names and the
    /// registry's names are the whole answer.
    pub(in crate::runtime) fn computed_style_property_names(
        &mut self,
        dom: &Dom,
        node: NodeId,
        pseudo: ComputedPseudo,
    ) -> Vec<String> {
        if pseudo == ComputedPseudo::Unsupported {
            return Vec::new();
        }
        self.ensure_computed_styles(dom);
        let style = self.computed_style_for(node, pseudo);
        if pseudo != ComputedPseudo::Element && style.is_none() {
            return Vec::new();
        }
        let mut names = match style {
            Some(style) => style
                .property_names()
                .map(std::string::ToString::to_string)
                .collect::<Vec<_>>(),
            None => property_initial_values()
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
        };
        if pseudo == ComputedPseudo::Element {
            for (name, _, _) in Self::inline_declarations(dom, node) {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        names
    }

    /// The value `getComputedStyle(...).getPropertyValue(property)` returns.
    ///
    /// The order is the CSSOM one: the committed cascade's computed value,
    /// then a serialization synthesized from longhands for a shorthand the
    /// cascade expanded, then the element's current inline declaration, then
    /// the registry's initial value. Percentages and `auto` stay computed
    /// values; this method never substitutes a layout used value.
    pub(in crate::runtime) fn computed_property_value(
        &mut self,
        dom: &Dom,
        node: NodeId,
        pseudo: ComputedPseudo,
        property: &str,
    ) -> String {
        let property = cssom_property_name(property);
        if property.is_empty() || pseudo == ComputedPseudo::Unsupported {
            return String::new();
        }
        self.ensure_computed_styles(dom);
        let style = self.computed_style_for(node, pseudo);
        // CSSOM has no useful computed style for a pseudo-element the engine
        // did not generate: the declaration is empty rather than the element's
        // inherited values. `::before`/`::after` styles exist in the snapshot
        // exactly when the cascade produced a box for them.
        if pseudo == ComputedPseudo::Unsupported
            || (pseudo != ComputedPseudo::Element && style.is_none())
        {
            return String::new();
        }
        if is_intrinsic_size_member(&property) {
            if property == "contain-intrinsic-size" {
                let dimensions = ["contain-intrinsic-width", "contain-intrinsic-height"]
                    .into_iter()
                    .map(|name| self.computed_intrinsic_dimension(dom, style, name))
                    .collect::<Option<Vec<_>>>();
                if let Some(dimensions) = dimensions
                    && let Some(value) = serialize_shorthand(&property, &dimensions)
                {
                    return value;
                }
            } else if let Some(value) = self.computed_intrinsic_dimension(dom, style, &property) {
                return value;
            }
        }
        if property == "overflow-clip-margin"
            && let Some(render_css::properties::TypedPropertyValue::OverflowClipMargin(value)) =
                style.and_then(|style| style.typed(&property))
            && length_has_independent_cssom_metrics(&value.offset)
            && let Ok(length) = value
                .offset
                .resolve(&self.computed_length_context(dom, style))
        {
            let mut resolved = value.clone();
            resolved.offset =
                render_css::properties::LengthPercentage::Length(render_css::properties::Length {
                    value: length,
                    unit: render_css::properties::LengthUnit::Px,
                });
            return resolved.to_css();
        }
        self.lookup_computed_property(dom, node, pseudo, style, &property)
            .or_else(|| property_initial_values().get(&property).cloned())
            .unwrap_or_default()
    }

    fn computed_intrinsic_dimension(
        &self,
        dom: &Dom,
        style: Option<&ComputedStyle>,
        property: &str,
    ) -> Option<String> {
        use render_css::properties::{Length, LengthPercentage, LengthUnit, TypedPropertyValue};
        let Some(TypedPropertyValue::ContainIntrinsicSize(size)) =
            style.and_then(|style| style.typed(property))
        else {
            // A standalone runtime can have no committed computed style yet;
            // use the ordinary inline/initial fallback, not fabricated none.
            return None;
        };
        let context = self.computed_length_context(dom, style);
        let mut resolved = size.clone();
        if let Some(length) = &size.length {
            resolved.length = length
                .resolve(&context)
                .ok()
                .map(|value| {
                    LengthPercentage::Length(Length {
                        value: value.max(0.0),
                        unit: LengthUnit::Px,
                    })
                })
                .or_else(|| Some(length.clone()));
        }
        Some(resolved.to_css())
    }

    /// CSS-facing length metrics are in unzoomed CSS pixels. Do not force
    /// geometry for values that depend only on computed font/viewport data.
    fn computed_length_context(
        &self,
        dom: &Dom,
        style: Option<&ComputedStyle>,
    ) -> render_css::properties::LengthResolutionContext {
        let pixels = |style: Option<&ComputedStyle>| {
            style
                .and_then(|style| style.get("font-size"))
                .and_then(|value| value.css_text().trim().strip_suffix("px"))
                .and_then(|digits| digits.parse::<f32>().ok())
                .unwrap_or(16.0)
        };
        let root = dom
            .children(dom.document())
            .unwrap_or_default()
            .iter()
            .find(|node| {
                matches!(
                    dom.node(**node).map(render_dom::Node::kind),
                    Some(render_dom::NodeKind::Element(_))
                )
            });
        let root_font_size = pixels(root.and_then(|node| self.computed_styles.get(node)));
        let font_size = pixels(style);
        render_css::properties::LengthResolutionContext {
            viewport_width: self.viewport.width,
            viewport_height: self.viewport.height,
            root_font_size,
            font_size,
            root_line_height: root_font_size * 1.2,
            line_height: font_size * 1.2,
            ..render_css::properties::LengthResolutionContext::default()
        }
    }

    /// Canonicalize independent absolute lengths from the typed cascade.
    /// Percentages, container units and unavailable font metrics need a
    /// containing box or measurement: keep those computed tokens for now.
    /// This does not pretend to resolve auto sizing, min/max constraints or
    /// other CSSOM used-value cases merely by reading the stylesheet.
    fn computed_absolute_length(
        &self,
        dom: &Dom,
        style: Option<&ComputedStyle>,
        property: &str,
    ) -> Option<String> {
        use render_css::properties::{
            AutoLengthPercentage, FlexBasis, Gap, Length, LengthPercentage, LengthUnit, MaxSize,
            Size, TypedPropertyValue,
        };
        let (length, nonnegative) = match style?.typed(property)? {
            TypedPropertyValue::Size(Size::LengthPercentage(length))
            | TypedPropertyValue::MaxSize(MaxSize::Size(Size::LengthPercentage(length)))
            | TypedPropertyValue::Padding(length)
            | TypedPropertyValue::FlexBasis(FlexBasis::LengthPercentage(length))
            | TypedPropertyValue::Gap(Gap::LengthPercentage(length)) => (length, true),
            TypedPropertyValue::Margin(AutoLengthPercentage::LengthPercentage(length))
            | TypedPropertyValue::Inset(AutoLengthPercentage::LengthPercentage(length)) => {
                (length, false)
            }
            _ => return None,
        };
        // Common pixel/zero values need neither root traversal nor arithmetic.
        match length {
            LengthPercentage::Zero
            | LengthPercentage::Length(Length {
                unit: LengthUnit::Px,
                ..
            }) => {
                return Some(length.to_css());
            }
            LengthPercentage::Percentage(_) => return None,
            _ => {}
        }
        if !length_has_independent_cssom_metrics(length) {
            return None;
        }
        let value = length
            .resolve(&self.computed_length_context(dom, style))
            .ok()?;
        Some(
            LengthPercentage::Length(Length {
                value: if nonnegative { value.max(0.0) } else { value },
                unit: LengthUnit::Px,
            })
            .to_css(),
        )
    }

    /// CSSOM exposes line-height's used pixel length except for normal.
    /// The cascade preserves a unitless factor for inheritance; this getter
    /// resolves it against the queried element's computed font size.
    fn cssom_line_height(&self, dom: &Dom, style: &ComputedStyle) -> Option<String> {
        use render_css::properties::{Length, LengthPercentage, LengthUnit};
        let text = style.get("line-height")?.css_text();
        if text.trim().eq_ignore_ascii_case("normal") {
            return Some("normal".to_owned());
        }
        let lower = text.to_ascii_lowercase();
        // The cascade deliberately leaves viewport-dependent inherited
        // expressions unresolved. A compound value with an element-relative
        // em/percentage basis still needs its declaration owner's basis;
        // don't pretend the child's font size determines that length.
        if ["vw", "vh", "vi", "vb", "vmin", "vmax"]
            .iter()
            .any(|unit| lower.contains(unit))
            && (lower.replace("rem", "").contains("em") || lower.contains('%'))
        {
            return None;
        }
        let context = self.computed_length_context(dom, Some(style));
        let font_size = style
            .get("font-size")
            .and_then(|value| value.css_text().trim().strip_suffix("px"))
            .and_then(|digits| digits.parse::<f64>().ok())
            .filter(|size| size.is_finite() && *size >= 0.0);
        let pixels = render_css::length::resolve_line_height_expr(
            text,
            &render_css::length::LengthContext {
                percentage_base: font_size,
                em_base: font_size.unwrap_or(f64::NAN),
                rem_base: f64::from(context.root_font_size),
                viewport_width: f64::from(context.viewport_width),
                viewport_height: f64::from(context.viewport_height),
                ..render_css::length::LengthContext::default()
            },
        )
        .ok()?;
        #[allow(
            clippy::cast_possible_truncation,
            reason = "CSS layout and CSSOM lengths use f32"
        )]
        let value = pixels as f32;
        value.is_finite().then(|| {
            LengthPercentage::Length(Length {
                value,
                unit: LengthUnit::Px,
            })
            .to_css()
        })
    }

    /// CSS Display blockification is contextual. The layout tree already
    /// uses the corresponding blockified formatting kinds, but retains the
    /// specified display value to resolve the hypothetical static position
    /// of out-of-flow inline boxes. Expose the computed value to CSSOM
    /// without erasing that layout input.
    fn cssom_flex_or_grid_item(
        &self,
        dom: &Dom,
        node: NodeId,
        pseudo: ComputedPseudo,
        style: &ComputedStyle,
    ) -> bool {
        use render_css::properties::{Display, DisplayInside, Position, TypedPropertyValue};
        if matches!(
            style.typed("position"),
            Some(TypedPropertyValue::Position(
                Position::Absolute | Position::Fixed
            ))
        ) || matches!(
            style.typed("display"),
            Some(TypedPropertyValue::Display(Display::Box(_)))
        ) {
            return false;
        }
        let mut parent = if pseudo == ComputedPseudo::Element {
            dom.parent(node)
        } else {
            Some(node)
        };
        while let Some(id) = parent {
            let Some(parent_style) = self.computed_styles.get(&id) else {
                return false;
            };
            // The historical -webkit-box algorithm does not blockify its
            // children or apply the modern flex automatic minimum, even
            // though layout reuses the typed flex context internally.
            if parent_style.get("display").is_some_and(|value| {
                matches!(
                    value.css_text().trim(),
                    "-webkit-box" | "-webkit-inline-box"
                )
            }) {
                return false;
            }
            let display = parent_style.legacy_clamp_display().or_else(|| {
                match parent_style.typed("display") {
                    Some(TypedPropertyValue::Display(display)) => Some(display.clone()),
                    _ => None,
                }
            });
            match display {
                Some(Display::Box(render_css::properties::DisplayBox::Contents)) => {
                    parent = dom.parent(id);
                }
                Some(Display::Normal {
                    inside: DisplayInside::Flex | DisplayInside::Grid,
                    ..
                }) => return true,
                _ => return false,
            }
        }
        false
    }

    /// Canonical serialization of a typed display value. The shortest legacy
    /// single keyword is equivalent to the two/three keyword syntax where
    /// CSS Display defines one; the original authored token order is not
    /// the computed value.
    fn canonical_cssom_display(display: &render_css::properties::Display) -> String {
        use render_css::properties::{Display, DisplayInside, DisplayOutside, TypedPropertyValue};
        let Display::Normal {
            outside,
            inside,
            list_item,
        } = display
        else {
            return TypedPropertyValue::Display(display.clone()).to_css();
        };
        if *list_item {
            let outside = match outside {
                DisplayOutside::Block => "",
                DisplayOutside::Inline => "inline ",
                DisplayOutside::RunIn => "run-in ",
            };
            let inner = if *inside == DisplayInside::FlowRoot {
                "flow-root "
            } else {
                ""
            };
            return format!("{outside}{inner}list-item");
        }
        match (outside, inside) {
            (DisplayOutside::Block, DisplayInside::Flow) => "block",
            (DisplayOutside::Inline, DisplayInside::Flow) => "inline",
            (DisplayOutside::RunIn, DisplayInside::Flow) => "run-in",
            (DisplayOutside::Block, DisplayInside::FlowRoot) => "flow-root",
            (DisplayOutside::Inline, DisplayInside::FlowRoot) => "inline-block",
            (DisplayOutside::RunIn, DisplayInside::FlowRoot) => "run-in flow-root",
            (DisplayOutside::Block, DisplayInside::Flex) => "flex",
            (DisplayOutside::Inline, DisplayInside::Flex) => "inline-flex",
            (DisplayOutside::RunIn, DisplayInside::Flex) => "run-in flex",
            (DisplayOutside::Block, DisplayInside::Grid) => "grid",
            (DisplayOutside::Inline, DisplayInside::Grid) => "inline-grid",
            (DisplayOutside::RunIn, DisplayInside::Grid) => "run-in grid",
            (DisplayOutside::Block, DisplayInside::Table) => "table",
            (DisplayOutside::Inline, DisplayInside::Table) => "inline-table",
            (DisplayOutside::RunIn, DisplayInside::Table) => "run-in table",
            (DisplayOutside::Block, DisplayInside::Ruby) => "block ruby",
            (DisplayOutside::Inline, DisplayInside::Ruby) => "ruby",
            (DisplayOutside::RunIn, DisplayInside::Ruby) => "run-in ruby",
        }
        .to_owned()
    }

    fn cssom_display_must_blockify(
        &self,
        dom: &Dom,
        node: NodeId,
        pseudo: ComputedPseudo,
        style: &ComputedStyle,
    ) -> bool {
        use render_css::properties::{Float, Position, TypedPropertyValue};
        self.cssom_flex_or_grid_item(dom, node, pseudo, style)
            || matches!(
                style.typed("position"),
                Some(TypedPropertyValue::Position(
                    Position::Absolute | Position::Fixed
                ))
            )
            || matches!(
                style.typed("float"),
                Some(TypedPropertyValue::Float(float)) if *float != Float::None
            )
            || (pseudo == ComputedPseudo::Element && dom.parent(node) == Some(dom.document()))
    }

    fn cssom_contextual_display(
        &self,
        dom: &Dom,
        node: NodeId,
        pseudo: ComputedPseudo,
        style: &ComputedStyle,
    ) -> Option<String> {
        use render_css::properties::{
            Display, DisplayBox, DisplayInside, DisplayOutside, TypedPropertyValue,
        };
        let Some(TypedPropertyValue::Display(display)) = style.typed("display") else {
            return None;
        };
        let root = pseudo == ComputedPseudo::Element && dom.parent(node) == Some(dom.document());
        let must_blockify = self.cssom_display_must_blockify(dom, node, pseudo, style);
        // Legacy -webkit-box values are not aliases in resolved CSSOM (unlike
        // -webkit-flex). Keep their established spelling and blockify only
        // the inline-box variant. The line-clamp derived display is handled
        // separately before this method.
        if let Some(value) = style.get("display") {
            match value.css_text().trim() {
                "-webkit-box" => return Some("-webkit-box".to_owned()),
                "-webkit-inline-box" => {
                    return Some(
                        if must_blockify {
                            "-webkit-box"
                        } else {
                            "-webkit-inline-box"
                        }
                        .to_owned(),
                    );
                }
                // rENDER intentionally accepts this nonstandard old IE value;
                // do not silently change the already exported spelling.
                "-ms-flexbox" => return Some("-ms-flexbox".to_owned()),
                _ => {}
            }
        }
        if !must_blockify {
            return Some(Self::canonical_cssom_display(display));
        }
        match display {
            Display::Box(DisplayBox::Contents) if root => Some("block".to_owned()),
            Display::Internal(_) => Some("block".to_owned()),
            Display::Normal {
                outside: outside @ (DisplayOutside::Inline | DisplayOutside::RunIn),
                inside,
                list_item,
            } => {
                // Legacy inline-block blockifies to block. An explicit
                // flow-root list-item instead keeps its inner context.
                let inside = if *outside == DisplayOutside::Inline
                    && *inside == DisplayInside::FlowRoot
                    && !*list_item
                {
                    DisplayInside::Flow
                } else {
                    *inside
                };
                Some(Self::canonical_cssom_display(&Display::Normal {
                    outside: DisplayOutside::Block,
                    inside,
                    list_item: *list_item,
                }))
            }
            _ => Some(Self::canonical_cssom_display(display)),
        }
    }

    /// A flex/grid item's automatic minimum can only depend on content if
    /// it actually generates a box. Computed display still blockifies under
    /// a display:none ancestor, while CSSOM resolved min-size is zero there.
    fn cssom_auto_minimum_is_content_based(
        &self,
        dom: &Dom,
        node: NodeId,
        pseudo: ComputedPseudo,
        style: &ComputedStyle,
    ) -> bool {
        use render_css::properties::{Display, DisplayBox, TypedPropertyValue};
        if !self.cssom_flex_or_grid_item(dom, node, pseudo, style) {
            return false;
        }
        let mut parent = if pseudo == ComputedPseudo::Element {
            dom.parent(node)
        } else {
            Some(node)
        };
        while let Some(id) = parent {
            if self.computed_styles.get(&id).is_some_and(|style| {
                matches!(
                    style.typed("display"),
                    Some(TypedPropertyValue::Display(Display::Box(DisplayBox::None)))
                )
            }) {
                return false;
            }
            parent = dom.parent(id);
        }
        true
    }

    fn lookup_computed_property(
        &self,
        dom: &Dom,
        node: NodeId,
        pseudo: ComputedPseudo,
        style: Option<&ComputedStyle>,
        property: &str,
    ) -> Option<String> {
        if property == "display"
            && let Some(style) = style
            && let Some(display) = style.legacy_clamp_display()
        {
            return Some(
                match display {
                    render_css::properties::Display::Normal {
                        outside: render_css::properties::DisplayOutside::Inline,
                        ..
                    } if !self.cssom_display_must_blockify(dom, node, pseudo, style) => {
                        "inline-block"
                    }
                    _ => "flow-root",
                }
                .to_owned(),
            );
        }
        if property == "display"
            && let Some(style) = style
            && let Some(display) = self.cssom_contextual_display(dom, node, pseudo, style)
        {
            return Some(display);
        }
        // CSS Sizing's automatic minimum is resolved as zero outside
        // in-flow flex/grid items. Keep explicit lengths and intrinsic
        // keywords, and keep auto for the items whose min-content minimum
        // actually depends on layout.
        if matches!(
            property,
            "min-width" | "min-height" | "min-inline-size" | "min-block-size"
        ) && let Some(style) = style
            && matches!(
                style.typed(property),
                Some(render_css::properties::TypedPropertyValue::Size(
                    render_css::properties::Size::Auto
                ))
            )
            && !self.cssom_auto_minimum_is_content_based(dom, node, pseudo, style)
        {
            return Some("0px".to_owned());
        }
        if property == "-webkit-box-orient"
            && let Some(render_css::properties::TypedPropertyValue::LegacyBoxOrient(value)) =
                style.and_then(|style| style.typed(property))
        {
            use render_css::properties::LegacyBoxOrient;
            return Some(
                match value {
                    LegacyBoxOrient::Horizontal | LegacyBoxOrient::InlineAxis => "horizontal",
                    LegacyBoxOrient::Vertical | LegacyBoxOrient::BlockAxis => "vertical",
                }
                .to_owned(),
            );
        }
        if property == "-webkit-line-clamp"
            && let Some(value) = style.and_then(|style| style.typed(property))
        {
            return Some(value.to_css());
        }
        // Individual translate has property-specific computed serialization:
        // unitless zero becomes 0px, and a zero second length is omitted.
        // Preserve the typed percentage rather than substituting a used value.
        if property == "translate"
            && let Some(value) = style.and_then(|style| style.typed(property))
        {
            return Some(value.to_css());
        }
        if property == "line-height"
            && let Some(style) = style
            && let Some(value) = self.cssom_line_height(dom, style)
        {
            return Some(value);
        }
        if let Some(value) = self.computed_absolute_length(dom, style, property) {
            return Some(value);
        }
        if let Some(value) = style.and_then(|style| style.get(property)) {
            let text = value.css_text().trim();
            if !text.is_empty() {
                return Some(text.to_owned());
            }
        }
        if let Some(longhands) = shorthand_longhands(property) {
            let values = longhands
                .iter()
                .map(|longhand| {
                    self.lookup_computed_property(dom, node, pseudo, style, longhand)
                        .or_else(|| property_initial_values().get(*longhand).cloned())
                })
                .collect::<Option<Vec<_>>>()?;
            if let Some(serialized) = serialize_shorthand(property, &values) {
                return Some(serialized);
            }
        }
        if pseudo == ComputedPseudo::Element {
            return Self::inline_property_value(dom, node, property);
        }
        None
    }

    /// The current inline declaration of `property`, expanding a shorthand
    /// (`margin: 8px` answers `margin-top`) and honouring `!important` within
    /// the inline block itself.
    fn inline_property_value(dom: &Dom, node: NodeId, property: &str) -> Option<String> {
        let mut selected: Option<(String, bool)> = None;
        for (name, value, important) in Self::inline_declarations(dom, node) {
            for (longhand, longhand_value) in expand_shorthand(&name, &value) {
                if longhand != property {
                    continue;
                }
                let wins = selected
                    .as_ref()
                    .is_none_or(|(_, current_important)| important || !*current_important);
                if wins {
                    selected = Some((longhand_value, important));
                }
            }
        }
        selected.map(|(value, _)| value)
    }

    pub(in crate::runtime) fn declared_property_value(
        &self,
        dom: &Dom,
        node: NodeId,
        property: &str,
    ) -> String {
        let declarations = self.inline_declarations_cached(dom, node);
        if !is_intrinsic_size_member(property) {
            return declarations
                .into_iter()
                .find(|(name, _, _)| name == property)
                .map_or_else(String::new, |(_, value, _)| value);
        }
        // The concrete shorthand distributes to its two physical dimensions.
        // Compare declarations in source order without accidentally resetting
        // the opposite dimension. Keep unresolved var() text as authored.
        let pick = |longhand: &str| {
            let mut selected: Option<(String, bool)> = None;
            for (name, value, important) in &declarations {
                for (expanded, value) in expand_shorthand(name, value) {
                    if expanded == longhand
                        && selected
                            .as_ref()
                            .is_none_or(|(_, previous)| *important || !*previous)
                    {
                        selected = Some((value, *important));
                    }
                }
            }
            selected
        };
        if property == "contain-intrinsic-size" {
            return match (
                pick("contain-intrinsic-width"),
                pick("contain-intrinsic-height"),
            ) {
                (Some((width, first)), Some((height, second))) if first == second => {
                    serialize_shorthand(property, &[width, height]).unwrap_or_default()
                }
                _ => declarations
                    .into_iter()
                    .rev()
                    .find(|(name, value, _)| name == property && value.contains("var("))
                    .map_or_else(String::new, |(_, value, _)| value),
            };
        }
        pick(property).map_or_else(String::new, |(value, _)| value)
    }

    pub(in crate::runtime) fn style_get_property(
        &mut self,
        dom: &Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let requested = required_argument(arguments, 0, "getPropertyValue")?.to_js_string();
        let requested = cssom_property_name(&requested.to_lossy());
        match self.realm.host(receiver) {
            Some(ObjectHost::CssStyleDeclaration(node)) => Ok(JsValue::String(
                self.declared_property_value(dom, node, &requested).into(),
            )),
            Some(ObjectHost::ComputedStyleDeclaration { node, pseudo }) => Ok(JsValue::String(
                (self.computed_property_value(dom, node, pseudo, &requested)).into(),
            )),
            _ => Err(JsError::type_error(
                "incompatible CSSStyleDeclaration method receiver",
            )),
        }
    }

    fn style_get_property_priority(
        &self,
        dom: &Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let name = cssom_property_name(
            &required_argument(arguments, 0, "getPropertyPriority")?
                .to_js_string()
                .to_lossy(),
        );
        let important = match self.realm.host(receiver) {
            Some(ObjectHost::CssStyleDeclaration(node)) => {
                let declarations = self.inline_declarations_cached(dom, node);
                if name == "contain-intrinsic-size" {
                    let has = |property: &str| {
                        declarations
                            .iter()
                            .any(|(existing, _, important)| existing == property && *important)
                    };
                    has("contain-intrinsic-size")
                        || (has("contain-intrinsic-width") && has("contain-intrinsic-height"))
                } else {
                    declarations
                        .iter()
                        .any(|(existing, _, important)| *existing == name && *important)
                }
            }
            Some(ObjectHost::ComputedStyleDeclaration { .. }) => false,
            _ => {
                return Err(JsError::type_error(
                    "incompatible CSSStyleDeclaration method receiver",
                ));
            }
        };
        Ok(JsValue::String(
            if important { "important" } else { "" }.into(),
        ))
    }

    pub(in crate::runtime) fn style_set_property(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        // CSSOM exposes computed declarations as read-only: a write is a
        // silent no-op, not an error, exactly as it is in browsers.
        if matches!(
            self.realm.host(receiver),
            Some(ObjectHost::ComputedStyleDeclaration { .. })
        ) {
            return Ok(JsValue::Undefined);
        }
        let node = self.require_style_declaration(receiver)?;
        let name = self.to_string_value(dom, required_argument(arguments, 0, "setProperty")?)?;
        let value = required_argument(arguments, 1, "setProperty")?;
        let value = if matches!(value, JsValue::Null) {
            String::new()
        } else {
            self.to_string_value(dom, value)?.to_lossy()
        };
        let priority = match arguments.get(2) {
            None | Some(JsValue::Null | JsValue::Undefined) => String::new(),
            Some(priority) => self.to_string_value(dom, priority)?.to_lossy(),
        };
        self.set_inline_property(dom, node, &name.to_lossy(), &value, &priority)?;
        Ok(JsValue::Undefined)
    }

    pub(in crate::runtime) fn style_remove_property(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        if matches!(
            self.realm.host(receiver),
            Some(ObjectHost::ComputedStyleDeclaration { .. })
        ) {
            return Ok(JsValue::String((String::new()).into()));
        }
        let node = self.require_style_declaration(receiver)?;
        let name = cssom_property_name(
            &required_argument(arguments, 0, "removeProperty")?
                .to_js_string()
                .to_lossy(),
        );
        let mut declarations = self.inline_declarations_cached(dom, node);
        if name == "contain-intrinsic-size" {
            let previous = self.declared_property_value(dom, node, &name);
            let count = declarations.len();
            declarations.retain(|(existing, _, _)| {
                !matches!(
                    existing.as_str(),
                    "contain-intrinsic-size"
                        | "contain-intrinsic-width"
                        | "contain-intrinsic-height"
                )
            });
            if declarations.len() != count {
                self.write_inline_declarations(dom, node, &declarations)?;
            }
            return Ok(JsValue::String(previous.into()));
        }
        let previous = if let Some(index) = declarations
            .iter()
            .position(|(existing, _, _)| *existing == name)
        {
            let (_, previous, _) = declarations.remove(index);
            self.write_inline_declarations(dom, node, &declarations)?;
            previous
        } else {
            String::new()
        };
        Ok(JsValue::String(previous.into()))
    }

    pub(in crate::runtime) fn style_item(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let index = match arguments.first() {
            Some(value) => self.to_number_value(dom, value)?,
            None => return Ok(JsValue::String((String::new()).into())),
        };
        let computed = match self.realm.host(receiver) {
            Some(ObjectHost::ComputedStyleDeclaration { node, pseudo }) => {
                Some(self.computed_style_property_names(dom, node, pseudo))
            }
            _ => None,
        };
        let declarations = if let Some(names) = &computed {
            names.clone()
        } else {
            let node = self.require_style_declaration(receiver)?;
            self.inline_declarations_cached(dom, node)
                .into_iter()
                .map(|(name, _, _)| name)
                .collect()
        };
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "style indices are validated array positions"
        )]
        let position = index as usize;
        Ok(match declarations.get(position) {
            Some(name) => JsValue::String((name.clone()).into()),
            None => JsValue::String((String::new()).into()),
        })
    }

    /// The style element `sheet` is the `CSSStyleSheet` of, or an illegal
    /// invocation when the receiver is not one.
    pub(in crate::runtime) fn require_style_sheet(
        &self,
        object: ObjectId,
    ) -> Result<NodeId, JsError> {
        match self.realm.host(object) {
            Some(ObjectHost::CssStyleSheet(node) | ObjectHost::ConstructedCssStyleSheet(node)) => {
                Ok(node)
            }
            _ => Err(JsError::type_error(
                "incompatible CSSStyleSheet method receiver",
            )),
        }
    }

    /// Whether `node` is the owner of a sheet whose rules live in its text.
    /// `<style>` children are the CSS the cascade reads; a `<link>` sheet was
    /// loaded from a resource this realm does not keep as DOM text.
    fn style_sheet_has_text(dom: &Dom, node: NodeId) -> bool {
        matches!(
            dom.node(node).map(render_dom::Node::kind),
            Some(render_dom::NodeKind::Element(element)) if element.local_name == "style"
        )
    }

    // Most CSS-in-JS sheets have one text node. Borrow its bytes rather
    // than constructing an owned textContent on every CSSRuleList read.
    fn direct_style_text(dom: &Dom, node: NodeId) -> Option<&str> {
        match dom.children(node)? {
            [] => Some(""),
            [child] => match dom.node(*child)?.kind() {
                render_dom::NodeKind::Text(text) => Some(text),
                _ => None,
            },
            _ => None,
        }
    }

    /// The top-level rules of the sheet owned by `node`, in cascade order.
    /// This single-entry cache is keyed by the exact current text, not a DOM
    /// revision or hash that could collide across documents or text updates.
    pub(in crate::runtime) fn style_sheet_rules(
        &mut self,
        dom: &mut Dom,
        node: NodeId,
    ) -> Result<Arc<Vec<String>>, JsError> {
        if Self::style_sheet_has_text(dom, node) {
            if let Some(text) = Self::direct_style_text(dom, node) {
                if !dom.children(node).unwrap_or_default().is_empty() {
                    self.consume_step()?;
                }
                if let Some(cache) = &self.realm.cssom_rule_cache
                    && cache.owner == node
                    && cache.source == text
                {
                    return Ok(Arc::clone(&cache.rules));
                }
                let rules = Arc::new(split_rule_list(text));
                self.realm.cssom_rule_cache = (text.len() <= MAX_CACHED_CSSOM_BYTES
                    && rules.len() <= MAX_CACHED_CSSOM_RULES)
                    .then(|| CssomRuleCache {
                        owner: node,
                        source: text.to_owned(),
                        rules: Arc::clone(&rules),
                    });
                return Ok(rules);
            }
            let text = self.text_content(dom, node)?;
            return Ok(Arc::new(split_rule_list(&text)));
        }
        Ok(Arc::new(
            self.realm
                .css_rule_overrides
                .get(&node)
                .cloned()
                .unwrap_or_default(),
        ))
    }

    /// Move a valid parsed snapshot into the editor. A following write changes
    /// the source, so retaining or cloning the old rule vector is wasted work.
    fn take_style_sheet_rules_for_edit(
        &mut self,
        dom: &mut Dom,
        node: NodeId,
    ) -> Result<Vec<String>, JsError> {
        if Self::style_sheet_has_text(dom, node)
            && let Some(text) = Self::direct_style_text(dom, node)
        {
            if !dom.children(node).unwrap_or_default().is_empty() {
                self.consume_step()?;
            }
            if let Some(cache) = self.realm.cssom_rule_cache.take()
                && cache.owner == node
                && cache.source == text
            {
                return Ok(Arc::unwrap_or_clone(cache.rules));
            }
            return Ok(split_rule_list(text));
        }
        Ok(Arc::unwrap_or_clone(self.style_sheet_rules(dom, node)?))
    }

    /// Replace the sheet's rules with `rules`. For a `<style>` owner this
    /// rewrites its child text, so the ordinary style recalculation sees the
    /// edit; for a `<link>` owner the CSSOM list is the only store available.
    pub(in crate::runtime) fn write_style_sheet_rules(
        &mut self,
        dom: &mut Dom,
        node: NodeId,
        rules: Vec<String>,
    ) -> Result<(), JsError> {
        if Self::style_sheet_has_text(dom, node) {
            if self
                .realm
                .cssom_rule_cache
                .as_ref()
                .is_some_and(|cache| cache.owner == node)
            {
                self.realm.cssom_rule_cache = None;
            }
            let text = rules.join("\n");
            // The CSSOM backing text is still the cascade's source of truth.
            // Preserve its single Text node for rule-list edits instead of
            // detaching a complete previous copy on every insertion/deletion.
            // Do not change ordinary DOM textContent replacement semantics.
            if let Some([child]) = dom.children(node)
                && matches!(
                    dom.node(*child).map(render_dom::Node::kind),
                    Some(render_dom::NodeKind::Text(_))
                )
            {
                dom.set_character_data(*child, text)?;
                return Ok(());
            }
            return self.set_text_content(dom, node, text);
        }
        self.realm.css_rule_overrides.insert(node, rules);
        Ok(())
    }

    /// `CSSStyleSheet.prototype.insertRule(rule, index)` (CSSOM §6.4.2): parse
    /// one rule, insert it at `index`, and return the index it landed on.
    fn style_sheet_insert_rule(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let node = self.require_style_sheet(receiver)?;
        let source = required_argument(arguments, 0, "insertRule")?
            .to_js_string()
            .to_lossy();
        // CSS Syntax §5.4.6 rejects remaining tokens after the single rule.
        // In particular, do not silently insert the first of several rules.
        let Some(rule) = single_rule(&source) else {
            return Err(self.dom_exception(
                DomExceptionName::Syntax,
                "Failed to execute 'insertRule' on 'CSSStyleSheet': the rule text did not contain a rule",
            ));
        };
        if !is_complete_rule(rule) {
            return Err(self.dom_exception(
                DomExceptionName::Syntax,
                "Failed to execute 'insertRule' on 'CSSStyleSheet': the rule text is not a complete rule",
            ));
        }
        let index = match arguments.get(1) {
            None | Some(JsValue::Undefined) => 0,
            Some(value) => {
                super::dom_collections::unsigned_long(self.to_number_value(dom, value)?) as usize
            }
        };
        let mut rules = self.take_style_sheet_rules_for_edit(dom, node)?;
        if index > rules.len() {
            return Err(self.dom_exception(
                DomExceptionName::IndexSize,
                "Failed to execute 'insertRule' on 'CSSStyleSheet': the index is larger than the rule count",
            ));
        }
        rules.insert(index, rule.to_owned());
        self.write_style_sheet_rules(dom, node, rules)?;
        #[allow(
            clippy::cast_precision_loss,
            reason = "CSSOM rule indices stay far below any precision boundary"
        )]
        Ok(JsValue::Number(index as f64))
    }

    /// `new CSSStyleSheet()` (CSSOM §6.4.2): a sheet with no owner node whose
    /// rules live in a detached `<style>` backing node.
    pub(in crate::runtime) fn construct_style_sheet(
        &mut self,
        dom: &mut Dom,
        constructor: ObjectId,
    ) -> Result<JsValue, JsError> {
        let prototype = self.constructor_prototype(constructor)?;
        if self.dom_nodes_created >= self.limits.max_dom_nodes_created {
            return Err(JsError::resource("DOM node creation limit exceeded"));
        }
        self.ensure_heap_capacity(1)?;
        self.dom_nodes_created = self.dom_nodes_created.saturating_add(1);
        let node = dom.create_element("style");
        if let Some(document) = self.realm_document_node() {
            dom.set_node_document(node, document);
        }
        let object = self.realm.create_object(Some(prototype));
        if let Some(host) = self.realm.host_mut(object) {
            *host = ObjectHost::ConstructedCssStyleSheet(node);
        }
        Ok(JsValue::Object(object))
    }

    /// Parse a replacement rule list for `replaceSync`/`replace` (CSSOM
    /// §6.4.2-§6.4.3): every top-level item must be one complete rule, and
    /// `@import` rules are rejected by the constructed-sheet replacement path.
    fn parse_replacement_rules(&mut self, source: &str) -> Result<Vec<String>, JsError> {
        let mut rules = Vec::new();
        for rule in split_rule_list(source) {
            if !is_complete_rule(&rule) {
                return Err(self.dom_exception(
                    DomExceptionName::Syntax,
                    "Failed to execute 'replaceSync' on 'CSSStyleSheet': the rule text is not a complete rule",
                ));
            }
            if rule
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("@import")
            {
                return Err(self.dom_exception(
                    DomExceptionName::NotAllowed,
                    "Failed to execute 'replaceSync' on 'CSSStyleSheet': @import rules are not allowed in replaceSync",
                ));
            }
            rules.push(rule);
        }
        Ok(rules)
    }

    fn style_sheet_replace_sync(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let node = self.require_style_sheet(receiver)?;
        let source = required_argument(arguments, 0, "replaceSync")?
            .to_js_string()
            .to_lossy();
        let rules = self.parse_replacement_rules(&source)?;
        self.write_style_sheet_rules(dom, node, rules)?;
        Ok(JsValue::Undefined)
    }

    fn style_sheet_replace(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let node = self.require_style_sheet(receiver)?;
        let source = required_argument(arguments, 0, "replace")?
            .to_js_string()
            .to_lossy();
        let (promise, value) = self.create_promise()?;
        match self.parse_replacement_rules(&source) {
            Ok(rules) => match self.write_style_sheet_rules(dom, node, rules) {
                Ok(()) => self.resolve_promise(promise, &JsValue::Object(receiver)),
                Err(error) => {
                    let message = error.message().to_owned();
                    let reason = self
                        .construct_dom_exception(DomExceptionName::NotAllowed, &message)
                        .unwrap_or(JsValue::String(message.into()));
                    self.reject_promise(promise, &reason);
                }
            },
            Err(error) => {
                let message = error.message().to_owned();
                let reason = self
                    .construct_dom_exception(DomExceptionName::Syntax, &message)
                    .unwrap_or(JsValue::String(message.into()));
                self.reject_promise(promise, &reason);
            }
        }
        Ok(value)
    }

    /// `CSSStyleSheet.prototype.deleteRule(index)` (CSSOM §6.4.3).
    fn style_sheet_delete_rule(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let node = self.require_style_sheet(receiver)?;
        let index = self.to_number_value(dom, required_argument(arguments, 0, "deleteRule")?)?;
        let mut rules = self.take_style_sheet_rules_for_edit(dom, node)?;
        let index = super::dom_collections::unsigned_long(index) as usize;
        if index >= rules.len() {
            return Err(self.dom_exception(
                DomExceptionName::IndexSize,
                "Failed to execute 'deleteRule' on 'CSSStyleSheet': the index is not less than the rule count",
            ));
        }
        rules.remove(index);
        self.write_style_sheet_rules(dom, node, rules)?;
        Ok(JsValue::Undefined)
    }

    /// `StyleSheetList.prototype.item(index)` (CSSOM §6.1): the sheet at
    /// `index`, or null past the end.
    fn style_sheet_list_item(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let is_style_sheets = matches!(
            self.realm.host(receiver),
            Some(ObjectHost::LiveCollection {
                filter: crate::value::CollectionFilter::StyleSheets,
                ..
            })
        );
        if !is_style_sheets {
            return Err(JsError::type_error(
                "incompatible StyleSheetList method receiver",
            ));
        }
        let number = self.to_number_value(dom, required_argument(arguments, 0, "item")?)?;
        let index = super::dom_collections::unsigned_long(number) as usize;
        let node = self
            .collection_members_of(dom, receiver)
            .and_then(|members| members.get(index).copied());
        match node {
            Some(node) => {
                self.ensure_heap_capacity(1)?;
                Ok(JsValue::Object(self.realm.style_sheet_wrapper(node)))
            }
            None => Ok(JsValue::Null),
        }
    }

    /// `CSSRuleList.prototype.item(index)` (CSSOM §6.7).
    fn css_rule_list_item(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let Some(ObjectHost::CssRuleList(node)) = self.realm.host(receiver) else {
            return Err(JsError::type_error(
                "incompatible CSSRuleList method receiver",
            ));
        };
        let number = self.to_number_value(dom, required_argument(arguments, 0, "item")?)?;
        let index = super::dom_collections::unsigned_long(number) as usize;
        let rules = self.style_sheet_rules(dom, node)?;
        if index >= rules.len() {
            return Ok(JsValue::Null);
        }
        let interface = css_rule_interface(&rules[index]);
        self.ensure_heap_capacity(1)?;
        Ok(JsValue::Object(
            self.realm.css_rule_wrapper(node, index, interface),
        ))
    }

    pub(in crate::runtime) fn require_style_declaration(
        &self,
        object: ObjectId,
    ) -> Result<NodeId, JsError> {
        match self.realm.host(object) {
            Some(ObjectHost::CssStyleDeclaration(node)) => Ok(node),
            _ => Err(JsError::type_error(
                "incompatible CSSStyleDeclaration method receiver",
            )),
        }
    }
}

#[cfg(test)]
mod contextual_display_tests {
    use crate::JsRuntime;
    use render_css::cascade::{CascadeInput, CascadeOrigin};
    use render_css::computed::{ComputationLimits, PropertyRegistry, compute_document_styles};
    use render_css::selector::MatchContext;
    use render_css::stylesheet::parse_stylesheet;
    use render_html::parse_document;

    #[test]
    fn computed_display_and_auto_minimum_follow_box_context_not_specified_display() {
        let mut parsed = parse_document(
            "<!doctype html><div class=flex><span id=a></span><span id=b></span><span id=c></span><span id=d></span><span id=e></span><span id=f></span><span id=g></span><div class=contents><div class=contents><span id=h></span></div></div></div><div class=grid><span id=i></span><span id=j></span><span id=k></span><span id=l></span></div><div><span id=m></span><span id=n></span><span id=o></span><span id=p></span><span id=q></span><span id=r></span><span id=s></span><span id=t></span><span id=u></span></div>",
        );
        let sheet = parse_stylesheet(
            ".flex{display:flex}.grid{display:grid}.contents{display:contents} \
             #a,#i,#m,#q,#r,#s{display:inline} \
             #b,#j,#n{display:inline-block} \
             #c,#k,#o{display:inline-flex} \
             #d,#l,#p{display:inline-grid} \
             #e{display:inline;position:absolute} #f{display:none} #g{display:contents} \
             #h{display:inline-table} #q{position:fixed} #r{float:left} \
             #s{min-width:max-content;min-height:12px} \
             #t{display:inline flow-root} #u{display:inline list-item}",
        );
        let styles = compute_document_styles(
            &parsed.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let mut runtime = JsRuntime::new(&parsed.dom);
        runtime.install_computed_styles(parsed.dom.revision(), &styles);
        let result = runtime
            .execute(
                &mut parsed.dom,
                "'abcdefghijklmnopqrstu'.split('').map(function(id){var s=getComputedStyle(document.getElementById(id));return [s.display,s.minWidth,s.minHeight].join(':');}).join('|')",
            )
            .expect("contextual CSSOM values");
        // Independently measured Chrome 159 on the same authored display,
        // position and contents combinations. No layout dimensions or
        // private page assumptions are substituted.
        assert_eq!(
            result.value.to_js_string().to_lossy(),
            concat!(
                "block:auto:auto|block:auto:auto|flex:auto:auto|grid:auto:auto|",
                "block:0px:0px|none:0px:0px|contents:0px:0px|table:auto:auto|",
                "block:auto:auto|block:auto:auto|flex:auto:auto|grid:auto:auto|",
                "inline:0px:0px|inline-block:0px:0px|inline-flex:0px:0px|inline-grid:0px:0px|",
                "block:0px:0px|block:0px:0px|inline:max-content:12px|",
                "inline-block:0px:0px|inline list-item:0px:0px"
            ),
        );
    }
    #[test]
    fn canonical_display_preserves_legacy_box_and_resolves_hidden_auto_minimum() {
        let mut parsed = parse_document(
            "<!doctype html><html id=root><body><div class=hidden><div class=flex><span id=a></span><div class=contents><span id=b></span></div></div></div><div class=flex><span id=c></span><span id=d></span><span id=e></span><span id=f></span></div><div class=legacy><span id=g></span></div><span id=h></span><span id=i></span><span id=j></span><span id=k></span><span id=l></span><span id=m></span></body></html>",
        );
        let sheet = parse_stylesheet(
            "#root{display:contents}.hidden{display:none}.flex{display:flex}.contents{display:contents}.legacy{display:-webkit-box}              #a,#b,#g{display:inline} #c{display:-webkit-inline-box}              #d{display:-webkit-inline-box;-webkit-box-orient:vertical;-webkit-line-clamp:2}              #e{display:-webkit-flex} #f{display:none}              #h{display:flow block list-item} #i{display:grid inline}              #j{display:inline flow-root list-item;float:left}              #k{display:inline ruby;position:absolute}              #l{display:run-in flow-root} #m{display:-webkit-inline-box}",
        );
        let styles = compute_document_styles(
            &parsed.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let mut runtime = JsRuntime::new(&parsed.dom);
        runtime.install_computed_styles(parsed.dom.revision(), &styles);
        let result = runtime.execute(
            &mut parsed.dom,
            "['root','a','b','c','d','e','f','g','h','i','j','k','l','m'].map(function(id){var s=getComputedStyle(document.getElementById(id));return [s.display,s.minWidth,s.minHeight].join(':');}).join('|')",
        ).expect("typed display CSSOM values");
        assert_eq!(
            result.value.to_js_string().to_lossy(),
            concat!(
                "block:0px:0px|block:0px:0px|block:0px:0px|",
                "-webkit-box:auto:auto|flow-root:auto:auto|flex:auto:auto|none:0px:0px|",
                "inline:0px:0px|list-item:0px:0px|inline-grid:0px:0px|",
                "flow-root list-item:0px:0px|block ruby:0px:0px|run-in flow-root:0px:0px|",
                "-webkit-inline-box:0px:0px"
            ),
        );
    }
    #[test]
    fn cssom_line_height_uses_current_font_for_factor_but_inherited_absolute_length() {
        let parsed_html = "<!doctype html><div id=p style='font-size:20px;line-height:150%'><span id=a style='font-size:10px'>A</span></div><div id=q style='font-size:20px;line-height:calc(3 / 2)'><span id=b style='font-size:10px'>B</span></div><div id=r style='font-size:20px;line-height:calc(1em + 10px)'><span id=c style='font-size:10px'>C</span></div><div id=d style='font-size:14px;line-height:1.67'>D</div><div id=e style='line-height:normal'>E</div>";
        let mut parsed = parse_document(parsed_html);
        let styles = compute_document_styles(
            &parsed.dom,
            &[],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let mut runtime = JsRuntime::new(&parsed.dom);
        runtime.install_computed_styles(parsed.dom.revision(), &styles);
        let result = runtime.execute(
            &mut parsed.dom,
            "['p','a','q','b','r','c','d','e'].map(function(id){return getComputedStyle(document.getElementById(id)).lineHeight;}).join('|')",
        ).expect("line-height CSSOM resolved values");
        assert_eq!(
            result.value.to_js_string().to_lossy(),
            "30px|30px|30px|15px|30px|30px|23.38px|normal"
        );
    }
}
