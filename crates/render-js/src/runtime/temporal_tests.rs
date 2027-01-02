//! The `Temporal` namespace and its ISO-calendar classes, exercised
//! through script. Each assertion is a JavaScript expression whose string value
//! is compared with the expected text.

use crate::JsRuntime;
use render_html::parse_document;

/// Evaluate `source` in a fresh page and return the completion value as text.
fn ok(source: &str) -> String {
    let mut dom = parse_document("<!doctype html><html><body></body></html>").dom;
    let mut runtime = JsRuntime::new(&dom);
    runtime
        .execute(&mut dom, source)
        .map(|outcome| outcome.value.to_js_string().to_lossy())
        .unwrap_or_else(|error| panic!("{source}\n=> {error}"))
}

/// Evaluate `source`, which must throw an error named `name`, and return that name.
fn throws(source: &str) -> String {
    let mut dom = parse_document("<!doctype html><html><body></body></html>").dom;
    let mut runtime = JsRuntime::new(&dom);
    let wrapped =
        format!("var r; try {{ {source}; r = 'no error'; }} catch (e) {{ r = e.name; }} r");
    runtime
        .execute(&mut dom, &wrapped)
        .map(|outcome| outcome.value.to_js_string().to_lossy())
        .unwrap_or_else(|error| panic!("{source}\n=> {error}"))
}

#[test]
fn namespace_and_duration_constructor_have_the_specified_shape() {
    assert_eq!(
        ok(
            "[typeof Temporal, String(Temporal), typeof Temporal.Duration, Temporal.Duration.length, Temporal.Duration.from.length, Temporal.Duration.compare.length, Temporal.Duration.name].join()"
        ),
        "object,[object Temporal],function,0,1,2,Duration"
    );
    assert_eq!(
        ok(
            "var d = Object.getOwnPropertyDescriptor(Temporal, 'Duration'); [d.writable, d.enumerable, d.configurable].join()"
        ),
        "true,false,true"
    );
    assert_eq!(
        ok("Object.prototype.toString.call(Temporal.Duration.prototype)"),
        "[object Temporal.Duration]"
    );
}

#[test]
fn constructor_stores_fields_and_formats_them_as_iso_text() {
    assert_eq!(
        ok("new Temporal.Duration(1, 2, 3, 4, 5, 6, 7, 8, 9, 10).toString()"),
        "P1Y2M3W4DT5H6M7.00800901S"
    );
    assert_eq!(ok("new Temporal.Duration().toString()"), "PT0S");
    assert_eq!(
        ok("new Temporal.Duration(-1, 0, 0, 0, 0, 0, 0, 0, 0, 0).sign"),
        "-1"
    );
    assert_eq!(throws("new Temporal.Duration(1.5)"), "RangeError");
    assert_eq!(throws("new Temporal.Duration(1, -1)"), "RangeError");
    assert_eq!(throws("Temporal.Duration(1)"), "TypeError");
}

#[test]
fn from_reads_strings_and_property_bags_in_specified_order() {
    assert_eq!(
        ok("Temporal.Duration.from('P1Y2M3W4DT5H6M7.5S').toString()"),
        "P1Y2M3W4DT5H6M7.5S"
    );
    assert_eq!(ok("Temporal.Duration.from('PT1.5H').toString()"), "PT1H30M");
    assert_eq!(
        ok(
            "var log = []; var bag = { get days() { log.push('days'); return 1; }, get years() { log.push('years'); return 2; }, get hours() { log.push('hours'); return undefined; } }; Temporal.Duration.from(bag); log.join()"
        ),
        "days,hours,years"
    );
    assert_eq!(throws("Temporal.Duration.from({})"), "TypeError");
    assert_eq!(throws("Temporal.Duration.from(5)"), "TypeError");
    assert_eq!(throws("Temporal.Duration.from('P')"), "RangeError");
}

#[test]
fn arithmetic_balances_time_and_refuses_calendar_units_without_relative_to() {
    assert_eq!(
        ok("Temporal.Duration.from({ hours: 1, minutes: 45 }).add({ minutes: 30 }).toString()"),
        "PT2H15M"
    );
    assert_eq!(
        ok("Temporal.Duration.from({ days: 2 }).add({ hours: 5 }).toString()"),
        "P2DT5H"
    );
    assert_eq!(
        ok("Temporal.Duration.from({ hours: -60 }).add({ days: -1 }).toString()"),
        "-P3DT12H"
    );
    assert_eq!(
        throws("Temporal.Duration.from({ years: 1 }).add({ days: 1 })"),
        "RangeError"
    );
    assert_eq!(
        throws("Temporal.Duration.from({ years: 1 }).add({})"),
        "TypeError"
    );
    assert_eq!(
        ok("Temporal.Duration.compare({ hours: 1 }, { minutes: 61 })"),
        "-1"
    );
}

#[test]
fn round_and_total_respect_the_unit_and_the_rounding_mode() {
    assert_eq!(
        ok(
            "Temporal.Duration.from({ seconds: 90, milliseconds: 500 }).round({ smallestUnit: 'minute' }).toString()"
        ),
        "PT2M"
    );
    assert_eq!(
        ok(
            "Temporal.Duration.from({ seconds: 90 }).round({ smallestUnit: 'minute', roundingMode: 'floor' }).toString()"
        ),
        "PT1M"
    );
    assert_eq!(
        ok("Temporal.Duration.from({ hours: 36 }).total({ unit: 'days' })"),
        "1.5"
    );
    assert_eq!(
        ok("Temporal.Duration.from({ minutes: 3 }).total('seconds')"),
        "180"
    );
    assert_eq!(
        throws("Temporal.Duration.from({ seconds: 1 }).round({})"),
        "RangeError"
    );
}

#[test]
fn duration_total_counts_actual_calendar_intervals() {
    assert_eq!(
        ok(
            "new Temporal.PlainDate(2019,1,1).until(new Temporal.PlainDate(2020,7,2)).total({unit:'years',relativeTo:'2019-01-01'})"
        ),
        "1.5"
    );
    assert_eq!(
        ok("new Temporal.Duration(0,0,0,45).total({unit:'months',relativeTo:'2019-01-01'})"),
        "1.5"
    );
    assert_eq!(
        ok("new Temporal.Duration(0,0,0,-45).total({unit:'months',relativeTo:'2019-03-15'})"),
        "-1.5483870967741935"
    );
    assert_eq!(
        ok("new Temporal.Duration(0,0,0,0,1080).total({unit:'months',relativeTo:'2019-01-01'})"),
        "1.5"
    );
}

#[test]
fn instant_converts_epoch_units_and_formats_utc_text() {
    assert_eq!(
        ok(
            "[Temporal.Instant.fromEpochMilliseconds(1).epochNanoseconds, new Temporal.Instant(-1n).toString(), Temporal.Instant.from('1970-01-01T01:00:00+01:00').epochNanoseconds].join()"
        ),
        "1000000,1969-12-31T23:59:59.999999999Z,0"
    );
    assert_eq!(
        ok("Temporal.Instant.from('1970-01-01T00:00:01.5Z').toString({ smallestUnit: 'second' })"),
        "1970-01-01T00:00:01Z"
    );
    assert_eq!(throws("new Temporal.Instant(1)"), "TypeError");
    assert_eq!(
        throws("Temporal.Instant.from('2020-02-30T00:00Z')"),
        "RangeError"
    );
    assert_eq!(
        ok(
            "Temporal.Instant.fromEpochNanoseconds(0n).add({ hours: 2 }).since(Temporal.Instant.fromEpochNanoseconds(0n)).toString()"
        ),
        "PT7200S"
    );
    assert_eq!(
        throws("Temporal.Instant.from('1970-01-01T00:00Z').toString({ smallestUnit: 'hour' })"),
        "RangeError"
    );
}

#[test]
fn plain_date_constrains_or_rejects_and_differences_by_days_by_default() {
    assert_eq!(
        ok("new Temporal.PlainDate(2020, 2, 29).toString()"),
        "2020-02-29"
    );
    assert_eq!(
        ok("Temporal.PlainDate.from({ year: 2020, month: 2, day: 31 }).toString()"),
        "2020-02-29"
    );
    assert_eq!(
        throws(
            "Temporal.PlainDate.from({ year: 2020, month: 2, day: 31 }, { overflow: 'reject' })"
        ),
        "RangeError"
    );
    assert_eq!(
        throws("Temporal.PlainDate.from('2020-02-30')"),
        "RangeError"
    );
    assert_eq!(
        ok("new Temporal.PlainDate(2020, 1, 31).add({ months: 1 }).toString()"),
        "2020-02-29"
    );
    assert_eq!(
        ok(
            "new Temporal.PlainDate(2020, 1, 1).until(new Temporal.PlainDate(2021, 1, 1)).toString()"
        ),
        "P366D"
    );
    assert_eq!(
        ok(
            "new Temporal.PlainDate(2020, 1, 1).until(new Temporal.PlainDate(2021, 1, 1), { largestUnit: 'years' }).toString()"
        ),
        "P1Y"
    );
    assert_eq!(
        ok("Temporal.PlainDate.compare('2020-01-01', '2020-01-02')"),
        "-1"
    );
}

#[test]
fn plain_time_wraps_at_midnight_and_reads_fractional_seconds() {
    assert_eq!(ok("new Temporal.PlainTime(12, 34).toString()"), "12:34:00");
    assert_eq!(
        ok("Temporal.PlainTime.from('12:34:56.5').millisecond"),
        "500"
    );
    assert_eq!(
        ok("new Temporal.PlainTime(23, 0).add({ hours: 2 }).toString()"),
        "01:00:00"
    );
    assert_eq!(
        ok("new Temporal.PlainTime(23, 59, 59, 999).round({ smallestUnit: 'second' }).toString()"),
        "00:00:00"
    );
    assert_eq!(throws("new Temporal.PlainTime(25)"), "RangeError");
    assert_eq!(throws("Temporal.PlainTime.from('2021-12')"), "RangeError");
}

#[test]
fn plain_date_time_adds_carries_days_and_rounds_to_a_day() {
    assert_eq!(
        ok("new Temporal.PlainDateTime(2020, 1, 1, 12, 0).toString()"),
        "2020-01-01T12:00:00"
    );
    assert_eq!(
        ok("new Temporal.PlainDateTime(2020, 1, 1, 12, 0).add({ days: 1, hours: 13 }).toString()"),
        "2020-01-03T01:00:00"
    );
    assert_eq!(
        ok("new Temporal.PlainDateTime(2020, 1, 1, 12).round({ smallestUnit: 'day' }).toString()"),
        "2020-01-02T00:00:00"
    );
    assert_eq!(
        ok(
            "new Temporal.PlainDateTime(2020, 1, 1).until(new Temporal.PlainDateTime(2020, 1, 2, 12)).toString()"
        ),
        "P1DT12H"
    );
    assert_eq!(
        throws("new Temporal.PlainDateTime(2020, 1, 1).round({ smallestUnit: 'year' })"),
        "RangeError"
    );
}

#[test]
fn plain_year_month_and_month_day_keep_their_reference_days() {
    assert_eq!(
        ok("new Temporal.PlainYearMonth(2020, 5).toString()"),
        "2020-05"
    );
    assert_eq!(
        ok("new Temporal.PlainYearMonth(2020, 5).add({ months: 8 }).toString()"),
        "2021-01"
    );
    assert_eq!(
        ok("new Temporal.PlainYearMonth(2020, 5).toPlainDate({ day: 15 }).toString()"),
        "2020-05-15"
    );
    assert_eq!(
        ok("Temporal.PlainYearMonth.from('2020-05-15').toString()"),
        "2020-05"
    );
    assert_eq!(ok("new Temporal.PlainMonthDay(2, 29).toString()"), "02-29");
    // Current ECMA TemporalMonthDayToString omits the two leading
    // hyphens for ISO calendarName=auto/never. Legacy input remains valid.
    assert_eq!(
        ok("Temporal.PlainMonthDay.from('--02-29').toString()"),
        "02-29"
    );
    assert_eq!(
        ok("new Temporal.PlainMonthDay(2, 29).toString({ calendarName: 'always' })"),
        "1972-02-29[u-ca=iso8601]"
    );
    assert_eq!(
        ok("new Temporal.PlainMonthDay(2, 29).toPlainDate({ year: 2021 }).toString()"),
        "2021-02-28"
    );
    assert_eq!(
        throws("Temporal.PlainMonthDay.from('--02-30')"),
        "RangeError"
    );
}

#[test]
fn now_reports_the_current_instant_and_the_utc_zone() {
    assert_eq!(
        ok(
            "[typeof Temporal.Now.instant().epochNanoseconds, Temporal.Now.timeZoneId(), Temporal.Now.plainDateISO().calendarId].join()"
        ),
        "bigint,UTC,iso8601"
    );
    // Explicit named zones are now supported by the bundled IANA data.
    assert_eq!(
        ok("Temporal.Now.zonedDateTimeISO('Europe/Paris').timeZoneId"),
        "Europe/Paris"
    );
    assert_eq!(
        ok("Temporal.Now.plainDateISO('Europe/Paris').calendarId"),
        "iso8601"
    );
    assert_eq!(
        throws("Temporal.Now.plainDateISO('Invalid/Zone')"),
        "RangeError"
    );
}

#[test]
fn value_of_throws_and_getters_are_accessors_on_the_prototype() {
    assert_eq!(
        throws("Temporal.Duration.from({ days: 1 }).valueOf()"),
        "TypeError"
    );
    assert_eq!(
        ok(
            "var d = Object.getOwnPropertyDescriptor(Temporal.Duration.prototype, 'hours'); [typeof d.get, d.set === undefined, d.get.name].join()"
        ),
        "function,true,get hours"
    );
    assert_eq!(ok("Temporal.Duration.from({ hours: 2 }).blank"), "false");
    assert_eq!(ok("new Temporal.Duration().blank"), "true");
}

#[test]
fn zoned_date_time_fixed_offsets_preserve_full_epoch_range_and_nanoseconds() {
    assert_eq!(
        ok(
            "var a=new Temporal.ZonedDateTime(-1n,'+0530');[a.toString(),a.epochMilliseconds,a.offsetNanoseconds,a.timeZoneId,a.toInstant().epochNanoseconds].join('|')"
        ),
        "1970-01-01T05:29:59.999999999+05:30[+05:30]|-1|19800000000000|+05:30|-1"
    );
    assert_eq!(
        ok("new Temporal.ZonedDateTime(8640000000000000000000n,'UTC').toString()"),
        "+275760-09-13T00:00:00+00:00[UTC]"
    );
    assert_eq!(
        throws("new Temporal.ZonedDateTime(-(2n**127n),'UTC')"),
        "RangeError"
    );
    assert_eq!(
        throws("new Temporal.ZonedDateTime(0n,'+01:00:00')"),
        "RangeError"
    );
    assert_eq!(
        ok("new Temporal.ZonedDateTime(0n,'UTC','hebrew').toString()"),
        "1970-01-01T00:00:00+00:00[UTC][u-ca=hebrew]"
    );
}

#[test]
fn zoned_date_time_real_iana_gap_fold_and_day_lengths() {
    assert_eq!(
        ok(
            r"var b={year:2024,month:3,day:10,hour:2,minute:30,timeZone:'America/New_York'};
            var a=Temporal.ZonedDateTime.from(b,{disambiguation:'earlier'});
            var c=Temporal.ZonedDateTime.from(b,{disambiguation:'later'});
            [a.toString(),c.toString(),c.hoursInDay,c.epochNanoseconds-a.epochNanoseconds].join('|')"
        ),
        "2024-03-10T01:30:00-05:00[America/New_York]|2024-03-10T03:30:00-04:00[America/New_York]|23|3600000000000"
    );
    assert_eq!(
        ok(
            r"var b={year:2024,month:11,day:3,hour:1,minute:30,timeZone:'America/New_York'};
            [Temporal.ZonedDateTime.from(b,{disambiguation:'earlier'}).toString(),
             Temporal.ZonedDateTime.from(b,{disambiguation:'later'}).toString(),
             Temporal.ZonedDateTime.from(b).hoursInDay].join('|')"
        ),
        "2024-11-03T01:30:00-04:00[America/New_York]|2024-11-03T01:30:00-05:00[America/New_York]|25"
    );
    assert_eq!(
        throws(
            "Temporal.ZonedDateTime.from({year:2024,month:3,day:10,hour:2,timeZone:'America/New_York'},{disambiguation:'reject'})"
        ),
        "RangeError"
    );
    assert_eq!(
        ok("Temporal.ZonedDateTime.from('2011-12-30[Pacific/Apia]').toString()"),
        "2011-12-31T00:00:00+14:00[Pacific/Apia]"
    );
}

#[test]
fn zoned_date_time_iana_case_alias_and_calendar_vs_clock_arithmetic() {
    assert_eq!(
        ok(
            r"var z=Temporal.ZonedDateTime.from('2024-03-09T12:00[america/new_york]');
            [z.timeZoneId,z.add({days:1}).toString(),z.add({hours:24}).toString(),
            z.until(z.add({days:1}),{largestUnit:'day'}).toString(),
            z.until(z.add({days:1})).toString(),
            z.getTimeZoneTransition('next').toString()].join('|')"
        ),
        "America/New_York|2024-03-10T12:00:00-04:00[America/New_York]|2024-03-10T13:00:00-04:00[America/New_York]|P1D|PT23H|2024-03-10T03:00:00-04:00[America/New_York]"
    );
    assert_eq!(
        ok(r"var a=new Temporal.ZonedDateTime(0n,'Asia/Calcutta');
            var b=new Temporal.ZonedDateTime(0n,'Asia/Kolkata');
            [a.timeZoneId,b.timeZoneId,a.equals(b),a.offset,a.withTimeZone('Asia/Kathmandu').offset].join('|')"),
        "Asia/Calcutta|Asia/Kolkata|true|+05:30|+05:30"
    );
}

#[test]
fn zoned_date_time_from_option_order_and_offset_behavior() {
    assert_eq!(
        ok(
            r"var log=[]; var item={year:2024,month:11,day:3,timeZone:'America/New_York',
            get hour(){log.push('hour');return 1;},get minute(){log.push('minute');return 30;},
            get offset(){log.push('offset');return '-05:00';}};
            var opts={get disambiguation(){log.push('disambiguation');return 'earlier';},
            get offset(){log.push('offsetOption');return 'reject';},get overflow(){log.push('overflow');return 'constrain';}};
            var z=Temporal.ZonedDateTime.from(item,opts);[z.offset,log.join(',')].join('|')"
        ),
        "-05:00|hour,minute,offset,disambiguation,offsetOption,overflow"
    );
    assert_eq!(
        ok(
            "Temporal.ZonedDateTime.from('2024-11-03T01:30-07:00[America/New_York]',{offset:'use'}).toString()"
        ),
        "2024-11-03T03:30:00-05:00[America/New_York]"
    );
    assert_eq!(
        throws("Temporal.ZonedDateTime.from('2024-11-03T01:30-07:00[America/New_York]')"),
        "RangeError"
    );
    assert_eq!(
        throws(
            "Object.getOwnPropertyDescriptor(Temporal.ZonedDateTime.prototype,'year').get.call({})"
        ),
        "TypeError"
    );
}

#[test]
fn zoned_date_time_cross_class_conversions_use_real_wall_time() {
    assert_eq!(
        ok(
            "var i=Temporal.Instant.from('2024-03-10T07:30Z');[i.toString({timeZone:'America/New_York'}),i.toZonedDateTimeISO('America/New_York').toString(),Temporal.PlainDateTime.from(i.toZonedDateTimeISO('America/New_York')).toString()].join('|')"
        ),
        "2024-03-10T03:30:00-04:00|2024-03-10T03:30:00-04:00[America/New_York]|2024-03-10T03:30:00"
    );
    assert_eq!(
        ok("Temporal.PlainDate.from('2011-12-30').toZonedDateTime('Pacific/Apia').toString()"),
        "2011-12-31T00:00:00+14:00[Pacific/Apia]"
    );
    assert_eq!(
        ok(
            "Temporal.PlainDateTime.from('2024-11-03T01:30').toZonedDateTime('America/New_York',{disambiguation:'later'}).offset"
        ),
        "-05:00"
    );
}

#[test]
fn plain_date_real_calendar_projection_and_civil_roundtrip() {
    assert_eq!(
        ok(r"
        const ids=['buddhist','chinese','coptic','dangi','ethioaa','ethiopic','gregory',
            'hebrew','indian','islamic-civil','islamic-tbla','islamic-umalqura','japanese','persian','roc'];
        ids.map(calendar=>{
            const d=new Temporal.PlainDate(2024,2,29,calendar);
            const e=Temporal.PlainDate.from({calendar,year:d.year,monthCode:d.monthCode,day:d.day});
            return [d.year,d.monthCode,d.day,d.era,e.equals(d)].join(':');
        }).join('|')
        "),
        "2567:M02:29:be:true|2024:M01:20::true|1740:M06:21:am:true|2024:M01:20::true|7516:M06:21:aa:true|2016:M06:21:am:true|2024:M02:29:ce:true|5784:M05L:20:am:true|1945:M12:10:shaka:true|1445:M08:19:ah:true|1445:M08:20:ah:true|1445:M08:19:ah:true|2024:M02:29:reiwa:true|1402:M12:10:ap:true|113:M02:29:roc:true"
    );
}

#[test]
fn plain_date_real_leap_month_arithmetic_and_calendar_identity() {
    assert_eq!(
        ok(r"
        const chinese=new Temporal.PlainDate(2023,3,23,'chinese');
        const next=chinese.add({years:1});
        const hebrew=Temporal.PlainDate.from({calendar:'hebrew',year:5784,monthCode:'M05L',day:12});
        const h=hebrew.add({years:1});
        const japanese=new Temporal.PlainDate(2019,4,30,'japanese').add({days:1});
        [chinese.monthCode,next.monthCode,hebrew.toString(),h.toString(),
          japanese.era,japanese.eraYear,Temporal.PlainDate.compare(chinese,chinese.withCalendar('iso8601')),
          chinese.equals(chinese.withCalendar('iso8601')),chinese.toString({calendarName:'critical'})].join('|')
        "),
        "M02L|M02|2024-02-21[u-ca=hebrew]|2025-03-12[u-ca=hebrew]|reiwa|1|0|false|2023-03-23[!u-ca=chinese]"
    );
    assert_eq!(
        throws("new Temporal.PlainDate(2023,3,23,'chinese').add({years:1},{overflow:'reject'})"),
        "RangeError"
    );
    assert_eq!(
        throws("new Temporal.PlainDate(2024,2,29,'islamic-rgsa')"),
        "RangeError"
    );
}

#[test]
fn plain_date_calendar_bag_field_order_and_missing_type_priority() {
    assert_eq!(
        ok(r"
        let reads=[];
        const f=new Proxy({calendar:'gregory',year:2024,month:2,day:29},{
          get(t,k,r){reads.push(k);return Reflect.get(t,k,r)}
        });
        let d=Temporal.PlainDate.from(f);
        reads.join('|')+';'+d.toString()
        "),
        "calendar|day|era|eraYear|month|monthCode|year;2024-02-29[u-ca=gregory]"
    );
    assert_eq!(
        throws("Temporal.PlainDate.from({calendar:'gregory',month:6,monthCode:'M05',day:1})"),
        "TypeError"
    );
    assert_eq!(
        throws(
            "Temporal.PlainDate.from({calendar:'gregory',year:2024,month:6,monthCode:'M05',day:1})"
        ),
        "RangeError"
    );
}

#[test]
fn plain_datetime_preserves_civil_calendar_with_real_arithmetic() {
    assert_eq!(
        ok(r"
        const date = Temporal.PlainDate.from({
            calendar:'hebrew', year:5784, monthCode:'M05L', day:12
        });
        const x = date.toPlainDateTime({hour:23,minute:45});
        const y = x.add({years:1,hours:2});
        [x.calendarId,x.year,x.month,x.monthCode,x.day,
         x.toPlainDate().equals(date),
         x.toPlainTime().toString(), y.toString(), y.calendarId,
         x.equals(x.withCalendar('iso8601')),
         Temporal.PlainDateTime.compare(x,x.withCalendar('iso8601'))].join('|')
        "),
        "hebrew|5784|6|M05L|12|true|23:45:00|2025-03-13T01:45:00[u-ca=hebrew]|hebrew|false|0"
    );
    assert_eq!(
        ok(
            "new Temporal.PlainDateTime(2019,1,31,12,0,0,0,0,0,'buddhist').add({months:2},{overflow:'reject'}).toString()"
        ),
        "2019-03-31T12:00:00[u-ca=buddhist]"
    );
    assert_eq!(
        throws(
            "new Temporal.PlainDateTime(2019,1,31,12,0,0,0,0,0,'buddhist').add({months:1},{overflow:'reject'})"
        ),
        "RangeError"
    );
    assert_eq!(
        ok(r"
        const before = Temporal.PlainDateTime.from({
          calendar:'japanese',era:'meiji',eraYear:5,month:12,day:31
        });
        const after = before.add({days:1});
        [before.era,before.eraYear,after.era,after.eraYear,after.toString()].join('|')
        "),
        "ce|1872|meiji|6|1873-01-01T00:00:00[u-ca=japanese]"
    );
}

#[test]
fn plain_datetime_reads_calendar_fields_in_temporal_order() {
    assert_eq!(
        ok(r"
        const reads=[];
        const fields=new Proxy({calendar:'gregory',year:2020,month:2,day:29,hour:23},{
            get(t,k,r){reads.push(k);return Reflect.get(t,k,r)}
        });
        const d=Temporal.PlainDateTime.from(fields);
        reads.join('|')+';'+d.add({hours:2}).toString()
        "),
        "calendar|day|era|eraYear|hour|microsecond|millisecond|minute|month|monthCode|nanosecond|second|year;2020-03-01T01:00:00[u-ca=gregory]"
    );
    assert_eq!(
        ok(
            "Temporal.PlainDateTime.from('2020-02-29T23:45:00[u-ca=buddhist]').withPlainTime('00:01').calendarId"
        ),
        "buddhist"
    );
}

#[test]
fn plain_datetime_difference_adjusts_opposing_clock_direction() {
    assert_eq!(
        ok(r"
        const a=Temporal.PlainDateTime.from('2026-01-06T11:02:00[u-ca=gregory]');
        const b=Temporal.PlainDateTime.from('2026-01-07T09:02:00[u-ca=gregory]');
        [a.until(b).toString(),b.until(a).toString(),a.since(b).toString()].join('|')
        "),
        "PT22H|-PT22H|-PT22H"
    );
}

#[test]
fn plain_date_time_locale_methods_use_intrinsic_calendar_formatter() {
    assert_eq!(
        ok(r"
        const dt=Temporal.PlainDateTime.from('2021-08-04T00:30:45.123456789');
        const options={timeZone:'Pacific/Apia',year:'numeric',month:'numeric',day:'numeric',
          hour:'numeric',minute:'numeric',second:'numeric',hourCycle:'h23'};
        [dt.toLocaleString('en-US', options),
         dt.toLocaleString('en-US',options)===new Intl.DateTimeFormat('en-US',options).format(dt),
         dt.toPlainDate().toLocaleString('en-US',{year:'numeric',month:'long',day:'numeric'})].join('|')
        "),
        "8/4/2021, 00:30:45|true|August 4, 2021"
    );
    assert_eq!(
        throws(
            "Temporal.PlainDateTime.from('2020-01-01T00:00[u-ca=hebrew]').toLocaleString('en-US')"
        ),
        "RangeError"
    );
}

#[test]
fn lunar_difference_preserves_unconstrained_anniversary_month_code() {
    assert_eq!(
        ok(r"
        const cal='chinese';
        const a=Temporal.PlainDate.from({calendar:cal,year:2001,monthCode:'M04L',day:1});
        const b=Temporal.PlainDate.from({calendar:cal,year:2002,monthCode:'M04',day:1});
        const c=Temporal.PlainDate.from({calendar:cal,year:2000,monthCode:'M04',day:1});
        [a.until(b,{largestUnit:'years'}).toString(),
         a.until(c,{largestUnit:'years'}).toString()].join('|')
        "),
        "P12M|-P1Y"
    );
}

#[test]
fn plain_calendar_constructors_and_methods_validate_argument_kinds_and_order() {
    for source in [
        "new Temporal.PlainDate(2024,1,1,'2024-01-01[u-ca=iso8601]')",
        "new Temporal.PlainDateTime(2024,1,1,0,0,0,0,0,0,'2024-01-01[u-ca=iso8601]')",
        "Temporal.PlainDate.from('2024-01-01T00:00Z',true)",
        "Temporal.PlainDateTime.from('2024-01-01T00:00Z',true)",
        "new Temporal.PlainDate(2024,1,1).with({day:0},true)",
        "new Temporal.PlainDateTime(2024,1,1).with({day:0},true)",
        "new Temporal.PlainDateTime(2024,1,1).round('year')",
    ] {
        assert_eq!(throws(source), "RangeError", "{source}");
    }
    assert_eq!(
        throws("new Temporal.PlainDate(2024,1,1).withCalendar()"),
        "TypeError"
    );
    assert_eq!(
        throws("new Temporal.PlainDateTime(2024,1,1).withCalendar()"),
        "TypeError"
    );
    assert_eq!(
        ok(r"
        const reads=[];
        const d={get year(){reads.push('year');return 2024},get month(){reads.push('month');return 1},get day(){reads.push('day');return 1}};
        try{Temporal.PlainDate.from(d,true)}catch(e){reads.push(e.name)}
        reads.join('|')
        "),
        "day|month|year|TypeError"
    );
}

#[test]
fn zoned_date_time_preserves_calendar_and_timezone_independently() {
    assert_eq!(
        ok(
            r"const z=Temporal.ZonedDateTime.from('2024-02-21T23:45:00+02:00[+02:00][u-ca=hebrew]');
        [z.calendarId,z.year,z.month,z.monthCode,z.day,z.daysInMonth,z.inLeapYear].join('|')"
        ),
        "hebrew|5784|6|M05L|12|30|true"
    );
    assert_eq!(
        ok(
            r"const z=Temporal.ZonedDateTime.from('2024-02-21T23:45:00+02:00[+02:00][u-ca=hebrew]');
        [z.with({day:20}).toString(),z.with({year:5785}).toString(),z.add({years:1}).toString(),z.subtract({months:2}).toString(),z.until(z.add({years:1,days:2,hours:3}),{largestUnit:'year'}).toString()].join('|')"
        ),
        "2024-02-29T23:45:00+02:00[+02:00][u-ca=hebrew]|2025-03-12T23:45:00+02:00[+02:00][u-ca=hebrew]|2025-03-12T23:45:00+02:00[+02:00][u-ca=hebrew]|2023-12-24T23:45:00+02:00[+02:00][u-ca=hebrew]|P1Y2DT3H"
    );
    assert_eq!(
        ok(
            r"const z=Temporal.ZonedDateTime.from('2024-02-21T23:45:00+02:00[+02:00][u-ca=hebrew]');
        [z.withCalendar('iso8601').toString(),z.withTimeZone('America/New_York').toString(),z.equals(z.withCalendar('iso8601')),z.toPlainDate().toString(),z.toPlainDateTime().toString(),Temporal.PlainDate.from(z).toString(),Temporal.PlainDateTime.from(z).toString()].join('|')"
        ),
        "2024-02-21T23:45:00+02:00[+02:00]|2024-02-21T16:45:00-05:00[America/New_York][u-ca=hebrew]|false|2024-02-21[u-ca=hebrew]|2024-02-21T23:45:00[u-ca=hebrew]|2024-02-21[u-ca=hebrew]|2024-02-21T23:45:00[u-ca=hebrew]"
    );
    assert_eq!(
        throws(
            "const z=Temporal.ZonedDateTime.from('2024-02-21T23:45:00+02:00[+02:00][u-ca=hebrew]'); z.until(z.withCalendar('iso8601'))"
        ),
        "RangeError"
    );
    assert_eq!(
        ok(
            r"const z=Temporal.ZonedDateTime.from('2024-03-09T23:30:00-05:00[America/New_York][u-ca=hebrew]');
        [z.add({days:1}).toString(),z.add({hours:24}).toString(),z.round('day').toString(),z.startOfDay().toString(),z.getTimeZoneTransition('next').toString()].join('|')"
        ),
        "2024-03-10T23:30:00-04:00[America/New_York][u-ca=hebrew]|2024-03-11T00:30:00-04:00[America/New_York][u-ca=hebrew]|2024-03-10T00:00:00-05:00[America/New_York][u-ca=hebrew]|2024-03-09T00:00:00-05:00[America/New_York][u-ca=hebrew]|2024-03-10T03:00:00-04:00[America/New_York][u-ca=hebrew]"
    );
    assert_eq!(
        ok(
            "Temporal.ZonedDateTime.from({calendar:'hebrew',year:5784,monthCode:'M05L',day:12,hour:23,minute:45,timeZone:'+02:00'}).toString()"
        ),
        "2024-02-21T23:45:00+02:00[+02:00][u-ca=hebrew]"
    );
    assert_eq!(
        ok(
            "Temporal.PlainDate.from('2024-02-21[u-ca=hebrew]').toZonedDateTime('+02:00').toString()"
        ),
        "2024-02-21T00:00:00+02:00[+02:00][u-ca=hebrew]"
    );
    assert_eq!(
        ok(
            "Temporal.PlainDateTime.from('2024-02-21T23:45[u-ca=hebrew]').toZonedDateTime('+02:00').toString()"
        ),
        "2024-02-21T23:45:00+02:00[+02:00][u-ca=hebrew]"
    );
}

#[test]
fn zoned_date_time_locale_string_uses_its_own_zone() {
    assert_eq!(
        ok("new Temporal.ZonedDateTime(0n,'+01:00').toLocaleString('en').includes('GMT+1')"),
        "true"
    );
    assert_eq!(
        ok(
            "new Temporal.ZonedDateTime(0n,'Europe/Vienna').toLocaleString('en-US',{timeZoneName:'long'}).includes('Central European Standard Time')"
        ),
        "true"
    );
    assert_eq!(
        ok(
            "Temporal.ZonedDateTime.from('2024-02-21T23:45:00+02:00[+02:00][u-ca=hebrew]').toLocaleString('en-US-u-ca-hebrew',{year:'numeric',month:'long',day:'numeric'})"
        ),
        "12 Adar I 5784"
    );
    assert_eq!(
        throws("new Temporal.ZonedDateTime(0n,'UTC','hebrew').toLocaleString('en-US')"),
        "RangeError"
    );
    assert_eq!(
        throws("new Temporal.ZonedDateTime(0n,'UTC').toLocaleString('en-US',{timeZone:'UTC'})"),
        "TypeError"
    );
    assert_eq!(
        throws("new Intl.DateTimeFormat().format(new Temporal.ZonedDateTime(0n,'UTC'))"),
        "TypeError"
    );
}

#[test]
fn calendar_year_month_and_month_day_use_civil_reference_dates() {
    // Pinned ICU calendar arithmetic is independently confirmed by Chromium
    // 159.0.8154.112, not by a second implementation of these same helpers.
    assert_eq!(
        ok("Temporal.PlainYearMonth.from('2024-03-20[u-ca=hebrew]').toString()"),
        "2024-03-11[u-ca=hebrew]"
    );
    assert_eq!(
        ok("Temporal.PlainMonthDay.from('2024-03-20[u-ca=hebrew]').toString()"),
        "1972-02-25[u-ca=hebrew]"
    );
    assert_eq!(
        ok("Temporal.PlainMonthDay.from({calendar:'hebrew',monthCode:'M05L',day:30}).toString()"),
        "1970-03-08[u-ca=hebrew]"
    );
    assert_eq!(
        throws("Temporal.PlainMonthDay.from({calendar:'hebrew',month:3,monthCode:'M03',day:20})"),
        "TypeError"
    );
    assert_eq!(
        ok("new Temporal.PlainYearMonth(-271821,4).toString()"),
        "-271821-04"
    );
    assert_eq!(
        ok(
            "Temporal.PlainYearMonth.compare(new Temporal.PlainYearMonth(2020,1,'iso8601',2),new Temporal.PlainYearMonth(2020,1,'iso8601',1))"
        ),
        "1"
    );
}

#[test]
fn zoned_date_time_legacy_alias_uses_current_geographic_rules() {
    assert_eq!(
        ok(
            r"var pairs=[['CST6CDT','America/Chicago'],['EST','America/Panama'],['MST','America/Phoenix'],['HST','Pacific/Honolulu']];
            pairs.every(([alias,primary])=>[1901,1942,1960,2024].every(year=>{
                var instant=Temporal.PlainDate.from({year,month:7,day:1}).toZonedDateTime('UTC');
                var a=instant.withTimeZone(alias),b=instant.withTimeZone(primary);
                return a.timeZoneId===alias&&a.equals(b)&&a.offsetNanoseconds===b.offsetNanoseconds;
            }))"
        ),
        "true"
    );
}

#[test]
fn zoned_date_time_rounds_repeated_midnight_to_first_day_start() {
    assert_eq!(
        ok(
            r"var z=Temporal.ZonedDateTime.from('2010-03-04T23:10:00+08:00[Antarctica/Casey]');
            [z.round({smallestUnit:'day',roundingMode:'floor'}).toString(),z.round('day').toString(),
            z.round({smallestUnit:'day',roundingMode:'ceil'}).toString()].join('|')"
        ),
        "2010-03-04T00:00:00+11:00[Antarctica/Casey]|2010-03-05T00:00:00+11:00[Antarctica/Casey]|2010-03-05T00:00:00+11:00[Antarctica/Casey]"
    );
}

#[test]
fn year_month_boundary_and_zoned_date_calendar_keep_independent_slots() {
    assert_eq!(
        ok(
            r"const z=Temporal.ZonedDateTime.from('2024-02-21T12:00[Asia/Tokyo][u-ca=hebrew]');
        [Temporal.PlainYearMonth.from(z).toString(),Temporal.PlainMonthDay.from(z).toString()].join('|')"
        ),
        "2024-02-10[u-ca=hebrew]|1970-02-18[u-ca=hebrew]"
    );
    assert_eq!(
        ok(
            r"const y=new Temporal.PlainYearMonth(2000,4,'gregory').with({year:-271821}); [y.year,y.month,y.era,y.eraYear].join('|')"
        ),
        "-271821|4|bce|271822"
    );
    assert_eq!(
        ok(r"Temporal.PlainYearMonth.from({calendar:'coptic',year:275471,month:6}).toString()"),
        "+275760-09-22[u-ca=coptic]"
    );
    assert_eq!(
        throws("Temporal.PlainDate.from({calendar:'coptic',year:275471,month:6,day:1})"),
        "RangeError"
    );
}

#[test]
fn date_time_range_shares_only_same_civil_day_and_preserves_seconds() {
    assert_eq!(
        ok(
            r"const a=Temporal.PlainDateTime.from('2026-10-07T09:12:08');const b=Temporal.PlainDateTime.from('2026-10-07T19:50:55');
        const f=new Intl.DateTimeFormat('en-US');const parts=f.formatRangeToParts(a,b);
        parts.filter(p=>p.type==='day'||p.type==='second'||p.type==='dayPeriod').map(p=>p.type+':'+p.value+':'+p.source).join('|')"
        ),
        "day:7:shared|second:08:startRange|dayPeriod:AM:startRange|second:55:endRange|dayPeriod:PM:endRange"
    );
    assert_eq!(
        ok(
            r"const a=Temporal.PlainDateTime.from('2026-10-07T09:12:08');const b=Temporal.PlainDateTime.from('2026-10-08T09:12:18');
        new Intl.DateTimeFormat('en-US').formatRangeToParts(a,b).filter(p=>p.type==='day').map(p=>p.value+':'+p.source).join('|')"
        ),
        "7:startRange|8:endRange"
    );
}

#[test]
fn instant_rounds_utc_day_divisors_and_ignores_calendar_annotations() {
    assert_eq!(
        ok(
            r"const i=Temporal.Instant.from('2026-06-14T17:32:10+02:00[!u-ca=hebrew]');
        [i.toString(),i.round({smallestUnit:'minute',roundingIncrement:1440}).toString(),i.round({smallestUnit:'second',roundingIncrement:864}).toString()].join('|')"
        ),
        "2026-06-14T15:32:10Z|2026-06-15T00:00:00Z|2026-06-14T15:36:00Z"
    );
    assert_eq!(
        throws("new Temporal.Instant(0n).round('day')"),
        "RangeError"
    );
    assert_eq!(
        ok(
            r"let log=[];let i=new Temporal.Instant(0n);try{i.toString({get smallestUnit(){log.push('unit');return 'year'},get timeZone(){log.push('zone');return undefined}})}catch(e){log.push(e.name)}log.join('|')"
        ),
        "unit|zone|RangeError"
    );
    assert_eq!(
        throws(
            "new Temporal.PlainDate(2026,6,14).toLocaleString('en-US',{dateStyle:'full',timeStyle:'short'})"
        ),
        "TypeError"
    );
}

#[test]
fn duration_serialization_carries_only_up_to_its_actual_largest_unit() {
    assert_eq!(
        ok(
            r"const a=Temporal.Duration.from({seconds:59,milliseconds:700});const b=Temporal.Duration.from({hours:-1,minutes:-59,seconds:-59,milliseconds:-100});
        [a.toString({fractionalSecondDigits:0,roundingMode:'ceil'}),b.toString({fractionalSecondDigits:0,roundingMode:'floor'}),
        Temporal.Duration.from({hours:37}).round({largestUnit:'auto'}).toString()].join('|')"
        ),
        "PT60S|-PT2H0S|PT37H"
    );
    assert_eq!(
        throws(
            "Temporal.Duration.from({seconds:Number.MAX_SAFE_INTEGER,milliseconds:500}).toString({smallestUnit:'second',roundingMode:'ceil'})"
        ),
        "RangeError"
    );
}

#[test]
fn duration_calendar_rounding_normalizes_actual_calendar_anchors() {
    assert_eq!(
        ok(r"const rel=Temporal.PlainDate.from('2023-01-01');
        [Temporal.Duration.from({days:31}).round({relativeTo:rel,largestUnit:'month',smallestUnit:'week',roundingMode:'ceil'}).toString(),
         Temporal.Duration.from({months:1,days:2}).round({relativeTo:rel,largestUnit:'week',smallestUnit:'week',roundingIncrement:9,roundingMode:'ceil'}).toString(),
         Temporal.Duration.from({days:46}).round({relativeTo:rel,smallestUnit:'month'}).toString()].join('|')"),
        "P1M|P9W|P2M"
    );
}

#[test]
fn duration_relative_to_preserves_real_civil_calendar() {
    assert_eq!(
        ok(
            r"const rel=Temporal.PlainDate.from('2024-02-21[u-ca=hebrew]');const d=Temporal.Duration.from({months:1});
        [d.total({relativeTo:rel,unit:'days'}),d.round({relativeTo:rel,largestUnit:'month',smallestUnit:'day'}).toString(),
        d.total({relativeTo:'2024-02-21[u-ca=hebrew]',unit:'days'})].join('|')"
        ),
        "30|P1M|30"
    );
}

#[test]
fn duration_locale_format_and_relative_zoned_day_use_actual_providers() {
    assert_eq!(
        ok(
            r"let d=Temporal.Duration.from({hours:2,minutes:35}); [d.toLocaleString('de',{style:'long'}),new Intl.DurationFormat('de',{style:'long'}).format(d)].join('|')"
        ),
        "2 Stunden, 35 Minuten|2 Stunden, 35 Minuten"
    );
    assert_eq!(
        ok(
            r"const z=Temporal.ZonedDateTime.from('2025-03-09T00:00[America/New_York]'); const d=Temporal.Duration.from({hours:14});
        [d.round({relativeTo:z,largestUnit:'day',smallestUnit:'hour',roundingIncrement:12,roundingMode:'ceil'}).toString(),z.until(z.add(d),{largestUnit:'day',smallestUnit:'hour',roundingIncrement:12,roundingMode:'ceil'}).toString()].join('|')"
        ),
        "P1DT12H|P1DT12H"
    );
    assert_eq!(
        throws(
            "new Temporal.Duration().round({relativeTo:new Temporal.ZonedDateTime(8640000000000000000000n,'UTC'),largestUnit:'day',smallestUnit:'minute'})"
        ),
        "RangeError"
    );
    assert_eq!(
        ok(
            "const z=new Temporal.ZonedDateTime(8640000000000000000000n,'UTC'); [new Temporal.Duration().round({relativeTo:z,largestUnit:'year'}).toString(),new Temporal.Duration().round({relativeTo:z,largestUnit:'year',smallestUnit:'nanosecond'}).toString()].join('|')"
        ),
        "PT0S|PT0S"
    );
}

#[test]
fn instant_and_plain_time_locale_methods_use_intrinsic_options() {
    assert_eq!(
        ok(
            r"const i=Temporal.Instant.from('2024-03-12T00:30:45.123456789Z'); const d=new Date(Number(i.epochMilliseconds));const rows=[];for(const locale of ['en-US','de','zh-CN','ar-EG'])for(const opts of [{timeZone:'UTC'},{timeZone:'America/New_York'},{dateStyle:'long'},{timeStyle:'short'},{timeZoneName:'short'},{fractionalSecondDigits:3},{year:'numeric'}])rows.push(i.toLocaleString(locale,opts)===d.toLocaleString(locale,opts));rows.every(Boolean)"
        ),
        "true"
    );
    assert_eq!(
        ok(
            r"const t=Temporal.PlainTime.from('00:30:45.123456789'); [t.toLocaleString('en',{timeZone:'Pacific/Apia',hour:'numeric',minute:'numeric',second:'numeric',hourCycle:'h23'}),t.toLocaleString('en',{fractionalSecondDigits:3}),t.toJSON()].join('|')"
        ),
        "00:30:45|123|00:30:45.123456789"
    );
    assert_eq!(
        throws("Temporal.PlainTime.from('00:30').toLocaleString('en',{dateStyle:'short'})"),
        "TypeError"
    );
    assert_eq!(
        throws("Temporal.PlainTime.from('00:30').toLocaleString('en',{year:'numeric'})"),
        "TypeError"
    );
    assert_eq!(
        throws(
            "Temporal.Instant.fromEpochMilliseconds(0).toLocaleString('en',{timeStyle:'short',hour:'numeric'})"
        ),
        "TypeError"
    );
    assert_eq!(
        ok(
            r"const i=Temporal.Instant.fromEpochMilliseconds(0);const t=Temporal.PlainTime.from('00:30');Intl.DateTimeFormat=()=>{throw Error('tampered')}; [i.toLocaleString('en',{year:'numeric',timeZone:'UTC'}),t.toLocaleString('en',{minute:'numeric'})].join('|')"
        ),
        "1970|30"
    );
}

#[test]
fn plain_time_conversion_has_real_observable_field_and_option_order() {
    assert_eq!(
        ok(r"
        var events=[];
        var bad = {get overflow(){events.push('overflow'); return 'constrain'}};
        try { Temporal.PlainTime.from('24:60',bad); } catch(e) {events.push(e.name)}
        var fields={get hour(){events.push('hour');return 12}};
        try { Temporal.PlainTime.from(fields,null); } catch(e){events.push(e.name)}
        var t=new Temporal.PlainTime(5,4);
        var partial={get calendar(){events.push('calendar')},get timeZone(){events.push('zone')},get minute(){events.push('minute');return 8}};
        events.push(t.with(partial,bad).toString());
        try{t.with(new Temporal.PlainDateTime(2020,1,1));}catch(e){events.push(e.name)}
        try{t.round('day');}catch(e){events.push(e.name)}
        events.join('|')
    "),
        "RangeError|hour|TypeError|calendar|zone|minute|overflow|05:08:00|TypeError|RangeError"
    );
}
