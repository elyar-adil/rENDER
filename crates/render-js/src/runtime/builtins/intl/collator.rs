//! Language-sensitive ECMA-402 collation using the versioned ICU4X/CLDR
//! data and Unicode collation implementation. Collation instances keep one
//! configured, borrowed-data engine rather than constructing it per compare.
use std::cmp::Ordering;
use std::fmt;
use std::rc::Rc;

use icu_collator::options::{AlternateHandling, CaseLevel, CollatorOptions, MaxVariable, Strength};
use icu_collator::preferences::{CollationCaseFirst, CollationNumericOrdering, CollationType};
use icu_collator::provider::{Baked, CollationMetadataV1};
use icu_collator::{Collator, CollatorBorrowed, CollatorPreferences};
use icu_locale::Locale;
use icu_provider::marker::DataMarkerExt;
use icu_provider::{DataIdentifierBorrowed, DataMarkerAttributes, DataProvider, DataRequest};

use super::LocaleTag;
use crate::utf16::JsString;

pub(super) const SORT_COLLATIONS: &[&str] = &[
    "compat", "dict", "ducet", "emoji", "eor", "phonebk", "phonetic", "pinyin", "searchjl",
    "stroke", "trad", "unihan", "zhuyin",
];

/// Global sort collations whose exact tailoring is actually present in ICU.
/// Probe the ISO 639 two-letter language space rather than asserting that a
/// syntactically valid BCP47 type is a supported collation.
pub(super) fn available_collations() -> &'static [&'static str] {
    static AVAILABLE: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    AVAILABLE.get_or_init(|| {
        let mut locales = Vec::new();
        for a in b'a'..=b'z' {
            for b in b'a'..=b'z' {
                let locale = String::from_utf8(vec![a, b]).expect("ASCII language");
                if let Some(base) = match_locale(&locale) {
                    locales.push(base);
                }
            }
        }
        SORT_COLLATIONS
            .iter()
            .copied()
            .filter(|kind| {
                locales
                    .iter()
                    .any(|locale| supports_collation(locale, kind))
            })
            .collect()
    })
}

/// Locale matching includes CLDR locales whose correct collation is inherited
/// from the Unicode root, not just those with a non-root collation tailoring.
/// The list pattern locale data provides the available CLDR language set.
pub(super) fn match_locale(raw: &str) -> Option<String> {
    let tag = LocaleTag::parse(raw)?;
    // Locale coverage must be closed under language fallback. A requested
    // script/region may inherit the real Unicode root ordering even if that
    // precise locale has no separate data entry. Advertise it as a fallback
    // to its known CLDR language, not as a new tailored locale.
    if !has_locale_data(&tag.language) {
        return None;
    }
    let base = tag.base_name();
    if has_locale_data(&base) {
        Some(base)
    } else {
        Some(tag.language)
    }
}

fn has_locale_data(base: &str) -> bool {
    let Ok(loc) = base.parse::<Locale>() else {
        return false;
    };
    let prefs: CollatorPreferences = (&loc).into();
    let data_locale = CollationMetadataV1::make_locale(prefs.locale_preferences);
    let req = DataRequest {
        id: DataIdentifierBorrowed::for_marker_attributes_and_locale(
            Default::default(),
            &data_locale,
        ),
        ..Default::default()
    };
    let Ok(response) = DataProvider::<CollationMetadataV1>::load(&Baked, req) else {
        return false;
    };
    !data_locale.is_unknown()
        && (response
            .metadata
            .locale
            .as_ref()
            .is_none_or(|l| !l.is_unknown())
            || super::list_format::match_locale(base).is_some())
}

/// Query the exact provider marker that ICU uses to select a collation. The
/// constructor itself falls back to default when a tailoring isn't present;
/// successful constructor creation alone is not evidence of support.
pub(super) fn supports_collation(base: &str, kind: &str) -> bool {
    if !SORT_COLLATIONS.contains(&kind) {
        return false;
    }
    let Ok(loc) = base.parse::<Locale>() else {
        return false;
    };
    let prefs: CollatorPreferences = (&loc).into();
    let data_locale = CollationMetadataV1::make_locale(prefs.locale_preferences);
    let req = DataRequest {
        id: DataIdentifierBorrowed::for_marker_attributes_and_locale(
            DataMarkerAttributes::from_str_or_panic(kind),
            &data_locale,
        ),
        ..Default::default()
    };
    DataProvider::<CollationMetadataV1>::load(&Baked, req).is_ok()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ResolvedCollation {
    pub locale: String,
    pub usage: String,
    pub sensitivity: String,
    pub ignore_punctuation: bool,
    pub collation: String,
    pub numeric: bool,
    pub case_first: String,
}

#[derive(Clone)]
pub(crate) struct CollatorInstance {
    pub(super) resolved: ResolvedCollation,
    engine: Rc<CollatorBorrowed<'static>>,
}

impl fmt::Debug for CollatorInstance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CollatorInstance")
            .field("resolved", &self.resolved)
            .finish_non_exhaustive()
    }
}

impl PartialEq for CollatorInstance {
    fn eq(&self, other: &Self) -> bool {
        self.resolved == other.resolved
    }
}

pub(super) struct RequestedOptions {
    pub usage: String,
    pub collation: Option<String>,
    pub numeric: Option<bool>,
    pub case_first: Option<String>,
    pub sensitivity: Option<String>,
    pub ignore_punctuation: Option<bool>,
}

impl CollatorInstance {
    pub(super) fn new(locales: &[String], options: RequestedOptions) -> Option<Self> {
        let (base, requested) = locales
            .iter()
            .find_map(|s| match_locale(s).zip(LocaleTag::parse(s)))
            .unwrap_or_else(|| {
                (
                    "en-US".into(),
                    LocaleTag::parse("en-US").expect("default locale"),
                )
            });
        let mut resolved_locale = LocaleTag::parse(&base)?;
        let loc = base.parse::<Locale>().ok()?;
        let mut prefs: CollatorPreferences = (&loc).into();
        let ext_co = requested
            .keyword("co")
            .filter(|c| supports_collation(&base, c));
        let option_co = options.collation.filter(|c| supports_collation(&base, c));
        let mut collation = String::from("default");
        if options.usage == "search" {
            prefs.collation_type = Some(CollationType::Search);
        } else if let Some(co) = option_co.or_else(|| ext_co.clone()) {
            let loc = format!("{base}-u-co-{co}").parse::<Locale>().ok()?;
            let tailored: CollatorPreferences = (&loc).into();
            prefs.collation_type = tailored.collation_type;
            if ext_co.as_ref() == Some(&co) {
                resolved_locale.set_keyword("co", &co);
            }
            collation = co;
        }
        let ext_numeric = requested.keyword("kn").and_then(|v| match v.as_str() {
            "" | "true" => Some(true),
            "false" => Some(false),
            _ => None,
        });
        if let Some(numeric) = options.numeric.or(ext_numeric) {
            prefs.numeric_ordering = Some(if numeric {
                CollationNumericOrdering::True
            } else {
                CollationNumericOrdering::False
            });
            if ext_numeric == Some(numeric) {
                resolved_locale.set_keyword("kn", if numeric { "true" } else { "false" });
            }
        }
        let ext_case_first = requested.keyword("kf").filter(|s| case_first(s).is_some());
        if let Some(first) = options.case_first.or_else(|| ext_case_first.clone()) {
            prefs.case_first = case_first(&first);
            if ext_case_first.as_ref() == Some(&first) {
                resolved_locale.set_keyword("kf", &first);
            }
        }
        let sensitivity = options.sensitivity.unwrap_or_else(|| "variant".into());
        let mut config = CollatorOptions::default();
        config.strength = Some(match sensitivity.as_str() {
            "base" | "case" => Strength::Primary,
            "accent" => Strength::Secondary,
            _ => Strength::Tertiary,
        });
        config.case_level = Some(if sensitivity == "case" {
            CaseLevel::On
        } else {
            CaseLevel::Off
        });
        if let Some(ignore) = options.ignore_punctuation {
            config.alternate_handling = Some(if ignore {
                AlternateHandling::Shifted
            } else {
                AlternateHandling::NonIgnorable
            });
        }
        // ECMA-402 ignorePunctuation ignores punctuation and whitespace, not
        // currency and other symbols beyond the ICU punctuation group.
        config.max_variable = Some(MaxVariable::Punctuation);
        let engine = Collator::try_new(prefs, config).ok()?;
        let actual = engine.resolved_options();
        let resolved = ResolvedCollation {
            locale: resolved_locale.to_string(),
            usage: options.usage,
            sensitivity,
            ignore_punctuation: actual.alternate_handling == AlternateHandling::Shifted,
            collation,
            numeric: actual.numeric == CollationNumericOrdering::True,
            case_first: actual.case_first.as_str().into(),
        };
        Some(Self {
            resolved,
            engine: Rc::new(engine),
        })
    }

    pub(super) fn compare(&self, left: &JsString, right: &JsString) -> Ordering {
        self.engine.compare_utf16(left.units(), right.units())
    }
}

fn case_first(value: &str) -> Option<CollationCaseFirst> {
    match value {
        "false" => Some(CollationCaseFirst::False),
        "lower" => Some(CollationCaseFirst::Lower),
        "upper" => Some(CollationCaseFirst::Upper),
        _ => None,
    }
}
