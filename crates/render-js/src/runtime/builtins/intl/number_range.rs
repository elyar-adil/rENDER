//! ECMA-402 number range partitioning.
//! Consume actual locale separator/approximately symbols from `number_patterns`.
//! Affix collapse is conservative and based on identical real formatted parts.
//! Grammatical plural-range collapse requires actual CLDR pluralRanges data.
type Part = (String, String);
pub(super) type RangePart = (String, String, &'static str);

pub(super) fn text(parts: &[Part]) -> String {
    parts.iter().map(|(_, value)| value.as_str()).collect()
}

fn numeric(kind: &str) -> bool {
    matches!(
        kind,
        "integer"
            | "group"
            | "decimal"
            | "fraction"
            | "exponentSeparator"
            | "exponentMinusSign"
            | "exponentInteger"
            | "infinity"
            | "nan"
    )
}

fn spans(parts: &[Part]) -> (usize, usize) {
    let first = parts
        .iter()
        .position(|(kind, _)| numeric(kind))
        .unwrap_or(0);
    let end = parts
        .iter()
        .rposition(|(kind, _)| numeric(kind))
        .map_or(parts.len(), |i| i + 1);
    (first, end)
}

fn same_modifier(first: &[Part], second: &[Part]) -> bool {
    first == second && !first.is_empty()
}

fn contains(parts: &[Part], names: &[&str]) -> bool {
    parts.iter().any(|(kind, _)| names.contains(&kind.as_str()))
}

fn modifier_len(parts: &[Part]) -> usize {
    // Directional marks form part of an actual LDML/ICU modifier, even
    // though they do not consume visual width.
    parts.iter().map(|(_, value)| value.chars().count()).sum()
}

pub(super) fn push_parts(result: &mut Vec<RangePart>, parts: &[Part], source: &'static str) {
    result.extend(
        parts
            .iter()
            .map(|(kind, value)| (kind.clone(), value.clone(), source)),
    );
}

fn push_literal(result: &mut Vec<RangePart>, literal: &str) {
    if !literal.is_empty() {
        result.push(("literal".to_owned(), literal.to_owned(), "shared"));
    }
}

/// ECMA-402 permits an implementation-defined collapse strategy. Keep sign-
/// only modifiers distinct; collapse matching unit affixes independently,
/// and matching complete currency/percent/compact modifiers only when more
/// than one visible character or sign/spacing makes them descriptive. This
/// avoids conflating ranges spanning different signs or currencies.
pub(super) fn partition(
    start: &[Part],
    end: &[Part],
    pattern: &str,
    approximately_sign: &str,
) -> Vec<RangePart> {
    if text(start) == text(end) {
        let mut result = Vec::new();
        // Retain a leading right-to-left formatting frame before the actual
        // approximate sign. Sign's own bidi marker remains with the sign.
        let mut rest = start;
        let mut split_literal = None;
        if let Some((kind, value)) = start.first()
            && kind == "literal"
            && value.starts_with('\u{200f}')
        {
            let tail = value.trim_start_matches('\u{200f}');
            result.push((
                "literal".to_owned(),
                value[..value.len() - tail.len()].to_owned(),
                "shared",
            ));
            if !tail.is_empty() {
                split_literal = Some(tail.to_owned());
            }
            rest = &start[1..];
        }
        if !approximately_sign.is_empty() {
            result.push((
                "approximatelySign".to_owned(),
                approximately_sign.to_owned(),
                "shared",
            ));
        }
        if let Some(literal) = split_literal {
            result.push(("literal".to_owned(), literal, "shared"));
        }
        push_parts(&mut result, rest, "shared");
        return result;
    }
    let (start_prefix, start_end) = spans(start);
    let (end_prefix, end_end) = spans(end);
    let a_pre = &start[..start_prefix];
    let a_suf = &start[start_end..];
    let b_pre = &end[..end_prefix];
    let b_suf = &end[end_end..];
    let same_pre = a_pre == b_pre;
    let same_suf = a_suf == b_suf;
    let semantic = ["currency", "percentSign", "compact"];
    let collapse_whole = same_pre
        && same_suf
        && (contains(a_pre, &semantic) || contains(a_suf, &semantic))
        && modifier_len(a_pre) + modifier_len(a_suf) > 1;
    let signs = ["plusSign", "minusSign"];
    let collapse_prefix = (collapse_whole && !a_pre.is_empty())
        || (same_modifier(a_pre, b_pre) && contains(a_pre, &["unit"]) && !contains(a_pre, &signs))
        || (same_modifier(a_pre, b_pre) && contains(a_pre, &signs) && modifier_len(a_pre) > 1);
    let collapse_suffix = (collapse_whole && !a_suf.is_empty())
        || (same_modifier(a_suf, b_suf) && contains(a_suf, &["unit"]) && !contains(a_suf, &signs));
    let start_slice = &start[if collapse_prefix { start_prefix } else { 0 }..if collapse_suffix {
        start_end
    } else {
        start.len()
    }];
    let end_slice = &end[if collapse_prefix { end_prefix } else { 0 }..if collapse_suffix {
        end_end
    } else {
        end.len()
    }];

    let mut result = Vec::new();
    if collapse_prefix {
        push_parts(&mut result, a_pre, "shared");
    }
    // Preserve the locale's actual placeholder order, affixes and separator.
    // Where a compact no-space separator meets an uncollapsed visible
    // modifier, space both sides to distinguish that modifier from a sign.
    let mut rest = pattern;
    let mut previous_start = None;
    while let Some(index) = rest.find('{') {
        let literal = &rest[..index];
        rest = &rest[index..];
        let (is_start, tail) = if let Some(tail) = rest.strip_prefix("{0}") {
            (true, tail)
        } else if let Some(tail) = rest.strip_prefix("{1}") {
            (false, tail)
        } else {
            push_literal(&mut result, literal);
            push_literal(&mut result, "{");
            rest = &rest[1..];
            continue;
        };
        if let Some(previous) = previous_start {
            let uncollapsed_suffix = !collapse_suffix
                && if previous {
                    !a_suf.is_empty()
                } else {
                    !b_suf.is_empty()
                };
            let uncollapsed_prefix = !collapse_prefix
                && if previous {
                    !a_pre.is_empty()
                } else {
                    !b_pre.is_empty()
                };
            let previous_parts = if previous { start_slice } else { end_slice };
            let exponent_modifier = contains(previous_parts, &["exponentSeparator"]);
            if (uncollapsed_suffix || uncollapsed_prefix || exponent_modifier)
                && !literal.chars().any(char::is_whitespace)
            {
                push_literal(&mut result, &format!(" {literal} "));
            } else {
                push_literal(&mut result, literal);
            }
        } else {
            push_literal(&mut result, literal);
        }
        if is_start {
            push_parts(&mut result, start_slice, "startRange");
        } else {
            push_parts(&mut result, end_slice, "endRange");
        }
        previous_start = Some(is_start);
        rest = tail;
    }
    push_literal(&mut result, rest);
    if collapse_suffix {
        push_parts(&mut result, a_suf, "shared");
    }
    result
}

/// Apply a shared localized affix pattern to the numeric range. The caller
/// obtains this template from the actual locale data. A missing number
/// placeholder means the grammatical form cannot express both endpoints.
pub(super) fn wrap_shared(template: &[Part], body: Vec<RangePart>) -> Option<Vec<RangePart>> {
    let marker = template
        .iter()
        .position(|(kind, _)| kind == "rangeNumber")?;
    let mut result = Vec::with_capacity(template.len() + body.len());
    push_parts(&mut result, &template[..marker], "shared");
    result.extend(body);
    push_parts(&mut result, &template[marker + 1..], "shared");
    Some(result)
}
