//! Relative time formatting for the English, Simplified Chinese and
//! Traditional Chinese locale data. Unsupported locales resolve to the actual
//! supported data instead of claiming a translated result.
use super::{
    CurrencyDisplay, NumberFormatOptions, NumberNotation, NumberStyle, SignDisplay,
    number_format_parts,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RelativeLocale {
    English,
    SimplifiedChinese,
    TraditionalChinese,
}

impl RelativeLocale {
    pub(super) fn from_request(request: &str) -> Option<(Self, String)> {
        let base = request
            .split('-')
            .take_while(|part| part.len() != 1)
            .collect::<Vec<_>>()
            .join("-");
        let mut parts = base.split('-');
        match parts.next()? {
            "en" => Some((
                Self::English,
                if base == "en-US" {
                    base
                } else {
                    "en".to_owned()
                },
            )),
            "zh" => {
                let traditional = parts.any(|part| matches!(part, "Hant" | "TW" | "HK" | "MO"));
                if traditional {
                    Some((
                        Self::TraditionalChinese,
                        match base.as_str() {
                            "zh-TW" | "zh-Hant" | "zh-Hant-TW" => base,
                            _ => "zh-Hant".to_owned(),
                        },
                    ))
                } else {
                    Some((
                        Self::SimplifiedChinese,
                        match base.as_str() {
                            "zh" | "zh-CN" | "zh-Hans" | "zh-Hans-CN" => base,
                            _ => "zh-Hans".to_owned(),
                        },
                    ))
                }
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RelativeStyle {
    Long,
    Short,
    Narrow,
}

impl RelativeStyle {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Long => "long",
            Self::Short => "short",
            Self::Narrow => "narrow",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RelativeUnit {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
}

impl RelativeUnit {
    pub(super) fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "second" | "seconds" => Self::Second,
            "minute" | "minutes" => Self::Minute,
            "hour" | "hours" => Self::Hour,
            "day" | "days" => Self::Day,
            "week" | "weeks" => Self::Week,
            "month" | "months" => Self::Month,
            "quarter" | "quarters" => Self::Quarter,
            "year" | "years" => Self::Year,
            _ => return None,
        })
    }
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Second => "second",
            Self::Minute => "minute",
            Self::Hour => "hour",
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Quarter => "quarter",
            Self::Year => "year",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RelativeOptions {
    pub(super) locale: RelativeLocale,
    pub(super) resolved_locale: String,
    pub(super) style: RelativeStyle,
    pub(super) auto: bool,
    pub(super) numbering: String,
}

/// Decimal numbering systems with a genuine positional digit mapping.
/// Algorithmic systems are not advertised as supported.
pub(super) fn numbering_digits(numbering: &str) -> Option<&'static str> {
    Some(match numbering {
        "latn" => "0123456789",
        "arab" => "٠١٢٣٤٥٦٧٨٩",
        "arabext" => "۰۱۲۳۴۵۶۷۸۹",
        "beng" => "০১২৩৪৫৬৭৮৯",
        "deva" => "०१२३४५६७८९",
        "fullwide" => "０１２３４５６７８９",
        "gujr" => "૦૧૨૩૪૫૬૭૮૯",
        "guru" => "੦੧੨੩੪੫੬੭੮੯",
        "hanidec" => "〇一二三四五六七八九",
        "khmr" => "០១២៣៤៥៦៧៨៩",
        "knda" => "೦೧೨೩೪೫೬೭೮೯",
        "laoo" => "໐໑໒໓໔໕໖໗໘໙",
        "mlym" => "൦൧൨൩൪൫൬൭൮൯",
        "mymr" => "၀၁၂၃၄၅၆၇၈၉",
        "orya" => "୦୧୨୩୪୫୬୭୮୯",
        "tamldec" => "௦௧௨௩௪௫௬௭௮௯",
        "telu" => "౦౧౨౩౪౫౬౭౮౯",
        "thai" => "๐๑๒๓๔๕๖๗๘๙",
        "tibt" => "༠༡༢༣༤༥༦༧༨༩",
        _ => return None,
    })
}

/// The Unicode locale extension's numbering system keyword, if present.
pub(super) fn requested_numbering(locale: &str) -> Option<&str> {
    let mut parts = locale.split('-').peekable();
    while let Some(part) = parts.next() {
        if part == "x" {
            return None;
        }
        if part == "u" {
            while let Some(key) = parts.next() {
                if key.len() == 1 {
                    return None;
                }
                if key == "nu" {
                    let value = parts.next()?;
                    return (value.len() >= 3 && parts.peek().is_none_or(|next| next.len() <= 2))
                        .then_some(value);
                }
            }
        }
    }
    None
}

fn auto_word(
    locale: RelativeLocale,
    style: RelativeStyle,
    value: f64,
    unit: RelativeUnit,
) -> Option<&'static str> {
    if value != -2.0 && value != -1.0 && value != 0.0 && value != 1.0 && value != 2.0 {
        return None;
    }
    let i = if value == -2.0 {
        0
    } else if value == -1.0 {
        1
    } else if value == 0.0 {
        2
    } else if value == 1.0 {
        3
    } else {
        4
    };
    let words = match locale {
        RelativeLocale::English => match unit {
            RelativeUnit::Second => ["", "", "now", "", ""],
            RelativeUnit::Minute => ["", "", "this minute", "", ""],
            RelativeUnit::Hour => ["", "", "this hour", "", ""],
            RelativeUnit::Day => ["", "yesterday", "today", "tomorrow", ""],
            RelativeUnit::Week if style == RelativeStyle::Long => {
                ["", "last week", "this week", "next week", ""]
            }
            RelativeUnit::Week => ["", "last wk.", "this wk.", "next wk.", ""],
            RelativeUnit::Month if style == RelativeStyle::Long => {
                ["", "last month", "this month", "next month", ""]
            }
            RelativeUnit::Month => ["", "last mo.", "this mo.", "next mo.", ""],
            RelativeUnit::Quarter if style == RelativeStyle::Long => {
                ["", "last quarter", "this quarter", "next quarter", ""]
            }
            RelativeUnit::Quarter => ["", "last qtr.", "this qtr.", "next qtr.", ""],
            RelativeUnit::Year if style == RelativeStyle::Long => {
                ["", "last year", "this year", "next year", ""]
            }
            RelativeUnit::Year => ["", "last yr.", "this yr.", "next yr.", ""],
        },
        RelativeLocale::SimplifiedChinese => match unit {
            RelativeUnit::Second => ["", "", "现在", "", ""],
            RelativeUnit::Minute => ["", "", "此刻", "", ""],
            RelativeUnit::Hour => ["", "", "这一时间 / 此时", "", ""],
            RelativeUnit::Day => ["前天", "昨天", "今天", "明天", "后天"],
            RelativeUnit::Week => ["", "上周", "本周", "下周", ""],
            RelativeUnit::Month => ["", "上个月", "本月", "下个月", ""],
            RelativeUnit::Quarter => ["", "上季度", "本季度", "下季度", ""],
            RelativeUnit::Year => ["", "去年", "今年", "明年", ""],
        },
        RelativeLocale::TraditionalChinese => match unit {
            RelativeUnit::Second => ["", "", "現在", "", ""],
            RelativeUnit::Minute => ["", "", "這一分鐘", "", ""],
            RelativeUnit::Hour => ["", "", "這一小時", "", ""],
            RelativeUnit::Day => ["前天", "昨天", "今天", "明天", "後天"],
            RelativeUnit::Week => ["", "上週", "本週", "下週", ""],
            RelativeUnit::Month => ["", "上個月", "本月", "下個月", ""],
            RelativeUnit::Quarter => ["", "上一季", "這一季", "下一季", ""],
            RelativeUnit::Year => ["", "去年", "今年", "明年", ""],
        },
    };
    (!words[i].is_empty()).then_some(words[i])
}

fn english_unit(unit: RelativeUnit, style: RelativeStyle, one: bool) -> String {
    match style {
        RelativeStyle::Long => format!(" {}{}", unit.name(), if one { "" } else { "s" }),
        RelativeStyle::Short => match unit {
            RelativeUnit::Second => " sec.",
            RelativeUnit::Minute => " min.",
            RelativeUnit::Hour => " hr.",
            RelativeUnit::Day if one => " day",
            RelativeUnit::Day => " days",
            RelativeUnit::Week => " wk.",
            RelativeUnit::Month => " mo.",
            RelativeUnit::Quarter if one => " qtr.",
            RelativeUnit::Quarter => " qtrs.",
            RelativeUnit::Year => " yr.",
        }
        .to_owned(),
        RelativeStyle::Narrow => match unit {
            RelativeUnit::Second => "s",
            RelativeUnit::Minute => "m",
            RelativeUnit::Hour => "h",
            RelativeUnit::Day => "d",
            RelativeUnit::Week => "w",
            RelativeUnit::Month => "mo",
            RelativeUnit::Quarter => "q",
            RelativeUnit::Year => "y",
        }
        .to_owned(),
    }
}

fn chinese_unit(locale: RelativeLocale, unit: RelativeUnit, style: RelativeStyle) -> &'static str {
    if locale == RelativeLocale::TraditionalChinese {
        return match unit {
            RelativeUnit::Second => " 秒",
            RelativeUnit::Minute => " 分鐘",
            RelativeUnit::Hour => " 小時",
            RelativeUnit::Day => " 天",
            RelativeUnit::Week => " 週",
            RelativeUnit::Month => " 個月",
            RelativeUnit::Quarter => " 季",
            RelativeUnit::Year => " 年",
        };
    }
    match unit {
        RelativeUnit::Second if style == RelativeStyle::Long => "秒钟",
        RelativeUnit::Second => "秒",
        RelativeUnit::Minute => "分钟",
        RelativeUnit::Hour => "小时",
        RelativeUnit::Day => "天",
        RelativeUnit::Week => "周",
        RelativeUnit::Month => "个月",
        RelativeUnit::Quarter => "个季度",
        RelativeUnit::Year => "年",
    }
}

/// Translate decimal digit and separator parts without changing their type.
pub(super) fn localize_number_parts(numbering: &str, parts: &mut [(String, String)]) {
    if numbering != "latn" {
        let digits: Vec<char> = numbering_digits(numbering)
            .expect("resolved positional digits")
            .chars()
            .collect();
        for (kind, part) in parts {
            if matches!(kind.as_str(), "integer" | "fraction") {
                *part = part
                    .chars()
                    .map(|c| c.to_digit(10).map_or(c, |n| digits[n as usize]))
                    .collect();
            } else if matches!(numbering, "arab" | "arabext") {
                if kind == "group" {
                    "٬".clone_into(part);
                }
                if kind == "decimal" {
                    "٫".clone_into(part);
                }
            }
        }
    }
}

pub(super) fn parts(
    options: &RelativeOptions,
    value: f64,
    unit: RelativeUnit,
) -> Vec<(String, String)> {
    if options.auto
        && let Some(word) = auto_word(options.locale, options.style, value, unit)
    {
        return vec![("literal".to_owned(), word.to_owned())];
    }
    let num = NumberFormatOptions {
        locale: options.resolved_locale.clone(),
        numbering: "latn".to_owned(),
        style: NumberStyle::Decimal,
        notation: NumberNotation::Standard,
        use_grouping: true,
        minimum_integer_digits: 1,
        minimum_fraction_digits: 0,
        maximum_fraction_digits: if value.abs() >= 1e15 { 0 } else { 3 },
        compact_default_rounding: false,
        currency_display: CurrencyDisplay::Symbol,
        sign_display: SignDisplay::Never,
    };
    let mut parts = number_format_parts(&num, value.abs());
    let one = parts.len() == 1 && parts[0].0 == "integer" && parts[0].1 == "1";
    localize_number_parts(&options.numbering, &mut parts);
    let past = value.is_sign_negative();
    match options.locale {
        RelativeLocale::English => {
            let label = english_unit(unit, options.style, one);
            if past {
                parts.push(("literal".to_owned(), format!("{label} ago")));
            } else {
                parts.insert(0, ("literal".to_owned(), "in ".to_owned()));
                parts.push(("literal".to_owned(), label));
            }
        }
        locale => {
            let direction = if past {
                "前"
            } else if locale == RelativeLocale::TraditionalChinese {
                "後"
            } else {
                "后"
            };
            parts.push((
                "literal".to_owned(),
                format!("{}{direction}", chinese_unit(locale, unit, options.style)),
            ));
        }
    }
    parts
}
