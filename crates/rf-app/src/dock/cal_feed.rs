//! The events of published calendars for the clock's panel (`cal_view.rs`): `Settings::dock_calendar_url`, one address per line (a
//! Discord request, 2026-12-05: "Rustyfiles calendar sync with Google calendar"; discussion 3124: several feeds in the same panel:
//! personal events, holidays and shared calendars each come as their own address). The text of each feed is fetched on a thread of
//! its own at the start and every half hour, read with `rf_core::ical`, and kept in memory; a copy of the last good text of each feed
//! stays beside the settings (`calendar.ics` for the first, `calendar-<hash>.ics` for the others) so the panel has the events from the
//! start, before the network answers, and without one. One feed that fails leaves the others as they are.
//!
//! The addresses are secrets (Google's is called so: whoever has it reads the calendar). They are never logged, and an error is logged
//! without them.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::RwLock;
use rf_core::ical::{self, Event, Occurrence};

/// How often the calendars are fetched again.
const EVERY: Duration = Duration::from_secs(30 * 60);
/// One request's time limit (the whole answer may take three times this, see `http_get_limited`).
const TIMEOUT_MS: u32 = 20_000;
/// The largest calendar taken: years of events of a busy calendar stay well under it.
const MAX_BYTES: usize = 8 * 1024 * 1024;

/// The addresses the events are of, and each feed's events (the same order).
struct State {
    urls: Vec<String>,
    feeds: Vec<Vec<Event>>,
}

static STATE: RwLock<State> = RwLock::new(State {
    urls: Vec::new(),
    feeds: Vec::new(),
});
/// Bumped at every change of the addresses: fetching threads of an older list stop.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// The addresses in the setting: one per line, blank lines and surrounding spaces ignored, in the order written. An address written
/// twice is kept once (its events would be the same).
pub fn parse_urls(text: &str) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    for line in text.lines() {
        let url = line.trim();
        if !url.is_empty() && !urls.iter().any(|u| u == url) {
            urls.push(url.to_string());
        }
    }
    urls
}

/// Whether an address is set (the panel has room for the events then).
pub fn has_feed() -> bool {
    !STATE.read().urls.is_empty()
}

/// The events of `from..=to` (the panel's grid, or one day), at the PC's own offset from UTC.
pub fn events(
    from: rf_win::dock::calendar::Date,
    to: rf_win::dock::calendar::Date,
) -> Vec<Occurrence> {
    let (Some(from), Some(to)) = (naive(from), naive(to)) else {
        return Vec::new();
    };
    let offset = chrono::Local::now().offset().local_minus_utc() / 60;
    let st = STATE.read();
    if st.urls.is_empty() {
        return Vec::new();
    }
    merge(
        st.feeds
            .iter()
            .map(|events| ical::occurrences(events, from, to, offset))
            .collect(),
    )
}

/// The occurrences of several feeds as one list: in order of day and time, and one both feeds carry (a shared holiday) shown once.
fn merge(lists: Vec<Vec<Occurrence>>) -> Vec<Occurrence> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for list in lists {
        for o in list {
            if seen.insert((o.day, o.time, o.summary.clone(), o.location.clone())) {
                out.push(o);
            }
        }
    }
    out.sort_by(|a, b| (a.day, a.time.is_some(), a.time).cmp(&(b.day, b.time.is_some(), b.time)));
    out
}

fn naive(d: rf_win::dock::calendar::Date) -> Option<chrono::NaiveDate> {
    chrono::NaiveDate::from_ymd_opt(d.year, u32::from(d.month), u32::from(d.day))
}

/// The addresses from the settings, at the dock's start and at every reload: a changed list takes the cached copies at once (of the
/// addresses that were there before, when still in the same place) and fetches every address again; an empty list clears the events
/// and stops the fetching.
pub fn sync(urls_text: &str) {
    let urls = parse_urls(urls_text);
    let mut st = STATE.write();
    if st.urls == urls {
        return;
    }
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let old = std::mem::replace(&mut st.urls, urls.clone());
    st.feeds = urls
        .iter()
        .enumerate()
        .map(|(i, u)| read_cache(u, i == 0))
        .collect();
    drop(st);
    // A copy of an address that left the list must not stay on disk.
    for (i, old_url) in old.iter().enumerate() {
        if urls.get(i) != Some(old_url) {
            let _ = cache_path(old_url, i == 0).map(std::fs::remove_file);
        }
    }
    for (i, url) in urls.into_iter().enumerate() {
        let primary = i == 0;
        let _ = std::thread::Builder::new()
            .name("rf-calendar-feed".into())
            .spawn(move || {
                while GENERATION.load(Ordering::SeqCst) == generation {
                    match fetch(&url) {
                        Ok(text) => {
                            let events = ical::parse(&text);
                            log::info!("calendar: {} events read", events.len());
                            let updated = {
                                let mut st = STATE.write();
                                if GENERATION.load(Ordering::SeqCst) == generation {
                                    if let Some(slot) = st.feeds.get_mut(i) {
                                        *slot = events;
                                    }
                                    true
                                } else {
                                    false
                                }
                            };
                            if updated {
                                write_cache(&url, primary, &text);
                            }
                        }
                        // (the error says the host at most, never the address)
                        Err(e) => log::warn!(
                            "calendar: the published calendar could not be fetched: {e:#}"
                        ),
                    }
                    // a sleep in short steps, so that a new address ends this thread soon
                    for _ in 0..(EVERY.as_secs() / 5) {
                        if GENERATION.load(Ordering::SeqCst) != generation {
                            return;
                        }
                        std::thread::sleep(Duration::from_secs(5));
                    }
                }
            });
    }
}

/// `webcal://` is the same address over https.
fn https_of(url: &str) -> Option<String> {
    let lower = url.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("webcal://")
        .map(|_| &url["webcal://".len()..])
    {
        return Some(format!("https://{rest}"));
    }
    lower.starts_with("https://").then(|| url.to_string())
}

fn fetch(url: &str) -> anyhow::Result<String> {
    let Some(https) = https_of(url) else {
        anyhow::bail!("the address is not an https:// or webcal:// address")
    };
    rf_win::weather::http_get_limited(&https, TIMEOUT_MS, MAX_BYTES)
}

fn url_hash(url: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut h);
    h.finish()
}

/// The cache is kept with a line naming a hash of its address on top, so that another address never shows the old calendar.
fn tag(url: &str) -> String {
    format!("X-RUSTYFILES-FEED:{:016x}", url_hash(url))
}

/// The first feed keeps the cache file's old name, so a copy saved before several addresses still fits; the others get a file of
/// their own named by their address's hash.
fn cache_path(url: &str, primary: bool) -> Option<std::path::PathBuf> {
    let dir = crate::settings::app_dir()?;
    Some(if primary {
        dir.join("calendar.ics")
    } else {
        dir.join(format!("calendar-{:016x}.ics", url_hash(url)))
    })
}

fn read_cache(url: &str, primary: bool) -> Vec<Event> {
    let Some(text) = cache_path(url, primary).and_then(|p| std::fs::read_to_string(p).ok()) else {
        return Vec::new();
    };
    match text.split_once('\n') {
        Some((first, rest)) if first.trim_end() == tag(url) => ical::parse(rest),
        _ => Vec::new(),
    }
}

fn write_cache(url: &str, primary: bool, text: &str) {
    if let Some(p) = cache_path(url, primary) {
        let _ = std::fs::write(p, format!("{}\n{text}", tag(url)));
    }
}

#[cfg(test)]
mod tests {
    use super::{https_of, merge, parse_urls};
    use chrono::{NaiveDate, NaiveTime};
    use rf_core::ical::Occurrence;

    #[test]
    fn a_webcal_address_is_fetched_over_https_and_nothing_else_is_taken() {
        assert_eq!(
            https_of("webcal://p01-calendars.icloud.com/x.ics").as_deref(),
            Some("https://p01-calendars.icloud.com/x.ics")
        );
        assert_eq!(
            https_of("WEBCAL://Host/Path.ics").as_deref(),
            Some("https://Host/Path.ics"),
            "the path keeps its case"
        );
        assert_eq!(
            https_of("https://calendar.google.com/calendar/ical/a/private-b/basic.ics").as_deref(),
            Some("https://calendar.google.com/calendar/ical/a/private-b/basic.ics")
        );
        assert_eq!(https_of("http://plain.example/x.ics"), None);
        assert_eq!(https_of("file:///C:/x.ics"), None);
    }

    #[test]
    fn the_calendar_setting_holds_one_address_per_line_in_order() {
        assert!(parse_urls("").is_empty());
        assert!(parse_urls(" \n\t\n\r\n").is_empty());
        assert_eq!(
            parse_urls("https://a.example/a.ics"),
            ["https://a.example/a.ics"],
            "one address, as before"
        );
        assert_eq!(
            parse_urls(
                "  https://a.example/a.ics  \n\n https://b.example/b.ics\n\t\r\nhttps://c.example/c.ics\r\n"
            ),
            [
                "https://a.example/a.ics",
                "https://b.example/b.ics",
                "https://c.example/c.ics"
            ]
        );
        assert_eq!(
            parse_urls("https://a.example/a.ics\nhttps://a.example/a.ics\n"),
            ["https://a.example/a.ics"],
            "an address written twice is fetched once"
        );
    }

    fn occ(day: u32, hour: Option<u32>, summary: &str, location: &str) -> Occurrence {
        Occurrence {
            day: NaiveDate::from_ymd_opt(2026, 12, day).unwrap(),
            time: hour.map(|h| NaiveTime::from_hms_opt(h, 0, 0).unwrap()),
            summary: summary.to_string(),
            location: location.to_string(),
        }
    }

    #[test]
    fn events_of_several_feeds_are_merged_in_time_order_and_shown_once() {
        let personal = vec![
            occ(18, Some(12), "Team lunch", ""),
            occ(16, Some(10), "Dentist appointment", "Clinic"),
        ];
        let holidays = vec![
            occ(16, None, "Winter holiday", ""),
            occ(16, Some(10), "Dentist appointment", "Clinic"),
        ];
        let merged = merge(vec![personal, holidays]);
        assert_eq!(
            merged
                .iter()
                .map(|o| o.summary.as_str())
                .collect::<Vec<_>>(),
            ["Winter holiday", "Dentist appointment", "Team lunch"],
            "all-day first, then by time, the shared event once"
        );
        assert!(merge(Vec::new()).is_empty());
        assert_eq!(
            merge(vec![Vec::new(), vec![occ(16, None, "Winter holiday", "")]]).len(),
            1,
            "an empty feed does not hide the others"
        );
    }
}
