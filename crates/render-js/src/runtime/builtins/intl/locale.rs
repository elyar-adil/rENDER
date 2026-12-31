//! Unicode BCP47 parsing and locale identity. Alias and likely-subtag lookups
//! use ICU4X's versioned CLDR data, not formatter-specific locale assumptions.
use std::collections::{BTreeMap, BTreeSet};

use icu_locale::{Locale, LocaleCanonicalizer, LocaleExpander};

use super::{is_variant, title_case};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LocaleTag {
    pub(super) language: String,
    pub(super) script: Option<String>,
    pub(super) region: Option<String>,
    pub(super) variants: Vec<String>,
    extensions: BTreeMap<String, Vec<String>>,
}

pub(super) fn valid_language(s: &str) -> bool {
    matches!(s.len(), 2 | 3 | 5..=8) && s.bytes().all(|b| b.is_ascii_alphabetic())
}

pub(super) fn valid_script(s: &str) -> bool {
    s.len() == 4 && s.bytes().all(|b| b.is_ascii_alphabetic())
}

pub(super) fn valid_region(s: &str) -> bool {
    (s.len() == 2 && s.bytes().all(|b| b.is_ascii_alphabetic()))
        || (s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
}

fn alnum(s: &str, min: usize) -> bool {
    (min..=8).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

pub(super) fn valid_type(s: &str) -> bool {
    s.split('-').all(|part| alnum(part, 3))
}

fn ukey(s: &str) -> bool {
    s.len() == 2 && s.as_bytes()[0].is_ascii_alphanumeric() && s.as_bytes()[1].is_ascii_alphabetic()
}

fn tkey(s: &str) -> bool {
    s.len() == 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1].is_ascii_digit()
}

impl LocaleTag {
    fn parse_base(parts: &[&str]) -> Option<(Self, usize)> {
        let language = *parts.first()?;
        if !valid_language(language) {
            return None;
        }
        let mut i = 1;
        let mut tag = Self {
            language: language.to_ascii_lowercase(),
            script: None,
            region: None,
            variants: Vec::new(),
            extensions: BTreeMap::new(),
        };
        if parts.get(i).is_some_and(|s| valid_script(s)) {
            tag.script = Some(title_case(parts[i]));
            i += 1;
        }
        if parts.get(i).is_some_and(|s| valid_region(s)) {
            tag.region = Some(parts[i].to_ascii_uppercase());
            i += 1;
        }
        while parts.get(i).is_some_and(|s| is_variant(s)) {
            let variant = parts[i].to_ascii_lowercase();
            if tag.variants.contains(&variant) {
                return None;
            }
            tag.variants.push(variant);
            i += 1;
        }
        tag.variants.sort_unstable();
        Some((tag, i))
    }

    pub(super) fn parse(raw: &str) -> Option<Self> {
        let lower = raw.to_ascii_lowercase();
        let parts: Vec<_> = lower.split('-').collect();
        let (mut tag, mut i) = Self::parse_base(&parts)?;
        while i < parts.len() {
            let key = parts[i];
            if key.len() != 1 || !alnum(key, 1) || tag.extensions.contains_key(key) {
                return None;
            }
            i += 1;
            let start = i;
            let min = if key == "x" { 1 } else { 2 };
            while i < parts.len() && alnum(parts[i], min) {
                i += 1;
            }
            if start == i {
                return None;
            }
            let fields = &parts[start..i];
            let values = match key {
                "u" => canonicalize_unicode(fields)?,
                "t" => canonicalize_transform(fields)?,
                _ => fields.iter().map(|s| (*s).to_owned()).collect(),
            };
            tag.extensions.insert(key.to_owned(), values);
            if key == "x" && i != parts.len() {
                return None;
            }
        }
        Some(tag)
    }

    pub(super) fn base_name(&self) -> String {
        let mut base = self.language.clone();
        for part in self
            .script
            .iter()
            .chain(self.region.iter())
            .chain(self.variants.iter())
        {
            base.push('-');
            base.push_str(part);
        }
        base
    }

    pub(super) fn icu_base(&self) -> Option<Locale> {
        // ICU4X 2.1 supports registered ISO language codes of 2 or 3
        // characters only. UTS35 additionally permits 5–8 letters. Preserve
        // these syntactically valid unknown languages while canonicalizing
        // their other subtags against CLDR's und data.
        let base = self.base_name();
        if self.language.len() > 3 {
            format!("und{}", &base[self.language.len()..]).parse().ok()
        } else {
            base.parse().ok()
        }
    }

    fn apply_icu_base(&mut self, loc: &Locale) {
        if self.language.len() <= 3 {
            self.language = loc.id.language.to_string();
        }
        self.script = loc.id.script.map(|s| s.to_string());
        self.region = loc.id.region.map(|s| s.to_string());
        self.variants = loc.id.variants.iter().map(ToString::to_string).collect();
    }

    pub(super) fn canonicalize_base(&mut self) {
        if let Some(mut loc) = self.icu_base() {
            LocaleCanonicalizer::new_extended().canonicalize(&mut loc);
            self.apply_icu_base(&loc);
        }
    }

    pub(super) fn maximize(&mut self) {
        // CLDR 48 likelySubtags has no entries with a 5–8 letter language
        // subtag. TR35 Add Likely Subtags signals no match for an unknown
        // language; Intl.Locale then keeps the original locale. Replacing
        // that language with und would incorrectly infer a different region.
        if self.language.len() > 3 {
            return;
        }
        if let Some(mut loc) = self.icu_base() {
            LocaleExpander::new_extended().maximize(&mut loc.id);
            self.apply_icu_base(&loc);
        }
    }

    pub(super) fn minimize(&mut self) {
        // Removing likely subtags requires a successful maximization of
        // the original locale; there is no CLDR match for these languages.
        if self.language.len() > 3 {
            return;
        }
        if let Some(mut loc) = self.icu_base() {
            LocaleExpander::new_extended().minimize(&mut loc.id);
            self.apply_icu_base(&loc);
        }
    }

    pub(super) fn keyword(&self, name: &str) -> Option<String> {
        let values = self.extensions.get("u")?;
        let mut pos = 0;
        while pos < values.len() && !ukey(&values[pos]) {
            pos += 1;
        }
        while pos < values.len() {
            let start = pos + 1;
            pos = start;
            while pos < values.len() && !ukey(&values[pos]) {
                pos += 1;
            }
            if values[start - 1] == name {
                return Some(values[start..pos].join("-"));
            }
        }
        None
    }

    pub(super) fn set_keyword(&mut self, name: &str, value: &str) {
        let values = self.extensions.entry("u".into()).or_default();
        let existing: Vec<&str> = values.iter().map(String::as_str).collect();
        let (attrs, mut fields) = unicode_fields(&existing).expect("canonical unicode extension");
        fields.insert(name.to_owned(), canonical_type(name, value, true));
        *values = serialize_fields(attrs, fields);
    }
}

impl std::fmt::Display for LocaleTag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.base_name())?;
        for (key, values) in self
            .extensions
            .iter()
            .filter(|(k, _)| k.as_str() != "x")
            .chain(self.extensions.iter().filter(|(k, _)| k.as_str() == "x"))
        {
            write!(f, "-{key}")?;
            for value in values {
                write!(f, "-{value}")?;
            }
        }
        Ok(())
    }
}

fn canonical_type(key: &str, value: &str, unicode: bool) -> String {
    let value = value.to_ascii_lowercase();
    let aliased = super::locale_aliases::canonical_alias(key, &value).unwrap_or(&value);
    if unicode && aliased == "true" {
        return String::new();
    }
    // Apply the real CLDR region and subdivision alias tables via ICU.
    if unicode && matches!(key, "rg" | "sd") {
        if let Ok(mut loc) = format!("und-u-{key}-{aliased}").parse::<Locale>() {
            LocaleCanonicalizer::new_extended().canonicalize(&mut loc);
            if let Ok(key) = key.parse() {
                if let Some(value) = loc.extensions.unicode.keywords.get(&key) {
                    return value.to_string();
                }
            }
        }
    }
    aliased.to_owned()
}

fn unicode_fields(parts: &[&str]) -> Option<(BTreeSet<String>, BTreeMap<String, String>)> {
    let mut attrs = BTreeSet::new();
    let mut keys = BTreeMap::new();
    let mut i = 0;
    while i < parts.len() && alnum(parts[i], 3) {
        attrs.insert(parts[i].to_owned());
        i += 1;
    }
    while i < parts.len() {
        let key = parts[i];
        if !ukey(key) {
            return None;
        }
        i += 1;
        let start = i;
        while i < parts.len() && alnum(parts[i], 3) {
            i += 1;
        }
        keys.entry(key.to_owned())
            .or_insert_with(|| canonical_type(key, &parts[start..i].join("-"), true));
    }
    Some((attrs, keys))
}

fn serialize_fields(attrs: BTreeSet<String>, keys: BTreeMap<String, String>) -> Vec<String> {
    let mut result: Vec<String> = attrs.into_iter().collect();
    for (key, value) in keys {
        result.push(key);
        if !value.is_empty() {
            result.extend(value.split('-').map(str::to_owned));
        }
    }
    result
}

fn canonicalize_unicode(parts: &[&str]) -> Option<Vec<String>> {
    let (attrs, fields) = unicode_fields(parts)?;
    Some(serialize_fields(attrs, fields))
}

fn canonicalize_transform(parts: &[&str]) -> Option<Vec<String>> {
    let mut prefix = Vec::new();
    let mut i = 0;
    if !tkey(parts.first()?) {
        let (mut lang, used) = LocaleTag::parse_base(parts)?;
        lang.canonicalize_base();
        prefix.extend(
            lang.base_name()
                .to_ascii_lowercase()
                .split('-')
                .map(str::to_owned),
        );
        i = used;
    }
    let mut keys = BTreeMap::new();
    while i < parts.len() {
        let key = parts[i];
        if !tkey(key) {
            return None;
        }
        i += 1;
        let start = i;
        while i < parts.len() && alnum(parts[i], 3) {
            i += 1;
        }
        if i == start {
            return None;
        }
        keys.entry(key.to_owned())
            .or_insert_with(|| canonical_type(key, &parts[start..i].join("-"), false));
    }
    prefix.extend(serialize_fields(BTreeSet::new(), keys));
    Some(prefix)
}
