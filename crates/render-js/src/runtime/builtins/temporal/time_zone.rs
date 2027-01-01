//! Temporal timezone arithmetic. Numeric offset identifiers and all ISO
//! epoch arithmetic remain native i128. Named identifiers use the explicitly
//! bundled IANA database in Jiff (not a JavaScript/Temporal engine). The
//! provider's primary-name rules follow ECMA-402, retaining input link names
//! for timeZoneId while comparing primary identifiers for equality.

use std::sync::{Mutex, OnceLock};

use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::{AmbiguousOffset, TimeZone, TimeZoneDatabase};

use super::iso::{
    IsoDate, IsoDateTime, MIDNIGHT, NANOS_PER_SECOND, datetime_epoch_nanos,
    datetime_from_epoch_nanos, instant_within_limits,
};

/// A fixed whole-minute offset differs from a named zone, including UTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ZoneId {
    Fixed(i32),
    Named(u16),
}

/// Intl.DateTimeFormat uses the same actual IANA provider as Temporal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::runtime) struct DateTimeZone(ZoneId);

impl From<ZoneId> for DateTimeZone {
    fn from(zone: ZoneId) -> Self {
        Self(zone)
    }
}

impl DateTimeZone {
    pub(in crate::runtime) fn parse(text: &str) -> Option<Self> {
        ZoneId::parse_identifier(text).map(Self)
    }

    pub(in crate::runtime) fn name(self) -> Option<String> {
        self.0.name()
    }

    /// ECMA-402 primary identifiers from the same actual bundled IANA
    /// provider used for conversion. Keep the finite result lazy and avoid
    /// interning every zone in the runtime simply to enumerate its name.
    pub(in crate::runtime) fn available_primary_names() -> Vec<&'static str> {
        static NAMES: OnceLock<Vec<String>> = OnceLock::new();
        let names = NAMES.get_or_init(|| {
            let database = DATABASE.get_or_init(TimeZoneDatabase::bundled);
            let mut names = std::collections::BTreeSet::from(["UTC".to_owned()]);
            for name in database.available() {
                if let Ok(zone) = database.get(name.as_str()) {
                    let zone = resolve_legacy_rules(database, zone);
                    if let Some(primary) = zone.primary_iana_name() {
                        names.insert(primary.to_owned());
                    }
                }
            }
            names.into_iter().collect()
        });
        names.iter().map(String::as_str).collect()
    }

    /// Timezone's historical offset, DST state and primary IANA identifier.
    /// The requested identifier is preserved separately for resolvedOptions.
    pub(in crate::runtime) fn offset_info(
        self,
        milliseconds: i64,
    ) -> Option<(i32, bool, Option<String>)> {
        if let ZoneId::Fixed(offset) = self.0 {
            return Some((offset, false, None));
        }
        let zone = self.0.named()?;
        let (ts, _) = provider_timestamp(i128::from(milliseconds) * 1_000_000)?;
        let info = zone.to_offset_info(ts);
        Some((
            info.offset().seconds(),
            info.dst().is_dst(),
            zone.primary_iana_name()
                .or_else(|| zone.iana_name())
                .map(str::to_owned),
        ))
    }
}

// The only values interned are names the bundled IANA provider recognizes.
// This finite database bounds the table independently of script allocations;
// aliases retain their own canonical casing, rather than arbitrary user text.
static DATABASE: OnceLock<TimeZoneDatabase> = OnceLock::new();
static ZONES: Mutex<Vec<ZoneEntry>> = Mutex::new(Vec::new());

struct ZoneEntry {
    identifier: String,
    rules: TimeZone,
}

/// Older TZDB releases carried standalone rules for legacy aliases (EST,
/// CST6CDT, etc.) instead of their current backward links. The existing
/// CLDR alias data supplies those links. Only resolve unqualified obsolete
/// provider primaries: geographic zones must retain the provider's ECMA-402
/// country/historical identity, even when CLDR shares their localization key.
fn resolve_legacy_rules(database: &TimeZoneDatabase, zone: TimeZone) -> TimeZone {
    let Some(name) = zone.iana_name() else {
        return zone;
    };
    if name.contains('/') || name == "UTC" || zone.primary_iana_name() != Some(name) {
        return zone;
    }
    let target = include_str!("../intl/date_zone_aliases.tsv")
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .find_map(|(alias, target)| (alias == name && target != "Etc/Unknown").then_some(target));
    target
        .and_then(|target| database.get(target).ok())
        .unwrap_or(zone)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Disambiguation {
    Compatible,
    Earlier,
    Later,
    Reject,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WallOffsets {
    Unique(i32),
    Gap { before: i32, after: i32 },
    Fold { before: i32, after: i32 },
}

impl WallOffsets {
    /// The offsets of actual matching instants, earliest first. A gap has
    /// no such instant, although disambiguation can still choose a side.
    pub(super) fn possible(self) -> [Option<i32>; 2] {
        match self {
            Self::Unique(offset) => [Some(offset), None],
            Self::Fold { before, after } => [Some(before), Some(after)],
            Self::Gap { .. } => [None, None],
        }
    }

    fn choose(self, disambiguation: Disambiguation) -> Option<i32> {
        use Disambiguation::{Compatible, Earlier, Later, Reject};
        match (self, disambiguation) {
            (Self::Unique(offset), _) => Some(offset),
            (_, Reject) => None,
            (Self::Fold { before, .. }, Compatible | Earlier) => Some(before),
            (Self::Fold { after, .. }, Later) => Some(after),
            (Self::Gap { before, .. }, Compatible | Later) => Some(before),
            (Self::Gap { after, .. }, Earlier) => Some(after),
        }
    }
}

/// The whole-minute numeric timezone identifier grammar (no seconds,
/// fractions, Unicode minus sign or Z). Normalize negative zero to +00:00.
pub(super) fn parse_fixed_identifier(text: &str) -> Option<i32> {
    let (nanos, subminute) = super::parse::parse_offset_string(text)?;
    if subminute {
        return None;
    }
    i32::try_from(nanos / NANOS_PER_SECOND).ok()
}

impl ZoneId {
    pub(super) fn parse_identifier(text: &str) -> Option<Self> {
        if let Some(offset) = parse_fixed_identifier(text) {
            return Some(Self::Fixed(offset));
        }
        if !text.is_ascii() || text.is_empty() {
            return None;
        }
        let db = DATABASE.get_or_init(TimeZoneDatabase::bundled);
        let zone = db.get(text).ok()?;
        let name = zone.iana_name()?;
        let mut zones = ZONES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(index) = zones.iter().position(|entry| entry.identifier == name) {
            return Some(Self::Named(u16::try_from(index).ok()?));
        }
        let index = u16::try_from(zones.len()).ok()?;
        zones.push(ZoneEntry {
            identifier: name.to_owned(),
            rules: resolve_legacy_rules(db, zone),
        });
        Some(Self::Named(index))
    }

    fn named(self) -> Option<TimeZone> {
        let Self::Named(index) = self else {
            return None;
        };
        ZONES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(usize::from(index))
            .map(|entry| entry.rules.clone())
    }

    pub(super) fn name(self) -> Option<String> {
        match self {
            Self::Fixed(offset) => Some(offset_text(i128::from(offset) * NANOS_PER_SECOND, true)),
            Self::Named(index) => ZONES
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(usize::from(index))
                .map(|entry| entry.identifier.clone()),
        }
    }

    pub(super) fn equivalent(self, other: Self) -> bool {
        match (self, other) {
            (Self::Fixed(a), Self::Fixed(b)) => a == b,
            (Self::Named(_), Self::Named(_)) => {
                let (Some(a), Some(b)) = (self.named(), other.named()) else {
                    return false;
                };
                a.primary_iana_name().or_else(|| a.iana_name())
                    == b.primary_iana_name().or_else(|| b.iana_name())
            }
            _ => false,
        }
    }

    /// Offset seconds at one absolute instant, never wrapping around a day.
    pub(super) fn offset(self, nanos: i128) -> Option<i32> {
        if let Self::Fixed(offset) = self {
            return Some(offset);
        }
        let (ts, _) = provider_timestamp(nanos)?;
        Some(self.named()?.to_offset(ts).seconds())
    }

    pub(super) fn offset_nanos(self, nanos: i128) -> Option<i128> {
        Some(i128::from(self.offset(nanos)?) * NANOS_PER_SECOND)
    }

    pub(super) fn local_datetime(self, nanos: i128) -> Option<IsoDateTime> {
        Some(datetime_from_epoch_nanos(
            nanos.checked_add(self.offset_nanos(nanos)?)?,
        ))
    }

    pub(super) fn wall_offsets(self, datetime: IsoDateTime) -> Option<WallOffsets> {
        if let Self::Fixed(offset) = self {
            return Some(WallOffsets::Unique(offset));
        }
        let dt = provider_datetime(datetime)?;
        let offset = self.named()?.to_ambiguous_timestamp(dt).offset();
        Some(match offset {
            AmbiguousOffset::Unambiguous { offset } => WallOffsets::Unique(offset.seconds()),
            AmbiguousOffset::Gap { before, after } => WallOffsets::Gap {
                before: before.seconds(),
                after: after.seconds(),
            },
            AmbiguousOffset::Fold { before, after } => WallOffsets::Fold {
                before: before.seconds(),
                after: after.seconds(),
            },
        })
    }

    pub(super) fn resolve(self, datetime: IsoDateTime, choice: Disambiguation) -> Option<i128> {
        let wall = self.wall_offsets(datetime)?;
        let local = datetime_epoch_nanos(datetime);
        if wall
            .possible()
            .into_iter()
            .flatten()
            .any(|offset| !instant_within_limits(local - i128::from(offset) * NANOS_PER_SECOND))
        {
            return None;
        }
        let offset = wall.choose(choice)?;
        let result = local - i128::from(offset) * NANOS_PER_SECOND;
        instant_within_limits(result).then_some(result)
    }

    /// The first actual instant of a local date. Midnight during a gap is
    /// not merely shifted by its gap's length: the first instant is the
    /// transition itself, potentially even the next date (a skipped day).
    pub(super) fn start_of_day(self, date: IsoDate) -> Option<i128> {
        let dt = IsoDateTime {
            date,
            time: MIDNIGHT,
        };
        let local = datetime_epoch_nanos(dt);
        let result = match self.wall_offsets(dt)? {
            WallOffsets::Unique(_) | WallOffsets::Fold { .. } => {
                self.resolve(dt, Disambiguation::Compatible)
            }
            WallOffsets::Gap { after, .. } => {
                let lower = local - i128::from(after) * NANOS_PER_SECOND;
                self.transition(lower - 1, true)
            }
        }?;
        instant_within_limits(result).then_some(result)
    }

    /// First strict next/previous UTC-offset transition. Abbreviation-only
    /// IANA records are not transitions of a Temporal time zone.
    pub(super) fn transition(self, nanos: i128, next: bool) -> Option<i128> {
        let zone = self.named()?;
        let dt = datetime_from_epoch_nanos(nanos);
        let (ts, shift) = provider_timestamp(nanos)?;
        let mut transitions: Box<dyn Iterator<Item = _>> = if next {
            Box::new(zone.following(ts))
        } else {
            Box::new(zone.preceding(ts))
        };
        let transition = transitions.find(|transition| {
            let ts = transition.timestamp();
            let Some(before) = Timestamp::from_nanosecond(ts.as_nanosecond() - 1).ok() else {
                return false;
            };
            zone.to_offset(before) != zone.to_offset(ts)
        })?;
        let t = transition.timestamp().as_nanosecond();
        // For far-future input, POSIX tail rules recur on the Gregorian
        // 400-year cycle. Only tail transitions are shifted back. If the
        // preceding transition is a real historical record, keep its date.
        // The pre-first-transition offset in the far past has no recurrence.
        let year = datetime_from_epoch_nanos(t).date.year;
        if dt.date.year > 9000 && year >= 9000 {
            Some(t + shift)
        } else {
            Some(t)
        }
    }
}

/// `TZif`'s future POSIX rule is Gregorian and repeats every 400 years.
/// Jiff's absolute timestamp type has a narrower range than Temporal. For
/// dates beyond that provider range, query an equivalent Gregorian year
/// deep in the recurring rule tail (or before all recorded transitions).
/// Only the timezone rule is queried there; the JS epoch stays exact i128.
fn provider_year(year: i32) -> i32 {
    match year {
        y if y > 9000 => 9200 + y.rem_euclid(400),
        y if y < -9000 => -9200 + y.rem_euclid(400),
        y => y,
    }
}

fn provider_datetime(mut datetime: IsoDateTime) -> Option<DateTime> {
    datetime.date.year = provider_year(datetime.date.year);
    let IsoDateTime { date, time } = datetime;
    let subsec = i32::from(time.millisecond) * 1_000_000
        + i32::from(time.microsecond) * 1000
        + i32::from(time.nanosecond);
    DateTime::new(
        i16::try_from(date.year).ok()?,
        i8::try_from(date.month).ok()?,
        i8::try_from(date.day).ok()?,
        i8::try_from(time.hour).ok()?,
        i8::try_from(time.minute).ok()?,
        i8::try_from(time.second).ok()?,
        subsec,
    )
    .ok()
}

fn provider_timestamp(nanos: i128) -> Option<(Timestamp, i128)> {
    let mut datetime = datetime_from_epoch_nanos(nanos);
    datetime.date.year = provider_year(datetime.date.year);
    let mapped = datetime_epoch_nanos(datetime);
    Some((Timestamp::from_nanosecond(mapped).ok()?, nanos - mapped))
}

/// Format an offset in nanoseconds, with minute precision for `ZonedDateTime`
/// strings or exact seconds/fraction for the offset getter. Round to the
/// nearest minute, ties away from zero, only for string minute display.
pub(super) fn offset_text(nanos: i128, exact: bool) -> String {
    let nanos = if exact {
        nanos
    } else {
        round_offset_minute(nanos)
    };
    let sign = if nanos < 0 { '-' } else { '+' };
    let abs = nanos.unsigned_abs();
    let seconds = abs / 1_000_000_000;
    let fraction = abs % 1_000_000_000;
    let base = format!("{sign}{:02}:{:02}", seconds / 3600, seconds / 60 % 60);
    if exact && (seconds % 60 != 0 || fraction != 0) {
        let text = format!("{base}:{:02}", seconds % 60);
        if fraction != 0 {
            let fraction = format!("{fraction:09}");
            return format!("{text}.{}", fraction.trim_end_matches('0'));
        }
        return text;
    }
    base
}

pub(super) fn round_offset_minute(nanos: i128) -> i128 {
    const MINUTE: i128 = 60 * NANOS_PER_SECOND;
    nanos.signum() * ((nanos.abs() + MINUTE / 2) / MINUTE) * MINUTE
}
