//! Lazy, genuine Unicode CLDR Gregorian date/time and zone-pattern data.
//! Each locale is a bounded compressed slice; do not allocate all 766 locale
//! records at startup or when an unrelated formatter is used.
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, OnceLock},
};

use super::locale::LocaleTag;
use crate::runtime::builtins::date::days_from_civil;

mod index {
    include!("date_data_index.rs");
}
mod data {
    include!("date_data_chunks.rs");
}

/// All chunks begin exactly at a compressed locale-record boundary. Locate
/// only the requested slice in static bytes without concatenating data.
fn compressed_slice(start: usize, end: usize) -> Option<&'static [u8]> {
    let index = data::CHUNKS
        .partition_point(|(offset, _)| *offset <= start)
        .checked_sub(1)?;
    let (offset, bytes) = *data::CHUNKS.get(index)?;
    bytes.get(start.checked_sub(offset)?..end.checked_sub(offset)?)
}
const CACHE_LOCALES: usize = 8;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct LocaleData {
    pub(super) available: Vec<(String, String)>,
    pub(super) interval_keys: Vec<String>,
    values: HashMap<String, String>,
    periods: Vec<Period>,
}

#[derive(Debug, PartialEq, Eq)]
struct Period {
    name: String,
    start: Option<u16>,
    end: Option<u16>,
}

fn locale_entry(locale: &str) -> Option<(&'static str, usize, usize, usize)> {
    let i = index::LOCALES
        .binary_search_by_key(&locale, |row| row.0)
        .ok()?;
    Some(index::LOCALES[i])
}

fn locale_key(locale: &str) -> Option<&'static str> {
    let mut tag = LocaleTag::parse(locale)?;
    let base = tag.base_name();
    if let Some(entry) = locale_entry(&base) {
        return Some(entry.0);
    }
    // Script-specific actual CLDR data matters, notably Chinese Traditional.
    // Try the likely-subtag projection only for the same requested language.
    tag.maximize();
    if let Some(entry) = locale_entry(&tag.base_name()) {
        return Some(entry.0);
    }
    if let Some(script) = &tag.script
        && let Some(entry) = locale_entry(&format!("{}-{script}", tag.language))
    {
        return Some(entry.0);
    }
    if let Some(region) = &tag.region
        && let Some(entry) = locale_entry(&format!("{}-{region}", tag.language))
    {
        return Some(entry.0);
    }
    let mut fallback = base.as_str();
    loop {
        if let Some(entry) = locale_entry(fallback) {
            return Some(entry.0);
        }
        fallback = fallback.rsplit_once('-')?.0;
    }
}

pub(super) fn match_locale(requested: &str) -> Option<String> {
    let tag = LocaleTag::parse(requested)?;
    let base = tag.base_name();
    let data = locale_key(&base)?;
    let mut requested = tag;
    let mut fallback = LocaleTag::parse(data)?;
    requested.maximize();
    fallback.maximize();
    if requested.language == fallback.language
        && requested.script == fallback.script
        && requested.region == fallback.region
        && requested.variants == fallback.variants
    {
        Some(base)
    } else {
        Some(data.to_owned())
    }
}

fn minute_of_day(text: &str) -> Option<u16> {
    let (hour, minute) = text.split_once(':')?;
    let hour: u16 = hour.parse().ok()?;
    let minute: u16 = minute.parse().ok()?;
    (hour <= 24 && minute < 60 && (hour < 24 || minute == 0)).then_some(hour * 60 + minute)
}

impl LocaleData {
    fn parse(text: &str) -> Self {
        let mut result = Self {
            available: Vec::new(),
            interval_keys: Vec::new(),
            values: HashMap::new(),
            periods: Vec::new(),
        };
        for line in text.lines() {
            let fields: Vec<_> = line.split('\t').collect();
            match fields.as_slice() {
                ["A", skeleton, pattern] => {
                    result
                        .available
                        .push(((*skeleton).to_owned(), (*pattern).to_owned()));
                }
                ["B", name, start, end, _at] => result.periods.push(Period {
                    name: (*name).to_owned(),
                    start: minute_of_day(start),
                    end: minute_of_day(end),
                }),
                ["I", skeleton, field, pattern] => {
                    if !result.interval_keys.iter().any(|key| key == skeleton) {
                        result.interval_keys.push((*skeleton).to_owned());
                    }
                    result
                        .values
                        .insert(["I", skeleton, field].join("\t"), (*pattern).to_owned());
                }
                [key @ .., value] if !key.is_empty() => {
                    result.values.insert(key.join("\t"), (*value).to_owned());
                }
                _ => {}
            }
        }
        result
    }

    fn lookup(&self, fields: &[&str]) -> Option<&str> {
        self.values.get(&fields.join("\t")).map(String::as_str)
    }

    pub(super) fn style(&self, kind: &str, style: &str) -> Option<&str> {
        self.lookup(&["F", kind, style])
    }

    pub(super) fn name(&self, kind: &str, context: &str, width: &str, key: &str) -> Option<&str> {
        self.lookup(&["N", kind, context, width, key])
            .or_else(|| self.lookup(&["N", kind, "format", width, key]))
    }

    pub(super) fn era(&self, width: &str, key: &str) -> Option<&str> {
        self.lookup(&["E", width, key])
    }

    pub(super) fn field_label(&self, field: &str) -> Option<&str> {
        self.lookup(&["D", field])
    }

    pub(super) fn append_pattern(&self, field: &str) -> Option<&str> {
        self.lookup(&["J", field])
    }

    pub(super) fn interval(&self, skeleton: &str, field: &str) -> Option<&str> {
        self.lookup(&["I", skeleton, field])
    }

    pub(super) fn zone_pattern(&self, key: &str) -> Option<&str> {
        self.lookup(&["G", key])
    }

    pub(super) fn zone_name(&self, zone: &str, width: &str, kind: &str) -> Option<&str> {
        self.lookup(&["Z", zone, width, kind])
    }

    pub(super) fn meta_name(&self, zone: &str, width: &str, kind: &str) -> Option<&str> {
        self.lookup(&["M", zone, width, kind])
    }

    /// Flexible CLDR day-period rules use local civil time, not UTC.
    pub(super) fn flexible_period(&self, minute: u16) -> Option<&str> {
        // LDML B is a flexible period over an interval; exact noon/midnight
        // are the distinct b symbol, handled by the renderer.
        self.periods
            .iter()
            .find(|period| match (period.start, period.end) {
                (Some(start), Some(end)) if start < end => (start..end).contains(&minute),
                (Some(start), Some(end)) => minute >= start || minute < end,
                _ => false,
            })
            .map(|period| period.name.as_str())
    }
}

type LocaleCache = VecDeque<(&'static str, Arc<LocaleData>)>;
static CACHE: OnceLock<Mutex<LocaleCache>> = OnceLock::new();

pub(super) fn locale_data(locale: &str) -> Option<Arc<LocaleData>> {
    let key = locale_key(locale)?;
    let (_, start, end, expected) = locale_entry(key)?;
    let cache = CACHE.get_or_init(|| Mutex::new(VecDeque::new()));
    {
        let mut cache = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(index) = cache.iter().position(|(locale, _)| *locale == key) {
            let entry = cache.remove(index)?;
            let value = entry.1.clone();
            cache.push_front(entry);
            return Some(value);
        }
    }
    let decoded = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(
        compressed_slice(start, end)?,
        expected,
    )
    .ok()?;
    if decoded.len() != expected {
        return None;
    }
    let text = String::from_utf8(decoded).ok()?;
    let parsed = Arc::new(LocaleData::parse(&text));
    let mut cache = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, existing)) = cache.iter().find(|(locale, _)| *locale == key) {
        return Some(existing.clone());
    }
    cache.push_front((key, parsed.clone()));
    cache.truncate(CACHE_LOCALES);
    Some(parsed)
}

#[derive(Default)]
struct Global {
    numbering: HashMap<&'static str, &'static str>,
    decimals: HashMap<(&'static str, &'static str), &'static str>,
    hours: HashMap<&'static str, &'static str>,
    zones: HashMap<&'static str, Vec<MetaZone>>,
}

struct MetaZone {
    name: &'static str,
    from: Option<i64>,
    to: Option<i64>,
}

fn epoch_milliseconds(text: &str) -> Option<i64> {
    let (date, time) = text.split_once(' ')?;
    let mut date = date.split('-');
    let year = date.next()?.parse().ok()?;
    let month = date.next()?.parse().ok()?;
    let day = date.next()?.parse().ok()?;
    let minute = i64::from(minute_of_day(time)?);
    Some(days_from_civil(year, month, day) * 86_400_000 + minute * 60_000)
}

fn global() -> &'static Global {
    static GLOBAL: OnceLock<Global> = OnceLock::new();
    GLOBAL.get_or_init(|| {
        let mut result = Global::default();
        for line in include_str!("date_global_data.tsv").lines() {
            let fields: Vec<_> = line.split('\t').collect();
            match fields.as_slice() {
                ["N", locale, system] => {
                    result.numbering.insert(locale, system);
                }
                ["D", locale, system, decimal] => {
                    result.decimals.insert((locale, system), decimal);
                }
                ["H", region, preferred, _allowed] => {
                    result.hours.insert(region, preferred);
                }
                ["T", zone, name, from, to] => {
                    result.zones.entry(zone).or_default().push(MetaZone {
                        name,
                        from: epoch_milliseconds(from),
                        to: epoch_milliseconds(to),
                    });
                }
                _ => {}
            }
        }
        result
    })
}

pub(super) fn preferred_hour_symbol(locale: &str) -> char {
    let region = LocaleTag::parse(locale).and_then(|mut tag| {
        tag.maximize();
        tag.region
    });
    global()
        .hours
        .get(region.as_deref().unwrap_or("001"))
        .or_else(|| global().hours.get("001"))
        .and_then(|symbol| symbol.chars().next())
        .unwrap_or('H')
}

pub(super) fn metazone(zone: &str, time: i64) -> Option<&'static str> {
    global()
        .zones
        .get(zone)?
        .iter()
        .find(|entry| {
            entry.from.is_none_or(|from| from <= time) && entry.to.is_none_or(|to| time < to)
        })
        .map(|entry| entry.name)
}

pub(super) fn default_numbering(locale: &str) -> &'static str {
    let data = global();
    let base = LocaleTag::parse(locale).map_or_else(|| locale.to_owned(), |tag| tag.base_name());
    let data_locale = locale_key(&base);
    [Some(base.as_str()), data_locale]
        .into_iter()
        .flatten()
        .find_map(|locale| data.numbering.get(locale).copied())
        .filter(|system| super::unit_format::numbering_digits(system).is_some())
        .unwrap_or("latn")
}
pub(super) fn decimal_symbol(locale: &str, numbering: &str) -> &'static str {
    let data = global();
    let base = LocaleTag::parse(locale).map_or_else(|| locale.to_owned(), |tag| tag.base_name());
    [Some(base.as_str()), locale_key(&base)]
        .into_iter()
        .flatten()
        .find_map(|locale| data.decimals.get(&(locale, numbering)).copied())
        .unwrap_or_else(|| super::unit_format::decimal_symbol(locale, numbering))
}
