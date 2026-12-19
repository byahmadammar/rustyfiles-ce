//! The right island's clock: two lines, the time and the date, in the user's own formats.
//!
//! Windows describes a locale's formats as patterns (`HH:mm`, `h:mm tt`, `dd.MM.yyyy`, `M/d/yyyy`). [`format_pattern`] fills one in
//! for a given moment (pure, tested with the Turkish and the US patterns); [`system_lines`] reads the patterns of the user's locale
//! and the local time and puts the two together. [`ms_until_next_minute`] says when the lines without seconds can next change.

/// A moment of local time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub millisecond: u16,
}

/// The two lines under each other in the island (time above, date below), right aligned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClockLines {
    pub time: String,
    pub date: String,
}

/// A locale's formats: Windows patterns plus the words for before and after noon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClockFormats {
    pub time: String,
    pub date: String,
    pub am: String,
    pub pm: String,
}

impl Default for ClockFormats {
    /// What a machine without readable locale data shows: 24 hour time and a day-first date.
    fn default() -> Self {
        ClockFormats {
            time: "HH:mm".into(),
            date: "dd.MM.yyyy".into(),
            am: "AM".into(),
            pm: "PM".into(),
        }
    }
}

/// Locale day-of-week and month names (`0 = Monday .. 6 = Sunday`, `0 = January .. 11 = December`), matching Windows `LOCALE_S*NAME1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocaleNames {
    pub days_full: [String; 7],
    pub days_short: [String; 7],
    pub months_full: [String; 12],
    pub months_short: [String; 12],
}

impl Default for LocaleNames {
    fn default() -> Self {
        Self {
            days_full: [
                "Monday",
                "Tuesday",
                "Wednesday",
                "Thursday",
                "Friday",
                "Saturday",
                "Sunday",
            ]
            .map(String::from),
            days_short: ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"].map(String::from),
            months_full: [
                "January",
                "February",
                "March",
                "April",
                "May",
                "June",
                "July",
                "August",
                "September",
                "October",
                "November",
                "December",
            ]
            .map(String::from),
            months_short: [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ]
            .map(String::from),
        }
    }
}

/// Day of week for a Gregorian calendar date, `0 = Monday .. 6 = Sunday` (Sakamoto's algorithm).
pub fn weekday_mon0(year: u16, month: u8, day: u8) -> usize {
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let m = (month as usize).clamp(1, 12);
    let d = i32::from(day.clamp(1, 31));
    let mut y = i32::from(year);
    if m < 3 {
        y -= 1;
    }
    let sun0 = (y + y / 4 - y / 100 + y / 400 + T[m - 1] + d).rem_euclid(7) as usize;
    (sun0 + 6) % 7
}

/// Fills a Windows time or date pattern. Understood: `d dd` (day), `M MM` (month number), `y yy yyyy` (year), `h hh` (12 hour clock),
/// `H HH` (24 hour clock), `m mm`, `s ss`, `t tt` (first letter of, or the whole AM / PM word) and `'quoted text'`. Without
/// [`LocaleNames`] (`format_pattern`), `ddd`/`dddd` and `MMM`/`MMMM` fall back to numbers; use [`format_pattern_named`] to resolve
/// weekday and month names in the user's locale (issue 1664). Anything else is copied as it is.
pub fn format_pattern(pattern: &str, t: &ClockTime, am: &str, pm: &str) -> String {
    format_pattern_named(pattern, t, am, pm, None)
}

/// Like [`format_pattern`], resolving `ddd`/`dddd` (short/full weekday) and `MMM`/`MMMM` (short/full month) when `names` is given.
pub fn format_pattern_named(
    pattern: &str,
    t: &ClockTime,
    am: &str,
    pm: &str,
    names: Option<&LocaleNames>,
) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' {
            // quoted text; '' is a quote
            i += 1;
            while i < chars.len() {
                if chars[i] == '\'' {
                    if chars.get(i + 1) == Some(&'\'') {
                        out.push('\'');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                out.push(chars[i]);
                i += 1;
            }
            continue;
        }
        if !matches!(c, 'd' | 'M' | 'y' | 'h' | 'H' | 'm' | 's' | 't') {
            out.push(c);
            i += 1;
            continue;
        }
        let mut n = 1;
        while chars.get(i + n) == Some(&c) {
            n += 1;
        }
        let hour12 = if t.hour.is_multiple_of(12) {
            12
        } else {
            t.hour % 12
        };
        let two = |v: u32| format!("{v:02}");
        match c {
            'd' => match (n, names) {
                (1, _) => out.push_str(&t.day.to_string()),
                (3, Some(ln)) => out.push_str(&ln.days_short[weekday_mon0(t.year, t.month, t.day)]),
                (4.., Some(ln)) => {
                    out.push_str(&ln.days_full[weekday_mon0(t.year, t.month, t.day)])
                }
                _ => out.push_str(&two(t.day as u32)),
            },
            'M' => match (n, names) {
                (1, _) => out.push_str(&t.month.to_string()),
                (3, Some(ln)) => {
                    out.push_str(&ln.months_short[(t.month as usize).clamp(1, 12) - 1])
                }
                (4.., Some(ln)) => {
                    out.push_str(&ln.months_full[(t.month as usize).clamp(1, 12) - 1])
                }
                _ => out.push_str(&two(t.month as u32)),
            },
            'y' => match n {
                1 => out.push_str(&(t.year % 100).to_string()),
                2 => out.push_str(&two((t.year % 100) as u32)),
                _ => out.push_str(&format!("{:04}", t.year)),
            },
            'h' => out.push_str(&if n == 1 {
                hour12.to_string()
            } else {
                two(hour12 as u32)
            }),
            'H' => out.push_str(&if n == 1 {
                t.hour.to_string()
            } else {
                two(t.hour as u32)
            }),
            'm' => out.push_str(&if n == 1 {
                t.minute.to_string()
            } else {
                two(t.minute as u32)
            }),
            's' => out.push_str(&if n == 1 {
                t.second.to_string()
            } else {
                two(t.second as u32)
            }),
            't' => {
                let word = if t.hour < 12 { am } else { pm };
                if n == 1 {
                    out.extend(word.chars().next());
                } else {
                    out.push_str(word);
                }
            }
            _ => {}
        }
        i += n;
    }
    out
}

/// The two lines for a moment and a locale's formats.
pub fn lines(t: &ClockTime, f: &ClockFormats) -> ClockLines {
    ClockLines {
        time: format_pattern(&f.time, t, &f.am, &f.pm),
        date: format_pattern(&f.date, t, &f.am, &f.pm),
    }
}

/// How long until the minute changes (at least 1 ms, so a timer set from it never fires early and shows the old minute).
pub fn ms_until_next_minute(t: &ClockTime) -> u32 {
    let into = t.second as u32 * 1000 + t.millisecond as u32;
    (60_000 - into.min(59_999)).max(1)
}

/// One of the clocks Windows shows beside its own (Settings › Time & language › Date & time › Additional clocks, at most two): its
/// name and its time zone. Issue 767: Windows' calendar showed both, the dock's calendar neither.
#[derive(Clone)]
pub struct OtherClock {
    pub name: String,
    zone: windows::Win32::System::Time::DYNAMIC_TIME_ZONE_INFORMATION,
}

/// The additional clocks that are switched on (`HKCU\Control Panel\TimeDate\AdditionalClocks\1` and `\2`), in their order. A clock
/// whose time zone Windows no longer knows is left out. A few registry reads: cheap, but not for every frame.
pub fn other_clocks() -> Vec<OtherClock> {
    let Ok(root) = windows_registry::CURRENT_USER.open(r"Control Panel\TimeDate\AdditionalClocks")
    else {
        return Vec::new();
    };
    ["1", "2"]
        .iter()
        .filter_map(|k| {
            let key = root.open(k).ok()?;
            if key.get_u32("Enable").ok()? == 0 {
                return None;
            }
            let name = key.get_string("DisplayName").unwrap_or_default();
            let zone = zone_named(&key.get_string("TzRegKeyName").ok()?)?;
            Some(OtherClock { name, zone })
        })
        .collect()
}

/// The time zone Windows knows by the key name `key` (`Pacific Standard Time`).
fn zone_named(key: &str) -> Option<windows::Win32::System::Time::DYNAMIC_TIME_ZONE_INFORMATION> {
    use windows::Win32::System::Time::{
        DYNAMIC_TIME_ZONE_INFORMATION, EnumDynamicTimeZoneInformation,
    };
    for i in 0..1000u32 {
        let mut z = DYNAMIC_TIME_ZONE_INFORMATION::default();
        if unsafe { EnumDynamicTimeZoneInformation(i, &mut z) } != 0 {
            return None;
        }
        if crate::wide::from_wide(&z.TimeZoneKeyName).eq_ignore_ascii_case(key) {
            return Some(z);
        }
    }
    None
}

impl OtherClock {
    /// The time on this clock now.
    pub fn now(&self) -> Option<ClockTime> {
        use windows::Win32::System::SystemInformation::GetSystemTime;
        use windows::Win32::System::Time::SystemTimeToTzSpecificLocalTimeEx;
        let utc = unsafe { GetSystemTime() };
        let mut s = Default::default();
        unsafe { SystemTimeToTzSpecificLocalTimeEx(Some(&self.zone), &utc, &mut s) }.ok()?;
        Some(ClockTime {
            year: s.wYear,
            month: s.wMonth as u8,
            day: s.wDay as u8,
            hour: s.wHour as u8,
            minute: s.wMinute as u8,
            second: s.wSecond as u8,
            millisecond: s.wMilliseconds,
        })
    }
}

/// The user's local time now.
pub fn local_time() -> ClockTime {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    let s = unsafe { GetLocalTime() };
    ClockTime {
        year: s.wYear,
        month: s.wMonth as u8,
        day: s.wDay as u8,
        hour: s.wHour as u8,
        minute: s.wMinute as u8,
        second: s.wSecond as u8,
        millisecond: s.wMilliseconds,
    }
}

fn locale_string(kind: u32) -> Option<String> {
    use windows::Win32::Globalization::GetLocaleInfoEx;
    use windows::core::PCWSTR;
    // LOCALE_NAME_USER_DEFAULT is a null name
    let mut buf = [0u16; 80];
    let n = unsafe { GetLocaleInfoEx(PCWSTR::null(), kind, Some(&mut buf)) };
    (n > 1)
        .then(|| crate::wide::from_wide(&buf))
        .filter(|s| !s.is_empty())
}

/// The patterns of the user's own locale (their short time, short date and AM / PM words), the defaults for what cannot be read.
pub fn system_formats() -> ClockFormats {
    use windows::Win32::Globalization::{
        LOCALE_S1159, LOCALE_S2359, LOCALE_SSHORTDATE, LOCALE_SSHORTTIME,
    };
    let d = ClockFormats::default();
    ClockFormats {
        time: locale_string(LOCALE_SSHORTTIME).unwrap_or(d.time),
        date: locale_string(LOCALE_SSHORTDATE).unwrap_or(d.date),
        am: locale_string(LOCALE_S1159).unwrap_or(d.am),
        pm: locale_string(LOCALE_S2359).unwrap_or(d.pm),
    }
}

/// Today's date in the user's long form ("20 Kasım 2026 Perşembe", "Thursday, November 20, 2026"), as Windows' taskbar clock
/// shows it in its tooltip. `None` when Windows cannot say.
pub fn long_date() -> Option<String> {
    use windows::Win32::Globalization::{DATE_LONGDATE, GetDateFormatEx};
    let mut buf = [0u16; 128];
    let n = unsafe {
        GetDateFormatEx(
            windows::core::PCWSTR::null(),
            DATE_LONGDATE,
            None,
            windows::core::PCWSTR::null(),
            Some(&mut buf),
            windows::core::PCWSTR::null(),
        )
    };
    (n > 1)
        .then(|| crate::wide::from_wide(&buf))
        .filter(|s| !s.is_empty())
}

/// Reads the user's locale weekday and month names via `GetLocaleInfoEx`, falling back to English defaults per entry (issue 1664).
pub fn locale_names() -> LocaleNames {
    use windows::Win32::Globalization::{
        LOCALE_SABBREVDAYNAME1, LOCALE_SABBREVMONTHNAME1, LOCALE_SDAYNAME1, LOCALE_SMONTHNAME1,
    };
    let d = LocaleNames::default();
    LocaleNames {
        days_full: std::array::from_fn(|i| {
            locale_string(LOCALE_SDAYNAME1 + i as u32).unwrap_or_else(|| d.days_full[i].clone())
        }),
        days_short: std::array::from_fn(|i| {
            locale_string(LOCALE_SABBREVDAYNAME1 + i as u32)
                .unwrap_or_else(|| d.days_short[i].clone())
        }),
        months_full: std::array::from_fn(|i| {
            locale_string(LOCALE_SMONTHNAME1 + i as u32).unwrap_or_else(|| d.months_full[i].clone())
        }),
        months_short: std::array::from_fn(|i| {
            locale_string(LOCALE_SABBREVMONTHNAME1 + i as u32)
                .unwrap_or_else(|| d.months_short[i].clone())
        }),
    }
}

/// The clock as the island shows it now, with or without the seconds (with them the time is in the user's long form). The
/// formats can change while the app runs (the user switches region settings): read them again with [`system_formats`] now and
/// then (at every minute change is cheap) rather than keeping them for ever.
pub fn system_lines(seconds: bool) -> ClockLines {
    use windows::Win32::Globalization::LOCALE_STIMEFORMAT;
    let mut f = system_formats();
    if seconds {
        f.time = locale_string(LOCALE_STIMEFORMAT).unwrap_or_else(|| "HH:mm:ss".into());
    }
    let t = local_time();
    if f.date.contains("ddd") || f.date.contains("MMM") {
        let names = locale_names();
        ClockLines {
            time: format_pattern_named(&f.time, &t, &f.am, &f.pm, Some(&names)),
            date: format_pattern_named(&f.date, &t, &f.am, &f.pm, Some(&names)),
        }
    } else {
        lines(&t, &f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(h: u8, m: u8) -> ClockTime {
        ClockTime {
            year: 2026,
            month: 11,
            day: 12,
            hour: h,
            minute: m,
            second: 7,
            millisecond: 250,
        }
    }

    fn tr() -> ClockFormats {
        ClockFormats {
            time: "HH:mm".into(),
            date: "dd.MM.yyyy".into(),
            am: "ÖÖ".into(),
            pm: "ÖS".into(),
        }
    }

    fn us() -> ClockFormats {
        ClockFormats {
            time: "h:mm tt".into(),
            date: "M/d/yyyy".into(),
            am: "AM".into(),
            pm: "PM".into(),
        }
    }

    #[test]
    fn turkish_formats() {
        let l = lines(&at(14, 5), &tr());
        assert_eq!(l.time, "14:05");
        assert_eq!(l.date, "12.11.2026");
        assert_eq!(lines(&at(0, 9), &tr()).time, "00:09");
    }

    #[test]
    fn us_formats_use_the_12_hour_clock() {
        assert_eq!(lines(&at(14, 5), &us()).time, "2:05 PM");
        assert_eq!(lines(&at(14, 5), &us()).date, "11/12/2026");
        assert_eq!(
            lines(&at(0, 30), &us()).time,
            "12:30 AM",
            "midnight is 12, not 0"
        );
        assert_eq!(lines(&at(12, 0), &us()).time, "12:00 PM");
        assert_eq!(lines(&at(9, 0), &us()).time, "9:00 AM");
    }

    #[test]
    fn other_patterns() {
        let t = at(7, 3);
        assert_eq!(format_pattern("yyyy-MM-dd", &t, "AM", "PM"), "2026-11-12");
        assert_eq!(format_pattern("d.M.yy", &t, "AM", "PM"), "12.11.26");
        assert_eq!(format_pattern("hh:mm t", &t, "AM", "PM"), "07:03 A");
        assert_eq!(format_pattern("H.mm.ss", &t, "AM", "PM"), "7.03.07");
        assert_eq!(
            format_pattern("HH 'saat' mm 'dk'", &t, "AM", "PM"),
            "07 saat 03 dk"
        );
        assert_eq!(format_pattern("'it''s' H", &t, "AM", "PM"), "it's 7");
        // names are written as numbers, never dropped
        assert_eq!(format_pattern("d MMM yyyy", &t, "AM", "PM"), "12 11 2026");
        assert_eq!(format_pattern("", &t, "AM", "PM"), "");
        assert_eq!(
            format_pattern("dd/MM/yyyy", &ClockTime { year: 987, ..t }, "AM", "PM"),
            "12/11/0987"
        );
    }

    #[test]
    fn next_change_is_at_the_next_minute() {
        assert_eq!(ms_until_next_minute(&at(1, 1)), 60_000 - 7_250);
        let end = ClockTime {
            second: 59,
            millisecond: 999,
            ..at(1, 1)
        };
        assert_eq!(ms_until_next_minute(&end), 1);
        let start = ClockTime {
            second: 0,
            millisecond: 0,
            ..at(1, 1)
        };
        assert_eq!(ms_until_next_minute(&start), 60_000);
    }

    #[test]
    fn the_defaults_are_sane() {
        let l = lines(&at(8, 8), &ClockFormats::default());
        assert_eq!((l.time.as_str(), l.date.as_str()), ("08:08", "12.11.2026"));
    }

    #[test]
    fn named_patterns_resolve_weekday_and_month_names() {
        let names = LocaleNames::default();
        // 2026-11-12 is Thursday (mon0 = 3); 2026-12-09 is Wednesday (mon0 = 2); 2024-02-29 is leap-day Thursday
        let t = at(14, 5);
        assert_eq!(weekday_mon0(2026, 11, 12), 3);
        assert_eq!(weekday_mon0(2026, 12, 9), 2);
        assert_eq!(weekday_mon0(2024, 2, 29), 3);
        let dec9 = ClockTime {
            year: 2026,
            month: 12,
            day: 9,
            ..t
        };
        assert_eq!(
            format_pattern_named("ddd, MMMM d, yyyy", &dec9, "AM", "PM", Some(&names)),
            "Wed, December 9, 2026"
        );
        assert_eq!(
            format_pattern_named("ddd, d MMM yyyy", &t, "AM", "PM", Some(&names)),
            "Thu, 12 Nov 2026"
        );
        assert_eq!(
            format_pattern_named("dddd, MMMM dd", &t, "AM", "PM", Some(&names)),
            "Thursday, November 12"
        );
        assert_eq!(
            format_pattern_named("'ddd' MMM", &t, "AM", "PM", Some(&names)),
            "ddd Nov"
        );
    }

    #[test]
    fn system_locale_names_are_all_nonempty() {
        let names = locale_names();
        assert!(names.days_full.iter().all(|s| !s.is_empty()));
        assert!(names.days_short.iter().all(|s| !s.is_empty()));
        assert!(names.months_full.iter().all(|s| !s.is_empty()));
        assert!(names.months_short.iter().all(|s| !s.is_empty()));
    }

    /// Read-only: the machine's own formats make two non-empty lines.
    #[test]
    fn system_clock_has_two_lines() {
        for seconds in [false, true] {
            let l = system_lines(seconds);
            assert!(!l.time.is_empty() && !l.date.is_empty(), "{l:?}");
            assert!(l.time.contains(':') || l.time.contains('.'), "{l:?}");
        }
    }
}

#[cfg(test)]
mod other_clock_tests {
    /// A zone every Windows knows is found by its key name, in any case, and gives a time; a made-up one is not found.
    #[test]
    fn a_known_zone_is_found_and_tells_the_time() {
        let z = super::zone_named("utc").expect("UTC is known");
        let c = super::OtherClock {
            name: "UTC".into(),
            zone: z,
        };
        let t = c.now().expect("a time");
        assert!(t.year >= 2024 && t.hour < 24 && t.minute < 60);
        assert!(super::zone_named("No Such Standard Time").is_none());
    }

    /// Reading the user's list never panics (here: whatever this machine has set).
    #[test]
    fn the_users_list_is_read() {
        for c in super::other_clocks() {
            assert!(c.now().is_some(), "{}", c.name);
        }
    }
}
