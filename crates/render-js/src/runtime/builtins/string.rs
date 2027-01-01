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
use crate::runtime::builtins::array::MAX_MATERIALIZED_ELEMENTS;
use crate::runtime::convert::integer_or_infinity;
use crate::runtime::convert::uint32_of_number;
use crate::utf16;
use crate::utf16::JsString;
use crate::value::HTML_METHODS;
use crate::value::NativeFunction;
use crate::value::ObjectHost;
use icu_normalizer::{ComposingNormalizer, DecomposingNormalizer};
use render_dom::Dom;

/// Clamp a `ToIntegerOrInfinity` position to `0..=length`, the clamp that the
/// search methods (`indexOf`, `includes`, `startsWith`, `endsWith`) apply before
/// they look at the string. NaN never reaches here, and negative infinity clamps
/// to 0.
fn clamp_position(position: f64, length: usize) -> usize {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "the position is clamped to the code-unit length first"
    )]
    {
        position.max(0.0).min(length as f64) as usize
    }
}

/// Unicode Normalization Forms (ECMA-262, UAX #15). ICU4X supplies pinned
/// algorithm/data; the engine retains exact JavaScript UTF-16 semantics.
#[derive(Clone, Copy)]
enum NormalizationForm {
    Nfc,
    Nfd,
    Nfkc,
    Nfkd,
}

impl NormalizationForm {
    fn parse(value: &JsString) -> Option<Self> {
        match value.units() {
            [0x4E, 0x46, 0x43] => Some(Self::Nfc),
            [0x4E, 0x46, 0x44] => Some(Self::Nfd),
            [0x4E, 0x46, 0x4B, 0x43] => Some(Self::Nfkc),
            [0x4E, 0x46, 0x4B, 0x44] => Some(Self::Nfkd),
            _ => None,
        }
    }

    fn is_normalized(self, units: &[u16]) -> bool {
        match self {
            Self::Nfc => ComposingNormalizer::new_nfc().is_normalized_utf16(units),
            Self::Nfd => DecomposingNormalizer::new_nfd().is_normalized_utf16(units),
            Self::Nfkc => ComposingNormalizer::new_nfkc().is_normalized_utf16(units),
            Self::Nfkd => DecomposingNormalizer::new_nfkd().is_normalized_utf16(units),
        }
    }

    /// Normalize well-formed scalar runs only. ICU's lossy UTF-16 convenience
    /// method would replace lone surrogates, which is incorrect for JS.
    fn append_run(self, units: &[u16], result: &mut Vec<u16>) -> bool {
        if units.is_empty() {
            return true;
        }
        let chars = char::decode_utf16(units.iter().copied())
            .map(|c| c.expect("normalization receives only well-formed runs"));
        match self {
            Self::Nfc => append_normalized_scalars(
                ComposingNormalizer::new_nfc().normalize_iter(chars),
                result,
            ),
            Self::Nfd => append_normalized_scalars(
                DecomposingNormalizer::new_nfd().normalize_iter(chars),
                result,
            ),
            Self::Nfkc => append_normalized_scalars(
                ComposingNormalizer::new_nfkc().normalize_iter(chars),
                result,
            ),
            Self::Nfkd => append_normalized_scalars(
                DecomposingNormalizer::new_nfkd().normalize_iter(chars),
                result,
            ),
        }
    }
}

fn append_normalized_scalars(chars: impl Iterator<Item = char>, result: &mut Vec<u16>) -> bool {
    for c in chars {
        if result.len().saturating_add(c.len_utf16()) > MAX_MATERIALIZED_ELEMENTS {
            return false;
        }
        let mut buffer = [0u16; 2];
        result.extend_from_slice(c.encode_utf16(&mut buffer));
    }
    true
}

fn normalize_js_string(text: JsString, form: NormalizationForm) -> Option<JsString> {
    let units = text.units();
    if units.iter().all(|unit| *unit < 0x80) || (text.is_well_formed() && form.is_normalized(units))
    {
        return Some(text);
    }
    let mut result = Vec::with_capacity(units.len().min(MAX_MATERIALIZED_ELEMENTS));
    let (mut start, mut index) = (0, 0);
    while index < units.len() {
        let unit = units[index];
        if (0xD800..=0xDBFF).contains(&unit)
            && units
                .get(index + 1)
                .is_some_and(|next| (0xDC00..=0xDFFF).contains(next))
        {
            index += 2;
            continue;
        }
        if (0xD800..=0xDFFF).contains(&unit) {
            if !form.append_run(&units[start..index], &mut result)
                || result.len() == MAX_MATERIALIZED_ELEMENTS
            {
                return None;
            }
            // A lone surrogate is an immutable normalization boundary.
            result.push(unit);
            start = index + 1;
        }
        index += 1;
    }
    if !form.append_run(&units[start..], &mut result) {
        return None;
    }
    if result == units {
        Some(text)
    } else {
        Some(JsString::from_unit_vec(result))
    }
}

impl JsRuntime {
    pub(in crate::runtime) fn dispatch_string_native(
        &mut self,
        dom: &mut Dom,
        function: NativeFunction,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        match function {
            NativeFunction::StringFromCharCode => self.string_from_char_code(dom, arguments),
            NativeFunction::StringFromCodePoint => self.string_from_code_point(dom, arguments),
            NativeFunction::StringRaw => self.string_raw(dom, arguments),
            // ECMA-262 22.1.3.4 `String.prototype.codePointAt`, which is
            // §11.1.4 `CodePointAt` over the code-unit list. This is the one
            // method where both notions are visible at once: the *position* is
            // a code-unit offset into the string, and the *answer* is a code
            // point, so `'😀'.codePointAt(0)` is `0x1F600` and
            // `'😀a'.codePointAt(2)` is `97`.
            //
            // A position that does not begin a valid pair reports that single
            // code unit's own value rather than `undefined`: the trailing half
            // of a pair, a leading surrogate with no partner, and a leading
            // surrogate followed by an ordinary character all answer
            // themselves. Only a position outside the string is `undefined`,
            // and a negative one is outside too, because step 5 is a plain
            // bounds check - unlike `at`, which counts from the end.
            NativeFunction::StrCodePointAt => {
                let text = self.require_string_receiver(dom, receiver)?;
                let position = self.optional_integer_value(dom, arguments.first())?;
                if !position.is_finite() || position < 0.0 {
                    return Ok(JsValue::Undefined);
                }
                let units = text.units();
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "the bounds check below bounds the index by the code-unit length"
                )]
                let index = position as usize;
                if index >= units.len() {
                    return Ok(JsValue::Undefined);
                }
                Ok(JsValue::Number(f64::from(utf16::code_point_at(
                    units, index,
                ))))
            }
            // ECMA-262 22.1.3.1 `String.prototype.at`, over code units: step 5
            // is `ToAbsoluteIndex(index, length)` and step 7 is "the substring
            // of string from k to k + 1". One code unit, so a position inside a
            // surrogate pair returns that half - the same answer `charAt` gives,
            // which is exactly why the two agree on `codePointAt`'s subject.
            NativeFunction::StrAt => {
                let text = self.require_string_receiver(dom, receiver)?;
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "a code-unit length is a usize and f64 represents every usize on this target"
                )]
                let length = text.len() as f64;
                let relative = self.optional_integer_value(dom, arguments.first())?;
                let index = if relative >= 0.0 {
                    relative
                } else {
                    length + relative
                };
                if index < 0.0 || index >= length {
                    return Ok(JsValue::Undefined);
                }
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "the bounds check above bounds the index by the code-unit length"
                )]
                let index = index as usize;
                Ok(JsValue::String(utf16::JsString::from_unit(
                    text.units()[index],
                )))
            }
            // ECMA-262 22.1.3.17 `padStart` and 22.1.3.18 `padEnd`, which is
            // §22.1.3.17.2 `StringPad` over code units.
            //
            // Step 4 of `StringPad` is "the String value consisting of repeated
            // concatenations of fillString **truncated to length fillLength**",
            // and `fillLength` is `maxLength - stringLength` measured in code
            // units. Two consequences an implementation that repeats the
            // filler's *first code point* gets wrong:
            //
            //  - a multi-unit filler alternates rather than repeating one
            //    character: `'abc'.padStart(6, 'xy')` is `'xyxabc'`, not
            //    `'xxxabc'`; and
            //  - the truncation boundary is a code-unit boundary, so an astral
            //    filler *can* be cut in half. `''.padStart(3, '\u{1F600}')` is
            //    `'\uD83D\uDE00\uD83D'` - three code units whose last is a
            //    lone high surrogate. That is the specified answer, and it is
            //    the same rule that lets `slice` cut a pair in half.
            NativeFunction::StrPadStart | NativeFunction::StrPadEnd => {
                let text = self.require_string_receiver(dom, receiver)?;
                // Step 2 is `ToLength(maxLength)`, which truncates toward zero
                // and clamps a negative or non-finite argument to 0.
                let target =
                    self.to_length_value(dom, arguments.first().unwrap_or(&JsValue::Number(0.0)))?;
                // The engine's materialization cap is the bound here for the same
                // reason it bounds every other array/string materialization: a
                // `padStart(1e9)` must not allocate a gigabyte.
                if target > MAX_MATERIALIZED_ELEMENTS as f64 {
                    return Err(
                        self.range_error("String.prototype pad length exceeds the engine limit")
                    );
                }
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "the cap above bounds the target to the materialization limit"
                )]
                let target = target as usize;
                let current = text.len();
                if current >= target {
                    return Ok(JsValue::String(text));
                }
                let filler = match arguments.get(1) {
                    Some(JsValue::Undefined) | None => vec![0x20],
                    Some(value) => {
                        let filler_text = self.to_string_coerced(dom, value)?;
                        filler_text.units().to_vec()
                    }
                };
                // Step 3 of `StringPad`: an empty filler pads by nothing at all.
                if filler.is_empty() {
                    return Ok(JsValue::String(text));
                }
                let fill_length = target - current;
                let mut padding: Vec<u16> = Vec::with_capacity(fill_length);
                while padding.len() < fill_length {
                    // `filler` is non-empty, so the inner loop always appends at
                    // least one unit and this terminates.
                    for unit in &filler {
                        if padding.len() == fill_length {
                            break;
                        }
                        padding.push(*unit);
                    }
                }
                let padding = utf16::JsString::from_units(&padding);
                let mut units = text.units().to_vec();
                if function == NativeFunction::StrPadStart {
                    let mut padded = padding.units().to_vec();
                    padded.append(&mut units);
                    units = padded;
                } else {
                    units.extend(padding.units().to_vec());
                }
                Ok(JsValue::String(utf16::JsString::from_units(&units)))
            }
            NativeFunction::StrTrimStart => self.string_trim_end(dom, receiver, true),
            NativeFunction::StrTrimEnd => self.string_trim_end(dom, receiver, false),
            // ECMA-262 22.1.3.19 `String.prototype.repeat`. A negative or
            // infinite count is a `RangeError` from `StringRepeat`, and a `NaN`
            // count is `0` because `ToIntegerOrInfinity(NaN)` is 0. The copies
            // are of the *code-unit sequence*, so `'\uD83D'.repeat(2)` is two
            // lone surrogates rather than one pair: `repeat` neither splits a
            // pair nor joins two halves that were not one.
            NativeFunction::StrRepeat => {
                let text = self.require_string_receiver(dom, receiver)?;
                let count = self.optional_integer_value(dom, arguments.first())?;
                if count < 0.0 || !count.is_finite() {
                    return Err(self.range_error("String.prototype.repeat count is out of range"));
                }
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "the range check above bounds the count to a non-negative integer"
                )]
                let count = count as usize;
                let units = text.units();
                // An empty string repeated any number of times is empty, and
                // the copy loop below would otherwise spin for the whole count.
                if units.is_empty() {
                    return Ok(JsValue::String((String::new()).into()));
                }
                let total = units
                    .len()
                    .checked_mul(count)
                    .filter(|total| *total <= MAX_MATERIALIZED_ELEMENTS);
                let Some(total) = total else {
                    return Err(
                        self.range_error("String.prototype.repeat result exceeds the engine limit")
                    );
                };
                let mut repeated: Vec<u16> = Vec::with_capacity(total);
                for _ in 0..count {
                    repeated.extend_from_slice(units);
                }
                Ok(JsValue::String(utf16::JsString::from_units(&repeated)))
            }
            NativeFunction::StrNormalize => {
                // ToString(this) precedes ToString(form), including box hooks.
                let text = self.require_string_receiver(dom, receiver)?;
                let form = match arguments.first() {
                    None | Some(JsValue::Undefined) => NormalizationForm::Nfc,
                    Some(value) => {
                        let form = self.to_string_coerced(dom, value)?;
                        NormalizationForm::parse(&form)
                            .ok_or_else(|| self.range_error("invalid Unicode normalization form"))?
                    }
                };
                normalize_js_string(text, form)
                    .map(JsValue::String)
                    .ok_or_else(|| self.range_error("Invalid string length"))
            }
            // ECMA-402 20.1.1 overrides the legacy comparison with the
            // same locale-sensitive ordering and options as Intl.Collator.
            NativeFunction::StrLocaleCompare => {
                let text = self.require_string_receiver(dom, receiver)?;
                let that = arguments.first().cloned().unwrap_or(JsValue::Undefined);
                let other = self.to_string_coerced(dom, &that)?;
                self.intl_compare_strings(dom, &text, &other, arguments.get(1), arguments.get(2))
            }
            // ECMA-262 22.1.3.20 `String.prototype.replaceAll`. A RegExp search
            // value must carry `g` (a `TypeError` otherwise), and its `@@replace`
            // method takes over; a string search value is replaced everywhere.
            NativeFunction::StrReplaceAll => {
                let search = arguments.first().cloned().unwrap_or(JsValue::Undefined);
                let replacement = arguments.get(1).cloned().unwrap_or(JsValue::Undefined);
                if let JsValue::Object(object) = search
                    && self.is_regexp(dom, &search)?
                {
                    let flags = self.get_member(dom, object, "flags")?;
                    if matches!(flags, JsValue::Undefined | JsValue::Null) {
                        return Err(JsError::type_error("RegExp flags are not coercible"));
                    }
                    let flags = self.to_string_value(dom, &flags)?;
                    if !flags.to_lossy().contains('g') {
                        return Err(JsError::type_error(
                            "String.prototype.replaceAll must be called with a global RegExp",
                        ));
                    }
                }
                if !matches!(search, JsValue::Undefined | JsValue::Null)
                    && let Some(replacer) = self.symbol_method_of(dom, &search, "@@replace")?
                {
                    // Step 2.d.i passes `this` as the caller gave it, before any
                    // `ToString`; `delegate_this` says what that is for each receiver.
                    return self.call_with_this(
                        dom,
                        replacer,
                        &[self.delegate_this(receiver), replacement],
                        search,
                    );
                }
                // ECMA-262 22.1.3.20 step 3 converts `this` before step 4 converts
                // the search value.
                let text = self.require_string_receiver(dom, receiver)?;
                let needle = self.to_string_coerced(dom, &search)?;
                self.string_replace_all_literal(dom, &text, &needle, &replacement)
            }
            // ECMA-262 B.2.2.2 - B.2.2.14 `CreateHTML`, the Annex B HTML methods.
            // The receiver is `RequireObjectCoercible` and `ToString`ed before
            // the attribute value is converted, which is the order the spec
            // gives. A `"` in the attribute value becomes `&quot;`, and nothing
            // else in the receiver or the value is escaped.
            NativeFunction::StrHtml(index) => {
                let (_, tag, attribute) = HTML_METHODS[index];
                let text = self.require_string_receiver(dom, receiver)?;
                let mut output: Vec<u16> = Vec::new();
                if attribute.is_empty() {
                    output.extend(format!("<{tag}>").encode_utf16());
                } else {
                    let value = arguments.first().cloned().unwrap_or(JsValue::Undefined);
                    let value = self.to_string_coerced(dom, &value)?;
                    output.extend(format!("<{tag} {attribute}=\"").encode_utf16());
                    for unit in value.units() {
                        if *unit == u16::from(b'"') {
                            output.extend("&quot;".encode_utf16());
                        } else {
                            output.push(*unit);
                        }
                    }
                    output.extend("\">".encode_utf16());
                }
                output.extend_from_slice(text.units());
                output.extend(format!("</{tag}>").encode_utf16());
                Ok(JsValue::String(JsString::from_unit_vec(output)))
            }
            // ECMA-262 22.1.3.10 `String.prototype.isWellFormed` and 22.1.3.32
            // `String.prototype.toWellFormed` (ES2024). A lone surrogate is the
            // one thing a well-formed string cannot hold, and this engine keeps
            // the lone surrogates a well-formed string cannot contain. A valid
            // pair is one scalar, so the check is on the decoded units.
            // `toWellFormed` replaces each unpaired surrogate with U+FFFD.
            NativeFunction::StrIsWellFormed => {
                let text = self.require_string_receiver(dom, receiver)?;
                Ok(JsValue::Boolean(text.is_well_formed()))
            }
            NativeFunction::StrToWellFormed => {
                let text = self.require_string_receiver(dom, receiver)?;
                // Each unpaired surrogate becomes U+FFFD; paired units stay.
                let units: Vec<u16> = char::decode_utf16(text.units().iter().copied())
                    .flat_map(|unit| {
                        let character = unit.unwrap_or(char::REPLACEMENT_CHARACTER);
                        let mut encoded = [0_u16; 2];
                        character.encode_utf16(&mut encoded).to_vec()
                    })
                    .collect();
                Ok(JsValue::String(JsString::from_unit_vec(units)))
            }
            // ECMA-262 B.2.2.1 `String.prototype.substr`, over code units, in
            // the spec's own arithmetic on `ToIntegerOrInfinity` values.
            //
            // Steps 5-7 clamp `intStart` into `[0, size]`: a negative start
            // counts from the end and an infinite one clamps to the nearest
            // bound. Steps 8-9 clamp `intLength` into `[0, size]`, and step 10
            // ends the run at `min(intStart + intLength, size)`. Every clamp
            // happens before any index is formed, so `+Infinity` never reaches
            // a `usize` conversion: it is `size` by step 7 and the slice below
            // is always in range.
            NativeFunction::StringSubstr => {
                let text = self.require_string_receiver(dom, receiver)?;
                let units = text.units();
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "a code-unit length is a usize and f64 represents every usize on this target"
                )]
                let size = units.len() as f64;
                let start = self.optional_integer_value(dom, arguments.first())?;
                let start = if start < 0.0 {
                    (size + start).max(0.0)
                } else {
                    start.min(size)
                };
                let length = match arguments.get(1) {
                    None | Some(JsValue::Undefined) => size,
                    Some(value) => self.to_integer_value(dom, value)?,
                };
                let length = length.max(0.0).min(size);
                let end = (start + length).min(size);
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "start and end are integers clamped into [0, size] above"
                )]
                let (start, end) = (start as usize, end as usize);
                Ok(JsValue::String(utf16::JsString::from_units(
                    &units[start..end],
                )))
            }
            other => self.dispatch_regexp_native(dom, other, receiver, arguments),
        }
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "positions are validated against the string length first"
)]
pub(in crate::runtime) fn valid_position(position: f64, length: usize) -> Option<usize> {
    if !position.is_finite() {
        return None;
    }
    let position = position.floor();
    if position < 0.0 {
        return None;
    }
    #[allow(clippy::cast_precision_loss, reason = "length fits exactly")]
    let length = length as f64;
    if position >= length {
        return None;
    }
    Some(position as usize)
}

/// ECMA-262 22.1.3.2 `String.prototype.charAt`: "the substring of string from
/// position to position + 1" over code units.
///
/// A position inside a surrogate pair returns that single code unit, so
/// `'\u{1F600}'.charAt(0)` is the lone high surrogate `'\uD83D'`. That is the
/// specified answer and it is the reason `codePointAt` exists; an
/// implementation that returned the whole character here could not reach the
/// trailing half at all, and `substring(0, 1)` would disagree with `charAt(0)`
/// even though the specification defines the first *in terms of* the second.
pub(in crate::runtime) fn char_at_value(units: &[u16], position: f64) -> JsValue {
    match valid_position(position, units.len()) {
        Some(position) => JsValue::String(utf16::JsString::from_unit(units[position])),
        None => JsValue::String((String::new()).into()),
    }
}

/// Collect spans of every non-overlapping match honouring empty-match
/// advancement; used by global matching.
/// Split `input` around each match of `compiled`, returning piece spans.
/// `String.prototype.split` with a **non-empty** literal separator, over code
/// units.
///
/// The search is a substring search, so it is a code-unit search: splitting
/// `'\u{1F600}a'` on `'\uDE00'` yields `['\u{1F600}', 'a']` because unit 1 *is*
/// `0xDE00`. `str::split` on the engine's own `String` cannot express that,
/// because the trailing half of a pair is not a separate value there - the
/// engine represents the whole pair as one scalar.
pub(in crate::runtime) fn split_by_units(
    text: &JsString,
    separator: &JsString,
    limit: usize,
) -> Vec<JsString> {
    let units = text.units();
    let needle = separator.units();
    let mut pieces = Vec::new();
    let mut cursor = 0usize;
    while pieces.len() < limit {
        let found = (cursor..=units.len().saturating_sub(needle.len()))
            .find(|start| units[*start..].starts_with(needle));
        let Some(found) = found else {
            pieces.push(utf16::JsString::from_units(&units[cursor..]));
            break;
        };
        pieces.push(utf16::JsString::from_units(&units[cursor..found]));
        cursor = found + needle.len();
    }
    pieces
}

/// ECMA-262 22.1.1's `WhiteSpace` and `LineTerminator` productions, which is
/// the set `trim`/`trimStart`/`trimEnd` remove and the set
/// `String.prototype.split` splits on.
///
/// `str::trim` is not this set: it also removes U+0085 (NEL), which
/// JavaScript does not treat as whitespace. Keeping the predicate explicit is
/// the difference between `" \u{85}x ".trimStart()` answering `"x"` and
/// answering `"\u{85}x "`.
pub(in crate::runtime) fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// Whether the native is a `String.prototype` method whose receiver may be a
/// primitive string that needs a transient wrapper.
#[allow(dead_code, reason = "retained for potential future use")]
pub(in crate::runtime) fn is_string_native(function: NativeFunction) -> bool {
    matches!(
        function,
        NativeFunction::StrCharAt
            | NativeFunction::StrCharCodeAt
            | NativeFunction::StrIndexOf
            | NativeFunction::StrLastIndexOf
            | NativeFunction::StrIncludes
            | NativeFunction::StrStartsWith
            | NativeFunction::StrEndsWith
            | NativeFunction::StrSlice
            | NativeFunction::StrSubstring
            | NativeFunction::StrToLowerCase
            | NativeFunction::StrToUpperCase
            | NativeFunction::StrToLocaleLowerCase
            | NativeFunction::StrToLocaleUpperCase
            | NativeFunction::StrTrim
            | NativeFunction::StrNormalize
            | NativeFunction::StrSplit
            | NativeFunction::StrReplace
            | NativeFunction::StrMatch
            | NativeFunction::StrMatchAll
            | NativeFunction::StrSearch
            | NativeFunction::StrConcat
            | NativeFunction::StrToString
    )
}

impl JsRuntime {
    /// Pass symbol-protocol delegates the original `RequireObjectCoercible`
    /// receiver. Explicit wrappers retain identity and are not converted first.
    pub(in crate::runtime) fn delegate_this(&self, receiver: ObjectId) -> JsValue {
        self.primitive_receiver
            .clone()
            .unwrap_or(JsValue::Object(receiver))
    }

    /// Resolve the string a `%String.prototype%` method operates on:
    /// `ToString(this)` after `RequireObjectCoercible` (ECMA-262 22.1.3 step 1-2).
    /// A nullish receiver never reaches here, because the native call path
    /// refuses it first (see `NativeFunction::requires_coercible_this`).
    /// Actual objects, including String wrappers, run `ToPrimitive` with the
    /// string hint, so their own or inherited conversion hooks are observable.
    pub(in crate::runtime) fn require_string_receiver(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
    ) -> Result<JsString, JsError> {
        if let Some(value) = &self.primitive_receiver {
            return match value {
                JsValue::String(text) => Ok(text.clone()),
                JsValue::Symbol(_) => Err(JsError::type_error(
                    "Cannot convert a Symbol value to a string",
                )),
                other => Ok(other.to_js_string()),
            };
        }
        self.to_string_coerced(dom, &JsValue::Object(receiver))
    }

    /// ECMA-262 7.1.17 `ToString`, for a value that may be an object. Unlike
    /// the `String(value)` conversion, a symbol is a `TypeError` here, both
    /// directly and when `ToPrimitive` produces one.
    pub(in crate::runtime) fn to_string_coerced(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
    ) -> Result<JsString, JsError> {
        self.to_string_value(dom, value)
    }

    /// Brand-check the receiver required by `String.prototype.toString` and
    /// `String.prototype.valueOf`, which throw on non-string objects.
    pub(in crate::runtime) fn require_string_object(
        &self,
        receiver: ObjectId,
    ) -> Result<JsString, JsError> {
        if let Some(JsValue::String(text)) = &self.primitive_receiver {
            return Ok(text.clone());
        }
        match self.realm.host(receiver) {
            Some(ObjectHost::StringPrimitive(text)) => Ok(text.clone()),
            other => Err(JsError::type_error(format!(
                "incompatible String method receiver (host {other:?})"
            ))),
        }
    }

    /// ECMA-262 22.1.2.4 `String.raw(template, ...substitutions)`.
    ///
    /// The literals are the template object's `raw` property, not the template
    /// itself, so a template that omits `raw` is a `TypeError` rather than an
    /// empty answer. A substitution is spliced only *between* two literals, so
    /// a call that supplies fewer substitutions than literals appends nothing
    /// instead of stringifying a hole.
    pub(in crate::runtime) fn string_raw(
        &mut self,
        dom: &mut Dom,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let Some(template) = arguments.first() else {
            return Err(JsError::type_error("String.raw requires a template object"));
        };
        // Step 2/3: `ToObject(template)` then `ToObject(Get(template, "raw"))`.
        // Both throw for `null`/`undefined` and for a missing `raw`, which is
        // what an object that only looks array-like answers.
        // Every read is a [[Get]], so an accessor `raw` or `length` runs.
        let cooked = self.to_object(template)?;
        let raw = self.get_member(dom, cooked, "raw")?;
        let literals = self.to_object(&raw)?;
        // Step 4: `LengthOfArrayLike`.
        let length = self.get_member(dom, literals, "length")?;
        let length = self.to_length_value(dom, &length)?;
        if length > MAX_MATERIALIZED_ELEMENTS as f64 {
            return Err(
                self.range_error("String.raw template literal count exceeds the engine limit")
            );
        }
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "to_length is a non-negative integer already bounded by the materialization cap"
        )]
        let count = length as usize;
        // Step 5: an empty `raw` contributes nothing at all, not one `undefined`.
        let mut output: Vec<u16> = Vec::new();
        for index in 0..count {
            // Steps 8.a-8.c: each literal is read and then converted with `ToString`.
            let literal = self.get_member(dom, literals, &index.to_string())?;
            output.extend_from_slice(self.to_string_coerced(dom, &literal)?.units());
            // Step 8.d: the final literal ends the string; step 8.e splices a
            // substitution only when a later literal still follows.
            if index + 1 == count {
                break;
            }
            if let Some(substitution) = arguments.get(index + 1) {
                output.extend_from_slice(self.to_string_coerced(dom, substitution)?.units());
            }
        }
        Ok(JsValue::String(JsString::from_unit_vec(output)))
    }

    /// ECMA-262 22.1.3.2 `String.prototype.charAt`, over code units.
    pub(in crate::runtime) fn string_char_at(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let text = self.require_string_receiver(dom, receiver)?;
        let position = self.optional_integer_value(dom, arguments.first())?;
        Ok(char_at_value(text.units(), position))
    }

    /// ECMA-262 22.1.3.3 `String.prototype.charCodeAt`: "the numeric value of
    /// the code unit at index position", so a surrogate half reports its own
    /// 16-bit value - `'\u{1F600}'.charCodeAt(0)` is `0xD83D` and
    /// `charCodeAt(1)` is `0xDE00`. It is the method whose index is a code-unit
    /// offset and whose answer is a code unit, so it is the direct evidence
    /// that this engine addresses strings in code units.
    pub(in crate::runtime) fn string_char_code_at(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let text = self.require_string_receiver(dom, receiver)?;
        let position = self.optional_integer_value(dom, arguments.first())?;
        let units = text.units();
        let Some(position) = valid_position(position, units.len()) else {
            return Ok(JsValue::Number(f64::NAN));
        };
        Ok(JsValue::Number(f64::from(units[position])))
    }

    pub(in crate::runtime) fn string_from_char_code(
        &mut self,
        dom: &mut Dom,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        // `String.fromCharCode(c)` is the character-building primitive every
        // obfuscated string decoder and many polyfills run in a tight loop.
        // One argument skips the intermediate Vec entirely.
        if let [value] = arguments {
            let number = self.to_number_value(dom, value)?;
            let integer = if number.is_finite() {
                number.trunc()
            } else {
                0.0
            };
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "ECMAScript fromCharCode wraps every numeric argument modulo 2^16"
            )]
            let unit = integer.rem_euclid(65_536.0) as u16;
            return Ok(JsValue::String(utf16::JsString::from_unit(unit)));
        }
        let mut units = Vec::with_capacity(arguments.len());
        for value in arguments {
            let number = self.to_number_value(dom, value)?;
            let integer = if number.is_finite() {
                number.trunc()
            } else {
                0.0
            };
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "ECMAScript fromCharCode wraps every numeric argument modulo 2^16"
            )]
            let unit = integer.rem_euclid(65_536.0) as u16;
            units.push(unit);
        }
        // This is the *same* code-unit-to-engine-string conversion every
        // substring result goes through, which is what makes
        // `String.fromCharCode(0xD83D, 0xDE00).length === 2` agree with
        // `'\u{1F600}'.length`: both are the length of the code-unit sequence.
        Ok(JsValue::String(utf16::JsString::from_units(&units)))
    }

    pub(in crate::runtime) fn string_from_code_point(
        &mut self,
        dom: &mut Dom,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let mut units: Vec<u16> = Vec::with_capacity(arguments.len());
        for value in arguments {
            let number = self.to_number_value(dom, value)?;
            if !number.is_finite()
                || number.fract() != 0.0
                || !(0.0..=1_114_111.0).contains(&number)
            {
                return Err(self.range_error("invalid code point"));
            }
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "the preceding range and integer checks guarantee a code point input"
            )]
            let code = number as u32;
            // ECMA-262 22.1.2.2 accepts a surrogate value too, and it is kept as
            // the one code unit it names, so `fromCodePoint(0xD800).charCodeAt(0)`
            // is 0xD800.
            utf16::push_code_point(&mut units, code);
        }
        Ok(JsValue::String(JsString::from_unit_vec(units)))
    }

    /// ECMA-262 22.1.3.9 `indexOf` and 22.1.3.11 `lastIndexOf`, which are
    /// §6.1.4.1 `StringIndexOf` and §6.1.4.2 `StringLastIndexOf` over code
    /// units.
    ///
    /// Comparing code units rather than scalars is what makes a lone-surrogate
    /// needle findable: `'\u{1F600}'.indexOf('\uDE00')` is `1`, because unit 1
    /// *is* `0xDE00` even though it is the trailing half of a pair. An
    /// implementation that searches by code point cannot answer that at all.
    pub(in crate::runtime) fn string_index_of(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
        from_end: bool,
    ) -> Result<JsValue, JsError> {
        let text = self.require_string_receiver(dom, receiver)?;
        let search = arguments.first().unwrap_or(&JsValue::Undefined);
        let needle = self.to_string_coerced(dom, search)?;
        let units = text.units();
        let needle = needle.units();
        let length = units.len();
        let start = if from_end {
            // §22.1.3.12 steps 3-4: `ToNumber(position)`, where NaN means +∞, so
            // an absent position searches from the end.
            let number =
                self.to_number_value(dom, arguments.get(1).unwrap_or(&JsValue::Undefined))?;
            if number.is_nan() {
                length
            } else {
                clamp_position(integer_or_infinity(number), length)
            }
        } else {
            // §22.1.3.9 steps 3-4: `ToIntegerOrInfinity(position)`, absent is 0.
            let position = self.optional_integer_value(dom, arguments.get(1))?;
            clamp_position(position, length)
        };
        // §6.1.4.1 `StringIndexOf` and §6.1.4.2 `StringLastIndexOf`: the empty
        // needle is found at the clamped position itself.
        let found = if needle.len() > length {
            None
        } else if from_end {
            (0..=start.min(length - needle.len()))
                .rev()
                .find(|index| units[*index..].starts_with(needle))
        } else {
            (start..=length - needle.len()).find(|index| units[*index..].starts_with(needle))
        };
        Ok(match found {
            #[allow(
                clippy::cast_precision_loss,
                reason = "string lengths stay far below any precision boundary"
            )]
            Some(position) => JsValue::Number(position as f64),
            None => JsValue::Number(-1.0),
        })
    }

    /// ECMA-262 22.1.3.8 `String.prototype.includes`: `StringIndexOf` over code
    /// units from the clamped position, after rejecting a `RegExp` search value.
    pub(in crate::runtime) fn string_includes(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let text = self.require_string_receiver(dom, receiver)?;
        let search = arguments.first().unwrap_or(&JsValue::Undefined);
        if self.is_regexp(dom, search)? {
            return Err(JsError::type_error(
                "First argument to String.prototype.includes must not be a regular expression",
            ));
        }
        let needle = self.to_string_coerced(dom, search)?;
        let position = self.optional_integer_value(dom, arguments.get(1))?;
        let units = text.units();
        let needle = needle.units();
        let start = clamp_position(position, units.len());
        let found = needle.len() <= units.len()
            && (start..=units.len() - needle.len()).any(|index| units[index..].starts_with(needle));
        Ok(JsValue::Boolean(found))
    }

    /// ECMA-262 22.1.3.24 `startsWith` and 22.1.3.7 `endsWith`, which compare
    /// the code-unit substring at the clamped end of the string against the
    /// search value. A `RegExp` search value is a `TypeError` for both.
    pub(in crate::runtime) fn string_starts_or_ends_with(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
        starts: bool,
    ) -> Result<JsValue, JsError> {
        let text = self.require_string_receiver(dom, receiver)?;
        let search = arguments.first().unwrap_or(&JsValue::Undefined);
        if self.is_regexp(dom, search)? {
            return Err(JsError::type_error(
                "First argument to String.prototype.startsWith/endsWith must not be a regular expression",
            ));
        }
        let needle = self.to_string_coerced(dom, search)?;
        let units = text.units();
        let needle = needle.units();
        let length = units.len();
        let matched = if starts {
            // §22.1.3.24 steps 6-9: `ToIntegerOrInfinity(position)`, absent is 0.
            let start = clamp_position(self.optional_integer_value(dom, arguments.get(1))?, length);
            start + needle.len() <= length && &units[start..start + needle.len()] == needle
        } else {
            // §22.1.3.7 steps 6-8: an absent end position is the length.
            let end = match arguments.get(1) {
                None | Some(JsValue::Undefined) => length,
                Some(value) => clamp_position(self.to_integer_value(dom, value)?, length),
            };
            end >= needle.len() && &units[end - needle.len()..end] == needle
        };
        Ok(JsValue::Boolean(matched))
    }

    /// ECMA-262 22.1.3.22 `String.prototype.slice`, over code units: both
    /// bounds are `ToClampedIndex` and step 6 returns empty when `from ≥ to`.
    pub(in crate::runtime) fn string_slice(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let text = self.require_string_receiver(dom, receiver)?;
        let units = text.units();
        #[allow(
            clippy::cast_precision_loss,
            reason = "a code-unit length is a usize and f64 represents every usize on this target"
        )]
        let length = units.len() as f64;
        // Step 6-7: a negative bound counts from the end and clamps at 0; a
        // positive one clamps at the length. Working in f64 means an infinite
        // bound is clamped before it is ever an index.
        let bound = |value: f64| {
            if value < 0.0 {
                (length + value).max(0.0)
            } else {
                value.min(length)
            }
        };
        let start = bound(self.optional_integer_value(dom, arguments.first())?);
        let end = match arguments.get(1) {
            None | Some(JsValue::Undefined) => length,
            Some(value) => bound(self.to_integer_value(dom, value)?),
        };
        // Step 8: an empty or reversed range is the empty string.
        if start >= end {
            return Ok(JsValue::String((String::new()).into()));
        }
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "both bounds are clamped into [0, length] above"
        )]
        let (start, end) = (start as usize, end as usize);
        Ok(JsValue::String(utf16::JsString::from_units(
            &units[start..end],
        )))
    }

    /// ECMA-262 22.1.3.25 `String.prototype.substring`, over code units: both
    /// bounds are clamped into `[0, length]` and step 6 takes
    /// `from = min(finalStart, finalEnd)`, so reversed bounds are swapped
    /// rather than yielding the empty String.
    pub(in crate::runtime) fn string_substring(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let text = self.require_string_receiver(dom, receiver)?;
        let units = text.units();
        #[allow(
            clippy::cast_precision_loss,
            reason = "a code-unit length is a usize and f64 represents every usize on this target"
        )]
        let length = units.len() as f64;
        // Steps 4-7: a negative bound is 0 rather than an offset from the end,
        // which is what distinguishes `substring` from `slice`.
        let start = self
            .optional_integer_value(dom, arguments.first())?
            .max(0.0)
            .min(length);
        let end = match arguments.get(1) {
            None | Some(JsValue::Undefined) => length,
            Some(value) => self.to_integer_value(dom, value)?.max(0.0).min(length),
        };
        // Step 8 swaps reversed bounds.
        let (from, to) = (start.min(end), start.max(end));
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "both bounds are clamped into [0, length] above"
        )]
        let (from, to) = (from as usize, to as usize);
        Ok(JsValue::String(utf16::JsString::from_units(
            &units[from..to],
        )))
    }

    /// Map each run of well-formed text with `convert`, passing unpaired
    /// surrogates through unchanged. The run boundary is the lone unit, so a
    /// context-sensitive mapping (final sigma) sees the same text it would
    /// see in a string that has no surrogate at all.
    fn map_well_formed_runs(units: &[u16], convert: impl Fn(&str) -> String) -> Vec<u16> {
        let mut output: Vec<u16> = Vec::with_capacity(units.len());
        let mut run = String::new();
        for unit in char::decode_utf16(units.iter().copied()) {
            match unit {
                Ok(character) => run.push(character),
                Err(error) => {
                    output.extend(convert(&run).encode_utf16());
                    run.clear();
                    output.push(error.unpaired_surrogate());
                }
            }
        }
        output.extend(convert(&run).encode_utf16());
        output
    }

    pub(in crate::runtime) fn string_to_case(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        upper: bool,
    ) -> Result<JsValue, JsError> {
        let text = self.require_string_receiver(dom, receiver)?;
        let units = if upper {
            Self::map_well_formed_runs(text.units(), str::to_uppercase)
        } else {
            Self::map_well_formed_runs(text.units(), str::to_lowercase)
        };
        Ok(JsValue::String(JsString::from_unit_vec(units)))
    }

    /// Locale case conversion validates every locale identifier observable
    /// in the argument before applying contextual Unicode case mappings.
    /// Unpaired UTF-16 surrogates remain exact and separate context runs.
    pub(in crate::runtime) fn string_to_locale_case(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
        upper: bool,
    ) -> Result<JsValue, JsError> {
        let text = self.require_string_receiver(dom, receiver)?;
        let locale = self.intl_case_mapping_locale(dom, arguments.first())?;
        let mapper = icu_casemap::CaseMapper::new();
        let units = Self::map_well_formed_runs(text.units(), |run| {
            if upper {
                mapper.uppercase_to_string(run, &locale).into_owned()
            } else {
                mapper.lowercase_to_string(run, &locale).into_owned()
            }
        });
        Ok(JsValue::String(JsString::from_unit_vec(units)))
    }

    /// ECMA-262 22.1.3.30 `String.prototype.trim`: `TrimString` over the
    /// `WhiteSpace` and `LineTerminator` code points, which is not Rust's
    /// `char::is_whitespace` set (U+FEFF is trimmed, and U+0085 is not).
    pub(in crate::runtime) fn string_trim(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
    ) -> Result<JsValue, JsError> {
        self.string_trim_ends(dom, receiver, true, true)
    }

    /// ECMA-262 22.1.3.31 `trimStart` and 22.1.3.32 `trimEnd`, which are `trim`
    /// restricted to one end. Whitespace code points are all in the BMP, so the
    /// check runs on single code units and never splits a pair.
    pub(in crate::runtime) fn string_trim_end(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        start: bool,
    ) -> Result<JsValue, JsError> {
        self.string_trim_ends(dom, receiver, start, !start)
    }

    fn string_trim_ends(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        trim_start: bool,
        trim_end: bool,
    ) -> Result<JsValue, JsError> {
        let text = self.require_string_receiver(dom, receiver)?;
        let units = text.units();
        let is_space = |unit: &u16| char::from_u32(u32::from(*unit)).is_some_and(is_js_whitespace);
        let mut from = 0;
        let mut to = units.len();
        if trim_start {
            while from < to && is_space(&units[from]) {
                from += 1;
            }
        }
        if trim_end {
            while to > from && is_space(&units[to - 1]) {
                to -= 1;
            }
        }
        Ok(JsValue::String(JsString::from_units(&units[from..to])))
    }

    /// Append a replacement fragment without exceeding the existing engine
    /// cap for eagerly materialized strings (the same one repeat/pad use).
    /// Check the actual UTF-16 length before reserving or copying; never
    /// materialize an impossible capture expansion and then check its size.
    pub(in crate::runtime) fn append_replacement_units(
        &mut self,
        output: &mut Vec<u16>,
        units: &[u16],
    ) -> Result<(), JsError> {
        let Some(total) = output
            .len()
            .checked_add(units.len())
            .filter(|total| *total <= MAX_MATERIALIZED_ELEMENTS)
        else {
            return Err(self.range_error("Invalid string length"));
        };
        if total > output.capacity() {
            // Amortized, fallible growth, with capacity itself bounded by
            // the cap. Reserving an exact length for each code unit would
            // otherwise make a normal replacement quadratic.
            let capacity = output
                .capacity()
                .saturating_mul(2)
                .max(8)
                .max(total)
                .min(MAX_MATERIALIZED_ELEMENTS);
            output
                .try_reserve_exact(capacity - output.len())
                .map_err(|_| self.range_error("Invalid string length"))?;
        }
        output.extend_from_slice(units);
        Ok(())
    }

    /// `replaceAll` with a **string** search value: every non-overlapping
    /// occurrence uses the same `GetSubstitution` as `replace`, over UTF-16
    /// code units. An empty needle matches every boundary, including both
    /// ends and either half of a surrogate pair.
    pub(in crate::runtime) fn string_replace_all_literal(
        &mut self,
        dom: &mut Dom,
        text: &JsString,
        needle: &JsString,
        replacement: &JsValue,
    ) -> Result<JsValue, JsError> {
        let units = text.units();
        let pattern = needle.units();
        let replacer = match replacement {
            JsValue::Object(callable) if Self::is_callable_object(*callable, &self.realm) => {
                Some(*callable)
            }
            _ => None,
        };
        let template = if replacer.is_some() {
            JsString::empty()
        } else {
            // ToString can have observable side effects, including throwing,
            // and must happen once even if there are no matches.
            self.to_string_value(dom, replacement)?
        };
        let mut output = Vec::new();
        let mut next_source = 0usize;
        let mut search_from = 0usize;
        let mut found = false;
        while let Some(position) = Self::find_units(units, pattern, search_from) {
            found = true;
            let produced = if let Some(callable) = replacer {
                let result = self.call(
                    dom,
                    callable,
                    &[
                        JsValue::String(needle.clone()),
                        JsValue::Number(position as f64),
                        JsValue::String(text.clone()),
                    ],
                )?;
                self.to_string_value(dom, &result)?
            } else {
                JsString::from_unit_vec(self.get_substitution(
                    dom,
                    pattern,
                    units,
                    position,
                    &[],
                    &JsValue::Undefined,
                    template.units(),
                )?)
            };
            // Compute the actual replacement (including its callback) before
            // appending the preceding unchanged segment and the replacement.
            self.append_replacement_units(&mut output, &units[next_source..position])?;
            self.append_replacement_units(&mut output, produced.units())?;
            next_source = position + pattern.len();
            search_from = position + pattern.len().max(1);
        }
        if !found {
            // An unchanged string is already materialized; no allocation or
            // resource error is needed just to return it.
            return Ok(JsValue::String(text.clone()));
        }
        self.append_replacement_units(&mut output, &units[next_source..])?;
        Ok(JsValue::String(JsString::from_unit_vec(output)))
    }

    /// §22.1.3.3 `String.prototype.concat`, which is a code-unit
    /// concatenation like `+`: two lone surrogates either side of a join become
    /// one pair, because the result is read back as a code-unit sequence.
    pub(in crate::runtime) fn string_concat(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let text = self.require_string_receiver(dom, receiver)?;
        let mut parts = Vec::with_capacity(arguments.len());
        let mut total = text.len();
        for argument in arguments {
            let part = self.to_string_coerced(dom, argument)?;
            total = total.saturating_add(part.len());
            parts.push(part);
        }
        let mut units = Vec::with_capacity(total);
        units.extend_from_slice(text.units());
        for part in &parts {
            units.extend_from_slice(part.units());
        }
        Ok(JsValue::String(utf16::JsString::from_unit_vec(units)))
    }

    /// Split by a literal separator or a regular expression.
    pub(in crate::runtime) fn string_split(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let separator = arguments.first().cloned().unwrap_or(JsValue::Undefined);
        let limit = arguments.get(1).cloned().unwrap_or(JsValue::Undefined);
        // ECMA-262 22.1.3.23 steps 2-3: a `@@split` method takes over before
        // `this` is converted, and it is handed `this` as the caller gave it.
        if !matches!(separator, JsValue::Undefined | JsValue::Null)
            && let Some(splitter) = self.symbol_method_of(dom, &separator, "@@split")?
        {
            return self.call_with_this(
                dom,
                splitter,
                &[self.delegate_this(receiver), limit],
                separator,
            );
        }
        let text = self.require_string_receiver(dom, receiver)?;
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "split limits are clamped to the u32 range first"
        )]
        let limit = match &limit {
            JsValue::Undefined => u32::MAX as usize,
            value => {
                let number = self.to_number_value(dom, value)?;
                uint32_of_number(number) as usize
            }
        };
        // Step 5 converts the separator before step 6 returns for a zero limit.
        let separator = match &separator {
            JsValue::Undefined => None,
            value => Some(self.to_string_coerced(dom, value)?),
        };
        if limit == 0 {
            return Ok(JsValue::Object(self.create_array_from_values(&[])?));
        }
        let pieces = match separator {
            None => vec![text],
            // §22.1.3.23: an empty separator "returns the List containing the
            // String values for each code unit", so `'\u{1F600}'.split('')` has
            // two elements. This is the same code-unit notion `length` reports,
            // so `split('')`, `length` and `charAt` agree.
            Some(separator) if separator.is_empty() => text
                .units()
                .iter()
                .take(limit)
                .map(|unit| utf16::JsString::from_unit(*unit))
                .collect(),
            // A non-empty separator is matched as a substring of the code-unit
            // sequence, so `'\u{1F600}a'.split('\uDE00')` splits inside the pair,
            // which a `&str` search could not do.
            Some(separator) => split_by_units(&text, &separator, limit),
        };
        let values = pieces.into_iter().map(JsValue::String).collect::<Vec<_>>();
        Ok(JsValue::Object(self.create_array_from_values(&values)?))
    }

    /// ECMA-262 22.1.3.13 `String.prototype.match`: the `@@match` method of the
    /// argument, or a `RegExp` created from it.
    pub(in crate::runtime) fn string_match(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let regexp = arguments.first().cloned().unwrap_or(JsValue::Undefined);
        if !matches!(regexp, JsValue::Undefined | JsValue::Null)
            && let Some(matcher) = self.symbol_method_of(dom, &regexp, "@@match")?
        {
            return self.call_with_this(dom, matcher, &[self.delegate_this(receiver)], regexp);
        }
        let text = self.require_string_receiver(dom, receiver)?;
        let rx = self.regexp_create(dom, &regexp, "")?;
        self.invoke_symbol(dom, rx, "@@match", &[JsValue::String(text)])
    }

    /// ECMA-262 22.1.3.14 `String.prototype.matchAll`.
    pub(in crate::runtime) fn string_match_all(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let regexp = arguments.first().cloned().unwrap_or(JsValue::Undefined);
        if !matches!(regexp, JsValue::Undefined | JsValue::Null) {
            if let JsValue::Object(object) = regexp
                && self.is_regexp(dom, &regexp)?
            {
                let flags = self.get_member(dom, object, "flags")?;
                if matches!(flags, JsValue::Undefined | JsValue::Null) {
                    return Err(JsError::type_error("RegExp flags are not coercible"));
                }
                let flags = self.to_string_value(dom, &flags)?;
                if !flags.to_lossy().contains('g') {
                    return Err(JsError::type_error(
                        "String.prototype.matchAll called with a non-global RegExp argument",
                    ));
                }
            }
            if let Some(matcher) = self.symbol_method_of(dom, &regexp, "@@matchAll")? {
                return self.call_with_this(dom, matcher, &[self.delegate_this(receiver)], regexp);
            }
        }
        let text = self.require_string_receiver(dom, receiver)?;
        let rx = self.regexp_create(dom, &regexp, "g")?;
        self.invoke_symbol(dom, rx, "@@matchAll", &[JsValue::String(text)])
    }

    /// ECMA-262 22.1.3.21 `String.prototype.search`: the `@@search` method of the
    /// argument, or a `RegExp` created from it. The answer is a code-unit index.
    pub(in crate::runtime) fn string_search(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let regexp = arguments.first().cloned().unwrap_or(JsValue::Undefined);
        if !matches!(regexp, JsValue::Undefined | JsValue::Null)
            && let Some(searcher) = self.symbol_method_of(dom, &regexp, "@@search")?
        {
            return self.call_with_this(dom, searcher, &[self.delegate_this(receiver)], regexp);
        }
        let text = self.require_string_receiver(dom, receiver)?;
        let rx = self.regexp_create(dom, &regexp, "")?;
        self.invoke_symbol(dom, rx, "@@search", &[JsValue::String(text)])
    }

    /// `String.prototype[Symbol.iterator]` (and its `values` alias): a String
    /// Iterator over the receiver's **code points**, sharing
    /// `%IteratorPrototype%` with every other engine iterator so
    /// `getProto(getProto(it))` walks the same chain in polyfills that snapshot
    /// the intrinsic.
    ///
    /// This is the half of the model that walks rather than addresses:
    /// `for...of`, spread and destructuring see one element for one code point,
    /// so `'😀'` iterates once with a value of `length === 2`. Only the
    /// *values* are code points - `length` and every index remain code units.
    pub(in crate::runtime) fn string_iterator(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
    ) -> Result<JsValue, JsError> {
        let text = self.require_string_receiver(dom, receiver)?;
        self.ensure_heap_capacity(1)?;
        Ok(JsValue::Object(self.realm.source_iterator(
            crate::value::SourceIteratorKind::String,
            crate::value::IteratorSource::Text(text),
        )))
    }

    /// `String.prototype.replace` with `$&`, `$1`–`$9`, `` $` ``, `$'`, `$$`
    /// expansion or a replacement function.
    /// ECMA-262 22.1.3.19 `String.prototype.replace`: the `@@replace` method of
    /// the search value, or the first occurrence of the search string.
    pub(in crate::runtime) fn string_replace(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let search = arguments.first().cloned().unwrap_or(JsValue::Undefined);
        let replace_value = arguments.get(1).cloned().unwrap_or(JsValue::Undefined);
        // Step 2.c.i hands `this` to the replacer before any `ToString` of it.
        if !matches!(search, JsValue::Undefined | JsValue::Null)
            && let Some(replacer) = self.symbol_method_of(dom, &search, "@@replace")?
        {
            return self.call_with_this(
                dom,
                replacer,
                &[self.delegate_this(receiver), replace_value],
                search,
            );
        }
        let text = self.require_string_receiver(dom, receiver)?;
        let needle = self.to_string_coerced(dom, &search)?;
        let replacer = match &replace_value {
            JsValue::Object(callable) if Self::is_callable_object(*callable, &self.realm) => {
                Some(*callable)
            }
            _ => None,
        };
        let template = if replacer.is_some() {
            Vec::new()
        } else {
            let template = self.to_string_coerced(dom, &replace_value)?;
            template.units().to_vec()
        };
        let units = text.units();
        let pattern = needle.units();
        let Some(position) = Self::find_units(units, pattern, 0) else {
            return Ok(JsValue::String(text));
        };
        let replacement = match replacer {
            Some(callable) => {
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "string positions stay far below any precision boundary"
                )]
                let arguments = [
                    JsValue::String(needle.clone()),
                    JsValue::Number(position as f64),
                    JsValue::String(text.clone()),
                ];
                let produced = self.call(dom, callable, &arguments)?;
                self.to_string_value(dom, &produced)?
            }
            None => JsString::from_unit_vec(self.get_substitution(
                dom,
                pattern,
                units,
                position,
                &[],
                &JsValue::Undefined,
                &template,
            )?),
        };
        let mut output = Vec::new();
        self.append_replacement_units(&mut output, &units[..position])?;
        self.append_replacement_units(&mut output, replacement.units())?;
        self.append_replacement_units(&mut output, &units[position + pattern.len()..])?;
        Ok(JsValue::String(JsString::from_unit_vec(output)))
    }

    /// The first index at or after `from` where `pattern` occurs in `units`.
    fn find_units(units: &[u16], pattern: &[u16], from: usize) -> Option<usize> {
        if pattern.is_empty() {
            return (from <= units.len()).then_some(from);
        }
        units
            .get(from..)?
            .windows(pattern.len())
            .position(|window| window == pattern)
            .map(|offset| offset + from)
    }
}

#[cfg(test)]
mod tests {
    use crate::runtime::JsRuntime;
    use render_html::parse_document;

    fn run(source: &str) -> String {
        let mut parsed = parse_document("<!doctype html><p></p>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        match runtime.execute(&mut parsed.dom, source) {
            Ok(outcome) => outcome.value.to_js_string().to_lossy(),
            Err(error) => format!("<threw {}>", error.message()),
        }
    }

    /// The answer for a call that is *expected* to throw, read the way a caller
    /// reads it. `JsError::message` stringifies the thrown value, and a thrown
    /// `RangeError` stringifies as `[object Object]`, so the engine's own error
    /// report is not the observable a script sees - `e.name` and `e.message`
    /// are.
    fn caught(expression: &str) -> String {
        run(&format!(
            "var out = 'no throw'; try {{ {expression} }} \
             catch (e) {{ out = e.name + ': ' + e.message; }} out"
        ))
    }

    /// The code-unit sequence of a string-valued expression, as lowercase hex
    /// separated by spaces.
    ///
    /// A lone surrogate has no Rust `String` form (its host text is U+FFFD), so
    /// comparing a returned string against a Rust literal would silently pass or
    /// fail on the wrong thing. Reading the units back through the engine's own
    /// `charCodeAt` is what makes a half-a-pair result observable at all.
    fn units_of(expression: &str) -> String {
        run(&format!(
            "var s = {expression}; var out = []; \
             for (var i = 0; i < s.length; i++) {{ \
               out.push(('0000' + s.charCodeAt(i).toString(16)).slice(-4)); \
             }} out.join(' ')"
        ))
    }

    /// The same, for an array of strings: one line of code units per element.
    fn units_of_each(expression: &str) -> String {
        run(&format!(
            "var list = {expression}; var out = []; \
             for (var k = 0; k < list.length; k++) {{ \
               var s = list[k]; var parts = []; \
               for (var i = 0; i < s.length; i++) {{ \
                 parts.push(('0000' + s.charCodeAt(i).toString(16)).slice(-4)); \
               }} out.push(parts.join(' ')); \
             }} out.join('|')"
        ))
    }

    /// `String.prototype.length` of a string-valued expression.
    fn length_of(expression: &str) -> String {
        run(&format!("String(({expression}).length)"))
    }

    /// `codePointAt` is the one method where both notions are visible at once:
    /// the *position* is a UTF-16 code-unit offset and the *answer* is a code
    /// point. So `'\u{1F600}'.codePointAt(0)` is the whole scalar while
    /// `codePointAt(1)` is the trailing surrogate's own value, and
    /// `'\u{1F600}a'.codePointAt(2)` is the `a` that sits two units along.
    ///
    /// The position that does *not* begin a pair is the case worth pinning: §11.1.4
    /// `CodePointAt` says a trailing surrogate, a leading surrogate with no
    /// partner, and a leading surrogate followed by an ordinary character all
    /// report themselves, rather than `undefined` or a wrong pairing.
    #[test]
    fn code_point_at_indexes_code_units_and_answers_code_points() {
        assert_eq!(run("'a'.codePointAt(0)"), "97");
        // The pair: one code point spanning two code-unit positions.
        assert_eq!(run("'\\u{1f600}'.codePointAt(0)"), "128512");
        assert_eq!(run("'\\u{1f600}'.codePointAt(0) === 0x1f600"), "true");
        // Position 1 holds the trailing surrogate, so it answers itself.
        assert_eq!(run("'\\u{1f600}'.codePointAt(1)"), "56832");
        assert_eq!(run("'\\u{1f600}'.codePointAt(1) === 0xDE00"), "true");
        // Position 2 is past both units.
        assert_eq!(run("String('\\u{1f600}'.codePointAt(2))"), "undefined");
        // A leading surrogate followed by an ordinary character is not a pair.
        assert_eq!(run("'a\\u{1f600}'.codePointAt(1)"), "128512");
        assert_eq!(run("'\\u{1f600}a'.codePointAt(2)"), "97");
        // A lone surrogate is its own code point.
        assert_eq!(run("'\\uD83D'.codePointAt(0)"), "55357");
        assert_eq!(run("'\\uD83D'.codePointAt(0) === 0xD83D"), "true");
        assert_eq!(run("'\\uDE00'.codePointAt(0)"), "56832");
        // Out of range in either direction is `undefined`, because step 5 is a
        // plain bounds check rather than a count-from-the-end.
        assert_eq!(
            run("String('a'.codePointAt(1)) + '|' + String('a'.codePointAt(-1))"),
            "undefined|undefined"
        );
        // A fractional position truncates toward zero.
        assert_eq!(run("String('a'.codePointAt(1.5))"), "undefined");
        assert_eq!(run("String('a'.codePointAt())"), "97");
        assert_eq!(run("String('ab'.codePointAt(0.9))"), "97");
        assert_eq!(run("String('\\u{1f600}a'.codePointAt(1.9))"), "56832");
    }

    /// `length` counts UTF-16 code units, so an astral character is two and a
    /// lone surrogate is one. This is the assertion that was declined before the
    /// model was split, because writing it would have pinned a defect.
    #[test]
    fn length_counts_utf16_code_units() {
        assert_eq!(length_of("'abc'"), "3");
        assert_eq!(length_of("''"), "0");
        // The two the engine used to get wrong, in both directions.
        assert_eq!(length_of("'\\u{1f600}'"), "2");
        assert_eq!(length_of("'\\uD83D'"), "1");
        assert_eq!(length_of("'\\uDE00'"), "1");
        assert_eq!(length_of("'a\\u{1f600}b'"), "4");
        // Two lone high surrogates are two units. In source they are two
        // separate escapes that are *not* a `SurrogatePair`, so the lexer keeps
        // them apart rather than replacing the pair with U+FFFD.
        assert_eq!(length_of("'\\uD83D\\uD83D'"), "2");
        assert_eq!(run("'\\uD83D\\uD83D'.charCodeAt(0)"), "55357");
        assert_eq!(run("'\\uD83D\\uD83D'.codePointAt(0)"), "55357");
        // A string built from code units measures the same way.
        assert_eq!(length_of("String.fromCharCode(0xD83D, 0xDE00)"), "2");
        assert_eq!(length_of("String.fromCharCode(0xD83D)"), "1");
        assert_eq!(
            run("String.fromCharCode(0xD83D, 0xDE00) === '\\u{1f600}'"),
            "true"
        );
        // `length` and the code-point walk disagree, and both are correct: the
        // string has three code units and two code points.
        assert_eq!(run("'a\\u{1f600}'.length"), "3");
        assert_eq!(run("[...'a\\u{1f600}'].length"), "2");
        assert_eq!(run("Array.from('a\\u{1f600}').length"), "2");
        assert_eq!(run("[...'a\\u{1f600}'][1].length"), "2");
    }

    /// `at` addresses code units: §22.1.3.1 step 7 is "the substring of string
    /// from k to k + 1", the same one-code-unit answer `charAt` gives, which is
    /// why the two agree.
    #[test]
    fn at_counts_negative_indices_from_the_end_in_code_units() {
        assert_eq!(
            run("'abc'.at(0) + '|' + 'abc'.at(-1) + '|' + String('abc'.at(3))"),
            "a|c|undefined"
        );
        assert_eq!(
            run("[1,2,3].at(0) + ':' + [1,2,3].at(-1) + ':' + String([1,2,3].at(-4))"),
            "1:3:undefined"
        );
        // `'\u{1F600}a'` is three code units: d83d de00 61. So `at(-1)` is the
        // `a` and `at(-2)` is the trailing surrogate, one step apart.
        assert_eq!(length_of("'\\u{1f600}a'"), "3");
        assert_eq!(units_of("'\\u{1f600}a'.at(-1)"), "0061");
        assert_eq!(units_of("'\\u{1f600}a'.at(-2)"), "de00");
        assert_eq!(units_of("'\\u{1f600}a'.at(0)"), "d83d");
        assert_eq!(units_of("'\\u{1f600}a'.at(1)"), "de00");
        assert_eq!(run("String('\\u{1f600}a'.at(3))"), "undefined");
        assert_eq!(run("String('\\u{1f600}a'.at(-4))"), "undefined");
        // A fractional index truncates toward zero, so -2.5 is -2 and 1.9 is 1.
        assert_eq!(units_of("'\\u{1f600}a'.at(-2.5)"), "de00");
        assert_eq!(units_of("'\\u{1f600}a'.at(1.9)"), "de00");
        // On a two-unit string, -1.5 truncates to -1, which is unit 1.
        assert_eq!(units_of("'\\u{1f600}'.at(-1.5)"), "de00");
        // An empty astral string still has two addressable units.
        assert_eq!(units_of("'\\u{1f600}'.at(0)"), "d83d");
        assert_eq!(units_of("'\\u{1f600}'.at(1)"), "de00");
    }

    /// `padStart`/`padEnd` are §22.1.3.17.2 `StringPad`: the *whole* `fillString`
    /// repeats and is then truncated to `maxLength - stringLength` code units.
    #[test]
    fn pad_start_and_pad_end_repeat_the_whole_filler_in_code_units() {
        assert_eq!(run("'5'.padStart(3, '0')"), "005");
        assert_eq!(run("'5'.padEnd(3, '0')"), "500");
        assert_eq!(run("'abc'.padStart(2, '0')"), "abc");
        // Step 4 is "repeated concatenations of fillString truncated to length
        // fillLength", so a two-unit filler alternates and is then cut. A
        // filler repeated by its *first* character gives `"xxxabc"`, which is
        // the answer a `repeat`-the-first-unit implementation produces.
        assert_eq!(run("'abc'.padStart(6, 'xy')"), "xyxabc");
        assert_eq!(run("'abc'.padEnd(6, 'xy')"), "abcxyx");
        assert_eq!(run("'a'.padStart(4, 'ab')"), "abaa");
        assert_eq!(run("'a'.padStart(5, 'ab')"), "ababa");
        assert_eq!(run("'abc'.padStart(7, 'xy')"), "xyxyabc");
        // An astral filler is truncated at a code-unit boundary, so the result
        // is exactly `maxLength` units long. This is the assertion that was
        // declined before the model was split, because writing it would have
        // pinned a defect: under the old code-point model this was length 5.
        assert_eq!(length_of("'a'.padStart(3, '\\u{1f600}')"), "3");
        assert_eq!(units_of("'a'.padStart(3, '\\u{1f600}')"), "d83d de00 0061");
        assert_eq!(length_of("'a'.padEnd(3, '\\u{1f600}')"), "3");
        assert_eq!(units_of("'a'.padEnd(3, '\\u{1f600}')"), "0061 d83d de00");
        // A target that is one short of a whole pair truncates the filler
        // mid-pair, which is the specified answer rather than a defect.
        assert_eq!(length_of("''.padStart(3, '\\u{1f600}')"), "3");
        assert_eq!(units_of("''.padStart(3, '\\u{1f600}')"), "d83d de00 d83d");
        assert_eq!(units_of("''.padStart(1, '\\u{1f600}')"), "d83d");
        // A string that already fills the target is returned unchanged.
        assert_eq!(units_of("'\\u{1f600}'.padStart(2, '0')"), "d83d de00");
        assert_eq!(units_of("'\\u{1f600}'.padStart(3, '0')"), "0030 d83d de00");
        // An empty filler pads by nothing; `undefined` means one space.
        assert_eq!(length_of("'a'.padStart(2, '')"), "1");
        assert_eq!(run("'a'.padStart(2, '')"), "a");
        assert_eq!(run("'a'.padStart(2)"), " a");
        assert_eq!(run("'a'.padStart(0, '0')"), "a");
        // Step 2 is `ToLength(maxLength)`, which truncates toward zero, so
        // `1.9` is a target of 1 and `2.9` is a target of 2.
        assert_eq!(run("'a'.padStart(1.9, '0')"), "a");
        assert_eq!(run("'a'.padStart(2.9, '0')"), "0a");
        assert_eq!(run("'a'.padStart(-1, '0')"), "a");
        assert_eq!(run("String('a'.padStart(NaN, '0'))"), "a");
    }

    /// `padStart`/`padEnd` never *join* two halves that were not already one
    /// pair, and never drop one either: the filler's own units are copied
    /// through unchanged.
    #[test]
    fn padding_copies_the_fillers_units_without_joining_them() {
        // A lone-surrogate filler keeps its single unit per copy, so padding an
        // empty string to two gives two lone surrogates - not one pair.
        assert_eq!(units_of("''.padStart(2, '\\uD83D')"), "d83d d83d");
        assert_eq!(length_of("''.padStart(2, '\\uD83D')"), "2");
        assert_eq!(run("''.padStart(2, '\\uD83D').codePointAt(1)"), "55357");
        // A pair filler copies whole pairs when the target allows it.
        assert_eq!(
            units_of("''.padStart(4, '\\u{1f600}')"),
            "d83d de00 d83d de00"
        );
        assert_eq!(length_of("''.padStart(4, '\\u{1f600}')"), "4");
        // A pair filler mixed with a trailing lone unit keeps both.
        assert_eq!(
            units_of("''.padStart(3, '\\u{1f600}\\uDE00')"),
            "d83d de00 de00"
        );
    }

    /// `repeat` copies the code-unit sequence: it never splits a pair and never
    /// joins two lone halves into one.
    #[test]
    fn repeat_copies_the_code_unit_sequence() {
        assert_eq!(run("'ab'.repeat(3)"), "ababab");
        assert_eq!(run("''.repeat(3) + '|'"), "|");
        assert_eq!(run("'a'.repeat(0) + '|'"), "|");
        assert_eq!(length_of("'\\u{1f600}'.repeat(2)"), "4");
        assert_eq!(units_of("'\\u{1f600}'.repeat(2)"), "d83d de00 d83d de00");
        // Two lone surrogates repeat as two lone surrogates, not as a pair.
        assert_eq!(length_of("'\\uD83D'.repeat(2)"), "2");
        assert_eq!(units_of("'\\uD83D'.repeat(2)"), "d83d d83d");
        assert_eq!(run("'\\uD83D'.repeat(2).codePointAt(0)"), "55357");
        assert_eq!(run("'\\uD83D'.repeat(2).codePointAt(1)"), "55357");
        // A high and a low surrogate in the same string stay in that order, so
        // the copy is a pair only where the original was one.
        assert_eq!(units_of("'\\uD83D\\uDE00'.repeat(1)"), "d83d de00");
        assert_eq!(units_of("'\\uDE00\\uD83D'.repeat(1)"), "de00 d83d");
        assert_eq!(run("'\\uDE00\\uD83D'.repeat(1).codePointAt(0)"), "56832");
    }

    /// `trimStart`/`trimEnd` are `trim` restricted to one end, and the whitespace
    /// set is JavaScript's rather than Rust's: U+0085 is *not* trimmed, because
    /// it is not in JavaScript's `WhiteSpace` production while `str::trim`
    /// removes it.
    #[test]
    fn trim_start_and_trim_end_trim_one_end_each() {
        assert_eq!(run("'  a  '.trimStart() + '|'"), "a  |");
        assert_eq!(run("'  a  '.trimEnd() + '|'"), "  a|");
        assert_eq!(run("'\\t\\n a \\r'.trimStart() + '|'"), "a \r|");
        assert_eq!(run("'\\u00a0a\\u00a0'.trimStart() + '|'"), "a\u{00a0}|");
        // U+0085: kept by both, because it is not `WhiteSpace` in JavaScript
        // even though `str::trim` removes it. Compared as content, for the same
        // reason as the astral filler above.
        assert_eq!(run("'\\u0085a'.trimStart() === '\\u0085a'"), "true");
        assert_eq!(run("'a\\u0085'.trimEnd() === 'a\\u0085'"), "true");
        // U+00A0 *is* `WhiteSpace`, so the same two calls do remove it.
        assert_eq!(run("'\\u00a0a\\u00a0'.trimStart() === 'a\\u00a0'"), "true");
    }

    /// `repeat` is a `RangeError` for a negative or infinite count, and `NaN` is
    /// `0` because `ToIntegerOrInfinity(NaN)` is `0`.
    #[test]
    fn repeat_rejects_an_impossible_count() {
        assert_eq!(run("'ab'.repeat(3)"), "ababab");
        assert_eq!(run("''.repeat(3) + '|'"), "|");
        assert_eq!(run("'a'.repeat(0) + '|'"), "|");
        assert_eq!(run("String('a'.repeat(NaN)) + '|'"), "|");
        // A missing count is `0` (`ToIntegerOrInfinity(undefined)` is 0), and a
        // negative or infinite one is a `RangeError` from `StringRepeat`.
        assert_eq!(run("'a'.repeat() + '|'"), "|");
        assert_eq!(
            caught("'a'.repeat(-1)"),
            "RangeError: String.prototype.repeat count is out of range"
        );
        assert_eq!(
            caught("'a'.repeat(Infinity)"),
            "RangeError: String.prototype.repeat count is out of range"
        );
        // Bounded by the engine's materialization cap rather than by the heap.
        assert_eq!(
            caught("'a'.repeat(1000000000000)"),
            "RangeError: String.prototype.repeat result exceeds the engine limit"
        );
    }

    /// `localeCompare` is implementation-defined by the specification, and the
    /// only part every caller reads is the sign. A hardcoded `0` would make
    /// `sort` treat every pair as equal and leave the input order in place, so
    /// the sort is the assertion.
    #[test]
    fn locale_compare_orders_strings_and_drives_a_sort() {
        assert_eq!(run("'a'.localeCompare('b')"), "-1");
        assert_eq!(run("'b'.localeCompare('a')"), "1");
        assert_eq!(run("'a'.localeCompare('a')"), "0");
        assert_eq!(
            run("['c','a','b'].sort(function (x, y) { return x.localeCompare(y); }).join('')"),
            "abc"
        );
        // ECMA-262 22.1.3.12 step 3 is `ToString(that)`, so a missing argument is
        // `undefined`, which converts to "undefined" and does not throw.
        assert_eq!(caught("'a'.localeCompare()"), "no throw");
        assert_eq!(
            run("'a'.localeCompare()"),
            run("'a'.localeCompare(undefined)")
        );
    }

    #[test]
    fn replacement_materialization_limit_applies_to_literal_and_accumulated_output() {
        // Exactly the repeat/pad materialization boundary is still allowed;
        // the unchanged suffix or repeated replacement must not overflow it.
        assert_eq!(
            length_of("'a'.replace('a', 'x'.repeat(1 << 24))"),
            "16777216"
        );
        for expression in [
            "'ab'.replace('a', 'x'.repeat(1 << 24))",
            "('x' + 'a'.repeat(1 << 20)).replace('x', \"$'\".repeat(17))",
            "'aaa'.replaceAll('a', 'x'.repeat(1 << 23))",
            "'ab'.replaceAll('', 'x'.repeat(1 << 23))",
        ] {
            assert_eq!(caught(expression), "RangeError: Invalid string length");
        }
        // The third contribution triggers a length error only after its
        // callback has run: do not estimate lengths by skipping JS calls.
        assert_eq!(
            run(r"var log = [], big = 'x'.repeat((1 << 23) - 1);
                try { 'ab'.replaceAll('', function(m, p) {
                    log.push(p); return big;
                }); } catch (e) { log.push(e.name); }
                log.join(',')"),
            "0,1,2,RangeError"
        );
    }

    #[test]
    fn replace_all_literal_uses_substitution_and_coercion_without_losing_utf16() {
        assert_eq!(
            run("'ab'.replaceAll('', function(m,p) { return p; })"),
            "0a1b2"
        );
        assert_eq!(
            units_of("'\\u{1f600}'.replaceAll('', function(m,p) { return p; })"),
            "0030 d83d 0031 de00 0032"
        );
        assert_eq!(
            run("'abc'.replaceAll('b', '[$&][$1][$01][$99][$$]')"),
            "a[b][$1][$01][$99][$]c"
        );
        assert_eq!(
            run(
                r"var log = [], replacement = {toString() { log.push('coerce'); return 'X'; }};
                var a = 'ab'.replaceAll('a', replacement);
                var b = 'ab'.replaceAll('q', replacement);
                var c = 'ab'.replaceAll('', function(m,p) {
                    log.push(p); return {toString(){return '-';}};
                });
                a + ':' + b + ':' + c + ':' + log.join(',')"
            ),
            "Xb:ab:-a-b-:coerce,coerce,0,1,2"
        );
    }

    /// The two halves of `replaceAll`'s difference from `replace`: a string
    /// pattern replaces every occurrence, and a `RegExp` pattern must carry `g`.
    #[test]
    fn replace_all_replaces_every_occurrence_and_demands_a_global_regexp() {
        assert_eq!(run("'a-b-a'.replaceAll('-', '+')"), "a+b+a");
        assert_eq!(run("'a-b-a'.replace('-', '+')"), "a+b-a");
        // The empty pattern inserts at every boundary *including* both ends,
        // which is the case a `split`/`join` gets wrong.
        assert_eq!(run("'ab'.replaceAll('', '-')"), "-a-b-");
        // The `$` substitutions are the ones `replace` uses.
        assert_eq!(run("'ab'.replaceAll('b', '[$&]')"), "a[b]");
        assert_eq!(run("'ab'.replaceAll('b', '[$`]')"), "a[a]");
        assert_eq!(run("'aa'.replaceAll('a', '$$')"), "$$");
        assert_eq!(
            run("'a-a'.replaceAll('a', function (m, offset) { return offset; })"),
            "0-2"
        );
        // A global RegExp works, and a non-global one is a `TypeError`, because
        // silently treating it as `replace` would answer a different question
        // than the same expression with `g`. `replace` with `g` replaces every
        // match, which is the contrast the two entry points are about.
        assert_eq!(run("'a1b2'.replaceAll(/[0-9]/g, '#')"), "a#b#");
        assert_eq!(run("'a1b2'.replace(/[0-9]/g, '#')"), "a#b#");
        assert_eq!(run("'a1b2'.replace(/[0-9]/, '#')"), "a#b2");
        assert_eq!(
            caught("'a1'.replaceAll(/[0-9]/, '#')"),
            "TypeError: String.prototype.replaceAll must be called with a global RegExp"
        );
    }

    /// The single-index operations, and what each one does at a position that
    /// lands between the two halves of a pair.
    ///
    /// The expectation is *not* "never a half": §6.1.4 defines a String as a
    /// sequence of code units, so `charAt`, `at` and every substring operation
    /// return one code unit and a request inside a pair returns that half. An
    /// implementation that returned the whole character instead could not reach
    /// the trailing half at all, and `charAt(0)` would disagree with
    /// `substring(0, 1)` even though the specification defines the first *in
    /// terms of* the second. What must hold is the other half of the contract:
    /// a returned half is a real lone surrogate, readable back as its own
    /// code unit, and two halves still add back up to the pair.
    #[test]
    fn single_index_operations_return_one_code_unit() {
        // §22.1.3.2 `charAt`: "the substring of string from position to
        // position + 1". This is the assertion that was declined before the
        // model was split: under the old code-point model it answered the whole
        // emoji, so `charCodeAt(0)` was 0x1F600 and `'😀'.length` was 1.
        assert_eq!(run("'\\u{1f600}'.charCodeAt(0)"), "55357");
        assert_eq!(run("'\\u{1f600}'.charCodeAt(0) === 0xD83D"), "true");
        assert_eq!(run("'\\u{1f600}'.charCodeAt(1)"), "56832");
        assert_eq!(run("'\\u{1f600}'.charCodeAt(1) === 0xDE00"), "true");
        assert_eq!(run("String('\\u{1f600}'.charCodeAt(2))"), "NaN");
        assert_eq!(run("String('\\u{1f600}'.charCodeAt(-1))"), "NaN");
        assert_eq!(run("String('\\u{1f600}'.charCodeAt(1.5))"), "56832");
        // `charAt` returns the same single unit.
        assert_eq!(units_of("'\\u{1f600}'.charAt(0)"), "d83d");
        assert_eq!(units_of("'\\u{1f600}'.charAt(1)"), "de00");
        assert_eq!(length_of("'\\u{1f600}'.charAt(0)"), "1");
        assert_eq!(run("'\\u{1f600}'.charAt(2) === ''"), "true");
        assert_eq!(run("'\\u{1f600}'.charAt(-1) === ''"), "true");
        // Indexed access on a String exotic object is the same answer.
        assert_eq!(run("'\\u{1f600}'[0] === '\\u{1f600}'.charAt(0)"), "true");
        assert_eq!(run("'\\u{1f600}'[1] === '\\u{1f600}'.charAt(1)"), "true");
        assert_eq!(run("String('\\u{1f600}'[2])"), "undefined");
        // A lone surrogate is one addressable unit, and the two halves of a pair
        // still concatenate back into the pair they came from.
        assert_eq!(length_of("'\\uD83D'"), "1");
        assert_eq!(run("'\\uD83D'.charCodeAt(0)"), "55357");
        assert_eq!(run("'\\uD83D'.charAt(0) === '\\uD83D'"), "true");
        assert_eq!(
            run("'\\u{1f600}'.charAt(0) + '\\u{1f600}'.charAt(1) === '\\u{1f600}'"),
            "true"
        );
        assert_eq!(
            run("'\\u{1f600}'.slice(0, 1) + '\\u{1f600}'.slice(1) === '\\u{1f600}'"),
            "true"
        );
    }

    /// The range operations, over code units, with the clamping each one
    /// specifies: `slice` empties on reversed bounds, `substring` swaps them,
    /// and `substr` clamps its run length rather than resolving it from the end.
    #[test]
    fn range_operations_slice_in_code_units() {
        // §22.1.3.22 `slice`: `from ≥ to` is the empty String.
        assert_eq!(units_of("'\\u{1f600}'.slice(0, 1)"), "d83d");
        assert_eq!(units_of("'\\u{1f600}'.slice(1, 2)"), "de00");
        assert_eq!(units_of("'\\u{1f600}'.slice(1)"), "de00");
        assert_eq!(units_of("'\\u{1f600}'.slice(-2)"), "d83d de00");
        assert_eq!(units_of("'\\u{1f600}'.slice(-1)"), "de00");
        assert_eq!(length_of("'\\u{1f600}'.slice(0, 1)"), "1");
        assert_eq!(run("'\\u{1f600}'.slice(2, 9) === ''"), "true");
        assert_eq!(run("'\\u{1f600}'.slice(9, 5) === ''"), "true");
        assert_eq!(run("'\\u{1f600}'.slice(NaN, 1) === '\\uD83D'"), "true");
        assert_eq!(run("'\\u{1f600}'.slice(1.7, 0.2) === ''"), "true");
        // §22.1.3.25 `substring`: reversed bounds are swapped, not emptied.
        assert_eq!(units_of("'\\u{1f600}'.substring(0, 1)"), "d83d");
        assert_eq!(units_of("'\\u{1f600}'.substring(1, 0)"), "d83d");
        assert_eq!(units_of("'\\u{1f600}'.substring(1, 2)"), "de00");
        assert_eq!(units_of("'\\u{1f600}'.substring(5, 9)"), "");
        assert_eq!(units_of("'\\u{1f600}'.substring(-3, 9)"), "d83d de00");
        assert_eq!(run("'\\u{1f600}'.substring(NaN, 1) === '\\uD83D'"), "true");
        assert_eq!(
            run("'\\u{1f600}'.substring(1.7, 0.2) === '\\uD83D'"),
            "true"
        );
        // B.2.2.1 `substr`: the run length is clamped into `[0, size]`, so a
        // negative length is empty and an oversized one runs to the end.
        assert_eq!(units_of("'\\u{1f600}'.substr(0, 1)"), "d83d");
        assert_eq!(units_of("'\\u{1f600}'.substr(1, 1)"), "de00");
        assert_eq!(units_of("'\\u{1f600}'.substr(1)"), "de00");
        assert_eq!(units_of("'\\u{1f600}'.substr(-1, 1)"), "de00");
        assert_eq!(units_of("'\\u{1f600}'.substr()"), "d83d de00");
        assert_eq!(length_of("'\\u{1f600}'.substr()"), "2");
        assert_eq!(run("'\\u{1f600}'.substr(0, -1) === ''"), "true");
        assert_eq!(run("'\\u{1f600}'.substr(1.7, 0.2) === ''"), "true");
        assert_eq!(units_of("'\\u{1f600}'.substr(-5, 99)"), "d83d de00");
        // A lone surrogate is one unit to every one of them.
        assert_eq!(length_of("'\\uD83D'.slice(0, 1)"), "1");
        assert_eq!(length_of("'\\uD83D'.substring(0, 1)"), "1");
        assert_eq!(length_of("'\\uD83D'.substr(0, 1)"), "1");
    }

    /// The search operations compare *code units*, which is what makes a lone
    /// surrogate findable inside a pair. A search by code point cannot answer
    /// `'😀'.indexOf('\uDE00')` at all, because the trailing half is not a
    /// separate value in that model.
    #[test]
    fn search_operations_find_the_halves_of_a_pair() {
        // The `b` after a pair is at code-unit 3: the pair is two units wide, so
        // a code-point model would say 2 and hand back the wrong character for
        // `slice(index, index + 1)`.
        assert_eq!(run("'a\\u{1f600}b'.indexOf('b')"), "3");
        assert_eq!(run("'a\\u{1f600}b'.slice(3)"), "b");
        assert_eq!(run("'a\\u{1f600}b'.lastIndexOf('b')"), "3");
        assert_eq!(run("'\\u{1f600}'.indexOf('\\uD83D')"), "0");
        assert_eq!(run("'\\u{1f600}'.indexOf('\\uDE00')"), "1");
        assert_eq!(run("'\\u{1f600}'.lastIndexOf('\\uDE00')"), "1");
        assert_eq!(run("'\\u{1f600}'.indexOf('\\u{1f600}')"), "0");
        assert_eq!(run("'a\\u{1f600}'.lastIndexOf('\\uD83D')"), "1");
        // A needle that is only half a pair does not match the whole pair.
        assert_eq!(run("'a\\u{1f600}'.indexOf('\\uDE00')"), "2");
        // Two pairs are four units, and the trailing halves are at 1 and 3.
        assert_eq!(run("'\\u{1f600}\\u{1f600}'.lastIndexOf('\\uDE00')"), "3");
        assert_eq!(run("'\\u{1f600}\\u{1f600}'.indexOf('\\uDE00')"), "1");
        // `includes`, `startsWith` and `endsWith` agree.
        assert_eq!(run("'\\u{1f600}'.includes('\\uDE00')"), "true");
        assert_eq!(run("'\\u{1f600}'.includes('\\uD83D')"), "true");
        assert_eq!(run("'\\u{1f600}'.includes('\\uDE00\\uD83D')"), "false");
        assert_eq!(run("'\\u{1f600}'.startsWith('\\uD83D')"), "true");
        assert_eq!(run("'\\u{1f600}'.startsWith('\\uDE00')"), "false");
        assert_eq!(run("'\\u{1f600}'.endsWith('\\uDE00')"), "true");
        assert_eq!(run("'\\u{1f600}'.endsWith('\\uD83D')"), "false");
        // The empty needle is found at 0 by `indexOf` and at the length by
        // `lastIndexOf`, in code units.
        assert_eq!(run("'\\u{1f600}'.indexOf('')"), "0");
        assert_eq!(run("'\\u{1f600}'.lastIndexOf('')"), "2");
        assert_eq!(run("'\\u{1f600}'.startsWith('')"), "true");
        assert_eq!(run("'\\u{1f600}'.endsWith('')"), "true");
        assert_eq!(run("'\\u{1f600}'.includes('')"), "true");
        // A lone surrogate in the receiver is findable like any other unit.
        assert_eq!(run("'a\\uD83Db'.indexOf('\\uD83D')"), "1");
        assert_eq!(run("'a\\uD83Db'.indexOf('\\uDE00')"), "-1");
        // Plain ASCII is unchanged, which is the regression guard for the
        // substring search these operations now share.
        assert_eq!(run("'hello'.indexOf('ll')"), "2");
        assert_eq!(run("'hello'.lastIndexOf('l')"), "3");
        assert_eq!(run("'hello'.indexOf('z')"), "-1");
        assert_eq!(run("'hello'.includes('ell')"), "true");
        assert_eq!(run("'hello'.startsWith('he')"), "true");
        assert_eq!(run("'hello'.endsWith('lo')"), "true");
    }

    /// A lone surrogate that is *not* part of a pair. The source literal
    /// `'\uD83D\uDE00'` would be a pair, so these are built with
    /// `String.fromCharCode`, which is how a script actually produces one.
    ///
    /// This is the case a code-point model cannot represent at all: it has no
    /// value for half a character, so it must either answer the whole emoji or
    /// lose the character. The code-unit representation keeps it, which is what
    /// makes `charCodeAt`, `indexOf` and `codePointAt` agree that
    /// unit 0 is `0xD83D` and not a pair.
    #[test]
    fn a_lone_surrogate_is_one_addressable_unit() {
        let lone = "String.fromCharCode(0xD83D)";
        assert_eq!(length_of(lone), "1");
        assert_eq!(run(&format!("{lone}.charCodeAt(0)")), "55357");
        assert_eq!(run(&format!("{lone}.codePointAt(0)")), "55357");
        assert_eq!(run(&format!("String({lone}.charCodeAt(1))")), "NaN");
        assert_eq!(run(&format!("{lone}.charAt(0) === {lone}")), "true");
        assert_eq!(units_of(&format!("{lone}.at(-1)")), "d83d");
        assert_eq!(run(&format!("String({lone}.at(1))")), "undefined");
        // It is findable inside a longer string, and it is not the pair.
        assert_eq!(
            run("String(('a' + String.fromCharCode(0xD83D) + 'b').length)"),
            "3"
        );
        assert_eq!(
            run("('a' + String.fromCharCode(0xD83D)).indexOf('\\uD83D')"),
            "1"
        );
        assert_eq!(
            run("('a' + String.fromCharCode(0xD83D)).indexOf('\\uDE00')"),
            "-1"
        );
        // A trailing surrogate is the mirror case: also one unit, and it is
        // never the lead of a pair.
        let trailing = "String.fromCharCode(0xDE00)";
        assert_eq!(length_of(trailing), "1");
        assert_eq!(run(&format!("{trailing}.charCodeAt(0)")), "56832");
        assert_eq!(run(&format!("{trailing}.codePointAt(0)")), "56832");
        assert_eq!(
            run(&format!("String({trailing}.codePointAt(1))")),
            "undefined"
        );
        // Concatenating the two halves in order *does* form a pair, because
        // concatenation is a code-unit concatenation - so the result is
        // searchable as the pair, and `codePointAt` reports the scalar. This is
        // why the two must be built separately above to stay lone.
        assert_eq!(length_of(&format!("{lone} + {trailing}")), "2");
        assert_eq!(
            run(&format!("({lone} + {trailing}).codePointAt(0)")),
            "128512"
        );
        assert_eq!(
            run(&format!("({lone} + {trailing}).indexOf('\\u{{1f600}}')")),
            "0"
        );
        // In the other order they stay two lone surrogates, since a pair needs a
        // leading surrogate first.
        assert_eq!(
            run(&format!("({trailing} + {lone}).codePointAt(0)")),
            "56832"
        );
        assert_eq!(
            run(&format!("({trailing} + {lone}).indexOf('\\u{{1f600}}')")),
            "-1"
        );
    }

    /// Concatenation is a code-unit concatenation, so two halves either side of
    /// a join become one pair. A text concatenation would lose a lone surrogate
    /// to U+FFFD, so this is where it would visibly disagree with the specified
    /// answer.
    #[test]
    fn concatenation_re_joins_a_pair_split_across_the_operator() {
        let lone = "String.fromCharCode(0xD83D)";
        let trailing = "String.fromCharCode(0xDE00)";
        // `charAt` hands back the halves; putting them back together is the
        // pair, and the specification's `substring(pos, pos+1)` note means the
        // two must round-trip.
        assert_eq!(
            run("'\\u{1f600}'.charAt(0) + '\\u{1f600}'.charAt(1) === '\\u{1f600}'"),
            "true"
        );
        assert_eq!(
            run("'\\u{1f600}'.slice(0,1) + '\\u{1f600}'.slice(1) === '\\u{1f600}'"),
            "true"
        );
        assert_eq!(
            run(&format!("{lone} + {trailing} === '\\u{{1f600}}'")),
            "true"
        );
        assert_eq!(
            run(&format!("String(({lone} + {trailing}).codePointAt(0))")),
            "128512"
        );
        // The other order is not a pair, and joining it must not invent one.
        assert_eq!(
            run(&format!("({trailing} + {lone}).codePointAt(0)")),
            "56832"
        );
        assert_eq!(length_of(&format!("{trailing} + {lone}")), "2");
        // `concat` and `+=` are the same operation.
        assert_eq!(
            run(&format!("''.concat({lone}, {trailing}) === '\\u{{1f600}}'")),
            "true"
        );
        assert_eq!(
            run(&format!(
                "var s = {lone}; s += {trailing}; s === '\\u{{1f600}}'"
            )),
            "true"
        );
        // A pair is only ever formed from a leading surrogate *followed* by a
        // trailing one, so prefixing a low surrogate with another character does
        // not complete one - the result is a lone low surrogate and a scalar.
        assert_eq!(
            run("'\\u{1f600}'.slice(1) + String.fromCharCode(0x1F601) === '\\u{1F600}\\u{1F601}'"),
            "false"
        );
        assert_eq!(
            length_of("'\\u{1f600}'.slice(1) + String.fromCharCode(0x1F601)"),
            "2"
        );
        assert_eq!(
            run("'\\u{1f600}'.slice(1).concat(String.fromCharCode(0x1F601)).codePointAt(0)"),
            "56832"
        );
    }

    /// `split` with an empty separator is §22.1.3.32's code-unit split, the
    /// same notion `length` and `charAt` use.
    #[test]
    fn split_with_an_empty_separator_splits_code_units() {
        assert_eq!(run("'abc'.split('').length"), "3");
        assert_eq!(run("'\\u{1f600}'.split('').length"), "2");
        assert_eq!(units_of_each("'\\u{1f600}'.split('')"), "d83d|de00");
        assert_eq!(units_of_each("'\\uD83D'.split('')"), "d83d");
        assert_eq!(units_of_each("'a\\u{1f600}'.split('')"), "0061|d83d|de00");
        // A non-empty separator splits on a substring, so a lone surrogate can
        // split a pair in half.
        assert_eq!(run("'\\u{1f600}'.split('\\uD83D').length"), "2");
        assert_eq!(units_of_each("'\\u{1f600}'.split('\\uD83D')"), "|de00");
        assert_eq!(
            units_of_each("'a\\u{1f600}'.split('\\uDE00')"),
            "0061 d83d|"
        );
        assert_eq!(units_of_each("'\\u{1f600}'.split('\\u{1f600}')"), "|");
        assert_eq!(run("'abc'.split('b').join('|')"), "a|c");
    }

    /// `replaceAll` with a literal search value, over code units: it finds a
    /// lone surrogate inside a pair and reports the offset in code units.
    #[test]
    fn replace_all_literal_searches_and_reports_in_code_units() {
        assert_eq!(run("'a\\uD83Db'.replaceAll('\\uD83D', 'X')"), "aXb");
        assert_eq!(run("'a\\uD83Db'.replaceAll('\\uD83D', 'X').length"), "3");
        // Cutting the trailing half out of a pair leaves a lone high surrogate,
        // read back as its own code unit.
        assert_eq!(
            units_of("'\\u{1f600}'.replaceAll('\\uDE00', 'X')"),
            "d83d 0058"
        );
        assert_eq!(length_of("'\\u{1f600}'.replaceAll('\\uDE00', 'X')"), "2");
        assert_eq!(
            run("'\\u{1f600}'.replaceAll('\\uDE00', 'X').codePointAt(0)"),
            "55357"
        );
        // Substituting a lone high surrogate into an empty string leaves one
        // unit, because the join that would have completed a pair is not there.
        assert_eq!(units_of("''.replaceAll('', '\\uD83D')"), "d83d");
        // Replacing a whole pair keeps the pair.
        assert_eq!(run("'\\u{1f600}'.replaceAll('\\u{1f600}', 'X')"), "X");
        assert_eq!(length_of("'\\u{1f600}'.replaceAll('\\u{1f600}', 'X')"), "1");
        // The reported offset is a code-unit offset: the trailing half of the
        // pair sits at unit 2 of `"a\u{1F600}"`, not unit 1. The lone leading
        // half that stays behind is host text's U+FFFD.
        assert_eq!(
            run("'a\\u{1f600}'.replaceAll('\\uDE00', function (m, o) { return o; })"),
            "a\u{fffd}2"
        );
        assert_eq!(
            run(
                "String('a\\u{1f600}'.replaceAll('\\uDE00', function (m, o) { return o; }).length)"
            ),
            "3"
        );
        // A whole-pair needle is reported at the pair's own start.
        assert_eq!(
            run("'a\\u{1f600}'.replaceAll('\\u{1f600}', function (m, o) { return o; })"),
            "a1"
        );
        // The empty search value still inserts at every boundary, and the
        // boundaries are now code-unit boundaries, so a pair is interrupted
        // twice rather than once.
        assert_eq!(run("'ab'.replaceAll('', '-')"), "-a-b-");
        assert_eq!(
            units_of("'ab'.replaceAll('', '-')"),
            "002d 0061 002d 0062 002d"
        );
        assert_eq!(
            units_of("'\\u{1f600}'.replaceAll('', '-')"),
            "002d d83d 002d de00 002d"
        );
        assert_eq!(length_of("'\\u{1f600}'.replaceAll('', '-')"), "5");
    }

    /// `codePointAt` and `at` were implemented in the same round and address
    /// the same string. They must not disagree about what a position means: both
    /// number positions in code units, and they differ only in what they return
    /// from one. This is the consistency check between the two, and it is what
    /// would have caught the code-point indexing `at` had.
    #[test]
    fn code_point_at_and_at_agree_on_what_a_position_is() {
        // Same position, same unit: `at` hands back the unit, `codePointAt`
        // hands back the code point that starts there.
        assert_eq!(units_of("'\\u{1f600}'.at(0)"), "d83d");
        assert_eq!(run("'\\u{1f600}'.codePointAt(0)"), "128512");
        // The trailing half: `at` returns it, `codePointAt` reports it as its
        // own code point rather than pairing it backwards.
        assert_eq!(units_of("'\\u{1f600}'.at(1)"), "de00");
        assert_eq!(run("'\\u{1f600}'.codePointAt(1)"), "56832");
        // Reading the code point at the position `at` reported must give the
        // same unit back, for every position of an astral string.
        assert_eq!(
            run("var s = '\\u{1f600}'; var out = []; \
                 for (var i = 0; i < s.length; i++) { \
                   out.push(s.at(i).charCodeAt(0)); } out.join(',')"),
            "55357,56832"
        );
        // And the length both of them are bounded by.
        assert_eq!(length_of("'\\u{1f600}'"), "2");
        assert_eq!(run("'\\u{1f600}'.at(2) === undefined"), "true");
        assert_eq!(run("String('\\u{1f600}'.codePointAt(2))"), "undefined");
    }

    /// The walk side of the model: the string iterator yields code points, so
    /// `for...of`, spread, destructuring and `Array.from` see one element for
    /// an astral character - while `length` on that same element is 2.
    #[test]
    fn iteration_yields_code_points_while_length_counts_units() {
        assert_eq!(run("[...'\\u{1f600}'].length"), "1");
        assert_eq!(run("[...'\\u{1f600}'][0].length"), "2");
        assert_eq!(run("Array.from('\\u{1f600}').length"), "1");
        assert_eq!(run("Array.from('\\u{1f600}')[0].length"), "2");
        assert_eq!(run("Array.from('\\u{1f600}')[0] === '\\u{1f600}'"), "true");
        assert_eq!(
            run("var n = 0; for (var c of '\\u{1f600}') { n += c.length; } n"),
            "2"
        );
        assert_eq!(
            run("var n = 0; for (var c of 'a\\u{1f600}') { n += c.length; } n"),
            "3"
        );
        // A lone surrogate iterates as one element of one unit.
        assert_eq!(run("[...'\\uD83D'].length"), "1");
        assert_eq!(run("[...'\\uD83D'][0].length"), "1");
        assert_eq!(run("[...'\\uD83D'][0] === '\\uD83D'"), "true");
        // A high surrogate followed by a low one is a pair wherever it came from,
        // so the source literal and two separately built halves agree.
        assert_eq!(run("[...'\\uD83D\\uDE00'].length"), "1");
        assert_eq!(run("Array.from('\\uD83D\\uDE00').length"), "1");
        assert_eq!(run("Array.from('\\uD83D\\uDE00')[0].length"), "2");
        assert_eq!(
            run("[...(String.fromCharCode(0xD83D) + String.fromCharCode(0xDE00))].length"),
            "1"
        );
        // The reversed order is not a pair, so it iterates as two elements.
        assert_eq!(run("[...'\\uDE00\\uD83D'].length"), "2");
        // The same string, both answers, together.
        assert_eq!(
            run("var s = 'a\\u{1f600}'; s.length + ':' + [...s].length"),
            "3:2"
        );
    }

    #[test]
    fn search_methods_clamp_positions_and_reject_regexps() {
        // §22.1.3.8: a position past the end finds nothing, even an empty needle
        // at the end is clamped, not searched past.
        assert_eq!(run("'word'.includes('w', 5)"), "false");
        assert_eq!(run("'word'.includes('o', 3)"), "false");
        assert_eq!(run("'word'.includes('d', 3)"), "true");
        assert_eq!(run("'word'.includes('', 9)"), "true");
        // §22.1.3.9: `indexOf` honours its position, `ToIntegerOrInfinity` of it.
        assert_eq!(run("'abcabc'.indexOf('c', 3)"), "5");
        assert_eq!(run("'abcabc'.indexOf('a', -10)"), "0");
        assert_eq!(run("'abc'.indexOf('', 9)"), "3");
        // §22.1.3.12: `lastIndexOf` treats a NaN position as +∞.
        assert_eq!(run("'abcabc'.lastIndexOf('c')"), "5");
        assert_eq!(run("'abcabc'.lastIndexOf('c', NaN)"), "5");
        assert_eq!(run("'abcabc'.lastIndexOf('c', 3)"), "2");
        assert_eq!(run("'abc'.lastIndexOf('', 1)"), "1");
        // The search and position arguments are converted with ToString/ToNumber,
        // which run `valueOf`/`toString`.
        assert_eq!(
            run("'AB'.indexOf({ toString: function() { return 'B'; } })"),
            "1"
        );
        assert_eq!(
            run("'ABB'.indexOf('B', { valueOf: function() { return 2; } })"),
            "2"
        );
        // §22.1.3.8 / §22.1.3.7 / §22.1.3.24 step 3: a RegExp is a TypeError.
        assert_eq!(
            caught("'a/b'.includes(/a/)"),
            "TypeError: First argument to String.prototype.includes must not be a regular expression"
        );
        assert!(caught("'a'.startsWith(/a/)").starts_with("TypeError: "));
        assert!(caught("'a'.endsWith(/a/)").starts_with("TypeError: "));
        // A `Symbol.match` of false lets a RegExp through as an ordinary string.
        assert_eq!(
            run("var re = /a/; re[Symbol.match] = false; 'x/a/y'.includes(re)"),
            "true"
        );
        // `endsWith` clamps its end position and ignores a missing one.
        assert_eq!(run("'abc'.endsWith('b', 2)"), "true");
        assert_eq!(run("'abc'.endsWith('c', undefined)"), "true");
        assert_eq!(run("'abc'.endsWith('b', 99)"), "false");
    }

    #[test]
    fn string_methods_coerce_the_receiver_and_refuse_nullish_this() {
        // RequireObjectCoercible(this): a nullish receiver is a TypeError, not
        // the global object the call path would otherwise substitute.
        assert!(caught("String.prototype.trim.call(undefined)").starts_with("TypeError: "));
        assert!(caught("String.prototype.indexOf.call(null, 'a')").starts_with("TypeError: "));
        // ToString(this) runs a user `toString`, and whitespace is the JS set.
        assert_eq!(
            run("String.prototype.trim.call({ toString: function() { return ' abc '; } })"),
            "abc"
        );
        assert_eq!(run("'\\uFEFFx\\u00A0'.trim()"), "x");
        assert_eq!(run("'\\u0085x'.trim() === '\\u0085x'"), "true");
        assert_eq!(run("String.prototype.trim.length"), "0");
        // A Symbol is not convertible to a string, as a search value or receiver.
        assert!(caught("'a'.indexOf(Symbol())").starts_with("TypeError: "));
        assert!(caught("'a'.concat(Symbol())").starts_with("TypeError: "));
        assert!(caught("String.prototype.replace.call(Symbol())").starts_with("TypeError: "));
    }

    #[test]
    fn nested_new_associates_constructor_arguments_and_members() {
        assert!(caught("new new String").starts_with("TypeError: "));
        assert_eq!(
            run("function A(){return function B(x){this.x=x}}; (new new A()(7)).x"),
            "7"
        );
        assert_eq!(
            run("function A(){return {B:function(x){this.x=x}}}; (new new A().B(9)).x"),
            "9"
        );
        assert_eq!(
            run(
                "function A(){return function B(){return function C(x){this.x=x}}};(new new new A()()(3)).x"
            ),
            "3"
        );
    }

    #[test]
    fn array_conversion_and_string_exotic_deletion_are_observable() {
        assert_eq!(
            run("let a=[1,2];a.toString=()=> 'custom';String(a)"),
            "custom"
        );
        assert_eq!(
            run("let a=[1,2];a[Symbol.toPrimitive]=h=>h;String(a)"),
            "string"
        );
        assert_eq!(run("let a=[1,2];a.valueOf=()=>7;Number(a)"), "7");
        assert_eq!(run("let a=[1,2];a.join=()=> 'join';String(a)"), "join");
        assert_eq!(run("let a=[];a.push(a);String(a)"), "");
        assert_eq!(
            run(
                "let a=[];a.join=null;Object.prototype.toString=()=> 'edited';Array.prototype.toString.call(a)"
            ),
            "[object Array]"
        );
        assert_eq!(
            run(
                "let s=new String('ab'); s['01']='x'; [delete s.length,delete s[0],delete s[1],delete s[5],delete s['01'],s.length,s[0]].join('|')"
            ),
            "false|false|false|true|true|2|a"
        );
        assert!(
            caught("(function(){'use strict'; let s=new String('ab');delete s.length})()")
                .starts_with("TypeError: ")
        );
    }

    #[test]
    fn boxed_string_uses_genuine_prototype_and_coercion_hooks() {
        assert_eq!(
            run("Object.prototype.toString.call(String.prototype)"),
            "[object String]"
        );
        assert_eq!(run("String.prototype.valueOf()"), "");
        assert_eq!(run("String.prototype.length"), "0");
        assert_eq!(
            run("let s=new String('x'); delete String.prototype.toString; s.toString()"),
            "[object String]"
        );
        assert_eq!(
            run("let s=new String('x'); Object.setPrototypeOf(s,null); typeof s.charAt"),
            "undefined"
        );
        assert_eq!(
            run("let s=new String('x'); String.prototype[5]='z'; s[5]"),
            "z"
        );
        assert_eq!(
            run("let s=new String('x'); s.toString=()=> 'e\\u0301'; s.normalize()"),
            "é"
        );
        assert_eq!(
            run("let s=new String('x'); s[Symbol.toPrimitive]=()=> 'AbC'; s.toLowerCase()"),
            "abc"
        );
    }

    #[test]
    fn string_symbol_delegates_preserve_original_receiver_and_order() {
        for (name, symbol, extra) in [
            ("replace", "replace", ", 'x'"),
            ("replaceAll", "replace", ", 'x'"),
            ("split", "split", ", 2"),
            ("match", "match", ""),
            ("matchAll", "matchAll", ""),
            ("search", "search", ""),
        ] {
            let source = format!(
                "let s=new String('x'); s.toString=()=>{{throw Error('must not coerce')}}; let r={{[Symbol.{symbol}](v){{return v===s}}}}; s.{name}(r{extra})"
            );
            assert_eq!(run(&source), "true", "{name}");
            let source = format!(
                "let r={{[Symbol.{symbol}](v){{return typeof v==='string'&&v==='x'}}}}; 'x'.{name}(r{extra})"
            );
            assert_eq!(run(&source), "true", "{name}");
        }
    }

    #[test]
    fn normalize_uses_real_unicode_forms_and_preserves_lone_surrogates() {
        assert_eq!(units_of("'e\\u0301'.normalize()"), "00e9");
        assert_eq!(units_of("'\\u00e9'.normalize('NFD')"), "0065 0301");
        assert_eq!(run("'\\ufb01'.normalize('NFKC')"), "fi");
        assert_eq!(run("'\\ufb01'.normalize('NFKD')"), "fi");
        assert_eq!(
            units_of("'\\ud800e\\u0301\\udc00'.normalize()"),
            "d800 00e9 dc00"
        );
        assert_eq!(units_of("'\\ud83d\\ude00'.normalize()"), "d83d de00");
        assert_eq!(run("String.prototype.normalize.length"), "0");
        assert_eq!(run("String.prototype.normalize.name"), "normalize");
        assert_eq!(run("'abc'.normalize(undefined) === 'abc'"), "true");
        assert!(caught("'x'.normalize('nfc')").starts_with("RangeError: "));
        assert!(caught("'x'.normalize(Symbol())").starts_with("TypeError: "));
        assert!(caught("String.prototype.normalize.call(null)").starts_with("TypeError: "));
        assert_eq!(
            run(
                "let l=[]; String.prototype.normalize.call({toString(){l.push('this');return 'x'}},{toString(){l.push('form');return 'NFC'}}); l.join(',')"
            ),
            "this,form"
        );
        assert_eq!(
            run("let s=new String('x'); s.toString=()=> 'e\\u0301'; s.normalize()"),
            "é"
        );
    }

    #[test]
    fn is_well_formed_reports_an_unpaired_surrogate_and_to_well_formed_replaces_it() {
        assert_eq!(run("'abc'.isWellFormed()"), "true");
        assert_eq!(run("'\\uD83D\\uDE00'.isWellFormed()"), "true");
        assert_eq!(run("'\\uD800'.isWellFormed()"), "false");
        assert_eq!(run("'a\\uDC00b'.isWellFormed()"), "false");
        // A pair split across a concatenation is re-joined, so it is well formed.
        assert_eq!(run("('\\uD83D' + '\\uDE00').isWellFormed()"), "true");
        // toWellFormed: each lone surrogate becomes U+FFFD, a pair is untouched.
        assert_eq!(units_of("'a\\uDC00b'.toWellFormed()"), "0061 fffd 0062");
        assert_eq!(
            units_of("'\\uD83D\\uDE00\\uD800'.toWellFormed()"),
            "d83d de00 fffd"
        );
        assert_eq!(units_of("'\\uD83D\\uDE00'.toWellFormed()"), "d83d de00");
        assert_eq!(run("String.prototype.isWellFormed.length"), "0");
        assert_eq!(run("String.prototype.toWellFormed.length"), "0");
        // They coerce the receiver, and a nullish receiver is a TypeError.
        assert_eq!(
            run("String.prototype.isWellFormed.call({ toString: function() { return 'x'; } })"),
            "true"
        );
        assert!(caught("String.prototype.toWellFormed.call(undefined)").starts_with("TypeError: "));
        assert!(caught("String.prototype.isWellFormed.call(null)").starts_with("TypeError: "));
    }

    #[test]
    fn substring_clamps_negative_bounds_to_zero_and_swaps_reversed_ones() {
        // Unlike `slice`, a negative bound is 0 and never an offset from the end.
        assert_eq!(run("'gnulluna'.substring(null, -3)"), "");
        assert_eq!(run("'abc'.substring(-2, -1)"), "");
        assert_eq!(run("'abc'.substring(-1, 2)"), "ab");
        assert_eq!(run("'abc'.substring(2, 0)"), "ab");
        assert_eq!(run("'abc'.substring(1)"), "bc");
        assert_eq!(run("'abc'.substring(NaN, Infinity)"), "abc");
        assert_eq!(run("'abc'.substring(-Infinity, undefined)"), "abc");
        assert_eq!(run("'abc'.substring(0, -Infinity)"), "");
        assert_eq!(run("'abc'.substring(1.9, 2.9)"), "b");
    }

    #[test]
    fn a_dollar_reference_past_the_last_capture_is_copied_as_written() {
        // ECMA-262 22.1.3.19.1: with no captures, `$1` is literal text, and a
        // two-digit reference is used only when its number is a real group.
        assert_eq!(run("'abc'.replaceAll('b', '$1')"), "a$1c");
        assert_eq!(run("'abc'.replace(/(b)/, '$2')"), "a$2c");
        assert_eq!(run("'abc'.replace(/(b)/, '$1$2')"), "ab$2c");
        assert_eq!(run("'abc'.replace(/(b)/, '$11')"), "ab1c");
    }

    #[test]
    fn slice_clamps_infinite_bounds_and_counts_negative_ones_from_the_end() {
        // ECMA-262 22.1.3.24: a negative bound counts from the end, and an infinite
        // one clamps before it is ever an index (this used to slice past the end).
        assert_eq!(run("'abc'.slice(Infinity)"), "");
        assert_eq!(run("'abc'.slice(-Infinity)"), "abc");
        assert_eq!(run("'abc'.slice(1, Infinity)"), "bc");
        assert_eq!(run("'abc'.slice(-2)"), "bc");
        assert_eq!(run("'abc'.slice(2, 1)"), "");
        assert_eq!(run("'abc'.slice(-1, -Infinity)"), "");
        assert_eq!(run("'ab'.slice(Infinity, Infinity)"), "");
    }

    #[test]
    fn repeat_of_the_empty_string_is_empty_for_any_count() {
        // The copy loop would run once per repetition, so an empty receiver must
        // not reach it.
        assert_eq!(
            run("''.repeat(1e15).length === 0 ? 'empty' : 'not'"),
            "empty"
        );
        assert!(caught("''.repeat(-1)").starts_with("RangeError: "));
    }

    #[test]
    fn string_raw_reads_raw_through_get_and_converts_with_to_string() {
        assert_eq!(run("String.raw({ raw: ['a', 'b'] }, 1)"), "a1b");
        assert!(caught("String.raw({ raw: ['a', 'b'] }, Symbol())").starts_with("TypeError: "));
        assert!(
            caught("String.raw({ get raw() { throw new RangeError('raw'); } })")
                .starts_with("RangeError: ")
        );
    }

    #[test]
    fn replace_all_and_split_hand_their_receiver_to_the_delegate_unconverted() {
        // A plain object is the `this` value the delegate sees, unconverted, and a
        // primitive string receiver is the primitive (ECMA-262 22.1.3.20 step 2.d.i).
        assert_eq!(
            run(
                "var o = { toString: function() { throw new Error('early'); } }; var seen = null; \
                 String.prototype.replaceAll.call(o, { [Symbol.replace]: function(O) { seen = O; return 'r'; } }, 'x'); \
                 String(seen === o)"
            ),
            "true"
        );
        assert_eq!(
            run(
                "var seen = null; 'Leo'.replace({ [Symbol.replace]: function(O) { seen = O; return 'r'; } }, 'x'); typeof seen"
            ),
            "string"
        );
        // A `@@split` delegate runs before `ToString(this)`, so a throwing `toString`
        // on the receiver is never reached.
        assert_eq!(
            run(
                "var s = { toString: function() { throw new Error('early'); } }; \
                 String.prototype.split.call(s, { [Symbol.split]: function() { return 'ok'; } })"
            ),
            "ok"
        );
        assert_eq!(run("String.prototype.split.length"), "2");
    }

    #[test]
    fn the_string_iterator_is_named_by_its_well_known_symbol_and_has_no_values_alias() {
        assert_eq!(
            run("String.prototype[Symbol.iterator].name"),
            "[Symbol.iterator]"
        );
        assert_eq!(run("String(typeof String.prototype.values)"), "undefined");
    }

    #[test]
    fn locale_compare_treats_a_missing_argument_as_undefined() {
        assert_eq!(run("'undefined'.localeCompare()"), "0");
        assert_eq!(
            run("'a'.localeCompare() === 'a'.localeCompare(undefined)"),
            "true"
        );
    }

    #[test]
    fn a_boolean_with_no_argument_is_false_for_string_receivers() {
        // ECMA-262 20.3.1.1: an absent value is `undefined`, which is falsy, so
        // both `Boolean()` and `new Boolean` are false.
        assert_eq!(run("String(Boolean())"), "false");
        assert_eq!(run("String(new Boolean)"), "false");
        assert_eq!(
            run("var b = new Boolean; b.charAt = String.prototype.charAt; \
                 b.charAt(false) + b.charAt(true) + b.charAt(2)"),
            "fal"
        );
    }

    #[test]
    fn to_string_reads_accessor_to_primitive_and_to_string_through_get() {
        // GetMethod(@@toPrimitive) runs the getter: an undefined result means
        // there is no exotic method, so OrdinaryToPrimitive reads `toString` with
        // [[Get]] too, and an accessor `toString` is called.
        assert_eq!(
            run(
                "var calls = 0; var o = { get [Symbol.toPrimitive]() { calls++; return undefined; }, \
                 get toString() { return function() { return 'x'; }; } }; \
                 String.prototype.trim.call(o) + calls"
            ),
            "x1"
        );
        // An accessor that yields a method gets the hint as its argument.
        assert_eq!(
            run(
                "String({ get [Symbol.toPrimitive]() { return function(hint) { return 'h:' + hint; }; } })"
            ),
            "h:string"
        );
    }

    #[test]
    fn locale_case_methods_are_built_in_functions_that_are_not_constructors() {
        assert_eq!(run("'bJ'.toLocaleUpperCase()"), "BJ");
        assert_eq!(run("'BJ'.toLocaleLowerCase()"), "bj");
        assert_eq!(run("String.prototype.toLocaleUpperCase.call(true)"), "TRUE");
        assert_eq!(run("String.prototype.toLocaleUpperCase.length"), "0");
        // A built-in has no `prototype` and no [[Construct]] (ECMA-262 10.3.1).
        assert_eq!(
            run("String(String.prototype.toLocaleLowerCase.prototype)"),
            "undefined"
        );
        assert!(caught("new String.prototype.toLocaleUpperCase()").starts_with("TypeError: "));
        assert!(
            caught("String.prototype.toLocaleLowerCase.call(undefined)").starts_with("TypeError: ")
        );
    }

    #[test]
    fn locale_case_mapping_preserves_context_and_validates_all_locales() {
        assert_eq!(run("'Iİiı'.toLocaleLowerCase('tr')"), "ıiiı");
        assert_eq!(run("'Iİiı'.toLocaleUpperCase('az')"), "IİİI");
        assert_eq!(
            units_of(r"'I\u0300'.toLocaleLowerCase('lt')"),
            "0069 0307 0300"
        );
        assert_eq!(units_of(r"'i\u0307'.toLocaleUpperCase('lt')"), "0049");
        assert_eq!(run("'άδικος'.toLocaleUpperCase('el')"), "ΑΔΙΚΟΣ");
        assert_eq!(
            units_of(r"'\ud800I\u0307\udc00'.toLocaleLowerCase('tr')"),
            "d800 0069 dc00"
        );
        assert_eq!(run("'I'.toLocaleLowerCase(['en','tr'])"), "i");
        assert_eq!(run("'I'.toLocaleLowerCase(['zz','tr'])"), "i");
        // The pinned ECMA-402 CanonicalizeLocaleList step validates all
        // entries, even when the first locale is used for case conversion.
        assert!(caught("'I'.toLocaleLowerCase(['tr','en_US'])").starts_with("RangeError: "));
        assert_eq!(
            run(
                r"let log=[];let locales={get length(){log.push('length');return 2},get 0(){log.push('first');return 'tr'},get 1(){log.push('second');return 'en'}};let receiver={toString(){log.push('receiver');return 'I'}};String.prototype.toLocaleLowerCase.call(receiver,locales)+'|'+log.join(',')"
            ),
            "ı|receiver,length,first,second"
        );
    }

    #[test]
    fn annex_b_html_methods_wrap_the_receiver_and_escape_the_attribute() {
        assert_eq!(run("'x'.bold()"), "<b>x</b>");
        assert_eq!(run("'x'.anchor('a\"b')"), "<a name=\"a&quot;b\">x</a>");
        assert_eq!(run("'x'.anchor()"), "<a name=\"undefined\">x</a>");
        assert_eq!(run("'x'.link('u')"), "<a href=\"u\">x</a>");
        assert_eq!(run("'x'.fontcolor('red')"), "<font color=\"red\">x</font>");
        assert_eq!(run("'x'.fontsize(7)"), "<font size=\"7\">x</font>");
        // A method with no attribute ignores its argument.
        assert_eq!(run("'x'.bold(1)"), "<b>x</b>");
        assert_eq!(run("String.prototype.small.call(12)"), "<small>12</small>");
        assert_eq!(run("String.prototype.anchor.length"), "1");
        assert_eq!(run("String.prototype.link.length"), "1");
        assert_eq!(run("String.prototype.sup.length"), "0");
        assert_eq!(
            run(
                "var d = Object.getOwnPropertyDescriptor(String.prototype, 'big'); \
                 String(d.writable && !d.enumerable && d.configurable)"
            ),
            "true"
        );
        // RequireObjectCoercible(this) is a TypeError, and the receiver is converted
        // before the attribute value, as B.2.2.2 steps 2 and 4 order them.
        assert!(caught("String.prototype.sub.call(undefined)").starts_with("TypeError: "));
        assert_eq!(
            run("var log = ''; \
                 String.prototype.anchor.call({ toString: function() { log += 't'; return 'x'; } }, \
                   { toString: function() { log += 'v'; return 'y'; } }); log"),
            "tv"
        );
        assert!(
            caught("'x'.link({ toString: function() { throw new RangeError('no'); } })")
                .starts_with("RangeError: ")
        );
        assert!(caught("new String.prototype.bold()").starts_with("TypeError: "));
    }

    #[test]
    fn substr_clamps_infinite_and_fractional_arguments_before_slicing() {
        // B.2.2.1 steps 5-10: a `+Infinity` start is the end of the string, not an
        // index, so it answers empty rather than slicing past the end.
        assert_eq!(run("'abc'.substr(Infinity)"), "");
        assert_eq!(run("'abc'.substr(Infinity, Infinity)"), "");
        assert_eq!(run("'ab'.substr(Infinity, 2)"), "");
        assert_eq!(run("'abc'.substr(-Infinity)"), "abc");
        assert_eq!(run("'abc'.substr(-Infinity, Infinity)"), "abc");
        assert_eq!(run("'abc'.substr(1, Infinity)"), "bc");
        assert_eq!(run("'abc'.substr(-1)"), "c");
        assert_eq!(run("'abc'.substr(-2, -Infinity)"), "");
        assert_eq!(run("'abc'.substr(0, -1)"), "");
        assert_eq!(run("'abc'.substr(NaN, 2)"), "ab");
        assert_eq!(run("'abc'.substr(1.9, 1.9)"), "b");
        assert_eq!(run("'abc'.substr(2, undefined)"), "c");
    }
}
