//! JavaScript values and the realm-owned object arena.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;
use std::hash::Hasher;
use std::num::FpCategory;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::Weak;

use crate::JsError;
use render_dom::{NodeId, RangeId};
use url::Url;

use crate::bigint::JsBigInt;
use crate::parser::FunctionKind;
use crate::runtime::builtins::intl::{IntlKind, IntlOp, IntlValue};
use crate::runtime::builtins::temporal::{TemporalKind, TemporalMethod, TemporalValue};
use crate::runtime::types::ArgumentsMap;
use crate::runtime::types::ElementRect;
use crate::utf16::JsString;

mod dense_element;
use dense_element::{DenseElement, PropertyRef};
mod id_map;
use id_map::IdMap;
mod object_slots;
pub(crate) use object_slots::ObjectSlots;
mod property_map;
use property_map::{Layout as PropertyLayout, PropertyMap};

/// Stable identity for an object allocated in a [`Realm`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectId(pub(crate) usize);

impl ObjectId {
    /// Return the opaque identity, including its generation, for diagnostics.
    #[must_use]
    pub const fn as_usize(self) -> usize {
        self.0
    }

    // A zero-generation handle is the slot itself. The bootstrap installers
    // append fresh slots, so they can still construct intrinsics by index.
    #[cfg(target_pointer_width = "64")]
    const STRIDE: usize = 1 << 32;
    #[cfg(not(target_pointer_width = "64"))]
    const STRIDE: usize = 1 << 24;

    // Reserve a generation bit for the host-only [[IsHTMLDDA]] brand.
    // This keeps the very hot ToBoolean path allocation- and heap-lookup-free
    // without increasing the size of JsValue. The arena authenticates the
    // complete identity, including this bit, and clears it when recycling.
    const HTML_DDA: usize = 1 << (usize::BITS - 1);

    pub(crate) const fn is_html_dda(self) -> bool {
        self.0 & Self::HTML_DDA != 0
    }

    const fn with_html_dda(self, brand: bool) -> Self {
        Self((self.0 & !Self::HTML_DDA) | if brand { Self::HTML_DDA } else { 0 })
    }

    const fn slot(self) -> usize {
        self.0 % Self::STRIDE
    }
}

/// Values supported by the initial interpreter vertical slice.
#[derive(Clone, Debug, PartialEq)]
pub enum JsValue {
    Undefined,
    Null,
    Boolean(bool),
    Number(f64),
    /// The `BigInt` primitive (ECMA-262 6.1.6.2): an exact integer.
    BigInt(JsBigInt),
    String(JsString),
    Symbol(JsSymbol),
    Object(ObjectId),
}

/// A symbol and its immutable description share one allocation across copies.
/// This keeps the symbol payload in `JsValue` to a single pointer.
#[derive(Clone, Debug, PartialEq)]
pub struct JsSymbol(Arc<SymbolData>);

#[derive(Debug, PartialEq)]
struct SymbolData {
    id: u64,
    description: Option<JsString>,
}

/// A weak symbol does not own its reference-counted primitive allocation.
#[derive(Clone, Debug)]
pub(crate) struct WeakSymbol(Weak<SymbolData>);

impl PartialEq for WeakSymbol {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum WeakTarget {
    Object(ObjectId),
    Symbol(WeakSymbol),
}

impl WeakTarget {
    pub(crate) fn new(value: &JsValue) -> Option<Self> {
        match value {
            JsValue::Object(object) => Some(Self::Object(*object)),
            JsValue::Symbol(symbol) => Some(Self::Symbol(WeakSymbol(Arc::downgrade(&symbol.0)))),
            _ => None,
        }
    }

    pub(crate) fn upgrade(&self, realm: &Realm) -> Option<JsValue> {
        match self {
            Self::Object(object) => realm.object(*object).map(|_| JsValue::Object(*object)),
            Self::Symbol(symbol) => symbol
                .0
                .upgrade()
                .map(|symbol| JsValue::Symbol(JsSymbol(symbol))),
        }
    }
}

/// A finalization registration has weak target/token edges but a strong
/// held value. Clearing the target moves the cell into pending cleanup.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FinalizationCell {
    pub(crate) target: Option<WeakTarget>,
    pub(crate) held: JsValue,
    pub(crate) token: Option<WeakTarget>,
}

/// Symbol ids below this constant are reserved for the well-known symbols
/// installed during realm bootstrap; runtime symbols start above it.
pub(crate) const FIRST_DYNAMIC_SYMBOL_ID: u64 = 1_000;

impl JsSymbol {
    pub(crate) fn new(id: u64, description: Option<JsString>) -> Self {
        Self(Arc::new(SymbolData { id, description }))
    }

    /// The well-known symbol whose registry key is `name` ("@@iterator",
    /// "@@toStringTag", ...). ECMA-262 6.1.5.1 gives each one the description
    /// `Symbol.<name>` (for example `Symbol.iterator`), which is what
    /// `description`, `toString()` and the names of functions derived from the
    /// symbol show; the registry key itself is never observable.
    #[must_use]
    pub(crate) fn well_known(name: &str) -> Self {
        let (id, text): (u32, &'static str) = match name {
            "@@iterator" => (1, "Symbol.iterator"),
            "@@asyncIterator" => (2, "Symbol.asyncIterator"),
            "@@toStringTag" => (3, "Symbol.toStringTag"),
            "@@toPrimitive" => (4, "Symbol.toPrimitive"),
            "@@hasInstance" => (5, "Symbol.hasInstance"),
            "@@species" => (6, "Symbol.species"),
            "@@isConcatSpreadable" => (7, "Symbol.isConcatSpreadable"),
            "@@unscopables" => (8, "Symbol.unscopables"),
            "@@match" => (9, "Symbol.match"),
            "@@matchAll" => (10, "Symbol.matchAll"),
            "@@replace" => (11, "Symbol.replace"),
            "@@search" => (12, "Symbol.search"),
            "@@split" => (13, "Symbol.split"),
            "@@dispose" => (14, "Symbol.dispose"),
            "@@asyncDispose" => (15, "Symbol.asyncDispose"),
            _ => return Self::new(0, None),
        };
        let slot = usize::try_from(id - 1).unwrap_or(0);
        WELL_KNOWN_SYMBOLS[slot]
            .get_or_init(|| Self::new(u64::from(id), Some(JsString::from(text))))
            .clone()
    }

    #[must_use]
    pub fn id(&self) -> u64 {
        self.0.id
    }

    #[must_use]
    pub fn description(&self) -> Option<&JsString> {
        self.0.description.as_ref()
    }

    /// The canonical string form (`Symbol(description)` / `Symbol()`), as code
    /// units so a lone surrogate in the description survives.
    #[must_use]
    pub fn to_display(&self) -> JsString {
        match &self.0.description {
            Some(description) => JsString::from("Symbol(")
                .concat(description)
                .concat(&JsString::from(")")),
            None => JsString::from("Symbol()"),
        }
    }
}

impl JsValue {
    /// The string conversion of a primitive (ECMA-262 `ToString` for the
    /// non-object cases), as a code-unit string.
    #[must_use]
    pub fn to_js_string(&self) -> JsString {
        match self {
            Self::String(value) => value.clone(),
            Self::Undefined => cached_js_string(&UNDEFINED_TEXT, "undefined"),
            Self::Null => cached_js_string(&NULL_TEXT, "null"),
            Self::Boolean(true) => cached_js_string(&TRUE_TEXT, "true"),
            Self::Boolean(false) => cached_js_string(&FALSE_TEXT, "false"),
            Self::Number(value) => number_to_js_string(*value),
            Self::BigInt(value) => JsString::from(value.to_string_radix(10)),
            Self::Symbol(symbol) => symbol.to_display(),
            Self::Object(_) => cached_js_string(&OBJECT_TEXT, "[object Object]"),
        }
    }
}

static UNDEFINED_TEXT: OnceLock<JsString> = OnceLock::new();
static NULL_TEXT: OnceLock<JsString> = OnceLock::new();
static TRUE_TEXT: OnceLock<JsString> = OnceLock::new();
static FALSE_TEXT: OnceLock<JsString> = OnceLock::new();
static OBJECT_TEXT: OnceLock<JsString> = OnceLock::new();
// Well-known symbols are queried on every iterator-result and arguments-object
// creation; their descriptions are constants, not a fresh format!/UTF-16
// allocation each time.
static WELL_KNOWN_SYMBOLS: [OnceLock<JsSymbol>; 15] = [const { OnceLock::new() }; 15];

fn cached_js_string(slot: &'static OnceLock<JsString>, text: &str) -> JsString {
    slot.get_or_init(|| JsString::from(text)).clone()
}

/// Integer `0..SMALL_INTEGER_CACHE` strings shared across conversions. Numeric
/// loops, array index keys and obfuscated-bundle decoders stringify the same
/// small integers millions of times; sharing their code-unit buffers removes
/// both number formatting and an allocation from each conversion.
const SMALL_INTEGER_CACHE: usize = 4096;

fn small_integer_strings() -> &'static [JsString] {
    static CACHE: OnceLock<Vec<JsString>> = OnceLock::new();
    CACHE.get_or_init(|| {
        (0..SMALL_INTEGER_CACHE)
            .map(|value| JsString::from(value.to_string()))
            .collect()
    })
}

/// `ToString(Number)` as a `JsString` without the `String` round trip for
/// integral values. Every integer with `|x| <= 2^53 - 1` is represented
/// exactly by IEEE-754 and has exact decimal digits, so writing those digits
/// directly matches the spec's shortest form while skipping Grisu.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    reason = "the range and fract checks make the casts exact and non-negative"
)]
fn number_to_js_string(value: f64) -> JsString {
    if value >= 0.0 && value < SMALL_INTEGER_CACHE as f64 {
        let index = value as usize;
        if index as f64 == value {
            return small_integer_strings()[index].clone();
        }
    }
    if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0 {
        let mut digits = value.abs() as u64;
        let mut buffer = [0_u16; 21];
        let mut cursor = buffer.len();
        loop {
            cursor -= 1;
            buffer[cursor] = u16::from(b'0') + (digits % 10) as u16;
            digits /= 10;
            if digits == 0 {
                break;
            }
        }
        if value < 0.0 {
            cursor -= 1;
            buffer[cursor] = u16::from(b'-');
        }
        return JsString::from_units(&buffer[cursor..]);
    }
    JsString::from(number_to_string(value))
}

/// ECMA-262 `ToString(Number)`: shortest round-trip digits with decimal
/// notation for `1e-6 <= |x| < 1e21` and exponential notation outside that
/// range (`1e+21`, `1.5e-7`).
#[allow(
    clippy::cast_sign_loss,
    reason = "the digit-count and exponent branches guarantee non-negative values"
)]
pub(crate) fn number_to_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_positive() {
            "Infinity".to_owned()
        } else {
            "-Infinity".to_owned()
        };
    }
    if value.classify() == FpCategory::Zero {
        return "0".to_owned();
    }
    let negative = value < 0.0;
    // `{:e}` renders the shortest round-trip mantissa, e.g. `1.5e-7`.
    let formatted = format!("{:e}", value.abs());
    let (mantissa, exponent) = formatted
        .split_once('e')
        .expect("LowerExp always emits an exponent");
    let exponent: i32 = exponent.parse().expect("LowerExp emits a decimal exponent");
    let digits: String = mantissa
        .chars()
        .filter(|character| *character != '.')
        .collect();
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        reason = "shortest round-trip digit counts stay far below i32::MAX"
    )]
    let k = digits.len() as i32;
    let n = exponent + 1;
    let text = if k <= n && n <= 21 {
        let mut text = digits;
        text.push_str(&"0".repeat((n - k) as usize));
        text
    } else if 0 < n && n <= 21 {
        let mut text = digits;
        text.insert(n as usize, '.');
        text
    } else if -6 < n && n <= 0 {
        format!("0.{}{}", "0".repeat((-n) as usize), digits)
    } else {
        let exponent = n - 1;
        let sign = if exponent < 0 { "-" } else { "+" };
        let magnitude = exponent.unsigned_abs();
        if k == 1 {
            format!("{digits}e{sign}{magnitude}")
        } else {
            format!("{}.{}e{sign}{magnitude}", &digits[..1], &digits[1..])
        }
    };
    if negative { format!("-{text}") } else { text }
}

pub(crate) fn location_components(url: &Url) -> [(&'static str, String); 9] {
    let hostname = url.host_str().unwrap_or_default().to_owned();
    let port = url.port().map_or_else(String::new, |port| port.to_string());
    let host = if port.is_empty() {
        hostname.clone()
    } else {
        format!("{hostname}:{port}")
    };
    [
        ("href", url.as_str().to_owned()),
        ("origin", url.origin().ascii_serialization()),
        ("protocol", format!("{}:", url.scheme())),
        ("host", host),
        ("hostname", hostname),
        ("port", port),
        ("pathname", url.path().to_owned()),
        (
            "search",
            url.query()
                .map_or_else(String::new, |query| format!("?{query}")),
        ),
        (
            "hash",
            url.fragment()
                .map_or_else(String::new, |fragment| format!("#{fragment}")),
        ),
    ]
}

/// An own property descriptor: either a data property (value slot) or an
/// accessor property (getter/setter function objects).
#[derive(Clone, Debug, PartialEq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "ECMAScript descriptor attributes are independent flags; the empty-accessor bit preserves the kind without increasing descriptor storage"
)]
pub struct PropertyDescriptor {
    // A present but undefined getter and setter is still an accessor.
    // Nonempty accessors already carry their kind in the callable slots,
    // so the extra bit is set only for the otherwise ambiguous empty case.
    pub empty_accessor: bool,
    pub value: JsValue,
    pub writable: bool,
    pub getter: Option<ObjectId>,
    pub setter: Option<ObjectId>,
    pub enumerable: bool,
    pub configurable: bool,
}

impl PropertyDescriptor {
    #[must_use]
    pub const fn data(value: JsValue) -> Self {
        Self {
            empty_accessor: false,
            value,
            writable: true,
            getter: None,
            setter: None,
            enumerable: true,
            configurable: true,
        }
    }

    pub(crate) const fn builtin(value: JsValue) -> Self {
        Self {
            empty_accessor: false,
            value,
            writable: true,
            getter: None,
            setter: None,
            enumerable: false,
            configurable: true,
        }
    }

    /// Accessor properties carry function objects in the getter/setter
    /// slots and never use the value slot.
    #[must_use]
    pub fn is_accessor(&self) -> bool {
        self.empty_accessor || self.getter.is_some() || self.setter.is_some()
    }
}

/// The value of the own data property `property` of `target` under `key`. A
/// mapped index of an arguments object reads its parameter, as the arguments
/// object's `[[GetOwnProperty]]` does, so the stored value stands only for an
/// unmapped property.
fn stored_value(target: &JsObject, key: &str, property: PropertyRef<'_>) -> JsValue {
    if let ObjectHost::Arguments(Some(map)) = &target.host
        && let Some(value) = map.mapped_value(key)
    {
        return value;
    }
    property.value().clone()
}

/// The descriptor of the own property `property` of `target` under `key`, with
/// the value [`stored_value`] reads.
fn stored_descriptor(
    target: &JsObject,
    key: &str,
    property: PropertyRef<'_>,
) -> PropertyDescriptor {
    property.with_value(stored_value(target, key, property))
}

/// Largest canonical index held in an Array's dense element vector. Real
/// script arrays are small; a sparse write at a very large index stays in
/// the property map so `new Array(1e9)[1e9] = 1` does not allocate a billion
/// slots.
const MAX_DENSE_ELEMENTS: usize = 65_536;

/// The dense slot index `key` names on `target`, when `target` uses the dense
/// element vector for canonical indices below the cap. Array exotic objects
/// and mapped/unmapped arguments objects both store their indexed properties
/// there; arguments objects are created on every call that observes
/// `arguments`, so avoiding decimal String keys per argument matters.
fn dense_array_index(target: &JsObject, key: &str) -> Option<usize> {
    if !matches!(target.host, ObjectHost::Array | ObjectHost::Arguments(_)) {
        return None;
    }
    let index = canonical_index(key)? as usize;
    (index < MAX_DENSE_ELEMENTS).then_some(index)
}

/// Borrow the own property descriptor under `key`, consulting an Array's
/// dense elements before the named-property map.
fn own_descriptor_ref<'a>(target: &'a JsObject, key: &str) -> Option<PropertyRef<'a>> {
    if let Some(index) = dense_array_index(target, key)
        && let Some(Some(element)) = target.elements.get(index)
    {
        return Some(element.property());
    }
    target.properties.get(key).map(PropertyRef::Detailed)
}

/// ECMAScript `SameValue` for two JavaScript values: `NaN` equals itself and
/// `+0` differs from `-0`.
#[allow(
    clippy::float_cmp,
    reason = "SameValue compares IEEE values bit-for-bit by definition"
)]
pub(crate) fn same_value(left: &JsValue, right: &JsValue) -> bool {
    match (left, right) {
        // ECMA-262 7.2.11 SameValue tells `+0` from `-0`.
        (JsValue::Number(left), JsValue::Number(right)) => {
            (left.is_nan() && right.is_nan())
                || (left == right && left.is_sign_negative() == right.is_sign_negative())
        }
        _ => left == right,
    }
}

/// ECMA-262 `CanonicalNumericIndexString` (§7.1.21): `-0`, and any string that
/// `ToString` of its own `ToNumber` reproduces exactly (so `"1.5"` qualifies and
/// `"1.50"` does not). Returns the number the key names.
pub(crate) fn canonical_numeric_key(key: &str) -> Option<f64> {
    if key == "-0" {
        return Some(-0.0);
    }
    let number: f64 = key.parse().ok()?;
    (JsValue::Number(number).to_js_string() == key).then_some(number)
}

/// ECMA-262 `ValidateAndApplyPropertyDescriptor` (§10.1.6.3) for a property
/// that is not configurable. The redefinition must stay non-configurable and
/// keep enumerability and kind. An accessor keeps its functions. A data
/// property that is not writable keeps its value and stays non-writable, and a
/// writable one may take a new value or lose writability.
fn non_configurable_redefinition_allowed(
    current: &PropertyDescriptor,
    next: &PropertyDescriptor,
) -> bool {
    if next.configurable
        || next.enumerable != current.enumerable
        || next.is_accessor() != current.is_accessor()
    {
        return false;
    }
    if current.is_accessor() {
        return next.getter == current.getter && next.setter == current.setter;
    }
    if current.writable {
        return true;
    }
    !next.writable && same_value(&current.value, &next.value)
}

/// ECMA-262 §6.1.7 `CanonicalNumericIndexString`: a property key is a
/// canonical numeric index string when it is the shortest decimal form of a
/// non-negative integer below 2^32. `is_canonical_index` is on every array
/// element lookup and property write, so this walks the bytes without the
/// `parse` + `to_string` allocation pair the expression used to pay.
pub(crate) fn canonical_index(key: &str) -> Option<u32> {
    let bytes = key.as_bytes();
    let first = *bytes.first()?;
    if first == b'0' {
        return (bytes.len() == 1).then_some(0);
    }
    if !(b'1'..=b'9').contains(&first) {
        return None;
    }
    let mut value = u64::from(first - b'0');
    for &byte in &bytes[1..] {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + u64::from(byte - b'0');
        if value >= u64::from(u32::MAX) {
            return None;
        }
    }
    u32::try_from(value).ok()
}

pub(crate) fn is_canonical_index(key: &str) -> bool {
    canonical_index(key).is_some()
}

/// How a property key meets an integer-indexed exotic object (ECMA-262
/// 10.4.5): an ordinary key, a valid integer index of the view, or a canonical
/// numeric string that names no element and therefore no property at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TypedKey {
    Ordinary,
    Element(usize),
    Invalid,
}

/// ECMA-262 §10.4.3.1 `StringGetOwnProperty`: the own slots a String wrapper
/// exposes for the primitive it hosts. Indexed characters are writable:false,
/// enumerable:true, configurable:false; `length` is writable:false,
/// enumerable:false, configurable:false. Ordinary properties are unaffected, so
/// this is only consulted for keys the object does not already carry.
fn string_exotic_property(text: &JsString, key: &str) -> Option<PropertyDescriptor> {
    if key == "length" {
        #[allow(
            clippy::cast_precision_loss,
            reason = "string lengths stay far below any precision boundary"
        )]
        return Some(PropertyDescriptor {
            empty_accessor: false,
            value: JsValue::Number(text.len() as f64),
            writable: false,
            getter: None,
            setter: None,
            enumerable: false,
            configurable: false,
        });
    }
    let index: u32 = key.parse().ok()?;
    if index.to_string() != key {
        return None;
    }
    let unit = text.unit_at(usize::try_from(index).ok()?)?;
    Some(PropertyDescriptor {
        empty_accessor: false,
        value: JsValue::String(JsString::from_units([unit])),
        writable: false,
        getter: None,
        setter: None,
        enumerable: true,
        configurable: false,
    })
}

/// Which kind of node a `new Text()` / `new Comment()` / `new DocumentFragment()`
/// makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DomNodeKind {
    Text,
    Comment,
    Fragment,
    /// `new Document()` (DOM): an empty XML document with no browsing context.
    Document,
}

/// The operations of `AbstractRange`, `Range` and `StaticRange` (DOM §5): the
/// getters that read a range's boundary points, and the methods of `Range`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RangeOp {
    StartContainer,
    StartOffset,
    EndContainer,
    EndOffset,
    Collapsed,
    CommonAncestorContainer,
    SetStart,
    SetEnd,
    SetStartBefore,
    SetStartAfter,
    SetEndBefore,
    SetEndAfter,
    Collapse,
    SelectNode,
    SelectNodeContents,
    CompareBoundaryPoints,
    ComparePoint,
    IsPointInRange,
    IntersectsNode,
    CloneRange,
    Detach,
    DeleteContents,
    ExtractContents,
    CloneContents,
    InsertNode,
    SurroundContents,
    ToString,
    /// `Document.prototype.createRange()`.
    CreateRange,
}

/// The operations of `Selection` (Selection API): its getters, methods, and
/// `Document.prototype.getSelection` / `Window.getSelection`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectionOp {
    GetSelection,
    AnchorNode,
    AnchorOffset,
    FocusNode,
    FocusOffset,
    IsCollapsed,
    RangeCount,
    Type,
    Direction,
    GetRangeAt,
    AddRange,
    RemoveRange,
    RemoveAllRanges,
    Empty,
    Collapse,
    SetPosition,
    CollapseToStart,
    CollapseToEnd,
    Extend,
    SetBaseAndExtent,
    SelectAllChildren,
    DeleteFromDocument,
    ContainsNode,
    ToString,
}

/// HTML element interfaces and the tag names they cover (HTML Standard §3.2.8,
/// the elements that have an interface of their own).
pub(crate) const HTML_ELEMENT_INTERFACES: &[(&str, &[&str])] = &[
    ("HTMLAnchorElement", &["a"]),
    ("HTMLAreaElement", &["area"]),
    ("HTMLAudioElement", &["audio"]),
    ("HTMLBRElement", &["br"]),
    ("HTMLBaseElement", &["base"]),
    ("HTMLBodyElement", &["body"]),
    ("HTMLButtonElement", &["button"]),
    ("HTMLCanvasElement", &["canvas"]),
    ("HTMLDListElement", &["dl"]),
    ("HTMLDataElement", &["data"]),
    ("HTMLDataListElement", &["datalist"]),
    ("HTMLDetailsElement", &["details"]),
    ("HTMLDialogElement", &["dialog"]),
    ("HTMLDirectoryElement", &["dir"]),
    ("HTMLDivElement", &["div"]),
    ("HTMLEmbedElement", &["embed"]),
    ("HTMLFieldSetElement", &["fieldset"]),
    ("HTMLFontElement", &["font"]),
    ("HTMLFormElement", &["form"]),
    ("HTMLFrameElement", &["frame"]),
    ("HTMLFrameSetElement", &["frameset"]),
    ("HTMLHRElement", &["hr"]),
    ("HTMLHeadElement", &["head"]),
    ("HTMLHeadingElement", &["h1", "h2", "h3", "h4", "h5", "h6"]),
    ("HTMLHtmlElement", &["html"]),
    ("HTMLIFrameElement", &["iframe"]),
    ("HTMLImageElement", &["img"]),
    ("HTMLInputElement", &["input"]),
    ("HTMLLIElement", &["li"]),
    ("HTMLLabelElement", &["label"]),
    ("HTMLLegendElement", &["legend"]),
    ("HTMLLinkElement", &["link"]),
    ("HTMLMapElement", &["map"]),
    ("HTMLMarqueeElement", &["marquee"]),
    ("HTMLMediaElement", &[]),
    ("HTMLMenuElement", &["menu"]),
    ("HTMLMetaElement", &["meta"]),
    ("HTMLMeterElement", &["meter"]),
    ("HTMLModElement", &["ins", "del"]),
    ("HTMLOListElement", &["ol"]),
    ("HTMLObjectElement", &["object"]),
    ("HTMLOptGroupElement", &["optgroup"]),
    ("HTMLOptionElement", &["option"]),
    ("HTMLOutputElement", &["output"]),
    ("HTMLParagraphElement", &["p"]),
    ("HTMLParamElement", &["param"]),
    ("HTMLPictureElement", &["picture"]),
    ("HTMLPreElement", &["pre"]),
    ("HTMLProgressElement", &["progress"]),
    ("HTMLQuoteElement", &["blockquote", "q"]),
    ("HTMLScriptElement", &["script"]),
    ("HTMLSelectElement", &["select"]),
    ("HTMLSlotElement", &["slot"]),
    ("HTMLSourceElement", &["source"]),
    ("HTMLSpanElement", &["span"]),
    ("HTMLStyleElement", &["style"]),
    ("HTMLTableCaptionElement", &["caption"]),
    ("HTMLTableCellElement", &["td", "th"]),
    ("HTMLTableColElement", &["col", "colgroup"]),
    ("HTMLTableElement", &["table"]),
    ("HTMLTableRowElement", &["tr"]),
    ("HTMLTableSectionElement", &["thead", "tbody", "tfoot"]),
    ("HTMLTemplateElement", &["template"]),
    ("HTMLTextAreaElement", &["textarea"]),
    ("HTMLTimeElement", &["time"]),
    ("HTMLTitleElement", &["title"]),
    ("HTMLTrackElement", &["track"]),
    ("HTMLUListElement", &["ul"]),
    ("HTMLVideoElement", &["video"]),
];

/// The `cancelBubble`, `returnValue` and `defaultPrevented` accessors of
/// `Event.prototype` (DOM §2.2). They read the event's flags rather than being
/// own data properties: an own property would shadow them, and would accept the
/// writes the setters must reject (`cancelBubble = false` has no effect, and
/// `defaultPrevented` is read-only).
fn install_event_accessors(
    objects: &mut ObjectSlots,
    prototype: ObjectId,
    function_prototype: ObjectId,
) {
    for (name, getter, setter) in [
        (
            "cancelBubble",
            NativeFunction::EventGetCancelBubble,
            Some(NativeFunction::EventSetCancelBubble),
        ),
        (
            "returnValue",
            NativeFunction::EventGetReturnValue,
            Some(NativeFunction::EventSetReturnValue),
        ),
        (
            "defaultPrevented",
            NativeFunction::EventGetDefaultPrevented,
            None,
        ),
    ] {
        let getter_object = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(getter),
            ..JsObject::default()
        });
        let setter_object = setter.map(|setter| {
            let id = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(setter),
                ..JsObject::default()
            });
            id
        });
        objects[prototype.0].properties.insert(
            name.to_owned(),
            PropertyDescriptor {
                empty_accessor: false,
                value: JsValue::Undefined,
                writable: false,
                getter: Some(getter_object),
                setter: setter_object,
                enumerable: true,
                configurable: true,
            },
        );
    }
}

/// The `Math` functions that are a single pure `f64` operation, so one native
/// variant covers them all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MathOp {
    Sin,
    Cos,
    Tan,
    Asin,
    Acos,
    Atan,
    Sinh,
    Cosh,
    Tanh,
    Asinh,
    Acosh,
    Atanh,
    Log,
    Log2,
    Log10,
    Log1p,
    Exp,
    Expm1,
    Sign,
    Trunc,
    Cbrt,
    Fround,
    F16round,
    Clz32,
    Imul,
    Atan2,
    Hypot,
}

/// `Number.isInteger` and its siblings (ECMA-262 §21.1.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NumberOp {
    IsInteger,
    IsFinite,
    IsNaN,
    IsSafeInteger,
}

/// The accessors ECMA-262 22.2.6 defines on %RegExp.prototype%.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegExpAccessor {
    Source,
    Flags,
    Global,
    IgnoreCase,
    Multiline,
    DotAll,
    Sticky,
    Unicode,
    UnicodeSets,
    HasIndices,
}

/// One Annex B.2.5 legacy `RegExp` static, read from the runtime's record of
/// the last successful match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegExpStaticProperty {
    /// `RegExp.input` and its alias `RegExp.$_`.
    Input,
    /// `RegExp.lastMatch` and `RegExp.$&`.
    LastMatch,
    /// `RegExp.lastParen` and `RegExp.$+`.
    LastParen,
    /// `RegExp.leftContext` and `` RegExp.$` ``.
    LeftContext,
    /// `RegExp.rightContext` and `RegExp.$'`.
    RightContext,
    /// `RegExp.$1` through `RegExp.$9`, 1-based.
    Capture(u8),
}

/// The Annex B.2.2 HTML methods as `(method, tag, attribute)`, where an empty
/// attribute means the method takes no argument. `NativeFunction::StrHtml`
/// indexes this table, so a method's native and its name share one row.
pub(crate) const HTML_METHODS: [(&str, &str, &str); 13] = [
    ("anchor", "a", "name"),
    ("big", "big", ""),
    ("blink", "blink", ""),
    ("bold", "b", ""),
    ("fixed", "tt", ""),
    ("fontcolor", "font", "color"),
    ("fontsize", "font", "size"),
    ("italics", "i", ""),
    ("link", "a", "href"),
    ("small", "small", ""),
    ("strike", "strike", ""),
    ("sub", "sub", ""),
    ("sup", "sup", ""),
];

impl NativeFunction {
    /// Whether the built-in begins with `RequireObjectCoercible(this)` or
    /// `ToObject(this)`, so a `null` or `undefined` receiver is a `TypeError`.
    /// An ordinary sloppy call would substitute the global object instead,
    /// which is wrong for a built-in. The call path checks this before it
    /// substitutes anything.
    pub(crate) const fn requires_coercible_this(self) -> bool {
        matches!(
            self,
            // String.prototype (ECMA-262 22.1.3), and Symbol.iterator on it.
            Self::StrCharAt
                | Self::StrCharCodeAt
                | Self::StrCodePointAt
                | Self::StrAt
                | Self::StrIndexOf
                | Self::StrLastIndexOf
                | Self::StrIncludes
                | Self::StrStartsWith
                | Self::StrEndsWith
                | Self::StrSlice
                | Self::StrSubstring
                | Self::StringSubstr
                | Self::StrPadStart
                | Self::StrPadEnd
                | Self::StrTrim
                | Self::StrTrimStart
                | Self::StrTrimEnd
                | Self::StrRepeat
                | Self::StrLocaleCompare
                | Self::StrNormalize
                | Self::StrReplace
                | Self::StrReplaceAll
                | Self::StrSplit
                | Self::StrMatch
                | Self::StrMatchAll
                | Self::StrSearch
                | Self::StrConcat
                | Self::StrToLowerCase
                | Self::StrToUpperCase
                | Self::StrToLocaleLowerCase
                | Self::StrToLocaleUpperCase
                | Self::StrIsWellFormed
                | Self::StrToWellFormed
                | Self::StrHtml(_)
                | Self::StrIterator
                // Array.prototype (ECMA-262 23.1.3): every method begins with ToObject.
                | Self::ArrayJoin
                | Self::ArrayIndexOf
                | Self::ArraySlice
                | Self::ArrayValues
                | Self::ArrayKeys
                | Self::ArrayEntries
                | Self::ArraySplice
                | Self::ArrayReverse
                | Self::ArraySort
                | Self::ArrayConcat
                | Self::ArrayShift
                | Self::ArrayUnshift
                | Self::ArrayForEach
                | Self::ArrayMap
                | Self::ArrayFilter
                | Self::ArraySome
                | Self::ArrayFind
                | Self::ArrayFindIndex
                | Self::ArrayFindLast
                | Self::ArrayFindLastIndex
                | Self::ArrayAt
                | Self::ArrayFlat
                | Self::ArrayReduceRight
                | Self::ArrayEvery
                | Self::ArrayIncludes
                | Self::ArrayReduce
                | Self::ArrayPrototypeToString
                | Self::ArrayPush
                | Self::ArrayPop
                // Object.prototype methods that begin with ToObject(this).
                | Self::ObjectPrototypeHasOwnProperty
                | Self::ObjectPrototypePropertyIsEnumerable
                // §20.1.3.5 begins with `Invoke(this, "toString")`, which coerces `this`.
                | Self::ObjectPrototypeToLocaleString
                // Date.prototype.toJSON begins with ToObject(this) (ECMA-262 21.4.4.37).
                | Self::DateToJSON
        )
    }
}

/// The functions of the `Atomics` namespace (ECMA-262 25.4). The read-modify-write
/// functions share one variant, since they differ only in how they combine bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AtomicsOp {
    ReadModifyWrite(RmwOp),
    CompareExchange,
    IsLockFree,
    Load,
    Notify,
    Store,
    Wait,
    WaitAsync,
    /// The timeout job of an `Atomics.waitAsync` waiter. It is scheduled as a
    /// timer and is not a property of the namespace object.
    WaitAsyncTimeout,
    Pause,
}

/// How an `Atomics` read-modify-write combines the stored bits with its operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RmwOp {
    Add,
    And,
    Exchange,
    Or,
    Sub,
    Xor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NativeFunction {
    MathOp(MathOp),
    NumberOp(NumberOp),
    /// A function of the `Atomics` namespace object.
    Atomics(AtomicsOp),
    /// A method, accessor or static function of one Temporal class.
    Temporal(TemporalKind, TemporalMethod),
    /// A method, accessor or static function of the `Intl` namespace.
    Intl(IntlOp),
    GetElementById,
    DocumentElementFromPoint,
    DocumentElementsFromPoint,
    ScrollIntoView,
    ElementScrollTo,
    ElementScrollBy,
    ElementScrollTopGet,
    ElementScrollTopSet,
    ElementScrollLeftGet,
    ElementScrollLeftSet,
    WindowScrollTo,
    WindowScrollBy,
    WindowScroll,
    QuerySelector,
    QuerySelectorAll,
    GetElementsByTagName,
    GetElementsByClassName,
    CloneNode,
    NamedMapItem,
    NamedMapGetNamedItem,
    NamedMapGetNamedItemNs,
    AttrGetName,
    AttrGetValue,
    CreateTextNode,
    CreateComment,
    CreateDocumentFragment,
    CreateEvent,
    GetComputedStyle,
    GlobalParseInt,
    GlobalParseFloat,
    GlobalIsNaN,
    GlobalIsFinite,
    GlobalEncodeURI,
    GlobalEncodeURIComponent,
    GlobalDecodeURI,
    GlobalDecodeURIComponent,
    GlobalEscape,
    GlobalUnescape,
    GlobalAtob,
    GlobalBtoa,
    GlobalRandomBytes,
    /// Web Crypto `SubtleCrypto.digest`: the prelude converts the buffer
    /// source to bytes and this computes the platform hash.
    GlobalDigest,
    GlobalEval,
    GlobalImport,
    /// `import.defer(specifier)`: the deferred namespace, without evaluation.
    GlobalImportDefer,
    /// `import.source(specifier)`: a source-phase import, which source text cannot provide.
    GlobalImportSource,
    GlobalNoop,
    HistoryPushState,
    HistoryReplaceState,
    HistoryBack,
    HistoryForward,
    HistoryGo,
    CssSupports,
    UrlSearchParamsGet,
    UrlSearchParamsGetAll,
    UrlSearchParamsHas,
    UrlSearchParamsSet,
    UrlSearchParamsAppend,
    UrlSearchParamsDelete,
    UrlSearchParamsSort,
    UrlSearchParamsToString,
    UrlSearchParamsForEach,
    UrlSearchParamsKeys,
    UrlSearchParamsValues,
    UrlSearchParamsEntries,
    UrlSearchParamsSize,
    UrlParse,
    UrlCanParse,
    UrlToString,
    SymbolToString,
    SymbolValueOf,
    BigIntAsIntN,
    BigIntAsUintN,
    BigIntToString,
    BigIntToLocaleString,
    BigIntValueOf,
    NumToExponential,
    NumToFixed,
    NumToLocaleString,
    NumToPrecision,
    NumToString,
    NumValueOf,
    BoolToString,
    BoolValueOf,
    CompareDocumentPosition,
    /// `Element.prototype.attachShadow` (DOM §4.2.2).
    AttachShadow,
    /// `Node.prototype.getRootNode` (DOM §4.4).
    GetRootNode,
    /// `HTMLSlotElement.prototype.assign` (DOM §4.2.2.2).
    SlotAssign,
    /// `HTMLSlotElement.prototype.assignedNodes` (DOM §4.2.2.2).
    SlotAssignedNodes,
    /// `HTMLSlotElement.prototype.assignedElements` (DOM §4.2.2.2).
    SlotAssignedElements,
    CreateElement,
    SetAttribute,
    GetAttribute,
    GetAttributeNode,
    GetAttributeNodeNs,
    GetAttributeNames,
    HasAttribute,
    RemoveAttribute,
    AppendChild,
    RemoveChild,
    InsertBefore,
    RemoveNode,
    Contains,
    Matches,
    Closest,
    Click,
    /// `HTMLElement.prototype.focus` and `blur` (HTML §6.6.4).
    Focus,
    Blur,
    AddEventListener,
    RemoveEventListener,
    DispatchEvent,
    EventPreventDefault,
    /// The `cancelBubble`, `returnValue` and `defaultPrevented` accessors, and
    /// `initEvent` (DOM §2.2). One native per member, since each getter or
    /// setter has its own behaviour.
    EventGetCancelBubble,
    EventSetCancelBubble,
    EventGetReturnValue,
    EventSetReturnValue,
    EventGetDefaultPrevented,
    EventGetIsTrusted,
    EventInitEvent,
    EventStopPropagation,
    EventStopImmediatePropagation,
    EventComposedPath,
    ClassListAdd,
    ClassListRemove,
    ClassListToggle,
    ClassListContains,
    ClassListItem,
    ClassListToString,
    ClassListReplace,
    /// `NodeList.prototype` and `HTMLCollection.prototype` members (`WebIDL` §3.9).
    CollectionItem,
    CollectionNamedItem,
    AllCollectionLength,
    AllCollectionItem,
    AllCollectionNamedItem,
    DocumentAll,
    CollectionLength,
    /// The `form` accessors of form-associated elements and the form collections
    /// (HTML §3.1.5, §4.10.2, §4.10.3, §4.10.4): `HTMLFormElement.prototype.elements`
    /// and `length`, `HTMLFieldSetElement.prototype.elements`, the `form` getter
    /// of each listed element, and `Document.prototype.forms`.
    FormElements,
    FormLength,
    FieldsetElements,
    ControlForm,
    DocumentForms,
    /// `RadioNodeList.prototype.value` (HTML §4.10.3, common DOM interfaces).
    RadioNodeListValue,
    RadioNodeListSetValue,
    InputCheckedGet,
    InputCheckedSet,
    InputDefaultCheckedGet,
    InputDefaultCheckedSet,
    InputIndeterminateGet,
    InputIndeterminateSet,
    MarkMouseEvent,
    /// `CharacterData` methods (DOM §4.10).
    CharacterDataSubstringData,
    CharacterDataAppendData,
    CharacterDataInsertData,
    CharacterDataDeleteData,
    CharacterDataReplaceData,
    /// `Text.prototype.splitText` (DOM §4.11.1).
    TextSplitText,
    /// `Node.prototype.normalize` (DOM §4.4).
    NodeNormalize,
    /// The `AbstractRange`, `Range` and `StaticRange` operations (DOM §5).
    Range(RangeOp),
    /// The `Selection` operations and the two `getSelection` entry points.
    Selection(SelectionOp),
    /// `DOMImplementation` methods (DOM §4.5).
    ImplementationCreateDocumentType,
    ImplementationCreateDocument,
    ImplementationCreateHtmlDocument,
    ImplementationHasFeature,
    /// `DOMParser.prototype.parseFromString` (HTML dynamic markup insertion).
    ParseFromString,
    /// The `implementation` getter of a document (DOM §4.5).
    DocumentImplementation,
    /// `HTMLDialogElement` (HTML §4.11.2): the open/close operations and the
    /// `returnValue` IDL attribute.
    DialogShow,
    DialogShowModal,
    DialogClose,
    DialogRequestClose,
    DialogReturnValueGet,
    DialogReturnValueSet,
    /// `document.write`, `writeln`, `open` and `close` (HTML §8.4) and the
    /// `currentScript` getter (HTML §4.12.4.1).
    DocumentWrite,
    DocumentWriteln,
    DocumentOpen,
    DocumentClose,
    DocumentCurrentScript,
    /// `Document.prototype.adoptNode` (DOM).
    AdoptNode,
    /// The namespace-aware attribute and element methods (DOM §4.9.1, §4.9.2).
    CreateElementNs,
    SetAttributeNs,
    GetAttributeNs,
    HasAttributeNs,
    RemoveAttributeNs,
    GetElementsByTagNameNs,
    /// `Document.createCDATASection`, `createProcessingInstruction`, `importNode`
    /// (DOM §4.5) and `Node.isSameNode` (DOM §4.4).
    CreateCdataSection,
    CreateProcessingInstruction,
    ImportNode,
    IsSameNode,
    /// `DocumentFragment` gets the non-element parent query (DOM §4.2.6).
    NonElementGetElementById,
    LocationToString,
    WindowParentGetter,
    WindowParentSetter,
    WindowSelfGetter,
    WindowSelfSetter,
    WindowEventGetter,
    WindowEventSetter,
    WindowLocationGetter,
    WindowLocationSetter,
    DocumentLocationGetter,
    DocumentLocationSetter,
    LocationHrefGetter,
    LocationHrefSetter,
    LocationAssign,
    LocationReplace,
    LocationReload,
    RegExpExec,
    RegExpTest,
    RegExpToString,
    /// `RegExp.prototype.compile` (Annex B.2.4.1).
    RegExpCompile,
    RegExpAccessor(RegExpAccessor),
    RegExpStatic(RegExpStaticProperty),
    /// `navigator.javaEnabled()`, which reports no Java plugin.
    NavigatorJavaEnabled,
    /// The `Storage` interface object. `WebIDL` interface objects are not
    /// constructible, so calling or constructing it throws.
    StorageConstructor,
    RegExpStaticSetter(RegExpStaticProperty),
    /// `RegExp.prototype[@@match]`, `[@@matchAll]`, `[@@replace]`, `[@@search]`
    /// and `[@@split]` (ECMA-262 22.2.6.8-12).
    RegExpSymbolMatch,
    RegExpSymbolMatchAll,
    RegExpSymbolReplace,
    RegExpSymbolSearch,
    RegExpSymbolSplit,
    /// `%RegExpStringIteratorPrototype%.next` (ECMA-262 22.2.9.2.1).
    RegExpStringIteratorNext,
    /// `RegExp.escape` (the RegExp.escape proposal).
    RegExpEscape,
    /// The `get [Symbol.species]` getter on the `RegExp` constructor.
    RegExpSpecies,
    StrCharAt,
    StrCharCodeAt,
    /// ECMA-262 22.1.3.12. The sibling of `charCodeAt` that answers the scalar
    /// value of the code point *starting* at a position, so a surrogate pair
    /// reports the astral scalar rather than a half.
    StrCodePointAt,
    /// ECMA-262 22.1.3.3, the shared `at` used by every indexed collection.
    StrAt,
    StrPadStart,
    StrPadEnd,
    StrTrimStart,
    StrTrimEnd,
    StrRepeat,
    StrLocaleCompare,
    StrNormalize,
    StrReplaceAll,
    /// ECMA-262 22.1.3.10 `String.prototype.isWellFormed` (ES2024).
    StrIsWellFormed,
    /// ECMA-262 22.1.3.32 `String.prototype.toWellFormed` (ES2024).
    StrToWellFormed,
    /// Annex B.2.2 `CreateHTML`, for the method at `index` in [`HTML_METHODS`].
    StrHtml(usize),
    StringFromCharCode,
    StringFromCodePoint,
    StringRaw,
    StrIndexOf,
    StrLastIndexOf,
    StrIncludes,
    StrStartsWith,
    StrEndsWith,
    StrSlice,
    StrSubstring,
    StrToLowerCase,
    StrToUpperCase,
    StrToLocaleLowerCase,
    StrToLocaleUpperCase,
    StrTrim,
    StrSplit,
    StrReplace,
    StrMatch,
    StrMatchAll,
    StrSearch,
    StrConcat,
    StrToString,
    StrForEach,
    StrPush,
    StrIterator,
    ConsoleDebug,
    ConsoleError,
    ConsoleInfo,
    ConsoleLog,
    ConsoleWarn,
    SetTimeout,
    SetInterval,
    ClearTimeout,
    ClearInterval,
    RequestAnimationFrame,
    CancelAnimationFrame,
    GetBoundingClientRect,
    OffsetParentGet,
    OffsetLeftGet,
    OffsetTopGet,
    GetClientRects,
    IntersectionObserve,
    IntersectionUnobserve,
    IntersectionDisconnect,
    IntersectionTakeRecords,
    ResizeObserve,
    ResizeUnobserve,
    ResizeDisconnect,
    ResizeTakeRecords,
    StyleGetProperty,
    StyleGetPropertyPriority,
    StyleSetProperty,
    StyleRemoveProperty,
    StyleItem,
    /// `CSSStyleSheet.prototype.insertRule` / `deleteRule` and
    /// `CSSRuleList.prototype.item` (CSSOM §6.4, §6.7).
    StyleSheetInsertRule,
    StyleSheetDeleteRule,
    StyleSheetReplaceSync,
    StyleSheetReplace,
    CssRuleListItem,
    StyleSheetListItem,
    QueueMicrotask,
    /// `Window.prototype.postMessage`, bound to the window it is installed on.
    WindowPostMessage,
    /// `window.open`: a same-tab target navigates the embedding's one document.
    WindowOpen,
    /// `HTMLFormElement.prototype.submit` / `requestSubmit` (HTML §4.10.21.2,
    /// §4.10.21.3): the embedding resolves and sends the submission.
    FormSubmit,
    FormRequestSubmit,
    /// Dedicated Web Worker operations. The object-side methods act on a
    /// `Worker` instance; the scope-side globals run in the worker's realm.
    WorkerPostMessage,
    WorkerTerminate,
    WorkerScopePostMessage,
    WorkerScopeImportScripts,
    WorkerScopeClose,
    PromiseResolve,
    PromiseReject,
    PromiseThen,
    PromiseFinally,
    PromiseFinallyPass,
    PromiseFinallyReject,
    PromiseCatch,
    PromiseSpecies,
    PromiseWithResolvers,
    PromiseTry,
    PromiseValueThunk,
    PromiseThrower,
    PromiseResolveThenableJob,
    PromiseCapabilityExecutor,
    ArrayIsArray,
    ArrayFrom,
    ArrayPush,
    ArrayPop,
    ArrayJoin,
    ArrayIndexOf,
    ArraySlice,
    /// `Array.prototype.values` / `keys` / `entries`.
    ArrayValues,
    ArrayKeys,
    ArrayEntries,
    ArraySplice,
    ArrayReverse,
    ArraySort,
    ArrayConcat,
    ArrayShift,
    ArrayUnshift,
    ArrayForEach,
    ArrayMap,
    ArrayFilter,
    ArraySome,
    ArrayFind,
    ArrayFindIndex,
    ArrayFindLast,
    ArrayFindLastIndex,
    ArrayAt,
    ArrayFlat,
    ArrayReduceRight,
    ArrayEvery,
    ArrayIncludes,
    ArrayReduce,
    ArrayLastIndexOf,
    ArrayFlatMap,
    ArrayToLocaleString,
    ArrayOf,
    ArraySpecies,
    ArrayToSorted,
    ArrayToReversed,
    ArrayToSpliced,
    ArrayWith,
    ArrayFill,
    ArrayCopyWithin,
    ArrayFromAsync,
    FunctionPrototype,
    FunctionToString,
    /// `%ThrowTypeError%` (ECMA-262 10.2.4.1): the accessor that `caller` and
    /// `arguments` on `Function.prototype` use.
    ThrowTypeError,
    FunctionCall,
    FunctionBind,
    FunctionApply,
    FunctionHasInstance,
    DateSetTime,
    DateSetDate,
    DateSetFullYear,
    DateSetHours,
    DateSetMilliseconds,
    DateSetMinutes,
    DateSetMonth,
    DateSetSeconds,
    DateSetUTCDate,
    DateSetUTCFullYear,
    DateSetUTCHours,
    DateSetUTCMilliseconds,
    DateSetUTCMinutes,
    DateSetUTCMonth,
    DateSetUTCSeconds,
    DateSetYear,
    DateGetYear,
    DateToTimeString,
    DateToLocaleString,
    DateToLocaleDateString,
    DateToLocaleTimeString,
    DateSymbolToPrimitive,
    DateGetFullYear,
    DateGetMonth,
    DateGetDate,
    DateGetDay,
    DateGetHours,
    DateGetMinutes,
    DateGetSeconds,
    DateGetMilliseconds,
    DateGetTimezoneOffset,
    DateGetUTCFullYear,
    DateGetUTCMonth,
    DateGetUTCDate,
    DateGetUTCDay,
    DateGetUTCHours,
    DateGetUTCMinutes,
    DateGetUTCSeconds,
    DateGetUTCMilliseconds,
    DateToGMTString,
    DateToDateString,
    DateToISOString,
    DateToTemporalInstant,
    DateToJSON,
    DateParse,
    DateUTC,
    StringSubstr,
    MathAbs,
    MathCeil,
    MathFloor,
    MathMax,
    MathMin,
    MathPow,
    MathSumPrecise,
    MathRandom,
    MathRound,
    MathSqrt,
    ObjectAssign,
    ObjectKeys,
    ObjectValues,
    ObjectEntries,
    ObjectSameValue,
    ObjectFromEntries,
    ObjectGroupBy,
    ObjectCreate,
    ObjectDefineProperty,
    ObjectDefineProperties,
    ObjectGetOwnPropertyDescriptor,
    ObjectGetOwnPropertyDescriptors,
    ObjectGetOwnPropertyNames,
    ObjectGetOwnPropertySymbols,
    ObjectGetPrototypeOf,
    ObjectSetPrototypeOf,
    ObjectHasOwn,
    ObjectPrototypeHasOwnProperty,
    ObjectPrototypeIsPrototypeOf,
    ObjectPrototypePropertyIsEnumerable,
    ObjectPrototypeToString,
    ObjectPrototypeToLocaleString,
    ObjectDefineGetter,
    SymbolDescription,
    SymbolFor,
    SymbolKeyFor,
    ObjectPreventExtensions,
    ObjectProtoGetter,
    ObjectProtoSetter,
    StorageGetItem,
    StorageSetItem,
    StorageRemoveItem,
    StorageClear,
    StorageKey,
    ObjectSeal,
    ObjectFreeze,
    ObjectIsExtensible,
    ObjectIsSealed,
    ObjectIsFrozen,
    ObjectDefineSetter,
    ObjectLookupGetter,
    ObjectLookupSetter,
    ObjectPrototypeValueOf,
    DateNow,
    DateGetValue,
    DateValueOf,
    DateToString,
    ErrorIsError,
    ErrorCaptureStackTrace,
    ErrorPrototypeToString,
    /// The `get`/`set` pair of the `Error.prototype.stack` accessor
    /// (error-stack-accessor proposal).
    ErrorStackGetter,
    ErrorStackSetter,
    /// The `name`, `message` and `code` accessors of `DOMException.prototype`.
    /// One native per member because `WebIDL` attributes are separate accessors,
    /// and the three read different internal slots.
    DomExceptionNameGetter,
    DomExceptionMessageGetter,
    DomExceptionCodeGetter,
    /// `window.matchMedia(query)`, the `MediaQueryList` `media`/`matches`
    /// accessors, `addEventListener` / `removeEventListener` and the deprecated
    /// `addListener` / `removeListener`. One native per member because the
    /// attributes are separate accessors and the last two are legacy aliases
    /// with their own arities and their own "return the listener" contract.
    WindowMatchMedia,
    MediaQueryListMediaGetter,
    MediaQueryListMatchesGetter,
    MediaQueryListAddEventListener,
    MediaQueryListRemoveEventListener,
    MediaQueryListAddListener,
    MediaQueryListRemoveListener,
    JsonIsRawJson,
    JsonParse,
    JsonRawJson,
    JsonStringify,
    PerformanceNow,
    PerformanceMark,
    PerformanceMeasure,
    PerformanceClearMarks,
    PerformanceClearMeasures,
    PerformanceGetEntries,
    PerformanceGetEntriesByType,
    PerformanceGetEntriesByName,
    /// The collection methods carry the brand their receiver must have (ECMA-262
    /// 24.1.3, 24.2.3, 24.3.3, 24.4.3): a `Map` method refuses a `WeakMap`.
    WeakRefDeref,
    FinalizationRegister,
    FinalizationUnregister,
    CollectionGet(CollectionKind),
    CollectionSet(CollectionKind),
    CollectionAdd(CollectionKind),
    CollectionHas(CollectionKind),
    CollectionDelete(CollectionKind),
    CollectionClear(CollectionKind),
    CollectionForEach(CollectionKind),
    CollectionKeys(CollectionKind),
    CollectionValues(CollectionKind),
    CollectionEntries(CollectionKind),
    /// `Map.prototype.getOrInsert` and `WeakMap.prototype.getOrInsert`.
    CollectionGetOrInsert(CollectionKind),
    /// `Map.prototype.getOrInsertComputed` and `WeakMap.prototype.getOrInsertComputed`.
    CollectionGetOrInsertComputed(CollectionKind),
    /// `get Map.prototype.size` and `get Set.prototype.size`.
    CollectionSize(CollectionKind),
    /// `get Map[@@species]` and `get Set[@@species]`: `this`.
    CollectionSpecies,
    /// `Map.groupBy(items, callback)` (ECMA-262 24.1.2.1).
    MapGroupBy,
    CollectionUnion,
    CollectionIntersection,
    CollectionDifference,
    CollectionSymmetricDifference,
    CollectionIsSubsetOf,
    CollectionIsSupersetOf,
    CollectionIsDisjointFrom,
    /// A branded concrete iterator prototype method, never on Iterator.prototype.
    IteratorHostNext(SourceIteratorKind),
    ArrayIteratorNext,
    TypedArraySet,
    TypedArraySubarray,
    TypedArraySlice,
    TypedArrayFill,
    TypedArrayIndexOf,
    TypedArrayJoin,
    TypedArrayToLocaleString,
    TypedArrayFrom,
    /// `Uint8Array.fromBase64` and `Uint8Array.fromHex` (the arraybuffer-base64
    /// proposal), which ignore their receiver and always build a `Uint8Array`.
    TypedArrayFromBase64,
    TypedArrayFromHex,
    /// `Uint8Array.prototype.setFromBase64`, `setFromHex`, `toBase64` and
    /// `toHex`, which exist only on `Uint8Array.prototype`.
    TypedArraySetFromBase64,
    TypedArraySetFromHex,
    TypedArrayToBase64,
    TypedArrayToHex,
    TypedArrayIncludes,
    TypedArrayForEach,
    TypedArrayMap,
    TypedArrayFilter,
    /// `%TypedArray%.prototype.values`, which the specification also installs
    /// as `%TypedArray%.prototype[@@iterator]`.
    TypedArrayValues,
    /// `%TypedArray%` itself, the abstract constructor that throws when it is
    /// called or constructed.
    TypedArrayIntrinsic,
    TypedArrayOf,
    TypedArrayKeys,
    TypedArrayEntries,
    TypedArrayAt,
    TypedArrayCopyWithin,
    TypedArrayEvery,
    TypedArraySome,
    TypedArrayFind,
    TypedArrayFindIndex,
    TypedArrayFindLast,
    TypedArrayFindLastIndex,
    TypedArrayLastIndexOf,
    TypedArrayReduce,
    TypedArrayReduceRight,
    TypedArrayReverse,
    TypedArraySort,
    TypedArrayToReversed,
    TypedArrayToSorted,
    TypedArrayWith,
    /// The `length`, `byteLength`, `byteOffset` and `@@toStringTag` accessors of
    /// `%TypedArray%.prototype`.
    TypedArrayLengthGetter,
    TypedArrayByteLengthGetter,
    TypedArrayByteOffsetGetter,
    TypedArrayToStringTagGetter,
    PromiseAll,
    PromiseAllSettled,
    PromiseAllKeyed,
    PromiseAllSettledKeyed,
    PromiseAny,
    PromiseRace,
    /// One element's settlement function of a combinator. Bound with the store,
    /// the element's index, its pair and its role.
    PromiseCombinatorElement,
    /// A method of `DisposableStack` (`DisposeStackKind::Sync`) or
    /// `AsyncDisposableStack` (`DisposeStackKind::Async`).
    DisposeStack(DisposeStackOp, DisposeStackKind),
    MutationObserve,
    MutationDisconnect,
    MutationTakeRecords,
    ArrayPrototypeToString,
    /// Iterator helpers (`%IteratorPrototype%` methods).
    IteratorConstructor,
    IteratorFrom,
    IteratorPrototypeIterator,
    IteratorConstructorGet,
    IteratorConstructorSet,
    IteratorTagGet,
    IteratorTagSet,
    /// `%IteratorPrototype%[@@dispose]` (explicit resource management): calls the
    /// iterator's `return` method, if it has one.
    IteratorPrototypeDispose,
    /// `%AsyncIteratorPrototype%[@@asyncDispose]` returns an intrinsic promise.
    AsyncIteratorPrototypeDispose,
    GeneratorNext,
    GeneratorReturn,
    GeneratorThrow,
    AsyncGeneratorNext,
    AsyncGeneratorReturn,
    AsyncGeneratorThrow,
    AsyncFromSyncNext,
    AsyncFromSyncReturn,
    AsyncFromSyncThrow,
    IteratorHelperNext,
    IteratorHelperReturn,
    IteratorMap,
    IteratorFilter,
    IteratorTake,
    IteratorDrop,
    IteratorFlatMap,
    IteratorReduce,
    IteratorToArray,
    IteratorForEach,
    IteratorSome,
    IteratorEvery,
    IteratorFind,
    IteratorConcat,
    IteratorChunks,
    IteratorWindows,
    IteratorIncludes,
    IteratorJoin,
    IteratorWrapNext,
    IteratorWrapReturn,
    IteratorZip,
    IteratorZipKeyed,
    GlobalFetch,
    ReflectGet,
    ReflectSet,
    ReflectHas,
    ReflectDeleteProperty,
    ReflectOwnKeys,
    ReflectGetOwnPropertyDescriptor,
    ReflectDefineProperty,
    ReflectConstruct,
    ReflectApply,
    ReflectGetPrototypeOf,
    ReflectSetPrototypeOf,
    ReflectIsExtensible,
    ReflectPreventExtensions,
    ProxyRevocable,
    ProxyRevoke,
    ShadowRealmEvaluate,
    ShadowRealmImportValue,
    ResponseText,
    ResponseJson,
    /// `Response.prototype.arrayBuffer`: the exact transferred bytes.
    ResponseArrayBuffer,
    /// `Response.prototype.clone`: an independent copy of status, headers and body.
    ResponseClone,
    ResponseHeadersGet,
    BlobText,
    BlobArrayBuffer,
    BlobSlice,
    UrlCreateObjectUrl,
    UrlRevokeObjectUrl,
    XhrOpen,
    XhrSetRequestHeader,
    XhrSend,
    XhrGetResponseHeader,
    XhrGetAllResponseHeaders,
    AbortControllerAbort,
    AbortSignalAborted,
    AbortSignalReason,
    AbortControllerSignal,
    FormDataAppend,
    FormDataGet,
    FormDataSet,
    FormDataHas,
    FormDataDelete,
    FormDataEntries,
    TextEncoderEncode,
    TextEncoderEncodeInto,
    TextDecoderDecode,
    DataViewGetInt8,
    DataViewGetUint8,
    DataViewGetInt16,
    DataViewGetUint16,
    DataViewGetInt32,
    DataViewGetUint32,
    DataViewGetFloat32,
    DataViewGetFloat64,
    DataViewGetBigInt64,
    DataViewGetBigUint64,
    DataViewSetInt8,
    DataViewSetUint8,
    DataViewSetInt16,
    DataViewSetUint16,
    DataViewSetInt32,
    DataViewSetUint32,
    DataViewSetFloat32,
    DataViewSetFloat64,
    DataViewSetBigInt64,
    DataViewSetBigUint64,
    DataViewGetFloat16,
    DataViewSetFloat16,
    /// `DataView.prototype.buffer`, `byteLength` and `byteOffset`: accessors on
    /// the prototype, not own data properties of each view.
    DataViewBufferGetter,
    DataViewByteLengthGetter,
    DataViewByteOffsetGetter,
    ArrayBufferSlice,
    /// `ArrayBuffer.prototype.byteLength`, an accessor on the prototype.
    ArrayBufferByteLengthGetter,
    /// `ArrayBuffer.isView(arg)` (ECMA-262 25.1.5.1).
    ArrayBufferIsView,
    /// `get ArrayBuffer[@@species]` and `get %TypedArray%[@@species]`: `this`.
    ArrayBufferSpecies,
    TypedArraySpecies,
    /// The resizable-buffer surface of `ArrayBuffer.prototype` (ECMA-262 25.1.6):
    /// the `resizable`, `maxByteLength`, `detached` and `immutable` accessors,
    /// `resize`, the two transfer methods, and the two immutable-copy methods.
    ArrayBufferResizableGetter,
    ArrayBufferMaxByteLengthGetter,
    ArrayBufferDetachedGetter,
    ArrayBufferImmutableGetter,
    ArrayBufferResize,
    ArrayBufferTransfer,
    ArrayBufferTransferToFixedLength,
    ArrayBufferTransferToImmutable,
    ArrayBufferSliceToImmutable,
    /// The `SharedArrayBuffer.prototype` members (ECMA-262 25.2.5): the
    /// `byteLength`, `growable` and `maxByteLength` accessors, `grow` and `slice`.
    SharedArrayBufferByteLengthGetter,
    SharedArrayBufferGrowableGetter,
    SharedArrayBufferMaxByteLengthGetter,
    SharedArrayBufferGrow,
    SharedArrayBufferSlice,
    GlobalStructuredClone,
    MediaSource(crate::runtime::builtins::media_source::MseOp),
    VideoPlay,
    VideoPause,
    VideoLoad,
    VideoCanPlayType,
    /// A method of the canvas 2D surface (`builtins/canvas.rs`).
    Canvas(crate::runtime::builtins::canvas::CanvasMethod),
    /// The getter of a canvas accessor.
    CanvasGetter(crate::runtime::builtins::canvas::CanvasProperty),
    /// The setter of a canvas accessor.
    CanvasSetter(crate::runtime::builtins::canvas::CanvasProperty),
    /// `%TypedArray%.prototype.buffer`: the `ArrayBuffer` the view is over.
    TypedArrayBufferGetter,
    /// A function an embedder defined with `JsRuntime::define_host_function`: the
    /// index of its entry in the runtime's host-function table.
    Host(usize),
}

/// One integer or float element type of the ECMAScript typed-array family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TypedArrayKind {
    Int8,
    Uint8,
    Uint8Clamped,
    Int16,
    Uint16,
    Int32,
    Uint32,
    Float16,
    Float32,
    Float64,
    /// `BigInt64Array` (ECMA-262 23.2.7): eight bytes read as a signed `BigInt`.
    BigInt64,
    /// `BigUint64Array`: eight bytes read as an unsigned `BigInt`.
    BigUint64,
}

impl TypedArrayKind {
    pub(crate) const ALL: [Self; 12] = [
        Self::Int8,
        Self::Uint8,
        Self::Uint8Clamped,
        Self::Int16,
        Self::Uint16,
        Self::Int32,
        Self::Uint32,
        Self::Float16,
        Self::Float32,
        Self::Float64,
        Self::BigInt64,
        Self::BigUint64,
    ];

    /// Whether elements hold a `BigInt` rather than a Number.
    pub(crate) const fn is_bigint(self) -> bool {
        matches!(self, Self::BigInt64 | Self::BigUint64)
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Int8 => "Int8Array",
            Self::Uint8 => "Uint8Array",
            Self::Uint8Clamped => "Uint8ClampedArray",
            Self::Int16 => "Int16Array",
            Self::Uint16 => "Uint16Array",
            Self::Int32 => "Int32Array",
            Self::Uint32 => "Uint32Array",
            Self::Float16 => "Float16Array",
            Self::Float32 => "Float32Array",
            Self::Float64 => "Float64Array",
            Self::BigInt64 => "BigInt64Array",
            Self::BigUint64 => "BigUint64Array",
        }
    }

    pub(crate) const fn element_size(self) -> usize {
        match self {
            Self::Int8 | Self::Uint8 | Self::Uint8Clamped => 1,
            Self::Int16 | Self::Uint16 | Self::Float16 => 2,
            Self::Int32 | Self::Uint32 | Self::Float32 => 4,
            Self::Float64 | Self::BigInt64 | Self::BigUint64 => 8,
        }
    }

    /// Decode one `BigInt` element from its little-endian bytes (ECMA-262
    /// 10.4.5.12 `RawBytesToNumeric` for the `BigInt` element types).
    pub(crate) fn load_bigint(self, bytes: &[u8]) -> JsBigInt {
        let mut raw = [0_u8; 8];
        raw.copy_from_slice(&bytes[..8]);
        match self {
            Self::BigInt64 => JsBigInt::from_i64(i64::from_le_bytes(raw)),
            _ => JsBigInt::from_u64(u64::from_le_bytes(raw)),
        }
    }

    /// Store a `BigInt` element as its value modulo 2^64 (ECMA-262 7.1.15
    /// `ToBigInt64` and 7.1.16 `ToBigUint64`), little-endian.
    pub(crate) fn store_bigint(value: &JsBigInt, bytes: &mut [u8]) {
        let modulo = value
            .as_uint_n(64)
            .and_then(|wrapped| wrapped.magnitude_u64())
            .unwrap_or(0);
        bytes.copy_from_slice(&modulo.to_le_bytes());
    }

    /// Convert a JavaScript Number into one element of this array kind,
    /// applying the integer-indexed wrapping (`Int8` through `Uint32`),
    /// clamping (`Uint8Clamped`), or float rounding (`Float16` and `Float32`) rules of
    /// the ECMA-262 `IntegerIndexedElementSet` operation.
    fn encode(self, value: f64) -> f64 {
        match self {
            // BigInt elements convert through `ToBigInt`, never a Number.
            Self::Float16 | Self::Float64 | Self::BigInt64 | Self::BigUint64 => value,
            Self::Float32 => {
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "Float32Array elements round to IEEE binary32"
                )]
                {
                    f64::from(value as f32)
                }
            }
            Self::Uint8Clamped => Self::clamp_u8(value),
            Self::Uint8 => Self::wrap_integer(value, 8, false),
            Self::Int8 => Self::wrap_integer(value, 8, true),
            Self::Uint16 => Self::wrap_integer(value, 16, false),
            Self::Int16 => Self::wrap_integer(value, 16, true),
            Self::Uint32 => Self::wrap_integer(value, 32, false),
            Self::Int32 => Self::wrap_integer(value, 32, true),
        }
    }

    /// Decode one element from the little-endian bytes of this kind (ECMA-262
    /// 10.4.5.12 `RawBytesToNumeric`). `bytes` holds at least `element_size` bytes.
    #[allow(
        clippy::cast_precision_loss,
        reason = "BigInt elements have an approximate Number value for generic numeric code only"
    )]
    pub(crate) fn load(self, bytes: &[u8]) -> f64 {
        match self {
            Self::Int8 => f64::from(i8::from_le_bytes(le_bytes(bytes))),
            Self::Uint8 | Self::Uint8Clamped => f64::from(u8::from_le_bytes(le_bytes(bytes))),
            Self::Int16 => f64::from(i16::from_le_bytes(le_bytes(bytes))),
            Self::Uint16 => f64::from(u16::from_le_bytes(le_bytes(bytes))),
            Self::Int32 => f64::from(i32::from_le_bytes(le_bytes(bytes))),
            Self::Uint32 => f64::from(u32::from_le_bytes(le_bytes(bytes))),
            Self::Float16 => crate::float16::f16_value(u16::from_le_bytes(le_bytes(bytes))),
            Self::Float32 => f64::from(f32::from_le_bytes(le_bytes(bytes))),
            Self::Float64 => f64::from_le_bytes(le_bytes(bytes)),
            // A BigInt element has no Number value; this approximation serves
            // only generic numeric code, which reads BigInt kinds through
            // `element_value` instead.
            Self::BigInt64 => i64::from_le_bytes(le_bytes(bytes)) as f64,
            Self::BigUint64 => u64::from_le_bytes(le_bytes(bytes)) as f64,
        }
    }

    /// Encode a JavaScript Number as one element of this kind, as little-endian
    /// bytes (ECMA-262 10.4.5.11 `NumericToRawBytes`). `bytes` is exactly
    /// `element_size` long.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the converted value is already within this kind's range"
    )]
    pub(crate) fn store(self, value: f64, bytes: &mut [u8]) {
        let value = self.encode(value);
        match self {
            Self::Int8 | Self::Uint8 | Self::Uint8Clamped => {
                bytes.copy_from_slice(&(value as i64 as u8).to_le_bytes());
            }
            Self::Int16 | Self::Uint16 => {
                bytes.copy_from_slice(&(value as i64 as u16).to_le_bytes());
            }
            Self::Int32 | Self::Uint32 => {
                bytes.copy_from_slice(&(value as i64 as u32).to_le_bytes());
            }
            Self::Float16 => bytes.copy_from_slice(&crate::float16::f16_bits(value).to_le_bytes()),
            Self::Float32 => bytes.copy_from_slice(&(value as f32).to_le_bytes()),
            Self::Float64 => bytes.copy_from_slice(&value.to_le_bytes()),
            // Numeric stores into a BigInt kind are approximations; BigInt
            // elements are written through `set_bigint_element`.
            Self::BigInt64 | Self::BigUint64 => {
                bytes.copy_from_slice(&(value as i64).to_le_bytes());
            }
        }
    }

    fn wrap_integer(value: f64, bits: u32, signed: bool) -> f64 {
        if !value.is_finite() {
            return 0.0;
        }
        #[allow(
            clippy::cast_possible_truncation,
            reason = "integer-indexed stores truncate toward zero first"
        )]
        let truncated = value.trunc();
        #[allow(
            clippy::cast_precision_loss,
            reason = "element-type ranges stay far below any precision boundary"
        )]
        let modulus = (1_u64 << bits) as f64;
        let wrapped = truncated.rem_euclid(modulus);
        if signed && wrapped >= modulus / 2.0 {
            wrapped - modulus
        } else {
            wrapped
        }
    }

    fn clamp_u8(value: f64) -> f64 {
        if value.is_nan() {
            return 0.0;
        }
        if value <= 0.0 {
            return 0.0;
        }
        if value >= 255.0 {
            return 255.0;
        }
        let floor = value.floor();
        let fraction = value - floor;
        let half_is_even = (floor / 2.0).fract() == 0.0;
        match fraction.partial_cmp(&0.5) {
            Some(std::cmp::Ordering::Less) => floor,
            Some(std::cmp::Ordering::Equal) if half_is_even => floor,
            _ => floor + 1.0,
        }
    }
}

/// The shared backing store of one `ArrayBuffer` (ECMA-262 25.1.3). Typed arrays
/// and `DataView`s hold a clone of the `Rc`, so every view of a buffer reads and
/// writes the same bytes, and a detach is seen through all of them.
#[derive(Clone, Debug, Default)]
pub(crate) struct TypedBuffer(pub std::rc::Rc<std::cell::RefCell<BufferStore>>);

#[derive(Debug, Default)]
pub(crate) struct BufferStore {
    /// The bytes. Multi-byte elements are little-endian (ECMA-262 10.4.5.12).
    bytes: Vec<u8>,
    /// Set by `DetachArrayBuffer` (ECMA-262 25.1.3.5). A detached buffer has no
    /// bytes, and access through any view throws a `TypeError`.
    detached: bool,
    /// The `ArrayBuffer` object this store belongs to, once one exists. A view's
    /// `buffer` getter returns it, so the collector keeps it alive.
    object: Option<ObjectId>,
    /// `[[ArrayBufferMaxByteLength]]` (ECMA-262 25.1.3.1). `Some` makes the
    /// buffer resizable (or, shared, growable); `None` is a fixed-length buffer.
    max_byte_length: Option<usize>,
    /// `[[ArrayBufferIsImmutable]]` (immutable-arraybuffer proposal). An
    /// immutable buffer is always fixed-length: it cannot be resized, detached,
    /// transferred, or written through any view.
    immutable: bool,
    /// Whether this is a `SharedArrayBuffer` (ECMA-262 25.2). It never detaches,
    /// and its `ArrayBuffer` and `SharedArrayBuffer` brands are kept apart.
    shared: Option<crate::SharedBufferHandle>,
}

impl PartialEq for TypedBuffer {
    fn eq(&self, other: &Self) -> bool {
        std::rc::Rc::ptr_eq(&self.0, &other.0)
            || match (self.shared_handle(), other.shared_handle()) {
                (Some(a), Some(b)) => a.same_block(&b),
                _ => false,
            }
    }
}

/// The first `N` bytes of `bytes` as an array, for decoding one element.
fn le_bytes<const N: usize>(bytes: &[u8]) -> [u8; N] {
    let mut array = [0_u8; N];
    array.copy_from_slice(&bytes[..N]);
    array
}

impl TypedBuffer {
    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self(std::rc::Rc::new(std::cell::RefCell::new(BufferStore {
            bytes,
            ..BufferStore::default()
        })))
    }

    /// A resizable buffer of `bytes` whose `[[ArrayBufferMaxByteLength]]` is
    /// `max_byte_length`.
    pub(crate) fn new_resizable(bytes: Vec<u8>, max_byte_length: usize) -> Self {
        Self(std::rc::Rc::new(std::cell::RefCell::new(BufferStore {
            bytes,
            max_byte_length: Some(max_byte_length),
            ..BufferStore::default()
        })))
    }

    /// A zero-initialized `SharedArrayBuffer`, growable up to `max_byte_length`
    /// when that is given.
    pub(crate) fn new_shared(length: usize, max_byte_length: Option<usize>) -> Self {
        Self::from_shared_handle(crate::SharedBufferHandle::zeroed(length, max_byte_length))
    }

    pub(crate) fn from_shared_handle(shared: crate::SharedBufferHandle) -> Self {
        Self(std::rc::Rc::new(std::cell::RefCell::new(BufferStore {
            max_byte_length: shared.max_byte_length(),
            shared: Some(shared),
            ..BufferStore::default()
        })))
    }

    pub(crate) fn shared_handle(&self) -> Option<crate::SharedBufferHandle> {
        self.0.borrow().shared.clone()
    }

    pub(crate) fn atomic_load(&self, at: usize, size: usize) -> Result<u64, JsError> {
        let store = self.0.borrow();
        if let Some(shared) = &store.shared {
            return shared
                .load_aligned(at, size)
                .ok_or_else(|| JsError::type_error("byte range is outside the SharedArrayBuffer"));
        }
        if store.detached {
            return Err(JsError::type_error("operation on a detached ArrayBuffer"));
        }
        let bytes = store
            .bytes
            .get(at..at + size)
            .ok_or_else(|| JsError::type_error("byte range is outside the ArrayBuffer"))?;
        let mut bits = [0; 8];
        bits[..size].copy_from_slice(bytes);
        Ok(u64::from_le_bytes(bits))
    }

    pub(crate) fn atomic_update(
        &self,
        at: usize,
        size: usize,
        operation: impl Fn(u64) -> u64,
    ) -> Result<u64, JsError> {
        let mut store = self.0.borrow_mut();
        if let Some(shared) = &store.shared {
            return Ok(shared.update(at, size, operation));
        }
        if store.detached {
            return Err(JsError::type_error("operation on a detached ArrayBuffer"));
        }
        let bytes = store
            .bytes
            .get_mut(at..at + size)
            .ok_or_else(|| JsError::type_error("byte range is outside the ArrayBuffer"))?;
        let mut bits = [0; 8];
        bits[..size].copy_from_slice(bytes);
        let old = u64::from_le_bytes(bits);
        bytes.copy_from_slice(&operation(old).to_le_bytes()[..size]);
        Ok(old)
    }

    pub(crate) fn grow_shared(&self, length: usize) -> bool {
        self.shared_handle()
            .is_some_and(|shared| shared.grow(length))
    }

    /// A fixed-length, immutable `ArrayBuffer` of `bytes` (immutable-arraybuffer
    /// proposal). Its `[[ArrayBufferIsImmutable]]` slot makes every write,
    /// detach, transfer and resize a `TypeError`.
    pub(crate) fn new_immutable(bytes: Vec<u8>) -> Self {
        Self(std::rc::Rc::new(std::cell::RefCell::new(BufferStore {
            bytes,
            immutable: true,
            ..BufferStore::default()
        })))
    }

    pub(crate) fn is_shared(&self) -> bool {
        self.0.borrow().shared.is_some()
    }

    /// Whether this store carries `[[ArrayBufferIsImmutable]]`.
    pub(crate) fn is_immutable(&self) -> bool {
        self.0.borrow().immutable
    }

    /// `TypeError` unless the store can be written. Every write path calls this
    /// before converting its arguments, as the immutable-arraybuffer proposal
    /// orders the check.
    pub(crate) fn ensure_mutable(&self) -> Result<(), JsError> {
        if self.is_immutable() {
            return Err(JsError::type_error("operation on an immutable ArrayBuffer"));
        }
        Ok(())
    }

    pub(crate) fn byte_length(&self) -> usize {
        let store = self.0.borrow();
        store
            .shared
            .as_ref()
            .map_or_else(|| store.bytes.len(), crate::SharedBufferHandle::len)
    }

    /// `[[ArrayBufferMaxByteLength]]`, or `None` for a fixed-length buffer.
    pub(crate) fn max_byte_length(&self) -> Option<usize> {
        self.0.borrow().max_byte_length
    }

    /// Set the byte length, zero-filling any growth. The caller has checked the
    /// new length against the maximum and the engine bound.
    pub(crate) fn resize(&self, new_length: usize) {
        self.0.borrow_mut().bytes.resize(new_length, 0);
    }

    pub(crate) fn is_detached(&self) -> bool {
        self.0.borrow().detached
    }

    /// The element count of a view over this store, in `unit`-byte units: `start`
    /// is the view's offset in those units and `length` its count, or `None` for
    /// a length-tracking view. Returns `None` when the view is out of bounds or
    /// the buffer is detached (ECMA-262 10.4.5.12 `IsTypedArrayOutOfBounds` and
    /// `TypedArrayLength`, and 25.2.4 `IsViewOutOfBounds`).
    pub(crate) fn view_length(
        &self,
        unit: usize,
        start: usize,
        length: Option<usize>,
    ) -> Option<usize> {
        let store = self.0.borrow();
        if store.detached {
            return None;
        }
        let total = store
            .shared
            .as_ref()
            .map_or_else(|| store.bytes.len(), crate::SharedBufferHandle::len);
        let begin = start * unit;
        match length {
            Some(length) => (begin + length * unit <= total).then_some(length),
            None => (begin <= total).then(|| (total - begin) / unit),
        }
    }

    /// The bytes an in-bounds view covers, or a `TypeError` when it is out of
    /// bounds (the `ValidateTypedArray` and `GetViewValue` rule).
    pub(crate) fn view_bytes(
        &self,
        unit: usize,
        start: usize,
        length: Option<usize>,
    ) -> Result<Vec<u8>, JsError> {
        let length = self.view_length(unit, start, length).ok_or_else(|| {
            JsError::type_error("typed array or DataView is out of bounds of its ArrayBuffer")
        })?;
        self.read_bytes(start * unit, length * unit)
    }

    /// `TypeError` unless the buffer is attached: every view access starts here.
    pub(crate) fn ensure_attached(&self) -> Result<(), JsError> {
        if self.is_detached() {
            return Err(JsError::type_error(
                "operation on a typed array or DataView whose ArrayBuffer is detached",
            ));
        }
        Ok(())
    }

    /// `DetachArrayBuffer` (ECMA-262 25.1.3.5): releases the bytes and marks
    /// every view of this store detached.
    pub(crate) fn detach(&self) {
        let mut store = self.0.borrow_mut();
        store.bytes = Vec::new();
        store.detached = true;
    }

    /// The `ArrayBuffer` object this store belongs to, if one exists yet.
    pub(crate) fn object(&self) -> Option<ObjectId> {
        self.0.borrow().object
    }

    /// Record `object` as this store's identity, unless one is recorded already.
    pub(crate) fn identify(&self, object: ObjectId) {
        self.0.borrow_mut().object.get_or_insert(object);
    }

    /// Write `bytes` at byte offset `at`. Bytes past the end of the store are
    /// ignored, as an out-of-range typed-array store is.
    pub(crate) fn write_bytes(&self, at: usize, bytes: &[u8]) {
        let mut store = self.0.borrow_mut();
        if let Some(shared) = &store.shared {
            shared.write(at, bytes);
            return;
        }
        if let Some(target) = store.bytes.get_mut(at..at + bytes.len()) {
            target.copy_from_slice(bytes);
        }
    }

    /// Copy of `length` bytes from byte offset `at`.
    pub(crate) fn read_bytes(&self, at: usize, length: usize) -> Result<Vec<u8>, JsError> {
        let store = self.0.borrow();
        if store.detached {
            return Err(JsError::type_error(
                "operation on a typed array or DataView whose ArrayBuffer is detached",
            ));
        }
        if let Some(shared) = &store.shared {
            return shared
                .read(at, length)
                .ok_or_else(|| JsError::type_error("byte range is outside the ArrayBuffer"));
        }
        store
            .bytes
            .get(at..at + length)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| JsError::type_error("byte range is outside the ArrayBuffer"))
    }

    /// A copy of every byte of the store.
    pub(crate) fn bytes(&self) -> Vec<u8> {
        let store = self.0.borrow();
        if let Some(shared) = &store.shared {
            return shared
                .read(0, shared.len())
                .expect("shared buffer cannot shrink");
        }
        store.bytes.clone()
    }

    /// Element `index` as the JavaScript value it reads as: a Number, or a
    /// `BigInt` for the `BigInt` kinds.
    pub(crate) fn element_value(&self, kind: TypedArrayKind, index: usize) -> Option<JsValue> {
        let size = kind.element_size();
        let owned;
        let store = self.0.borrow();
        let bytes = if let Some(shared) = &store.shared {
            owned = shared.load_aligned(index * size, size)?.to_le_bytes();
            Some(&owned[..size])
        } else {
            store.bytes.get(index * size..(index + 1) * size)
        };
        bytes.map(|bytes| {
            if kind.is_bigint() {
                JsValue::BigInt(kind.load_bigint(bytes))
            } else {
                JsValue::Number(kind.load(bytes))
            }
        })
    }

    /// Element `first` onward, `count` of them, as the values they read as. A
    /// missing element means the buffer was detached, which is a `TypeError`.
    pub(crate) fn elements_value(
        &self,
        kind: TypedArrayKind,
        first: usize,
        count: usize,
    ) -> Result<Vec<JsValue>, JsError> {
        self.ensure_attached()?;
        (first..first + count)
            .map(|index| {
                self.element_value(kind, index)
                    .ok_or_else(|| JsError::type_error("typed array element is out of range"))
            })
            .collect()
    }

    /// Store `value`, already converted to `kind` (a `BigInt` for the `BigInt`
    /// kinds, a Number otherwise), as element `index`.
    pub(crate) fn set_converted_element(
        &self,
        kind: TypedArrayKind,
        index: usize,
        value: &JsValue,
    ) {
        match value {
            JsValue::BigInt(bigint) if kind.is_bigint() => {
                self.set_bigint_element(kind, index, bigint);
            }
            JsValue::Number(number) if !kind.is_bigint() => {
                self.set_element(kind, index, *number);
            }
            _ => {}
        }
    }

    /// Store `value` as element `index` of a `BigInt` kind, wrapping modulo 2^64.
    /// An index past the end of the store is ignored.
    pub(crate) fn set_bigint_element(&self, kind: TypedArrayKind, index: usize, value: &JsBigInt) {
        let size = kind.element_size();
        let mut store = self.0.borrow_mut();
        if let Some(shared) = &store.shared {
            let mut bytes = [0; 8];
            TypedArrayKind::store_bigint(value, &mut bytes[..size]);
            shared.write(index * size, &bytes[..size]);
            return;
        }
        if let Some(bytes) = store.bytes.get_mut(index * size..(index + 1) * size) {
            TypedArrayKind::store_bigint(value, bytes);
        }
    }

    /// Store `value`, converted to `kind`, as element `index`. An index past the
    /// end of the store is ignored.
    pub(crate) fn set_element(&self, kind: TypedArrayKind, index: usize, value: f64) {
        let size = kind.element_size();
        let mut store = self.0.borrow_mut();
        if let Some(shared) = &store.shared {
            let mut bytes = [0; 8];
            kind.store(value, &mut bytes[..size]);
            shared.write(index * size, &bytes[..size]);
            return;
        }
        if let Some(bytes) = store.bytes.get_mut(index * size..(index + 1) * size) {
            kind.store(value, bytes);
        }
    }
}

/// Which projection an array iterator yields: `keys`, `values` or `entries`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArrayView {
    Keys,
    Values,
    Entries,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CollectionKind {
    Map,
    WeakMap,
    Set,
    WeakSet,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CollectionView {
    Keys,
    Values,
    Entries,
}

/// Hashable `SameValueZero` key. Numeric zeros and NaNs each have a single
/// representation. No property access, coercion or JS code runs here.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CollectionKey {
    Undefined,
    Null,
    Boolean(bool),
    Number(u64),
    BigInt(JsBigInt),
    String(JsString),
    Symbol(u64),
    Object(ObjectId),
}

impl From<&JsValue> for CollectionKey {
    fn from(value: &JsValue) -> Self {
        match value {
            JsValue::Undefined => Self::Undefined,
            JsValue::Null => Self::Null,
            JsValue::Boolean(value) => Self::Boolean(*value),
            JsValue::Number(number) if number.is_nan() => Self::Number(f64::NAN.to_bits()),
            JsValue::Number(number) if *number == 0.0 => Self::Number(0),
            JsValue::Number(number) => Self::Number(number.to_bits()),
            JsValue::BigInt(integer) => Self::BigInt(integer.clone()),
            JsValue::String(string) => Self::String(string.clone()),
            JsValue::Symbol(symbol) => Self::Symbol(symbol.id()),
            JsValue::Object(object) => Self::Object(*object),
        }
    }
}

/// The entry vector defines iteration and GC tracing. Keep tiny collections
/// inline, then build a derived index once lookup would scan many entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CollectionIndex {
    pub(crate) positions: HashMap<CollectionKey, usize>,
}

impl CollectionIndex {
    pub(crate) fn build(entries: &[(JsValue, JsValue)]) -> Option<Box<Self>> {
        if entries.len() < 8 {
            return None;
        }
        let positions = entries
            .iter()
            .enumerate()
            .map(|(position, (key, _))| (CollectionKey::from(key), position))
            .collect();
        Some(Box::new(Self { positions }))
    }
}

/// Iteration order for a strong collection that has been iterated. Positions
/// in the entry vector can shift on deletion, but monotonically assigned
/// insertion serials never do. Iterating an ordinary append-only collection
/// needs only two words of cursor state, not an entry snapshot or a vector of
/// serials. Materialize sparse serials only when a non-leading deletion makes
/// the remaining entries non-contiguous.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CollectionOrder {
    first: usize,
    next: usize,
    sparse: Option<Vec<usize>>,
}

impl CollectionOrder {
    pub(crate) const fn new(length: usize) -> Self {
        Self {
            first: 0,
            next: length,
            sparse: None,
        }
    }

    pub(crate) fn append(&mut self) -> Result<(), JsError> {
        let next = self
            .next
            .checked_add(1)
            .ok_or_else(|| JsError::resource("collection insertion order exhausted"))?;
        if let Some(serials) = &mut self.sparse {
            serials.push(self.next);
        }
        self.next = next;
        Ok(())
    }

    pub(crate) fn remove(&mut self, position: usize) {
        if let Some(serials) = &mut self.sparse {
            serials.remove(position);
            if serials.is_empty() {
                self.clear();
            }
        } else if position == 0 {
            self.first += 1;
        } else {
            debug_assert!(position < self.next - self.first);
            let deleted = self.first + position;
            self.sparse = Some(
                (self.first..self.next)
                    .filter(|serial| *serial != deleted)
                    .collect(),
            );
        }
    }

    /// Do not reset the increasing serial: a cursor that has not already
    /// observed exhaustion must see entries added after a clear.
    pub(crate) fn clear(&mut self) {
        self.first = self.next;
        self.sparse = None;
    }

    pub(crate) fn next_at(&self, cursor: usize) -> Option<(usize, usize)> {
        if let Some(serials) = &self.sparse {
            let position = serials.partition_point(|serial| *serial < cursor);
            let serial = *serials.get(position)?;
            Some((position, serial + 1))
        } else {
            let serial = cursor.max(self.first);
            (serial < self.next).then(|| (serial - self.first, serial + 1))
        }
    }
}

impl CollectionKind {
    const fn prototype_index(self) -> usize {
        match self {
            Self::Map => 0,
            Self::WeakMap => 1,
            Self::Set => 2,
            Self::WeakSet => 3,
        }
    }

    pub(crate) const fn is_map(self) -> bool {
        matches!(self, Self::Map | Self::WeakMap)
    }

    pub(crate) const fn is_weak(self) -> bool {
        matches!(self, Self::WeakMap | Self::WeakSet)
    }
}

/// The encodings this engine implements for `TextEncoder`/`TextDecoder`
/// (Encoding Standard). A label the Encoding Standard knows but that is not in
/// this set is a `RangeError` at construction, which is a loud failure rather
/// than a silent mis-decode; see `runtime::builtins::encoding`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextEncoding {
    Utf8,
    /// ISO-8859-1's practical superset: the `latin1`/`iso-8859-1`/`ascii`
    /// labels all name this, so `0x80` is EURO SIGN and not U+0080.
    Windows1252,
    XUserDefined,
}

impl TextEncoding {
    /// The value `TextDecoder.prototype.encoding` reports, which is the
    /// Encoding Standard's canonical name rather than the supplied label.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Windows1252 => "windows-1252",
            Self::XUserDefined => "x-user-defined",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ErrorKind {
    Error,
    EvalError,
    RangeError,
    ReferenceError,
    SyntaxError,
    TypeError,
    UriError,
}

impl ErrorKind {
    pub(crate) const ALL: [Self; 7] = [
        Self::Error,
        Self::EvalError,
        Self::RangeError,
        Self::ReferenceError,
        Self::SyntaxError,
        Self::TypeError,
        Self::UriError,
    ];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Error => "Error",
            Self::EvalError => "EvalError",
            Self::RangeError => "RangeError",
            Self::ReferenceError => "ReferenceError",
            Self::SyntaxError => "SyntaxError",
            Self::TypeError => "TypeError",
            Self::UriError => "URIError",
        }
    }
}

/// The legacy numeric codes `WebIDL` §4.4 declares as `DOMException`'s
/// constants, and §2.8.1's names table, in one place.
///
/// The two lists are not the same, and keeping them apart is the point:
///
/// - The IDL declares 25 constants, `INDEX_SIZE_ERR = 1` through
///   `DATA_CLONE_ERR = 25`, and all 25 are exposed on both the interface object
///   and the interface prototype object (`WebIDL` §2.5.1: "the constant value can
///   be accessed in JavaScript either as `A.rambaldi` or `instanceOfA.rambaldi`").
///   Three of them - `DOMSTRING_SIZE_ERR = 2`, `NO_DATA_ALLOWED_ERR = 6` and
///   `VALIDATION_ERR = 16` - name a legacy code with **no** entry in the names
///   table, so `new DOMException("m", "NoDataAllowedError").code` is `0` while
///   `DOMException.NO_DATA_ALLOWED_ERR` is `6`.
/// - §4.4's code getter is defined purely by the names table, so eleven names
///   that have no legacy code (`EncodingError`, `NotAllowedError`, and the nine
///   IndexedDB-era ones) all report `0`, and so does any name a caller made
///   up.
///
/// One table would be a smaller thing to get wrong and a bigger thing to have
/// wrong silently, because a `code` that disagrees with the constant of the same
/// name is exactly the kind of defect no test in this crate would notice. So the
/// two are separate lists and the test asserts both the code and the constant.
const DOM_EXCEPTION_LEGACY_CODES: [(&str, u16); 25] = [
    ("INDEX_SIZE_ERR", 1),
    ("DOMSTRING_SIZE_ERR", 2),
    ("HIERARCHY_REQUEST_ERR", 3),
    ("WRONG_DOCUMENT_ERR", 4),
    ("INVALID_CHARACTER_ERR", 5),
    ("NO_DATA_ALLOWED_ERR", 6),
    ("NO_MODIFICATION_ALLOWED_ERR", 7),
    ("NOT_FOUND_ERR", 8),
    ("NOT_SUPPORTED_ERR", 9),
    ("INUSE_ATTRIBUTE_ERR", 10),
    ("INVALID_STATE_ERR", 11),
    ("SYNTAX_ERR", 12),
    ("INVALID_MODIFICATION_ERR", 13),
    ("NAMESPACE_ERR", 14),
    ("INVALID_ACCESS_ERR", 15),
    ("VALIDATION_ERR", 16),
    ("TYPE_MISMATCH_ERR", 17),
    ("SECURITY_ERR", 18),
    ("NETWORK_ERR", 19),
    ("ABORT_ERR", 20),
    ("URL_MISMATCH_ERR", 21),
    ("QUOTA_EXCEEDED_ERR", 22),
    ("TIMEOUT_ERR", 23),
    ("INVALID_NODE_TYPE_ERR", 24),
    ("DATA_CLONE_ERR", 25),
];

/// `WebIDL` §2.8.1's `DOMException` names table, restricted to the rows that
/// carry a legacy code. The names with no code are absent, and §4.4 defines
/// `code` as "0 if no such entry exists in the table", so listing them with a
/// zero would be indistinguishable from a name nobody has heard of - which is
/// the same answer, so the shorter list is the honest one.
const DOM_EXCEPTION_NAME_CODES: [(&str, u16); 22] = [
    ("IndexSizeError", 1),
    ("HierarchyRequestError", 3),
    ("WrongDocumentError", 4),
    ("InvalidCharacterError", 5),
    ("NoModificationAllowedError", 7),
    ("NotFoundError", 8),
    ("NotSupportedError", 9),
    ("InUseAttributeError", 10),
    ("InvalidStateError", 11),
    // Not JavaScript's `SyntaxError`. §2.8.1 says so explicitly: this name
    // reports parsing errors in web APIs - a selector, a date, a colour - while
    // the ECMAScript `SyntaxError` is reserved for the JavaScript parser, and
    // `instanceof SyntaxError` must not become true for a bad selector.
    ("SyntaxError", 12),
    ("InvalidModificationError", 13),
    ("NamespaceError", 14),
    ("InvalidAccessError", 15),
    ("TypeMismatchError", 17),
    ("SecurityError", 18),
    ("NetworkError", 19),
    ("AbortError", 20),
    ("URLMismatchError", 21),
    ("QuotaExceededError", 22),
    ("TimeoutError", 23),
    ("InvalidNodeTypeError", 24),
    ("DataCloneError", 25),
];

/// The legacy code for a `DOMException` name, or `0` for a name §2.8.1 does not
/// list.
pub(crate) fn dom_exception_code(name: &str) -> u16 {
    DOM_EXCEPTION_NAME_CODES
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map_or(0, |(_, code)| *code)
}

/// The behavior of one lazy iterator helper.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum IteratorHelperKind {
    /// `Iterator.from` wrapper: `next` and `return` are forwarded, with no state machine.
    Wrap,
    Map,
    Filter,
    /// `take`: `counter` is the remaining count.
    Take,
    /// `drop`: `counter` is the number of values still to skip.
    Drop,
    FlatMap,
    /// `Iterator.concat`: `buffer` holds (iterable, open method) pairs and `counter` the next pair.
    Concat,
    Chunks(u64),
    /// `windows`: the window size, and whether a short first window is yielded (`allow-partial`).
    Windows(u64, bool),
    /// `Iterator.zip` (`false`) and `Iterator.zipKeyed` (`true`): `buffer` holds four slots per
    /// input (iterator or null when done, next, padding, key).
    Zip(ZipMode, bool),
}

/// How `Iterator.zip` and `Iterator.zipKeyed` treat inputs that finish at different times.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ZipMode {
    Shortest,
    Longest,
    Strict,
}

/// Whether a disposable stack is a `DisposableStack` (sync disposal) or an
/// `AsyncDisposableStack` (awaited disposal).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DisposeStackKind {
    Sync,
    Async,
}

impl DisposeStackKind {
    pub(crate) const fn is_async(self) -> bool {
        matches!(self, Self::Async)
    }
}

/// The methods of the two stack interfaces. `Dispose` is `dispose` on a
/// `DisposableStack` and `disposeAsync` on an `AsyncDisposableStack`; `Disposed`
/// is the `disposed` getter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DisposeStackOp {
    Adopt,
    Defer,
    Dispose,
    Disposed,
    Move,
    Use,
}

/// One entry of a stack's `[[DisposeCapability]]`. `value` is the resource
/// `Dispose` passes as `this` (`undefined` for `defer` and `adopt`), and
/// `method` is what it calls, or `None` for a `null` or `undefined` resource.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DisposeResource {
    pub(crate) value: JsValue,
    pub(crate) method: Option<ObjectId>,
}

/// The progress of an `AsyncDisposableStack.prototype.disposeAsync` that is
/// waiting on an `await`: the throw completion so far, and the promise the
/// call returned.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PendingDisposal {
    pub(crate) completion: Option<JsValue>,
    pub(crate) promise: usize,
}

/// The internal slots of a `DisposableStack` or `AsyncDisposableStack`:
/// `[[DisposableState]]` (`disposed`), `[[DisposeCapability]]` (`resources`, in
/// insertion order) and the in-flight `disposeAsync` (`disposal`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DisposeStackState {
    pub(crate) kind: DisposeStackKind,
    pub(crate) disposed: bool,
    pub(crate) resources: Vec<DisposeResource>,
    pub(crate) disposal: Option<PendingDisposal>,
}

/// Where the value of one export of a module namespace object is read from
/// (ECMA-262 10.4.6.8 [[Get]]): a live module binding, or another namespace.
#[derive(Clone, Debug)]
pub(crate) enum NamespaceExport {
    Binding {
        environment: crate::runtime::Environment,
        local: String,
    },
    Namespace(ObjectId),
}

/// The exports of one module namespace object, sorted by code unit, and the
/// module it is the namespace of.
#[derive(Debug)]
pub(crate) struct ModuleNamespaceExports {
    pub(crate) module: String,
    /// Whether this is the deferred namespace of `import defer`, which evaluates
    /// its module on first use.
    pub(crate) deferred: bool,
    pub(crate) exports: Vec<(String, NamespaceExport)>,
}

/// The value a namespace export reads: the live value of its binding, which is
/// `undefined` while uninitialized (the caller raises the temporal dead zone error).
fn namespace_export_value(export: &NamespaceExport) -> JsValue {
    match export {
        NamespaceExport::Binding { environment, local } => {
            match environment.borrow().binding_value(local) {
                crate::runtime::BindingRead::Value(value) => value,
                crate::runtime::BindingRead::Absent
                | crate::runtime::BindingRead::Uninitialized => JsValue::Undefined,
            }
        }
        NamespaceExport::Namespace(object) => JsValue::Object(*object),
    }
}

/// The descriptor of a namespace export: writable and enumerable, not
/// configurable (ECMA-262 10.4.6.5).
fn namespace_export_descriptor(export: &NamespaceExport) -> PropertyDescriptor {
    PropertyDescriptor {
        empty_accessor: false,
        getter: None,
        setter: None,
        value: namespace_export_value(export),
        writable: true,
        enumerable: true,
        configurable: false,
    }
}

/// Which nodes a live collection holds, by the DOM operation that made it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CollectionFilter {
    /// Every child node, as `Node.childNodes` (DOM §4.4).
    ChildNodes,
    /// Every child element, as `ParentNode.children` (DOM §4.2.6).
    ChildElements,
    /// Descendant elements whose qualified name matches; `*` matches all, as
    /// `getElementsByTagName` (DOM §4.2.6.2, §4.2.6.1).
    TagName(String),
    /// Descendant elements matching a namespace and local name, where `None`
    /// is the `*` wildcard, as `getElementsByTagNameNS` (DOM §4.2.6.2).
    TagNameNs(Box<(Option<String>, Option<String>)>),
    /// Descendant elements carrying every listed class token, as
    /// `getElementsByClassName` (DOM §4.2.6.2).
    ClassNames(Vec<String>),
    /// The elements of the document named by the key, as the named properties of
    /// a window or a document give them (HTML §7.4.4, §3.1.5). The root is the
    /// document itself.
    NamedItem(String),
    /// HTML §2.6.4.1: the callable, host-branded document.all collection.
    AllElements,
    /// Its ordinary `HTMLCollection` result for a name matching multiple nodes.
    AllNamed(String),
    /// The `form` elements of a document, in tree order, as `document.forms`
    /// gives them (HTML §3.1.5). The root is the document.
    Forms,
    /// The document's style sheets: every `style` element and every `link`
    /// whose `rel` contains the `stylesheet` token, in tree order, as
    /// `document.styleSheets` lists them (CSSOM §6.1, HTML §4.2.4). The root
    /// is the document.
    StyleSheets,
    /// The controls of a form, as `form.elements` gives them, or the listed
    /// descendants of a fieldset, as `fieldset.elements` does (HTML §4.10.3,
    /// §4.10.4). The root is the form or the fieldset; the members come from
    /// `render_dom::Dom::form_control_members`.
    FormControls,
    /// The controls of a form named by the key, as the `RadioNodeList` of a named
    /// item of `form.elements` is (HTML §4.10.3). The root is the form.
    FormControlName(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ComputedPseudo {
    /// The element itself.
    #[default]
    Element,
    Before,
    After,
    /// A pseudo-element this engine has no generated-content style for. The
    /// declaration is empty, as CSSOM requires for a pseudo that does not
    /// generate a box the engine models.
    Unsupported,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ResponseState {
    pub(crate) status: u16,
    pub(crate) status_text: String,
    pub(crate) headers: Vec<(String, String)>,
    /// The exact transferred bytes. `text()` and `json()` decode them as
    /// UTF-8 at read time, and `arrayBuffer()` hands them back unchanged.
    pub(crate) body: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct IteratorHelperState {
    pub(crate) kind: IteratorHelperKind,
    /// The underlying iterator and its `next` method.
    pub(crate) source: Option<ObjectId>,
    pub(crate) source_next: Option<ObjectId>,
    /// The callback carried by map/filter/flatMap/reduce/...
    pub(crate) callback: Option<ObjectId>,
    /// A helper-specific inner iterator (flatMap, concat, windows).
    pub(crate) inner: Option<ObjectId>,
    pub(crate) inner_next: Option<ObjectId>,
    /// Generic per-helper counter (`take`/`drop`/`chunks`/`windows`).
    pub(crate) counter: u64,
    /// Per-helper buffer (concat pairs, chunks, windows).
    pub(crate) buffer: Vec<JsValue>,
    pub(crate) done: bool,
    /// Set while a `next`/`return` resumption runs (the generator "executing" state).
    pub(crate) running: bool,
    /// Set once `next` has run, so `return` can tell "suspended-start" from "suspended-yield".
    pub(crate) started: bool,
}

/// Concrete iterator identity is an internal slot, independent of a mutable
/// prototype chain. Live Map/Set iterators, snapshot-backed `WebIDL` iterators
/// and the code-point String iterator must not borrow one another's `next()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceIteratorKind {
    Map,
    Set,
    String,
    UrlSearchParams,
}

impl SourceIteratorKind {
    const ALL: [Self; 4] = [Self::Map, Self::Set, Self::String, Self::UrlSearchParams];

    const fn index(self) -> usize {
        match self {
            Self::Map => 0,
            Self::Set => 1,
            Self::String => 2,
            Self::UrlSearchParams => 3,
        }
    }

    const fn tag(self) -> &'static str {
        match self {
            Self::Map => "Map Iterator",
            Self::Set => "Set Iterator",
            Self::String => "String Iterator",
            Self::UrlSearchParams => "URLSearchParams Iterator",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum IteratorSource {
    Snapshot(Arc<[JsValue]>),
    Text(JsString),
    /// A strong Map or Set iterator. The collection is kept alive until
    /// exhaustion, and the shared index is the next insertion serial.
    LiveCollection {
        target: Option<ObjectId>,
        view: CollectionView,
    },
}

impl IteratorSource {
    pub(crate) fn advance(&self, index: &mut usize) -> Option<JsValue> {
        match self {
            Self::LiveCollection { .. } => unreachable!("a live iterator needs the realm"),
            Self::Snapshot(values) => {
                let value = values.get(*index)?.clone();
                *index += 1;
                Some(value)
            }
            Self::Text(text) => {
                let unit = text.unit_at(*index)?;
                let point = if text.code_point_at(*index) > 0xffff {
                    *index += 2;
                    text.substring(*index - 2, *index)
                } else {
                    *index += 1;
                    JsString::from_unit(unit)
                };
                Some(JsValue::String(point))
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum ObjectHost {
    #[default]
    Ordinary,
    Array,
    Document(NodeId),
    /// The named properties object of a window (`WebIDL` §3.9, HTML §7.2): the
    /// object between `Window.prototype` and `EventTarget.prototype` on a
    /// window's prototype chain. Its named properties are the elements of the
    /// document `NodeId`, and a realm with no document has none.
    WindowProperties(Option<NodeId>),
    /// The `DOMImplementation` of the document `NodeId` (DOM §4.5), which
    /// `createDocumentType`, `createDocument` and `createHTMLDocument` use.
    DomImplementation(NodeId),
    Node(NodeId),
    ClassList(NodeId),
    /// `element.dataset` `DOMStringMap`. Reads and writes map camelCase
    /// members to `data-*` attributes on the owning element.
    DataSet(NodeId),
    CssStyleDeclaration(NodeId),
    /// The read-only `CSSStyleDeclaration` `getComputedStyle` returns for an
    /// element or one of its generated-content pseudo-elements. Values come
    /// from the last computed-style snapshot installed by the embedding, with
    /// inline declarations and initial values as the pre-render fallback.
    /// `element.style` remains [`ObjectHost::CssStyleDeclaration`].
    ComputedStyleDeclaration {
        node: NodeId,
        pseudo: ComputedPseudo,
    },
    /// A `CSSStyleSheet` whose rules are the text of the `<style>` element
    /// `NodeId` (CSSOM §6.4). A `<link rel=stylesheet>` sheet has the element
    /// as its owner but no text child, so its CSSOM rule list starts empty.
    CssStyleSheet(NodeId),
    /// A `CSSStyleSheet` created with `new CSSStyleSheet()` (CSSOM §6.4.2):
    /// its rules live in a detached `<style>` backing node, and it has no
    /// owner node.
    ConstructedCssStyleSheet(NodeId),
    /// The `CSSStyleSheet` constructor object.
    CssStyleSheetConstructor,
    /// The live `CSSRuleList` of the style element `NodeId`, read from its text.
    CssRuleList(NodeId),
    /// The `index`th top-level rule of the style element `owner`.
    CssRule {
        owner: NodeId,
        index: usize,
    },
    NativeFunction(NativeFunction),
    BoundFunction {
        function: NativeFunction,
        receiver: ObjectId,
    },
    BoundCallable {
        target: ObjectId,
        receiver: JsValue,
        arguments: Vec<JsValue>,
    },
    UserFunction(usize),
    ArrowFunction(usize),
    PromiseConstructor,
    AggregateErrorConstructor,
    ObjectConstructor,
    FunctionConstructor(FunctionKind),
    StringConstructor,
    NumberConstructor,
    BigIntConstructor,
    BooleanConstructor,
    DateConstructor,
    SymbolConstructor,
    SymbolInstance(JsSymbol),
    BigIntPrimitive(JsBigInt),
    ArrayConstructor,
    StringPrimitive(JsString),
    NumberPrimitive(f64),
    /// `JSON.rawJSON` output: the `[[IsRawJSON]]` slot (json-parse-with-source).
    RawJson,
    BooleanPrimitive(bool),
    DateInstance(f64),
    NamedNodeMap(NodeId),
    /// A live `NodeList` or `HTMLCollection`: its members are read from the
    /// tree of `root` on access (DOM §4.2.10), never copied at creation.
    LiveCollection {
        root: NodeId,
        filter: CollectionFilter,
        /// The members computed at DOM revision `.0`, reused while the tree
        /// stays at that revision, so indexed loops do not rewalk the tree.
        memo: Option<(u64, Vec<NodeId>)>,
    },
    /// A static `NodeList` (DOM §4.2.6.1), such as `querySelectorAll`'s result.
    StaticNodeList(Vec<NodeId>),
    Attr {
        owner: NodeId,
        namespace: Option<String>,
        local_name: String,
        /// Preserve the original prefix if the attached attribute no longer
        /// exists. Full detached `Attr` identity/lifetime is a separate gap.
        prefix: Option<String>,
    },
    RegExp(usize),
    RegExpConstructor,
    EventConstructor,
    /// An `Event` instance. The canceled flag (DOM §2.2) and the stop-propagation
    /// flag persist here for the object's whole life, since the spec lets them
    /// be set outside a dispatch and read the `cancelBubble`, `returnValue` and
    /// `defaultPrevented` accessors.
    Event {
        initialized: bool,
        canceled: bool,
        stop_propagation: bool,
        mouse_activation: bool,
        /// DOM's legacy-unforgeable isTrusted attribute reads this host bit.
        trusted: bool,
    },
    DomConstructor,
    ImageConstructor,
    /// The `Audio` constructor object; `new Audio(src)` makes a media element.
    AudioConstructor,
    IntersectionObserverConstructor,
    IntersectionObserver {
        callback: ObjectId,
        targets: Vec<NodeId>,
    },
    ResizeObserverConstructor,
    ResizeObserver {
        callback: ObjectId,
        /// Observed targets with the geometry most recently queued or
        /// delivered for each one, so an unchanged layout pass produces no
        /// second notification.
        targets: Vec<ResizeWatch>,
        /// Entries accumulated since the last delivery, drained by the
        /// microtask that invokes `callback` with the entry list.
        queued: Vec<ResizeWatch>,
    },
    MutationObserverConstructor,
    MutationObserver {
        callback: ObjectId,
        targets: Vec<MutationWatch>,
        /// Journal records accumulated since the last delivery, drained by
        /// the microtask that invokes `callback` with the record list.
        queued: Vec<render_dom::MutationRecord>,
    },
    Location(Box<Url>),
    ErrorConstructor(ErrorKind),
    /// An error instance; the stand-in for the spec's `[[ErrorData]]` slot.
    ErrorInstance,
    /// `SuppressedError` (ECMA-262 explicit resource management).
    SuppressedErrorConstructor,
    /// `DisposableStack` or `AsyncDisposableStack`, by kind.
    DisposableStackConstructor(DisposeStackKind),
    /// A `DisposableStack` or `AsyncDisposableStack` instance.
    DisposableStack(Box<DisposeStackState>),
    /// The constructor object of one Temporal class.
    TemporalConstructor(TemporalKind),
    /// An instance of one Temporal class, with the slots that class keeps.
    Temporal(Box<TemporalValue>),
    /// The constructor object of one `Intl` class.
    IntlConstructor(IntlKind),
    /// One `Intl` formatter, plural-rules or segmenter instance.
    Intl(Box<IntlValue>),
    /// The `onFulfilled` (`rejected == false`) or `onRejected` callback of an
    /// `await` inside `disposeAsync` on `stack`: it resumes the disposal.
    DisposeAwaitResume {
        stack: ObjectId,
        rejected: bool,
    },
    /// Native getter or setter of an auto-accessor's private backing slot.
    AutoAccessor {
        storage: u64,
        setter: bool,
    },
    /// The V8-compatible captured stack accessor and its private lazy state.
    CapturedStackAccessor {
        setter: bool,
    },
    CapturedStackState {
        frames: Option<JsString>,
        value: JsValue,
    },
    /// A module namespace object (ECMA-262 10.4.6); the index names its export
    /// table in the realm.
    ModuleNamespace(usize),
    /// The fulfilment (`rejected == false`) or rejection handler that completes
    /// the asynchronous evaluation of `module` (ECMA-262 16.2.1.5.3.2).
    AsyncModuleStep {
        module: String,
        rejected: bool,
    },
    /// The job that continues a dynamic `import()` once its module graph has
    /// loaded: it links and evaluates `module` (or, for a deferred or source
    /// phase import, only links it), then settles `promise`, whose promise object
    /// is `object` (ECMA-262 13.3.10.1).
    DynamicImportLinked {
        module: String,
        promise: usize,
        object: ObjectId,
        phase: crate::module::ImportPhase,
    },
    /// Internal PromiseAll-style join for the top-level-await dependencies
    /// of a deferred dynamic import. The combined promise is not observable.
    DeferredModuleJoin {
        promise: usize,
        object: ObjectId,
        remaining: std::rc::Rc<std::cell::Cell<usize>>,
        rejected: bool,
    },
    /// The reaction that gives a dynamic import the namespace of `module` once
    /// its evaluation has completed. `deferred` names the deferred namespace.
    ModuleNamespaceOf {
        module: String,
        deferred: bool,
    },
    /// The fulfilment reaction of `ShadowRealm.prototype.importValue`: given the
    /// namespace of the loaded module, it returns the export `export_name`,
    /// wrapped for `realm`, the caller's realm.
    ShadowRealmImportFulfilled {
        realm: RealmId,
        export_name: String,
    },
    /// The rejection reaction of `ShadowRealm.prototype.importValue`: a module
    /// that fails to load makes the import a `TypeError` of the caller's realm.
    ShadowRealmImportRejected,
    /// The `DOMException` constructor object (`WebIDL` §4.4).
    DomExceptionConstructor,
    /// defines: its name and its message. `code` is *derived* from the name by
    /// §4.4's "code getter steps ... the legacy code indicated in the
    /// `DOMException` names table for this's name", so it is not stored: a
    /// `DOMException` whose name is not in that table reports `0`, and storing a
    /// third field would let the two disagree.
    DomException {
        name: JsString,
        message: JsString,
    },
    /// One `MediaQueryList` (CSSOM View). `media` is the query as
    /// `matchMedia` was given it and `matches` is its **last evaluated**
    /// value, which is what makes the `change` event a diff rather than a
    /// re-read: `queue_media_query_list_changes` compares the new evaluation
    /// against this field and fires only on a flip.
    MediaQueryList {
        media: String,
        matches: bool,
        /// The `change` listeners registered through `addEventListener`. Stored
        /// on the host rather than in a side table because a `MediaQueryList` is
        /// an `EventTarget` that is not a node, and the node-keyed
        /// `event_listeners` map cannot hold it. `onchange` is *not* here: it
        /// is an ordinary own data property, because CSSOM declares it as an
        /// `EventHandler` attribute and script reads and writes it directly.
        listeners: Vec<ObjectId>,
    },
    Promise(usize),
    /// A resolve (`fulfilled`) or reject function of a promise. `pair` indexes
    /// the `alreadyResolved` record the pair shares with its sibling function.
    PromiseSettler {
        promise: usize,
        fulfilled: bool,
        pair: usize,
    },
    /// `Text`, `Comment` and `DocumentFragment`: the DOM interfaces a script can
    /// construct with `new`.
    DomNodeConstructor(DomNodeKind),
    DomParserConstructor,
    /// The interface brand distinguishes real parser instances from objects
    /// with an inherited `parseFromString` method.
    DomParser,
    /// `new Range()` (DOM §5.2).
    RangeConstructor,
    /// `new StaticRange(init)` (DOM §5.5).
    StaticRangeConstructor,
    /// A `Range` or `StaticRange` object: the range `RangeId` names in its document.
    Range(RangeId),
    /// A document's `Selection`: the document `NodeId` whose selection it is.
    Selection(NodeId),
    /// A generator object; the index names its coroutine.
    Generator(usize),
    /// The callback an `await` registers on a promise to continue its
    /// coroutine with the settled value (or reason, when `rejected`).
    AsyncResume {
        coroutine: usize,
        rejected: bool,
    },
    /// An async generator object; the index names its coroutine.
    AsyncGenerator(usize),
    /// An async-from-sync iterator (ECMA-262 27.1.4): the sync iterator and its
    /// `next` method, captured when the wrapper was created.
    AsyncFromSyncIterator {
        iterator: ObjectId,
        next: ObjectId,
    },
    /// The `onFulfilled` callback of an async-from-sync step: resolves with the
    /// unwrapped value as an iterator result carrying `done`.
    AsyncFromSyncValue {
        done: bool,
    },
    /// The `onRejected` callback of an async-from-sync step: closes the sync
    /// iterator, then rethrows the reason.
    AsyncFromSyncClose {
        iterator: ObjectId,
    },
    WeakRefConstructor,
    WeakRef(WeakTarget),
    FinalizationRegistryConstructor,
    FinalizationRegistry {
        cleanup: ObjectId,
        cells: Vec<FinalizationCell>,
        cleanup_scheduled: bool,
    },
    CollectionConstructor(CollectionKind),
    Collection {
        kind: CollectionKind,
        entries: Vec<(JsValue, JsValue)>,
        index: Option<Box<CollectionIndex>>,
        order: Option<Box<CollectionOrder>>,
    },
    /// A live `Array` or `TypedArray` iterator (ECMA-262 23.1.5
    /// `CreateArrayIterator`). Each step reads the target's length, so a write or
    /// resize during iteration is seen. `target` is `None` once exhausted.
    ArrayIterator {
        target: Option<ObjectId>,
        index: usize,
        view: ArrayView,
    },
    CollectionIterator {
        kind: SourceIteratorKind,
        source: IteratorSource,
        index: usize,
    },
    /// A `%RegExpStringIterator%` (ECMA-262 22.2.9): `matcher` is the `RegExp`
    /// that `matchAll` cloned, stepped by `next()` over `input`.
    RegExpStringIterator {
        matcher: ObjectId,
        input: JsString,
        global: bool,
        unicode: bool,
        done: bool,
    },
    /// A lazy iterator helper (`%IteratorPrototype%.map/take/chunks/...`).
    /// The state machine is stepped one `next()` call at a time by
    /// [`crate::runtime::builtins::iterator`].
    IteratorHelper(Box<IteratorHelperState>),
    TypedArrayConstructor(TypedArrayKind),
    TypedArray {
        kind: TypedArrayKind,
        buffer: TypedBuffer,
        /// Element offset of this view within the shared buffer.
        start: usize,
        /// Element count of this view, or `None` for a length-tracking view of
        /// a resizable buffer, whose count follows the buffer's length.
        length: Option<usize>,
    },
    /// A `DataView` over a byte-granular shared buffer. `byte_offset` and
    /// `byte_length` are byte positions. There is deliberately no endianness
    /// field: ECMAScript 25.2.5.1 gives the constructor three parameters, so
    /// every accessor carries its own `littleEndian` and the default is
    /// big-endian.
    DataView {
        buffer: TypedBuffer,
        /// Byte offset of the view within the shared buffer.
        byte_offset: usize,
        /// Byte length of the view, or `None` for a length-tracking view.
        byte_length: Option<usize>,
    },
    /// An `ArrayBuffer`: the bytes that the typed-array and `DataView` families
    /// view. Every view reads and writes the same store. A `SharedArrayBuffer`
    /// is the same host, told apart by its store.
    ArrayBufferHost(TypedBuffer),
    SharedArrayBufferConstructor,
    TextDecoder {
        encoding: TextEncoding,
        fatal: bool,
        /// A truncated multi-byte sequence held back for the next `decode`
        /// call, and whether a leading BOM has already been consumed.
        pending: Vec<u8>,
        bom_seen: bool,
    },
    TextEncoderConstructor,
    TextDecoderConstructor,
    DataViewConstructor,
    ArrayBufferConstructor,
    UrlConstructor,
    UrlSearchParamsConstructor,
    UrlInstance(Box<Url>),
    UrlSearchParams {
        pairs: Vec<(String, String)>,
        owner: Option<ObjectId>,
    },
    /// A Web Storage area (`localStorage`/`sessionStorage`). Its entries are
    /// the object's own string-keyed properties, so the ordinary own-key
    /// machinery already provides insertion order and enumeration.
    Storage,
    /// The `XMLHttpRequest` constructor object.
    XmlHttpRequestConstructor,
    /// One `XMLHttpRequest` instance with its captured request state.
    XmlHttpRequest(Box<XmlHttpRequestState>),
    AbortControllerConstructor,
    AbortController(ObjectId),
    AbortSignal {
        reason: JsValue,
    },
    FormDataConstructor,
    FormData {
        entries: Vec<(String, String)>,
    },
    /// The `Response` constructor object.
    ResponseConstructor,
    /// One settled `fetch` response.
    Response(Box<ResponseState>),
    /// A `response.headers` instance reading through its owning `Response`.
    ResponseHeaders {
        owner: ObjectId,
    },
    /// Immutable bytes exposed by the File API `Blob` surface. The runtime
    /// keeps the payload bounded and stores it outside the DOM.
    Blob {
        bytes: Vec<u8>,
        content_type: String,
    },
    BlobConstructor,
    /// The `Worker` constructor object.
    WorkerConstructor,
    /// A dedicated worker instance, keyed into `JsRuntime::workers`.
    Worker(u64),
    ProxyConstructor,
    /// The `ShadowRealm` constructor (`ShadowRealm` proposal).
    ShadowRealmConstructor,
    /// A `ShadowRealm` instance: the realm it owns, its `[[ShadowRealm]]` slot.
    ShadowRealm(RealmId),
    /// A wrapped function (`ShadowRealm` proposal): calling it calls `target`, which
    /// lives in another realm, with the values wrapped across the boundary.
    WrappedFunction(ObjectId),
    /// A Proxy exotic object. `handler` is `None` once the proxy is revoked;
    /// `target` stays so the proxy keeps the callability it was created with.
    Proxy {
        target: ObjectId,
        handler: Option<ObjectId>,
    },
    /// An arguments object (ECMA-262 10.4.4). `Some` for a mapped object, whose
    /// indices are linked to the parameters of the call; `None` for an unmapped one.
    Arguments(Option<ArgumentsMap>),
    /// The `Video` (`HTMLVideoElement`) constructor object.
    VideoConstructor,
    MediaSourceConstructor,
    MediaSource,
    SourceBuffer,
    SourceBufferList {
        owner: ObjectId,
        active: bool,
    },
    MediaTimeRanges(Option<(f64, f64)>),
    /// One `HTMLVideoElement` instance with its playback state. Script
    /// visible fields (`src`, `duration`, ...) are plain properties updated
    /// in place, mirroring the `XMLHttpRequest` pattern.
    VideoElement(Box<VideoElementState>),
    /// An object of the canvas 2D surface: a constructor, a context, an
    /// offscreen canvas, or an `ImageData` (`builtins/canvas.rs`).
    Canvas(crate::runtime::builtins::canvas::CanvasObject),
}

impl ObjectHost {
    /// Whether an object carrying this host is callable, i.e. whether `typeof`
    /// answers `"function"` and a call is attempted rather than refused.
    ///
    /// This is the *single* answer. It used to be written down twice - once
    /// here for `install_builtin_metadata` and once in the interpreter for
    /// `typeof` - and the two copies had drifted in the same direction, which
    /// is how four installed constructors came to report `typeof` `"object"`.
    /// One function cannot drift from itself, so this is the one.
    pub(crate) fn is_callable(&self) -> bool {
        matches!(
            self,
            Self::NativeFunction(_)
                | Self::LiveCollection {
                    filter: CollectionFilter::AllElements,
                    ..
                }
                | Self::BoundFunction { .. }
                | Self::BoundCallable { .. }
                | Self::AutoAccessor { .. }
                | Self::CapturedStackAccessor { .. }
                | Self::UserFunction(_)
                | Self::ArrowFunction(_)
                | Self::FunctionConstructor(_)
                | Self::StringConstructor
                | Self::NumberConstructor
                | Self::BigIntConstructor
                | Self::BooleanConstructor
                | Self::DateConstructor
                | Self::SymbolConstructor
                | Self::ArrayConstructor
                | Self::RegExpConstructor
                | Self::EventConstructor
                | Self::DomConstructor
                | Self::CssStyleSheetConstructor
                | Self::DomNodeConstructor(_)
                | Self::DomParserConstructor
                | Self::RangeConstructor
                | Self::StaticRangeConstructor
                | Self::ImageConstructor
                | Self::MediaSourceConstructor
                | Self::VideoConstructor
                | Self::AudioConstructor
                | Self::Canvas(crate::runtime::builtins::canvas::CanvasObject::Constructor(
                    _
                ))
                | Self::ObjectConstructor
                | Self::PromiseConstructor
                | Self::AggregateErrorConstructor
                | Self::MutationObserverConstructor
                | Self::ResizeObserverConstructor
                | Self::UrlConstructor
                | Self::UrlSearchParamsConstructor
                | Self::XmlHttpRequestConstructor
                | Self::AbortControllerConstructor
                | Self::FormDataConstructor
                | Self::ResponseConstructor
                | Self::BlobConstructor
                | Self::WorkerConstructor
                | Self::ProxyConstructor
                | Self::ShadowRealmConstructor
                | Self::WrappedFunction(_)
                | Self::IntersectionObserverConstructor
                | Self::WeakRefConstructor
                | Self::FinalizationRegistryConstructor
                | Self::CollectionConstructor(_)
                | Self::TypedArrayConstructor(_)
                | Self::ErrorConstructor(_)
                | Self::DomExceptionConstructor
                | Self::ArrayBufferConstructor
                | Self::SharedArrayBufferConstructor
                | Self::DataViewConstructor
                | Self::TextEncoderConstructor
                | Self::TextDecoderConstructor
                | Self::PromiseSettler { .. }
                | Self::AsyncResume { .. }
                | Self::AsyncFromSyncValue { .. }
                | Self::AsyncFromSyncClose { .. }
                | Self::DisposeAwaitResume { .. }
                | Self::SuppressedErrorConstructor
                | Self::DisposableStackConstructor(_)
                | Self::TemporalConstructor(_)
                | Self::IntlConstructor(_)
        )
    }
}

/// Playback machinery of one `HTMLVideoElement` instance.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct VideoElementState {
    /// Absolute `src` of the currently queued or loaded media, when set.
    pub(super) resolved_src: Option<Url>,
    /// Id of the media transfer queued in `pending_fetch_requests` until the
    /// embedding settles it through `settle_video_fetch`.
    pub(super) load_id: Option<u64>,
    /// Bumped whenever a new load starts so stale settlements can be
    /// recognized and dropped.
    pub(super) generation: u64,
    /// Demux/decode pipeline once a media load succeeded.
    pub(super) media: Option<VideoMedia>,
    /// `play()` promises awaiting media readiness, resolved (or rejected)
    /// when the pending load settles. GC roots through `mark_host`.
    pub(super) pending_play_promises: Vec<VideoPlayPromise>,
    /// First decoder preroll is not a script-visible seek.
    pub(super) initial_seek: bool,
    /// Only the next metadata request is retained; no copy of the prefix.
    pub(super) index_probe: Option<crate::video::progressive::MetadataProbe>,
    pub(super) waiting_for_media: bool,
    pub(super) autoplay_cancelled: bool,
    pub(super) playing_task: Option<u64>,
}

/// One `play()` promise awaiting media readiness: the promise record index
/// used to settle it, and the object id the GC must keep alive until then.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct VideoPlayPromise {
    pub(super) record: usize,
    pub(super) object: ObjectId,
}

/// Shared handle to the demux/decode pipeline of a loaded video. Identity
/// (not content) equality keeps `ObjectHost` comparisons cheap.
#[derive(Clone)]
pub(crate) struct VideoMedia(std::rc::Rc<std::cell::RefCell<crate::video::VideoPipeline>>);

impl VideoMedia {
    pub(super) fn new(pipeline: crate::video::VideoPipeline) -> Self {
        Self(std::rc::Rc::new(std::cell::RefCell::new(pipeline)))
    }

    pub(super) fn from_pipeline(
        pipeline: std::rc::Rc<std::cell::RefCell<crate::video::VideoPipeline>>,
    ) -> Self {
        Self(pipeline)
    }

    /// Access the underlying pipeline.
    #[must_use]
    pub fn pipeline(&self) -> &std::rc::Rc<std::cell::RefCell<crate::video::VideoPipeline>> {
        &self.0
    }
}

impl fmt::Debug for VideoMedia {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("VideoMedia")
            .field(&self.0.borrow().track().info)
            .finish()
    }
}

impl PartialEq for VideoMedia {
    fn eq(&self, other: &Self) -> bool {
        std::rc::Rc::ptr_eq(&self.0, &other.0)
    }
}

/// Mutable request state of one `XMLHttpRequest` instance. The classic
/// subset keeps the request line, caller headers, and the settle-time
/// response; script-visible fields (`readyState`, `status`, ...) are plain
/// properties the completion path updates.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct XmlHttpRequestState {
    /// Uppercased request method. Empty means `open()` has not run yet.
    pub(super) method: String,
    /// Absolute request URL resolved against the document base at `open()`.
    pub(super) url: String,
    /// Headers accumulated by `setRequestHeader()` before `send()`.
    pub(super) headers: Vec<(String, String)>,
    /// `false` only when `open()` received an explicit falsy async flag;
    /// synchronous sends are rejected.
    pub(super) async_request: bool,
    /// `true` once `send()` queued the network request.
    pub(super) sent: bool,
    /// Response captured when the embedding settles the transfer.
    pub(super) response: Option<XhrResponse>,
}

/// Settle-time response state of one `XMLHttpRequest` instance.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct XhrResponse {
    pub(super) status: u16,
    pub(super) status_text: String,
    pub(super) headers: Vec<(String, String)>,
    /// Body decoded lossily as UTF-8.
    pub(super) body: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "the flags mirror MutationObserverInit's independent boolean options"
)]
pub(crate) struct MutationWatch {
    pub target: NodeId,
    pub subtree: bool,
    pub child_list: bool,
    pub attributes: bool,
    pub character_data: bool,
}

/// One `ResizeObserver` observation: the target and the border-box geometry
/// last queued for it. The geometry is the baseline a later layout pass is
/// compared against, which is what keeps an unchanged pass from notifying.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ResizeWatch {
    pub target: NodeId,
    pub rect: ElementRect,
}

/// Constructors used by bootstrap and by the surface modules that add objects.
impl JsObject {
    /// An ordinary object of `prototype` carrying `host`.
    pub(crate) fn with_host(prototype: Option<ObjectId>, host: ObjectHost) -> Self {
        Self {
            prototype,
            host,
            ..Self::default()
        }
    }
}

/// A named property uses a static key for common names and an immutable
/// shared key for runtime text. Borrowing a string for lookup never allocates.
#[derive(Clone, Debug)]
pub(crate) enum PropertyNameKey {
    Static(&'static str),
    Shared(Arc<str>),
}

impl PropertyNameKey {
    #[must_use]
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Static(name) => name,
            Self::Shared(name) => name,
        }
    }
}

fn common_property_name(name: &str) -> Option<&'static str> {
    Some(match name {
        "length" => "length",
        "name" => "name",
        "prototype" => "prototype",
        "callee" => "callee",
        "arguments" => "arguments",
        "caller" => "caller",
        "constructor" => "constructor",
        "toString" => "toString",
        "valueOf" => "valueOf",
        "hasOwnProperty" => "hasOwnProperty",
        "isPrototypeOf" => "isPrototypeOf",
        "propertyIsEnumerable" => "propertyIsEnumerable",
        "__proto__" => "__proto__",
        "message" => "message",
        "stack" => "stack",
        "then" => "then",
        "resolve" => "resolve",
        "reject" => "reject",
        "next" => "next",
        "done" => "done",
        "value" => "value",
        "return" => "return",
        "throw" => "throw",
        "default" => "default",
        "undefined" => "undefined",
        "null" => "null",
        "true" => "true",
        "false" => "false",
        "configurable" => "configurable",
        "enumerable" => "enumerable",
        "writable" => "writable",
        "get" => "get",
        "set" => "set",
        "type" => "type",
        "target" => "target",
        "currentTarget" => "currentTarget",
        "detail" => "detail",
        "id" => "id",
        "src" => "src",
        "href" => "href",
        _ => return None,
    })
}

impl From<&str> for PropertyNameKey {
    fn from(name: &str) -> Self {
        if let Some(static_name) = common_property_name(name) {
            return Self::Static(static_name);
        }
        Self::Shared(Arc::from(name))
    }
}

impl From<String> for PropertyNameKey {
    fn from(name: String) -> Self {
        if let Some(static_name) = common_property_name(&name) {
            return Self::Static(static_name);
        }
        Self::Shared(Arc::from(name))
    }
}

impl std::borrow::Borrow<str> for PropertyNameKey {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for PropertyNameKey {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for PropertyNameKey {}

impl Hash for PropertyNameKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

/// An object stored in a realm. Host identity is intentionally private: DOM
/// wrappers can only be created by the binding layer.
#[derive(Clone, Debug)]
pub struct JsObject {
    pub(crate) properties: PropertyMap,
    /// Dense element storage for Array exotic objects. Canonical array indices
    /// below [`MAX_DENSE_ELEMENTS`] live here rather than in `properties`, so
    /// an array loop reads and writes elements without allocating a decimal
    /// key String or paying a `BTreeMap` lookup for every access. `None` is a
    /// hole; sparse indices at or above the cap stay in `properties` as plain
    /// canonical-index keys.
    elements: Vec<Option<DenseElement>>,
    /// Symbol-keyed properties, keyed by symbol id with the owning symbol
    /// kept alongside so descriptions survive (`getOwnPropertySymbols`).
    symbols: IdMap<(JsSymbol, PropertyDescriptor)>,
    prototype: Option<ObjectId>,
    pub(crate) host: ObjectHost,
    /// `Object.preventExtensions` and friends; every object starts extensible.
    extensible: bool,
    /// The own prototype slot is present but has never been read or replaced.
    deferred_function_prototype: bool,
    /// Own private field values, keyed by the class-unique private-name id.
    /// Presence is the brand check for `#field in object`.
    private_fields: IdMap<JsValue>,
    /// Private methods and accessors installed on this object (class
    /// prototypes and constructors). Instance lookup walks the prototype
    /// chain, mirroring how private methods are reachable from derived code.
    private_methods: IdMap<PropertyDescriptor>,
    /// The realm this object was created in: its [[Realm]] slot for a function,
    /// which is the realm a call of the function runs in (ECMA-262 9.3.3).
    realm: RealmId,
}

impl Default for JsObject {
    fn default() -> Self {
        Self {
            properties: PropertyMap::default(),
            elements: Vec::new(),
            symbols: IdMap::default(),
            prototype: None,
            host: ObjectHost::default(),
            extensible: true,
            deferred_function_prototype: false,
            private_fields: IdMap::default(),
            private_methods: IdMap::default(),
            realm: RealmId::default(),
        }
    }
}

impl JsObject {
    #[must_use]
    pub fn own_property(&self, key: &str) -> Option<&PropertyDescriptor> {
        self.properties.get(key)
    }

    #[must_use]
    pub fn prototype(&self) -> Option<ObjectId> {
        self.prototype
    }

    /// Trace all strong references directly into the collector's marking
    /// worklist. Accessors hold getter and setter references instead of data.
    pub(crate) fn visit_property_object_references(&self, mut visit: impl FnMut(ObjectId)) {
        fn visit_descriptor(property: &PropertyDescriptor, visit: &mut impl FnMut(ObjectId)) {
            if property.is_accessor() {
                if let Some(id) = property.getter {
                    visit(id);
                }
                if let Some(id) = property.setter {
                    visit(id);
                }
            } else if let JsValue::Object(id) = property.value {
                visit(id);
            }
        }
        for (_, property) in &self.properties {
            visit_descriptor(property, &mut visit);
        }
        for element in self.elements.iter().flatten() {
            match element {
                DenseElement::Value(JsValue::Object(id)) => visit(*id),
                DenseElement::Value(_) => {}
                DenseElement::Detailed(property) => visit_descriptor(property, &mut visit),
            }
        }
        self.symbols
            .visit(|(_, property)| visit_descriptor(property, &mut visit));
        self.private_methods
            .visit(|property| visit_descriptor(property, &mut visit));
        self.private_fields.visit(|value| {
            if let JsValue::Object(id) = value {
                visit(*id);
            }
        });
    }

    /// Define (or overwrite) an own private field value.
    pub(crate) fn set_private_field(&mut self, id: u64, value: JsValue) {
        self.private_fields.insert(id, value);
    }

    #[must_use]
    pub(crate) fn private_field(&self, id: u64) -> Option<&JsValue> {
        self.private_fields.get(id)
    }

    #[must_use]
    pub(crate) fn has_private_field(&self, id: u64) -> bool {
        self.private_fields.get(id).is_some()
    }

    pub(crate) fn define_private_method(&mut self, id: u64, descriptor: PropertyDescriptor) {
        self.private_methods.insert(id, descriptor);
    }

    #[must_use]
    pub(crate) fn private_method(&self, id: u64) -> Option<&PropertyDescriptor> {
        self.private_methods.get(id)
    }
}

/// Identity of one realm (ECMA-262 9.3) on an agent's heap. `RealmId(0)` is the
/// page's realm.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RealmId(pub(crate) usize);

/// Bounded parsed-rule snapshot for the last directly backed CSSOM sheet.
#[derive(Debug)]
pub(crate) struct CssomRuleCache {
    pub(crate) owner: NodeId,
    pub(crate) source: String,
    pub(crate) rules: Arc<Vec<String>>,
}

/// The objects a realm's global environment and intrinsics name, held in one
/// record per realm. Every realm of an agent shares the one object heap in
/// [`Realm`], so an object created in one realm can be used from another.
#[derive(Debug)]
pub struct RealmRecord {
    global: ObjectId,
    document: ObjectId,
    /// The browsing context’s unforgeable Location identity, not a script-writable binding.
    window_location: Option<ObjectId>,
    window_parent: ObjectId,
    /// DOM's legacy Window current event, independent of any script-replaced
    /// public `event` attribute.
    current_window_event: Option<ObjectId>,
    object_prototype: ObjectId,
    /// `%Error.prototype%`, the home object the `stack` setter checks against
    /// (the error-stack-accessor proposal's
    /// `SetterThatIgnoresPrototypeProperties`).
    error_prototype: ObjectId,
    /// The realm's original native-error prototypes, indexed by `ErrorKind`.
    error_prototypes: [ObjectId; ErrorKind::ALL.len()],
    function_prototype: ObjectId,
    /// One `WebIDL` getter per realm; Event instances expose it as an own
    /// non-configurable accessor rather than a script-writable data property.
    event_is_trusted_getter: ObjectId,
    /// `%ThrowTypeError%` (ECMA-262 10.2.4.1), the getter and setter of an
    /// unmapped arguments object's `callee`.
    throw_type_error: ObjectId,
    array_prototype: ObjectId,
    /// ECMA-262 `[[TemplateMap]]`. Weak parse-node handles keep the address
    /// unique while allowing unreachable eval/function syntax to be reclaimed.
    template_objects: BTreeMap<usize, (Weak<()>, ObjectId)>,
    /// `%Array.prototype.values%`, the function an arguments object's
    /// `@@iterator` is (`CreateMappedArgumentsObject` and
    /// `CreateUnmappedArgumentsObject`).
    array_prototype_values: ObjectId,
    string_prototype: ObjectId,
    number_primitive_prototype: ObjectId,
    boolean_primitive_prototype: ObjectId,
    regexp_prototype: ObjectId,
    regexp_constructor: ObjectId,
    date_prototype: ObjectId,
    array_buffer_prototype: ObjectId,
    uint8_array_prototype: ObjectId,
    shared_array_buffer_prototype: ObjectId,
    data_view_prototype: ObjectId,
    symbol_prototype: ObjectId,
    /// `%BigInt.prototype%`, the prototype of every `BigInt` wrapper.
    bigint_prototype: ObjectId,
    /// `%Promise%`, the intrinsic constructor `SpeciesConstructor` falls back to.
    promise_constructor: ObjectId,
    promise_prototype: ObjectId,
    /// `%Map.prototype%`, the prototype `Map.groupBy` creates its result with.
    map_prototype: ObjectId,
    collection_prototypes: [ObjectId; 4],
    weak_ref_prototype: ObjectId,
    finalization_registry_prototype: ObjectId,
    aggregate_error_prototype: ObjectId,
    element_prototype: ObjectId,
    /// The prototype of every DOM interface, by interface name.
    dom_prototypes: BTreeMap<&'static str, ObjectId>,
    /// `%IteratorPrototype%` carrying the iterator-helper methods.
    iterator_prototype: ObjectId,
    iterator_constructor: ObjectId,
    array_iterator_prototype: ObjectId,
    source_iterator_prototypes: [ObjectId; 4],
    /// `%RegExpStringIteratorPrototype%`: the `next` of `matchAll`'s iterator.
    regexp_string_iterator_prototype: ObjectId,
    /// `%GeneratorPrototype%`: `next`, `return` and `throw` of every generator.
    generator_prototype: ObjectId,
    generator_function_prototype: ObjectId,
    async_function_prototype: ObjectId,
    /// `%AsyncGeneratorPrototype%` (ECMA-262 27.6.1).
    async_generator_prototype: ObjectId,
    /// `%AsyncGeneratorFunction.prototype%` (ECMA-262 27.7.1): the prototype of
    /// every async generator function.
    async_generator_function_prototype: ObjectId,
    /// `%AsyncFromSyncIteratorPrototype%` (ECMA-262 27.1.4).
    async_from_sync_iterator_prototype: ObjectId,
    /// `%Storage.prototype%` shared by `localStorage` and `sessionStorage`.
    storage_prototype: ObjectId,
    /// `%DisposableStack.prototype%`, `%AsyncDisposableStack.prototype%` and
    /// `%SuppressedError.prototype%`: the intrinsics `move` and disposal create
    /// instances from, whatever `this` or `new.target` is.
    disposable_stack_prototype: ObjectId,
    async_disposable_stack_prototype: ObjectId,
    suppressed_error_prototype: ObjectId,
    /// `%ShadowRealm.prototype%` (`ShadowRealm` proposal), the prototype of every `ShadowRealm`.
    pub(crate) shadow_realm_prototype: ObjectId,
    /// `%Temporal.<class>.prototype%` for each class that has instances. The
    /// intrinsics are rooted in `gc_identity_roots`, like the stack prototypes.
    pub(crate) temporal_prototypes: BTreeMap<TemporalKind, ObjectId>,
    /// `%Intl.<class>.prototype%` and the two internal Segments prototypes.
    pub(crate) intl_prototypes: BTreeMap<IntlKind, ObjectId>,
    /// Realm-specific intrinsic constructors required by Chain/Unwrap, even
    /// when script overwrites the Intl namespace or prototype.constructor.
    pub(crate) intl_legacy_constructors: BTreeMap<IntlKind, ObjectId>,
    /// The normative optional Intl fallback symbol is unique per realm.
    /// Created lazily on first use; its identity is never exposed by a
    /// registry or shared across realms.
    pub(crate) intl_fallback_symbol: Option<JsSymbol>,
    /// `%MediaQueryList.prototype%`. Root it explicitly: a script that drops
    /// every reference to a list still gets a live list that must keep
    /// evaluating, so the prototype outlives the lists too.
    media_query_list_prototype: ObjectId,
    /// `%IteratorHelperPrototype%` shared by helper result objects.
    iterator_helper_prototype: ObjectId,
    /// `%WrapForValidIteratorPrototype%`: the prototype of `Iterator.from` wrappers.
    iterator_wrap_prototype: ObjectId,
    node_wrappers: BTreeMap<NodeId, ObjectId>,
    /// The `DOMImplementation` of each document, made when the document's
    /// `implementation` is first read, so each document has one.
    implementation_wrappers: BTreeMap<NodeId, ObjectId>,
    /// The `Selection` of each document, made when `getSelection` first
    /// returns it, so every call returns the same object (Selection API).
    selection_wrappers: BTreeMap<NodeId, ObjectId>,
    /// The wrapper of each range. `getRangeAt(0)` returns the selection's
    /// range again and again, so the wrapper has to keep its identity.
    range_wrappers: BTreeMap<RangeId, ObjectId>,
    class_list_wrappers: BTreeMap<NodeId, ObjectId>,
    style_declaration_wrappers: BTreeMap<NodeId, ObjectId>,
    /// One read-only computed declaration per `(element, pseudo-element)`.
    computed_style_declaration_wrappers: BTreeMap<(NodeId, ComputedPseudo), ObjectId>,
    /// One `CSSStyleSheet` per `<style>`/`<link>` owner (CSSOM §6.4).
    style_sheet_wrappers: BTreeMap<NodeId, ObjectId>,
    /// One `CSSRuleList` per style element, so repeated reads return the same
    /// live list (CSSOM §6.7).
    css_rule_list_wrappers: BTreeMap<NodeId, ObjectId>,
    /// One `CSSRule` per `(owner, index)`, stable while read repeatedly.
    css_rule_wrappers: BTreeMap<(NodeId, usize), ObjectId>,
    /// `document.styleSheets`, one `StyleSheetList` per document.
    document_style_sheet_wrappers: BTreeMap<NodeId, ObjectId>,
    /// CSSOM rules inserted into a sheet whose owner text is not in the DOM
    /// (a `<link rel=stylesheet>` loaded from the network). Rules of a
    /// `<style>` element live in the element's text instead, so the cascade
    /// and the CSSOM cannot disagree.
    pub(crate) css_rule_overrides: BTreeMap<NodeId, Vec<String>>,
    pub(crate) cssom_rule_cache: Option<CssomRuleCache>,
    dataset_wrappers: BTreeMap<NodeId, ObjectId>,
    /// The `childNodes` `NodeList` of each node: one object per node (DOM §4.4).
    child_node_list_wrappers: BTreeMap<NodeId, ObjectId>,
    /// The `children` `HTMLCollection` of each node: one object per node (DOM §4.2.6).
    child_collection_wrappers: BTreeMap<NodeId, ObjectId>,
    /// The `elements` collection of each form and fieldset: one object per owner
    /// (HTML §4.10.3, §4.10.4), because the attribute returns the same object.
    form_controls_wrappers: BTreeMap<NodeId, ObjectId>,
    /// The `forms` collection of each document: one object per document (HTML §3.1.5).
    document_forms_wrappers: BTreeMap<NodeId, ObjectId>,
    document_all_wrappers: BTreeMap<NodeId, ObjectId>,
}

/// The objects that the browser host's globals contribute to a realm's record.
/// A realm without the host globals (one from `CreateRealm`) gets inert
/// placeholders that no script can reach.
struct HostIntrinsics {
    window_location: Option<ObjectId>,
    element_prototype: ObjectId,
    dom_prototypes: BTreeMap<&'static str, ObjectId>,
    storage_prototype: ObjectId,
    media_query_list_prototype: ObjectId,
}

impl HostIntrinsics {
    fn placeholders(objects: &mut ObjectSlots, object_prototype: ObjectId) -> Self {
        let mut placeholder = || {
            let id = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(object_prototype),
                ..JsObject::default()
            });
            id
        };
        Self {
            window_location: None,
            element_prototype: placeholder(),
            dom_prototypes: BTreeMap::new(),
            storage_prototype: placeholder(),
            media_query_list_prototype: placeholder(),
        }
    }
}

/// Recycle storage, never object identities. All accesses, including GC
/// marking and host callbacks, validate the generation before following an
/// ID. A stale handle cannot retain, read, or overwrite a subsequent owner.
#[derive(Debug, Default)]
pub(crate) struct ObjectArena {
    slots: ObjectSlots,
    identities: Vec<ObjectId>,
    free: Vec<ObjectId>,
    retired: usize,
}

impl ObjectArena {
    const VACANT: ObjectId = ObjectId(usize::MAX);

    fn finish_bootstrap(&mut self) {
        assert!(self.slots.len() < ObjectId::STRIDE);
        self.identities
            .extend((self.identities.len()..self.slots.len()).map(ObjectId));
    }

    fn allocate(&mut self, object: JsObject) -> ObjectId {
        let html_dda = matches!(
            object.host,
            ObjectHost::LiveCollection {
                filter: CollectionFilter::AllElements,
                ..
            }
        );
        if let Some(free_id) = self.free.pop() {
            let id = free_id.with_html_dda(html_dda);
            let slot = id.slot();
            self.identities[slot] = id;
            self.slots[slot] = object;
            id
        } else {
            let base = ObjectId(self.slots.len());
            assert!(base.0 < ObjectId::STRIDE - 1);
            let id = base.with_html_dda(html_dda);
            self.slots.push(object);
            self.identities.push(id);
            id
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }

    #[inline]
    pub(crate) fn live_slot(&self, id: ObjectId) -> Option<usize> {
        let slot = id.slot();
        (id != Self::VACANT && *self.identities.get(slot)? == id).then_some(slot)
    }

    #[inline]
    pub(crate) fn get(&self, raw: usize) -> Option<&JsObject> {
        self.slots.get(self.live_slot(ObjectId(raw))?)
    }

    #[inline]
    fn get_mut(&mut self, raw: usize) -> Option<&mut JsObject> {
        let slot = self.live_slot(ObjectId(raw))?;
        self.slots.get_mut(slot)
    }

    #[cfg(test)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = (ObjectId, &JsObject)> {
        self.identities
            .iter()
            .copied()
            .zip(self.slots.iter_from(0))
            .filter(|(id, _)| *id != Self::VACANT)
    }

    fn sweep(
        &mut self,
        marked: &[bool],
        mut release_function: impl FnMut(usize),
        mut release_regex: impl FnMut(usize),
    ) -> usize {
        debug_assert_eq!(marked.len(), self.slots.len());
        let mut swept = 0;
        for (slot, alive) in marked.iter().enumerate().rev() {
            let id = self.identities[slot];
            if *alive || id == Self::VACANT {
                continue;
            }
            match self.slots[slot].host {
                ObjectHost::UserFunction(index) | ObjectHost::ArrowFunction(index) => {
                    release_function(index);
                }
                ObjectHost::RegExp(index) => release_regex(index),
                _ => {}
            }
            self.slots[slot] = JsObject::default();
            self.identities[slot] = Self::VACANT;
            // Never wrap a generation, even on targets with a smaller usize.
            if let Some(next) = id.with_html_dda(false).0.checked_add(ObjectId::STRIDE)
                && next < ObjectId::HTML_DDA
            {
                self.free.push(ObjectId(next));
            } else {
                self.retired += 1;
            }
            swept += 1;
        }
        swept
    }
}

impl std::ops::Index<usize> for ObjectArena {
    type Output = JsObject;

    fn index(&self, raw: usize) -> &JsObject {
        self.get(raw).expect("live object identity")
    }
}

impl std::ops::IndexMut<usize> for ObjectArena {
    fn index_mut(&mut self, raw: usize) -> &mut JsObject {
        self.get_mut(raw).expect("live object identity")
    }
}

/// The object heap of an agent together with its realms. Realm-specific state
/// lives in a [`RealmRecord`]; the current realm (the one the running
/// execution context uses, ECMA-262 9.4) is reached through `Deref`, so the
/// intrinsics read the same way whichever realm is current.
#[derive(Debug)]
pub struct Realm {
    objects: ObjectArena,
    /// The export tables of the module namespace objects, indexed by `ObjectHost::ModuleNamespace`.
    module_namespaces: Vec<ModuleNamespaceExports>,
    /// How many of `module_namespaces` are deferred namespaces (`import defer`).
    deferred_namespaces: usize,
    /// How many live object slots hold a Proxy. Zero means a prototype-chain
    /// read cannot meet a proxy, so the extra proxy walk is skipped.
    proxy_objects: usize,
    /// Number of typed-array view objects allocated. Zero means no prototype
    /// chain can hold an integer-indexed exotic object, skipping the
    /// inherited-index walk on every ordinary property write.
    typed_array_objects: usize,
    /// Set once any object other than an ordinary Array (or Array.prototype
    /// itself) can carry a canonical-index property, or an Array is given a
    /// non-default prototype. Dense element fast paths skip inherited-index
    /// checks only while this is clear.
    numeric_prototype_risk: bool,
    /// Every realm of this agent, indexed by [`RealmId`].
    realms: Vec<RealmRecord>,
    current: RealmId,
}

impl std::ops::Deref for Realm {
    type Target = RealmRecord;

    fn deref(&self) -> &RealmRecord {
        &self.realms[self.current.0]
    }
}

impl std::ops::DerefMut for Realm {
    fn deref_mut(&mut self) -> &mut RealmRecord {
        &mut self.realms[self.current.0]
    }
}

impl Realm {
    /// Makes `realm` the current realm and returns the one that was current.
    pub(crate) fn enter_realm(&mut self, realm: RealmId) -> RealmId {
        std::mem::replace(&mut self.current, realm)
    }

    /// The current realm.
    pub(crate) fn current_realm(&self) -> RealmId {
        self.current
    }

    /// The [[Realm]] of an object: the realm it was created in (ECMA-262 9.1.x
    /// `[[Realm]]` slots). It selects the intrinsics a call of the object runs
    /// with.
    pub(crate) fn object_realm(&self, object: ObjectId) -> RealmId {
        self.objects
            .get(object.0)
            .map_or(self.current, |object| object.realm)
    }

    /// The record of `realm`, for intrinsics of a realm that is not current.
    pub(crate) fn record(&self, realm: RealmId) -> &RealmRecord {
        &self.realms[realm.0]
    }

    /// Allocates a wrapped function (`ShadowRealm` proposal, `WrappedFunctionCreate`)
    /// whose [[Realm]] is `realm`, so its prototype is that realm's
    /// `%Function.prototype%`.
    pub(crate) fn create_wrapped_function(&mut self, realm: RealmId, target: ObjectId) -> ObjectId {
        let prototype = self.realms[realm.0].function_prototype;
        self.objects.allocate(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::WrappedFunction(target),
            realm,
            ..JsObject::default()
        })
    }

    #[allow(
        clippy::too_many_lines,
        reason = "bootstrap installs every builtin in one explicit sequence"
    )]
    /// Builds the page's realm: its heap, intrinsics and global object, with
    /// the browser host's globals (ECMA-262 9.3, HTML, CSSOM).
    pub(crate) fn bootstrap(document_node: NodeId, document_url: &Url) -> Self {
        let mut objects = ObjectSlots::default();
        let record = Self::install_intrinsics(&mut objects, Some((document_node, document_url)));
        let mut objects = ObjectArena {
            slots: objects,
            ..ObjectArena::default()
        };
        objects.finish_bootstrap();
        let mut realm = Self {
            objects,
            module_namespaces: Vec::new(),
            deferred_namespaces: 0,
            proxy_objects: 0,
            typed_array_objects: 0,
            numeric_prototype_risk: false,
            realms: vec![record],
            current: RealmId(0),
        };
        realm.install_temporal();
        realm.install_intl();
        realm
    }

    /// `CreateRealm()` (ECMA-262 9.3.1) on this heap: a realm with the
    /// ECMAScript intrinsics and a global object that carries only the
    /// ECMAScript globals (`SetDefaultGlobalBindings`), so no page state is
    /// reachable from it. The new realm is current while its Temporal namespace
    /// is built; the previous current realm is restored afterwards.
    pub(crate) fn create_realm(&mut self) -> RealmId {
        let id = RealmId(self.realms.len());
        let base = self.objects.len();
        let record = Self::install_intrinsics(&mut self.objects.slots, None);
        for object in self.objects.slots.iter_mut_from(base) {
            object.realm = id;
        }
        self.objects.finish_bootstrap();
        self.realms.push(record);
        let previous = self.enter_realm(id);
        self.install_temporal();
        self.install_intl();
        self.enter_realm(previous);
        id
    }

    /// The realm of a dedicated worker: `CreateRealm()` plus the worker-global
    /// APIs (`self`, `postMessage`, `importScripts`, timers, fetch, ...). It has
    /// no `window`, `document`, or page-realm global, and shares this heap so
    /// structured clones can move through the runtime's existing algorithm.
    pub(crate) fn create_worker_realm(&mut self, url: &Url, name: &str) -> RealmId {
        let id = RealmId(self.realms.len());
        let base = self.objects.len();
        let record = Self::install_intrinsics(&mut self.objects.slots, None);
        for object in self.objects.slots.iter_mut_from(base) {
            object.realm = id;
        }
        self.objects.finish_bootstrap();
        // `install_intrinsics` leaves the ECMAScript globals alone for a realm
        // without a document. The worker host globals need the same prototypes
        // those installers would find in a page.
        let global = record.global;
        let object_prototype = record.object_prototype;
        let function_prototype = record.function_prototype;
        let error_prototype = record.error_prototype;
        Self::install_worker_globals(
            &mut self.objects.slots,
            global,
            object_prototype,
            function_prototype,
            error_prototype,
            record.array_prototype,
            url,
            name,
        );
        for object in self.objects.slots.iter_mut_from(base) {
            object.realm = id;
        }
        self.objects.finish_bootstrap();
        self.realms.push(record);
        let previous = self.enter_realm(id);
        self.install_temporal();
        self.install_intl();
        self.enter_realm(previous);
        id
    }

    /// The realm of a browsing context: `CreateRealm()` plus the host globals
    /// (`window`, `document`, `location`, ...) bound to `document_node` and
    /// `document_url`. It shares this heap, so its objects and the page's
    /// objects can name each other directly.
    pub(crate) fn create_document_realm(
        &mut self,
        document_node: NodeId,
        document_url: &Url,
    ) -> RealmId {
        let id = RealmId(self.realms.len());
        let base = self.objects.len();
        let record =
            Self::install_intrinsics(&mut self.objects.slots, Some((document_node, document_url)));
        for object in self.objects.slots.iter_mut_from(base) {
            object.realm = id;
        }
        self.objects.finish_bootstrap();
        self.realms.push(record);
        let previous = self.enter_realm(id);
        self.install_temporal();
        self.install_intl();
        self.enter_realm(previous);
        id
    }

    /// The global object of `realm`, whichever realm is current.
    pub(crate) fn global_of(&self, realm: RealmId) -> ObjectId {
        self.realms[realm.0].global
    }

    /// The document object of `realm`, whichever realm is current.
    pub(crate) fn document_of(&self, realm: RealmId) -> ObjectId {
        self.realms[realm.0].document
    }

    pub(crate) fn window_location_of(&self, realm: RealmId) -> Option<ObjectId> {
        self.realms[realm.0].window_location
    }

    pub(crate) fn window_parent_of(&self, realm: RealmId) -> ObjectId {
        self.realms[realm.0].window_parent
    }

    pub(crate) fn window_location(&self) -> Option<ObjectId> {
        self.window_location
    }

    /// Points the `parent`, `top` and `frameElement` globals of a browsing
    /// context at its embedding. `install_host_globals` gives every new realm
    /// itself for all three, which is right only for a top-level window.
    pub(crate) fn set_frame_relations(
        &mut self,
        realm: RealmId,
        parent: ObjectId,
        top: ObjectId,
        frame_element: JsValue,
    ) {
        let global = self.realms[realm.0].global;
        self.realms[realm.0].window_parent = parent;
        for (name, value) in [
            ("top", JsValue::Object(top)),
            ("frameElement", frame_element),
        ] {
            self.objects[global.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value,
                    writable: false,
                    enumerable: true,
                    configurable: false,
                },
            );
        }
    }

    /// Installs the intrinsics and global object of one realm into `objects`.
    /// `host` is the document and URL a realm's host globals are bound to: the
    /// page's, or a browsing context's, and `None` for a plain `CreateRealm`.
    #[allow(
        clippy::too_many_lines,
        reason = "bootstrap installs every builtin in one explicit sequence"
    )]
    fn install_intrinsics(objects: &mut ObjectSlots, host: Option<(NodeId, &Url)>) -> RealmRecord {
        let base = objects.len();
        let global = ObjectId(base);
        objects.push(JsObject::default());
        let document = ObjectId(objects.len());
        objects.push(JsObject {
            host: host.map_or(ObjectHost::Ordinary, |(node, _)| ObjectHost::Document(node)),
            ..JsObject::default()
        });
        for (name, value) in [
            ("NaN", JsValue::Number(f64::NAN)),
            ("Infinity", JsValue::Number(f64::INFINITY)),
            ("undefined", JsValue::Undefined),
        ] {
            objects[global.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value,
                    writable: false,
                    enumerable: false,
                    configurable: false,
                },
            );
        }
        // ECMA-262 19.1: `globalThis` is a writable, configurable data property.
        objects[global.0].properties.insert(
            "globalThis",
            PropertyDescriptor::builtin(JsValue::Object(global)),
        );
        let object_prototype = Self::install_object(objects, global);
        let (function_prototype, throw_type_error) =
            Self::install_function(objects, global, object_prototype);
        let event_is_trusted_getter = Self::install_native_method(
            objects,
            function_prototype,
            NativeFunction::EventGetIsTrusted,
            0.0,
        );
        objects[event_is_trusted_getter.0].properties.insert(
            "name",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::String("get isTrusted".into()),
                writable: false,
                enumerable: false,
                configurable: true,
            },
        );
        // §20.1.1: `Object` is a built-in function, so its [[Prototype]] is
        // `%Function.prototype%`; the constructor exists only once `install_object` ran.
        if let Some(JsValue::Object(object_constructor)) = objects[global.0]
            .properties
            .get("Object")
            .map(|descriptor| descriptor.value.clone())
        {
            objects[object_constructor.0].prototype = Some(function_prototype);
        }
        let error_prototypes =
            Self::install_errors(objects, global, object_prototype, function_prototype);
        let error_prototype = error_prototypes[ErrorKind::Error as usize];
        let string_prototype =
            Self::install_string(objects, global, object_prototype, function_prototype);
        let (regexp_constructor, regexp_prototype) =
            Self::install_regexp(objects, global, object_prototype, function_prototype);

        let number_primitive_prototype =
            Self::install_number(objects, global, object_prototype, function_prototype);
        let boolean_primitive_prototype =
            Self::install_boolean(objects, global, object_prototype, function_prototype);
        let date_prototype =
            Self::install_date(objects, global, object_prototype, function_prototype);
        let symbol_prototype =
            Self::install_symbol(objects, global, object_prototype, function_prototype);
        let bigint_prototype =
            Self::install_bigint(objects, global, object_prototype, function_prototype);
        Self::install_math(objects, global, object_prototype);
        let (promise_constructor, promise_prototype, aggregate_error_prototype) =
            Self::install_promise(
                objects,
                global,
                object_prototype,
                function_prototype,
                error_prototype,
            );
        let suppressed_error_prototype =
            Self::install_suppressed_error(objects, global, function_prototype, error_prototype);
        let shadow_realm_prototype =
            Self::install_shadow_realm(objects, global, object_prototype, function_prototype);
        let disposable_stack_prototype = Self::install_disposable_stack(
            objects,
            global,
            object_prototype,
            function_prototype,
            DisposeStackKind::Sync,
        );
        let async_disposable_stack_prototype = Self::install_disposable_stack(
            objects,
            global,
            object_prototype,
            function_prototype,
            DisposeStackKind::Async,
        );
        let (array_prototype, array_prototype_values) =
            Self::install_array(objects, global, object_prototype, function_prototype);
        let (
            iterator_prototype,
            iterator_helper_prototype,
            iterator_wrap_prototype,
            iterator_constructor,
        ) = Self::install_iterator(objects, global, object_prototype, function_prototype);
        let array_iterator_prototype = Self::install_concrete_iterator(
            objects,
            iterator_prototype,
            function_prototype,
            NativeFunction::ArrayIteratorNext,
            "Array Iterator",
        );
        let source_iterator_prototypes = SourceIteratorKind::ALL.map(|kind| {
            Self::install_concrete_iterator(
                objects,
                iterator_prototype,
                function_prototype,
                NativeFunction::IteratorHostNext(kind),
                kind.tag(),
            )
        });
        let regexp_string_iterator_prototype =
            Self::install_regexp_string_iterator(objects, iterator_prototype, function_prototype);
        let generator_prototype =
            Self::install_generator(objects, function_prototype, iterator_prototype);
        let (async_generator_prototype, async_from_sync_iterator_prototype) =
            Self::install_async_iteration(objects, object_prototype, function_prototype);
        let generator_function_prototype = Self::install_dynamic_function_kind(
            objects,
            global,
            function_prototype,
            FunctionKind::Generator,
            Some(generator_prototype),
        );
        let async_function_prototype = Self::install_dynamic_function_kind(
            objects,
            global,
            function_prototype,
            FunctionKind::Async,
            None,
        );
        let async_generator_function_prototype = Self::install_dynamic_function_kind(
            objects,
            global,
            function_prototype,
            FunctionKind::AsyncGenerator,
            Some(async_generator_prototype),
        );
        let collection_prototypes =
            Self::install_collections(objects, global, object_prototype, function_prototype);
        let map_prototype = collection_prototypes[0];
        let weak_ref_prototype =
            Self::install_weak_ref(objects, global, object_prototype, function_prototype);
        let finalization_registry_prototype = Self::install_finalization_registry(
            objects,
            global,
            object_prototype,
            function_prototype,
        );
        let uint8_array_prototype = Self::install_typed_arrays(
            objects,
            global,
            object_prototype,
            function_prototype,
            array_prototype,
        );
        let (array_buffer_prototype, shared_array_buffer_prototype, data_view_prototype) =
            Self::install_binary_data(objects, global, object_prototype, function_prototype);
        Self::install_atomics(objects, global, object_prototype, function_prototype);
        Self::install_json(objects, global, object_prototype, function_prototype);
        Self::install_proxy_reflect(objects, global, object_prototype, function_prototype);
        for (name, function) in [
            ("parseInt", NativeFunction::GlobalParseInt),
            ("parseFloat", NativeFunction::GlobalParseFloat),
            ("isNaN", NativeFunction::GlobalIsNaN),
            ("isFinite", NativeFunction::GlobalIsFinite),
            ("encodeURI", NativeFunction::GlobalEncodeURI),
            (
                "encodeURIComponent",
                NativeFunction::GlobalEncodeURIComponent,
            ),
            ("decodeURI", NativeFunction::GlobalDecodeURI),
            (
                "decodeURIComponent",
                NativeFunction::GlobalDecodeURIComponent,
            ),
            ("escape", NativeFunction::GlobalEscape),
            ("unescape", NativeFunction::GlobalUnescape),
            ("eval", NativeFunction::GlobalEval),
        ] {
            Self::define_global_function(objects, global, name, function);
        }
        let host_intrinsics = match host {
            Some((_, document_url)) => Self::install_host_globals(
                objects,
                global,
                document,
                object_prototype,
                function_prototype,
                error_prototype,
                array_prototype,
                document_url,
            ),
            None => HostIntrinsics::placeholders(objects, object_prototype),
        };
        let HostIntrinsics {
            window_location,
            element_prototype,
            dom_prototypes,
            storage_prototype,
            media_query_list_prototype,
        } = host_intrinsics;
        // Every callable native object inherits Function.prototype.  A number
        // of older installers predate the shared function prototype and left
        // their methods as prototype-less host objects.  Real-world shims use
        // patterns such as `Array.prototype.slice.call(...)` and
        // `fn.apply(...)` during bootstrap, so repair the invariant in one
        // place instead of relying on each installer to remember it.
        for object in objects.iter_mut_from(base) {
            if matches!(
                &object.host,
                ObjectHost::NativeFunction(_)
                    | ObjectHost::BoundFunction { .. }
                    | ObjectHost::BoundCallable { .. }
                    | ObjectHost::PromiseSettler { .. }
                    | ObjectHost::AsyncResume { .. }
                    | ObjectHost::AsyncFromSyncValue { .. }
                    | ObjectHost::AsyncFromSyncClose { .. }
                    | ObjectHost::DisposeAwaitResume { .. }
            ) && object.prototype.is_none()
            {
                object.prototype = Some(function_prototype);
            }
        }
        for (index, object) in (base..).zip(objects.iter_mut_from(base)) {
            if object.prototype.is_none() {
                object.prototype = match &object.host {
                    ObjectHost::NativeFunction(_)
                    | ObjectHost::BoundFunction { .. }
                    | ObjectHost::BoundCallable { .. }
                    | ObjectHost::UserFunction(_)
                    | ObjectHost::ArrowFunction(_)
                    | ObjectHost::FunctionConstructor(_)
                    | ObjectHost::StringConstructor
                    | ObjectHost::NumberConstructor
                    | ObjectHost::BigIntConstructor
                    | ObjectHost::BooleanConstructor
                    | ObjectHost::DateConstructor
                    | ObjectHost::SymbolConstructor
                    | ObjectHost::ArrayConstructor
                    | ObjectHost::RegExpConstructor
                    | ObjectHost::EventConstructor
                    | ObjectHost::DomConstructor
                    | ObjectHost::CssStyleSheetConstructor
                    | ObjectHost::DomNodeConstructor(_)
                    | ObjectHost::DomParserConstructor
                    | ObjectHost::RangeConstructor
                    | ObjectHost::StaticRangeConstructor
                    | ObjectHost::ImageConstructor
                    | ObjectHost::MediaSourceConstructor
                    | ObjectHost::VideoConstructor
                    | ObjectHost::IntersectionObserverConstructor
                    | ObjectHost::MutationObserverConstructor
                    | ObjectHost::ResizeObserverConstructor
                    | ObjectHost::ErrorConstructor(_)
                    | ObjectHost::PromiseSettler { .. }
                    | ObjectHost::AsyncResume { .. }
                    | ObjectHost::AsyncFromSyncValue { .. }
                    | ObjectHost::AsyncFromSyncClose { .. }
                    | ObjectHost::DisposeAwaitResume { .. }
                    | ObjectHost::SuppressedErrorConstructor
                    | ObjectHost::DisposableStackConstructor(_)
                    | ObjectHost::WeakRefConstructor
                    | ObjectHost::FinalizationRegistryConstructor
                    | ObjectHost::CollectionConstructor(_) => Some(function_prototype),
                    _ if index != object_prototype.0 => Some(object_prototype),
                    _ => None,
                };
            }
        }
        // `Array.prototype[Symbol.unscopables]` has no prototype at all, which the
        // loop above would have replaced with `Object.prototype`.
        let unscopables = JsSymbol::well_known("@@unscopables");
        if let Some((_, descriptor)) = objects[array_prototype.0].symbols.get(unscopables.id())
            && let JsValue::Object(unscopables) = descriptor.value
        {
            objects[unscopables.0].prototype = None;
        }
        Self::install_builtin_metadata(objects, base);
        RealmRecord {
            global,
            document,
            window_location,
            window_parent: global,
            current_window_event: None,
            object_prototype,
            error_prototype,
            error_prototypes,
            function_prototype,
            event_is_trusted_getter,
            throw_type_error,
            array_prototype,
            template_objects: BTreeMap::new(),
            array_prototype_values,
            string_prototype,
            number_primitive_prototype,
            boolean_primitive_prototype,
            regexp_prototype,
            regexp_constructor,
            date_prototype,
            array_buffer_prototype,
            uint8_array_prototype,
            shared_array_buffer_prototype,
            data_view_prototype,
            symbol_prototype,
            promise_constructor,
            bigint_prototype,
            promise_prototype,
            map_prototype,
            collection_prototypes,
            weak_ref_prototype,
            finalization_registry_prototype,
            aggregate_error_prototype,
            element_prototype,
            dom_prototypes,
            iterator_prototype,
            iterator_constructor,
            array_iterator_prototype,
            source_iterator_prototypes,
            regexp_string_iterator_prototype,
            generator_prototype,
            generator_function_prototype,
            async_function_prototype,
            async_generator_prototype,
            async_generator_function_prototype,
            async_from_sync_iterator_prototype,
            iterator_helper_prototype,
            iterator_wrap_prototype,
            storage_prototype,
            disposable_stack_prototype,
            async_disposable_stack_prototype,
            suppressed_error_prototype,
            shadow_realm_prototype,
            media_query_list_prototype,
            node_wrappers: BTreeMap::new(),
            implementation_wrappers: BTreeMap::new(),
            selection_wrappers: BTreeMap::new(),
            range_wrappers: BTreeMap::new(),
            class_list_wrappers: BTreeMap::new(),
            style_declaration_wrappers: BTreeMap::new(),
            computed_style_declaration_wrappers: BTreeMap::new(),
            style_sheet_wrappers: BTreeMap::new(),
            css_rule_list_wrappers: BTreeMap::new(),
            css_rule_wrappers: BTreeMap::new(),
            document_style_sheet_wrappers: BTreeMap::new(),
            css_rule_overrides: BTreeMap::new(),
            cssom_rule_cache: None,
            dataset_wrappers: BTreeMap::new(),
            child_node_list_wrappers: BTreeMap::new(),
            child_collection_wrappers: BTreeMap::new(),
            form_controls_wrappers: BTreeMap::new(),
            document_forms_wrappers: BTreeMap::new(),
            document_all_wrappers: BTreeMap::new(),
            temporal_prototypes: BTreeMap::new(),
            intl_prototypes: BTreeMap::new(),
            intl_legacy_constructors: BTreeMap::new(),
            intl_fallback_symbol: None,
        }
    }

    /// The `on<event>` IDL attributes of a Window (HTML §8.1.7).
    const WINDOW_EVENT_HANDLER_NAMES: &[&str] = &[
        "onabort",
        "onafterprint",
        "onanimationcancel",
        "onanimationend",
        "onanimationiteration",
        "onanimationstart",
        "onauxclick",
        "onbeforeinput",
        "onbeforematch",
        "onbeforeprint",
        "onbeforetoggle",
        "onbeforeunload",
        "onblur",
        "oncancel",
        "oncanplay",
        "oncanplaythrough",
        "onchange",
        "onclick",
        "onclose",
        "oncontextlost",
        "oncontextmenu",
        "oncontextrestored",
        "oncopy",
        "oncuechange",
        "oncut",
        "ondblclick",
        "ondrag",
        "ondragend",
        "ondragenter",
        "ondragleave",
        "ondragover",
        "ondragstart",
        "ondrop",
        "ondurationchange",
        "onemptied",
        "onended",
        "onerror",
        "onfocus",
        "onformdata",
        "ongotpointercapture",
        "onhashchange",
        "oninput",
        "oninvalid",
        "onkeydown",
        "onkeypress",
        "onkeyup",
        "onlanguagechange",
        "onload",
        "onloadeddata",
        "onloadedmetadata",
        "onloadstart",
        "onlostpointercapture",
        "onmessage",
        "onmessageerror",
        "onmousedown",
        "onmouseenter",
        "onmouseleave",
        "onmousemove",
        "onmouseout",
        "onmouseover",
        "onmouseup",
        "onoffline",
        "ononline",
        "onpagehide",
        "onpagereveal",
        "onpageshow",
        "onpageswap",
        "onpaste",
        "onpause",
        "onplay",
        "onplaying",
        "onpointercancel",
        "onpointerdown",
        "onpointerenter",
        "onpointerleave",
        "onpointermove",
        "onpointerout",
        "onpointerover",
        "onpointerup",
        "onpopstate",
        "onprogress",
        "onratechange",
        "onrejectionhandled",
        "onreset",
        "onresize",
        "onscroll",
        "onscrollend",
        "onsecuritypolicyviolation",
        "onseeked",
        "onseeking",
        "onselect",
        "onselectionchange",
        "onselectstart",
        "onslotchange",
        "onstalled",
        "onstorage",
        "onsubmit",
        "onsuspend",
        "ontimeupdate",
        "ontoggle",
        "ontouchcancel",
        "ontouchend",
        "ontouchmove",
        "ontouchstart",
        "ontransitioncancel",
        "ontransitionend",
        "ontransitionrun",
        "ontransitionstart",
        "onunhandledrejection",
        "onunload",
        "onvolumechange",
        "onwaiting",
        "onwheel",
    ];

    /// Installs the Window event handler IDL attributes (HTML
    /// `WindowEventHandlers` and `GlobalEventHandlers`) as `null` data
    /// properties that a script assigns directly. Without them, strict-mode
    /// `onload = f` throws a `ReferenceError` instead of installing the handler;
    /// event dispatch reads them back as ordinary `on<type>` properties.
    fn install_window_event_handlers(objects: &mut ObjectSlots, global: ObjectId) {
        Self::install_event_handler_attributes(objects, global);
    }

    /// Installs the `GlobalEventHandlers` IDL attributes on a prototype. The
    /// names are shared with `Window`; a duplicate on a more specific
    /// prototype is skipped so it cannot shadow a script-defined accessor.
    fn install_event_handler_attributes(objects: &mut ObjectSlots, target: ObjectId) {
        for name in Self::WINDOW_EVENT_HANDLER_NAMES {
            if objects[target.0].properties.contains_key(name) {
                continue;
            }
            objects[target.0].properties.insert(
                (*name).to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Null,
                    writable: true,
                    enumerable: true,
                    configurable: true,
                },
            );
        }
    }

    /// Installs the browser host's globals (HTML, DOM, CSSOM, Web IDL, Fetch,
    /// `WebStorage`, console and timers) into the page's realm. Only that realm
    /// has them: a realm from `CreateRealm` carries the ECMAScript globals alone.
    #[allow(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "the host globals are installed in one explicit sequence"
    )]
    fn install_host_globals(
        objects: &mut ObjectSlots,
        global: ObjectId,
        document: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
        error_prototype: ObjectId,
        array_prototype: ObjectId,
        document_url: &Url,
    ) -> HostIntrinsics {
        objects[global.0].properties.insert(
            "document",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(document),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        Self::install_window_event_handlers(objects, global);
        let queue_microtask = ObjectId(objects.len());
        objects.push(JsObject {
            host: ObjectHost::BoundFunction {
                function: NativeFunction::QueueMicrotask,
                receiver: global,
            },
            ..JsObject::default()
        });
        objects[global.0].properties.insert(
            "queueMicrotask",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(queue_microtask),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        let post_message = ObjectId(objects.len());
        objects.push(JsObject {
            host: ObjectHost::BoundFunction {
                function: NativeFunction::WindowPostMessage,
                receiver: global,
            },
            ..JsObject::default()
        });
        objects[global.0].properties.insert(
            "postMessage",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(post_message),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        let (element_prototype, mut dom_prototypes) =
            Self::install_dom_interfaces(objects, global, object_prototype, function_prototype);
        let window_document = match &objects[document.0].host {
            ObjectHost::Document(node) => Some(*node),
            _ => None,
        };
        Self::install_window_interface(
            objects,
            global,
            dom_prototypes["EventTarget"],
            function_prototype,
            window_document,
        );
        // DOM libraries feature-detect and use `instanceof Document` during
        // startup. `Document` is constructible (`new Document()` makes an XML
        // document), and its prototype is the one every document inherits from.
        let document_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(element_prototype),
            ..JsObject::default()
        });
        // `Document` implements `GlobalEventHandlers`; feature detection such
        // as React's `'oninput' in document` depends on the IDL attributes
        // existing even before a listener is assigned.
        Self::install_event_handler_attributes(objects, document_prototype);
        Self::install_builtin_methods(
            objects,
            function_prototype,
            document_prototype,
            &[("createElement", NativeFunction::CreateElement)],
        );
        Self::dom_interface(
            objects,
            global,
            function_prototype,
            "Document",
            document_prototype,
            None,
            ObjectHost::DomNodeConstructor(DomNodeKind::Document),
        );
        // `HTMLDocument` and `XMLDocument` (DOM §4.5 and HTML) have no
        // constructors. A page's document is an HTMLDocument, and `createDocument`
        // makes XMLDocuments. `instanceof` tells the three apart.
        let mut document_interface = |name: &'static str| {
            let prototype = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(document_prototype),
                ..JsObject::default()
            });
            Self::dom_interface(
                objects,
                global,
                function_prototype,
                name,
                prototype,
                None,
                ObjectHost::DomConstructor,
            );
            prototype
        };
        let html_document_prototype = document_interface("HTMLDocument");
        let xml_document_prototype = document_interface("XMLDocument");
        dom_prototypes.insert("Document", document_prototype);
        dom_prototypes.insert("HTMLDocument", html_document_prototype);
        dom_prototypes.insert("XMLDocument", xml_document_prototype);
        objects[document.0].prototype = Some(html_document_prototype);
        // `document.implementation` (DOM §4.5): a readonly attribute, and each
        // document has its own DOMImplementation, so it is an accessor.
        let implementation_getter = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::DocumentImplementation),
            ..JsObject::default()
        });
        objects[document_prototype.0].properties.insert(
            "implementation",
            PropertyDescriptor {
                empty_accessor: false,
                getter: Some(implementation_getter),
                setter: None,
                value: JsValue::Undefined,
                writable: false,
                enumerable: true,
                configurable: true,
            },
        );
        // `document.forms` (HTML §3.1.5): a live `HTMLCollection` of the document's
        // form elements.
        Self::install_attribute(
            objects,
            function_prototype,
            document_prototype,
            "forms",
            NativeFunction::DocumentForms,
            None,
        );
        Self::install_attribute(
            objects,
            function_prototype,
            document_prototype,
            "all",
            NativeFunction::DocumentAll,
            None,
        );
        // `document.currentScript` (HTML §4.12.4.1): the script element whose
        // classic script is running, or null.
        Self::install_attribute(
            objects,
            function_prototype,
            document_prototype,
            "currentScript",
            NativeFunction::DocumentCurrentScript,
            None,
        );
        Self::install_builtin_methods(
            objects,
            function_prototype,
            document_prototype,
            &[
                ("adoptNode", NativeFunction::AdoptNode),
                ("importNode", NativeFunction::ImportNode),
                (
                    "getSelection",
                    NativeFunction::Selection(SelectionOp::GetSelection),
                ),
                (
                    "elementsFromPoint",
                    NativeFunction::DocumentElementsFromPoint,
                ),
            ],
        );
        let window_location = Self::install_location(
            objects,
            global,
            document,
            object_prototype,
            function_prototype,
            document_url,
        );
        Self::install_navigator(
            objects,
            global,
            object_prototype,
            function_prototype,
            array_prototype,
        );
        Self::install_screen(objects, global, object_prototype);
        Self::install_performance(objects, global, object_prototype, function_prototype);
        Self::install_dom_exception(objects, global, error_prototype, function_prototype);
        Self::install_event(objects, global, object_prototype, function_prototype);
        let storage_prototype =
            Self::install_storage(objects, global, object_prototype, function_prototype);
        for name in ["localStorage", "sessionStorage"] {
            Self::install_storage_area(objects, global, storage_prototype, name);
        }
        Self::install_encoding(objects, global, object_prototype, function_prototype);
        Self::install_fetch(objects, global, object_prototype, function_prototype);
        Self::install_video(objects, global, object_prototype, function_prototype);
        Self::install_media_source(objects, global, object_prototype, function_prototype);
        crate::runtime::builtins::canvas::install_canvas(
            objects,
            global,
            object_prototype,
            function_prototype,
        );
        Self::define_global_function(
            objects,
            global,
            "getComputedStyle",
            NativeFunction::GetComputedStyle,
        );
        Self::define_global_function(objects, global, "open", NativeFunction::WindowOpen);
        for (name, function) in [
            ("scrollTo", NativeFunction::WindowScrollTo),
            ("scrollBy", NativeFunction::WindowScrollBy),
            ("scroll", NativeFunction::WindowScroll),
        ] {
            Self::define_global_function(objects, global, name, function);
        }
        Self::define_global_function(
            objects,
            global,
            "getSelection",
            NativeFunction::Selection(SelectionOp::GetSelection),
        );
        for (name, function) in [
            ("atob", NativeFunction::GlobalAtob),
            ("btoa", NativeFunction::GlobalBtoa),
            ("__render_random_bytes", NativeFunction::GlobalRandomBytes),
            ("__render_digest", NativeFunction::GlobalDigest),
            ("__render_noop", NativeFunction::GlobalNoop),
        ] {
            Self::define_global_function(objects, global, name, function);
        }
        // `import()` is callable in module scripts and also carries the
        // standard `import.meta` object. Resolution is delegated to the
        // embedding, so the runtime returns an already-fulfilled namespace
        // placeholder instead of throwing during feature detection.
        let dynamic_import = ObjectId(objects.len());
        objects.push(JsObject {
            host: ObjectHost::BoundFunction {
                function: NativeFunction::GlobalImport,
                receiver: global,
            },
            ..JsObject::default()
        });
        let import_meta = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        objects[import_meta.0].properties.insert(
            "url",
            PropertyDescriptor::builtin(JsValue::String((document_url.to_string()).into())),
        );
        objects[dynamic_import.0].properties.insert(
            "meta",
            PropertyDescriptor::builtin(JsValue::Object(import_meta)),
        );
        // The source-phase proposals' `import.defer(...)` and `import.source(...)`
        // reach the same host hook as `import()`, so their arguments evaluate
        // before the call like any other call's.
        for (phase, function) in [
            ("defer", NativeFunction::GlobalImportDefer),
            ("source", NativeFunction::GlobalImportSource),
        ] {
            let phase_import = ObjectId(objects.len());
            objects.push(JsObject {
                host: ObjectHost::BoundFunction {
                    function,
                    receiver: global,
                },
                ..JsObject::default()
            });
            objects[dynamic_import.0].properties.insert(
                phase.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(phase_import)),
            );
        }
        objects[global.0].properties.insert(
            "import",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(dynamic_import),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );

        // Session history is owned by the browser shell. These methods record
        // a `HistoryRequest` the shell applies after the turn, and
        // `pushState`/`replaceState` move the location at once, so routing code
        // sees the new URL without a load.
        let history = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, function) in [
            ("back", NativeFunction::HistoryBack),
            ("forward", NativeFunction::HistoryForward),
            ("go", NativeFunction::HistoryGo),
            ("pushState", NativeFunction::HistoryPushState),
            ("replaceState", NativeFunction::HistoryReplaceState),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[history.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        objects[history.0]
            .properties
            .insert("length", PropertyDescriptor::builtin(JsValue::Number(1.0)));
        objects[history.0]
            .properties
            .insert("state", PropertyDescriptor::builtin(JsValue::Null));
        objects[global.0].properties.insert(
            "history",
            PropertyDescriptor::builtin(JsValue::Object(history)),
        );

        let system = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        objects[system.0].properties.insert(
            "import",
            PropertyDescriptor::builtin(JsValue::Object(dynamic_import)),
        );
        objects[global.0].properties.insert(
            "System",
            PropertyDescriptor::builtin(JsValue::Object(system)),
        );
        // Browser constructors used by page bootstrap and resource discovery.
        let image = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::ImageConstructor,
            ..JsObject::default()
        });
        objects[image.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(element_prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );

        let css = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        let css_supports = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::CssSupports),
            ..JsObject::default()
        });
        objects[css.0].properties.insert(
            "supports",
            PropertyDescriptor::builtin(JsValue::Object(css_supports)),
        );
        objects[global.0]
            .properties
            .insert("CSS", PropertyDescriptor::builtin(JsValue::Object(css)));

        // URL and URLSearchParams are small but foundational Web APIs.  Many
        // production bundles use them during startup for query routing and
        // telemetry; keeping the objects in the realm also gives ordinary
        // prototype lookup and method calls the same shape as browsers.
        Self::install_url_globals(objects, global, object_prototype, function_prototype);
        objects[global.0].properties.insert(
            "Image",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(image),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        let intersection_observer_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, function) in [
            ("observe", NativeFunction::IntersectionObserve),
            ("unobserve", NativeFunction::IntersectionUnobserve),
            ("disconnect", NativeFunction::IntersectionDisconnect),
            ("takeRecords", NativeFunction::IntersectionTakeRecords),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[intersection_observer_prototype.0]
                .properties
                .insert(
                    name.to_owned(),
                    PropertyDescriptor::builtin(JsValue::Object(method)),
                );
        }
        let intersection_observer = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::IntersectionObserverConstructor,
            ..JsObject::default()
        });
        objects[intersection_observer.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(intersection_observer_prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[global.0].properties.insert(
            "IntersectionObserver",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(intersection_observer),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        let entry_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, value) in [
            ("intersectionRatio", JsValue::Number(0.0)),
            ("isIntersecting", JsValue::Boolean(false)),
        ] {
            objects[entry_prototype.0]
                .properties
                .insert(name.to_owned(), PropertyDescriptor::builtin(value));
        }
        let entry_constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::DomConstructor,
            ..JsObject::default()
        });
        objects[entry_constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor::builtin(JsValue::Object(entry_prototype)),
        );
        objects[global.0].properties.insert(
            "IntersectionObserverEntry",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(entry_constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        let resize_observer_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, function) in [
            ("observe", NativeFunction::ResizeObserve),
            ("unobserve", NativeFunction::ResizeUnobserve),
            ("disconnect", NativeFunction::ResizeDisconnect),
            ("takeRecords", NativeFunction::ResizeTakeRecords),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[resize_observer_prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        let resize_observer = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::ResizeObserverConstructor,
            ..JsObject::default()
        });
        objects[resize_observer.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(resize_observer_prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[global.0].properties.insert(
            "ResizeObserver",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(resize_observer),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        let resize_entry_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        let resize_entry_constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::DomConstructor,
            ..JsObject::default()
        });
        objects[resize_entry_constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor::builtin(JsValue::Object(resize_entry_prototype)),
        );
        objects[global.0].properties.insert(
            "ResizeObserverEntry",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(resize_entry_constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        let mutation_observer_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, function) in [
            ("observe", NativeFunction::MutationObserve),
            ("disconnect", NativeFunction::MutationDisconnect),
            ("takeRecords", NativeFunction::MutationTakeRecords),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[mutation_observer_prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        let mutation_observer = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::MutationObserverConstructor,
            ..JsObject::default()
        });
        objects[mutation_observer.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(mutation_observer_prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[global.0].properties.insert(
            "MutationObserver",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(mutation_observer),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        // `MediaQueryList` (CSSOM View). The interface is
        // `[Exposed=Window] interface MediaQueryList : EventTarget`, and
        // `matchMedia` is its only producer, so there is no global constructor:
        // a script can obtain one and read its prototype, but cannot
        // `new MediaQueryList(...)`. That is the same shape the platform has,
        // and it is why `MediaQueryList.prototype` is installed here and the
        // constructor is not.
        let media_query_list_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, function) in [
            (
                "addEventListener",
                NativeFunction::MediaQueryListAddEventListener,
            ),
            (
                "removeEventListener",
                NativeFunction::MediaQueryListRemoveEventListener,
            ),
            ("addListener", NativeFunction::MediaQueryListAddListener),
            (
                "removeListener",
                NativeFunction::MediaQueryListRemoveListener,
            ),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[media_query_list_prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        // `media` and `matches` are WebIDL §2.5.2 `readonly attribute`s, so
        // they are accessors on the prototype reading internal slots, not own
        // data properties on the list. That is not a formality here: `matches`
        // changes when the viewport does, and an own data property would have to
        // be rewritten on every frame, which is exactly the kind of thing that
        // silently goes stale. Reading through the accessor cannot.
        for (name, getter) in [
            ("media", NativeFunction::MediaQueryListMediaGetter),
            ("matches", NativeFunction::MediaQueryListMatchesGetter),
        ] {
            let accessor = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(getter),
                ..JsObject::default()
            });
            objects[media_query_list_prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    value: JsValue::Undefined,
                    writable: false,
                    getter: Some(accessor),
                    setter: None,
                    enumerable: true,
                    configurable: true,
                },
            );
        }
        objects[media_query_list_prototype.0].properties.insert(
            "onchange",
            // CSSOM declares `onchange` as an `EventHandler` *attribute*, so it
            // is a writable data property rather than an accessor, and it starts
            // `null`.
            PropertyDescriptor::builtin(JsValue::Null),
        );
        // WebIDL §2.7.2: an interface prototype's `@@toStringTag` is the interface
        // name, which is what a polyfill branching on
        // `Object.prototype.toString.call(mql)` reads.
        let media_query_list_tag = JsSymbol::well_known("@@toStringTag");
        objects[media_query_list_prototype.0].symbols.insert(
            media_query_list_tag.id(),
            (
                media_query_list_tag,
                PropertyDescriptor::builtin(JsValue::String(("MediaQueryList".to_owned()).into())),
            ),
        );
        // The interface object exists even though the interface has no
        // constructor operation: CSSOM View declares
        // `[Exposed=Window] interface MediaQueryList : EventTarget`, and an
        // exposed interface gets a global object, so `mql instanceof
        // MediaQueryList` and `Object.getPrototypeOf(mql) ===
        // MediaQueryList.prototype` both work. `new MediaQueryList()` is a
        // `TypeError`, as it is in a browser.
        let media_query_list_constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            // `EventTarget` is a non-constructible interface and so is
            // `MediaQueryList`'s own constructor operation being absent; the
            // engine models the "illegal constructor" case with the same host the
            // DOM interface uses, because the observable behaviour is identical.
            host: ObjectHost::DomConstructor,
            ..JsObject::default()
        });
        objects[media_query_list_constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(media_query_list_prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[media_query_list_prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(media_query_list_constructor)),
        );
        objects[global.0].properties.insert(
            "MediaQueryList",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(media_query_list_constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        Self::define_global_function(
            objects,
            global,
            "matchMedia",
            NativeFunction::WindowMatchMedia,
        );
        Self::install_console(objects, global);
        Self::install_timers(objects, global);
        Self::install_worker_interface(objects, global, object_prototype, function_prototype);
        HostIntrinsics {
            window_location: Some(window_location),
            element_prototype,
            dom_prototypes,
            storage_prototype,
            media_query_list_prototype,
        }
    }

    /// The host globals of a dedicated worker. A worker has no browsing
    /// context, so this deliberately omits `window`, `document`, the DOM
    /// constructors, storage, and CSSOM. It keeps the platform pieces worker
    /// code actually uses: events, fetch, Blob/URL, encoding, console, timers,
    /// performance, location, and messaging.
    #[allow(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "the realm installer needs the intrinsic prototypes it installs against, and one flat sequence keeps the worker globals auditable"
    )]
    fn install_worker_globals(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
        error_prototype: ObjectId,
        array_prototype: ObjectId,
        url: &Url,
        name: &str,
    ) {
        Self::install_window_event_handlers(objects, global);
        Self::install_event(objects, global, object_prototype, function_prototype);
        Self::install_dom_exception(objects, global, error_prototype, function_prototype);
        Self::install_encoding(objects, global, object_prototype, function_prototype);
        Self::install_fetch(objects, global, object_prototype, function_prototype);
        Self::install_performance(objects, global, object_prototype, function_prototype);
        Self::install_navigator(
            objects,
            global,
            object_prototype,
            function_prototype,
            array_prototype,
        );
        Self::install_url_globals(objects, global, object_prototype, function_prototype);
        Self::install_console(objects, global);
        Self::install_timers(objects, global);
        Self::install_worker_interface(objects, global, object_prototype, function_prototype);
        for name in ["atob", "btoa"] {
            Self::define_global_function(
                objects,
                global,
                name,
                if name == "atob" {
                    NativeFunction::GlobalAtob
                } else {
                    NativeFunction::GlobalBtoa
                },
            );
        }
        // The worker's own messaging and lifecycle entry points. They are
        // bound to the global so a bare call still names this worker.
        for (name, function) in [
            ("queueMicrotask", NativeFunction::QueueMicrotask),
            ("postMessage", NativeFunction::WorkerScopePostMessage),
            ("importScripts", NativeFunction::WorkerScopeImportScripts),
            ("close", NativeFunction::WorkerScopeClose),
        ] {
            let callable = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::BoundFunction {
                    function,
                    receiver: global,
                },
                ..JsObject::default()
            });
            objects[global.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(callable),
                    writable: true,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
        let location = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            host: ObjectHost::Location(Box::new(url.clone())),
            ..JsObject::default()
        });
        let to_string = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::LocationToString),
            ..JsObject::default()
        });
        objects[location.0].properties.insert(
            "toString",
            PropertyDescriptor::builtin(JsValue::Object(to_string)),
        );
        for (name, value) in location_components(url) {
            objects[location.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::String((value).into())),
            );
        }
        objects[global.0].properties.insert(
            "location",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(location),
                writable: false,
                enumerable: true,
                configurable: false,
            },
        );
        // A dedicated worker's global object is the `DedicatedWorkerGlobalScope`
        // instance. Keeping that prototype chain makes `self instanceof
        // WorkerGlobalScope` true without exposing a window.
        let scope_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        let dedicated_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(scope_prototype),
            ..JsObject::default()
        });
        for (name, prototype) in [
            ("WorkerGlobalScope", scope_prototype),
            ("DedicatedWorkerGlobalScope", dedicated_prototype),
        ] {
            let constructor = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::DomConstructor,
                ..JsObject::default()
            });
            objects[constructor.0].properties.insert(
                "prototype",
                PropertyDescriptor::builtin(JsValue::Object(prototype)),
            );
            objects[prototype.0].properties.insert(
                "constructor",
                PropertyDescriptor::builtin(JsValue::Object(constructor)),
            );
            objects[global.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(constructor),
                    writable: true,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
        objects[global.0].prototype = Some(dedicated_prototype);
        for (property, value) in [
            ("self", JsValue::Object(global)),
            ("name", JsValue::String((name.to_owned()).into())),
        ] {
            objects[global.0].properties.insert(
                property.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value,
                    writable: false,
                    enumerable: true,
                    configurable: false,
                },
            );
        }
    }

    /// The page-side `Worker` constructor and prototype.
    fn install_worker_interface(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) {
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, function) in [
            ("postMessage", NativeFunction::WorkerPostMessage),
            ("terminate", NativeFunction::WorkerTerminate),
            ("addEventListener", NativeFunction::AddEventListener),
            ("removeEventListener", NativeFunction::RemoveEventListener),
            ("dispatchEvent", NativeFunction::DispatchEvent),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        for name in ["onmessage", "onerror", "onmessageerror"] {
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Null,
                    writable: true,
                    enumerable: true,
                    configurable: true,
                },
            );
        }
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::WorkerConstructor,
            ..JsObject::default()
        });
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(constructor)),
        );
        objects[global.0].properties.insert(
            "Worker",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
    }

    fn define_global_function(
        objects: &mut ObjectSlots,
        global: ObjectId,
        name: &str,
        function: NativeFunction,
    ) {
        let callable = ObjectId(objects.len());
        objects.push(JsObject {
            host: ObjectHost::BoundFunction {
                function,
                receiver: global,
            },
            ..JsObject::default()
        });
        objects[global.0].properties.insert(
            name.to_owned(),
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(callable),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
    }

    /// `URL` and `URLSearchParams`. They are ECMAScript-adjacent web APIs that
    /// both a document realm and a worker realm install.
    #[allow(
        clippy::too_many_lines,
        reason = "the URL and URLSearchParams constructors install as one API pair"
    )]
    fn install_url_globals(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) {
        let url_search_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        let mut url_search_entries = None;
        for (name, function) in [
            ("get", NativeFunction::UrlSearchParamsGet),
            ("getAll", NativeFunction::UrlSearchParamsGetAll),
            ("has", NativeFunction::UrlSearchParamsHas),
            ("set", NativeFunction::UrlSearchParamsSet),
            ("append", NativeFunction::UrlSearchParamsAppend),
            ("delete", NativeFunction::UrlSearchParamsDelete),
            ("sort", NativeFunction::UrlSearchParamsSort),
            ("toString", NativeFunction::UrlSearchParamsToString),
            ("forEach", NativeFunction::UrlSearchParamsForEach),
            ("keys", NativeFunction::UrlSearchParamsKeys),
            ("values", NativeFunction::UrlSearchParamsValues),
            ("entries", NativeFunction::UrlSearchParamsEntries),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            if name == "entries" {
                url_search_entries = Some(method);
            }
            objects[url_search_prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        if let Some(entries) = url_search_entries {
            define_symbol_property_on(
                objects,
                url_search_prototype,
                &JsSymbol::well_known("@@iterator"),
                PropertyDescriptor::builtin(JsValue::Object(entries)),
            );
        }
        let size_getter = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::UrlSearchParamsSize),
            ..JsObject::default()
        });
        objects[url_search_prototype.0].properties.insert(
            "size",
            PropertyDescriptor {
                empty_accessor: false,
                getter: Some(size_getter),
                setter: None,
                value: JsValue::Undefined,
                writable: false,
                enumerable: true,
                configurable: true,
            },
        );
        let url_search_constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::UrlSearchParamsConstructor,
            ..JsObject::default()
        });
        objects[url_search_constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor::builtin(JsValue::Object(url_search_prototype)),
        );
        objects[global.0].properties.insert(
            "URLSearchParams",
            PropertyDescriptor::builtin(JsValue::Object(url_search_constructor)),
        );

        let url_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        let url_to_string = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::UrlToString),
            ..JsObject::default()
        });
        objects[url_prototype.0].properties.insert(
            "toString",
            PropertyDescriptor::builtin(JsValue::Object(url_to_string)),
        );
        let url_constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::UrlConstructor,
            ..JsObject::default()
        });
        objects[url_constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor::builtin(JsValue::Object(url_prototype)),
        );
        for (name, function) in [
            ("parse", NativeFunction::UrlParse),
            ("canParse", NativeFunction::UrlCanParse),
            ("createObjectURL", NativeFunction::UrlCreateObjectUrl),
            ("revokeObjectURL", NativeFunction::UrlRevokeObjectUrl),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[url_constructor.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        objects[global.0].properties.insert(
            "URL",
            PropertyDescriptor::builtin(JsValue::Object(url_constructor)),
        );
    }

    /// Build the DOM interface objects with their real inheritance:
    ///
    /// ```text
    /// (EventTarget) -> Node -> CharacterData -> Text | Comment
    ///                       -> Element -> HTMLElement -> HTML<Tag>Element
    ///                                  -> SVGElement
    ///                       -> DocumentFragment
    /// ```
    ///
    /// `Node.prototype` is the object that carries the methods shared by every
    /// wrapper. `EventTarget.prototype` exists as a prototype only; the script
    /// level `EventTarget` constructor is attached to it by the prelude.
    /// Returns `Node.prototype` and the prototype of every interface by name.
    #[allow(
        clippy::too_many_lines,
        reason = "one flat table of interface wiring reads better than fragments"
    )]
    fn install_dom_interfaces(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> (ObjectId, BTreeMap<&'static str, ObjectId>) {
        let mut prototypes: BTreeMap<&'static str, ObjectId> = BTreeMap::new();
        let event_target = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        Self::install_builtin_methods(
            objects,
            function_prototype,
            event_target,
            &[
                ("addEventListener", NativeFunction::AddEventListener),
                ("removeEventListener", NativeFunction::RemoveEventListener),
                ("dispatchEvent", NativeFunction::DispatchEvent),
            ],
        );
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(event_target),
            ..JsObject::default()
        });
        Self::install_builtin_methods(
            objects,
            function_prototype,
            prototype,
            &[
                ("appendChild", NativeFunction::AppendChild),
                ("removeChild", NativeFunction::RemoveChild),
                ("insertBefore", NativeFunction::InsertBefore),
                ("cloneNode", NativeFunction::CloneNode),
                ("contains", NativeFunction::Contains),
                ("querySelector", NativeFunction::QuerySelector),
                ("querySelectorAll", NativeFunction::QuerySelectorAll),
                (
                    "getBoundingClientRect",
                    NativeFunction::GetBoundingClientRect,
                ),
                ("getClientRects", NativeFunction::GetClientRects),
                ("scrollIntoView", NativeFunction::ScrollIntoView),
                ("isSameNode", NativeFunction::IsSameNode),
                ("normalize", NativeFunction::NodeNormalize),
                ("getRootNode", NativeFunction::GetRootNode),
            ],
        );
        let node = Self::dom_interface(
            objects,
            global,
            function_prototype,
            "Node",
            prototype,
            None,
            ObjectHost::DomConstructor,
        );
        for (name, value) in [
            ("ELEMENT_NODE", 1.0),
            ("ATTRIBUTE_NODE", 2.0),
            ("TEXT_NODE", 3.0),
            ("CDATA_SECTION_NODE", 4.0),
            ("ENTITY_REFERENCE_NODE", 5.0),
            ("ENTITY_NODE", 6.0),
            ("PROCESSING_INSTRUCTION_NODE", 7.0),
            ("COMMENT_NODE", 8.0),
            ("DOCUMENT_NODE", 9.0),
            ("DOCUMENT_TYPE_NODE", 10.0),
            ("DOCUMENT_FRAGMENT_NODE", 11.0),
            ("NOTATION_NODE", 12.0),
            ("DOCUMENT_POSITION_DISCONNECTED", 1.0),
            ("DOCUMENT_POSITION_PRECEDING", 2.0),
            ("DOCUMENT_POSITION_FOLLOWING", 4.0),
            ("DOCUMENT_POSITION_CONTAINS", 8.0),
            ("DOCUMENT_POSITION_CONTAINED_BY", 16.0),
            ("DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC", 32.0),
        ] {
            for target in [node, prototype] {
                objects[target.0].properties.insert(
                    name.to_owned(),
                    PropertyDescriptor {
                        empty_accessor: false,
                        getter: None,
                        setter: None,
                        value: JsValue::Number(value),
                        writable: false,
                        enumerable: true,
                        configurable: false,
                    },
                );
            }
        }
        prototypes.insert("Node", prototype);
        prototypes.insert("EventTarget", event_target);

        let mut derive = |name: &'static str,
                          parent: &'static str,
                          host: ObjectHost,
                          objects: &mut ObjectSlots|
         -> ObjectId {
            let parent_prototype = prototypes[parent];
            let proto = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(parent_prototype),
                ..JsObject::default()
            });
            let parent_constructor = objects[parent_prototype.0]
                .properties
                .get("constructor")
                .and_then(|descriptor| match descriptor.value {
                    JsValue::Object(object) => Some(object),
                    _ => None,
                });
            Self::dom_interface(
                objects,
                global,
                function_prototype,
                name,
                proto,
                parent_constructor,
                host,
            );
            prototypes.insert(name, proto);
            proto
        };
        let character_data = derive("CharacterData", "Node", ObjectHost::DomConstructor, objects);
        Self::install_builtin_methods(
            objects,
            function_prototype,
            character_data,
            &[
                ("substringData", NativeFunction::CharacterDataSubstringData),
                ("appendData", NativeFunction::CharacterDataAppendData),
                ("insertData", NativeFunction::CharacterDataInsertData),
                ("deleteData", NativeFunction::CharacterDataDeleteData),
                ("replaceData", NativeFunction::CharacterDataReplaceData),
                ("remove", NativeFunction::RemoveNode),
            ],
        );
        derive(
            "Text",
            "CharacterData",
            ObjectHost::DomNodeConstructor(DomNodeKind::Text),
            objects,
        );
        derive(
            "Comment",
            "CharacterData",
            ObjectHost::DomNodeConstructor(DomNodeKind::Comment),
            objects,
        );
        let fragment = derive(
            "DocumentFragment",
            "Node",
            ObjectHost::DomNodeConstructor(DomNodeKind::Fragment),
            objects,
        );
        Self::install_builtin_methods(
            objects,
            function_prototype,
            fragment,
            &[("getElementById", NativeFunction::NonElementGetElementById)],
        );
        let doctype = derive("DocumentType", "Node", ObjectHost::DomConstructor, objects);
        Self::install_builtin_methods(
            objects,
            function_prototype,
            doctype,
            &[("remove", NativeFunction::RemoveNode)],
        );
        derive(
            "ProcessingInstruction",
            "CharacterData",
            ObjectHost::DomConstructor,
            objects,
        );
        // A shadow root is a document fragment with a host and a mode (DOM §4.2.2.1).
        derive(
            "ShadowRoot",
            "DocumentFragment",
            ObjectHost::DomConstructor,
            objects,
        );
        let element = derive("Element", "Node", ObjectHost::DomConstructor, objects);
        Self::install_builtin_methods(
            objects,
            function_prototype,
            element,
            &[
                ("matches", NativeFunction::Matches),
                ("closest", NativeFunction::Closest),
                ("remove", NativeFunction::RemoveNode),
                ("attachShadow", NativeFunction::AttachShadow),
                ("setAttribute", NativeFunction::SetAttribute),
                ("getAttribute", NativeFunction::GetAttribute),
                ("getAttributeNode", NativeFunction::GetAttributeNode),
                ("getAttributeNodeNS", NativeFunction::GetAttributeNodeNs),
                ("getAttributeNames", NativeFunction::GetAttributeNames),
                ("hasAttribute", NativeFunction::HasAttribute),
                ("removeAttribute", NativeFunction::RemoveAttribute),
                ("setAttributeNS", NativeFunction::SetAttributeNs),
                ("getAttributeNS", NativeFunction::GetAttributeNs),
                ("hasAttributeNS", NativeFunction::HasAttributeNs),
                ("removeAttributeNS", NativeFunction::RemoveAttributeNs),
            ],
        );
        for (name, function) in [
            ("scroll", NativeFunction::ElementScrollTo),
            ("scrollTo", NativeFunction::ElementScrollTo),
            ("scrollBy", NativeFunction::ElementScrollBy),
        ] {
            let method = Self::install_native_method(objects, function_prototype, function, 0.0);
            objects[method.0].properties.insert(
                "name".to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    value: JsValue::String(name.into()),
                    writable: false,
                    getter: None,
                    setter: None,
                    enumerable: false,
                    configurable: true,
                },
            );
            objects[element.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    value: JsValue::Object(method),
                    writable: true,
                    getter: None,
                    setter: None,
                    enumerable: true,
                    configurable: true,
                },
            );
        }
        for (name, getter, setter) in [
            (
                "scrollTop",
                NativeFunction::ElementScrollTopGet,
                NativeFunction::ElementScrollTopSet,
            ),
            (
                "scrollLeft",
                NativeFunction::ElementScrollLeftGet,
                NativeFunction::ElementScrollLeftSet,
            ),
        ] {
            Self::install_attribute(
                objects,
                function_prototype,
                element,
                name,
                getter,
                Some(setter),
            );
        }
        let html_element = derive(
            "HTMLElement",
            "Element",
            ObjectHost::DomConstructor,
            objects,
        );
        // HTML §8.1.7.2: `HTMLElement` includes `GlobalEventHandlers`. The
        // `on<type>` IDL attributes exist as `null` before assignment, which
        // framework input-support probes test with `'oninput' in element`.
        Self::install_event_handler_attributes(objects, html_element);
        // CSSOM View §7 defines these as readonly HTMLElement accessors, not
        // generic Node or SVG properties.
        for (name, getter) in [
            ("offsetParent", NativeFunction::OffsetParentGet),
            ("offsetLeft", NativeFunction::OffsetLeftGet),
            ("offsetTop", NativeFunction::OffsetTopGet),
        ] {
            Self::install_attribute(
                objects,
                function_prototype,
                html_element,
                name,
                getter,
                None,
            );
        }

        derive("SVGElement", "Element", ObjectHost::DomConstructor, objects);
        derive(
            "SVGSVGElement",
            "SVGElement",
            ObjectHost::DomConstructor,
            objects,
        );
        let media_element = derive(
            "HTMLMediaElement",
            "HTMLElement",
            ObjectHost::DomConstructor,
            objects,
        );
        Self::install_builtin_methods(
            objects,
            function_prototype,
            media_element,
            &[
                ("play", NativeFunction::VideoPlay),
                ("pause", NativeFunction::VideoPause),
                ("load", NativeFunction::VideoLoad),
                ("canPlayType", NativeFunction::VideoCanPlayType),
            ],
        );
        Self::mse_getter(
            objects,
            function_prototype,
            media_element,
            "buffered",
            crate::runtime::builtins::media_source::MseOp::VideoBuffered,
        );
        Self::mse_getter(
            objects,
            function_prototype,
            media_element,
            "seekable",
            crate::runtime::builtins::media_source::MseOp::VideoSeekable,
        );
        if let Some(JsValue::Object(constructor)) = objects[media_element.0]
            .properties
            .get("constructor")
            .map(|descriptor| descriptor.value.clone())
        {
            for (name, value) in [
                ("NETWORK_EMPTY", 0.0),
                ("NETWORK_IDLE", 1.0),
                ("NETWORK_LOADING", 2.0),
                ("NETWORK_NO_SOURCE", 3.0),
                ("HAVE_NOTHING", 0.0),
                ("HAVE_METADATA", 1.0),
                ("HAVE_CURRENT_DATA", 2.0),
                ("HAVE_FUTURE_DATA", 3.0),
                ("HAVE_ENOUGH_DATA", 4.0),
            ] {
                for target in [constructor, media_element] {
                    objects[target.0].properties.insert(
                        name.to_owned(),
                        PropertyDescriptor {
                            empty_accessor: false,
                            getter: None,
                            setter: None,
                            value: JsValue::Number(value),
                            writable: false,
                            enumerable: true,
                            configurable: false,
                        },
                    );
                }
            }
        }
        for (interface, _) in HTML_ELEMENT_INTERFACES {
            if *interface == "HTMLMediaElement" {
                continue;
            }
            let parent = if matches!(*interface, "HTMLVideoElement" | "HTMLAudioElement") {
                "HTMLMediaElement"
            } else {
                "HTMLElement"
            };
            derive(interface, parent, ObjectHost::DomConstructor, objects);
        }
        // HTML §4.11.2: the dialog operations, and `returnValue`, which is an
        // IDL attribute backed by internal state rather than a reflection (its
        // tests require close() to set it without invoking a script-defined
        // setter).
        Self::install_builtin_methods(
            objects,
            function_prototype,
            prototypes["HTMLDialogElement"],
            &[
                ("show", NativeFunction::DialogShow),
                ("showModal", NativeFunction::DialogShowModal),
                ("close", NativeFunction::DialogClose),
                ("requestClose", NativeFunction::DialogRequestClose),
            ],
        );
        Self::install_attribute(
            objects,
            function_prototype,
            prototypes["HTMLDialogElement"],
            "returnValue",
            NativeFunction::DialogReturnValueGet,
            Some(NativeFunction::DialogReturnValueSet),
        );
        // `HTMLSlotElement` (HTML §4.2.2.2 and DOM §4.2.2.2): slot assignment.
        Self::install_builtin_methods(
            objects,
            function_prototype,
            prototypes["HTMLSlotElement"],
            &[
                ("assign", NativeFunction::SlotAssign),
                ("assignedNodes", NativeFunction::SlotAssignedNodes),
                ("assignedElements", NativeFunction::SlotAssignedElements),
            ],
        );
        let parser = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        Self::dom_interface(
            objects,
            global,
            function_prototype,
            "DOMParser",
            parser,
            None,
            ObjectHost::DomParserConstructor,
        );
        prototypes.insert("DOMParser", parser);
        let parse = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::ParseFromString),
            properties: Self::function_metadata("parseFromString", 2.0),
            ..JsObject::default()
        });
        objects[parser.0].properties.insert(
            "parseFromString",
            PropertyDescriptor::data(JsValue::Object(parse)),
        );
        // Collections and token lists are not Node subclasses. Each is an
        // interface whose prototype inherits from %Object.prototype%.
        for (name, methods) in [
            ("NodeList", &[("item", NativeFunction::CollectionItem)][..]),
            (
                "HTMLCollection",
                &[
                    ("item", NativeFunction::CollectionItem),
                    ("namedItem", NativeFunction::CollectionNamedItem),
                ][..],
            ),
            (
                "HTMLAllCollection",
                &[
                    ("item", NativeFunction::AllCollectionItem),
                    ("namedItem", NativeFunction::AllCollectionNamedItem),
                ][..],
            ),
            (
                "DOMTokenList",
                &[
                    ("add", NativeFunction::ClassListAdd),
                    ("remove", NativeFunction::ClassListRemove),
                    ("toggle", NativeFunction::ClassListToggle),
                    ("contains", NativeFunction::ClassListContains),
                    ("item", NativeFunction::ClassListItem),
                    ("replace", NativeFunction::ClassListReplace),
                    ("toString", NativeFunction::ClassListToString),
                ][..],
            ),
            (
                "DOMImplementation",
                &[
                    (
                        "createDocumentType",
                        NativeFunction::ImplementationCreateDocumentType,
                    ),
                    (
                        "createDocument",
                        NativeFunction::ImplementationCreateDocument,
                    ),
                    (
                        "createHTMLDocument",
                        NativeFunction::ImplementationCreateHtmlDocument,
                    ),
                    ("hasFeature", NativeFunction::ImplementationHasFeature),
                ][..],
            ),
            // CSSOM §6: the CSSOM interfaces that hold no DOM nodes.
            (
                "StyleSheetList",
                &[("item", NativeFunction::StyleSheetListItem)][..],
            ),
            ("StyleSheet", &[][..]),
            (
                "CSSRuleList",
                &[("item", NativeFunction::CssRuleListItem)][..],
            ),
            ("CSSRule", &[][..]),
            (
                "CSSStyleDeclaration",
                &[
                    ("getPropertyValue", NativeFunction::StyleGetProperty),
                    (
                        "getPropertyPriority",
                        NativeFunction::StyleGetPropertyPriority,
                    ),
                    ("setProperty", NativeFunction::StyleSetProperty),
                    ("removeProperty", NativeFunction::StyleRemoveProperty),
                    ("item", NativeFunction::StyleItem),
                ][..],
            ),
            ("DOMStringMap", &[][..]),
            (
                "NamedNodeMap",
                &[
                    ("item", NativeFunction::NamedMapItem),
                    ("getNamedItem", NativeFunction::NamedMapGetNamedItem),
                    ("getNamedItemNS", NativeFunction::NamedMapGetNamedItemNs),
                ][..],
            ),
            ("Attr", &[][..]),
            ("DOMStringList", &[][..]),
        ] {
            let proto = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(object_prototype),
                ..JsObject::default()
            });
            Self::install_builtin_methods(objects, function_prototype, proto, methods);
            Self::dom_interface(
                objects,
                global,
                function_prototype,
                name,
                proto,
                None,
                ObjectHost::DomConstructor,
            );
            prototypes.insert(name, proto);
        }
        // `CSSStyleSheet` is a `StyleSheet` (CSSOM §6.4). Building it here,
        // after the table created its parent, keeps the interface chain and
        // the constructors' own `[[Prototype]]` aligned.
        {
            let parent = prototypes["StyleSheet"];
            let parent_constructor =
                objects[parent.0]
                    .properties
                    .get("constructor")
                    .and_then(|descriptor| match descriptor.value {
                        JsValue::Object(object) => Some(object),
                        _ => None,
                    });
            let proto = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(parent),
                ..JsObject::default()
            });
            Self::install_builtin_methods(
                objects,
                function_prototype,
                proto,
                &[
                    ("insertRule", NativeFunction::StyleSheetInsertRule),
                    ("deleteRule", NativeFunction::StyleSheetDeleteRule),
                    ("replaceSync", NativeFunction::StyleSheetReplaceSync),
                    ("replace", NativeFunction::StyleSheetReplace),
                ],
            );
            Self::dom_interface(
                objects,
                global,
                function_prototype,
                "CSSStyleSheet",
                proto,
                parent_constructor,
                ObjectHost::CssStyleSheetConstructor,
            );
            prototypes.insert("CSSStyleSheet", proto);
        }
        // CSSOM §6.3-6.8: every rule subtype is a `CSSRule`, and the CSSOM
        // interfaces are globals even though construction is illegal. Feature
        // detection reads the constructors themselves (`CSSStyleRule`,
        // `CSSSupportsRule`, ...), so defining only the internal `CSSRule`
        // wrapper makes otherwise-supported pages throw a `ReferenceError`.
        let rule_prototype = prototypes["CSSRule"];
        let rule_constructor = objects[rule_prototype.0]
            .properties
            .get("constructor")
            .and_then(|descriptor| match descriptor.value {
                JsValue::Object(object) => Some(object),
                _ => None,
            });
        for name in [
            "CSSStyleRule",
            "CSSImportRule",
            "CSSFontFaceRule",
            "CSSPageRule",
            "CSSKeyframesRule",
            "CSSKeyframeRule",
            "CSSNamespaceRule",
            "CSSLayerBlockRule",
            "CSSLayerStatementRule",
            "CSSContainerRule",
            "CSSScopeRule",
            "CSSStartingStyleRule",
            "CSSPropertyRule",
            "CSSCounterStyleRule",
            "CSSFontFeatureValuesRule",
        ] {
            let (proto, _) = Self::dom_subinterface(
                objects,
                global,
                function_prototype,
                name,
                rule_prototype,
                rule_constructor,
            );
            prototypes.insert(name, proto);
        }
        // `CSSMediaRule` and `CSSSupportsRule` are `CSSGroupingRule`s, which is
        // itself a `CSSRule` (CSSOM §6.4.2, §6.4.3).
        let (grouping_prototype, grouping_constructor) = Self::dom_subinterface(
            objects,
            global,
            function_prototype,
            "CSSGroupingRule",
            rule_prototype,
            rule_constructor,
        );
        prototypes.insert("CSSGroupingRule", grouping_prototype);
        for name in ["CSSMediaRule", "CSSSupportsRule"] {
            let (proto, _) = Self::dom_subinterface(
                objects,
                global,
                function_prototype,
                name,
                grouping_prototype,
                Some(grouping_constructor),
            );
            prototypes.insert(name, proto);
        }
        // `length` is an accessor on each list prototype (WebIDL §3.10.4), so
        // `"length" in list` holds through the prototype chain.
        for name in [
            "NodeList",
            "HTMLCollection",
            "HTMLAllCollection",
            "DOMTokenList",
            "StyleSheetList",
            "CSSRuleList",
        ] {
            let proto = prototypes[name];
            let getter = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(if name == "HTMLAllCollection" {
                    NativeFunction::AllCollectionLength
                } else {
                    NativeFunction::CollectionLength
                }),
                ..JsObject::default()
            });
            objects[proto.0].properties.insert(
                "length",
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: Some(getter),
                    setter: None,
                    value: JsValue::Undefined,
                    writable: false,
                    enumerable: true,
                    configurable: true,
                },
            );
        }
        // `HTMLFormControlsCollection` (HTML §4.10.3) inherits `HTMLCollection`, and
        // `RadioNodeList` (HTML §4.10.3) inherits `NodeList`. Neither has methods of
        // its own: the named item and the `value` attribute are the additions.
        for (name, parent) in [
            ("HTMLFormControlsCollection", "HTMLCollection"),
            ("RadioNodeList", "NodeList"),
        ] {
            let proto = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(prototypes[parent]),
                ..JsObject::default()
            });
            Self::dom_interface(
                objects,
                global,
                function_prototype,
                name,
                proto,
                None,
                ObjectHost::DomConstructor,
            );
            prototypes.insert(name, proto);
        }
        Self::install_attribute(
            objects,
            function_prototype,
            prototypes["RadioNodeList"],
            "value",
            NativeFunction::RadioNodeListValue,
            Some(NativeFunction::RadioNodeListSetValue),
        );
        for (name, getter, setter) in [
            (
                "checked",
                NativeFunction::InputCheckedGet,
                NativeFunction::InputCheckedSet,
            ),
            (
                "defaultChecked",
                NativeFunction::InputDefaultCheckedGet,
                NativeFunction::InputDefaultCheckedSet,
            ),
            (
                "indeterminate",
                NativeFunction::InputIndeterminateGet,
                NativeFunction::InputIndeterminateSet,
            ),
        ] {
            Self::install_attribute(
                objects,
                function_prototype,
                prototypes["HTMLInputElement"],
                name,
                getter,
                Some(setter),
            );
        }
        // HTML §4.10.3: a form's `elements` and `length`; a fieldset's `elements`
        // (§4.10.4); and `form`, the form owner of each listed element (§4.10.2).
        // `img` is form-associated but not listed, so it has no `form` attribute.
        Self::install_attribute(
            objects,
            function_prototype,
            prototypes["HTMLFormElement"],
            "elements",
            NativeFunction::FormElements,
            None,
        );
        Self::install_attribute(
            objects,
            function_prototype,
            prototypes["HTMLFormElement"],
            "length",
            NativeFunction::FormLength,
            None,
        );
        Self::install_methods(
            objects,
            prototypes["HTMLFormElement"],
            function_prototype,
            [
                ("submit", NativeFunction::FormSubmit),
                ("requestSubmit", NativeFunction::FormRequestSubmit),
            ],
        );
        Self::install_attribute(
            objects,
            function_prototype,
            prototypes["HTMLFieldSetElement"],
            "elements",
            NativeFunction::FieldsetElements,
            None,
        );
        for interface in [
            "HTMLFieldSetElement",
            "HTMLButtonElement",
            "HTMLInputElement",
            "HTMLObjectElement",
            "HTMLOutputElement",
            "HTMLSelectElement",
            "HTMLTextAreaElement",
        ] {
            Self::install_attribute(
                objects,
                function_prototype,
                prototypes[interface],
                "form",
                NativeFunction::ControlForm,
                None,
            );
        }
        // DOM §5: `AbstractRange` is the common interface of `Range` and
        // `StaticRange`, and `Range` and `StaticRange` are not constructed from
        // each other.
        let abstract_range = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        let abstract_range_constructor = Self::dom_interface(
            objects,
            global,
            function_prototype,
            "AbstractRange",
            abstract_range,
            None,
            ObjectHost::DomConstructor,
        );
        prototypes.insert("AbstractRange", abstract_range);
        Self::install_getters(
            objects,
            function_prototype,
            abstract_range,
            &[
                (
                    "startContainer",
                    NativeFunction::Range(RangeOp::StartContainer),
                ),
                ("startOffset", NativeFunction::Range(RangeOp::StartOffset)),
                ("endContainer", NativeFunction::Range(RangeOp::EndContainer)),
                ("endOffset", NativeFunction::Range(RangeOp::EndOffset)),
                ("collapsed", NativeFunction::Range(RangeOp::Collapsed)),
            ],
        );

        let range = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(abstract_range),
            ..JsObject::default()
        });
        let range_constructor = Self::dom_interface(
            objects,
            global,
            function_prototype,
            "Range",
            range,
            Some(abstract_range_constructor),
            ObjectHost::RangeConstructor,
        );
        prototypes.insert("Range", range);
        Self::install_getters(
            objects,
            function_prototype,
            range,
            &[(
                "commonAncestorContainer",
                NativeFunction::Range(RangeOp::CommonAncestorContainer),
            )],
        );
        Self::install_builtin_methods(
            objects,
            function_prototype,
            range,
            &[
                ("setStart", NativeFunction::Range(RangeOp::SetStart)),
                ("setEnd", NativeFunction::Range(RangeOp::SetEnd)),
                (
                    "setStartBefore",
                    NativeFunction::Range(RangeOp::SetStartBefore),
                ),
                (
                    "setStartAfter",
                    NativeFunction::Range(RangeOp::SetStartAfter),
                ),
                ("setEndBefore", NativeFunction::Range(RangeOp::SetEndBefore)),
                ("setEndAfter", NativeFunction::Range(RangeOp::SetEndAfter)),
                ("collapse", NativeFunction::Range(RangeOp::Collapse)),
                ("selectNode", NativeFunction::Range(RangeOp::SelectNode)),
                (
                    "selectNodeContents",
                    NativeFunction::Range(RangeOp::SelectNodeContents),
                ),
                (
                    "compareBoundaryPoints",
                    NativeFunction::Range(RangeOp::CompareBoundaryPoints),
                ),
                ("comparePoint", NativeFunction::Range(RangeOp::ComparePoint)),
                (
                    "isPointInRange",
                    NativeFunction::Range(RangeOp::IsPointInRange),
                ),
                (
                    "intersectsNode",
                    NativeFunction::Range(RangeOp::IntersectsNode),
                ),
                ("cloneRange", NativeFunction::Range(RangeOp::CloneRange)),
                ("detach", NativeFunction::Range(RangeOp::Detach)),
                (
                    "deleteContents",
                    NativeFunction::Range(RangeOp::DeleteContents),
                ),
                (
                    "extractContents",
                    NativeFunction::Range(RangeOp::ExtractContents),
                ),
                (
                    "cloneContents",
                    NativeFunction::Range(RangeOp::CloneContents),
                ),
                ("insertNode", NativeFunction::Range(RangeOp::InsertNode)),
                (
                    "surroundContents",
                    NativeFunction::Range(RangeOp::SurroundContents),
                ),
                ("toString", NativeFunction::Range(RangeOp::ToString)),
            ],
        );

        let static_range = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(abstract_range),
            ..JsObject::default()
        });
        Self::dom_interface(
            objects,
            global,
            function_prototype,
            "StaticRange",
            static_range,
            Some(abstract_range_constructor),
            ObjectHost::StaticRangeConstructor,
        );
        prototypes.insert("StaticRange", static_range);

        // The four comparison types of `compareBoundaryPoints` (DOM §5.2), on the
        // interface object and on its prototype.
        for (name, value) in [
            ("START_TO_START", 0.0),
            ("START_TO_END", 1.0),
            ("END_TO_END", 2.0),
            ("END_TO_START", 3.0),
        ] {
            for target in [range_constructor, range] {
                objects[target.0].properties.insert(
                    name.to_owned(),
                    PropertyDescriptor {
                        empty_accessor: false,
                        getter: None,
                        setter: None,
                        value: JsValue::Number(value),
                        writable: false,
                        enumerable: true,
                        configurable: false,
                    },
                );
            }
        }

        // Selection API: one `Selection` per document, returned by
        // `Document.getSelection()` and `Window.getSelection()`.
        let selection = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        Self::dom_interface(
            objects,
            global,
            function_prototype,
            "Selection",
            selection,
            None,
            ObjectHost::DomConstructor,
        );
        prototypes.insert("Selection", selection);
        Self::install_getters(
            objects,
            function_prototype,
            selection,
            &[
                (
                    "anchorNode",
                    NativeFunction::Selection(SelectionOp::AnchorNode),
                ),
                (
                    "anchorOffset",
                    NativeFunction::Selection(SelectionOp::AnchorOffset),
                ),
                (
                    "focusNode",
                    NativeFunction::Selection(SelectionOp::FocusNode),
                ),
                (
                    "focusOffset",
                    NativeFunction::Selection(SelectionOp::FocusOffset),
                ),
                (
                    "isCollapsed",
                    NativeFunction::Selection(SelectionOp::IsCollapsed),
                ),
                (
                    "rangeCount",
                    NativeFunction::Selection(SelectionOp::RangeCount),
                ),
                ("type", NativeFunction::Selection(SelectionOp::Type)),
                (
                    "direction",
                    NativeFunction::Selection(SelectionOp::Direction),
                ),
            ],
        );
        Self::install_builtin_methods(
            objects,
            function_prototype,
            selection,
            &[
                (
                    "getRangeAt",
                    NativeFunction::Selection(SelectionOp::GetRangeAt),
                ),
                ("addRange", NativeFunction::Selection(SelectionOp::AddRange)),
                (
                    "removeRange",
                    NativeFunction::Selection(SelectionOp::RemoveRange),
                ),
                (
                    "removeAllRanges",
                    NativeFunction::Selection(SelectionOp::RemoveAllRanges),
                ),
                ("empty", NativeFunction::Selection(SelectionOp::Empty)),
                ("collapse", NativeFunction::Selection(SelectionOp::Collapse)),
                (
                    "setPosition",
                    NativeFunction::Selection(SelectionOp::SetPosition),
                ),
                (
                    "collapseToStart",
                    NativeFunction::Selection(SelectionOp::CollapseToStart),
                ),
                (
                    "collapseToEnd",
                    NativeFunction::Selection(SelectionOp::CollapseToEnd),
                ),
                ("extend", NativeFunction::Selection(SelectionOp::Extend)),
                (
                    "setBaseAndExtent",
                    NativeFunction::Selection(SelectionOp::SetBaseAndExtent),
                ),
                (
                    "selectAllChildren",
                    NativeFunction::Selection(SelectionOp::SelectAllChildren),
                ),
                (
                    "deleteFromDocument",
                    NativeFunction::Selection(SelectionOp::DeleteFromDocument),
                ),
                (
                    "containsNode",
                    NativeFunction::Selection(SelectionOp::ContainsNode),
                ),
                ("toString", NativeFunction::Selection(SelectionOp::ToString)),
            ],
        );

        // `Text.prototype.splitText` (DOM §4.11.1).
        Self::install_builtin_methods(
            objects,
            function_prototype,
            prototypes["Text"],
            &[("splitText", NativeFunction::TextSplitText)],
        );
        (prototype, prototypes)
    }

    /// Install `methods` on `prototype` as writable, non-enumerable builtins
    /// (`WebIDL` §3.7), each a native function that receives its `this` value.
    fn install_builtin_methods(
        objects: &mut ObjectSlots,
        function_prototype: ObjectId,
        prototype: ObjectId,
        methods: &[(&str, NativeFunction)],
    ) {
        for (name, function) in methods {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(*function),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                (*name).to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
    }

    /// Builds the `Window` interface and the named properties object of a
    /// window (`WebIDL` §3.9, HTML §7.2). The global object's prototype is
    /// `Window.prototype`, whose prototype is the `WindowProperties` object, whose
    /// prototype is `EventTarget.prototype`:
    ///
    /// ```text
    /// global -> Window.prototype -> WindowProperties -> EventTarget.prototype
    /// ```
    ///
    /// The named properties of the window live on `WindowProperties`, so a name
    /// is looked up below `Window.prototype` and above `EventTarget.prototype`.
    /// `Window` is `[Global]`: its own members stay on the global object itself.
    fn install_window_interface(
        objects: &mut ObjectSlots,
        global: ObjectId,
        event_target_prototype: ObjectId,
        function_prototype: ObjectId,
        document: Option<NodeId>,
    ) {
        let named_properties = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(event_target_prototype),
            host: ObjectHost::WindowProperties(document),
            ..JsObject::default()
        });
        // WebIDL §2.7.2: the interface prototype's @@toStringTag names the object.
        let tag = JsSymbol::well_known("@@toStringTag");
        objects[named_properties.0].symbols.insert(
            tag.id(),
            (
                tag,
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::String(("WindowProperties".to_owned()).into()),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
        let window_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(named_properties),
            ..JsObject::default()
        });
        // `Window` has no constructor operation, so the interface object throws
        // "Illegal constructor" when called, as a `DomConstructor` does.
        Self::dom_interface(
            objects,
            global,
            function_prototype,
            "Window",
            window_prototype,
            None,
            ObjectHost::DomConstructor,
        );
        objects[global.0].prototype = Some(window_prototype);
    }

    /// Build a DOM interface whose prototype inherits `parent_prototype`, and
    /// whose constructor inherits `parent_constructor` (Web IDL interface
    /// inheritance). Returns the new prototype and constructor.
    fn dom_subinterface(
        objects: &mut ObjectSlots,
        global: ObjectId,
        function_prototype: ObjectId,
        name: &str,
        parent_prototype: ObjectId,
        parent_constructor: Option<ObjectId>,
    ) -> (ObjectId, ObjectId) {
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(parent_prototype),
            ..JsObject::default()
        });
        let constructor = Self::dom_interface(
            objects,
            global,
            function_prototype,
            name,
            prototype,
            parent_constructor,
            ObjectHost::DomConstructor,
        );
        (prototype, constructor)
    }

    /// Create the interface object (constructor) for `prototype` and register
    /// it as the global `name`.
    fn dom_interface(
        objects: &mut ObjectSlots,
        global: ObjectId,
        function_prototype: ObjectId,
        name: &str,
        prototype: ObjectId,
        parent_constructor: Option<ObjectId>,
        host: ObjectHost,
    ) -> ObjectId {
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(parent_constructor.unwrap_or(function_prototype)),
            host,
            ..JsObject::default()
        });
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        for (key, value) in [
            ("name", JsValue::String((name.to_owned()).into())),
            ("length", JsValue::Number(0.0)),
        ] {
            objects[constructor.0].properties.insert(
                key.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value,
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
        objects[prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(constructor)),
        );
        let tag = JsSymbol::well_known("@@toStringTag");
        objects[prototype.0].symbols.insert(
            tag.id(),
            (
                tag,
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::String((name.to_owned()).into()),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
        objects[global.0].properties.insert(
            name.to_owned(),
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        constructor
    }

    fn install_weak_ref(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> ObjectId {
        let (prototype, constructor) = Self::install_host_interface(
            objects,
            global,
            object_prototype,
            function_prototype,
            "WeakRef",
            ObjectHost::WeakRefConstructor,
            &[],
            "WeakRef",
        );
        let deref = Self::install_native_method(
            objects,
            function_prototype,
            NativeFunction::WeakRefDeref,
            0.0,
        );
        objects[prototype.0]
            .properties
            .insert("deref", PropertyDescriptor::builtin(JsValue::Object(deref)));
        Self::install_length(objects, constructor, 1.0);
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
                getter: None,
                setter: None,
            },
        );
        prototype
    }

    fn install_finalization_registry(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> ObjectId {
        let (prototype, constructor) = Self::install_host_interface(
            objects,
            global,
            object_prototype,
            function_prototype,
            "FinalizationRegistry",
            ObjectHost::FinalizationRegistryConstructor,
            &[],
            "FinalizationRegistry",
        );
        for (name, method, arity) in [
            ("register", NativeFunction::FinalizationRegister, 2.0),
            ("unregister", NativeFunction::FinalizationUnregister, 1.0),
        ] {
            let method = Self::install_native_method(objects, function_prototype, method, arity);
            objects[prototype.0]
                .properties
                .insert(name, PropertyDescriptor::builtin(JsValue::Object(method)));
        }
        Self::install_length(objects, constructor, 1.0);
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
                getter: None,
                setter: None,
            },
        );
        prototype
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one table row per collection builtin, kept together for review"
    )]
    fn install_collections(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> [ObjectId; 4] {
        let mut prototypes = [object_prototype; 4];
        for (name, kind) in [
            ("Map", CollectionKind::Map),
            ("WeakMap", CollectionKind::WeakMap),
            ("Set", CollectionKind::Set),
            ("WeakSet", CollectionKind::WeakSet),
        ] {
            let prototype = ObjectId(objects.len());
            prototypes[kind.prototype_index()] = prototype;
            objects.push(JsObject {
                prototype: Some(object_prototype),
                ..JsObject::default()
            });
            // Each method carries its `length` (ECMA-262 24.1.3, 24.2.3, and the
            // upsert proposal's `getOrInsert` and `getOrInsertComputed`).
            let methods: Vec<(&str, NativeFunction, f64)> = if kind.is_map() {
                vec![
                    ("get", NativeFunction::CollectionGet(kind), 1.0),
                    ("set", NativeFunction::CollectionSet(kind), 2.0),
                    ("has", NativeFunction::CollectionHas(kind), 1.0),
                    ("delete", NativeFunction::CollectionDelete(kind), 1.0),
                    ("clear", NativeFunction::CollectionClear(kind), 0.0),
                    ("forEach", NativeFunction::CollectionForEach(kind), 1.0),
                    ("keys", NativeFunction::CollectionKeys(kind), 0.0),
                    ("values", NativeFunction::CollectionValues(kind), 0.0),
                    ("entries", NativeFunction::CollectionEntries(kind), 0.0),
                    (
                        "getOrInsert",
                        NativeFunction::CollectionGetOrInsert(kind),
                        2.0,
                    ),
                    (
                        "getOrInsertComputed",
                        NativeFunction::CollectionGetOrInsertComputed(kind),
                        2.0,
                    ),
                ]
            } else {
                vec![
                    ("add", NativeFunction::CollectionAdd(kind), 1.0),
                    ("has", NativeFunction::CollectionHas(kind), 1.0),
                    ("delete", NativeFunction::CollectionDelete(kind), 1.0),
                    ("clear", NativeFunction::CollectionClear(kind), 0.0),
                    ("forEach", NativeFunction::CollectionForEach(kind), 1.0),
                    ("values", NativeFunction::CollectionValues(kind), 0.0),
                    ("entries", NativeFunction::CollectionEntries(kind), 0.0),
                    ("union", NativeFunction::CollectionUnion, 1.0),
                    ("intersection", NativeFunction::CollectionIntersection, 1.0),
                    ("difference", NativeFunction::CollectionDifference, 1.0),
                    (
                        "symmetricDifference",
                        NativeFunction::CollectionSymmetricDifference,
                        1.0,
                    ),
                    ("isSubsetOf", NativeFunction::CollectionIsSubsetOf, 1.0),
                    ("isSupersetOf", NativeFunction::CollectionIsSupersetOf, 1.0),
                    (
                        "isDisjointFrom",
                        NativeFunction::CollectionIsDisjointFrom,
                        1.0,
                    ),
                ]
            };
            for (method_name, function, arity) in methods {
                // Weak collections intentionally expose only get/set/add,
                // has, and delete. They are not enumerable and have no size.
                if kind.is_weak()
                    && matches!(
                        function,
                        NativeFunction::CollectionClear(_)
                            | NativeFunction::CollectionForEach(_)
                            | NativeFunction::CollectionKeys(_)
                            | NativeFunction::CollectionValues(_)
                            | NativeFunction::CollectionEntries(_)
                            | NativeFunction::CollectionUnion
                            | NativeFunction::CollectionIntersection
                            | NativeFunction::CollectionDifference
                            | NativeFunction::CollectionSymmetricDifference
                            | NativeFunction::CollectionIsSubsetOf
                            | NativeFunction::CollectionIsSupersetOf
                            | NativeFunction::CollectionIsDisjointFrom
                    )
                {
                    continue;
                }
                let method =
                    Self::install_native_method(objects, function_prototype, function, arity);
                // Set.prototype.keys and Set.prototype.values are the same
                // initial function, not independently allocated functions.
                if kind == CollectionKind::Set && method_name == "values" {
                    objects[prototype.0]
                        .properties
                        .insert("keys", PropertyDescriptor::builtin(JsValue::Object(method)));
                }
                objects[prototype.0].properties.insert(
                    method_name.to_owned(),
                    PropertyDescriptor::builtin(JsValue::Object(method)),
                );
                // `map[Symbol.iterator]` aliases `entries`; `set[Symbol.iterator]`
                // aliases `values`, exactly as the spec installs them.
                if method_name == (if kind.is_map() { "entries" } else { "values" }) {
                    let symbol = JsSymbol::well_known("@@iterator");
                    objects[prototype.0].symbols.insert(
                        symbol.id(),
                        (symbol, PropertyDescriptor::builtin(JsValue::Object(method))),
                    );
                }
            }
            let constructor = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::CollectionConstructor(kind),
                ..JsObject::default()
            });
            objects[constructor.0].properties.insert(
                "prototype",
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(prototype),
                    writable: false,
                    enumerable: false,
                    configurable: false,
                },
            );
            objects[prototype.0].properties.insert(
                "constructor",
                PropertyDescriptor::builtin(JsValue::Object(constructor)),
            );
            // ECMA-262 24.1.1, 24.2.1 and their weak counterparts: the constructor's
            // `length` is 0.
            Self::install_length(objects, constructor, 0.0);
            // ECMA-262 24.1.3.10 and 24.2.3.9: `size` is an accessor, and
            // 24.1.2.2 and 24.2.2.2: `@@species` returns `this`. Weak collections
            // have neither.
            if !kind.is_weak() {
                Self::install_getters(
                    objects,
                    function_prototype,
                    prototype,
                    &[("size", NativeFunction::CollectionSize(kind))],
                );
                Self::install_species_getter(
                    objects,
                    function_prototype,
                    constructor,
                    NativeFunction::CollectionSpecies,
                );
            }
            // ECMA-262 24.1.2.1: `Map.groupBy` is the only static method of `Map`.
            if kind == CollectionKind::Map {
                let group_by = Self::install_native_method(
                    objects,
                    function_prototype,
                    NativeFunction::MapGroupBy,
                    2.0,
                );
                objects[constructor.0].properties.insert(
                    "groupBy",
                    PropertyDescriptor::builtin(JsValue::Object(group_by)),
                );
            }
            // ECMA-262 24.1.3.14, 24.2.3.13, 24.3.3.12, 24.4.3.13: the prototype's
            // `@@toStringTag` names the collection, and it is what
            // `Object.prototype.toString` reads.
            let tag = JsSymbol::well_known("@@toStringTag");
            objects[prototype.0].symbols.insert(
                tag.id(),
                (
                    tag,
                    PropertyDescriptor {
                        empty_accessor: false,
                        getter: None,
                        setter: None,
                        value: JsValue::String((name.to_owned()).into()),
                        writable: false,
                        enumerable: false,
                        configurable: true,
                    },
                ),
            );
            objects[global.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(constructor),
                    writable: true,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
        prototypes
    }

    /// Install the typed-array family (ECMA-262 23.2): `%TypedArray%`, the
    /// abstract constructor whose prototype holds the methods and accessors every
    /// concrete typed array shares, and the concrete constructors (`Int8Array`
    /// through `Float64Array`), which inherit from it.
    #[allow(
        clippy::too_many_lines,
        reason = "bootstrap tables read best as a single listing"
    )]
    fn install_typed_arrays(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
        array_prototype: ObjectId,
    ) -> ObjectId {
        // §23.2.3: `%TypedArray%.prototype`, which the concrete prototypes inherit.
        let intrinsic_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        // §23.2.1: `%TypedArray%`, which is not directly constructable.
        let intrinsic = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::TypedArrayIntrinsic),
            ..JsObject::default()
        });
        objects[intrinsic.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(intrinsic_prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[intrinsic.0].properties.insert(
            "name",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::String(("TypedArray".to_owned()).into()),
                writable: false,
                enumerable: false,
                configurable: true,
            },
        );
        Self::install_length(objects, intrinsic, 0.0);
        objects[intrinsic_prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(intrinsic)),
        );
        // §23.2.2.1 and §23.2.2.2: `%TypedArray%.from` and `%TypedArray%.of`.
        for (name, function, arity) in [
            ("from", NativeFunction::TypedArrayFrom, 1.0),
            ("of", NativeFunction::TypedArrayOf, 0.0),
        ] {
            let method = Self::install_native_method(objects, function_prototype, function, arity);
            objects[intrinsic.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        // §23.2.2.4: `get %TypedArray%[@@species]` returns `this`.
        Self::install_species_getter(
            objects,
            function_prototype,
            intrinsic,
            NativeFunction::TypedArraySpecies,
        );
        // §23.2.3: the prototype methods, with their `length`s.
        let methods: &[(&str, NativeFunction, f64)] = &[
            ("at", NativeFunction::TypedArrayAt, 1.0),
            ("copyWithin", NativeFunction::TypedArrayCopyWithin, 2.0),
            ("entries", NativeFunction::TypedArrayEntries, 0.0),
            ("every", NativeFunction::TypedArrayEvery, 1.0),
            ("fill", NativeFunction::TypedArrayFill, 1.0),
            ("filter", NativeFunction::TypedArrayFilter, 1.0),
            ("find", NativeFunction::TypedArrayFind, 1.0),
            ("findIndex", NativeFunction::TypedArrayFindIndex, 1.0),
            ("findLast", NativeFunction::TypedArrayFindLast, 1.0),
            (
                "findLastIndex",
                NativeFunction::TypedArrayFindLastIndex,
                1.0,
            ),
            ("forEach", NativeFunction::TypedArrayForEach, 1.0),
            ("includes", NativeFunction::TypedArrayIncludes, 1.0),
            ("indexOf", NativeFunction::TypedArrayIndexOf, 1.0),
            ("join", NativeFunction::TypedArrayJoin, 1.0),
            ("keys", NativeFunction::TypedArrayKeys, 0.0),
            ("lastIndexOf", NativeFunction::TypedArrayLastIndexOf, 1.0),
            ("map", NativeFunction::TypedArrayMap, 1.0),
            ("reduce", NativeFunction::TypedArrayReduce, 1.0),
            ("reduceRight", NativeFunction::TypedArrayReduceRight, 1.0),
            ("reverse", NativeFunction::TypedArrayReverse, 0.0),
            ("set", NativeFunction::TypedArraySet, 1.0),
            ("slice", NativeFunction::TypedArraySlice, 2.0),
            ("some", NativeFunction::TypedArraySome, 1.0),
            ("sort", NativeFunction::TypedArraySort, 1.0),
            ("subarray", NativeFunction::TypedArraySubarray, 2.0),
            (
                "toLocaleString",
                NativeFunction::TypedArrayToLocaleString,
                0.0,
            ),
            ("toReversed", NativeFunction::TypedArrayToReversed, 0.0),
            ("toSorted", NativeFunction::TypedArrayToSorted, 1.0),
            ("values", NativeFunction::TypedArrayValues, 0.0),
            ("with", NativeFunction::TypedArrayWith, 2.0),
        ];
        let mut values_method = None;
        for &(name, function, arity) in methods {
            let method = Self::install_native_method(objects, function_prototype, function, arity);
            objects[intrinsic_prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
            if name == "values" {
                values_method = Some(method);
            }
        }
        // §23.2.3.33: `%TypedArray%.prototype[@@iterator]` is the `values` function.
        if let Some(values) = values_method {
            let symbol = JsSymbol::well_known("@@iterator");
            objects[intrinsic_prototype.0].symbols.insert(
                symbol.id(),
                (symbol, PropertyDescriptor::builtin(JsValue::Object(values))),
            );
        }
        // §23.2.3.32: `%TypedArray%.prototype.toString` is the initial value of
        // `Array.prototype.toString`, the same function object.
        if let Some(to_string) = objects[array_prototype.0]
            .properties
            .get("toString")
            .cloned()
        {
            objects[intrinsic_prototype.0]
                .properties
                .insert("toString".to_owned(), to_string);
        }
        // §23.2.3.3, §23.2.3.19 and §23.2.3.23: the `length`, `byteLength` and
        // `byteOffset` accessors.
        Self::install_getters(
            objects,
            function_prototype,
            intrinsic_prototype,
            &[
                ("buffer", NativeFunction::TypedArrayBufferGetter),
                ("length", NativeFunction::TypedArrayLengthGetter),
                ("byteLength", NativeFunction::TypedArrayByteLengthGetter),
                ("byteOffset", NativeFunction::TypedArrayByteOffsetGetter),
            ],
        );
        // §23.2.3.32: `@@toStringTag` is an accessor that names the element kind.
        let tag_getter = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::TypedArrayToStringTagGetter),
            properties: Self::function_metadata("get [Symbol.toStringTag]", 0.0),
            ..JsObject::default()
        });
        let tag = JsSymbol::well_known("@@toStringTag");
        objects[intrinsic_prototype.0].symbols.insert(
            tag.id(),
            (
                tag,
                PropertyDescriptor {
                    empty_accessor: false,
                    value: JsValue::Undefined,
                    writable: false,
                    getter: Some(tag_getter),
                    setter: None,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
        let mut uint8_prototype = None;
        for kind in TypedArrayKind::ALL {
            let prototype = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(intrinsic_prototype),
                ..JsObject::default()
            });
            #[allow(
                clippy::cast_precision_loss,
                reason = "element sizes are tiny integers"
            )]
            let bytes_per_element = JsValue::Number(kind.element_size() as f64);
            objects[prototype.0].properties.insert(
                "BYTES_PER_ELEMENT",
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: bytes_per_element.clone(),
                    writable: false,
                    enumerable: false,
                    configurable: false,
                },
            );
            let constructor = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(intrinsic),
                host: ObjectHost::TypedArrayConstructor(kind),
                ..JsObject::default()
            });
            objects[constructor.0].properties.insert(
                "prototype",
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(prototype),
                    writable: false,
                    enumerable: false,
                    configurable: false,
                },
            );
            objects[constructor.0].properties.insert(
                "BYTES_PER_ELEMENT",
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: bytes_per_element,
                    writable: false,
                    enumerable: false,
                    configurable: false,
                },
            );
            // §23.2.5.1: every concrete constructor declares three parameters.
            Self::install_length(objects, constructor, 3.0);
            objects[prototype.0].properties.insert(
                "constructor",
                PropertyDescriptor::builtin(JsValue::Object(constructor)),
            );
            objects[global.0].properties.insert(
                kind.name().to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(constructor),
                    writable: true,
                    enumerable: false,
                    configurable: true,
                },
            );
            // The arraybuffer-base64 proposal adds four methods to
            // `Uint8Array.prototype` and two static decoders to `Uint8Array`
            // itself; no other typed array has them.
            if kind == TypedArrayKind::Uint8 {
                uint8_prototype = Some(prototype);
                for (name, function, arity) in [
                    ("fromBase64", NativeFunction::TypedArrayFromBase64, 1.0),
                    ("fromHex", NativeFunction::TypedArrayFromHex, 1.0),
                ] {
                    let method =
                        Self::install_native_method(objects, function_prototype, function, arity);
                    objects[constructor.0].properties.insert(
                        name.to_owned(),
                        PropertyDescriptor::builtin(JsValue::Object(method)),
                    );
                }
                for (name, function, arity) in [
                    (
                        "setFromBase64",
                        NativeFunction::TypedArraySetFromBase64,
                        1.0,
                    ),
                    ("setFromHex", NativeFunction::TypedArraySetFromHex, 1.0),
                    ("toBase64", NativeFunction::TypedArrayToBase64, 0.0),
                    ("toHex", NativeFunction::TypedArrayToHex, 0.0),
                ] {
                    let method =
                        Self::install_native_method(objects, function_prototype, function, arity);
                    objects[prototype.0].properties.insert(
                        name.to_owned(),
                        PropertyDescriptor::builtin(JsValue::Object(method)),
                    );
                }
            }
        }
        uint8_prototype.expect("Uint8Array intrinsic installed")
    }

    /// §25.4: the `Atomics` namespace object. It is an ordinary object, not a
    /// function, so it is neither callable nor constructible. Its methods are
    /// writable, non-enumerable and configurable, and its `@@toStringTag` is
    /// read-only (§25.4.16).
    fn install_atomics(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) {
        let atomics = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        // §25.4.2 through §25.4.15, with the function lengths those clauses give.
        let methods: &[(&str, AtomicsOp, f64)] = &[
            ("add", AtomicsOp::ReadModifyWrite(RmwOp::Add), 3.0),
            ("and", AtomicsOp::ReadModifyWrite(RmwOp::And), 3.0),
            ("compareExchange", AtomicsOp::CompareExchange, 4.0),
            ("exchange", AtomicsOp::ReadModifyWrite(RmwOp::Exchange), 3.0),
            ("isLockFree", AtomicsOp::IsLockFree, 1.0),
            ("load", AtomicsOp::Load, 2.0),
            ("notify", AtomicsOp::Notify, 3.0),
            ("pause", AtomicsOp::Pause, 0.0),
            ("or", AtomicsOp::ReadModifyWrite(RmwOp::Or), 3.0),
            ("store", AtomicsOp::Store, 3.0),
            ("sub", AtomicsOp::ReadModifyWrite(RmwOp::Sub), 3.0),
            ("wait", AtomicsOp::Wait, 4.0),
            ("waitAsync", AtomicsOp::WaitAsync, 4.0),
            ("xor", AtomicsOp::ReadModifyWrite(RmwOp::Xor), 3.0),
        ];
        for &(name, operation, arity) in methods {
            let method = Self::install_native_method(
                objects,
                function_prototype,
                NativeFunction::Atomics(operation),
                arity,
            );
            objects[atomics.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        let tag = JsSymbol::well_known("@@toStringTag");
        objects[atomics.0].symbols.insert(
            tag.id(),
            (
                tag,
                PropertyDescriptor {
                    empty_accessor: false,
                    value: JsValue::String(("Atomics".to_owned()).into()),
                    writable: false,
                    getter: None,
                    setter: None,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
        objects[global.0].properties.insert(
            "Atomics",
            PropertyDescriptor::builtin(JsValue::Object(atomics)),
        );
    }

    /// A built-in method object with an explicit `length`.
    fn install_native_method(
        objects: &mut ObjectSlots,
        function_prototype: ObjectId,
        function: NativeFunction,
        arity: f64,
    ) -> ObjectId {
        let method = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(function),
            ..JsObject::default()
        });
        Self::install_length(objects, method, arity);
        method
    }

    /// Install an interface whose instances carry an `ObjectHost` state, with
    /// the given prototype methods and a `Symbol.toStringTag` naming the host.
    /// Shared by `DataView` and `TextDecoder`.
    #[allow(clippy::too_many_arguments)]
    fn install_host_interface(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
        name: &'static str,
        constructor_host: ObjectHost,
        methods: &[(&str, NativeFunction)],
        tag: &str,
    ) -> (ObjectId, ObjectId) {
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (method_name, native) in methods {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(*native),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                (*method_name).to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        // §20.1.3.6 step 7: a string-valued `Symbol.toStringTag` names the host,
        // so a polyfill can branch on it.
        let symbol = JsSymbol::well_known("@@toStringTag");
        objects[prototype.0].symbols.insert(
            symbol.id(),
            (
                symbol,
                PropertyDescriptor {
                    empty_accessor: false,
                    value: JsValue::String((tag.to_owned()).into()),
                    writable: false,
                    getter: None,
                    setter: None,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: constructor_host,
            ..JsObject::default()
        });
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor::builtin(JsValue::Object(prototype)),
        );
        objects[prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(constructor)),
        );
        objects[global.0].properties.insert(
            name.to_owned(),
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        (prototype, constructor)
    }

    /// Install the `WebIDL` attribute `name` on `target` as an accessor (`WebIDL`
    /// §3.7.6): enumerable and configurable, with the native `getter`, and the
    /// native `setter` when one is given.
    fn install_attribute(
        objects: &mut ObjectSlots,
        function_prototype: ObjectId,
        target: ObjectId,
        name: &str,
        getter: NativeFunction,
        setter: Option<NativeFunction>,
    ) {
        let getter_object = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(getter),
            properties: Self::function_metadata(&format!("get {name}"), 0.0),
            ..JsObject::default()
        });
        let setter_object = setter.map(|setter| {
            let object = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(setter),
                properties: Self::function_metadata(&format!("set {name}"), 1.0),
                ..JsObject::default()
            });
            object
        });
        objects[target.0].properties.insert(
            name.to_owned(),
            PropertyDescriptor {
                empty_accessor: false,
                value: JsValue::Undefined,
                writable: false,
                getter: Some(getter_object),
                setter: setter_object,
                enumerable: true,
                configurable: true,
            },
        );
    }

    /// Install accessor properties with getter-only functions on `target`.
    fn install_getters(
        objects: &mut ObjectSlots,
        function_prototype: ObjectId,
        target: ObjectId,
        getters: &[(&str, NativeFunction)],
    ) {
        for &(name, getter) in getters {
            let accessor = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(getter),
                properties: Self::function_metadata(&format!("get {name}"), 0.0),
                ..JsObject::default()
            });
            objects[target.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    value: JsValue::Undefined,
                    writable: false,
                    getter: Some(accessor),
                    setter: None,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
    }

    /// `TextEncoder`, `TextDecoder` (Encoding Standard) and `DataView`
    /// (ECMAScript 25.2.5).
    ///
    /// The ECMAScript binary-data intrinsics: `ArrayBuffer` and its
    /// `isView`, `SharedArrayBuffer` and `DataView` (ECMA-262 25.1 and 25.2).
    /// `ArrayBuffer` is installed first, because a `DataView` is built over it.
    #[allow(clippy::too_many_lines)]
    fn install_binary_data(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> (ObjectId, ObjectId, ObjectId) {
        // `ArrayBuffer` comes first because it is the buffer every binary
        // format constructs a `DataView` over, and a `DataView` a script cannot
        // build is a global that exists and cannot be used.
        let (array_buffer_prototype, array_buffer_constructor) = Self::install_host_interface(
            objects,
            global,
            object_prototype,
            function_prototype,
            "ArrayBuffer",
            ObjectHost::ArrayBufferConstructor,
            &[("slice", NativeFunction::ArrayBufferSlice)],
            "ArrayBuffer",
        );
        Self::install_getters(
            objects,
            function_prototype,
            array_buffer_prototype,
            &[
                ("byteLength", NativeFunction::ArrayBufferByteLengthGetter),
                (
                    "maxByteLength",
                    NativeFunction::ArrayBufferMaxByteLengthGetter,
                ),
                ("resizable", NativeFunction::ArrayBufferResizableGetter),
                ("detached", NativeFunction::ArrayBufferDetachedGetter),
                ("immutable", NativeFunction::ArrayBufferImmutableGetter),
            ],
        );
        for (name, function, arity) in [
            ("resize", NativeFunction::ArrayBufferResize, 1.0),
            ("transfer", NativeFunction::ArrayBufferTransfer, 0.0),
            (
                "transferToFixedLength",
                NativeFunction::ArrayBufferTransferToFixedLength,
                0.0,
            ),
            (
                "transferToImmutable",
                NativeFunction::ArrayBufferTransferToImmutable,
                0.0,
            ),
            (
                "sliceToImmutable",
                NativeFunction::ArrayBufferSliceToImmutable,
                2.0,
            ),
        ] {
            let method = Self::install_native_method(objects, function_prototype, function, arity);
            objects[array_buffer_prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        // §25.1.4.1 and §25.2.2.1: `ArrayBuffer(length)` and
        // `DataView(buffer [, byteOffset [, byteLength]])` both have a `length`
        // of 1.
        Self::install_length(objects, array_buffer_constructor, 1.0);
        // §25.1.5.3: `get ArrayBuffer[@@species]` returns `this`.
        Self::install_species_getter(
            objects,
            function_prototype,
            array_buffer_constructor,
            NativeFunction::ArrayBufferSpecies,
        );
        // §25.2: `SharedArrayBuffer`, the same host with its own brand, growable
        // through `grow`, and its own species getter.
        let (shared_prototype, shared_constructor) = Self::install_host_interface(
            objects,
            global,
            object_prototype,
            function_prototype,
            "SharedArrayBuffer",
            ObjectHost::SharedArrayBufferConstructor,
            &[],
            "SharedArrayBuffer",
        );
        Self::install_getters(
            objects,
            function_prototype,
            shared_prototype,
            &[
                (
                    "byteLength",
                    NativeFunction::SharedArrayBufferByteLengthGetter,
                ),
                ("growable", NativeFunction::SharedArrayBufferGrowableGetter),
                (
                    "maxByteLength",
                    NativeFunction::SharedArrayBufferMaxByteLengthGetter,
                ),
            ],
        );
        for (name, function, arity) in [
            ("grow", NativeFunction::SharedArrayBufferGrow, 1.0),
            ("slice", NativeFunction::SharedArrayBufferSlice, 2.0),
        ] {
            let method = Self::install_native_method(objects, function_prototype, function, arity);
            objects[shared_prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        Self::install_length(objects, shared_constructor, 1.0);
        Self::install_species_getter(
            objects,
            function_prototype,
            shared_constructor,
            NativeFunction::ArrayBufferSpecies,
        );
        // §25.1.5.1: `ArrayBuffer.isView` is a static, bound to the constructor
        // the way `Array.isArray` is.
        let is_view = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::BoundFunction {
                function: NativeFunction::ArrayBufferIsView,
                receiver: array_buffer_constructor,
            },
            properties: Self::function_metadata("isView", 1.0),
            ..JsObject::default()
        });
        objects[array_buffer_constructor.0].properties.insert(
            "isView",
            PropertyDescriptor::builtin(JsValue::Object(is_view)),
        );

        let (data_view_prototype, data_view_constructor) = Self::install_host_interface(
            objects,
            global,
            object_prototype,
            function_prototype,
            "DataView",
            ObjectHost::DataViewConstructor,
            &[
                ("getInt8", NativeFunction::DataViewGetInt8),
                ("getUint8", NativeFunction::DataViewGetUint8),
                ("getInt16", NativeFunction::DataViewGetInt16),
                ("getUint16", NativeFunction::DataViewGetUint16),
                ("getInt32", NativeFunction::DataViewGetInt32),
                ("getUint32", NativeFunction::DataViewGetUint32),
                ("getFloat32", NativeFunction::DataViewGetFloat32),
                ("getFloat16", NativeFunction::DataViewGetFloat16),
                ("getFloat64", NativeFunction::DataViewGetFloat64),
                ("getBigInt64", NativeFunction::DataViewGetBigInt64),
                ("getBigUint64", NativeFunction::DataViewGetBigUint64),
                ("setInt8", NativeFunction::DataViewSetInt8),
                ("setUint8", NativeFunction::DataViewSetUint8),
                ("setInt16", NativeFunction::DataViewSetInt16),
                ("setUint16", NativeFunction::DataViewSetUint16),
                ("setInt32", NativeFunction::DataViewSetInt32),
                ("setUint32", NativeFunction::DataViewSetUint32),
                ("setFloat16", NativeFunction::DataViewSetFloat16),
                ("setFloat32", NativeFunction::DataViewSetFloat32),
                ("setFloat64", NativeFunction::DataViewSetFloat64),
                ("setBigInt64", NativeFunction::DataViewSetBigInt64),
                ("setBigUint64", NativeFunction::DataViewSetBigUint64),
            ],
            "DataView",
        );
        Self::install_getters(
            objects,
            function_prototype,
            data_view_prototype,
            &[
                ("buffer", NativeFunction::DataViewBufferGetter),
                ("byteLength", NativeFunction::DataViewByteLengthGetter),
                ("byteOffset", NativeFunction::DataViewByteOffsetGetter),
            ],
        );
        Self::install_length(objects, data_view_constructor, 1.0);
        // ECMAScript constructor prototype properties are immutable (unlike
        // the shared WebIDL installer defaults). Keep the originals as realm
        // intrinsics even if a global constructor binding is replaced.
        for (constructor, prototype) in [
            (array_buffer_constructor, array_buffer_prototype),
            (shared_constructor, shared_prototype),
            (data_view_constructor, data_view_prototype),
        ] {
            objects[constructor.0].properties.insert(
                "prototype",
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(prototype),
                    writable: false,
                    enumerable: false,
                    configurable: false,
                },
            );
        }
        (
            array_buffer_prototype,
            shared_prototype,
            data_view_prototype,
        )
    }

    /// `TextEncoder` and `TextDecoder` (WHATWG Encoding). `TextEncoder` is
    /// UTF-8 only, so its instances carry no state. `TextDecoder` keeps its
    /// label, its `fatal` flag, and the bytes a streaming decode held back. Both
    /// are browser interfaces, so only the page's realm has them.
    #[allow(clippy::too_many_lines)]
    fn install_encoding(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) {
        let encoder_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (method, native) in [
            ("encode", NativeFunction::TextEncoderEncode),
            ("encodeInto", NativeFunction::TextEncoderEncodeInto),
        ] {
            let function = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(native),
                ..JsObject::default()
            });
            objects[encoder_prototype.0].properties.insert(
                method.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(function)),
            );
        }
        // `TextEncoder.prototype.encoding` is always "utf-8": the constructor
        // takes no arguments, and a UTF-8-only encoder is the whole interface.
        objects[encoder_prototype.0].properties.insert(
            "encoding",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::String(("utf-8".to_owned()).into()),
                writable: false,
                enumerable: true,
                configurable: true,
            },
        );
        let encoder = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::TextEncoderConstructor,
            ..JsObject::default()
        });
        objects[encoder.0].properties.insert(
            "prototype",
            PropertyDescriptor::builtin(JsValue::Object(encoder_prototype)),
        );
        objects[encoder_prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(encoder)),
        );
        objects[global.0].properties.insert(
            "TextEncoder",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(encoder),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );

        // `TextDecoder.prototype.encoding` and `.fatal` are read-only accessor
        // properties in the spec whose answers depend on the label the
        // constructor was given, so the prototype carries no value for them: the
        // constructor installs an own non-writable data property per instance.
        // A prototype default would be a lie for every non-default label.
        let decoder_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        let decode = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::TextDecoderDecode),
            ..JsObject::default()
        });
        objects[decoder_prototype.0].properties.insert(
            "decode",
            PropertyDescriptor::builtin(JsValue::Object(decode)),
        );
        let decoder = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::TextDecoderConstructor,
            ..JsObject::default()
        });
        objects[decoder.0].properties.insert(
            "prototype",
            PropertyDescriptor::builtin(JsValue::Object(decoder_prototype)),
        );
        objects[decoder_prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(decoder)),
        );
        objects[global.0].properties.insert(
            "TextDecoder",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(decoder),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
    }

    /// Give `constructor` a `get [Symbol.species]` accessor whose getter is
    /// `getter`, a native that returns `this` (non-enumerable, configurable).
    fn install_species_getter(
        objects: &mut ObjectSlots,
        function_prototype: ObjectId,
        constructor: ObjectId,
        getter: NativeFunction,
    ) {
        let accessor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(getter),
            properties: Self::function_metadata("get [Symbol.species]", 0.0),
            ..JsObject::default()
        });
        let species = JsSymbol::well_known("@@species");
        objects[constructor.0].symbols.insert(
            species.id(),
            (
                species,
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: Some(accessor),
                    setter: None,
                    value: JsValue::Undefined,
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
    }

    /// Give a built-in constructor or function its `length` own property
    /// (non-writable, non-enumerable, configurable).
    fn install_length(objects: &mut ObjectSlots, function: ObjectId, length: f64) {
        objects[function.0].properties.insert(
            "length",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Number(length),
                writable: false,
                enumerable: false,
                configurable: true,
            },
        );
    }

    /// `%AsyncIteratorPrototype%[@@asyncDispose]` (explicit resource management).
    fn install_async_iterator_dispose(
        objects: &mut ObjectSlots,
        async_iterator: ObjectId,
        function_prototype: ObjectId,
    ) {
        let dispose = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::AsyncIteratorPrototypeDispose),
            properties: Self::function_metadata("[Symbol.asyncDispose]", 0.0),
            ..JsObject::default()
        });
        let dispose_symbol = JsSymbol::well_known("@@asyncDispose");
        objects[async_iterator.0].symbols.insert(
            dispose_symbol.id(),
            (
                dispose_symbol,
                PropertyDescriptor::builtin(JsValue::Object(dispose)),
            ),
        );
    }

    /// `%AsyncIteratorPrototype%` with `[Symbol.asyncIterator]`, and its
    /// descendants `%AsyncGeneratorPrototype%` (ECMA-262 27.6.1) and
    /// `%AsyncFromSyncIteratorPrototype%` (27.1.4). Returns those two.
    fn install_async_iteration(
        objects: &mut ObjectSlots,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> (ObjectId, ObjectId) {
        let async_iterator = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        let self_iterator = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::IteratorPrototypeIterator),
            ..JsObject::default()
        });
        let symbol = JsSymbol::well_known("@@asyncIterator");
        objects[async_iterator.0].symbols.insert(
            symbol.id(),
            (
                symbol.clone(),
                PropertyDescriptor::builtin(JsValue::Object(self_iterator)),
            ),
        );

        Self::install_async_iterator_dispose(objects, async_iterator, function_prototype);

        let generator = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(async_iterator),
            ..JsObject::default()
        });
        Self::install_methods(
            objects,
            generator,
            function_prototype,
            [
                ("next", NativeFunction::AsyncGeneratorNext),
                ("return", NativeFunction::AsyncGeneratorReturn),
                ("throw", NativeFunction::AsyncGeneratorThrow),
            ],
        );
        Self::set_one_parameter_lengths(objects, generator, &["next", "return", "throw"]);
        let tag = JsSymbol::well_known("@@toStringTag");
        objects[generator.0].symbols.insert(
            tag.id(),
            (
                tag,
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::String(("AsyncGenerator".to_owned()).into()),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );

        let from_sync = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(async_iterator),
            ..JsObject::default()
        });
        Self::install_methods(
            objects,
            from_sync,
            function_prototype,
            [
                ("next", NativeFunction::AsyncFromSyncNext),
                ("return", NativeFunction::AsyncFromSyncReturn),
                ("throw", NativeFunction::AsyncFromSyncThrow),
            ],
        );
        Self::set_one_parameter_lengths(objects, from_sync, &["next", "return", "throw"]);

        (generator, from_sync)
    }

    /// Install the realm-local intrinsic constructor and its non-callable
    /// prototype. Generator functions additionally link the generator-object
    /// prototype; no constructor is exposed on the global object.
    fn install_dynamic_function_kind(
        objects: &mut ObjectSlots,
        global: ObjectId,
        function_prototype: ObjectId,
        kind: FunctionKind,
        generator: Option<ObjectId>,
    ) -> ObjectId {
        let name = match kind {
            FunctionKind::Generator => "GeneratorFunction",
            FunctionKind::Async => "AsyncFunction",
            FunctionKind::AsyncGenerator => "AsyncGeneratorFunction",
            FunctionKind::Normal => unreachable!("ordinary Function is already installed"),
        };
        let ordinary = match objects[global.0]
            .properties
            .get("Function")
            .map(|descriptor| &descriptor.value)
        {
            Some(JsValue::Object(id)) => *id,
            _ => unreachable!("Function is installed before coroutine intrinsics"),
        };
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            ..JsObject::default()
        });
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(ordinary),
            host: ObjectHost::FunctionConstructor(kind),
            properties: Self::function_metadata(name, 1.0),
            ..JsObject::default()
        });
        let link = |value: JsValue, configurable: bool| PropertyDescriptor {
            empty_accessor: false,
            getter: None,
            setter: None,
            value,
            writable: false,
            enumerable: false,
            configurable,
        };
        objects[constructor.0]
            .properties
            .insert("prototype", link(JsValue::Object(prototype), false));
        objects[prototype.0]
            .properties
            .insert("constructor", link(JsValue::Object(constructor), true));
        if let Some(generator) = generator {
            objects[prototype.0]
                .properties
                .insert("prototype", link(JsValue::Object(generator), true));
            objects[generator.0]
                .properties
                .insert("constructor", link(JsValue::Object(prototype), true));
        }
        let tag = JsSymbol::well_known("@@toStringTag");
        objects[prototype.0].symbols.insert(
            tag.id(),
            (tag, link(JsValue::String(JsString::from_key(name)), true)),
        );
        prototype
    }

    /// Give the methods of `target` named in `names` the spec `length` of one.
    /// [`Self::builtin_arity`] goes by name alone, so it cannot tell a
    /// generator's `next` (one parameter) from an iterator helper's (none).
    fn set_one_parameter_lengths(objects: &mut ObjectSlots, target: ObjectId, names: &[&str]) {
        for name in names {
            let Some(JsValue::Object(method)) = objects[target.0]
                .properties
                .get(name)
                .map(|descriptor| descriptor.value.clone())
            else {
                continue;
            };
            objects[method.0].properties.insert(
                "length",
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Number(1.0),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
    }

    /// Give `target` one builtin method object per `(name, function)` pair.
    fn install_methods<const N: usize>(
        objects: &mut ObjectSlots,
        target: ObjectId,
        function_prototype: ObjectId,
        methods: [(&str, NativeFunction); N],
    ) {
        for (name, function) in methods {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[target.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
    }

    /// `%GeneratorPrototype%` (ECMA-262 §27.5.1): inherits the iterator
    /// helpers and `[Symbol.iterator]` from `%IteratorPrototype%`.
    fn install_generator(
        objects: &mut ObjectSlots,
        function_prototype: ObjectId,
        iterator_prototype: ObjectId,
    ) -> ObjectId {
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(iterator_prototype),
            ..JsObject::default()
        });
        for (name, function) in [
            ("next", NativeFunction::GeneratorNext),
            ("return", NativeFunction::GeneratorReturn),
            ("throw", NativeFunction::GeneratorThrow),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        Self::set_one_parameter_lengths(objects, prototype, &["next", "return", "throw"]);
        let tag = JsSymbol::well_known("@@toStringTag");
        objects[prototype.0].symbols.insert(
            tag.id(),
            (
                tag,
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::String(("Generator".to_owned()).into()),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
        prototype
    }

    /// Installs the `console` object with the standard logging methods.
    ///
    /// Messages are buffered in the runtime and drained by the embedding; the
    /// interpreter never touches I/O itself.
    /// Install the `Iterator` global, `%IteratorPrototype%` (helper methods),
    /// and `%IteratorHelperPrototype%`. Returns both prototypes.
    #[allow(clippy::too_many_lines)]
    fn install_iterator(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> (ObjectId, ObjectId, ObjectId, ObjectId) {
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        let helper_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(prototype),
            ..JsObject::default()
        });
        // Each method carries its spec `length`, set here because the name-based
        // arity table cannot tell `Iterator.concat` (0) from `Array.prototype.concat` (1).
        for (name, function, arity) in [
            ("map", NativeFunction::IteratorMap, 1.0),
            ("filter", NativeFunction::IteratorFilter, 1.0),
            ("take", NativeFunction::IteratorTake, 1.0),
            ("drop", NativeFunction::IteratorDrop, 1.0),
            ("flatMap", NativeFunction::IteratorFlatMap, 1.0),
            ("reduce", NativeFunction::IteratorReduce, 1.0),
            ("toArray", NativeFunction::IteratorToArray, 0.0),
            ("forEach", NativeFunction::IteratorForEach, 1.0),
            ("some", NativeFunction::IteratorSome, 1.0),
            ("every", NativeFunction::IteratorEvery, 1.0),
            ("find", NativeFunction::IteratorFind, 1.0),
            ("includes", NativeFunction::IteratorIncludes, 1.0),
            ("join", NativeFunction::IteratorJoin, 1.0),
            ("chunks", NativeFunction::IteratorChunks, 1.0),
            ("windows", NativeFunction::IteratorWindows, 1.0),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[method.0].properties.insert(
                "length",
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Number(arity),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            );
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        let self_iterator = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::IteratorPrototypeIterator),
            ..JsObject::default()
        });
        let symbol = JsSymbol::well_known("@@iterator");
        objects[prototype.0].symbols.insert(
            symbol.id(),
            (
                symbol.clone(),
                PropertyDescriptor::builtin(JsValue::Object(self_iterator)),
            ),
        );
        // `%IteratorPrototype%[@@dispose]` (explicit resource management), which is
        // named `[Symbol.dispose]` and takes no arguments.
        let dispose = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::IteratorPrototypeDispose),
            properties: Self::function_metadata("[Symbol.dispose]", 0.0),
            ..JsObject::default()
        });
        let dispose_symbol = JsSymbol::well_known("@@dispose");
        objects[prototype.0].symbols.insert(
            dispose_symbol.id(),
            (
                dispose_symbol,
                PropertyDescriptor::builtin(JsValue::Object(dispose)),
            ),
        );
        // `%IteratorHelperPrototype%` and `%WrapForValidIteratorPrototype%` each
        // carry their own `next`/`return` pair (ECMA-262 27.1.2.1, 27.1.3.2).
        let wrap_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(prototype),
            ..JsObject::default()
        });
        for (target, methods) in [
            (
                helper_prototype,
                [
                    ("next", NativeFunction::IteratorHelperNext),
                    ("return", NativeFunction::IteratorHelperReturn),
                ],
            ),
            (
                wrap_prototype,
                [
                    ("next", NativeFunction::IteratorWrapNext),
                    ("return", NativeFunction::IteratorWrapReturn),
                ],
            ),
        ] {
            for (name, function) in methods {
                let method = ObjectId(objects.len());
                objects.push(JsObject {
                    prototype: Some(function_prototype),
                    host: ObjectHost::NativeFunction(function),
                    ..JsObject::default()
                });
                objects[target.0].properties.insert(
                    name.to_owned(),
                    PropertyDescriptor::builtin(JsValue::Object(method)),
                );
            }
        }
        objects[helper_prototype.0].symbols.insert(
            symbol.id(),
            (
                symbol,
                PropertyDescriptor::builtin(JsValue::Object(self_iterator)),
            ),
        );
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::IteratorConstructor),
            ..JsObject::default()
        });
        for (name, function, arity) in [
            ("from", NativeFunction::IteratorFrom, 1.0),
            ("concat", NativeFunction::IteratorConcat, 0.0),
            ("zip", NativeFunction::IteratorZip, 1.0),
            ("zipKeyed", NativeFunction::IteratorZipKeyed, 1.0),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[method.0].properties.insert(
                "length",
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Number(arity),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            );
            objects[constructor.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        objects[constructor.0].properties.insert(
            "length",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Number(0.0),
                writable: false,
                enumerable: false,
                configurable: true,
            },
        );
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[global.0].properties.insert(
            "Iterator",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        // The Iterator prototype has two special accessors. Their setters permit
        // an own property on descendants but reject writes to this prototype.
        for (key, get_native, set_native, get_name, set_name) in [
            (
                None,
                NativeFunction::IteratorConstructorGet,
                NativeFunction::IteratorConstructorSet,
                "get constructor",
                "set constructor",
            ),
            (
                Some(JsSymbol::well_known("@@toStringTag")),
                NativeFunction::IteratorTagGet,
                NativeFunction::IteratorTagSet,
                "get [Symbol.toStringTag]",
                "set [Symbol.toStringTag]",
            ),
        ] {
            let getter = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(get_native),
                properties: Self::function_metadata(get_name, 0.0),
                ..JsObject::default()
            });
            let setter = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(set_native),
                properties: Self::function_metadata(set_name, 1.0),
                ..JsObject::default()
            });
            let descriptor = PropertyDescriptor {
                empty_accessor: false,
                value: JsValue::Undefined,
                writable: false,
                getter: Some(getter),
                setter: Some(setter),
                enumerable: false,
                configurable: true,
            };
            if let Some(symbol) = key {
                objects[prototype.0]
                    .symbols
                    .insert(symbol.id(), (symbol, descriptor));
            } else {
                objects[prototype.0]
                    .properties
                    .insert("constructor", descriptor);
            }
        }
        (prototype, helper_prototype, wrap_prototype, constructor)
    }

    /// Attach spec-visible `name`/`length` own properties to built-in
    /// functions and `X.prototype.constructor` back-references that the
    /// individual install loops omit.
    #[allow(
        clippy::too_many_lines,
        reason = "builtin metadata is a single bootstrap pass"
    )]
    fn install_builtin_metadata(objects: &mut ObjectSlots, base: usize) {
        let mut names: Vec<Option<String>> = vec![None; objects.len()];
        let mut prototype_owner: Vec<Option<ObjectId>> = vec![None; objects.len()];
        let mut callable: Vec<bool> = vec![false; objects.len()];
        for (index, object) in (base..).zip(objects.iter_from(base)) {
            // One answer, from one list. This used to be a second hand-written
            // copy of the callable-host set, and it had drifted from the first:
            // `ArrayBuffer`, `DataView`, `TextEncoder` and `TextDecoder` were
            // missing from *both* copies at the same time, so `typeof
            // ArrayBuffer` answered `"object"` and the constructor had no `name`
            // and no `length`. Two lists cannot be kept in agreement by review;
            // one [`Self::is_callable_host`] can, because a new constructor
            // variant now fails to compile in exactly one place.
            callable[index] = object.host.is_callable();
            for (key, descriptor) in &object.properties {
                let JsValue::Object(target) = &descriptor.value else {
                    continue;
                };
                if names[target.0].is_none() {
                    names[target.0] = Some(key.as_str().to_owned());
                }
                if key.as_str() == "prototype" && prototype_owner[target.0].is_none() {
                    prototype_owner[target.0] = Some(ObjectId(index));
                }
            }
            for (symbol, descriptor) in object.symbols.values() {
                let JsValue::Object(target) = &descriptor.value else {
                    continue;
                };
                if names[target.0].is_none()
                    && let Some(description) = symbol.description().map(JsString::to_key)
                {
                    // A well-known symbol is named by its specification name, which the
                    // engine stores as `@@iterator` and reports as `[Symbol.iterator]`.
                    names[target.0] = Some(match description.strip_prefix("@@") {
                        Some(well_known) => format!("[Symbol.{well_known}]"),
                        None => format!("[{description}]"),
                    });
                }
            }
        }
        for (index, object) in (base..).zip(objects.iter_mut_from(base)) {
            if let Some(owner) = prototype_owner[index]
                && callable[owner.0]
                && !object.properties.contains_key("constructor")
            {
                object.properties.insert(
                    "constructor",
                    PropertyDescriptor {
                        empty_accessor: false,
                        getter: None,
                        setter: None,
                        value: JsValue::Object(owner),
                        writable: true,
                        enumerable: false,
                        configurable: true,
                    },
                );
            }
            if !callable[index] {
                continue;
            }
            let name = names[index].clone().unwrap_or_default();
            if !object.properties.contains_key("length") {
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "builtin arities are tiny integers"
                )]
                let length = Self::builtin_arity(&name) as f64;
                object.properties.insert(
                    "length",
                    PropertyDescriptor {
                        empty_accessor: false,
                        getter: None,
                        setter: None,
                        value: JsValue::Number(length),
                        writable: false,
                        enumerable: false,
                        configurable: true,
                    },
                );
            }
            if !object.properties.contains_key("name") {
                object.properties.insert(
                    "name",
                    PropertyDescriptor {
                        empty_accessor: false,
                        getter: None,
                        setter: None,
                        value: JsValue::String(JsString::from_key(&name)),
                        writable: false,
                        enumerable: false,
                        configurable: true,
                    },
                );
            }
            object.properties.finalize_builtin_callable_order();
        }
    }

    /// Spec arity for the common built-in names; unknown names fall back to
    /// zero. A wrong arity only affects `length` assertions.
    ///
    /// **Every name here is a name the engine installs.** That is a checked
    /// invariant rather than a hope: the arity-table test in
    /// `runtime::tests` walks the realm and fails if a name in this table is not
    /// a callable the engine put there. The table used to carry forty names
    /// nothing installed - `String.prototype.codePointAt`, `Promise.all`,
    /// `Array.prototype.flat`, `Object.is`, and thirty-six more - which had no
    /// runtime effect at all (an absent name is never looked up) and a large
    /// documentation effect: it read as a capability list, so `codePointAt` looked
    /// implemented to anyone scanning the source, and an agent briefed that "the
    /// platform surface is mostly there" would believe it. A list of things that
    /// do not exist is worse than no list, so the list is now only the things
    /// that do.
    ///
    /// Adding a member means adding it here, and the test is what makes that
    /// necessary rather than optional: a method implemented and not listed gets a
    /// `length` of `0`, which is wrong but harmless, and a method listed and not
    /// implemented is a lie, which is not.
    #[allow(
        clippy::match_same_arms,
        clippy::too_many_lines,
        reason = "the arity groups read better split by feature area"
    )]
    fn builtin_arity(name: &str) -> usize {
        match name {
            "push"
            | "map"
            | "filter"
            | "forEach"
            | "some"
            | "every"
            | "find"
            | "findIndex"
            | "findLast"
            | "findLastIndex"
            | "includes"
            | "indexOf"
            | "lastIndexOf"
            | "charAt"
            | "charCodeAt"
            | "codePointAt"
            | "at"
            | "repeat"
            | "resolve"
            | "reject"
            | "catch"
            | "finally"
            | "get"
            | "has"
            | "add"
            | "union"
            | "intersection"
            | "difference"
            | "symmetricDifference"
            | "isSubsetOf"
            | "isSupersetOf"
            | "isDisjointFrom"
            | "bind"
            | "isArray"
            | "from"
            | "getOwnPropertyDescriptors"
            | "getOwnPropertySymbols"
            | "getPrototypeOf"
            | "hasOwnProperty"
            | "isPrototypeOf"
            | "propertyIsEnumerable"
            | "parseFloat"
            | "escape"
            | "unescape"
            | "encodeURI"
            | "encodeURIComponent"
            | "decodeURI"
            | "decodeURIComponent"
            | "isNaN"
            | "isFinite"
            | "parse"
            | "exec"
            | "test"
            | "toFixed"
            | "toPrecision"
            | "match"
            | "matchAll"
            | "search"
            | "localeCompare"
            | "startsWith"
            | "endsWith"
            | "sort"
            | "reduce"
            | "reduceRight"
            | "fill"
            | "flatMap"
            | "freeze"
            | "seal"
            | "preventExtensions"
            | "isFrozen"
            | "isSealed"
            | "isExtensible"
            | "getOwnPropertyNames"
            // Math (ECMA-262 21.3.2): one argument.
            | "abs" | "acos" | "acosh" | "asin" | "asinh" | "atan" | "atanh" | "cbrt"
            | "ceil" | "clz32" | "cos" | "cosh" | "exp" | "expm1" | "floor" | "fround" | "f16round"
            | "log" | "log1p" | "log10" | "log2" | "round" | "sign" | "sin" | "sinh"
            | "sqrt" | "sumPrecise" | "tan" | "tanh" | "trunc" => 1,
            // DataView accessors (ECMA-262 25.2.4): a getter takes the request
            // index, and a setter takes the index and the value.
            "getInt8" | "getUint8" | "getInt16" | "getUint16" | "getInt32" | "getUint32"
            | "getFloat16" | "getFloat32" | "getFloat64" | "getBigInt64" | "getBigUint64" => 1,
            "setInt8" | "setUint8" | "setInt16" | "setUint16" | "setInt32" | "setUint32"
            | "setFloat16" | "setFloat32" | "setFloat64" | "setBigInt64" | "setBigUint64" => 2,
            // Array, String and Object members whose `length` is one (ECMA-262
            // 23.1.3.1, 22.1.3.1, 20.1.2.x and B.2.2.x).
            "concat" | "unshift" | "join" | "fromEntries" | "__lookupGetter__"
            | "__lookupSetter__" | "toSorted" | "fromAsync" | "padStart" | "padEnd"
            | "fromCharCode" | "fromCodePoint" | "raw" | "anchor" | "fontcolor"
            | "fontsize" | "link" => 1,
            // Math (ECMA-262 21.3.2): two arguments.
            "atan2" | "hypot" | "imul" | "max" | "min" | "pow" => 2,
            "then"
            | "set"
            | "apply"
            | "create"
            | "defineProperties"
            | "replace"
            | "replaceAll"
            | "split"
            | "slice"
            | "substring"
            | "substr"
            | "splice"
            | "parseInt"
            | "assign"
            | "getOwnPropertyDescriptor"
            | "setPrototypeOf"
            | "copyWithin"
            | "toSpliced"
            | "with"
            | "fromBase64"
            | "fromHex"
            | "setFromBase64"
            | "setFromHex"
            | "hasOwn"
            | "__defineGetter__"
            | "__defineSetter__"
            | "groupBy"
            | "is" => 2,
            "defineProperty" => 3,
            // Date setters (ECMA-262 21.4.4.20-28, B.2.3.2) and `toJSON` (21.4.4.37).
            "setDate" | "setMilliseconds" | "setTime" | "setUTCDate" | "setUTCMilliseconds"
            | "setYear" | "toJSON" => 1,
            "setMonth" | "setSeconds" | "setUTCMonth" | "setUTCSeconds" => 2,
            "setFullYear" | "setMinutes" | "setUTCFullYear" | "setUTCMinutes" => 3,
            "setHours" | "setUTCHours" => 4,
            "construct" | "compile" => 2,
            "toString" | "valueOf" | "toISOString" | "toUTCString" | "toDateString" | "now"
            | "getTime" | "getFullYear" | "getUTCFullYear" | "getMonth" | "getUTCMonth"
            | "getDate" | "getUTCDate" | "getDay" | "getUTCDay" | "getHours" | "getUTCHours"
            | "getMinutes" | "getUTCMinutes" | "getSeconds" | "getUTCSeconds"
            | "getMilliseconds" | "getUTCMilliseconds" | "getTimezoneOffset" | "pop" | "shift"
            | "clear" | "next" | "return" | "random" | "flat" | "keys" | "values" | "entries"
            | "toArray" | "toLowerCase" | "toUpperCase" | "toBase64" | "toHex" | "normalize" => 0,
            "Object" | "Function" | "Array" | "String" | "Number" | "Boolean" | "Error"
            | "TypeError" | "RangeError" | "SyntaxError" | "ReferenceError" | "EvalError"
            | "URIError" | "Promise" | "ArrayBuffer" | "DataView" | "Symbol" | "Map" | "Set"
            | "WeakMap" | "WeakSet" | "Iterator" | "Uint8Array" | "Uint8ClampedArray"
            | "Int8Array" | "Uint16Array" | "Int16Array" | "Uint32Array" | "Int32Array"
            | "Float16Array" | "Float32Array" | "Float64Array" => 1,
            "BigInt" => 1,
            // ECMA-262 19.2.1 `eval(x)`.
            "eval" => 1,
            "Date" | "UTC" => 7,
            "RegExp" | "asIntN" | "asUintN" => 2,
            _ => 0,
        }
    }

    fn install_console(objects: &mut ObjectSlots, global: ObjectId) {
        let console = ObjectId(objects.len());
        objects.push(JsObject::default());
        for (name, function) in [
            ("debug", NativeFunction::ConsoleDebug),
            ("error", NativeFunction::ConsoleError),
            ("info", NativeFunction::ConsoleInfo),
            ("log", NativeFunction::ConsoleLog),
            ("warn", NativeFunction::ConsoleWarn),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                host: ObjectHost::BoundFunction {
                    function,
                    receiver: console,
                },
                ..JsObject::default()
            });
            objects[console.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(method),
                    writable: true,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
        objects[global.0].properties.insert(
            "console",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(console),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
    }

    /// Installs the global timer functions (`setTimeout`, `setInterval`, and
    /// the animation-frame pair).
    ///
    /// The runtime only records callback identities and requested delays;
    /// actual scheduling belongs to the embedding, which drains pending
    /// timer requests after each script execution.
    fn install_timers(objects: &mut ObjectSlots, global: ObjectId) {
        for (name, function) in [
            ("setTimeout", NativeFunction::SetTimeout),
            ("setInterval", NativeFunction::SetInterval),
            ("clearTimeout", NativeFunction::ClearTimeout),
            ("clearInterval", NativeFunction::ClearInterval),
            (
                "requestAnimationFrame",
                NativeFunction::RequestAnimationFrame,
            ),
            ("cancelAnimationFrame", NativeFunction::CancelAnimationFrame),
            ("addEventListener", NativeFunction::AddEventListener),
            ("removeEventListener", NativeFunction::RemoveEventListener),
            ("dispatchEvent", NativeFunction::DispatchEvent),
        ] {
            Self::define_global_function(objects, global, name, function);
        }
    }

    /// Install one Web Storage area with the `Storage` method set. The area's
    /// entries are its own properties, so the ordinary own-key machinery gives
    /// `key(n)` insertion order and `Object.keys` enumeration for free.
    fn install_storage(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> ObjectId {
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (method, function) in [
            ("getItem", NativeFunction::StorageGetItem),
            ("setItem", NativeFunction::StorageSetItem),
            ("removeItem", NativeFunction::StorageRemoveItem),
            ("clear", NativeFunction::StorageClear),
            ("key", NativeFunction::StorageKey),
        ] {
            let function_object = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                method.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(function_object)),
            );
        }
        let tag = JsSymbol::well_known("@@toStringTag");
        objects[prototype.0].symbols.insert(
            tag.id(),
            (
                tag,
                PropertyDescriptor::builtin(JsValue::String(("Storage".to_owned()).into())),
            ),
        );
        // The interface object itself. Pages feature-detect with
        // `typeof Storage`, patch `Storage.prototype`, or use
        // `instanceof Storage`; only the prototype link is observable.
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::StorageConstructor),
            ..JsObject::default()
        });
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[global.0].properties.insert(
            "Storage",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        prototype
    }

    /// Install one Web Storage area. Its entries are its own properties, so
    /// `length` is just the own-key count and `key(n)` follows the shared
    /// insertion order of the ordinary property table.
    fn install_storage_area(
        objects: &mut ObjectSlots,
        global: ObjectId,
        storage_prototype: ObjectId,
        name: &str,
    ) {
        let storage = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(storage_prototype),
            host: ObjectHost::Storage,
            ..JsObject::default()
        });
        objects[global.0].properties.insert(
            name.to_owned(),
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(storage),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
    }

    fn install_location(
        objects: &mut ObjectSlots,
        global: ObjectId,
        document: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
        url: &Url,
    ) -> ObjectId {
        let location = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            host: ObjectHost::Location(Box::new(url.clone())),
            ..JsObject::default()
        });
        let to_string = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::LocationToString),
            ..JsObject::default()
        });
        objects[location.0].properties.insert(
            "toString",
            PropertyDescriptor::builtin(JsValue::Object(to_string)),
        );
        for (name, function) in [
            ("assign", NativeFunction::LocationAssign),
            ("replace", NativeFunction::LocationReplace),
            ("reload", NativeFunction::LocationReload),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::BoundFunction {
                    function,
                    receiver: location,
                },
                ..JsObject::default()
            });
            objects[location.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        for (name, value) in location_components(url) {
            if name != "href" {
                objects[location.0].properties.insert(
                    name.to_owned(),
                    PropertyDescriptor::builtin(JsValue::String(value.into())),
                );
            }
        }
        // HTML [LegacyUnforgeable] and [PutForwards=href] attributes. Install
        // actual accessor functions so reflective and ordinary writes share
        // the same WebIDL setter and cannot replace the Location identity.
        for (owner, name, getter, setter) in [
            (
                global,
                "location",
                NativeFunction::WindowLocationGetter,
                NativeFunction::WindowLocationSetter,
            ),
            (
                document,
                "location",
                NativeFunction::DocumentLocationGetter,
                NativeFunction::DocumentLocationSetter,
            ),
            (
                location,
                "href",
                NativeFunction::LocationHrefGetter,
                NativeFunction::LocationHrefSetter,
            ),
        ] {
            Self::install_attribute(
                objects,
                function_prototype,
                owner,
                name,
                getter,
                Some(setter),
            );
            objects[owner.0]
                .properties
                .get_mut(name)
                .expect("installed attribute")
                .configurable = false;
        }
        Self::install_window_context_attributes(objects, global, function_prototype);
        location
    }

    fn install_window_context_attributes(
        objects: &mut ObjectSlots,
        global: ObjectId,
        function_prototype: ObjectId,
    ) {
        // The top-level browsing context is its own parent and top window.
        for (name, getter, setter) in [
            (
                "self",
                NativeFunction::WindowSelfGetter,
                NativeFunction::WindowSelfSetter,
            ),
            (
                "parent",
                NativeFunction::WindowParentGetter,
                NativeFunction::WindowParentSetter,
            ),
            (
                "event",
                NativeFunction::WindowEventGetter,
                NativeFunction::WindowEventSetter,
            ),
        ] {
            Self::install_attribute(
                objects,
                function_prototype,
                global,
                name,
                getter,
                Some(setter),
            );
        }
        for name in ["window", "top"] {
            objects[global.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(global),
                    writable: false,
                    enumerable: true,
                    configurable: false,
                },
            );
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "the navigator interface and its reflected attributes install together"
    )]
    fn install_navigator(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
        array_prototype: ObjectId,
    ) {
        let navigator = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        // Site feature detection reads `navigator.userAgent`, not the HTTP
        // User-Agent header. Keeping the two in sync matters: Apple, banks and
        // many legacy sites branch their markup on a Chrome/Windows UA, and a
        // distinctive token like `rENDER/0.1` makes them serve a tablet or
        // fallback layout. The HTTP transport uses this same string.
        let user_agent = concat!(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) ",
            "AppleWebKit/537.36 (KHTML, like Gecko) ",
            "Chrome/120.0.0.0 Safari/537.36 rENDER/",
            env!("CARGO_PKG_VERSION")
        );
        for (name, value) in [
            ("userAgent", user_agent),
            ("appName", "Netscape"),
            (
                "appVersion",
                "5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
            ),
            ("platform", "Win32"),
            ("vendor", "Google Inc."),
            ("language", "zh-CN"),
        ] {
            objects[navigator.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::String((value.to_owned()).into())),
            );
        }
        // HTML §8.8.3: `navigator.languages` is a frozen array of BCP 47 tags
        // whose first entry equals `navigator.language`. Pages read it
        // unconditionally (`navigator.languages.some(...)`), so a missing
        // property throws before their bootstrap continues.
        let languages = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(array_prototype),
            host: ObjectHost::Array,
            ..JsObject::default()
        });
        for (index, tag) in ["zh-CN", "zh"].into_iter().enumerate() {
            objects[languages.0].properties.insert(
                index.to_string(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::String((tag.to_owned()).into()),
                    writable: false,
                    enumerable: true,
                    configurable: false,
                },
            );
        }
        objects[languages.0].properties.insert(
            "length",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Number(2.0),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[navigator.0].properties.insert(
            "languages",
            PropertyDescriptor::builtin(JsValue::Object(languages)),
        );
        let java_enabled = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::NavigatorJavaEnabled),
            ..JsObject::default()
        });
        objects[navigator.0].properties.insert(
            "javaEnabled",
            PropertyDescriptor::builtin(JsValue::Object(java_enabled)),
        );
        for (name, value) in [("cookieEnabled", true), ("onLine", true)] {
            objects[navigator.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Boolean(value)),
            );
        }
        for (name, value) in [
            ("hardwareConcurrency", 8.0),
            ("deviceMemory", 8.0),
            ("maxTouchPoints", 0.0),
        ] {
            objects[navigator.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Number(value)),
            );
        }
        // `navigator.mimeTypes` and `navigator.plugins` are always present in
        // browsers, even when empty. Baidu's UA detection reads
        // `navigator.mimeTypes.length` unconditionally, so leaving it
        // undefined aborts its bootstrap script.
        for property in ["mimeTypes", "plugins"] {
            let collection = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(object_prototype),
                ..JsObject::default()
            });
            objects[collection.0]
                .properties
                .insert("length", PropertyDescriptor::builtin(JsValue::Number(0.0)));
            for method in ["item", "namedItem"] {
                let function = ObjectId(objects.len());
                objects.push(JsObject {
                    prototype: Some(function_prototype),
                    host: ObjectHost::NativeFunction(NativeFunction::GlobalNoop),
                    ..JsObject::default()
                });
                objects[collection.0].properties.insert(
                    method.to_owned(),
                    PropertyDescriptor::builtin(JsValue::Object(function)),
                );
            }
            objects[navigator.0].properties.insert(
                property.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(collection)),
            );
        }
        // `navigator.serviceWorker` exists in every secure-context browsing
        // context. There is no service worker implementation, but the
        // container with a null controller is what feature-detecting pages
        // read (`navigator.serviceWorker.controller && ...`); leaving it
        // undefined throws where the platform returns null.
        let service_worker = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        objects[service_worker.0]
            .properties
            .insert("controller", PropertyDescriptor::builtin(JsValue::Null));
        objects[navigator.0].properties.insert(
            "serviceWorker",
            PropertyDescriptor::builtin(JsValue::Object(service_worker)),
        );
        objects[global.0].properties.insert(
            "navigator",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(navigator),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
    }

    /// Install the read-only screen metrics used by responsive site
    /// bootstrap code.  The renderer updates `innerWidth`/`innerHeight` from
    /// the live viewport; screen dimensions are a stable desktop baseline in
    /// this single-window embedding and remain useful for feature detection.
    fn install_screen(objects: &mut ObjectSlots, global: ObjectId, object_prototype: ObjectId) {
        let screen = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, value) in [
            ("width", 1_024.0),
            ("height", 768.0),
            ("availWidth", 1_024.0),
            ("availHeight", 768.0),
            ("colorDepth", 24.0),
            ("pixelDepth", 24.0),
        ] {
            objects[screen.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Number(value)),
            );
        }
        objects[global.0].properties.insert(
            "screen",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(screen),
                writable: false,
                enumerable: false,
                configurable: true,
            },
        );
    }

    fn install_performance(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) {
        let performance = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        let now = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::BoundFunction {
                function: NativeFunction::PerformanceNow,
                receiver: performance,
            },
            ..JsObject::default()
        });
        objects[performance.0]
            .properties
            .insert("now", PropertyDescriptor::builtin(JsValue::Object(now)));
        objects[performance.0].properties.insert(
            "timeOrigin",
            PropertyDescriptor::builtin(JsValue::Number(0.0)),
        );
        let timing = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        objects[timing.0].properties.insert(
            "navigationStart",
            PropertyDescriptor::builtin(JsValue::Number(0.0)),
        );
        objects[performance.0].properties.insert(
            "timing",
            PropertyDescriptor::builtin(JsValue::Object(timing)),
        );
        // The legacy `performance.navigation` (Navigation Timing Level 1). A
        // top-level load is `TYPE_NAVIGATE`; page ping code reads `.type`
        // directly and crashes without the object.
        let navigation = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, value) in [
            ("type", 0.0),
            ("redirectCount", 0.0),
            ("TYPE_NAVIGATE", 0.0),
            ("TYPE_RELOAD", 1.0),
            ("TYPE_BACK_FORWARD", 2.0),
            ("TYPE_RESERVED", 255.0),
        ] {
            objects[navigation.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Number(value)),
            );
        }
        objects[performance.0].properties.insert(
            "navigation",
            PropertyDescriptor::builtin(JsValue::Object(navigation)),
        );
        for (name, function) in [
            ("mark", NativeFunction::PerformanceMark),
            ("measure", NativeFunction::PerformanceMeasure),
            ("clearMarks", NativeFunction::PerformanceClearMarks),
            ("clearMeasures", NativeFunction::PerformanceClearMeasures),
            ("getEntries", NativeFunction::PerformanceGetEntries),
            (
                "getEntriesByType",
                NativeFunction::PerformanceGetEntriesByType,
            ),
            (
                "getEntriesByName",
                NativeFunction::PerformanceGetEntriesByName,
            ),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[performance.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        objects[global.0].properties.insert(
            "performance",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(performance),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
    }

    #[allow(
        clippy::too_many_lines,
        reason = "bootstrap tables read best as a single listing"
    )]
    fn install_object(objects: &mut ObjectSlots, global: ObjectId) -> ObjectId {
        let prototype = ObjectId(objects.len());
        objects.push(JsObject::default());
        for (name, function) in [
            (
                "hasOwnProperty",
                NativeFunction::ObjectPrototypeHasOwnProperty,
            ),
            (
                "isPrototypeOf",
                NativeFunction::ObjectPrototypeIsPrototypeOf,
            ),
            (
                "propertyIsEnumerable",
                NativeFunction::ObjectPrototypePropertyIsEnumerable,
            ),
            ("toString", NativeFunction::ObjectPrototypeToString),
            (
                "toLocaleString",
                NativeFunction::ObjectPrototypeToLocaleString,
            ),
            ("__defineGetter__", NativeFunction::ObjectDefineGetter),
            ("__defineSetter__", NativeFunction::ObjectDefineSetter),
            ("__lookupGetter__", NativeFunction::ObjectLookupGetter),
            ("__lookupSetter__", NativeFunction::ObjectLookupSetter),
            ("valueOf", NativeFunction::ObjectPrototypeValueOf),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(method),
                    writable: true,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
        let object = ObjectId(objects.len());
        objects.push(JsObject {
            host: ObjectHost::ObjectConstructor,
            ..JsObject::default()
        });
        // Annex B.2.2.1 `Object.prototype.__proto__`: an accessor pair, not a
        // data property. Frameworks and polyfills read and write it directly
        // (`node.__proto__[SYMBOL] = value`, `{ __proto__: base }`), and no
        // engine leaves it undefined.
        let mut proto_accessor = [None, None];
        for (slot, (function, name, length)) in proto_accessor.iter_mut().zip([
            (NativeFunction::ObjectProtoGetter, "get __proto__", 0.0),
            (NativeFunction::ObjectProtoSetter, "set __proto__", 1.0),
        ]) {
            let accessor = ObjectId(objects.len());
            objects.push(JsObject {
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            // ECMA-262 10.2.9 SetFunctionName gives accessors a `get `/`set ` prefix.
            for (key, value) in [
                ("length", JsValue::Number(length)),
                ("name", JsValue::String((name.to_owned()).into())),
            ] {
                objects[accessor.0].properties.insert(
                    key.to_owned(),
                    PropertyDescriptor {
                        empty_accessor: false,
                        getter: None,
                        setter: None,
                        value,
                        writable: false,
                        enumerable: false,
                        configurable: true,
                    },
                );
            }
            *slot = Some(accessor);
        }
        objects[prototype.0].properties.insert(
            "__proto__",
            PropertyDescriptor {
                empty_accessor: false,
                value: JsValue::Undefined,
                writable: false,
                getter: proto_accessor[0],
                setter: proto_accessor[1],
                enumerable: false,
                configurable: true,
            },
        );
        for (name, function) in [
            ("assign", NativeFunction::ObjectAssign),
            ("keys", NativeFunction::ObjectKeys),
            ("values", NativeFunction::ObjectValues),
            ("entries", NativeFunction::ObjectEntries),
            ("is", NativeFunction::ObjectSameValue),
            ("fromEntries", NativeFunction::ObjectFromEntries),
            ("groupBy", NativeFunction::ObjectGroupBy),
            ("create", NativeFunction::ObjectCreate),
            ("defineProperty", NativeFunction::ObjectDefineProperty),
            ("defineProperties", NativeFunction::ObjectDefineProperties),
            (
                "getOwnPropertyDescriptor",
                NativeFunction::ObjectGetOwnPropertyDescriptor,
            ),
            (
                "getOwnPropertyDescriptors",
                NativeFunction::ObjectGetOwnPropertyDescriptors,
            ),
            (
                "getOwnPropertyNames",
                NativeFunction::ObjectGetOwnPropertyNames,
            ),
            (
                "getOwnPropertySymbols",
                NativeFunction::ObjectGetOwnPropertySymbols,
            ),
            ("getPrototypeOf", NativeFunction::ObjectGetPrototypeOf),
            ("setPrototypeOf", NativeFunction::ObjectSetPrototypeOf),
            ("hasOwn", NativeFunction::ObjectHasOwn),
            ("preventExtensions", NativeFunction::ObjectPreventExtensions),
            ("seal", NativeFunction::ObjectSeal),
            ("freeze", NativeFunction::ObjectFreeze),
            ("isExtensible", NativeFunction::ObjectIsExtensible),
            ("isSealed", NativeFunction::ObjectIsSealed),
            ("isFrozen", NativeFunction::ObjectIsFrozen),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                host: ObjectHost::BoundFunction {
                    function,
                    receiver: object,
                },
                ..JsObject::default()
            });
            let length = match function {
                NativeFunction::ObjectKeys
                | NativeFunction::ObjectValues
                | NativeFunction::ObjectEntries
                | NativeFunction::ObjectFromEntries => Some(1.0),
                NativeFunction::ObjectSameValue | NativeFunction::ObjectGroupBy => Some(2.0),
                _ => None,
            };
            if let Some(length) = length {
                Self::install_length(objects, method, length);
            }
            objects[object.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        objects[object.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[global.0].properties.insert(
            "Object",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(object),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        Self::define_prototype_constructor(objects, prototype, object);
        prototype
    }

    /// ECMA-262 `String.prototype[Symbol.iterator]`, the only iterator String has
    /// (there is no `values` alias). Real bundles need it
    /// for `get-intrinsic`, which reads
    /// `getProto(getProto("x"[Symbol.iterator]()))` to capture
    /// `%IteratorPrototype%`; without it the lenient missing-host-call path
    /// answers `undefined` and the whole intrinsic table is lost.
    /// ECMA-262 Annex B.2.2 HTML methods on `String.prototype`: one native per
    /// row of [`HTML_METHODS`], named by its row.
    fn install_string_html(
        objects: &mut ObjectSlots,
        prototype: ObjectId,
        function_prototype: ObjectId,
    ) {
        for (index, &(name, _, _)) in HTML_METHODS.iter().enumerate() {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(NativeFunction::StrHtml(index)),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
    }

    fn install_string_iterator(
        objects: &mut ObjectSlots,
        prototype: ObjectId,
        function_prototype: ObjectId,
    ) {
        let iterator = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::StrIterator),
            ..JsObject::default()
        });
        let symbol = JsSymbol::well_known("@@iterator");
        objects[prototype.0].symbols.insert(
            symbol.id(),
            (
                symbol,
                PropertyDescriptor::builtin(JsValue::Object(iterator)),
            ),
        );
    }

    #[allow(
        clippy::too_many_lines,
        reason = "String.prototype is one table of method names, one row per method"
    )]
    fn install_string(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> ObjectId {
        let string = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::StringConstructor,
            ..JsObject::default()
        });
        objects[global.0].properties.insert(
            "String",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(string),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        for (name, function) in [
            ("fromCharCode", NativeFunction::StringFromCharCode),
            ("fromCodePoint", NativeFunction::StringFromCodePoint),
            ("raw", NativeFunction::StringRaw),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[string.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        // %String.prototype% is itself a String exotic object with empty
        // [[StringData]] (ECMA-262 22.1.3), not a bare ordinary object.
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            host: ObjectHost::StringPrimitive(JsString::from(String::new())),
            ..JsObject::default()
        });
        for (name, function) in [
            ("charAt", NativeFunction::StrCharAt),
            ("charCodeAt", NativeFunction::StrCharCodeAt),
            ("codePointAt", NativeFunction::StrCodePointAt),
            ("at", NativeFunction::StrAt),
            ("indexOf", NativeFunction::StrIndexOf),
            ("lastIndexOf", NativeFunction::StrLastIndexOf),
            ("includes", NativeFunction::StrIncludes),
            ("startsWith", NativeFunction::StrStartsWith),
            ("endsWith", NativeFunction::StrEndsWith),
            ("slice", NativeFunction::StrSlice),
            ("substring", NativeFunction::StrSubstring),
            ("substr", NativeFunction::StringSubstr),
            ("padStart", NativeFunction::StrPadStart),
            ("padEnd", NativeFunction::StrPadEnd),
            ("toLowerCase", NativeFunction::StrToLowerCase),
            ("toUpperCase", NativeFunction::StrToUpperCase),
            ("toLocaleLowerCase", NativeFunction::StrToLocaleLowerCase),
            ("toLocaleUpperCase", NativeFunction::StrToLocaleUpperCase),
            ("trim", NativeFunction::StrTrim),
            ("trimStart", NativeFunction::StrTrimStart),
            ("trimEnd", NativeFunction::StrTrimEnd),
            ("repeat", NativeFunction::StrRepeat),
            ("localeCompare", NativeFunction::StrLocaleCompare),
            ("normalize", NativeFunction::StrNormalize),
            ("split", NativeFunction::StrSplit),
            ("replace", NativeFunction::StrReplace),
            ("replaceAll", NativeFunction::StrReplaceAll),
            ("match", NativeFunction::StrMatch),
            ("matchAll", NativeFunction::StrMatchAll),
            ("search", NativeFunction::StrSearch),
            ("concat", NativeFunction::StrConcat),
            ("isWellFormed", NativeFunction::StrIsWellFormed),
            ("toWellFormed", NativeFunction::StrToWellFormed),
            ("toString", NativeFunction::StrToString),
            ("valueOf", NativeFunction::StrToString),
            ("forEach", NativeFunction::StrForEach),
            ("push", NativeFunction::StrPush),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        Self::install_string_iterator(objects, prototype, function_prototype);
        Self::install_string_html(objects, prototype, function_prototype);
        objects[string.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        Self::define_prototype_constructor(objects, prototype, string);
        prototype
    }

    /// `X.prototype.constructor === X` for builtin constructors.
    fn define_prototype_constructor(
        objects: &mut ObjectSlots,
        prototype: ObjectId,
        constructor: ObjectId,
    ) {
        objects[prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
    }

    /// The `name` and `length` own properties of a built-in function whose
    /// arity the name table cannot give (a symbol-keyed or a species method).
    pub(crate) fn function_metadata(name: &str, length: f64) -> PropertyMap {
        PropertyMap::fixed(PropertyLayout::Builtin, Self::callable_slots(name, length))
    }

    /// The slots of an anonymous promise callback participate in ordinary
    /// insertion order alongside any later script-defined keys.
    pub(crate) fn initialize_bound_metadata(&mut self, object: ObjectId, length: f64) {
        self.objects[object.0].properties =
            PropertyMap::fixed(PropertyLayout::Method, Self::callable_slots("", length));
    }

    fn callable_slots(name: &str, length: f64) -> [PropertyDescriptor; 2] {
        static EMPTY: OnceLock<JsString> = OnceLock::new();
        let name = if name.is_empty() {
            EMPTY.get_or_init(JsString::empty).clone()
        } else {
            JsString::from_key(name)
        };
        [
            Self::function_metadata_slot(JsValue::Number(length)),
            Self::function_metadata_slot(JsValue::String(name)),
        ]
    }

    /// `%RegExpStringIteratorPrototype%` (ECMA-262 22.2.9): its `next`, and the
    /// `RegExp String Iterator` tag, over `%IteratorPrototype%`.
    /// A concrete iterator prototype owns its native next and tag; the
    /// abstract Iterator.prototype must not have a next property.
    fn install_concrete_iterator(
        objects: &mut ObjectSlots,
        iterator_prototype: ObjectId,
        function_prototype: ObjectId,
        next_function: NativeFunction,
        name: &str,
    ) -> ObjectId {
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(iterator_prototype),
            ..JsObject::default()
        });
        let next = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(next_function),
            properties: Self::function_metadata("next", 0.0),
            ..JsObject::default()
        });
        objects[prototype.0]
            .properties
            .insert("next", PropertyDescriptor::builtin(JsValue::Object(next)));
        let tag = JsSymbol::well_known("@@toStringTag");
        objects[prototype.0].symbols.insert(
            tag.id(),
            (
                tag,
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::String(name.to_owned().into()),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
        prototype
    }

    fn install_regexp_string_iterator(
        objects: &mut ObjectSlots,
        iterator_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> ObjectId {
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(iterator_prototype),
            ..JsObject::default()
        });
        let next = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::RegExpStringIteratorNext),
            properties: Self::function_metadata("next", 0.0),
            ..JsObject::default()
        });
        objects[prototype.0]
            .properties
            .insert("next", PropertyDescriptor::builtin(JsValue::Object(next)));
        let tag = JsSymbol::well_known("@@toStringTag");
        objects[prototype.0].symbols.insert(
            tag.id(),
            (
                tag,
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::String(("RegExp String Iterator".to_owned()).into()),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
        prototype
    }

    #[allow(
        clippy::too_many_lines,
        reason = "the RegExp intrinsics are installed together, in one place"
    )]
    fn install_regexp(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> (ObjectId, ObjectId) {
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::RegExpConstructor,
            ..JsObject::default()
        });
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, function) in [
            ("exec", NativeFunction::RegExpExec),
            ("test", NativeFunction::RegExpTest),
            ("toString", NativeFunction::RegExpToString),
            ("compile", NativeFunction::RegExpCompile),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        // ECMA-262 22.2.6: the source and flag properties are accessors on the
        // prototype, computed from each instance's compiled record.
        for (name, accessor) in [
            ("source", RegExpAccessor::Source),
            ("flags", RegExpAccessor::Flags),
            ("global", RegExpAccessor::Global),
            ("ignoreCase", RegExpAccessor::IgnoreCase),
            ("multiline", RegExpAccessor::Multiline),
            ("dotAll", RegExpAccessor::DotAll),
            ("sticky", RegExpAccessor::Sticky),
            ("unicode", RegExpAccessor::Unicode),
            ("unicodeSets", RegExpAccessor::UnicodeSets),
            ("hasIndices", RegExpAccessor::HasIndices),
        ] {
            let getter = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(NativeFunction::RegExpAccessor(accessor)),
                properties: Self::function_metadata(&format!("get {name}"), 0.0),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    value: JsValue::Undefined,
                    writable: false,
                    getter: Some(getter),
                    setter: None,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
        // ECMA-262 Annex B.2.5: the legacy static properties read (and, for
        // `input`/`$_`, write) the runtime's record of the last match. They are
        // installed on the constructor, not the prototype.
        for (name, property, writable) in [
            ("input", RegExpStaticProperty::Input, true),
            ("$_", RegExpStaticProperty::Input, true),
            ("lastMatch", RegExpStaticProperty::LastMatch, false),
            ("$&", RegExpStaticProperty::LastMatch, false),
            ("lastParen", RegExpStaticProperty::LastParen, false),
            ("$+", RegExpStaticProperty::LastParen, false),
            ("leftContext", RegExpStaticProperty::LeftContext, false),
            ("$`", RegExpStaticProperty::LeftContext, false),
            ("rightContext", RegExpStaticProperty::RightContext, false),
            ("$'", RegExpStaticProperty::RightContext, false),
        ]
        .into_iter()
        .chain((1..=9).map(|index| {
            (
                // The names are static strings, so the capture index is part of
                // a small fixed table.
                Box::leak(format!("${index}").into_boxed_str()) as &str,
                RegExpStaticProperty::Capture(index),
                false,
            )
        })) {
            let getter = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(NativeFunction::RegExpStatic(property)),
                properties: Self::function_metadata(&format!("get {name}"), 0.0),
                ..JsObject::default()
            });
            let setter = writable.then(|| {
                let setter = ObjectId(objects.len());
                objects.push(JsObject {
                    prototype: Some(function_prototype),
                    host: ObjectHost::NativeFunction(NativeFunction::RegExpStaticSetter(property)),
                    properties: Self::function_metadata(&format!("set {name}"), 1.0),
                    ..JsObject::default()
                });
                setter
            });
            objects[constructor.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    value: JsValue::Undefined,
                    writable: false,
                    getter: Some(getter),
                    setter,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
        // ECMA-262 22.2.6.8-12: the Symbol protocol methods are keyed by the
        // well-known symbols, and carry their `[Symbol.x]` names and arities.
        for (symbol, function, arity) in [
            ("@@match", NativeFunction::RegExpSymbolMatch, 1.0),
            ("@@matchAll", NativeFunction::RegExpSymbolMatchAll, 1.0),
            ("@@replace", NativeFunction::RegExpSymbolReplace, 2.0),
            ("@@search", NativeFunction::RegExpSymbolSearch, 1.0),
            ("@@split", NativeFunction::RegExpSymbolSplit, 2.0),
        ] {
            let method = ObjectId(objects.len());
            let key = JsSymbol::well_known(symbol);
            let display = format!("[Symbol.{}]", &symbol[2..]);
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                properties: Self::function_metadata(&display, arity),
                ..JsObject::default()
            });
            objects[prototype.0].symbols.insert(
                key.id(),
                (key, PropertyDescriptor::builtin(JsValue::Object(method))),
            );
        }
        let escape = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::RegExpEscape),
            properties: Self::function_metadata("escape", 1.0),
            ..JsObject::default()
        });
        objects[constructor.0].properties.insert(
            "escape",
            PropertyDescriptor::builtin(JsValue::Object(escape)),
        );
        // ECMA-262 22.2.5.2: `get RegExp[@@species]` returns `this`.
        let species_getter = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::RegExpSpecies),
            properties: Self::function_metadata("get [Symbol.species]", 0.0),
            ..JsObject::default()
        });
        let species = JsSymbol::well_known("@@species");
        objects[constructor.0].symbols.insert(
            species.id(),
            (
                species,
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: Some(species_getter),
                    setter: None,
                    value: JsValue::Undefined,
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(constructor)),
        );
        objects[global.0].properties.insert(
            "RegExp",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        (constructor, prototype)
    }

    /// Install the `Number` constructor with its well-known constants.
    fn install_number(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> ObjectId {
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NumberConstructor,
            ..JsObject::default()
        });
        for (name, value) in [
            ("MAX_SAFE_INTEGER", 9_007_199_254_740_991.0),
            ("MIN_SAFE_INTEGER", -9_007_199_254_740_991.0),
            ("EPSILON", f64::EPSILON),
            ("MAX_VALUE", f64::MAX),
            ("MIN_VALUE", f64::from_bits(1)),
            ("POSITIVE_INFINITY", f64::INFINITY),
            ("NEGATIVE_INFINITY", f64::NEG_INFINITY),
            ("NaN", f64::NAN),
        ] {
            objects[constructor.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Number(value),
                    writable: false,
                    enumerable: false,
                    configurable: false,
                },
            );
        }
        for (name, function) in [
            ("isInteger", NumberOp::IsInteger),
            ("isFinite", NumberOp::IsFinite),
            ("isNaN", NumberOp::IsNaN),
            ("isSafeInteger", NumberOp::IsSafeInteger),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                host: ObjectHost::NativeFunction(NativeFunction::NumberOp(function)),
                ..JsObject::default()
            });
            Self::install_length(objects, method, 1.0);
            objects[constructor.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        objects[global.0].properties.insert(
            "Number",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        // ECMA-262 21.1.3: `Number.prototype` is itself a Number object whose
        // [[NumberData]] is +0.
        let num_proto = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            host: ObjectHost::NumberPrimitive(0.0),
            ..JsObject::default()
        });
        for (name, function, length) in [
            ("toExponential", NativeFunction::NumToExponential, 1.0),
            ("toFixed", NativeFunction::NumToFixed, 1.0),
            ("toLocaleString", NativeFunction::NumToLocaleString, 0.0),
            ("toPrecision", NativeFunction::NumToPrecision, 1.0),
            ("toString", NativeFunction::NumToString, 1.0),
            ("valueOf", NativeFunction::NumValueOf, 0.0),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            Self::install_length(objects, method, length);
            objects[num_proto.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        objects[num_proto.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(constructor)),
        );
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(num_proto),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        num_proto
    }

    /// Install the `Boolean` constructor.
    fn install_boolean(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> ObjectId {
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::BooleanConstructor,
            ..JsObject::default()
        });
        objects[global.0].properties.insert(
            "Boolean",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        // Boolean primitive wrapper prototype.
        let bool_proto = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            host: ObjectHost::BooleanPrimitive(false),
            ..JsObject::default()
        });
        for (name, function) in [
            ("toString", NativeFunction::BoolToString),
            ("valueOf", NativeFunction::BoolValueOf),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[bool_proto.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        objects[bool_proto.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(constructor)),
        );
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(bool_proto),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        bool_proto
    }

    /// Install the `Date` constructor, prototype, and `Date.now`.
    #[allow(clippy::too_many_lines)]
    fn install_date(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> ObjectId {
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::DateConstructor,
            ..JsObject::default()
        });
        let now = ObjectId(objects.len());
        objects.push(JsObject {
            host: ObjectHost::NativeFunction(NativeFunction::DateNow),
            ..JsObject::default()
        });
        objects[constructor.0]
            .properties
            .insert("now", PropertyDescriptor::builtin(JsValue::Object(now)));
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, function) in [
            ("getTime", NativeFunction::DateGetValue),
            ("setTime", NativeFunction::DateSetTime),
            ("setDate", NativeFunction::DateSetDate),
            ("setFullYear", NativeFunction::DateSetFullYear),
            ("setHours", NativeFunction::DateSetHours),
            ("setMilliseconds", NativeFunction::DateSetMilliseconds),
            ("setMinutes", NativeFunction::DateSetMinutes),
            ("setMonth", NativeFunction::DateSetMonth),
            ("setSeconds", NativeFunction::DateSetSeconds),
            ("setUTCDate", NativeFunction::DateSetUTCDate),
            ("setUTCFullYear", NativeFunction::DateSetUTCFullYear),
            ("setUTCHours", NativeFunction::DateSetUTCHours),
            ("setUTCMilliseconds", NativeFunction::DateSetUTCMilliseconds),
            ("setUTCMinutes", NativeFunction::DateSetUTCMinutes),
            ("setUTCMonth", NativeFunction::DateSetUTCMonth),
            ("setUTCSeconds", NativeFunction::DateSetUTCSeconds),
            ("setYear", NativeFunction::DateSetYear),
            ("getYear", NativeFunction::DateGetYear),
            ("getFullYear", NativeFunction::DateGetFullYear),
            ("getMonth", NativeFunction::DateGetMonth),
            ("getDate", NativeFunction::DateGetDate),
            ("getDay", NativeFunction::DateGetDay),
            ("getHours", NativeFunction::DateGetHours),
            ("getMinutes", NativeFunction::DateGetMinutes),
            ("getSeconds", NativeFunction::DateGetSeconds),
            ("getMilliseconds", NativeFunction::DateGetMilliseconds),
            ("getTimezoneOffset", NativeFunction::DateGetTimezoneOffset),
            ("getUTCFullYear", NativeFunction::DateGetUTCFullYear),
            ("getUTCMonth", NativeFunction::DateGetUTCMonth),
            ("getUTCDate", NativeFunction::DateGetUTCDate),
            ("getUTCDay", NativeFunction::DateGetUTCDay),
            ("getUTCHours", NativeFunction::DateGetUTCHours),
            ("getUTCMinutes", NativeFunction::DateGetUTCMinutes),
            ("getUTCSeconds", NativeFunction::DateGetUTCSeconds),
            ("getUTCMilliseconds", NativeFunction::DateGetUTCMilliseconds),
            ("valueOf", NativeFunction::DateValueOf),
            ("toString", NativeFunction::DateToString),
            ("toLocaleString", NativeFunction::DateToLocaleString),
            ("toLocaleDateString", NativeFunction::DateToLocaleDateString),
            ("toLocaleTimeString", NativeFunction::DateToLocaleTimeString),
            ("toTimeString", NativeFunction::DateToTimeString),
            ("toUTCString", NativeFunction::DateToGMTString),
            ("toDateString", NativeFunction::DateToDateString),
            ("toISOString", NativeFunction::DateToISOString),
            ("toTemporalInstant", NativeFunction::DateToTemporalInstant),
            ("toJSON", NativeFunction::DateToJSON),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        // ECMA-262 21.4.4.45: `[Symbol.toPrimitive]` is read-only and configurable,
        // with length one.
        let to_primitive = JsSymbol::well_known("@@toPrimitive");
        let to_primitive_method = ObjectId(objects.len());
        objects.push(JsObject {
            host: ObjectHost::NativeFunction(NativeFunction::DateSymbolToPrimitive),
            ..JsObject::default()
        });
        Self::install_length(objects, to_primitive_method, 1.0);
        objects[prototype.0].symbols.insert(
            to_primitive.id(),
            (
                to_primitive,
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(to_primitive_method),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
        // Annex B.2.3.3: `toGMTString` is the same function object as `toUTCString`.
        // Its name is set explicitly, because the metadata pass would otherwise take
        // it from whichever of the two keys sorts first.
        if let Some(JsValue::Object(utc_string)) = objects[prototype.0]
            .properties
            .get("toUTCString")
            .map(|descriptor| descriptor.value.clone())
        {
            objects[utc_string.0].properties.insert(
                "name",
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::String(("toUTCString".to_owned()).into()),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            );
            objects[prototype.0].properties.insert(
                "toGMTString",
                PropertyDescriptor::builtin(JsValue::Object(utc_string)),
            );
        }
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        for (name, function) in [
            ("parse", NativeFunction::DateParse),
            ("UTC", NativeFunction::DateUTC),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[constructor.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        objects[global.0].properties.insert(
            "Date",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        prototype
    }

    /// Install the `Symbol` constructor and its ECMAScript built-ins.
    fn install_symbol(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> ObjectId {
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::SymbolConstructor,
            ..JsObject::default()
        });
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, function) in [
            ("toString", NativeFunction::SymbolToString),
            ("valueOf", NativeFunction::SymbolValueOf),
            ("[description]", NativeFunction::SymbolDescription),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        // `Symbol.prototype.description` is a getter-only accessor (spec);
        // reuse the method object installed above as the getter.
        if let Some(descriptor) = objects[prototype.0].properties.remove("[description]")
            && let JsValue::Object(getter) = descriptor.value
        {
            objects[getter.0].properties.insert(
                "name",
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::String("get description".into()),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            );
            objects[prototype.0].properties.insert(
                "description",
                PropertyDescriptor {
                    empty_accessor: false,
                    value: JsValue::Undefined,
                    writable: false,
                    getter: Some(getter),
                    setter: None,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
        Self::install_symbol_methods_and_constants(
            objects,
            constructor,
            prototype,
            function_prototype,
        );
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[constructor.0].properties.insert(
            "length",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Number(0.0),
                writable: false,
                enumerable: false,
                configurable: true,
            },
        );
        objects[global.0].properties.insert(
            "Symbol",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        prototype
    }

    /// Symbol registry functions, the exotic conversion method, and
    /// non-writable well-known Symbol properties.
    #[allow(
        clippy::too_many_lines,
        reason = "Declarative installation of Symbol methods and well-known constants, one table"
    )]
    fn install_symbol_methods_and_constants(
        objects: &mut ObjectSlots,
        constructor: ObjectId,
        prototype: ObjectId,
        function_prototype: ObjectId,
    ) {
        // Static registry methods are ordinary writable/configurable own
        // built-in functions, not synthesized during property lookup.
        for (name, function) in [
            ("for", NativeFunction::SymbolFor),
            ("keyFor", NativeFunction::SymbolKeyFor),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[constructor.0]
                .properties
                .insert(name, PropertyDescriptor::builtin(JsValue::Object(method)));
            objects[method.0].properties.insert(
                "length",
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Number(1.0),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
        // `Symbol.prototype[@@toPrimitive]` has the same internal-slot
        // extraction algorithm as `valueOf` but is a distinct builtin with
        // a one-argument signature and a read-only configurable property.
        let primitive_method = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::SymbolValueOf),
            ..JsObject::default()
        });
        objects[primitive_method.0].properties.insert(
            "length",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Number(1.0),
                writable: false,
                enumerable: false,
                configurable: true,
            },
        );
        let primitive = JsSymbol::well_known("@@toPrimitive");
        objects[prototype.0].symbols.insert(
            primitive.id(),
            (
                primitive,
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(primitive_method),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
        // Well-known symbols are real symbol values at fixed ids so engine
        // internals can key on them without a registry lookup.
        for (name, key) in [
            ("iterator", "@@iterator"),
            ("asyncIterator", "@@asyncIterator"),
            ("toStringTag", "@@toStringTag"),
            ("toPrimitive", "@@toPrimitive"),
            ("hasInstance", "@@hasInstance"),
            ("species", "@@species"),
            ("isConcatSpreadable", "@@isConcatSpreadable"),
            ("unscopables", "@@unscopables"),
            ("match", "@@match"),
            ("matchAll", "@@matchAll"),
            ("replace", "@@replace"),
            ("search", "@@search"),
            ("split", "@@split"),
        ] {
            objects[constructor.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    writable: false,
                    configurable: false,
                    ..PropertyDescriptor::builtin(JsValue::Symbol(JsSymbol::well_known(key)))
                },
            );
        }
        Self::install_dispose_symbols(objects, constructor);
        // `Symbol.prototype[Symbol.toStringTag] === "Symbol"`
        {
            let tag = JsSymbol::well_known("@@toStringTag");
            objects[prototype.0].symbols.insert(
                tag.id(),
                (
                    tag,
                    PropertyDescriptor {
                        empty_accessor: false,
                        getter: None,
                        setter: None,
                        value: JsValue::String(("Symbol".to_owned()).into()),
                        writable: false,
                        enumerable: false,
                        configurable: true,
                    },
                ),
            );
        }
    }

    /// Install the `BigInt` function and `BigInt.prototype` (ECMA-262 21.2).
    /// `BigInt` is callable but not a constructor: its host is absent from the
    /// constructor list, so `new BigInt()` takes the usual `TypeError` path.
    fn install_bigint(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> ObjectId {
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::BigIntConstructor,
            ..JsObject::default()
        });
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, function) in [
            ("asIntN", NativeFunction::BigIntAsIntN),
            ("asUintN", NativeFunction::BigIntAsUintN),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[constructor.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        for (name, function) in [
            ("toString", NativeFunction::BigIntToString),
            ("toLocaleString", NativeFunction::BigIntToLocaleString),
            ("valueOf", NativeFunction::BigIntValueOf),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        objects[prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(constructor)),
        );
        // `BigInt.prototype[Symbol.toStringTag] === "BigInt"`
        {
            let tag = JsSymbol::well_known("@@toStringTag");
            objects[prototype.0].symbols.insert(
                tag.id(),
                (
                    tag,
                    // Unlike the usual built-in property, the tag is read-only.
                    PropertyDescriptor {
                        empty_accessor: false,
                        getter: None,
                        setter: None,
                        value: JsValue::String(("BigInt".to_owned()).into()),
                        writable: false,
                        enumerable: false,
                        configurable: true,
                    },
                ),
            );
        }
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[global.0].properties.insert(
            "BigInt",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        prototype
    }

    /// A fresh wrapper object hosting a `BigInt` primitive, so its methods are
    /// reachable through `BigInt.prototype` (`Object(1n)`, `(1n).toString()`).
    pub(crate) fn bigint_primitive_wrapper(&mut self, value: JsBigInt) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.bigint_prototype),
            host: ObjectHost::BigIntPrimitive(value),
            ..JsObject::default()
        })
    }

    /// A fresh wrapper object hosting a symbol primitive, used when a
    /// symbol's methods are accessed (`sym.toString()`).
    pub(crate) fn symbol_instance_wrapper(&mut self, symbol: JsSymbol) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.symbol_prototype),
            host: ObjectHost::SymbolInstance(symbol),
            ..JsObject::default()
        })
    }

    fn install_event(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) {
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        let mark_mouse = Self::install_native_method(
            objects,
            function_prototype,
            NativeFunction::MarkMouseEvent,
            1.0,
        );
        objects[global.0].properties.insert(
            "__render_mark_mouse_event",
            PropertyDescriptor::builtin(JsValue::Object(mark_mouse)),
        );
        let prevent_default = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::EventPreventDefault),
            ..JsObject::default()
        });
        objects[prototype.0].properties.insert(
            "preventDefault",
            PropertyDescriptor::builtin(JsValue::Object(prevent_default)),
        );
        for (name, function) in [
            ("stopPropagation", NativeFunction::EventStopPropagation),
            (
                "stopImmediatePropagation",
                NativeFunction::EventStopImmediatePropagation,
            ),
            ("composedPath", NativeFunction::EventComposedPath),
            ("initEvent", NativeFunction::EventInitEvent),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        install_event_accessors(objects, prototype, function_prototype);
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::EventConstructor,
            ..JsObject::default()
        });
        // WebIDL interface constants exist on both the interface object and
        // its prototype, with identical immutable enumerable descriptors.
        for owner in [constructor, prototype] {
            for (name, value) in [
                ("NONE", 0.0),
                ("CAPTURING_PHASE", 1.0),
                ("AT_TARGET", 2.0),
                ("BUBBLING_PHASE", 3.0),
            ] {
                objects[owner.0].properties.insert(
                    name.to_owned(),
                    PropertyDescriptor {
                        empty_accessor: false,
                        getter: None,
                        setter: None,
                        value: JsValue::Number(value),
                        writable: false,
                        enumerable: true,
                        configurable: false,
                    },
                );
            }
        }
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[global.0].properties.insert(
            "Event",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
    }

    /// The ECMAScript error hierarchy, returning the `%Error.prototype%` the
    /// derived constructors hang off. `DOMException` installs against that
    /// object rather than against `Object.prototype`, which is the whole of
    /// `WebIDL` §3.14.1's JavaScript binding for it.
    #[allow(
        clippy::too_many_lines,
        reason = "the Error family, its stack accessor and its metadata install together"
    )]
    fn install_errors(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> [ObjectId; ErrorKind::ALL.len()] {
        let error_prototype = ObjectId(objects.len());
        let mut error_prototypes = [error_prototype; ErrorKind::ALL.len()];
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        let to_string = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::ErrorPrototypeToString),
            ..JsObject::default()
        });
        objects[error_prototype.0].properties.insert(
            "toString",
            PropertyDescriptor::builtin(JsValue::Object(to_string)),
        );
        // The error-stack-accessor proposal replaces the old own `stack` data
        // property with one accessor pair on %Error.prototype%; instances have
        // no own `stack` and the getter reads their [[ErrorData]] slot.
        let getter = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::ErrorStackGetter),
            properties: Self::function_metadata("get stack", 0.0),
            ..JsObject::default()
        });
        let setter = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::ErrorStackSetter),
            properties: Self::function_metadata("set stack", 1.0),
            ..JsObject::default()
        });
        objects[error_prototype.0].properties.insert(
            "stack",
            PropertyDescriptor {
                empty_accessor: false,
                value: JsValue::Undefined,
                writable: false,
                getter: Some(getter),
                setter: Some(setter),
                enumerable: false,
                configurable: true,
            },
        );

        // §20.5.6.2: every NativeError constructor inherits from `Error`, so its
        // [[Prototype]] is the `Error` constructor, which `ErrorKind::ALL` lists first.
        let mut error_constructor = function_prototype;
        for kind in ErrorKind::ALL {
            let prototype = if kind == ErrorKind::Error {
                error_prototype
            } else {
                let prototype = ObjectId(objects.len());
                objects.push(JsObject {
                    prototype: Some(error_prototype),
                    ..JsObject::default()
                });
                prototype
            };
            error_prototypes[kind as usize] = prototype;
            let constructor = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(error_constructor),
                host: ObjectHost::ErrorConstructor(kind),
                ..JsObject::default()
            });
            if kind == ErrorKind::Error {
                error_constructor = constructor;
                // `Error.isError` (test262 feature `Error.isError`): length 1.
                let method = ObjectId(objects.len());
                objects.push(JsObject {
                    prototype: Some(function_prototype),
                    host: ObjectHost::NativeFunction(NativeFunction::ErrorIsError),
                    ..JsObject::default()
                });
                Self::install_length(objects, method, 1.0);
                objects[constructor.0].properties.insert(
                    "isError",
                    PropertyDescriptor::builtin(JsValue::Object(method)),
                );
                let capture = Self::install_native_method(
                    objects,
                    function_prototype,
                    NativeFunction::ErrorCaptureStackTrace,
                    2.0,
                );
                objects[capture.0].properties.insert(
                    "name",
                    Self::function_metadata_slot(JsValue::String("captureStackTrace".into())),
                );
                objects[constructor.0].properties.insert(
                    "captureStackTrace",
                    PropertyDescriptor::builtin(JsValue::Object(capture)),
                );
            }
            objects[constructor.0].properties.insert(
                "prototype",
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(prototype),
                    writable: false,
                    enumerable: false,
                    configurable: false,
                },
            );
            // ECMA-262 20.5.6.2.2 and 20.5.6.2.1: a NativeError constructor's
            // `name` and `length` are non-writable, configurable.
            for (name, value) in [
                ("name", JsValue::String((kind.name().to_owned()).into())),
                ("length", JsValue::Number(1.0)),
            ] {
                objects[constructor.0].properties.insert(
                    name.to_owned(),
                    PropertyDescriptor {
                        writable: false,
                        ..PropertyDescriptor::builtin(value)
                    },
                );
            }
            for (name, value) in [("name", kind.name()), ("message", "")] {
                objects[prototype.0].properties.insert(
                    name.to_owned(),
                    PropertyDescriptor::builtin(JsValue::String((value.to_owned()).into())),
                );
            }
            objects[prototype.0].properties.insert(
                "constructor",
                PropertyDescriptor::builtin(JsValue::Object(constructor)),
            );
            objects[global.0].properties.insert(
                kind.name().to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(constructor),
                    writable: true,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
        error_prototypes
    }

    /// `DOMException` (`WebIDL` §4.4) and the `Error` prototype it hangs off.
    ///
    /// The heritage is the part worth being explicit about, because the IDL and
    /// the JavaScript binding disagree on purpose. The IDL fragment declares
    /// `interface DOMException` with **no** inheritance clause, so in the
    /// specification's own type system a `DOMException` is not an `Error` and
    /// nothing about `Error`'s members is inherited by it. But `WebIDL`
    /// §3.14.1 overrides that for the JavaScript binding: "the interface
    /// prototype object for `DOMException` has its [[Prototype]] internal slot set
    /// to the intrinsic object %Error.prototype%" and "It also has [[`ErrorData`]]
    /// and [[Stack]] slots, like all built-in exceptions."
    ///
    /// The binding wins at runtime, and it wins deliberately: `instanceof Error`
    /// is the check real code writes when it wants to know whether a rejection or
    /// a thrown value is an exception at all, and a `DOMException` that reported
    /// `false` there would be a worse answer than the heritage difference it
    /// papers over. So the prototype chain is `DOMException.prototype ->
    /// Error.prototype -> Object.prototype`, and `String(e)` is
    /// `Error.prototype.toString`'s `"name: message"`, both of which real code
    /// relies on. What the binding does *not* do is make `DOMException` a
    /// subclass in the IDL sense: there is no `DOMException` in
    /// `TypeError.prototype`'s chain, and no error constructor derives from
    /// `DOMException`.
    fn install_dom_exception(
        objects: &mut ObjectSlots,
        global: ObjectId,
        error_prototype: ObjectId,
        function_prototype: ObjectId,
    ) {
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(error_prototype),
            ..JsObject::default()
        });
        // WebIDL §2.7.2: an interface prototype object's @@toStringTag is the
        // interface name, and ECMA-262 `Object.prototype.toString` step 20 reads
        // it, so this is what makes
        // `Object.prototype.toString.call(new DOMException())` answer
        // `"[object DOMException]"` rather than the `[[ErrorData]]` fallback
        // `"Error"`. Both answers are real - the object is an error and it is a
        // DOMException - and the tag is the one the binding specifies.
        let to_string_tag = JsSymbol::well_known("@@toStringTag");
        objects[prototype.0].symbols.insert(
            to_string_tag.id(),
            (
                to_string_tag,
                PropertyDescriptor::builtin(JsValue::String(("DOMException".to_owned()).into())),
            ),
        );
        // WebIDL §2.5.2: a `readonly attribute` is an accessor on the prototype
        // backed by an internal slot, so these are accessors and not own data
        // properties. `Object.getOwnPropertyNames(new DOMException())` is
        // therefore empty apart from `stack`, and a write to `e.name` is refused
        // rather than quietly shadowing the slot.
        for (name, getter) in [
            ("name", NativeFunction::DomExceptionNameGetter),
            ("message", NativeFunction::DomExceptionMessageGetter),
            ("code", NativeFunction::DomExceptionCodeGetter),
        ] {
            let accessor = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(getter),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    value: JsValue::Undefined,
                    writable: false,
                    getter: Some(accessor),
                    setter: None,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::DomExceptionConstructor,
            ..JsObject::default()
        });
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(constructor)),
        );
        // WebIDL §2.5.1: a constant is readable through the interface object and
        // through instances, is enumerable, and is neither writable nor
        // configurable.
        for (constant, code) in DOM_EXCEPTION_LEGACY_CODES {
            let value = PropertyDescriptor {
                empty_accessor: false,
                value: JsValue::Number(f64::from(code)),
                writable: false,
                getter: None,
                setter: None,
                enumerable: true,
                configurable: false,
            };
            objects[constructor.0]
                .properties
                .insert(constant.to_owned(), value.clone());
            objects[prototype.0]
                .properties
                .insert(constant.to_owned(), value);
        }
        objects[global.0].properties.insert(
            "DOMException",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
    }

    /// The `name` or `length` slot of a built-in function: non-writable,
    /// non-enumerable and configurable (ECMA-262 10.2.9 and 10.2.10).
    fn function_metadata_slot(value: JsValue) -> PropertyDescriptor {
        PropertyDescriptor {
            empty_accessor: false,
            value,
            writable: false,
            getter: None,
            setter: None,
            enumerable: false,
            configurable: true,
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Function and its prototype methods install together"
    )]
    fn install_function(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
    ) -> (ObjectId, ObjectId) {
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::FunctionPrototype),
            ..JsObject::default()
        });
        // ECMA-262 20.2.3: `Function.prototype` is itself a function named "" of length 0.
        objects[prototype.0]
            .properties
            .insert("length", Self::function_metadata_slot(JsValue::Number(0.0)));
        objects[prototype.0].properties.insert(
            "name",
            Self::function_metadata_slot(JsValue::String((String::new()).into())),
        );
        for (name, function, length) in [
            ("toString", NativeFunction::FunctionToString, 0.0),
            ("call", NativeFunction::FunctionCall, 1.0),
            ("bind", NativeFunction::FunctionBind, 1.0),
            ("apply", NativeFunction::FunctionApply, 2.0),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[method.0].properties.insert(
                "length",
                Self::function_metadata_slot(JsValue::Number(length)),
            );
            objects[method.0].properties.insert(
                "name",
                Self::function_metadata_slot(JsValue::String((name.to_owned()).into())),
            );
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(method),
                    writable: true,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
        // ECMA-262 20.2.3.6 `Function.prototype[@@hasInstance]`: non-writable,
        // non-enumerable and non-configurable, named "[Symbol.hasInstance]".
        let has_instance = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::NativeFunction(NativeFunction::FunctionHasInstance),
            ..JsObject::default()
        });
        objects[has_instance.0]
            .properties
            .insert("length", Self::function_metadata_slot(JsValue::Number(1.0)));
        objects[has_instance.0].properties.insert(
            "name",
            Self::function_metadata_slot(JsValue::String(
                ("[Symbol.hasInstance]".to_owned()).into(),
            )),
        );
        let symbol = JsSymbol::well_known("@@hasInstance");
        objects[prototype.0].symbols.insert(
            symbol.id(),
            (
                symbol,
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(has_instance),
                    writable: false,
                    enumerable: false,
                    configurable: false,
                },
            ),
        );
        // ECMA-262 10.2.4 AddRestrictedFunctionProperties: `Function.prototype`
        // has `caller` and `arguments` accessors that both read `%ThrowTypeError%`.
        // That function is length 0 and named "", both non-configurable, and it
        // is not extensible.
        let thrower = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::NativeFunction(NativeFunction::ThrowTypeError),
            extensible: false,
            ..JsObject::default()
        });
        for (name, value) in [
            ("length", JsValue::Number(0.0)),
            ("name", JsValue::String(JsString::from(""))),
        ] {
            objects[thrower.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value,
                    writable: false,
                    enumerable: false,
                    configurable: false,
                },
            );
        }
        for name in ["caller", "arguments"] {
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: Some(thrower),
                    setter: Some(thrower),
                    value: JsValue::Undefined,
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
        let function = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::FunctionConstructor(FunctionKind::Normal),
            ..JsObject::default()
        });
        objects[function.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[global.0].properties.insert(
            "Function",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(function),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        (prototype, thrower)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Math's functions and constants install together"
    )]
    fn install_math(objects: &mut ObjectSlots, global: ObjectId, object_prototype: ObjectId) {
        let math = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, function) in [
            ("abs", NativeFunction::MathAbs),
            ("ceil", NativeFunction::MathCeil),
            ("floor", NativeFunction::MathFloor),
            ("max", NativeFunction::MathMax),
            ("min", NativeFunction::MathMin),
            ("pow", NativeFunction::MathPow),
            ("sumPrecise", NativeFunction::MathSumPrecise),
            ("random", NativeFunction::MathRandom),
            ("round", NativeFunction::MathRound),
            ("sqrt", NativeFunction::MathSqrt),
            ("sin", NativeFunction::MathOp(MathOp::Sin)),
            ("cos", NativeFunction::MathOp(MathOp::Cos)),
            ("tan", NativeFunction::MathOp(MathOp::Tan)),
            ("asin", NativeFunction::MathOp(MathOp::Asin)),
            ("acos", NativeFunction::MathOp(MathOp::Acos)),
            ("atan", NativeFunction::MathOp(MathOp::Atan)),
            ("sinh", NativeFunction::MathOp(MathOp::Sinh)),
            ("cosh", NativeFunction::MathOp(MathOp::Cosh)),
            ("tanh", NativeFunction::MathOp(MathOp::Tanh)),
            ("asinh", NativeFunction::MathOp(MathOp::Asinh)),
            ("acosh", NativeFunction::MathOp(MathOp::Acosh)),
            ("atanh", NativeFunction::MathOp(MathOp::Atanh)),
            ("log", NativeFunction::MathOp(MathOp::Log)),
            ("log2", NativeFunction::MathOp(MathOp::Log2)),
            ("log10", NativeFunction::MathOp(MathOp::Log10)),
            ("log1p", NativeFunction::MathOp(MathOp::Log1p)),
            ("exp", NativeFunction::MathOp(MathOp::Exp)),
            ("expm1", NativeFunction::MathOp(MathOp::Expm1)),
            ("sign", NativeFunction::MathOp(MathOp::Sign)),
            ("trunc", NativeFunction::MathOp(MathOp::Trunc)),
            ("cbrt", NativeFunction::MathOp(MathOp::Cbrt)),
            ("fround", NativeFunction::MathOp(MathOp::Fround)),
            ("f16round", NativeFunction::MathOp(MathOp::F16round)),
            ("clz32", NativeFunction::MathOp(MathOp::Clz32)),
            ("imul", NativeFunction::MathOp(MathOp::Imul)),
            ("atan2", NativeFunction::MathOp(MathOp::Atan2)),
            ("hypot", NativeFunction::MathOp(MathOp::Hypot)),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[math.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(method),
                    writable: true,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
        for (name, value) in [
            ("PI", std::f64::consts::PI),
            ("E", std::f64::consts::E),
            ("LN2", std::f64::consts::LN_2),
            ("LN10", std::f64::consts::LN_10),
            ("LOG2E", std::f64::consts::LOG2_E),
            ("LOG10E", std::f64::consts::LOG10_E),
            ("SQRT2", std::f64::consts::SQRT_2),
            ("SQRT1_2", std::f64::consts::FRAC_1_SQRT_2),
        ] {
            objects[math.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Number(value),
                    writable: false,
                    enumerable: false,
                    configurable: false,
                },
            );
        }
        // ECMA-262 21.3.1: `Math[@@toStringTag]` is "Math".
        let tag = JsSymbol::well_known("@@toStringTag");
        objects[math.0].symbols.insert(
            tag.id(),
            (
                tag,
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::String(("Math").into()),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
        objects[global.0].properties.insert(
            "Math",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(math),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
    }

    fn install_json(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) {
        let json = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        // ECMA-262 25.5 and json-parse-with-source: each method's `length`.
        for (name, function, length) in [
            ("parse", NativeFunction::JsonParse, 2.0),
            ("stringify", NativeFunction::JsonStringify, 3.0),
            ("rawJSON", NativeFunction::JsonRawJson, 1.0),
            ("isRawJSON", NativeFunction::JsonIsRawJson, 1.0),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::BoundFunction {
                    function,
                    receiver: json,
                },
                ..JsObject::default()
            });
            Self::install_length(objects, method, length);
            objects[json.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        // ECMA-262 25.5.3: `JSON[@@toStringTag]` is "JSON".
        let tag = JsSymbol::well_known("@@toStringTag");
        objects[json.0].symbols.insert(
            tag.id(),
            (
                tag,
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::String(("JSON").into()),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
        objects[global.0].properties.insert(
            "JSON",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(json),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
    }

    /// Installs the network surface: `fetch()`, `Response`, and
    /// `XMLHttpRequest`.
    ///
    /// Transfers are only queued here; the embedding drains
    /// `take_pending_fetch_requests` and completes each id through
    /// `settle_fetch`.
    #[allow(
        clippy::too_many_lines,
        reason = "bootstrap tables read best as a single listing"
    )]
    fn install_fetch(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) {
        Self::define_global_function(objects, global, "fetch", NativeFunction::GlobalFetch);
        Self::define_global_function(
            objects,
            global,
            "structuredClone",
            NativeFunction::GlobalStructuredClone,
        );

        Self::install_network_constructor(
            objects,
            global,
            object_prototype,
            function_prototype,
            "AbortController",
            ObjectHost::AbortControllerConstructor,
            &[("abort", NativeFunction::AbortControllerAbort)],
        );
        Self::install_network_constructor(
            objects,
            global,
            object_prototype,
            function_prototype,
            "FormData",
            ObjectHost::FormDataConstructor,
            &[
                ("append", NativeFunction::FormDataAppend),
                ("get", NativeFunction::FormDataGet),
                ("set", NativeFunction::FormDataSet),
                ("has", NativeFunction::FormDataHas),
                ("delete", NativeFunction::FormDataDelete),
                ("entries", NativeFunction::FormDataEntries),
            ],
        );

        // `Response` instances materialize when a transfer settles; the
        // constructor stays callable for feature detection and shims.
        let response_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, function) in [
            ("text", NativeFunction::ResponseText),
            ("json", NativeFunction::ResponseJson),
            ("arrayBuffer", NativeFunction::ResponseArrayBuffer),
            ("clone", NativeFunction::ResponseClone),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[response_prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        let response_constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::ResponseConstructor,
            ..JsObject::default()
        });
        objects[response_constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(response_prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[response_prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(response_constructor)),
        );
        objects[global.0].properties.insert(
            "Response",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(response_constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );

        // Classic-subset `XMLHttpRequest`: open/setRequestHeader/send plus
        // the readyState constants real bundle code probes for.
        let xhr_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, function) in [
            ("open", NativeFunction::XhrOpen),
            ("setRequestHeader", NativeFunction::XhrSetRequestHeader),
            ("send", NativeFunction::XhrSend),
            ("getResponseHeader", NativeFunction::XhrGetResponseHeader),
            (
                "getAllResponseHeaders",
                NativeFunction::XhrGetAllResponseHeaders,
            ),
            ("addEventListener", NativeFunction::AddEventListener),
            ("removeEventListener", NativeFunction::RemoveEventListener),
            ("dispatchEvent", NativeFunction::DispatchEvent),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[xhr_prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        for (name, value) in [
            ("UNSENT", 0.0),
            ("OPENED", 1.0),
            ("HEADERS_RECEIVED", 2.0),
            ("LOADING", 3.0),
            ("DONE", 4.0),
        ] {
            objects[xhr_prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Number(value)),
            );
        }
        let xhr_constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::XmlHttpRequestConstructor,
            ..JsObject::default()
        });
        objects[xhr_constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(xhr_prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        for (name, value) in [
            ("UNSENT", 0.0),
            ("OPENED", 1.0),
            ("HEADERS_RECEIVED", 2.0),
            ("LOADING", 3.0),
            ("DONE", 4.0),
        ] {
            objects[xhr_constructor.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Number(value)),
            );
        }
        objects[xhr_prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(xhr_constructor)),
        );
        objects[global.0].properties.insert(
            "XMLHttpRequest",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(xhr_constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );

        // File API Blob. It is deliberately a small, synchronous value
        // object: network ownership remains with the browser embedding.
        let blob_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, function) in [
            ("text", NativeFunction::BlobText),
            ("arrayBuffer", NativeFunction::BlobArrayBuffer),
            ("slice", NativeFunction::BlobSlice),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[blob_prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        let blob_constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::BlobConstructor,
            ..JsObject::default()
        });
        objects[blob_constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor::builtin(JsValue::Object(blob_prototype)),
        );
        objects[blob_prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(blob_constructor)),
        );
        objects[global.0].properties.insert(
            "Blob",
            PropertyDescriptor::builtin(JsValue::Object(blob_constructor)),
        );
    }

    fn install_network_constructor(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
        name: &str,
        host: ObjectHost,
        methods: &[(&str, NativeFunction)],
    ) {
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (method_name, native) in methods {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(*native),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                (*method_name).to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
            if name == "FormData" && *method_name == "entries" {
                let symbol = JsSymbol::well_known("@@iterator");
                objects[prototype.0].symbols.insert(
                    symbol.id(),
                    (symbol, PropertyDescriptor::builtin(JsValue::Object(method))),
                );
            }
        }
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host,
            ..JsObject::default()
        });
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor::builtin(JsValue::Object(prototype)),
        );
        objects[prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(constructor)),
        );
        objects[global.0].properties.insert(
            name.to_owned(),
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
    }

    /// Installs the ES Proxy constructor and the Reflect operations used by
    /// proxy traps in application frameworks (Vue, React tooling, etc.).
    fn install_proxy_reflect(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) {
        let proxy_constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::ProxyConstructor,
            properties: Self::function_metadata("Proxy", 2.0),
            ..JsObject::default()
        });
        objects[global.0].properties.insert(
            "Proxy",
            PropertyDescriptor::builtin(JsValue::Object(proxy_constructor)),
        );
        // `Proxy.revocable` (ECMA-262 28.2.2.1) is a method of the constructor.
        let revocable = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::ProxyRevocable),
            properties: Self::function_metadata("revocable", 2.0),
            ..JsObject::default()
        });
        objects[proxy_constructor.0].properties.insert(
            "revocable",
            PropertyDescriptor::builtin(JsValue::Object(revocable)),
        );

        let reflect = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        let tag = JsSymbol::well_known("@@toStringTag");
        objects[reflect.0].symbols.insert(
            tag.id(),
            (
                tag,
                PropertyDescriptor {
                    empty_accessor: false,
                    value: JsValue::String("Reflect".into()),
                    writable: false,
                    getter: None,
                    setter: None,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
        for (name, length, function) in [
            ("get", 2.0, NativeFunction::ReflectGet),
            ("set", 3.0, NativeFunction::ReflectSet),
            ("has", 2.0, NativeFunction::ReflectHas),
            ("deleteProperty", 2.0, NativeFunction::ReflectDeleteProperty),
            ("ownKeys", 1.0, NativeFunction::ReflectOwnKeys),
            (
                "getOwnPropertyDescriptor",
                2.0,
                NativeFunction::ReflectGetOwnPropertyDescriptor,
            ),
            ("defineProperty", 3.0, NativeFunction::ReflectDefineProperty),
            ("construct", 2.0, NativeFunction::ReflectConstruct),
            ("apply", 3.0, NativeFunction::ReflectApply),
            ("getPrototypeOf", 1.0, NativeFunction::ReflectGetPrototypeOf),
            ("setPrototypeOf", 2.0, NativeFunction::ReflectSetPrototypeOf),
            ("isExtensible", 1.0, NativeFunction::ReflectIsExtensible),
            (
                "preventExtensions",
                1.0,
                NativeFunction::ReflectPreventExtensions,
            ),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                properties: Self::function_metadata(name, length),
                ..JsObject::default()
            });
            objects[reflect.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        objects[global.0].properties.insert(
            "Reflect",
            PropertyDescriptor::builtin(JsValue::Object(reflect)),
        );
    }

    /// Install a read-only native getter for a `WebIDL` attribute.
    fn mse_getter(
        objects: &mut ObjectSlots,
        function_prototype: ObjectId,
        prototype: ObjectId,
        name: &str,
        operation: crate::runtime::builtins::media_source::MseOp,
    ) {
        let getter = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::MediaSource(operation)),
            ..JsObject::default()
        });
        objects[prototype.0].properties.insert(
            name.to_owned(),
            PropertyDescriptor {
                empty_accessor: false,
                value: JsValue::Undefined,
                writable: false,
                getter: Some(getter),
                setter: None,
                enumerable: true,
                configurable: true,
            },
        );
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Keep the narrow WebIDL interface table and installation together"
    )]
    fn install_media_source(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) {
        use crate::runtime::builtins::media_source::MseOp;
        let event_target = objects[global.0]
            .properties
            .get("Node")
            .and_then(|slot| match slot.value {
                JsValue::Object(id) => Some(id),
                _ => None,
            })
            .and_then(|id| objects[id.0].properties.get("prototype"))
            .and_then(|slot| match slot.value {
                JsValue::Object(id) => objects[id.0].prototype,
                _ => None,
            })
            .unwrap_or(object_prototype);
        for (name, host, methods, getters) in [
            (
                "MediaSource",
                ObjectHost::MediaSourceConstructor,
                &[
                    ("addSourceBuffer", MseOp::AddSourceBuffer),
                    ("removeSourceBuffer", MseOp::RemoveSourceBuffer),
                    ("endOfStream", MseOp::EndOfStream),
                ][..],
                &[
                    ("readyState", MseOp::ReadyState),
                    ("duration", MseOp::Duration),
                ][..],
            ),
            (
                "SourceBuffer",
                ObjectHost::DomConstructor,
                &[("appendBuffer", MseOp::AppendBuffer)][..],
                &[("updating", MseOp::Updating), ("buffered", MseOp::Buffered)][..],
            ),
            (
                "SourceBufferList",
                ObjectHost::DomConstructor,
                &[][..],
                &[("length", MseOp::ListLength)][..],
            ),
            (
                "TimeRanges",
                ObjectHost::DomConstructor,
                &[("start", MseOp::RangeStart), ("end", MseOp::RangeEnd)][..],
                &[("length", MseOp::RangeLength)][..],
            ),
        ] {
            let prototype = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(if name == "TimeRanges" {
                    object_prototype
                } else {
                    event_target
                }),
                ..JsObject::default()
            });
            let constructor = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host,
                ..JsObject::default()
            });
            objects[constructor.0].properties.insert(
                "prototype",
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(prototype),
                    writable: false,
                    enumerable: false,
                    configurable: false,
                },
            );
            objects[prototype.0].properties.insert(
                "constructor",
                PropertyDescriptor::builtin(JsValue::Object(constructor)),
            );
            objects[global.0].properties.insert(
                name,
                PropertyDescriptor::builtin(JsValue::Object(constructor)),
            );
            for (method, operation) in methods {
                Self::install_builtin_methods(
                    objects,
                    function_prototype,
                    prototype,
                    &[(*method, NativeFunction::MediaSource(*operation))],
                );
            }
            for (property, operation) in getters {
                Self::mse_getter(objects, function_prototype, prototype, property, *operation);
            }
            if name == "MediaSource" {
                Self::install_builtin_methods(
                    objects,
                    function_prototype,
                    constructor,
                    &[(
                        "isTypeSupported",
                        NativeFunction::MediaSource(MseOp::IsTypeSupported),
                    )],
                );
            }
        }
    }

    /// Installs the `Video` (`HTMLVideoElement`) surface: a global
    /// constructor in the `Image`/`XMLHttpRequest` style whose instances
    /// expose `play`/`pause`/`load`/`canPlayType` and plain playback
    /// properties.
    ///
    /// Media loads queue through the shared network pending queue; the
    /// embedding drains them with `take_pending_fetch_requests` and completes
    /// them through `settle_video_fetch`.
    fn install_video(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) {
        let video_prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, function) in [
            ("play", NativeFunction::VideoPlay),
            ("pause", NativeFunction::VideoPause),
            ("load", NativeFunction::VideoLoad),
            ("canPlayType", NativeFunction::VideoCanPlayType),
            ("addEventListener", NativeFunction::AddEventListener),
            ("removeEventListener", NativeFunction::RemoveEventListener),
            ("dispatchEvent", NativeFunction::DispatchEvent),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[video_prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        let video_constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::VideoConstructor,
            ..JsObject::default()
        });
        objects[video_constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(video_prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[video_prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(video_constructor)),
        );
        objects[global.0].properties.insert(
            "Video",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(video_constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        // `Audio` is the classic `new Audio(src)` constructor: the same media
        // element surface, with the first argument as `src` (HTML §4.8.5).
        let audio_constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::AudioConstructor,
            ..JsObject::default()
        });
        objects[audio_constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(video_prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[global.0].properties.insert(
            "Audio",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(audio_constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
    }

    /// The statics on `Promise` and the `get [Symbol.species]` accessor. Each
    /// static is a plain native function, so the receiver it is called on reaches
    /// it as `this`: the spec's generic `NewPromiseCapability(C)` depends on that.
    fn install_promise_statics(
        objects: &mut ObjectSlots,
        promise: ObjectId,
        function_prototype: ObjectId,
    ) {
        for (name, function, length) in [
            ("resolve", NativeFunction::PromiseResolve, 1.0),
            ("reject", NativeFunction::PromiseReject, 1.0),
            ("withResolvers", NativeFunction::PromiseWithResolvers, 0.0),
            ("try", NativeFunction::PromiseTry, 1.0),
            ("all", NativeFunction::PromiseAll, 1.0),
            ("allSettled", NativeFunction::PromiseAllSettled, 1.0),
            ("allKeyed", NativeFunction::PromiseAllKeyed, 1.0),
            (
                "allSettledKeyed",
                NativeFunction::PromiseAllSettledKeyed,
                1.0,
            ),
            ("any", NativeFunction::PromiseAny, 1.0),
            ("race", NativeFunction::PromiseRace, 1.0),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                properties: Self::function_metadata(name, length),
                ..JsObject::default()
            });
            objects[promise.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        // ECMA-262 27.2.5.4.9: `get Promise[@@species]` returns `this`.
        let species_getter = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::PromiseSpecies),
            properties: Self::function_metadata("get [Symbol.species]", 0.0),
            ..JsObject::default()
        });
        let species = JsSymbol::well_known("@@species");
        objects[promise.0].symbols.insert(
            species.id(),
            (
                species,
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: Some(species_getter),
                    setter: None,
                    value: JsValue::Undefined,
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
    }

    /// Install `Promise`, returning the constructor and `Promise.prototype`.
    fn install_promise(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
        error_prototype: ObjectId,
    ) -> (ObjectId, ObjectId, ObjectId) {
        let promise = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::PromiseConstructor,
            ..JsObject::default()
        });
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        for (name, function, length) in [
            ("then", NativeFunction::PromiseThen, 2.0),
            ("catch", NativeFunction::PromiseCatch, 1.0),
            ("finally", NativeFunction::PromiseFinally, 1.0),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                properties: Self::function_metadata(name, length),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        objects[prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(promise)),
        );
        objects[promise.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        Self::install_promise_statics(objects, promise, function_prototype);
        let aggregate_error_prototype =
            Self::install_aggregate_error(objects, global, error_prototype);
        // `Promise.prototype[Symbol.toStringTag] === "Promise"`
        {
            let tag = JsSymbol::well_known("@@toStringTag");
            objects[prototype.0].symbols.insert(
                tag.id(),
                (
                    tag,
                    // ECMA-262 27.2.5.5: the tag is read-only, unlike the methods.
                    PropertyDescriptor {
                        writable: false,
                        ..PropertyDescriptor::builtin(JsValue::String(
                            ("Promise".to_owned()).into(),
                        ))
                    },
                ),
            );
        }
        objects[global.0].properties.insert(
            "Promise",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(promise),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        (promise, prototype, aggregate_error_prototype)
    }

    /// `AggregateError`, the rejection reason `Promise.any` produces.
    ///
    /// `errors` is an own property of each *instance*, not an accessor on the
    /// prototype: the specification defines it that way, and a prototype
    /// accessor would need a hidden slot that this engine's objects do not have.
    /// The prototype hangs off `%Error.prototype%`, so `instanceof Error` and
    /// `toString()` follow the ordinary error contract and `message` is the
    /// conventional empty string when none was given.
    fn install_aggregate_error(
        objects: &mut ObjectSlots,
        global: ObjectId,
        error_prototype: ObjectId,
    ) -> ObjectId {
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(error_prototype),
            ..JsObject::default()
        });
        let error_constructor = match objects[error_prototype.0].properties.get("constructor") {
            Some(descriptor) => match &descriptor.value {
                JsValue::Object(constructor) => *constructor,
                _ => unreachable!("Error.prototype.constructor is intrinsic"),
            },
            None => unreachable!("Error is installed before AggregateError"),
        };
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(error_constructor),
            host: ObjectHost::AggregateErrorConstructor,
            ..JsObject::default()
        });
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        objects[constructor.0].properties.insert(
            "name",
            Self::function_metadata_slot(JsValue::String(("AggregateError".to_owned()).into())),
        );
        objects[constructor.0]
            .properties
            .insert("length", Self::function_metadata_slot(JsValue::Number(2.0)));
        for (name, value) in [("name", "AggregateError"), ("message", "")] {
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::String((value.to_owned()).into()),
                    writable: true,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
        objects[prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(constructor)),
        );
        objects[global.0].properties.insert(
            "AggregateError",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        prototype
    }

    /// `SuppressedError` (ECMA-262 explicit resource management), returning
    /// `%SuppressedError.prototype%`. The constructor's `[[Prototype]]` is
    /// `%Error%` and the prototype inherits `%Error.prototype%`. Instances get
    /// `error` and `suppressed` as own, non-enumerable properties, which the
    /// runtime defines itself (`runtime::builtins::explicit_resource`).
    /// `ShadowRealm` and `%ShadowRealm.prototype%` (`ShadowRealm` proposal): the
    /// constructor, `evaluate` and `@@toStringTag`.
    fn install_shadow_realm(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> ObjectId {
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::ShadowRealmConstructor,
            properties: Self::function_metadata("ShadowRealm", 0.0),
            ..JsObject::default()
        });
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        for (name, function, length) in [
            ("evaluate", NativeFunction::ShadowRealmEvaluate, 1.0),
            ("importValue", NativeFunction::ShadowRealmImportValue, 2.0),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                prototype: Some(function_prototype),
                host: ObjectHost::NativeFunction(function),
                properties: Self::function_metadata(name, length),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        objects[prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(constructor)),
        );
        let tag = JsSymbol::well_known("@@toStringTag");
        objects[prototype.0].symbols.insert(
            tag.id(),
            (
                tag,
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::String(("ShadowRealm".to_owned()).into()),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
        objects[global.0].properties.insert(
            "ShadowRealm",
            PropertyDescriptor::builtin(JsValue::Object(constructor)),
        );
        prototype
    }

    fn install_suppressed_error(
        objects: &mut ObjectSlots,
        global: ObjectId,
        function_prototype: ObjectId,
        error_prototype: ObjectId,
    ) -> ObjectId {
        let error_constructor = match objects[error_prototype.0].properties.get("constructor") {
            Some(PropertyDescriptor {
                value: JsValue::Object(constructor),
                ..
            }) => *constructor,
            _ => function_prototype,
        };
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(error_prototype),
            ..JsObject::default()
        });
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(error_constructor),
            host: ObjectHost::SuppressedErrorConstructor,
            properties: Self::function_metadata("SuppressedError", 3.0),
            ..JsObject::default()
        });
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        for (name, value) in [("name", "SuppressedError"), ("message", "")] {
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::String((value.to_owned()).into())),
            );
        }
        objects[prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(constructor)),
        );
        objects[global.0].properties.insert(
            "SuppressedError",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        prototype
    }

    /// `DisposableStack` or `AsyncDisposableStack` (ECMA-262 explicit resource
    /// management), returning the prototype. It holds the constructor's
    /// `prototype`, the five methods, the `disposed` getter, `constructor`, and
    /// `@@toStringTag`. The disposal method is one function object under its
    /// name and under its symbol (`Symbol.dispose` or `Symbol.asyncDispose`).
    fn install_disposable_stack(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
        kind: DisposeStackKind,
    ) -> ObjectId {
        let name = if kind.is_async() {
            "AsyncDisposableStack"
        } else {
            "DisposableStack"
        };
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            ..JsObject::default()
        });
        let constructor = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::DisposableStackConstructor(kind),
            properties: Self::function_metadata(name, 0.0),
            ..JsObject::default()
        });
        objects[constructor.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        Self::install_disposable_stack_methods(objects, prototype, function_prototype, kind);
        objects[prototype.0].properties.insert(
            "constructor",
            PropertyDescriptor::builtin(JsValue::Object(constructor)),
        );
        // `@@toStringTag` is read-only, like `Promise.prototype`'s.
        let tag = JsSymbol::well_known("@@toStringTag");
        objects[prototype.0].symbols.insert(
            tag.id(),
            (
                tag,
                PropertyDescriptor {
                    writable: false,
                    ..PropertyDescriptor::builtin(JsValue::String((name.to_owned()).into()))
                },
            ),
        );
        objects[global.0].properties.insert(
            name.to_owned(),
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(constructor),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        prototype
    }

    /// `Symbol.dispose` and `Symbol.asyncDispose` on the `Symbol` constructor
    /// (ECMA-262 explicit resource management): non-writable, non-configurable
    /// data properties, unlike the well-known symbols beside them.
    fn install_dispose_symbols(objects: &mut ObjectSlots, symbol_constructor: ObjectId) {
        for (name, key) in [("dispose", "@@dispose"), ("asyncDispose", "@@asyncDispose")] {
            objects[symbol_constructor.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Symbol(JsSymbol::well_known(key)),
                    writable: false,
                    enumerable: false,
                    configurable: false,
                },
            );
        }
    }

    /// The five methods and the `disposed` getter of a stack prototype. The
    /// disposal method is the same object under `dispose` (or `disposeAsync`)
    /// and under `@@dispose` (or `@@asyncDispose`).
    fn install_disposable_stack_methods(
        objects: &mut ObjectSlots,
        prototype: ObjectId,
        function_prototype: ObjectId,
        kind: DisposeStackKind,
    ) {
        let (dispose_name, dispose_symbol) = if kind.is_async() {
            ("disposeAsync", "@@asyncDispose")
        } else {
            ("dispose", "@@dispose")
        };
        for (method, operation, length) in [
            ("adopt", DisposeStackOp::Adopt, 2.0),
            ("defer", DisposeStackOp::Defer, 1.0),
            (dispose_name, DisposeStackOp::Dispose, 0.0),
            ("move", DisposeStackOp::Move, 0.0),
            ("use", DisposeStackOp::Use, 1.0),
        ] {
            let function = Self::push_native_method(
                objects,
                function_prototype,
                NativeFunction::DisposeStack(operation, kind),
                method,
                length,
            );
            objects[prototype.0].properties.insert(
                method.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(function)),
            );
            if operation == DisposeStackOp::Dispose {
                let symbol = JsSymbol::well_known(dispose_symbol);
                objects[prototype.0].symbols.insert(
                    symbol.id(),
                    (
                        symbol,
                        PropertyDescriptor::builtin(JsValue::Object(function)),
                    ),
                );
            }
        }
        let getter = Self::push_native_method(
            objects,
            function_prototype,
            NativeFunction::DisposeStack(DisposeStackOp::Disposed, kind),
            "get disposed",
            0.0,
        );
        objects[prototype.0].properties.insert(
            "disposed",
            PropertyDescriptor {
                empty_accessor: false,
                getter: Some(getter),
                setter: None,
                value: JsValue::Undefined,
                writable: false,
                enumerable: false,
                configurable: true,
            },
        );
    }

    /// A built-in function object running `function`, with its `name` and
    /// `length` set explicitly, because the arity table does not know it.
    fn push_native_method(
        objects: &mut ObjectSlots,
        function_prototype: ObjectId,
        function: NativeFunction,
        name: &str,
        length: f64,
    ) -> ObjectId {
        let id = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(function),
            properties: Self::function_metadata(name, length),
            ..JsObject::default()
        });
        id
    }

    /// `Array.of`, the `Array[Symbol.species]` getter (ECMA-262 23.1.2.5) and
    /// `Array.prototype[Symbol.unscopables]` (ECMA-262 23.1.3.41), which is a
    /// null-prototype object naming the methods `with` must not shadow.
    fn install_array_statics(
        objects: &mut ObjectSlots,
        array: ObjectId,
        prototype: ObjectId,
        function_prototype: ObjectId,
    ) {
        let from = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::ArrayFrom),
            ..JsObject::default()
        });
        objects[array.0]
            .properties
            .insert("from", PropertyDescriptor::builtin(JsValue::Object(from)));
        let of = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::ArrayOf),
            ..JsObject::default()
        });
        objects[array.0]
            .properties
            .insert("of", PropertyDescriptor::builtin(JsValue::Object(of)));
        let from_async = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::ArrayFromAsync),
            ..JsObject::default()
        });
        objects[array.0].properties.insert(
            "fromAsync",
            PropertyDescriptor::builtin(JsValue::Object(from_async)),
        );
        let species_getter = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::NativeFunction(NativeFunction::ArraySpecies),
            properties: Self::function_metadata("get [Symbol.species]", 0.0),
            ..JsObject::default()
        });
        let species = JsSymbol::well_known("@@species");
        objects[array.0].symbols.insert(
            species.id(),
            (
                species,
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: Some(species_getter),
                    setter: None,
                    value: JsValue::Undefined,
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
        let unscopables = ObjectId(objects.len());
        objects.push(JsObject::default());
        for name in [
            "at",
            "copyWithin",
            "entries",
            "fill",
            "find",
            "findIndex",
            "findLast",
            "findLastIndex",
            "flat",
            "flatMap",
            "includes",
            "keys",
            "toReversed",
            "toSorted",
            "toSpliced",
            "values",
        ] {
            objects[unscopables.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::data(JsValue::Boolean(true)),
            );
        }
        let unscopables_symbol = JsSymbol::well_known("@@unscopables");
        objects[prototype.0].symbols.insert(
            unscopables_symbol.id(),
            (
                unscopables_symbol,
                PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Object(unscopables),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            ),
        );
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Array and its prototype methods install together"
    )]
    fn install_array(
        objects: &mut ObjectSlots,
        global: ObjectId,
        object_prototype: ObjectId,
        function_prototype: ObjectId,
    ) -> (ObjectId, ObjectId) {
        // ECMA-262 23.1.3: `Array.prototype` is itself an Array exotic object
        // whose `length` is +0.
        let prototype = ObjectId(objects.len());
        objects.push(JsObject {
            prototype: Some(object_prototype),
            host: ObjectHost::Array,
            ..JsObject::default()
        });
        objects[prototype.0].properties.insert(
            "length",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Number(0.0),
                writable: true,
                enumerable: false,
                configurable: false,
            },
        );
        for (name, function) in [
            ("push", NativeFunction::ArrayPush),
            ("pop", NativeFunction::ArrayPop),
            ("join", NativeFunction::ArrayJoin),
            ("indexOf", NativeFunction::ArrayIndexOf),
            ("slice", NativeFunction::ArraySlice),
            ("splice", NativeFunction::ArraySplice),
            ("reverse", NativeFunction::ArrayReverse),
            ("sort", NativeFunction::ArraySort),
            ("concat", NativeFunction::ArrayConcat),
            ("shift", NativeFunction::ArrayShift),
            ("unshift", NativeFunction::ArrayUnshift),
            ("forEach", NativeFunction::ArrayForEach),
            ("map", NativeFunction::ArrayMap),
            ("filter", NativeFunction::ArrayFilter),
            ("some", NativeFunction::ArraySome),
            ("find", NativeFunction::ArrayFind),
            ("findIndex", NativeFunction::ArrayFindIndex),
            ("findLast", NativeFunction::ArrayFindLast),
            ("findLastIndex", NativeFunction::ArrayFindLastIndex),
            ("every", NativeFunction::ArrayEvery),
            ("includes", NativeFunction::ArrayIncludes),
            ("at", NativeFunction::ArrayAt),
            ("flat", NativeFunction::ArrayFlat),
            ("reduce", NativeFunction::ArrayReduce),
            ("reduceRight", NativeFunction::ArrayReduceRight),
            ("toString", NativeFunction::ArrayPrototypeToString),
            ("toLocaleString", NativeFunction::ArrayToLocaleString),
            ("lastIndexOf", NativeFunction::ArrayLastIndexOf),
            ("flatMap", NativeFunction::ArrayFlatMap),
            ("fill", NativeFunction::ArrayFill),
            ("copyWithin", NativeFunction::ArrayCopyWithin),
            ("toSorted", NativeFunction::ArrayToSorted),
            ("toReversed", NativeFunction::ArrayToReversed),
            ("toSpliced", NativeFunction::ArrayToSpliced),
            ("with", NativeFunction::ArrayWith),
            ("values", NativeFunction::ArrayValues),
            ("keys", NativeFunction::ArrayKeys),
            ("entries", NativeFunction::ArrayEntries),
        ] {
            let method = ObjectId(objects.len());
            objects.push(JsObject {
                host: ObjectHost::NativeFunction(function),
                ..JsObject::default()
            });
            objects[prototype.0].properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::Object(method)),
            );
        }
        let values = match objects[prototype.0]
            .properties
            .get("values")
            .map(|descriptor| &descriptor.value)
        {
            Some(JsValue::Object(values)) => *values,
            _ => unreachable!("Array.prototype.values is installed by the loop above"),
        };
        // `Array.prototype[Symbol.iterator]` is the same function object as
        // `values`, so iterator helpers work on arrays directly.
        let symbol = JsSymbol::well_known("@@iterator");
        objects[prototype.0].symbols.insert(
            symbol.id(),
            (symbol, PropertyDescriptor::builtin(JsValue::Object(values))),
        );
        let array = ObjectId(objects.len());
        objects.push(JsObject {
            host: ObjectHost::ArrayConstructor,
            ..JsObject::default()
        });
        let is_array = ObjectId(objects.len());
        objects.push(JsObject {
            host: ObjectHost::BoundFunction {
                function: NativeFunction::ArrayIsArray,
                receiver: array,
            },
            ..JsObject::default()
        });
        objects[array.0].properties.insert(
            "isArray",
            PropertyDescriptor::builtin(JsValue::Object(is_array)),
        );
        Self::install_array_statics(objects, array, prototype, function_prototype);
        objects[array.0].properties.insert(
            "prototype",
            PropertyDescriptor {
                writable: false,
                enumerable: false,
                configurable: false,
                ..PropertyDescriptor::data(JsValue::Object(prototype))
            },
        );
        objects[global.0].properties.insert(
            "Array",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(array),
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        (prototype, values)
    }

    #[must_use]
    pub fn global_object(&self) -> ObjectId {
        self.global
    }

    #[must_use]
    pub fn document_object(&self) -> ObjectId {
        self.document
    }

    #[must_use]
    pub fn object(&self, object: ObjectId) -> Option<&JsObject> {
        self.objects.get(object.0)
    }

    pub(crate) fn object_mut(&mut self, object: ObjectId) -> Option<&mut JsObject> {
        self.objects.get_mut(object.0)
    }

    /// Allocate an ordinary object with an optional prototype.
    pub fn create_object(&mut self, prototype: Option<ObjectId>) -> ObjectId {
        self.allocate(JsObject {
            prototype,
            ..JsObject::default()
        })
    }

    pub(crate) fn create_ordinary_object(&mut self) -> ObjectId {
        self.create_object(Some(self.object_prototype))
    }

    pub(crate) fn create_error(
        &mut self,
        prototype: ObjectId,
        message: Option<String>,
    ) -> ObjectId {
        // The `Error` host is the engine's stand-in for the spec's `[[ErrorData]]`
        // slot, which is what `Object.prototype.toString` reads to answer
        // `[object Error]` for an error instance rather than `[object Object]`.
        let error = self.allocate(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::ErrorInstance,
            ..JsObject::default()
        });
        if let Some(message) = message {
            self.objects[error.0].properties.insert(
                "message",
                PropertyDescriptor::builtin(JsValue::String((message).into())),
            );
        }
        error
    }

    /// A fresh arguments object of the current realm: its indices live in the
    /// dense element vector with one writable, enumerable, configurable data
    /// property per argument; `length` and `callee` follow, and `@@iterator`
    /// is `%Array.prototype.values%`. `map` is its `[[ParameterMap]]` when
    /// mapped. Arguments objects are created on every call whose function can
    /// observe `arguments`, so constructing the slots directly avoids decimal
    /// key Strings and the generic define-property path for each argument.
    pub(crate) fn create_arguments_object(
        &mut self,
        map: Option<ArgumentsMap>,
        arguments: &[JsValue],
        callee: ObjectId,
    ) -> ObjectId {
        let mapped = map.is_some();
        let length = JsValue::Number(f64::from(
            u32::try_from(arguments.len()).unwrap_or(u32::MAX),
        ));
        // A mapped object's `callee` is the function itself. An unmapped one's
        // is an accessor that throws, `%ThrowTypeError%` and non-configurable.
        let callee_property = if mapped {
            PropertyDescriptor::builtin(JsValue::Object(callee))
        } else {
            let thrower = self.throw_type_error;
            PropertyDescriptor {
                empty_accessor: false,
                value: JsValue::Undefined,
                writable: false,
                getter: Some(thrower),
                setter: Some(thrower),
                enumerable: false,
                configurable: false,
            }
        };
        let iterator_symbol = JsSymbol::well_known("@@iterator");
        let iterator_descriptor =
            PropertyDescriptor::builtin(JsValue::Object(self.array_prototype_values));
        let properties = PropertyMap::fixed(
            PropertyLayout::Arguments,
            [PropertyDescriptor::builtin(length), callee_property],
        );
        let mut symbols = IdMap::default();
        symbols.insert(iterator_symbol.id(), (iterator_symbol, iterator_descriptor));
        let elements = arguments
            .iter()
            .map(|value| Some(DenseElement::Value(value.clone())))
            .collect();
        self.allocate(JsObject {
            properties,
            elements,
            symbols,
            prototype: Some(self.object_prototype),
            host: ObjectHost::Arguments(map),
            ..JsObject::default()
        })
    }

    /// The `[[ParameterMap]]` of `object`, when it is a mapped arguments object.
    pub(crate) fn argument_map_mut(&mut self, object: ObjectId) -> Option<&mut ArgumentsMap> {
        match &mut self.objects.get_mut(object.0)?.host {
            ObjectHost::Arguments(Some(map)) => Some(map),
            _ => None,
        }
    }

    pub(crate) fn create_array(&mut self) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.array_prototype),
            host: ObjectHost::Array,
            properties: PropertyMap::fixed(
                PropertyLayout::Array,
                [PropertyDescriptor {
                    empty_accessor: false,
                    getter: None,
                    setter: None,
                    value: JsValue::Number(0.0),
                    writable: true,
                    enumerable: false,
                    configurable: false,
                }],
            ),
            ..JsObject::default()
        })
    }

    /// Fill a fresh Array with `slots` (a `None` slot is an elision hole) and
    /// set its length. Array literals and every `create_array_from_values`
    /// result used to allocate a decimal key String and walk the generic
    /// property path for each element; the array is fresh, extensible and has
    /// no intercepted indices, so storing the dense slots directly is exact.
    /// Append one element slot (a `None` slot is an elision hole) to an Array
    /// literal being evaluated. The partially built array is rooted, so the
    /// stored values stay alive across later element evaluations without a
    /// temporary slots vector.
    pub(crate) fn push_array_literal_element(&mut self, object: ObjectId, slot: Option<JsValue>) {
        if let Some(target) = self.objects.get_mut(object.0) {
            target.elements.push(slot.map(DenseElement::Value));
        }
    }

    /// Publish the dense element count of a just-built array literal as its
    /// `length`. `create_array` installed the writable length property.
    pub(crate) fn finish_array_literal(&mut self, object: ObjectId) {
        if let Some(target) = self.objects.get_mut(object.0)
            && let Some(length_property) = target.properties.get_mut("length")
        {
            let length = u32::try_from(target.elements.len()).unwrap_or(u32::MAX);
            length_property.value = JsValue::Number(f64::from(length));
        }
    }

    pub(crate) fn store_array_elements<I>(&mut self, object: ObjectId, slots: I)
    where
        I: IntoIterator<Item = Option<JsValue>>,
    {
        let Some(target) = self.objects.get_mut(object.0) else {
            return;
        };
        target.elements.clear();
        target
            .elements
            .extend(slots.into_iter().map(|slot| slot.map(DenseElement::Value)));
        let length = u32::try_from(target.elements.len()).unwrap_or(u32::MAX);
        if let Some(length_property) = target.properties.get_mut("length") {
            length_property.value = JsValue::Number(f64::from(length));
        }
    }

    /// Writes `value` into an existing own writable data property `key`,
    /// returning it untouched when the property is absent, an accessor, or
    /// read-only so the caller can run the full `[[Set]]` algorithm. This is
    /// the common `obj.field = value` write without a descriptor clone or a
    /// second property lookup.
    pub(crate) fn try_set_own_data(
        &mut self,
        object: ObjectId,
        key: &str,
        value: JsValue,
    ) -> Result<(), JsValue> {
        let Some(target) = self.objects.get_mut(object.0) else {
            return Err(value);
        };
        if let Some(index) = dense_array_index(target, key) {
            if let Some(Some(element)) = target.elements.get_mut(index) {
                let Some(slot) = element.writable_data() else {
                    return Err(value);
                };
                if let ObjectHost::Arguments(Some(map)) = &target.host {
                    map.store(key, &value);
                }
                *slot = value;
                return Ok(());
            }
            return Err(value);
        }
        let mapped = matches!(target.host, ObjectHost::Arguments(_));
        let Some(property) = target.properties.get_mut(key) else {
            return Err(value);
        };
        if !property.writable || property.is_accessor() {
            return Err(value);
        }
        // An arguments object's mapped index also writes its parameter. The
        // host keeps the binding record; `stored_value` overrides the slot.
        if mapped && let ObjectHost::Arguments(Some(map)) = &target.host {
            map.store(key, &value);
        }
        property.value = value;
        if target.deferred_function_prototype && key == "prototype" {
            target.deferred_function_prototype = false;
        }
        Ok(())
    }

    /// Define or replace an own data property.
    ///
    /// Returns `false` if a non-configurable property prevents replacement or
    /// the object does not exist.
    pub(crate) fn define_property(
        &mut self,
        object: ObjectId,
        key: impl Into<PropertyNameKey>,
        descriptor: PropertyDescriptor,
    ) -> bool {
        let key = key.into();
        let key_text = key.as_str();
        if is_canonical_index(key_text) {
            self.note_indexed_property_write(object);
        }
        // A typed array's canonical numeric keys are elements, never stored
        // properties; the runtime's [[DefineOwnProperty]] writes them.
        if self.typed_key(object, key_text) != TypedKey::Ordinary {
            return false;
        }
        let Some(target) = self.objects.get_mut(object.0) else {
            return false;
        };
        // Only indices within the wrapped UTF-16 string are virtual slots.
        // Larger indices use the ordinary descriptor and extensibility rules.
        if let ObjectHost::StringPrimitive(text) = &target.host
            && string_exotic_property(text, key_text).is_some()
        {
            return false;
        }
        let dense_index = dense_array_index(target, key_text)
            .filter(|_| !target.properties.contains_key(key_text));
        let existing = match dense_index {
            Some(index) => target
                .elements
                .get(index)
                .and_then(Option::as_ref)
                .map(DenseElement::property),
            None => target.properties.get(key_text).map(PropertyRef::Detailed),
        };
        if let Some(property) = existing {
            if let Some(current) = property.detailed()
                && !current.configurable
                && !non_configurable_redefinition_allowed(current, &descriptor)
            {
                return false;
            }
        } else if !target.extensible {
            return false;
        }
        // ECMA-262 10.4.2.1: an array index at or past an Array's length grows
        // the length to cover it, and a read-only length refuses it.
        let mut grown_length = None;
        if matches!(target.host, ObjectHost::Array)
            && let Some(index) = canonical_index(key_text)
            && index < u32::MAX
            && let Some(length) = target.properties.get("length")
            && let JsValue::Number(current) = length.value
            && f64::from(index) >= current
        {
            if !length.writable {
                return false;
            }
            grown_length = Some(f64::from(index) + 1.0);
        }
        if let Some(new_length) = grown_length
            && let Some(length) = target.properties.get_mut("length")
        {
            length.value = JsValue::Number(new_length);
        }
        if let Some(index) = dense_index {
            if target.elements.len() <= index {
                target.elements.resize_with(index + 1, || None);
            }
            target.elements[index] = Some(descriptor.into());
            return true;
        }
        if target.deferred_function_prototype && key_text == "prototype" {
            target.deferred_function_prototype = false;
        }
        target.properties.define(key, descriptor);
        true
    }

    /// [[`GetPrototypeOf`]].
    #[must_use]
    pub(crate) fn get_prototype(&self, object: ObjectId) -> Option<ObjectId> {
        self.objects.get(object.0).and_then(JsObject::prototype)
    }

    /// The realm's `%Object.prototype%`.
    #[must_use]
    pub(crate) fn object_prototype(&self) -> ObjectId {
        self.object_prototype
    }

    /// The realm's `%Function.prototype%`.
    pub(crate) fn function_prototype(&self) -> ObjectId {
        self.function_prototype
    }

    /// The realm's `%MediaQueryList.prototype%`, which `matchMedia` stamps onto
    /// each list it creates.
    #[must_use]
    pub(crate) fn media_query_list_prototype(&self) -> ObjectId {
        self.media_query_list_prototype
    }

    /// Make a class constructor's `prototype` property non-writable, as
    /// `ClassDefinitionEvaluation` requires (ordinary functions keep a
    /// writable prototype).
    pub(crate) fn configure_class_prototype(&mut self, function: ObjectId, prototype: ObjectId) {
        let Some(target) = self.objects.get_mut(function.0) else {
            return;
        };
        target.properties.insert(
            "prototype",
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(prototype),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
    }

    /// Own private method/accessor descriptor, if present on `object` itself.
    #[must_use]
    pub(crate) fn own_private_method(
        &self,
        object: ObjectId,
        id: u64,
    ) -> Option<PropertyDescriptor> {
        self.objects
            .get(object.0)
            .and_then(|target| target.private_method(id).cloned())
    }

    pub(crate) fn set_private_field(&mut self, object: ObjectId, id: u64, value: JsValue) {
        if let Some(target) = self.objects.get_mut(object.0) {
            target.set_private_field(id, value);
        }
    }

    #[must_use]
    pub(crate) fn private_field(&self, object: ObjectId, id: u64) -> Option<&JsValue> {
        self.objects.get(object.0)?.private_field(id)
    }

    #[must_use]
    pub(crate) fn has_private_field(&self, object: ObjectId, id: u64) -> bool {
        self.objects
            .get(object.0)
            .is_some_and(|target| target.has_private_field(id))
    }

    pub(crate) fn define_private_method(
        &mut self,
        object: ObjectId,
        id: u64,
        descriptor: PropertyDescriptor,
    ) {
        if let Some(target) = self.objects.get_mut(object.0) {
            target.define_private_method(id, descriptor);
        }
    }

    /// [[`SetPrototypeOf`]] for ordinary objects (class inheritance wiring).
    pub(crate) fn set_prototype(&mut self, object: ObjectId, prototype: Option<ObjectId>) -> bool {
        let Some(target) = self.objects.get(object.0) else {
            return false;
        };
        if target.prototype == prototype {
            return true;
        }
        // %Object.prototype% is an immutable-prototype exotic in every realm
        // (ECMA-262 20.1.3). Only a SameValue change is accepted.
        if object == self.realms[target.realm.0].object_prototype {
            return false;
        }
        // A changed Array prototype, or a changed default prototype shared by
        // every Array, can introduce inherited indexed properties; dense
        // element fast paths must then check the chain.
        if (matches!(target.host, ObjectHost::Array) && prototype != Some(self.array_prototype))
            || object == self.array_prototype
            || object == self.object_prototype
        {
            self.numeric_prototype_risk = true;
        }
        if !target.extensible {
            return false;
        }
        let mut candidate = prototype;
        for _ in 0..self.objects.len() {
            let Some(current) = candidate else {
                self.objects[object.0].prototype = prototype;
                return true;
            };
            if current == object {
                return false;
            }
            candidate = match self.objects.get(current.0) {
                Some(parent) => parent.prototype,
                None => return false,
            };
        }
        // Existing corrupt cycles should not be extended by another write.
        false
    }

    /// A private method or accessor of `object` for `id`. It is an own element
    /// that the class installed on the instance (ECMA-262 7.3.32
    /// `PrivateElementFind`), so a prototype never supplies it.
    #[must_use]
    pub(crate) fn find_private_method(
        &self,
        object: ObjectId,
        id: u64,
    ) -> Option<PropertyDescriptor> {
        self.own_private_method(object, id)
    }

    /// Every private method and accessor installed as an own element of `object`.
    #[must_use]
    pub(crate) fn private_method_entries(
        &self,
        object: ObjectId,
    ) -> Vec<(u64, PropertyDescriptor)> {
        self.objects.get(object.0).map_or_else(Vec::new, |target| {
            target
                .private_methods
                .iter()
                .map(|(id, descriptor)| (*id, descriptor.clone()))
                .collect()
        })
    }

    /// Whether `object` already holds a private field or method for `id`, which
    /// a second initialization of the same element must reject (ECMA-262
    /// 7.3.29 `PrivateFieldAdd`, 7.3.31 `PrivateMethodOrAccessorAdd`).
    #[must_use]
    pub(crate) fn has_own_private_element(&self, object: ObjectId, id: u64) -> bool {
        self.objects.get(object.0).is_some_and(|target| {
            target.has_private_field(id) || target.private_method(id).is_some()
        })
    }

    /// `Object.preventExtensions`: new own properties are rejected.
    pub(crate) fn prevent_extensions(&mut self, object: ObjectId) -> bool {
        let Some(target) = self.objects.get_mut(object.0) else {
            return false;
        };
        // Integer-indexed objects can only become nonextensible when their
        // set of index properties cannot grow (IsTypedArrayFixedLength).
        if let ObjectHost::TypedArray { buffer, length, .. } = &target.host
            && (length.is_none() || (buffer.max_byte_length().is_some() && !buffer.is_shared()))
        {
            return false;
        }
        target.extensible = false;
        true
    }

    #[must_use]
    pub(crate) fn is_extensible(&self, object: ObjectId) -> bool {
        self.objects
            .get(object.0)
            .is_some_and(|target| target.extensible)
    }

    #[must_use]
    pub fn global(&self, key: &str) -> Option<JsValue> {
        // This internal fast path cannot execute an accessor, but the fixed
        // native Window.location getter simply returns this same identity.
        // WorkerLocation remains a read-only data property.
        if key == "location"
            && let Some(location) = self.window_location()
        {
            return Some(JsValue::Object(location));
        }
        self.get_property(self.global, key)
    }

    pub(crate) fn set_global(&mut self, key: &str, value: JsValue) -> bool {
        self.set_property_str(self.global, key, value)
    }

    /// Object limits account only for occupied slots.
    pub(crate) fn object_count(&self) -> usize {
        self.objects.len() - self.objects.free.len() - self.objects.retired
    }

    /// The frozen template object for this exact parsed site in the current realm.
    pub(crate) fn template_object(&self, site: &Arc<()>) -> Option<ObjectId> {
        self.template_objects
            .get(&(Arc::as_ptr(site) as usize))
            .map(|(_, object)| *object)
    }

    /// Register a freshly constructed template. The weak allocation handle
    /// prevents address reuse until the collector removes this obsolete entry.
    pub(crate) fn cache_template_object(&mut self, site: &Arc<()>, object: ObjectId) {
        self.template_objects
            .insert(Arc::as_ptr(site) as usize, (Arc::downgrade(site), object));
    }

    /// Read a Window's current event without looking at its replaceable
    /// public property.
    pub(crate) fn current_window_event(&self, realm: RealmId) -> Option<ObjectId> {
        self.record(realm).current_window_event
    }

    /// Save or restore the associated Window's internal current event across
    /// nested callback invocation.
    pub(crate) fn replace_current_window_event(
        &mut self,
        realm: RealmId,
        event: Option<ObjectId>,
    ) -> Option<ObjectId> {
        std::mem::replace(&mut self.realms[realm.0].current_window_event, event)
    }

    /// The unforgeable event getter belongs to the event's construction realm.
    pub(crate) fn event_is_trusted_getter(&self, event: ObjectId) -> ObjectId {
        self.record(self.object_realm(event))
            .event_is_trusted_getter
    }

    /// Fixed identity roots that must survive every collection: the global
    /// objects and intrinsics of every realm, and every existing DOM/platform
    /// wrapper identity.
    pub(crate) fn gc_identity_roots(&mut self) -> Vec<ObjectId> {
        // Once the parsed syntax is unreachable, this site can never execute
        // again. Its template object may still be marked via ordinary JS
        // references, but the realm map no longer keeps it alive by itself.
        for record in &mut self.realms {
            record
                .template_objects
                .retain(|_, (site, _)| site.strong_count() != 0);
        }
        self.realms
            .iter()
            .flat_map(RealmRecord::identity_roots)
            .collect()
    }
}

impl RealmRecord {
    pub(crate) const fn function_intrinsic_prototype(&self) -> ObjectId {
        self.function_prototype
    }

    pub(crate) const fn dynamic_function_intrinsic_prototype(
        &self,
        kind: FunctionKind,
    ) -> ObjectId {
        match kind {
            FunctionKind::Normal => self.function_intrinsic_prototype(),
            FunctionKind::Generator => self.generator_function_prototype,
            FunctionKind::Async => self.async_function_prototype,
            FunctionKind::AsyncGenerator => self.async_generator_function_prototype,
        }
    }

    pub(crate) const fn promise_intrinsic_prototype(&self) -> ObjectId {
        self.promise_prototype
    }

    pub(crate) const fn aggregate_error_intrinsic_prototype(&self) -> ObjectId {
        self.aggregate_error_prototype
    }

    pub(crate) const fn collection_intrinsic_prototype(&self, kind: CollectionKind) -> ObjectId {
        self.collection_prototypes[kind.prototype_index()]
    }

    pub(crate) const fn weak_ref_intrinsic_prototype(&self) -> ObjectId {
        self.weak_ref_prototype
    }

    pub(crate) const fn finalization_registry_intrinsic_prototype(&self) -> ObjectId {
        self.finalization_registry_prototype
    }

    pub(crate) const fn ordinary_object_prototype(&self) -> ObjectId {
        self.object_prototype
    }

    pub(crate) const fn array_intrinsic_prototype(&self) -> ObjectId {
        self.array_prototype
    }

    pub(crate) const fn date_intrinsic_prototype(&self) -> ObjectId {
        self.date_prototype
    }

    pub(crate) const fn regexp_intrinsic_prototype(&self) -> ObjectId {
        self.regexp_prototype
    }

    pub(crate) const fn iterator_intrinsic_prototype(&self) -> ObjectId {
        self.iterator_prototype
    }

    pub(crate) const fn buffer_intrinsic_prototype(&self, shared: bool) -> ObjectId {
        if shared {
            self.shared_array_buffer_prototype
        } else {
            self.array_buffer_prototype
        }
    }

    pub(crate) const fn uint8_array_intrinsic_prototype(&self) -> ObjectId {
        self.uint8_array_prototype
    }

    pub(crate) const fn disposable_stack_intrinsic_prototype(
        &self,
        kind: DisposeStackKind,
    ) -> ObjectId {
        match kind {
            DisposeStackKind::Sync => self.disposable_stack_prototype,
            DisposeStackKind::Async => self.async_disposable_stack_prototype,
        }
    }

    pub(crate) const fn suppressed_error_intrinsic_prototype(&self) -> ObjectId {
        self.suppressed_error_prototype
    }

    pub(crate) const fn data_view_intrinsic_prototype(&self) -> ObjectId {
        self.data_view_prototype
    }

    /// `%Error.prototype%` of this realm, the home object of the `stack`
    /// accessor's setter.
    pub(crate) const fn error_prototype(&self) -> ObjectId {
        self.error_prototype
    }

    pub(crate) const fn error_intrinsic_prototype(&self, kind: ErrorKind) -> ObjectId {
        self.error_prototypes[kind as usize]
    }

    pub(crate) const fn string_prototype(&self) -> ObjectId {
        self.string_prototype
    }

    pub(crate) const fn number_primitive_prototype(&self) -> ObjectId {
        self.number_primitive_prototype
    }

    pub(crate) const fn boolean_primitive_prototype(&self) -> ObjectId {
        self.boolean_primitive_prototype
    }

    pub(crate) const fn bigint_prototype(&self) -> ObjectId {
        self.bigint_prototype
    }

    /// The identity roots of this realm (see [`Realm::gc_identity_roots`]).
    fn identity_roots(&self) -> Vec<ObjectId> {
        let mut roots = Vec::with_capacity(
            32 + self.dom_prototypes.len()
                + self.temporal_prototypes.len()
                + self.intl_prototypes.len()
                + self.intl_legacy_constructors.len()
                + self.node_wrappers.len()
                + self.implementation_wrappers.len()
                + self.selection_wrappers.len()
                + self.range_wrappers.len()
                + self.class_list_wrappers.len()
                + self.style_declaration_wrappers.len()
                + self.computed_style_declaration_wrappers.len()
                + self.style_sheet_wrappers.len()
                + self.css_rule_list_wrappers.len()
                + self.css_rule_wrappers.len()
                + self.document_style_sheet_wrappers.len()
                + self.dataset_wrappers.len()
                + self.child_node_list_wrappers.len()
                + self.child_collection_wrappers.len()
                + self.form_controls_wrappers.len()
                + self.document_forms_wrappers.len()
                + self.document_all_wrappers.len(),
        );
        roots.push(self.global);
        roots.extend(self.template_objects.values().map(|(_, object)| *object));
        roots.extend(self.error_prototypes);
        roots.push(self.document);
        roots.extend(self.window_location);
        roots.push(self.window_parent);
        roots.extend(self.current_window_event);
        // A script can replace a global constructor. Literal creation,
        // boxing, async functions and host wrappers still use the original
        // intrinsics even after that property no longer names them.
        roots.extend([
            self.object_prototype,
            self.function_prototype,
            self.array_prototype,
            self.string_prototype,
            self.number_primitive_prototype,
            self.boolean_primitive_prototype,
            self.regexp_prototype,
            self.regexp_constructor,
            self.date_prototype,
            self.array_buffer_prototype,
            self.uint8_array_prototype,
            self.shared_array_buffer_prototype,
            self.data_view_prototype,
            self.symbol_prototype,
            self.bigint_prototype,
            self.promise_constructor,
            self.promise_prototype,
            self.map_prototype,
            self.element_prototype,
        ]);
        roots.extend(self.collection_prototypes);
        roots.push(self.weak_ref_prototype);
        roots.push(self.finalization_registry_prototype);
        roots.push(self.aggregate_error_prototype);
        roots.extend(self.dom_prototypes.values().copied());
        roots.push(self.error_prototype);
        roots.push(self.throw_type_error);
        roots.push(self.event_is_trusted_getter);
        roots.push(self.array_prototype_values);
        // The Selection object of each document, and every range a script can
        // still reach through `getRangeAt`, keep their identity for the life
        // of their document.
        roots.extend(self.selection_wrappers.values().copied());
        roots.extend(self.range_wrappers.values().copied());
        // The iterator prototypes are only reachable through helper objects,
        // which may all be garbage at collection time; keep them rooted.
        roots.push(self.iterator_prototype);
        roots.push(self.iterator_constructor);
        roots.push(self.array_iterator_prototype);
        roots.extend(self.source_iterator_prototypes);
        roots.push(self.generator_prototype);
        roots.push(self.generator_function_prototype);
        roots.push(self.async_function_prototype);
        roots.push(self.async_generator_prototype);
        roots.push(self.async_generator_function_prototype);
        roots.push(self.async_from_sync_iterator_prototype);
        roots.push(self.iterator_helper_prototype);
        roots.push(self.iterator_wrap_prototype);
        roots.push(self.regexp_string_iterator_prototype);
        // The Storage prototype is only reachable through the two area
        // objects, whose own keys are the caller's data.
        roots.push(self.storage_prototype);
        roots.push(self.disposable_stack_prototype);
        roots.push(self.async_disposable_stack_prototype);
        roots.push(self.suppressed_error_prototype);
        roots.push(self.shadow_realm_prototype);
        roots.push(self.media_query_list_prototype);
        roots.extend(self.temporal_prototypes.values().copied());
        roots.extend(self.intl_prototypes.values().copied());
        roots.extend(self.intl_legacy_constructors.values().copied());
        roots.extend(self.node_wrappers.values().copied());
        roots.extend(self.implementation_wrappers.values().copied());
        roots.extend(self.class_list_wrappers.values().copied());
        roots.extend(self.style_declaration_wrappers.values().copied());
        roots.extend(self.computed_style_declaration_wrappers.values().copied());
        roots.extend(self.style_sheet_wrappers.values().copied());
        roots.extend(self.css_rule_list_wrappers.values().copied());
        roots.extend(self.css_rule_wrappers.values().copied());
        roots.extend(self.document_style_sheet_wrappers.values().copied());
        roots.extend(self.dataset_wrappers.values().copied());
        roots.extend(self.child_node_list_wrappers.values().copied());
        roots.extend(self.child_collection_wrappers.values().copied());
        roots.extend(self.form_controls_wrappers.values().copied());
        roots.extend(self.document_forms_wrappers.values().copied());
        roots.extend(self.document_all_wrappers.values().copied());
        roots
    }
}

impl Realm {
    pub(crate) fn objects(&self) -> &ObjectArena {
        &self.objects
    }

    pub(crate) fn sweep_unmarked(
        &mut self,
        marked: &[bool],
        release_function: impl FnMut(usize),
        release_regex: impl FnMut(usize),
    ) -> usize {
        self.objects.sweep(marked, release_function, release_regex)
    }

    /// Replace the URL the global `location` object reports. `pushState` and
    /// `replaceState` use it, because the document URL changes without a load.
    pub(crate) fn set_location_url(&mut self, url: Url) {
        let Some(JsValue::Object(location)) = self.global("location") else {
            return;
        };
        // The legacy data components are rewritten with the host URL. The
        // browser href accessor is unforgeable and reads the host directly.
        let Some(object) = self.object_mut(location) else {
            return;
        };
        for (name, value) in location_components(&url) {
            if name == "href"
                && object
                    .properties
                    .get(name)
                    .is_some_and(PropertyDescriptor::is_accessor)
            {
                continue;
            }
            object.properties.insert(
                name.to_owned(),
                PropertyDescriptor::builtin(JsValue::String((value).into())),
            );
        }
        if let ObjectHost::Location(current) = &mut object.host {
            **current = url;
        }
    }

    pub(crate) fn host(&self, object: ObjectId) -> Option<ObjectHost> {
        self.objects.get(object.0).map(|object| object.host.clone())
    }

    /// The host of `object`, borrowed in place. Unlike [`Self::host`] this does not
    /// clone, so a collection's entries are inspected without copying them.
    pub(crate) fn host_ref(&self, object: ObjectId) -> Option<&ObjectHost> {
        self.objects.get(object.0).map(|record| &record.host)
    }

    pub(crate) fn host_mut(&mut self, object: ObjectId) -> Option<&mut ObjectHost> {
        self.objects
            .get_mut(object.0)
            .map(|object| &mut object.host)
    }

    /// Prototype-chain read that also reports the object the property was
    /// found on, so member resolution can distinguish a genuine override on
    /// an interface prototype from `Object.prototype`'s generic members.
    pub(crate) fn get_property_with_origin(
        &self,
        object: ObjectId,
        key: &str,
    ) -> Option<(JsValue, ObjectId)> {
        self.get_property_descriptor_with_origin(object, key)
            .map(|(descriptor, origin)| (descriptor.value, origin))
    }

    /// The descriptor of the first property `key` on `object`'s prototype
    /// chain, with the object that holds it. A data property then needs no
    /// second chain walk to read its value, and an accessor is recognized
    /// without running it here.
    pub(crate) fn get_property_descriptor_with_origin(
        &self,
        object: ObjectId,
        key: &str,
    ) -> Option<(PropertyDescriptor, ObjectId)> {
        if let Some(export) = self.namespace_export(object, key) {
            return Some((namespace_export_descriptor(export), object));
        }
        if let Some(descriptor) = self.string_exotic_descriptor(object, key) {
            return Some((descriptor, object));
        }
        let mut candidate = Some(object);
        let mut visited = 0usize;
        while let Some(id) = candidate {
            let current = self.objects.get(id.0)?;
            if let Some(property) = own_descriptor_ref(current, key) {
                return Some((stored_descriptor(current, key, property), id));
            }
            candidate = current.prototype;
            visited = visited.saturating_add(1);
            if visited > self.objects.len() {
                return None;
            }
        }
        None
    }

    /// The index of `object`'s export table, when `object` is a module namespace.
    fn namespace_index(&self, object: ObjectId) -> Option<usize> {
        match &self.objects.get(object.0)?.host {
            ObjectHost::ModuleNamespace(index) => Some(*index),
            _ => None,
        }
    }

    /// The export `key` of `object`, when `object` is a module namespace object.
    fn namespace_export(&self, object: ObjectId, key: &str) -> Option<&NamespaceExport> {
        let exports = &self.module_namespaces[self.namespace_index(object)?].exports;
        let position = exports
            .binary_search_by(|(name, _)| name.encode_utf16().cmp(key.encode_utf16()))
            .ok()?;
        Some(&exports[position].1)
    }

    /// Make `object` a module namespace object exporting `exports`, which are
    /// sorted by code unit (ECMA-262 10.4.6 and 26.3.1). It is not extensible.
    pub(crate) fn make_module_namespace(
        &mut self,
        object: ObjectId,
        module: &str,
        deferred: bool,
        exports: Vec<(String, NamespaceExport)>,
    ) {
        let index = self.module_namespaces.len();
        if deferred {
            self.deferred_namespaces += 1;
        }
        self.module_namespaces.push(ModuleNamespaceExports {
            module: module.to_owned(),
            deferred,
            exports,
        });
        if let Some(target) = self.objects.get_mut(object.0) {
            target.host = ObjectHost::ModuleNamespace(index);
        }
        let tag = JsSymbol::well_known("@@toStringTag");
        // A deferred namespace is tagged apart from an evaluated one (import-defer, 26.3.1).
        let tag_name = if deferred {
            "Deferred Module"
        } else {
            "Module"
        };
        let _ = self.define_symbol_property(
            object,
            &tag,
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::String(tag_name.to_owned().into()),
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        // Sealed last: the tag above is defined while the object can still take it.
        if let Some(target) = self.objects.get_mut(object.0) {
            target.extensible = false;
        }
    }

    /// Whether any deferred namespace object exists, so a read that could reach
    /// one through a prototype needs the walk only then.
    pub(crate) fn has_deferred_namespace(&self) -> bool {
        self.deferred_namespaces > 0
    }

    /// Whether any live object is a Proxy, so a prototype-chain member read has
    /// to stop for its `[[Get]]`. Once a proxy exists this stays true for the
    /// lifetime of the realm, which is conservative but never wrong.
    pub(crate) fn has_proxy_objects(&self) -> bool {
        self.proxy_objects > 0
    }

    /// Records that a fresh object slot holds a Proxy.
    pub(crate) fn note_proxy_created(&mut self) {
        self.proxy_objects = self.proxy_objects.saturating_add(1);
    }

    /// Whether any object in the realm can be a typed-array view.
    pub(crate) const fn has_typed_arrays(&self) -> bool {
        self.typed_array_objects > 0
    }

    /// Whether a dense-array element fast path must still inspect the
    /// prototype chain for inherited indexed properties.
    pub(crate) const fn numeric_prototype_risk(&self) -> bool {
        self.numeric_prototype_risk
    }

    /// Note that a canonical-index property is being written to `object`.
    /// An ordinary object's indexed properties cannot be inherited by an Array
    /// unless that object becomes part of an Array's prototype chain, and
    /// linking a custom prototype is recorded in [`Self::set_prototype`]; the
    /// default chains are only `Array.prototype` and `Object.prototype`.
    /// Marking every arguments or object-literal integer key as a risk used to
    /// disable the dense Array fast paths for the rest of the page.
    fn note_indexed_property_write(&mut self, object: ObjectId) {
        if object == self.array_prototype || object == self.object_prototype {
            self.numeric_prototype_risk = true;
        }
    }

    /// Read one own dense data element of an Array without materialising a
    /// key String. `None` for a hole, an accessor, a sparse index or a
    /// non-Array object; the caller then takes the ordinary member path.
    pub(crate) fn dense_array_data(&self, object: ObjectId, index: usize) -> Option<JsValue> {
        let target = self.objects.get(object.0)?;
        if !matches!(target.host, ObjectHost::Array) {
            return None;
        }
        let property = target.elements.get(index)?.as_ref()?.property();
        (!property.is_accessor()).then(|| property.value().clone())
    }

    /// Store `value` at dense Array index `index`, growing the array's
    /// `length` like `OrdinarySet` when needed. `None` means the ordinary
    /// [[Set]] path must handle the case (not an Array, an accessor, a
    /// sparse index or a non-extensible target); `Some(Err(()))` is a
    /// refused write of a non-writable element or length.
    pub(crate) fn set_dense_array_data(
        &mut self,
        object: ObjectId,
        index: u32,
        value: JsValue,
    ) -> Option<Result<(), ()>> {
        let index = index as usize;
        if index >= MAX_DENSE_ELEMENTS {
            return None;
        }
        let target = self.objects.get_mut(object.0)?;
        if !matches!(target.host, ObjectHost::Array) {
            return None;
        }
        if let Some(Some(element)) = target.elements.get_mut(index) {
            if element.property().is_accessor() {
                return None;
            }
            let Some(slot) = element.writable_data() else {
                return Some(Err(()));
            };
            *slot = value;
            return Some(Ok(()));
        }
        if !target.extensible {
            return Some(Err(()));
        }
        let current_length =
            target
                .properties
                .get("length")
                .and_then(|length| match length.value {
                    JsValue::Number(value) => Some(value),
                    _ => None,
                });
        if let Some(current) = current_length
            && f64::from(u32::try_from(index).unwrap_or(u32::MAX)) >= current
        {
            let writable = target
                .properties
                .get("length")
                .is_some_and(|length| length.writable);
            if !writable {
                return Some(Err(()));
            }
        }
        if target.elements.len() <= index {
            target.elements.resize_with(index + 1, || None);
        }
        target.elements[index] = Some(DenseElement::Value(value));
        if let Some(current) = current_length
            && f64::from(u32::try_from(index).unwrap_or(u32::MAX)) >= current
            && let Some(length) = target.properties.get_mut("length")
        {
            length.value =
                JsValue::Number(f64::from(u32::try_from(index).unwrap_or(u32::MAX)) + 1.0);
        }
        Some(Ok(()))
    }

    /// The module whose deferred namespace `object` is, when it is one.
    pub(crate) fn deferred_namespace_module(&self, object: ObjectId) -> Option<String> {
        let index = self.namespace_index(object)?;
        let namespace = self.module_namespaces.get(index)?;
        namespace.deferred.then(|| namespace.module.clone())
    }

    /// The local name of the binding behind namespace export `key` of `object`,
    /// when that binding is still uninitialized (its temporal dead zone).
    pub(crate) fn uninitialized_namespace_binding(
        &self,
        object: ObjectId,
        key: &str,
    ) -> Option<String> {
        match self.namespace_export(object, key)? {
            NamespaceExport::Binding { environment, local }
                if matches!(
                    environment.borrow().binding_value(local),
                    crate::runtime::BindingRead::Uninitialized
                ) =>
            {
                Some(local.clone())
            }
            _ => None,
        }
    }

    /// The URL of the document this realm belongs to. Classic scripts resolve
    /// their relative module specifiers against it.
    pub(crate) fn document_base_url(&self) -> String {
        match self.global("location") {
            Some(JsValue::Object(location)) => {
                match self.objects.get(location.0).map(|object| &object.host) {
                    Some(ObjectHost::Location(url)) => url.to_string(),
                    _ => "about:blank".to_owned(),
                }
            }
            _ => "about:blank".to_owned(),
        }
    }

    /// `[[GetOwnProperty]]` for a String exotic object, consulted by the
    /// prototype-chain readers so a wrapper's characters and `length` are
    /// visible without materialising them as real own properties. Returns
    /// `None` when the object carries an ordinary property of that name, which
    /// then shadows the exotic slot.
    fn string_exotic_descriptor(&self, object: ObjectId, key: &str) -> Option<PropertyDescriptor> {
        let target = self.objects.get(object.0)?;
        // The host discriminant is checked first: these readers sit on the
        // member-access hot path and almost no object is a String wrapper.
        let ObjectHost::StringPrimitive(text) = &target.host else {
            return None;
        };
        if target.properties.contains_key(key) {
            return None;
        }
        string_exotic_property(text, key)
    }

    pub(crate) fn get_property(&self, object: ObjectId, key: &str) -> Option<JsValue> {
        if let Some(export) = self.namespace_export(object, key) {
            return Some(namespace_export_value(export));
        }
        if let Some(descriptor) = self.string_exotic_descriptor(object, key) {
            return Some(descriptor.value);
        }
        let mut candidate = Some(object);
        let mut visited = 0usize;
        while let Some(id) = candidate {
            let current = self.objects.get(id.0)?;
            if let Some(property) = own_descriptor_ref(current, key) {
                return Some(stored_value(current, key, property));
            }
            candidate = current.prototype;
            visited = visited.saturating_add(1);
            if visited > self.objects.len() {
                return None;
            }
        }
        None
    }

    /// Whether `object` is a `RegExp`, and if so its record index. Reads the host
    /// in place, without cloning it.
    pub(crate) fn regexp_index_of(&self, object: ObjectId) -> Option<usize> {
        match self.objects.get(object.0)?.host {
            ObjectHost::RegExp(index) => Some(index),
            _ => None,
        }
    }

    /// Whether `object` has an own accessor `key` with no setter, so that a
    /// [[Set]] of `key` fails. No descriptor is cloned.
    pub(crate) fn own_accessor_lacks_setter(&self, object: ObjectId, key: &str) -> bool {
        self.objects
            .get(object.0)
            .and_then(|record| own_descriptor_ref(record, key))
            .and_then(PropertyRef::detailed)
            .is_some_and(|property| property.is_accessor() && property.setter.is_none())
    }

    /// The own property `key` of `object` when it is a data property: whether it
    /// is writable. `None` for an accessor or an absent property. No descriptor
    /// is cloned.
    pub(crate) fn own_writable_data(&self, object: ObjectId, key: &str) -> Option<bool> {
        let property = own_descriptor_ref(self.objects.get(object.0)?, key)?;
        (!property.is_accessor()).then(|| property.detailed().is_none_or(|slot| slot.writable))
    }

    /// The getter of the own accessor `key` of `object`, or `None` when the
    /// property is a data property, has no getter, or is absent. No descriptor
    /// is cloned.
    pub(crate) fn own_getter(&self, object: ObjectId, key: &str) -> Option<ObjectId> {
        own_descriptor_ref(self.objects.get(object.0)?, key)?
            .detailed()?
            .getter
    }

    pub(crate) fn has_own_accessor(&self, object: ObjectId, key: &str) -> bool {
        self.objects
            .get(object.0)
            .and_then(|target| own_descriptor_ref(target, key))
            .and_then(PropertyRef::detailed)
            .is_some_and(PropertyDescriptor::is_accessor)
    }

    /// Whether `object` has an own property named `key`, without cloning it.
    pub(crate) fn has_own_string_key(&self, object: ObjectId, key: &str) -> bool {
        if self.namespace_export(object, key).is_some() {
            return true;
        }
        self.objects
            .get(object.0)
            .is_some_and(|target| own_descriptor_ref(target, key).is_some())
    }

    /// Read the ordinary own enumerability flag without cloning the value or
    /// invoking any exotic internal method. Only callers that have already
    /// checked the object's ordinary host may use this narrow fast path.
    pub(crate) fn ordinary_own_enumerable(&self, object: ObjectId, key: &str) -> Option<bool> {
        let target = self.objects.get(object.0)?;
        debug_assert!(matches!(target.host, ObjectHost::Ordinary));
        target
            .properties
            .get(key)
            .map(|descriptor| descriptor.enumerable)
    }

    pub(crate) fn own_property(&self, object: ObjectId, key: &str) -> Option<PropertyDescriptor> {
        if let Some(export) = self.namespace_export(object, key) {
            return Some(namespace_export_descriptor(export));
        }
        let target = self.objects.get(object.0)?;
        if let Some(descriptor) = own_descriptor_ref(target, key) {
            return Some(stored_descriptor(target, key, descriptor));
        }
        match &target.host {
            ObjectHost::StringPrimitive(text) => string_exotic_property(text, key),
            // ECMA-262 10.4.5.1: a valid element is a writable, enumerable,
            // configurable data property whose value is read from the buffer.
            ObjectHost::TypedArray { .. } => match self.typed_key(object, key) {
                TypedKey::Element(index) => Some(PropertyDescriptor::data(
                    self.typed_element_at(object, index),
                )),
                TypedKey::Ordinary | TypedKey::Invalid => None,
            },
            _ => None,
        }
    }

    /// The own string-keyed property stored in the object's property map alone,
    /// without namespace exports, string characters or typed-array elements.
    /// `None` means no plain own property answers, so an exotic internal method
    /// may still handle the key.
    /// The value of an own plain data property without cloning the whole
    /// [`PropertyDescriptor`]. `None` covers both an absent property and an
    /// accessor, both of which need the slower member path.
    pub(crate) fn own_data_value(&self, object: ObjectId, key: &str) -> Option<JsValue> {
        let target = self.objects.get(object.0)?;
        let property = own_descriptor_ref(target, key)?;
        (!property.is_accessor()).then(|| stored_value(target, key, property))
    }

    /// ECMA-262 10.4.5 integer-indexed exotic object: classifies `key` for
    /// `object`. Only a typed array treats a canonical numeric string as an
    /// element, and a numeric string that is not a valid index names no
    /// property at all, whatever the prototype chain holds.
    pub(crate) fn typed_key(&self, object: ObjectId, key: &str) -> TypedKey {
        let Some(ObjectHost::TypedArray {
            kind,
            buffer,
            start,
            length,
        }) = self.objects.get(object.0).map(|record| &record.host)
        else {
            return TypedKey::Ordinary;
        };
        let Some(number) = canonical_numeric_key(key) else {
            return TypedKey::Ordinary;
        };
        // IsValidIntegerIndex (ECMA-262 10.4.5.14): an integer that is not -0 and
        // lies below the view's current length, which is none when the view is
        // out of bounds or detached.
        let current = buffer.view_length(kind.element_size(), *start, *length);
        let valid = number.fract() == 0.0
            && (number != 0.0 || number.is_sign_positive())
            && number >= 0.0
            && current.is_some_and(|current| {
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "typed-array lengths stay far below any precision boundary"
                )]
                let current = current as f64;
                number < current
            });
        if valid {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "the number is a non-negative integer below the view length"
            )]
            let index = number as usize;
            TypedKey::Element(index)
        } else {
            TypedKey::Invalid
        }
    }

    /// The value of element `index` of the typed array `object`. The caller has
    /// classified the index as a valid element with [`Self::typed_key`].
    pub(crate) fn typed_element_at(&self, object: ObjectId, index: usize) -> JsValue {
        match self.objects.get(object.0).map(|record| &record.host) {
            Some(ObjectHost::TypedArray {
                kind,
                buffer,
                start,
                ..
            }) => buffer
                .element_value(*kind, start + index)
                .unwrap_or(JsValue::Undefined),
            _ => JsValue::Undefined,
        }
    }

    /// Classify an inherited integer-indexed property without looking past
    /// an ordinary own descriptor or an integer-indexed exotic object.
    pub(crate) fn inherited_typed_key(&self, object: ObjectId, key: &str) -> TypedKey {
        let mut holder = self.get_prototype(object);
        for _ in 0..self.objects.len() {
            let Some(current) = holder else { break };
            let classification = self.typed_key(current, key);
            if classification != TypedKey::Ordinary {
                return classification;
            }
            if self.own_property(current, key).is_some() {
                break;
            }
            holder = self.get_prototype(current);
        }
        TypedKey::Ordinary
    }

    /// The element `index` of the typed array `object` takes `value`, which is
    /// already converted to the view's content type. The caller has classified
    /// the index as a valid element with [`Self::typed_key`].
    pub(crate) fn typed_element_store(&self, object: ObjectId, index: usize, value: &JsValue) {
        if let Some(ObjectHost::TypedArray {
            kind,
            buffer,
            start,
            ..
        }) = self.objects.get(object.0).map(|record| &record.host)
        {
            buffer.set_converted_element(*kind, start + index, value);
        }
    }

    pub(crate) fn own_symbol_property(
        &self,
        object: ObjectId,
        symbol: &JsSymbol,
    ) -> Option<PropertyDescriptor> {
        self.objects
            .get(object.0)?
            .symbols
            .get(symbol.id())
            .map(|(_, descriptor)| descriptor.clone())
    }

    /// Prototype-chain descriptor lookup for a symbol-keyed property.
    pub(crate) fn get_symbol_descriptor(
        &self,
        object: ObjectId,
        symbol: &JsSymbol,
    ) -> Option<PropertyDescriptor> {
        let mut candidate = Some(object);
        let mut visited = 0usize;
        while let Some(id) = candidate {
            let current = self.objects.get(id.0)?;
            if let Some((_, descriptor)) = current.symbols.get(symbol.id()) {
                return Some(descriptor.clone());
            }
            candidate = current.prototype;
            visited = visited.saturating_add(1);
            if visited > self.objects.len() {
                return None;
            }
        }
        None
    }

    /// Create or overwrite an own symbol-keyed property, honouring
    /// non-configurable descriptors and object extensibility. A
    /// non-configurable property accepts only the redefinitions that
    /// `ValidateAndApplyPropertyDescriptor` allows, exactly like the
    /// string-keyed `define_property`.
    pub(crate) fn define_symbol_property(
        &mut self,
        object: ObjectId,
        symbol: &JsSymbol,
        descriptor: PropertyDescriptor,
    ) -> bool {
        let Some(target) = self.objects.get_mut(object.0) else {
            return false;
        };
        if let Some((_, current)) = target.symbols.get(symbol.id()) {
            if !current.configurable && !non_configurable_redefinition_allowed(current, &descriptor)
            {
                return false;
            }
        } else if !target.extensible {
            return false;
        }
        target
            .symbols
            .insert(symbol.id(), (symbol.clone(), descriptor));
        true
    }

    pub(crate) fn delete_symbol_property(&mut self, object: ObjectId, symbol: &JsSymbol) -> bool {
        let Some(target) = self.objects.get_mut(object.0) else {
            return false;
        };
        match target.symbols.get(symbol.id()) {
            Some((_, descriptor)) if !descriptor.configurable => false,
            Some(_) => {
                target.symbols.remove(symbol.id());
                true
            }
            // Not an own property: the delete succeeds (ECMA-262 10.1.10.1 step 3).
            None => true,
        }
    }

    /// Whether `object` is a module namespace object.
    pub(crate) fn is_module_namespace(&self, object: ObjectId) -> bool {
        self.namespace_index(object).is_some()
    }

    /// Own symbol-keyed property symbols, id order, for
    /// `Object.getOwnPropertySymbols`.
    pub(crate) fn own_symbols(&self, object: ObjectId) -> Option<Vec<JsSymbol>> {
        Some(
            self.objects
                .get(object.0)?
                .symbols
                .values()
                .map(|(symbol, _)| symbol.clone())
                .collect(),
        )
    }

    /// Prototype-chain descriptor lookup (`[[GetOwnProperty]]` along the
    /// chain): the raw descriptor, accessor slots included. Pure reads that
    /// must not run user code stay on `get_property`; accessor invocation
    /// belongs to the runtime's [[Get]]/[[Set]] layer.
    pub(crate) fn get_descriptor(&self, object: ObjectId, key: &str) -> Option<PropertyDescriptor> {
        if let Some(export) = self.namespace_export(object, key) {
            return Some(namespace_export_descriptor(export));
        }
        if let Some(descriptor) = self.string_exotic_descriptor(object, key) {
            return Some(descriptor);
        }
        let mut candidate = Some(object);
        let mut visited = 0usize;
        while let Some(id) = candidate {
            let current = self.objects.get(id.0)?;
            if let Some(descriptor) = own_descriptor_ref(current, key) {
                return Some(stored_descriptor(current, key, descriptor));
            }
            candidate = current.prototype;
            visited = visited.saturating_add(1);
            if visited > self.objects.len() {
                return None;
            }
        }
        None
    }

    pub(crate) fn enumerable_own_properties(
        &self,
        object: ObjectId,
    ) -> Option<Vec<(String, JsValue)>> {
        // Reading through `own_property` keeps the String exotic object's
        // virtual indexed characters enumerable alongside real own properties.
        self.objects.get(object.0)?;
        let keys = self.own_property_names(object)?;
        let mut properties = Vec::new();
        for key in keys {
            let Some(descriptor) = self.own_property(object, &key) else {
                continue;
            };
            if descriptor.enumerable {
                properties.push((key, descriptor.value.clone()));
            }
        }
        Some(properties)
    }

    pub(crate) fn own_property_names(&self, object: ObjectId) -> Option<Vec<String>> {
        if let Some(index) = self.namespace_index(object) {
            // ECMA-262 10.4.6.11: a namespace's string keys are its exports, sorted.
            return Some(
                self.module_namespaces[index]
                    .exports
                    .iter()
                    .map(|(name, _)| name.clone())
                    .collect(),
            );
        }
        let target = self.objects.get(object.0)?;
        // Integer indices ascend first; the remaining string keys follow
        // first-insertion order, then any bootstrap keys the order list
        // does not track.
        let mut indices = target
            .elements
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.is_some())
            .map(|(index, _)| index.to_string())
            .collect::<Vec<_>>();
        indices.extend(
            target
                .properties
                .keys()
                .filter(|key| is_canonical_index(key.as_str()))
                .map(|key| key.as_str().to_owned()),
        );
        if let ObjectHost::StringPrimitive(text) = &target.host {
            // ECMA-262 §10.4.3: a String exotic object lists its characters as
            // ascending integer indices ahead of the ordinary string keys.
            indices.extend(
                (0..text.len())
                    .map(|index| index.to_string())
                    .filter(|key| !target.properties.contains_key(key)),
            );
        }
        if let ObjectHost::TypedArray {
            kind,
            buffer,
            start,
            length,
        } = &target.host
        {
            // ECMA-262 10.4.5.7 [[OwnPropertyKeys]]: the valid element indices
            // come first; an out-of-bounds or detached view has none.
            let count = buffer
                .view_length(kind.element_size(), *start, *length)
                .unwrap_or(0);
            indices.extend((0..count).map(|index| index.to_string()));
        }
        indices.sort_by_cached_key(|key| canonical_index(key).unwrap_or(0));
        indices.dedup();
        let mut names = indices;
        if matches!(target.host, ObjectHost::StringPrimitive(_)) {
            // The virtual length key exists from construction, before any
            // later named properties (ECMA-262 10.4.3.3).
            names.push("length".to_owned());
        }
        target.properties.append_named_keys(&mut names);
        Some(names)
    }

    /// Drop the `prototype` a user function is created with when it is a method
    /// rather than a constructor (ECMA-262 15.4.4): methods, getters and setters
    /// have none, and the slot is non-configurable, so it is removed directly.
    pub(crate) fn remove_method_prototype(&mut self, object: ObjectId) {
        if let Some(target) = self.objects.get_mut(object.0) {
            target.deferred_function_prototype = false;
            target.properties.remove("prototype");
        }
    }

    pub(crate) fn delete_property(&mut self, object: ObjectId, key: &str) -> bool {
        // ECMA-262 10.4.6.7: an export of a namespace cannot be deleted.
        if self.namespace_export(object, key).is_some() {
            return false;
        }
        // ECMA-262 10.4.5.6 [[Delete]]: a valid element cannot be deleted, and an
        // invalid canonical numeric key names nothing to delete.
        match self.typed_key(object, key) {
            TypedKey::Element(_) => return false,
            TypedKey::Invalid => return true,
            TypedKey::Ordinary => {}
        }
        // Virtual String own characters and length are non-configurable
        // (ECMA-262 10.4.3); ordinary [[Delete]] must see these descriptors too.
        if self.string_exotic_descriptor(object, key).is_some() {
            return false;
        }
        let Some(target) = self.objects.get_mut(object.0) else {
            return false;
        };
        if let Some(index) = dense_array_index(target, key) {
            match target.elements.get_mut(index) {
                Some(Some(DenseElement::Detailed(descriptor))) if !descriptor.configurable => {
                    return false;
                }
                Some(slot @ Some(_)) => {
                    *slot = None;
                    if let ObjectHost::Arguments(Some(map)) = &mut target.host {
                        map.unmap(key);
                    }
                    return true;
                }
                // A hole falls through to any ordinary property map entry.
                Some(None) | None => {}
            }
        }
        if target
            .properties
            .get(key)
            .is_some_and(|descriptor| !descriptor.configurable)
        {
            return false;
        }
        target.properties.remove(key);
        if let ObjectHost::Arguments(Some(map)) = &mut target.host {
            map.unmap(key);
        }
        true
    }

    /// Define an own writable data property that is neither enumerable nor
    /// configurable, as a `RegExp` instance's `lastIndex` is (ECMA-262 22.2.7.1).
    pub(crate) fn define_hidden_data(&mut self, object: ObjectId, key: &str, value: JsValue) {
        if let Some(target) = self.objects.get_mut(object.0) {
            target.properties.insert(
                key.to_owned(),
                PropertyDescriptor {
                    empty_accessor: false,
                    value,
                    writable: true,
                    getter: None,
                    setter: None,
                    enumerable: false,
                    configurable: false,
                },
            );
        }
    }

    /// The intrinsic %RegExp.prototype%.
    pub(crate) fn regexp_prototype(&self) -> ObjectId {
        self.regexp_prototype
    }

    pub(crate) fn regexp_constructor(&self) -> ObjectId {
        self.regexp_constructor
    }

    #[allow(
        clippy::needless_pass_by_value,
        reason = "callers build the owned key for a new property; existing properties take the borrowed fast path"
    )]
    pub(crate) fn set_property(&mut self, object: ObjectId, key: String, value: JsValue) -> bool {
        self.set_property_str(object, &key, value)
    }

    /// [`Self::set_property`] with a borrowed key: an existing property takes
    /// the value without allocating a fresh `String` for its name, which is the
    /// common assignment (`x = v`, `obj.field = v`) and loop-counter case.
    pub(crate) fn set_property_str(&mut self, object: ObjectId, key: &str, value: JsValue) -> bool {
        if is_canonical_index(key) {
            self.note_indexed_property_write(object);
        }
        // ECMA-262 10.4.6.8: a namespace's [[Set]] never succeeds, since it is not extensible.
        if self.namespace_index(object).is_some() {
            return false;
        }
        // The runtime converts a typed-array write before it reaches here, so
        // an element takes only a value already of the view's content type.
        match self.typed_key(object, key) {
            TypedKey::Element(index) => {
                self.typed_element_store(object, index, &value);
                return true;
            }
            TypedKey::Invalid => return true,
            TypedKey::Ordinary => {}
        }
        let Some(target) = self.objects.get_mut(object.0) else {
            return false;
        };
        if let Some(index) = dense_array_index(target, key) {
            if let Some(Some(element)) = target.elements.get_mut(index) {
                let Some(slot) = element.writable_data() else {
                    return false;
                };
                if let ObjectHost::Arguments(Some(map)) = &target.host {
                    map.store(key, &value);
                }
                *slot = value;
                return true;
            }
            if !target.properties.contains_key(key) {
                if !target.extensible {
                    return false;
                }
                if target.elements.len() <= index {
                    target.elements.resize_with(index + 1, || None);
                }
                target.elements[index] = Some(DenseElement::Value(value));
                return true;
            }
        }
        if let Some(property) = target.properties.get_mut(key) {
            if !property.writable {
                return false;
            }
            // The arguments object's `[[Set]]`: a mapped index writes its parameter too.
            if let ObjectHost::Arguments(Some(map)) = &target.host {
                map.store(key, &value);
            }
            property.value = value;
            if target.deferred_function_prototype && key == "prototype" {
                target.deferred_function_prototype = false;
            }
        } else {
            // ECMA-262 §10.4.3.2: a String exotic object's characters and
            // `length` are non-writable own slots, so writing them fails
            // instead of creating a shadowing data property.
            if let ObjectHost::StringPrimitive(text) = &target.host
                && string_exotic_property(text, key).is_some()
            {
                return false;
            }
            if !target.extensible {
                return false;
            }
            target
                .properties
                .define(PropertyNameKey::from(key), PropertyDescriptor::data(value));
        }
        true
    }

    /// The wrapper object of `node`, created on first use with the prototype of
    /// its DOM `interface` (`"HTMLDivElement"`, `"Text"`, …).
    pub(crate) fn node_wrapper(&mut self, node: NodeId, interface: &str) -> ObjectId {
        if let Some(wrapper) = self.node_wrappers.get(&node) {
            return *wrapper;
        }
        let prototype = self
            .dom_prototypes
            .get(interface)
            .copied()
            .unwrap_or(self.element_prototype);
        let wrapper = self.allocate(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::Node(node),
            ..JsObject::default()
        });
        self.node_wrappers.insert(node, wrapper);
        wrapper
    }

    /// The wrapper of the document `node`, when it is not this realm's own
    /// document. A document made by script is an object of its own, with the
    /// prototype of the `interface` it was made as (`Document`, `HTMLDocument`
    /// or `XMLDocument`).
    pub(crate) fn document_wrapper(&mut self, node: NodeId, interface: &str) -> ObjectId {
        if let Some(wrapper) = self.node_wrappers.get(&node) {
            return *wrapper;
        }
        let prototype = self
            .dom_prototypes
            .get(interface)
            .copied()
            .unwrap_or(self.element_prototype);
        let mut properties = PropertyMap::default();
        if let Some(location) = self.own_property(self.document, "location") {
            properties.insert("location", location);
        }
        let wrapper = self.allocate(JsObject {
            properties,
            prototype: Some(prototype),
            host: ObjectHost::Document(node),
            ..JsObject::default()
        });
        self.node_wrappers.insert(node, wrapper);
        wrapper
    }

    /// The `DOMImplementation` object of the document `node` (DOM §4.5).
    pub(crate) fn implementation_wrapper(&mut self, node: NodeId) -> ObjectId {
        if let Some(wrapper) = self.implementation_wrappers.get(&node) {
            return *wrapper;
        }
        let prototype = self
            .dom_prototypes
            .get("DOMImplementation")
            .copied()
            .unwrap_or(self.element_prototype);
        let wrapper = self.allocate(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::DomImplementation(node),
            ..JsObject::default()
        });
        self.implementation_wrappers.insert(node, wrapper);
        wrapper
    }

    /// The `Range` or `StaticRange` object for `range`, with the prototype of
    /// `interface`. A range keeps one wrapper for its whole life, because
    /// `Selection.getRangeAt(0)` returns its selection's range by reference
    /// (Selection API), so two calls must hand back the same object.
    pub(crate) fn range_wrapper(&mut self, range: RangeId, interface: &str) -> ObjectId {
        if let Some(wrapper) = self.range_wrappers.get(&range) {
            return *wrapper;
        }
        let prototype = self.dom_prototype(interface);
        let wrapper = self.allocate(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::Range(range),
            ..JsObject::default()
        });
        self.range_wrappers.insert(range, wrapper);
        wrapper
    }

    /// The `Selection` object of `document` (Selection API): a document has one
    /// selection, so every read returns the same object.
    pub(crate) fn selection_wrapper(&mut self, document: NodeId) -> ObjectId {
        if let Some(wrapper) = self.selection_wrappers.get(&document) {
            return *wrapper;
        }
        let prototype = self.dom_prototype("Selection");
        let wrapper = self.allocate(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::Selection(document),
            ..JsObject::default()
        });
        self.selection_wrappers.insert(document, wrapper);
        wrapper
    }

    pub(crate) fn class_list_wrapper(&mut self, node: NodeId) -> ObjectId {
        if let Some(wrapper) = self.class_list_wrappers.get(&node) {
            return *wrapper;
        }
        let prototype = self.dom_prototype("DOMTokenList");
        let wrapper = self.allocate(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::ClassList(node),
            ..JsObject::default()
        });
        self.class_list_wrappers.insert(node, wrapper);
        wrapper
    }

    /// The prototype of the DOM interface `interface`, which the install step
    /// registered for every interface this realm exposes.
    pub(crate) fn dom_prototype(&self, interface: &str) -> ObjectId {
        self.dom_prototypes
            .get(interface)
            .copied()
            .unwrap_or(self.object_prototype)
    }

    /// The `childNodes` (`elements_only == false`) or `children` collection of
    /// `node`. Each is one object per node, and it is live over the tree
    /// (DOM §4.4, §4.2.6).
    pub(crate) fn child_collection_wrapper(
        &mut self,
        node: NodeId,
        elements_only: bool,
    ) -> ObjectId {
        let cache = if elements_only {
            &self.child_collection_wrappers
        } else {
            &self.child_node_list_wrappers
        };
        if let Some(wrapper) = cache.get(&node) {
            return *wrapper;
        }
        let (interface, filter) = if elements_only {
            ("HTMLCollection", CollectionFilter::ChildElements)
        } else {
            ("NodeList", CollectionFilter::ChildNodes)
        };
        let wrapper = self.live_collection_wrapper(node, filter, interface);
        if elements_only {
            self.child_collection_wrappers.insert(node, wrapper);
        } else {
            self.child_node_list_wrappers.insert(node, wrapper);
        }
        wrapper
    }

    /// The `elements` collection of a form or fieldset `owner`, one object per
    /// owner (HTML §4.10.3, §4.10.4). `interface` is `"HTMLFormControlsCollection"`
    /// for a form and `"HTMLCollection"` for a fieldset.
    pub(crate) fn form_controls_wrapper(&mut self, owner: NodeId, interface: &str) -> ObjectId {
        if let Some(wrapper) = self.form_controls_wrappers.get(&owner) {
            return *wrapper;
        }
        let wrapper =
            self.live_collection_wrapper(owner, CollectionFilter::FormControls, interface);
        self.form_controls_wrappers.insert(owner, wrapper);
        wrapper
    }

    /// The `forms` collection of `document`, one object per document (HTML §3.1.5).
    pub(crate) fn document_forms_wrapper(&mut self, document: NodeId) -> ObjectId {
        if let Some(wrapper) = self.document_forms_wrappers.get(&document) {
            return *wrapper;
        }
        let wrapper =
            self.live_collection_wrapper(document, CollectionFilter::Forms, "HTMLCollection");
        self.document_forms_wrappers.insert(document, wrapper);
        wrapper
    }

    /// The same live `HTMLAllCollection` for repeated document.all reads.
    pub(crate) fn document_all_wrapper(&mut self, document: NodeId) -> ObjectId {
        if let Some(wrapper) = self.document_all_wrappers.get(&document) {
            return *wrapper;
        }
        let wrapper = self.live_collection_wrapper(
            document,
            CollectionFilter::AllElements,
            "HTMLAllCollection",
        );
        self.document_all_wrappers.insert(document, wrapper);
        wrapper
    }

    /// A new live collection over `root`'s tree, with the prototype of
    /// `interface` (`"NodeList"` or `"HTMLCollection"`).
    pub(crate) fn live_collection_wrapper(
        &mut self,
        root: NodeId,
        filter: CollectionFilter,
        interface: &str,
    ) -> ObjectId {
        let prototype = self.dom_prototype(interface);
        self.allocate(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::LiveCollection {
                root,
                filter,
                memo: None,
            },
            ..JsObject::default()
        })
    }

    /// A static `NodeList` holding `members`, such as a `querySelectorAll`
    /// result (DOM §4.2.6.1).
    pub(crate) fn static_node_list_wrapper(&mut self, members: Vec<NodeId>) -> ObjectId {
        let prototype = self.dom_prototype("NodeList");
        self.allocate(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::StaticNodeList(members),
            ..JsObject::default()
        })
    }

    pub(crate) fn style_declaration_wrapper(&mut self, node: NodeId) -> ObjectId {
        if let Some(wrapper) = self.style_declaration_wrappers.get(&node) {
            return *wrapper;
        }
        let prototype = self.dom_prototype("CSSStyleDeclaration");
        let wrapper = self.allocate(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::CssStyleDeclaration(node),
            ..JsObject::default()
        });
        self.style_declaration_wrappers.insert(node, wrapper);
        wrapper
    }

    /// The read-only computed declaration of `node` (or one of its generated
    /// pseudo-elements). Repeated calls return the same object, which reads
    /// the runtime's current computed-style snapshot on every access.
    pub(crate) fn computed_style_declaration_wrapper(
        &mut self,
        node: NodeId,
        pseudo: ComputedPseudo,
    ) -> ObjectId {
        if let Some(wrapper) = self
            .computed_style_declaration_wrappers
            .get(&(node, pseudo))
        {
            return *wrapper;
        }
        let wrapper = self.allocate(JsObject {
            prototype: Some(self.dom_prototype("CSSStyleDeclaration")),
            host: ObjectHost::ComputedStyleDeclaration { node, pseudo },
            ..JsObject::default()
        });
        self.computed_style_declaration_wrappers
            .insert((node, pseudo), wrapper);
        wrapper
    }

    /// The `CSSStyleSheet` of the `<style>` or `<link>` element `node`, one
    /// object for the element's whole life (CSSOM §6.4: `style.sheet` and
    /// `document.styleSheets[i]` return the same object).
    pub(crate) fn style_sheet_wrapper(&mut self, node: NodeId) -> ObjectId {
        if let Some(wrapper) = self.style_sheet_wrappers.get(&node) {
            return *wrapper;
        }
        let prototype = self.dom_prototype("CSSStyleSheet");
        let wrapper = self.allocate(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::CssStyleSheet(node),
            ..JsObject::default()
        });
        self.style_sheet_wrappers.insert(node, wrapper);
        wrapper
    }

    /// `document.styleSheets`: a live `StyleSheetList` over `document`.
    pub(crate) fn document_style_sheets_wrapper(&mut self, document: NodeId) -> ObjectId {
        if let Some(wrapper) = self.document_style_sheet_wrappers.get(&document) {
            return *wrapper;
        }
        let wrapper =
            self.live_collection_wrapper(document, CollectionFilter::StyleSheets, "StyleSheetList");
        self.document_style_sheet_wrappers.insert(document, wrapper);
        wrapper
    }

    /// The `CSSRuleList` of the style element `node`. Its rules are read from
    /// the element's current text, so an edit made through the DOM and an edit
    /// made through `insertRule` observe each other.
    pub(crate) fn css_rule_list_wrapper(&mut self, node: NodeId) -> ObjectId {
        if let Some(wrapper) = self.css_rule_list_wrappers.get(&node) {
            return *wrapper;
        }
        let prototype = self.dom_prototype("CSSRuleList");
        let wrapper = self.allocate(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::CssRuleList(node),
            ..JsObject::default()
        });
        self.css_rule_list_wrappers.insert(node, wrapper);
        wrapper
    }

    /// The `index`th rule of `owner`, exposed through the CSSOM interface the
    /// rule's own type defines (`CSSStyleRule` for a qualified rule,
    /// `CSSMediaRule` for `@media`, ...), so `rule instanceof CSSStyleRule`
    /// answers correctly.
    pub(crate) fn css_rule_wrapper(
        &mut self,
        owner: NodeId,
        index: usize,
        interface: &str,
    ) -> ObjectId {
        if let Some(wrapper) = self.css_rule_wrappers.get(&(owner, index)) {
            return *wrapper;
        }
        let prototype = self.dom_prototype(interface);
        let wrapper = self.allocate(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::CssRule { owner, index },
            ..JsObject::default()
        });
        self.css_rule_wrappers.insert((owner, index), wrapper);
        wrapper
    }

    /// Create the cached `element.dataset` `DOMStringMap` wrapper.
    pub(crate) fn dataset_wrapper(&mut self, node: NodeId) -> ObjectId {
        if let Some(wrapper) = self.dataset_wrappers.get(&node) {
            return *wrapper;
        }
        let wrapper = self.allocate(JsObject {
            prototype: Some(self.dom_prototype("DOMStringMap")),
            host: ObjectHost::DataSet(node),
            ..JsObject::default()
        });
        self.dataset_wrappers.insert(node, wrapper);
        wrapper
    }

    /// Create a fresh transient wrapper exposing string prototype members.
    pub(crate) fn string_wrapper(&mut self, value: JsString) -> ObjectId {
        self.string_wrapper_with_prototype(value, self.string_prototype)
    }

    pub(crate) fn string_wrapper_with_prototype(
        &mut self,
        value: JsString,
        prototype: ObjectId,
    ) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::StringPrimitive(value),
            ..JsObject::default()
        })
    }

    /// Create a transient number wrapper exposing Number.prototype members.
    pub(crate) fn number_primitive_wrapper(
        &mut self,
        value: f64,
        prototype: Option<ObjectId>,
    ) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(prototype.unwrap_or(self.number_primitive_prototype)),
            host: ObjectHost::NumberPrimitive(value),
            ..JsObject::default()
        })
    }

    /// Create a transient boolean wrapper exposing Boolean.prototype members.
    pub(crate) fn boolean_primitive_wrapper(&mut self, value: bool) -> ObjectId {
        self.boolean_wrapper_with_prototype(value, self.boolean_primitive_prototype)
    }

    pub(crate) fn boolean_wrapper_with_prototype(
        &mut self,
        value: bool,
        prototype: ObjectId,
    ) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::BooleanPrimitive(value),
            ..JsObject::default()
        })
    }

    /// Create a fresh `Date` instance carrying epoch milliseconds.
    /// A new Date instance; `prototype` is the one `new.target` supplies, and
    /// the realm's `%Date.prototype%` when that is absent.
    pub(crate) fn date_wrapper(&mut self, ms: f64, prototype: Option<ObjectId>) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(prototype.unwrap_or(self.date_prototype)),
            host: ObjectHost::DateInstance(ms),
            ..JsObject::default()
        })
    }

    /// Mutate a `DateInstance` host in place.
    pub(crate) fn set_host_data_date(&mut self, object: ObjectId, ms: f64) {
        if let Some(JsObject {
            host: ObjectHost::DateInstance(existing),
            ..
        }) = self.objects.get_mut(object.0)
        {
            *existing = ms;
        }
    }

    /// Create the `element.attributes` map wrapper.
    pub(crate) fn named_node_map_wrapper(&mut self, node: NodeId) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.dom_prototype("NamedNodeMap")),
            host: ObjectHost::NamedNodeMap(node),
            ..JsObject::default()
        })
    }

    /// Create an attached `Attr` wrapper using the namespace/local-name key.
    /// A qualified name alone cannot distinguish same-named attributes from
    /// different namespaces. Retaining keys avoids cloning large values.
    pub(crate) fn attr_wrapper(&mut self, owner: NodeId, attr: &render_dom::Attribute) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.dom_prototype("Attr")),
            host: ObjectHost::Attr {
                owner,
                namespace: attr.namespace.clone(),
                local_name: attr.local_name.clone(),
                prefix: attr.prefix.clone(),
            },
            ..JsObject::default()
        })
    }

    /// Create a fresh `RegExp` instance backed by compiled record `index`.
    pub(crate) fn regexp_wrapper(&mut self, index: usize) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.regexp_prototype),
            host: ObjectHost::RegExp(index),
            ..JsObject::default()
        })
    }

    pub(crate) fn bound_function(
        &mut self,
        function: NativeFunction,
        receiver: ObjectId,
    ) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.function_prototype),
            host: ObjectHost::BoundFunction { function, receiver },
            ..JsObject::default()
        })
    }

    pub(crate) fn bound_callable(
        &mut self,
        target: ObjectId,
        receiver: JsValue,
        arguments: Vec<JsValue>,
    ) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.function_prototype),
            host: ObjectHost::BoundCallable {
                target,
                receiver,
                arguments,
            },
            ..JsObject::default()
        })
    }

    pub(crate) fn arrow_function(
        &mut self,
        function: usize,
        name: &str,
        length: usize,
        kind: FunctionKind,
    ) -> ObjectId {
        #[allow(
            clippy::cast_precision_loss,
            reason = "parameter counts fit exactly in a Number"
        )]
        let length = length as f64;
        self.allocate(JsObject {
            prototype: Some(self.dynamic_function_intrinsic_prototype(kind)),
            host: ObjectHost::ArrowFunction(function),
            properties: Self::function_metadata(name, length),
            ..JsObject::default()
        })
    }

    /// An ordinary function has a writable, non-configurable own prototype
    /// from creation. Callbacks commonly never observe the value, so reserve
    /// its descriptor in key order but allocate the object on the first read.
    pub(crate) fn ordinary_function(
        &mut self,
        function: usize,
        name: &str,
        length: usize,
    ) -> ObjectId {
        #[allow(
            clippy::cast_precision_loss,
            reason = "parameter counts fit in a Number"
        )]
        let [length, name] = Self::callable_slots(name, length as f64);
        let prototype = PropertyDescriptor {
            configurable: false,
            ..PropertyDescriptor::builtin(JsValue::Undefined)
        };
        self.allocate(JsObject {
            prototype: Some(self.function_prototype),
            host: ObjectHost::UserFunction(function),
            properties: PropertyMap::fixed(PropertyLayout::Function, [length, name, prototype]),
            deferred_function_prototype: true,
            ..JsObject::default()
        })
    }

    pub(crate) fn has_deferred_function_prototype(&self, id: ObjectId) -> bool {
        self.object(id)
            .is_some_and(|object| object.deferred_function_prototype)
    }

    /// Materialize in the function's realm, even if a different realm is
    /// reading the property. The caller reserved one object and rooted `id`.
    pub(crate) fn materialize_function_prototype(&mut self, id: ObjectId) {
        debug_assert!(self.has_deferred_function_prototype(id));
        let realm = self.object_realm(id);
        let prototype = self.objects.allocate(JsObject {
            realm,
            prototype: Some(self.realms[realm.0].object_prototype),
            properties: PropertyMap::fixed(
                PropertyLayout::Prototype,
                [PropertyDescriptor::builtin(JsValue::Object(id))],
            ),
            ..JsObject::default()
        });
        let object = &mut self.objects[id.0];
        object
            .properties
            .get_mut("prototype")
            .expect("reserved prototype")
            .value = JsValue::Object(prototype);
        object.deferred_function_prototype = false;
    }

    /// A user function object of the given kind. An async function has no
    /// `prototype` property. A generator's `prototype` inherits from
    /// `%GeneratorPrototype%` (or `%AsyncGeneratorPrototype%`) and has no
    /// `constructor` (ECMA-262 27.3.4.2, 27.6.1.1, 27.7.4), while an ordinary
    /// function's `prototype` has the `constructor` back-link. An async generator
    /// function inherits from `%AsyncGeneratorFunction.prototype%`.
    pub(crate) fn user_function(
        &mut self,
        function: usize,
        name: &str,
        length: usize,
        kind: FunctionKind,
        method: bool,
    ) -> ObjectId {
        let prototype = match kind {
            FunctionKind::Async => None,
            // A method is not a constructor, so it has no `prototype` (ECMA-262
            // 15.4.4). A generator method still has one, for its generator objects.
            FunctionKind::Normal if method => None,
            FunctionKind::Normal => Some(self.create_ordinary_object()),
            FunctionKind::Generator => Some(self.allocate(JsObject {
                prototype: Some(self.generator_prototype),
                ..JsObject::default()
            })),
            FunctionKind::AsyncGenerator => Some(self.allocate(JsObject {
                prototype: Some(self.async_generator_prototype),
                ..JsObject::default()
            })),
        };
        let function_prototype = self.dynamic_function_intrinsic_prototype(kind);
        #[allow(
            clippy::cast_precision_loss,
            reason = "parameter counts fit exactly in a Number"
        )]
        let slots = Self::callable_slots(name, length as f64);
        let properties = if let Some(prototype) = prototype {
            let [length, name] = slots;
            let prototype = PropertyDescriptor {
                value: JsValue::Object(prototype),
                configurable: false,
                ..PropertyDescriptor::builtin(JsValue::Undefined)
            };
            PropertyMap::fixed(PropertyLayout::Function, [length, name, prototype])
        } else {
            PropertyMap::fixed(PropertyLayout::Method, slots)
        };
        let callable = self.allocate(JsObject {
            prototype: Some(function_prototype),
            host: ObjectHost::UserFunction(function),
            properties,
            ..JsObject::default()
        });
        if let Some(prototype) = prototype
            && kind == FunctionKind::Normal
        {
            self.objects[prototype.0].properties = PropertyMap::fixed(
                PropertyLayout::Prototype,
                [PropertyDescriptor::builtin(JsValue::Object(callable))],
            );
        }
        callable
    }

    /// Install the spec `name` and `length` own data properties shared by
    /// every callable flavor: non-writable, non-enumerable, configurable.
    pub(crate) fn install_function_metadata(
        &mut self,
        object: ObjectId,
        name: &str,
        length: usize,
    ) {
        #[allow(
            clippy::cast_precision_loss,
            reason = "parameter counts stay far below any precision boundary"
        )]
        let length = length as f64;
        let [length, name] = Self::callable_slots(name, length);
        let target = &mut self.objects[object.0].properties;
        // CreateBuiltinFunction sets the length before the name. Preserve
        // that insertion order for ordinary own-key enumeration.
        target.insert("length", length);
        target.insert("name", name);
    }

    /// A standalone native function object (used to build callables that
    /// capture per-call state through `bound_callable`).
    #[must_use]
    pub(crate) fn object_prototype_id(&self) -> ObjectId {
        self.object_prototype
    }

    pub(crate) fn native_object(&mut self, function: NativeFunction) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.function_prototype),
            host: ObjectHost::NativeFunction(function),
            ..JsObject::default()
        })
    }

    pub(crate) fn promise(&mut self, promise: usize) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.promise_prototype),
            host: ObjectHost::Promise(promise),
            ..JsObject::default()
        })
    }

    /// A new generator object whose behaviour lives in coroutine `coroutine`.
    pub(crate) fn generator_object(
        &mut self,
        coroutine: usize,
        prototype: Option<ObjectId>,
    ) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(prototype.unwrap_or(self.generator_prototype)),
            host: ObjectHost::Generator(coroutine),
            ..JsObject::default()
        })
    }

    /// A new async generator object whose behaviour lives in coroutine `coroutine`.
    pub(crate) fn async_generator_object(
        &mut self,
        coroutine: usize,
        prototype: Option<ObjectId>,
    ) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(prototype.unwrap_or(self.async_generator_prototype)),
            host: ObjectHost::AsyncGenerator(coroutine),
            ..JsObject::default()
        })
    }

    /// `CreateAsyncFromSyncIterator`'s wrapper object (ECMA-262 27.1.4.1).
    pub(crate) fn async_from_sync_iterator(
        &mut self,
        iterator: ObjectId,
        next: ObjectId,
    ) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.async_from_sync_iterator_prototype),
            host: ObjectHost::AsyncFromSyncIterator { iterator, next },
            ..JsObject::default()
        })
    }

    pub(crate) fn async_from_sync_value(&mut self, done: bool) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.function_prototype),
            host: ObjectHost::AsyncFromSyncValue { done },
            ..JsObject::default()
        })
    }

    pub(crate) fn async_from_sync_close(&mut self, iterator: ObjectId) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.function_prototype),
            host: ObjectHost::AsyncFromSyncClose { iterator },
            ..JsObject::default()
        })
    }

    /// A new object of `prototype` whose internal slots are `host`.
    pub(crate) fn allocate_host(
        &mut self,
        prototype: Option<ObjectId>,
        host: ObjectHost,
    ) -> ObjectId {
        self.allocate(JsObject {
            prototype,
            host,
            ..JsObject::default()
        })
    }

    /// `%Temporal.<kind>.prototype%`, the prototype of that class's instances.
    pub(crate) fn temporal_prototype(&self, kind: TemporalKind) -> ObjectId {
        self.temporal_prototypes
            .get(&kind)
            .copied()
            .unwrap_or(self.object_prototype)
    }

    /// A `DisposableStack` or `AsyncDisposableStack` instance with `state`.
    pub(crate) fn disposable_stack(
        &mut self,
        prototype: ObjectId,
        state: DisposeStackState,
    ) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::DisposableStack(Box::new(state)),
            ..JsObject::default()
        })
    }

    /// The `onFulfilled` (`rejected == false`) or `onRejected` callback of an
    /// `await` inside `disposeAsync` on `stack`.
    pub(crate) fn dispose_resume_function(&mut self, stack: ObjectId, rejected: bool) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.function_prototype),
            host: ObjectHost::DisposeAwaitResume { stack, rejected },
            ..JsObject::default()
        })
    }

    /// `%DisposableStack.prototype%` or `%AsyncDisposableStack.prototype%`.
    pub(crate) fn intrinsic_disposable_stack_prototype(&self, kind: DisposeStackKind) -> ObjectId {
        match kind {
            DisposeStackKind::Sync => self.disposable_stack_prototype,
            DisposeStackKind::Async => self.async_disposable_stack_prototype,
        }
    }

    /// `%SuppressedError.prototype%`.
    pub(crate) fn intrinsic_suppressed_error_prototype(&self) -> ObjectId {
        self.suppressed_error_prototype
    }

    pub(crate) fn async_resume(&mut self, coroutine: usize, rejected: bool) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.function_prototype),
            host: ObjectHost::AsyncResume {
                coroutine,
                rejected,
            },
            ..JsObject::default()
        })
    }

    /// A resolving function of `promise` (ECMA-262 27.2.1.3): a built-in
    /// function of length 1 and empty name, not a constructor.
    pub(crate) fn promise_settler(
        &mut self,
        promise: usize,
        fulfilled: bool,
        pair: usize,
    ) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.function_prototype),
            host: ObjectHost::PromiseSettler {
                promise,
                fulfilled,
                pair,
            },
            properties: Self::function_metadata("", 1.0),
            ..JsObject::default()
        })
    }

    /// `%Promise%`, the intrinsic constructor.
    pub(crate) fn promise_constructor(&self) -> ObjectId {
        self.promise_constructor
    }

    /// `%Map.prototype%`, the intrinsic prototype of every `Map`.
    pub(crate) fn map_prototype(&self) -> ObjectId {
        self.map_prototype
    }

    pub(crate) fn collection(
        &mut self,
        kind: CollectionKind,
        prototype: Option<ObjectId>,
    ) -> ObjectId {
        self.allocate(JsObject {
            prototype,
            host: ObjectHost::Collection {
                kind,
                entries: Vec::new(),
                index: None,
                order: None,
            },
            ..JsObject::default()
        })
    }

    /// Create one typed-array view object. Its `length`, `byteLength` and
    /// `byteOffset` are accessors on `%TypedArray%.prototype` that read the host
    /// state, so the instance carries no own properties for them; indexed
    /// elements are synthesized from the shared buffer on read.
    pub(crate) fn typed_array(
        &mut self,
        kind: TypedArrayKind,
        buffer: TypedBuffer,
        start: usize,
        length: Option<usize>,
        prototype: Option<ObjectId>,
    ) -> ObjectId {
        self.typed_array_objects = self.typed_array_objects.saturating_add(1);
        self.allocate(JsObject {
            prototype,
            host: ObjectHost::TypedArray {
                kind,
                buffer,
                start,
                length,
            },
            ..JsObject::default()
        })
    }

    /// A `%RegExpStringIterator%` over `input`, stepping `matcher` (ECMA-262
    /// 22.2.9.1 `CreateRegExpStringIterator`).
    pub(crate) fn regexp_string_iterator(
        &mut self,
        matcher: ObjectId,
        input: JsString,
        global: bool,
        unicode: bool,
    ) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.regexp_string_iterator_prototype),
            host: ObjectHost::RegExpStringIterator {
                matcher,
                input,
                global,
                unicode,
                done: false,
            },
            ..JsObject::default()
        })
    }

    /// A live iterator over `target`'s indexed elements, yielding `view`.
    pub(crate) fn array_iterator(&mut self, target: ObjectId, view: ArrayView) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.array_iterator_prototype),
            host: ObjectHost::ArrayIterator {
                target: Some(target),
                index: 0,
                view,
            },
            ..JsObject::default()
        })
    }

    pub(crate) fn collection_iterator(
        &mut self,
        kind: SourceIteratorKind,
        values: Vec<JsValue>,
    ) -> ObjectId {
        self.source_iterator(kind, IteratorSource::Snapshot(values.into()))
    }

    pub(crate) fn source_iterator(
        &mut self,
        kind: SourceIteratorKind,
        source: IteratorSource,
    ) -> ObjectId {
        self.allocate(JsObject {
            prototype: Some(self.source_iterator_prototypes[kind.index()]),
            host: ObjectHost::CollectionIterator {
                kind,
                source,
                index: 0,
            },
            ..JsObject::default()
        })
    }

    /// Allocate a lazy iterator-helper state machine object. `Iterator.from`
    /// wrappers take `%WrapForValidIteratorPrototype%`, every other kind takes
    /// `%IteratorHelperPrototype%`.
    pub(crate) fn iterator_helper(
        &mut self,
        kind: IteratorHelperKind,
        source: Option<ObjectId>,
        source_next: Option<ObjectId>,
        callback: Option<ObjectId>,
        counter: u64,
    ) -> ObjectId {
        let prototype = if kind == IteratorHelperKind::Wrap {
            self.iterator_wrap_prototype
        } else {
            self.iterator_helper_prototype
        };
        self.allocate(JsObject {
            prototype: Some(prototype),
            host: ObjectHost::IteratorHelper(Box::new(IteratorHelperState {
                kind,
                source,
                source_next,
                callback,
                inner: None,
                inner_next: None,
                counter,
                buffer: Vec::new(),
                done: false,
                running: false,
                started: false,
            })),
            ..JsObject::default()
        })
    }

    /// `%Iterator.prototype%`, the intrinsic that `Iterator.from` tests against.
    pub(crate) fn iterator_constructor_id(&self) -> ObjectId {
        self.iterator_constructor
    }

    pub(crate) fn iterator_prototype_id(&self) -> ObjectId {
        self.iterator_prototype
    }

    /// Allocate an object stamped with the current realm.
    pub(crate) fn allocate(&mut self, mut object: JsObject) -> ObjectId {
        object.realm = self.current;
        self.objects.allocate(object)
    }
}

/// The bootstrap-time form of `Realm::define_symbol_property`, for the
/// installers that build the object graph directly and hold no realm.
pub(crate) fn define_symbol_property_on(
    objects: &mut ObjectSlots,
    object: ObjectId,
    symbol: &JsSymbol,
    descriptor: PropertyDescriptor,
) {
    if let Some(target) = objects.get_mut(object.0) {
        target
            .symbols
            .insert(symbol.id(), (symbol.clone(), descriptor));
    }
}

#[cfg(test)]
mod object_storage_tests;

#[cfg(test)]
mod tests {
    use super::{JsValue, PropertyDescriptor, Realm};
    use render_dom::Dom;
    use url::Url;

    /// Every name in [`Realm::builtin_arity`] resolves to a callable the realm
    /// actually installed.
    ///
    /// The arity table reads, to anyone scanning this file, like a list of the
    /// built-ins this engine has. It was not one: it carried forty names nothing
    /// installed, including `String.prototype.codePointAt` and `Promise.all`,
    /// which is how a later agent concluded `codePointAt` existed. The table has
    /// no runtime effect for a name the engine does not install - nothing ever
    /// looks it up - so the defect was invisible to every test and visible only
    /// to a reader. This test is what makes it visible to a machine instead.
    ///
    /// The direction matters. Asserting "these forty are absent" would pin the
    /// absence and block the feature; asserting "everything listed is present"
    /// passes the moment the feature lands, provided the arity entry is added
    /// with it, and fails today for a claim rather than for a gap.
    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "the claimed-name list is the assertion; splitting it out would hide it"
    )]
    fn the_arity_table_only_names_the_engine_installs() {
        let dom = Dom::new();
        let realm = Realm::bootstrap(
            dom.document(),
            &Url::parse("about:blank").expect("test URL"),
        );
        let mut installed: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for (_, object) in realm.objects().iter() {
            for (key, descriptor) in &object.properties {
                // A name is "installed" when some callable in the realm answers
                // to it. Checking the descriptor's own value is not enough: a
                // method on a prototype is the normal case, and `Function.prototype`
                // methods are one hop further.
                if descriptor.is_accessor() {
                    continue;
                }
                if let JsValue::Object(target) = descriptor.value
                    && let Some(target) = realm.object(target)
                    && target.host.is_callable()
                {
                    installed.insert(key.as_str().to_owned());
                }
            }
        }
        let mut claims = std::collections::BTreeSet::new();
        for name in [
            // The arity table's own vocabulary, kept as a literal list here
            // rather than by re-parsing the match: a test that reads the
            // implementation cannot fail when the implementation is wrong.
            "push",
            "map",
            "filter",
            "forEach",
            "some",
            "every",
            "find",
            "findIndex",
            "findLast",
            "findLastIndex",
            "includes",
            "indexOf",
            "lastIndexOf",
            "charAt",
            "charCodeAt",
            "codePointAt",
            "at",
            "repeat",
            "resolve",
            "reject",
            "catch",
            "finally",
            "get",
            "has",
            "add",
            "bind",
            "isArray",
            "from",
            "getOwnPropertyDescriptors",
            "getOwnPropertySymbols",
            "getPrototypeOf",
            "hasOwnProperty",
            "isPrototypeOf",
            "propertyIsEnumerable",
            "parseFloat",
            "escape",
            "unescape",
            "encodeURI",
            "encodeURIComponent",
            "decodeURI",
            "decodeURIComponent",
            "isNaN",
            "isFinite",
            "eval",
            "parse",
            "exec",
            "test",
            "toFixed",
            "toPrecision",
            "match",
            "search",
            "localeCompare",
            "startsWith",
            "endsWith",
            "sort",
            "reduce",
            "reduceRight",
            "fill",
            "flatMap",
            "freeze",
            "seal",
            "preventExtensions",
            "isFrozen",
            "isSealed",
            "isExtensible",
            "getOwnPropertyNames",
            "setPrototypeOf",
            "trim",
            "trimStart",
            "trimEnd",
            "then",
            "set",
            "apply",
            "create",
            "defineProperties",
            "replace",
            "replaceAll",
            "slice",
            "substring",
            "substr",
            "splice",
            "padStart",
            "padEnd",
            "parseInt",
            "assign",
            "getOwnPropertyDescriptor",
            "defineProperty",
            "construct",
            "toString",
            "valueOf",
            "toISOString",
            "toJSON",
            "toUTCString",
            "toDateString",
            "now",
            "getTime",
            "getFullYear",
            "getUTCFullYear",
            "getMonth",
            "getUTCMonth",
            "getDate",
            "getUTCDate",
            "getDay",
            "getUTCDay",
            "getHours",
            "getUTCHours",
            "getMinutes",
            "getUTCMinutes",
            "getSeconds",
            "getUTCSeconds",
            "getMilliseconds",
            "getUTCMilliseconds",
            "getTimezoneOffset",
            "pop",
            "shift",
            "clear",
            "next",
            "return",
            "random",
            "flat",
            "keys",
            "values",
            "entries",
            "toArray",
            "toLowerCase",
            "toUpperCase",
            "Object",
            "Function",
            "Array",
            "String",
            "Number",
            "Boolean",
            "Error",
            "TypeError",
            "RangeError",
            "SyntaxError",
            "ReferenceError",
            "EvalError",
            "URIError",
            "Promise",
            "ArrayBuffer",
            "DataView",
            "Symbol",
            "Map",
            "Set",
            "WeakMap",
            "WeakSet",
            "Iterator",
            "Uint8Array",
            "Uint8ClampedArray",
            "Int8Array",
            "Uint16Array",
            "Int16Array",
            "Uint32Array",
            "Int32Array",
            "Float16Array",
            "Float32Array",
            "Float64Array",
            "Date",
            "UTC",
            "RegExp",
        ] {
            claims.insert(name.to_owned());
        }
        let unbacked: Vec<&String> = claims
            .iter()
            .filter(|name| !installed.contains(*name))
            .collect();
        assert!(
            unbacked.is_empty(),
            "the arity table claims {} name(s) the engine does not install; \
             either implement the member or drop the entry, because a listed \
             name that does not exist reads to the next reader as a capability \
             that does.",
            unbacked.len()
        );
        assert!(unbacked.is_empty(), "not installed: {unbacked:?}");
    }

    /// Every installed constructor reports `typeof "function"`.
    ///
    /// `ArrayBuffer`, `DataView`, `TextEncoder` and `TextDecoder` were all
    /// installed and all reported `"object"`, because the callable-host set was
    /// written down twice and both copies had the same four variants missing. The
    /// shape of the assertion is the point: a global that owns a `prototype` and
    /// is not a function is what a broken callable set looks like from script, and
    /// `typeof X === "function"` is the gate every feature-detection idiom in a
    /// production bundle passes through.
    #[test]
    fn an_installed_constructor_reports_a_function_typeof() {
        let dom = Dom::new();
        let realm = Realm::bootstrap(
            dom.document(),
            &Url::parse("about:blank").expect("test URL"),
        );
        let global = realm.global_object();
        let mut wrong = Vec::new();
        let global_object = realm.object(global).expect("the global object exists");
        for (key, descriptor) in &global_object.properties {
            let JsValue::Object(value) = descriptor.value else {
                continue;
            };
            // A global that owns an object-valued `prototype` is a constructor,
            // and a constructor whose `typeof` is not `"function"` breaks every
            // `typeof X === "function"` feature probe that guards it.
            let Some(host) = realm.host(value) else {
                continue;
            };
            let looks_like_a_constructor = realm
                .get_property(value, "prototype")
                .is_some_and(|property| matches!(property, JsValue::Object(_)));
            if looks_like_a_constructor && !host.is_callable() {
                wrong.push(key.clone());
            }
        }
        assert!(
            wrong.is_empty(),
            "these globals own a prototype but do not report `typeof \"function\"`: {wrong:?}"
        );
    }

    #[test]
    fn ordinary_properties_follow_the_prototype_chain() {
        let dom = Dom::new();
        let mut realm = Realm::bootstrap(
            dom.document(),
            &Url::parse("about:blank").expect("test URL"),
        );
        let prototype = realm.create_object(None);
        assert!(realm.define_property(
            prototype,
            "answer",
            PropertyDescriptor::data(JsValue::Number(42.0)),
        ));
        let object = realm.create_object(Some(prototype));
        assert_eq!(
            realm.get_property(object, "answer"),
            Some(JsValue::Number(42.0))
        );
    }

    #[test]
    fn global_numeric_constants_are_immutable_and_non_enumerable() {
        let dom = Dom::new();
        let mut realm = Realm::bootstrap(
            dom.document(),
            &Url::parse("about:blank").expect("test URL"),
        );
        let global = realm.global_object();

        assert!(matches!(realm.global("NaN"), Some(JsValue::Number(value)) if value.is_nan()));
        assert_eq!(
            realm.global("Infinity"),
            Some(JsValue::Number(f64::INFINITY))
        );
        assert_eq!(realm.global("undefined"), Some(JsValue::Undefined));
        for name in ["NaN", "Infinity", "undefined"] {
            let descriptor = realm
                .own_property(global, name)
                .expect("global constant should have an own descriptor");
            assert!(!descriptor.writable);
            assert!(!descriptor.enumerable);
            assert!(!descriptor.configurable);
            assert!(!realm.set_global(name, JsValue::Number(1.0)));
            assert!(!realm.delete_property(global, name));
        }
    }
}
