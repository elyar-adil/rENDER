//! ECMA-402 locale preference metadata. These data describe locale preferences,
//! independently of which formatter features the engine currently implements.
use icu_locale::{Direction, LocaleDirectionality};

use super::locale::{LocaleTag, valid_region};
use super::locale_info_data::{CALENDARS, HOUR_CYCLES, TIME_ZONES, WEEK_DATA};

type Table = &'static [(&'static str, &'static [&'static str])];

fn lookup(table: Table, key: &str) -> Option<&'static [&'static str]> {
    table
        .binary_search_by(|(candidate, _)| candidate.cmp(&key))
        .ok()
        .map(|index| table[index].1)
}

/// Return the canonical region prefix of a syntactically valid Unicode
/// subdivision identifier, including the reserved "zzzz" suffix.
fn subdivision_region(tag: &LocaleTag, key: &str) -> Option<String> {
    let id = tag.keyword(key)?;
    let split = if id.as_bytes().first()?.is_ascii_digit() {
        3
    } else {
        2
    };
    let region = id.get(..split)?;
    let suffix = id.get(split..)?;
    if !valid_region(region)
        || suffix.is_empty()
        || suffix.len() > 4
        || !suffix.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return None;
    }
    let mut locale = LocaleTag::parse(&format!("und-{region}"))?;
    locale.canonicalize_base();
    locale.region
}

/// `RegionPreference`: override, explicit region (or subdivision/likely region),
/// then world fallback. A valid but unavailable override does not mask a
/// lower-priority region for which a given category has data.
fn regions(tag: &LocaleTag) -> Vec<String> {
    let mut result = Vec::with_capacity(3);
    let mut push = |region: String| {
        if !result.contains(&region) {
            result.push(region);
        }
    };
    if let Some(region) = subdivision_region(tag, "rg") {
        push(region);
    }
    let region = tag
        .region
        .clone()
        .or_else(|| subdivision_region(tag, "sd"))
        .or_else(|| {
            let mut maximized = tag.clone();
            maximized.maximize();
            maximized.region
        });
    push(region.unwrap_or_else(|| "001".into()));
    result
}

fn region_preference(
    tag: &LocaleTag,
    table: Table,
    language_specific: bool,
) -> Option<&'static [&'static str]> {
    for region in regions(tag) {
        if language_specific
            && let Some(value) = lookup(table, &format!("{}-{region}", tag.language))
        {
            return Some(value);
        }
        if let Some(value) = lookup(table, &region) {
            return Some(value);
        }
    }
    None
}

fn as_strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|s| (*s).to_owned()).collect()
}

/// CLDR's calendar preference table is sparse: real territories without an
/// explicit entry inherit the world (001) preference. Distinguish that from
/// a syntactically valid but unknown region, which has no preference data.
fn calendar_preference(tag: &LocaleTag) -> &'static [&'static str] {
    for region in regions(tag) {
        if let Some(value) = lookup(CALENDARS, &format!("{}-{region}", tag.language))
            .or_else(|| lookup(CALENDARS, &region))
        {
            return value;
        }
        let known_territory = [HOUR_CYCLES, WEEK_DATA, TIME_ZONES]
            .into_iter()
            .any(|table| lookup(table, &region).is_some());
        if known_territory {
            return lookup(CALENDARS, "001").expect("CLDR world calendar preference");
        }
    }
    lookup(CALENDARS, "001").expect("CLDR world calendar preference")
}

pub(super) fn calendars(tag: &LocaleTag) -> Vec<String> {
    tag.keyword("ca").map_or_else(
        || {
            // Preserve CLDR's regional preference order, but only advertise
            // calendars with an actual civil and formatting implementation.
            // This uses the same capability list as Intl.supportedValuesOf.
            let available = super::super::temporal::calendar::CalendarId::SUPPORTED_NAMES;
            let values = calendar_preference(tag);
            let mut result = values
                .iter()
                .copied()
                .filter(|s| available.contains(s))
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if result.is_empty() {
                result.push("gregory".into());
            }
            result
        },
        |s| vec![s],
    )
}

pub(super) fn hour_cycles(tag: &LocaleTag) -> Vec<String> {
    tag.keyword("hc").map_or_else(
        || as_strings(region_preference(tag, HOUR_CYCLES, true).unwrap_or(&["h23"])),
        |s| vec![s],
    )
}

pub(super) fn collations(tag: &LocaleTag) -> Vec<String> {
    tag.keyword("co").map_or_else(
        || {
            // Use the same locale availability and actual ICU4X provider
            // marker as Collator, including root fallback for unknown locales.
            let base =
                super::collator::match_locale(&tag.base_name()).unwrap_or_else(|| "und".to_owned());
            super::collator::SORT_COLLATIONS
                .iter()
                .filter(|kind| super::collator::supports_collation(&base, kind))
                .map(|kind| (*kind).to_owned())
                .collect()
        },
        |s| vec![s],
    )
}

pub(super) fn numbering_systems(tag: &LocaleTag) -> Vec<String> {
    // NumberFormat's current supported locale data use latn by default.
    // ECMA-402 returns only the default, or latn for unsupported locales.
    vec![tag.keyword("nu").unwrap_or_else(|| "latn".into())]
}

pub(super) fn time_zones(tag: &LocaleTag) -> Option<Vec<String>> {
    tag.region
        .as_deref()
        .map(|r| as_strings(lookup(TIME_ZONES, r).unwrap_or_default()))
}

pub(super) fn text_direction(tag: &LocaleTag) -> &'static str {
    if tag
        .icu_base()
        .and_then(|locale| LocaleDirectionality::new_extended().get(&locale.id))
        == Some(Direction::RightToLeft)
    {
        "rtl"
    } else {
        "ltr"
    }
}

pub(super) fn week_info(tag: &LocaleTag) -> (u8, Vec<u8>) {
    let values = region_preference(tag, WEEK_DATA, false)
        .unwrap_or_else(|| lookup(WEEK_DATA, "001").expect("world week preference"));
    let first_day = tag
        .keyword("fw")
        .as_deref()
        .and_then(|day| {
            ["mon", "tue", "wed", "thu", "fri", "sat", "sun"]
                .iter()
                .position(|v| v == &day)
                .map(|i| i as u8 + 1)
        })
        .unwrap_or_else(|| values[0].parse().expect("CLDR first day"));
    let weekend = values[1..]
        .iter()
        .map(|v| v.parse().expect("CLDR weekend day"))
        .collect();
    (first_day, weekend)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tag(s: &str) -> LocaleTag {
        LocaleTag::parse(s).expect("valid test tag")
    }

    #[test]
    fn region_overrides_follow_category_data_and_language_priority() {
        assert_eq!(
            region_preference(&tag("fa-JP-u-rg-thzzzz-sd-inka"), CALENDARS, true),
            Some(&["buddhist", "gregory"][..])
        );
        assert_eq!(
            region_preference(&tag("fa-JP-u-rg-xxzzzz"), CALENDARS, true),
            Some(&["gregory", "japanese"][..])
        );
        assert_eq!(
            region_preference(&tag("fa-IR"), CALENDARS, true),
            Some(
                &[
                    "persian",
                    "gregory",
                    "islamic",
                    "islamic-civil",
                    "islamic-tbla"
                ][..]
            )
        );
        assert_eq!(calendars(&tag("th")), ["buddhist", "gregory"]);
        assert_eq!(
            calendars(&tag("ar-SA-u-rg-uszzzz")),
            calendars(&tag("ar-US"))
        );
        assert_eq!(
            calendars(&tag("fa-JP-u-rg-xxzzzz")),
            calendars(&tag("fa-JP"))
        );

        assert_eq!(
            calendars(&tag("fa")),
            ["persian", "gregory", "islamic-civil", "islamic-tbla"]
        );
        assert_eq!(
            calendars(&tag("fa-JP-u-rg-thzzzz")),
            calendars(&tag("fa-TH"))
        );
        assert_eq!(calendars(&tag("fa-u-sd-inka")), calendars(&tag("fa-IN")));
        assert_eq!(calendars(&tag("fa-JP-u-sd-inka")), calendars(&tag("fa-JP")));
        assert_eq!(regions(&tag("zzzzz")), ["001"]);
        assert_eq!(regions(&tag("zzzzz-u-rg-ukzzzz")), ["GB", "001"]);
        assert_eq!(calendars(&tag("th-u-ca-buddhist")), ["buddhist"]);
        assert_eq!(hour_cycles(&tag("fr-CA"))[0], "h23");
        assert_eq!(hour_cycles(&tag("en-CA"))[0], "h12");
        assert_eq!(week_info(&tag("ar-SA-u-fw-wed")), (3, vec![5, 6]));
        assert_eq!(week_info(&tag("fa-u-sd-inka")), week_info(&tag("fa-IN")));
    }

    #[test]
    fn metadata_is_not_realm_locale_dependent() {
        assert_eq!(collations(&tag("und-TW")), ["emoji", "eor"]);
        assert_eq!(collations(&tag("de-u-co-phonebk")), ["phonebk"]);
        let german = collations(&tag("de-DE"));
        assert!(german.iter().any(|name| name == "phonebk"));
        assert!(german.is_sorted());
        assert_eq!(collations(&tag("en-US")), ["emoji", "eor"]);
        assert_eq!(text_direction(&tag("en-Arab")), "rtl");
        assert_eq!(text_direction(&tag("ar-Latn")), "ltr");
        assert_eq!(numbering_systems(&tag("ar-u-nu-latn")), ["latn"]);
        assert!(time_zones(&tag("en")).is_none());
        let zones = time_zones(&tag("zh-CN")).unwrap();
        assert!(zones.contains(&"Asia/Shanghai".to_owned()));
    }
}
