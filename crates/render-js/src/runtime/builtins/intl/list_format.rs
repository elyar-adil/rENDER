//! ECMA-402 `ListFormat`, backed by ICU4X CLDR list patterns, including
//! contextual Spanish/Hebrew conjunctions and annotated literal/element parts.
use std::fmt::{self, Write};

use icu_list::provider::{Baked, ListAndV1, ListFormatterPatterns};
use icu_list::{
    ListFormatter,
    options::{ListFormatterOptions, ListLength},
    parts,
};
use icu_locale::Locale;
use icu_provider::marker::DataMarkerExt;
use icu_provider::{DataIdentifierBorrowed, DataProvider, DataRequest};
use writeable::{Part, PartsWrite, Writeable};

use super::LocaleTag;
use crate::utf16::JsString;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ListOptions {
    pub(super) locale: String,
    pub(super) kind: ListType,
    pub(super) style: ListStyle,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum ListType {
    Conjunction,
    Disjunction,
    Unit,
}

impl ListType {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Conjunction => "conjunction",
            Self::Disjunction => "disjunction",
            Self::Unit => "unit",
        }
    }
    pub(super) fn parse(s: &str) -> Option<Self> {
        match s {
            "conjunction" => Some(Self::Conjunction),
            "disjunction" => Some(Self::Disjunction),
            "unit" => Some(Self::Unit),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum ListStyle {
    Long,
    Short,
    Narrow,
}

impl ListStyle {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Long => "long",
            Self::Short => "short",
            Self::Narrow => "narrow",
        }
    }
    pub(super) fn parse(s: &str) -> Option<Self> {
        match s {
            "long" => Some(Self::Long),
            "short" => Some(Self::Short),
            "narrow" => Some(Self::Narrow),
            _ => None,
        }
    }
}

/// The provider has true locale fallback. Do not claim languages for which it
/// only supplies the generic root data. This is the available locale set for
/// this formatter, independent of the other Intl classes' English-only data.
pub(super) fn match_locale(raw: &str) -> Option<String> {
    let tag = LocaleTag::parse(raw)?;
    let base = tag.base_name();
    let loc: Locale = base.parse().ok()?;
    let prefs = icu_list::ListFormatterPreferences::from(&loc);
    let data_locale = ListAndV1::make_locale(prefs.locale_preferences);
    let req = DataRequest {
        id: DataIdentifierBorrowed::for_marker_attributes_and_locale(
            ListFormatterPatterns::WIDE,
            &data_locale,
        ),
        ..Default::default()
    };
    let response = DataProvider::<ListAndV1>::load(&Baked, req).ok()?;
    if data_locale.is_unknown()
        || response
            .metadata
            .locale
            .as_ref()
            .is_some_and(icu_provider::DataLocale::is_unknown)
    {
        return None;
    }
    // The locale identifier that was selected has usable data through normal
    // CLDR inheritance (for example regional English inherits common English).
    Some(base)
}

struct PartSink {
    parts: Vec<(&'static str, JsString)>,
    text: String,
    elements: Vec<JsString>,
    next_element: usize,
}

impl Write for PartSink {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.text.push_str(s);
        Ok(())
    }
}

impl PartsWrite for PartSink {
    type SubPartsWrite = Self;

    fn with_part(
        &mut self,
        part: Part,
        mut f: impl FnMut(&mut Self) -> fmt::Result,
    ) -> fmt::Result {
        self.text.clear();
        f(self)?;
        if part == parts::ELEMENT {
            // ICU conditions inspect Unicode text; the JS String elements
            // themselves must retain exactly their original UTF-16 code units,
            // including any lone surrogates and empty strings.
            let element = self
                .elements
                .get(self.next_element)
                .ok_or(fmt::Error)?
                .clone();
            self.next_element += 1;
            self.parts.push(("element", element));
        } else if part == parts::LITERAL && !self.text.is_empty() {
            self.parts
                .push(("literal", JsString::from(self.text.as_str())));
        }
        Ok(())
    }
}

pub(super) fn format_parts(
    options: &ListOptions,
    elements: Vec<JsString>,
) -> Option<Vec<(&'static str, JsString)>> {
    let locale: Locale = options.locale.parse().ok()?;
    let prefs = (&locale).into();
    let length = match options.style {
        ListStyle::Long => ListLength::Wide,
        ListStyle::Short => ListLength::Short,
        ListStyle::Narrow => ListLength::Narrow,
    };
    let config = ListFormatterOptions::default().with_length(length);
    let formatter = match options.kind {
        ListType::Conjunction => ListFormatter::try_new_and(prefs, config),
        ListType::Disjunction => ListFormatter::try_new_or(prefs, config),
        ListType::Unit => ListFormatter::try_new_unit(prefs, config),
    }
    .ok()?;
    let text: Vec<_> = elements.iter().map(JsString::to_lossy).collect();
    let mut sink = PartSink {
        parts: Vec::new(),
        text: String::new(),
        elements,
        next_element: 0,
    };
    formatter
        .format(text.iter())
        .write_to_parts(&mut sink)
        .ok()?;
    if sink.next_element != sink.elements.len() {
        return None;
    }
    Some(sink.parts)
}
