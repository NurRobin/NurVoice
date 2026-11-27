//! Dates and times as the interface shows them: the words and the order of
//! the interface language (through the `i18n` catalogs), the clock (12 or 24
//! hours) of the system's locale.
//!
//! The names and patterns live in the catalogs like every other text
//! ("{month} {day}" is "{day}. {month}" in German), so a new catalog brings
//! its date format along without code. A full locale library (ICU) would
//! cover every language, but the app ships two catalogs; the rest falls back
//! to English words anyway.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::i18n;

static HOUR12: AtomicBool = AtomicBool::new(false);

/// Sets the clock: true for "3:05 pm", false (the default) for "15:05".
pub fn set_hour12(on: bool) {
    HOUR12.store(on, Ordering::Relaxed);
}

pub fn hour12() -> bool {
    HOUR12.load(Ordering::Relaxed)
}

/// Whether a locale ("en_US.UTF-8", "en-US", "de_DE") writes the time with
/// 12 hours; decided by its region, as CLDR does for the common regions.
/// A locale without a region follows its language ("en" alone is American).
pub fn hour12_of_locale(locale: &str) -> bool {
    // regions whose usual short time format is h:mm a (CLDR)
    const REGIONS: &[&str] = &[
        "US", "CA", "AU", "NZ", "IN", "PH", "PK", "BD", "EG", "SA", "AE", "JO", "KW", "QA", "BH", "OM", "IQ", "SY", "LB",
        "MY", "CO", "MX", "SV", "HN", "NI", "VE", "PR", "KR", "TW", "HK",
    ];
    let mut parts = locale.trim().split(['.', '@']).next().unwrap_or("").split(['_', '-']);
    let lang = parts.next().unwrap_or("").to_ascii_lowercase();
    // a script part ("zh-Hant-TW") has four letters, a region two letters or three digits
    match parts.find(|p| p.len() == 2 || (p.len() == 3 && p.chars().all(|c| c.is_ascii_digit()))) {
        Some(region) => REGIONS.iter().any(|r| r.eq_ignore_ascii_case(region)),
        None => lang == "en",
    }
}

/// A calendar day as `time` and the platforms give it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Day {
    pub year: i32,
    /// 1 to 12
    pub month: u8,
    pub day: u8,
    /// 0 Monday to 6 Sunday
    pub weekday: u8,
}

/// The heading of a day in a list: "today", "yesterday", else
/// "friday, november 14" (with the year when it is not this one).
/// `ago` counts the days back from today.
pub fn heading(d: Day, ago: i64, this_year: i32) -> String {
    Fmt::now().heading(d, ago, this_year)
}

/// A day in few letters: "today", "yesterday", else "nov 14" ("14. nov."
/// in German), with the year when it is not this one.
pub fn short_date(d: Day, ago: i64, this_year: i32) -> String {
    Fmt::now().short_date(d, ago, this_year)
}

/// The time of day with the system's clock: "15:05" or "3:05 pm".
pub fn time(hour: u8, minute: u8) -> String {
    Fmt::now().time(hour, minute)
}

/// Day and time together: "nov 14, 3:05 pm", "14. nov., 15:05", "today, 15:05".
pub fn date_time(d: Day, ago: i64, this_year: i32, hour: u8, minute: u8) -> String {
    Fmt::now().date_time(d, ago, this_year, hour, minute)
}

/// A catalog and a clock; the functions above use the current ones.
struct Fmt {
    catalog: usize,
    hour12: bool,
}

type Args<'a> = [(&'a str, &'a dyn std::fmt::Display)];

impl Fmt {
    fn now() -> Self {
        Self { catalog: i18n::catalog_now(), hour12: hour12() }
    }

    fn tr(&self, msgid: &'static str) -> &'static str {
        i18n::translate(self.catalog, msgid)
    }

    fn trf(&self, msgid: &'static str, args: &Args) -> String {
        i18n::fill(self.tr(msgid), args)
    }

    fn month_long(&self, m: u8) -> &'static str {
        match m {
            1 => self.tr("january"),
            2 => self.tr("february"),
            3 => self.tr("march"),
            4 => self.tr("april"),
            5 => self.tr("may"),
            6 => self.tr("june"),
            7 => self.tr("july"),
            8 => self.tr("august"),
            9 => self.tr("september"),
            10 => self.tr("october"),
            11 => self.tr("november"),
            _ => self.tr("december"),
        }
    }

    fn month_short(&self, m: u8) -> &'static str {
        match m {
            1 => self.tr("jan"),
            2 => self.tr("feb"),
            3 => self.tr("mar"),
            4 => self.tr("apr"),
            5 => self.tr("may"),
            6 => self.tr("jun"),
            7 => self.tr("jul"),
            8 => self.tr("aug"),
            9 => self.tr("sep"),
            10 => self.tr("oct"),
            11 => self.tr("nov"),
            _ => self.tr("dec"),
        }
    }

    fn weekday(&self, w: u8) -> &'static str {
        match w {
            0 => self.tr("monday"),
            1 => self.tr("tuesday"),
            2 => self.tr("wednesday"),
            3 => self.tr("thursday"),
            4 => self.tr("friday"),
            5 => self.tr("saturday"),
            _ => self.tr("sunday"),
        }
    }

    fn month_day(&self, month: &str, d: Day, this_year: i32) -> String {
        if d.year == this_year {
            self.trf("{month} {day}", &[("month", &month), ("day", &d.day)])
        } else {
            self.trf("{month} {day}, {year}", &[("month", &month), ("day", &d.day), ("year", &d.year)])
        }
    }

    fn heading(&self, d: Day, ago: i64, this_year: i32) -> String {
        match ago {
            0 => self.tr("today").into(),
            1 => self.tr("yesterday").into(),
            _ => {
                let date = self.month_day(self.month_long(d.month), d, this_year);
                self.trf("{weekday}, {date}", &[("weekday", &self.weekday(d.weekday)), ("date", &date)])
            }
        }
    }

    fn short_date(&self, d: Day, ago: i64, this_year: i32) -> String {
        match ago {
            0 => self.tr("today").into(),
            1 => self.tr("yesterday").into(),
            _ => self.month_day(self.month_short(d.month), d, this_year),
        }
    }

    fn time(&self, hour: u8, minute: u8) -> String {
        if !self.hour12 {
            return format!("{hour:02}:{minute:02}");
        }
        let h = match hour % 12 {
            0 => 12,
            h => h,
        };
        let m = format!("{minute:02}");
        if hour < 12 {
            self.trf("{hour}:{minute} am", &[("hour", &h), ("minute", &m)])
        } else {
            self.trf("{hour}:{minute} pm", &[("hour", &h), ("minute", &m)])
        }
    }

    fn date_time(&self, d: Day, ago: i64, this_year: i32, hour: u8, minute: u8) -> String {
        self.trf("{date}, {time}", &[("date", &self.short_date(d, ago, this_year)), ("time", &self.time(hour, minute))])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRI: Day = Day { year: 2026, month: 11, day: 14, weekday: 4 };
    const EN12: Fmt = Fmt { catalog: 0, hour12: true };
    const EN24: Fmt = Fmt { catalog: 0, hour12: false };
    const DE: Fmt = Fmt { catalog: 1, hour12: false };

    #[test]
    fn english_and_german() {
        assert_eq!(i18n::CATALOGS[DE.catalog], "de");
        assert_eq!(EN12.date_time(FRI, 3, 2026, 15, 5), "nov 14, 3:05 pm");
        assert_eq!(EN12.time(0, 7), "12:07 am");
        assert_eq!(EN12.time(12, 0), "12:00 pm");
        assert_eq!(EN12.heading(FRI, 3, 2026), "friday, november 14");
        assert_eq!(EN12.short_date(FRI, 400, 2027), "nov 14, 2026");
        assert_eq!(EN24.date_time(FRI, 3, 2026, 15, 5), "nov 14, 15:05");
        assert_eq!(EN24.date_time(FRI, 0, 2026, 9, 5), "today, 09:05");
        assert_eq!(DE.date_time(FRI, 3, 2026, 15, 5), "14. nov., 15:05");
        assert_eq!(DE.heading(FRI, 3, 2026), "freitag, 14. november");
        assert_eq!(DE.heading(FRI, 400, 2027), "freitag, 14. november 2026");
        assert_eq!(DE.short_date(FRI, 400, 2027), "14. nov. 2026");
        assert_eq!(DE.short_date(Day { month: 3, ..FRI }, 30, 2026), "14. märz");
        assert_eq!(DE.date_time(FRI, 1, 2026, 7, 30), "gestern, 07:30");
    }

    #[test]
    fn clock_of_the_locale() {
        assert!(hour12_of_locale("en_US.UTF-8"));
        assert!(hour12_of_locale("en-US"));
        assert!(hour12_of_locale("en"));
        assert!(hour12_of_locale("zh-Hant-TW"));
        assert!(!hour12_of_locale("en_GB.UTF-8"));
        assert!(!hour12_of_locale("de_DE.UTF-8"));
        assert!(!hour12_of_locale("en_DE"));
        assert!(!hour12_of_locale("de"));
        assert!(!hour12_of_locale("C"));
        assert!(!hour12_of_locale("es-419"));
    }
}
