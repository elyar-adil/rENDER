//! Lazy, genuine Unicode CLDR calendar date/time and zone-pattern data.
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
mod calendar_index {
    include!("date_calendar_data_index.rs");
}
mod calendar_data {
    include!("date_calendar_data_chunks.rs");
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
    // Calendar overlays share the Gregorian locale's non-calendar-specific
    // zone names, field display labels and exact/flexible day-period rules.
    shared: Option<Arc<LocaleData>>,
}

#[derive(Debug, PartialEq, Eq)]
struct Period {
    name: String,
    start: Option<u16>,
    end: Option<u16>,
    at: Option<u16>,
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

pub(super) fn match_locale(requested: &str, lookup: bool) -> Option<String> {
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
    } else if lookup {
        // The maximized-equivalent aliases above share real locale data.
        // For any other requested variant, lookup must truncate its own
        // subtags rather than choosing a non-ancestor best-fit projection.
        std::iter::successors(Some(base.as_str()), |name| {
            name.rsplit_once('-').map(|(prefix, _)| prefix)
        })
        .find_map(|name| locale_entry(name).map(|entry| entry.0.to_owned()))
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
            shared: None,
        };
        for line in text.lines() {
            let fields: Vec<_> = line.split('\t').collect();
            match fields.as_slice() {
                ["A", skeleton, pattern] => {
                    result
                        .available
                        .push(((*skeleton).to_owned(), (*pattern).to_owned()));
                }
                ["B", name, start, end, at] => result.periods.push(Period {
                    name: (*name).to_owned(),
                    start: minute_of_day(start),
                    end: minute_of_day(end),
                    at: minute_of_day(at),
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
        self.values
            .get(&fields.join("\t"))
            .map(String::as_str)
            .or_else(|| {
                if matches!(fields.first(), Some(&("D" | "G" | "Z" | "M"))) {
                    self.shared.as_ref()?.lookup(fields)
                } else {
                    None
                }
            })
    }

    pub(super) fn style(&self, kind: &str, style: &str) -> Option<&str> {
        self.lookup(&["F", kind, style])
    }

    pub(super) fn name(&self, kind: &str, context: &str, width: &str, key: &str) -> Option<&str> {
        self.lookup(&["N", kind, context, width, key])
            .or_else(|| self.lookup(&["N", kind, "format", width, key]))
    }

    /// Localized leap-month wrapper, with the numeric/all combination for
    /// numeric month output. Text widths follow the CLDR month name widths.
    pub(super) fn month_leap_pattern(&self, context: &str, width: &str) -> Option<&str> {
        self.lookup(&["P", context, width, "leap"])
            .or_else(|| self.lookup(&["P", "format", width, "leap"]))
    }

    /// Localized year name of the calendar's official cycle (e.g. sexagenary).
    pub(super) fn cyclic_year(&self, width: &str, index: &str) -> Option<&str> {
        self.lookup(&["C", "format", width, index])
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
        self.day_periods()
            .iter()
            .find(|period| match (period.start, period.end) {
                (Some(start), Some(end)) if start < end => (start..end).contains(&minute),
                (Some(start), Some(end)) => minute >= start || minute < end,
                _ => false,
            })
            .map(|period| period.name.as_str())
    }

    fn day_periods(&self) -> &[Period] {
        self.shared
            .as_ref()
            .map_or(self.periods.as_slice(), |data| data.day_periods())
    }

    /// Exact CLDR day-period rule for a wall-clock minute, including noon
    /// and midnight. The caller determines whether seconds/fraction are zero.
    pub(super) fn exact_period(&self, minute: u16) -> Option<&str> {
        self.day_periods()
            .iter()
            .find(|period| period.at == Some(minute))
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

type CalendarCache = VecDeque<((&'static str, &'static str), Arc<LocaleData>)>;
static CALENDAR_CACHE: OnceLock<Mutex<CalendarCache>> = OnceLock::new();

/// Chunks start exactly at compressed-record boundaries; return a single
/// borrowed byte slice, without concatenating the calendar data.
fn calendar_compressed_slice(start: usize, end: usize) -> Option<&'static [u8]> {
    let index = calendar_data::CHUNKS
        .partition_point(|(offset, _)| *offset <= start)
        .checked_sub(1)?;
    let (offset, bytes) = *calendar_data::CHUNKS.get(index)?;
    bytes.get(start.checked_sub(offset)?..end.checked_sub(offset)?)
}

/// Calendar-specific CLDR data. Identity resolves through the same locale
/// hierarchy as Gregorian data, and the compressed overlay is loaded only
/// for the selected calendar. Calendar names and patterns never silently
/// fall back to the Gregorian calendar.
pub(super) fn locale_calendar_data(locale: &str, calendar: &str) -> Option<Arc<LocaleData>> {
    if matches!(calendar, "gregory" | "iso8601") {
        return locale_data(locale);
    }
    let calendar_slot = calendar_index::CALENDARS
        .binary_search_by_key(&calendar, |row| row.0)
        .ok()?;
    let (calendar, records) = calendar_index::CALENDARS[calendar_slot];
    let locale_index = records
        .binary_search_by_key(&locale_key(locale)?, |row| row.0)
        .ok()?;
    let (data_locale, start, end, expected) = records[locale_index];
    let key = (calendar, data_locale);
    let cache = CALENDAR_CACHE.get_or_init(|| Mutex::new(VecDeque::new()));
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
        calendar_compressed_slice(start, end)?,
        expected,
    )
    .ok()?;
    if decoded.len() != expected {
        return None;
    }
    let text = String::from_utf8(decoded).ok()?;
    let mut parsed = LocaleData::parse(&text);
    parsed.shared = Some(locale_data(locale)?);
    let parsed = Arc::new(parsed);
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

/// Official CLDR regional calendar preferences, resolving the first
/// calendar supported by the runtime. Gregorian is CLDR's world default.
pub(super) fn default_calendar(locale: &str) -> &'static str {
    let region = LocaleTag::parse(locale).and_then(|mut tag| {
        if let Some(override_region) = tag
            .keyword("rg")
            .as_deref()
            .and_then(|value| value.strip_suffix("zzzz"))
            .filter(|region| super::locale::valid_region(region))
        {
            return Some(override_region.to_ascii_uppercase());
        }
        tag.maximize();
        tag.region
    });
    let region = region.as_deref().unwrap_or("001");
    calendar_index::DEFAULT_CALENDARS
        .binary_search_by_key(&region, |row| row.0)
        .ok()
        .map_or("gregory", |index| {
            calendar_index::DEFAULT_CALENDARS[index].1
        })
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

/// Stable CLDR zone keys can differ from contemporary IANA primary names
/// (e.g. an unchanged metazone under a renamed city). Resolve the actual
/// official BCP47 alias record before looking up display names.
pub(super) fn cldr_zone(zone: &str) -> &str {
    static ALIASES: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    let aliases = ALIASES.get_or_init(|| {
        include_str!("date_zone_aliases.tsv")
            .lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| line.split_once('\t'))
            .collect()
    });
    aliases.get(zone).copied().unwrap_or(zone)
}

pub(super) fn metazone(zone: &str, time: i64) -> Option<&'static str> {
    global()
        .zones
        .get(zone)
        .or_else(|| global().zones.get(cldr_zone(zone)))?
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_calendar_overlay_keeps_calendar_specific_names_and_shared_zones() {
        let greg = locale_data("en-US").unwrap();
        let buddhist = locale_calendar_data("en-US", "buddhist").unwrap();
        assert_eq!(buddhist.era("eraAbbr", "be"), Some("BE"));
        assert_eq!(greg.era("eraAbbr", "be"), None);
        assert_eq!(
            buddhist.zone_pattern("gmtFormat"),
            greg.zone_pattern("gmtFormat"),
        );
        assert_eq!(buddhist.exact_period(720), Some("noon"));
        let chinese = locale_calendar_data("zh-CN", "chinese").unwrap();
        assert_eq!(chinese.month_leap_pattern("numeric", "all"), Some("闰{0}"));
        assert_eq!(chinese.cyclic_year("abbreviated", "1"), Some("甲子"));
        assert_eq!(locale_calendar_data("en-US", "unsupported"), None);
        assert!(Arc::ptr_eq(
            &buddhist,
            &locale_calendar_data("en-US", "buddhist").unwrap(),
        ));
    }

    #[test]
    fn default_calendars_follow_actual_cldr_territories() {
        assert_eq!(default_calendar("en-US"), "gregory");
        assert_eq!(default_calendar("th-TH"), "buddhist");
        assert_eq!(default_calendar("fa-IR"), "persian");
        assert_eq!(default_calendar("ar-SA"), "gregory");
        assert_eq!(default_calendar("en-u-rg-thzzzz"), "buddhist");
    }
}
