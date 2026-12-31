//! `Temporal.Now`: current instant and ISO wall time in an explicit timezone.
//! The embedding currently chooses UTC as the default timezone.

use super::time_zone::ZoneId;
use super::{Surface, TemporalKind, TemporalMethod, TemporalValue, argument, member};
use crate::JsError;
use crate::JsValue;
use crate::runtime::JsRuntime;
use render_dom::Dom;

/// The current time as epoch nanoseconds, from the system clock.
fn now_nanos() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| i128::try_from(elapsed.as_nanos()).unwrap_or(0))
}

impl JsRuntime {
    /// Absent zone uses the embedding's existing UTC default. Explicit
    /// timezone identifiers and `ZonedDateTime` objects use real timezone rules.
    fn now_zone(&mut self, value: &JsValue) -> Result<ZoneId, JsError> {
        if matches!(value, JsValue::Undefined) {
            ZoneId::parse_identifier("UTC")
                .ok_or_else(|| self.range_error("UTC timezone unavailable"))
        } else {
            self.to_temporal_zone(value)
        }
    }

    /// The `Temporal.Now` functions, dispatched by name.
    pub(super) fn now_native(
        &mut self,
        _dom: &mut Dom,
        method: TemporalMethod,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let nanos = now_nanos();
        let zone = argument(arguments, 0);
        match method {
            TemporalMethod::NowInstant => {
                self.temporal_instance(TemporalKind::Instant, TemporalValue::Instant(nanos))
            }
            TemporalMethod::NowTimeZoneId => Ok(JsValue::String(("UTC".to_owned()).into())),
            TemporalMethod::NowZonedDateTimeIso => {
                let zone = self.now_zone(&zone)?;
                self.zoned_value(nanos, zone)
            }
            TemporalMethod::NowPlainDateIso
            | TemporalMethod::NowPlainTimeIso
            | TemporalMethod::NowPlainDateTimeIso => {
                let zone = self.now_zone(&zone)?;
                let datetime = zone
                    .local_datetime(nanos)
                    .ok_or_else(|| self.range_error("cannot resolve current timezone"))?;
                match method {
                    TemporalMethod::NowPlainDateIso => self.plain_date_value(datetime.date),
                    TemporalMethod::NowPlainTimeIso => self.temporal_instance(
                        TemporalKind::PlainTime,
                        TemporalValue::PlainTime(datetime.time),
                    ),
                    _ => self.plain_date_time_value(datetime),
                }
            }
            _ => Err(JsError::type_error("unsupported Temporal.Now member")),
        }
    }
}

/// The functions of `Temporal.Now`, installed on the `Now` namespace object.
pub(super) const SURFACE: Surface = Surface {
    constructor_length: None,
    statics: &[],
    methods: &[
        member("instant", TemporalMethod::NowInstant, 0),
        member("plainDateISO", TemporalMethod::NowPlainDateIso, 0),
        member("plainDateTimeISO", TemporalMethod::NowPlainDateTimeIso, 0),
        member("plainTimeISO", TemporalMethod::NowPlainTimeIso, 0),
        member("timeZoneId", TemporalMethod::NowTimeZoneId, 0),
        member("zonedDateTimeISO", TemporalMethod::NowZonedDateTimeIso, 0),
    ],
    getters: &[],
};
