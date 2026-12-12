//! Calendar source — the zero-OAuth path: poll a **secret iCal (ICS) URL**
//! every 2 minutes. Google and Outlook both hand these out (README
//! "Integrations" has the click-path); no app registration, no OAuth. URL
//! comes from the keychain (`calendar_ics_url`); the loop idles until set.
//!
//! Events (transitions only):
//!   calendar/meeting_soon    {"summary", "minutes_until"}   ≤5 min before
//!   calendar/meeting_started {"summary"}
//!   calendar/meeting_ended
//!
//! Deliberately skipped, per the plan's false-positive traps: all-day
//! events, TRANSP:TRANSPARENT ("free") events, STATUS:CANCELLED.
//!
//! Common daily and weekly recurring events are expanded in a bounded rolling
//! window. Complex BYDAY/RDATE rules fail closed until a full RFC 5545 engine
//! is introduced.

use jiff::{civil::DateTime, tz::TimeZone, Span, Timestamp, ZonedDateTime};
use std::collections::HashSet;
use std::time::Duration;

use crate::events::{Bus, Event};
use crate::secrets;

const SOON_MINUTES: i64 = 5;
const MAX_ICS_BYTES: usize = 5 * 1024 * 1024;

pub fn spawn(bus: Bus, health: crate::health::HealthRegistry) {
    tauri::async_runtime::spawn(async move {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(20))
            .https_only(true)
            .referer(false)
            .redirect(reqwest::redirect::Policy::limited(3))
            .build()
            .expect("calendar HTTP client configuration is valid");
        let mut current: Option<String> = None; // uid of the meeting we're in
        let mut announced = HashSet::new(); // "soon" already fired
        let mut poller = super::Poller::new(&secrets::CALENDAR_CHANGED, 120);
        loop {
            if poller.tick().await {
                current = None;
                announced.clear();
            }
            let url = match secrets::get("calendar_ics_url") {
                Ok(Some(url)) => url,
                Err(message) => {
                    poller.update_health(|| health.failure("calendar", message));
                    continue;
                }
                Ok(None) => {
                    announced.clear();
                    if current.take().is_some() {
                        poller.send(
                            &bus,
                            Event::new("calendar", "meeting_ended", serde_json::Value::Null),
                        );
                    }
                    poller.update_health(|| {
                        health.idle("calendar", "Add an iCalendar URL to connect")
                    });
                    continue;
                }
            };
            let Some(response) = poller.request(fetch(&client, &url)).await else {
                continue;
            };
            let Some(body) = response else {
                poller.update_health(|| health.failure("calendar", "Calendar fetch failed"));
                continue;
            };
            poller.update_health(|| health.success("calendar"));

            let now = Timestamp::now();
            let events = parse_ics(&body, now);

            // "Starting soon": the next event within the warning window.
            for ev in &events {
                let Some(mins) = minutes_until(ev.start, now) else {
                    continue;
                };
                let key = (ev.uid.clone(), ev.start);
                if announced.insert(key) {
                    poller.send(
                        &bus,
                        Event::new(
                            "calendar",
                            "meeting_soon",
                            serde_json::json!({ "summary": ev.summary, "minutes_until": mins }),
                        ),
                    );
                }
            }
            announced.retain(|(_, start)| *start > now);

            // "In a meeting": the ongoing event with the latest start.
            let ongoing = events
                .iter()
                .filter(|e| e.start <= now && now < e.end)
                .max_by_key(|e| e.start);
            match (ongoing, &current) {
                (Some(ev), cur) if cur.as_deref() != Some(ev.uid.as_str()) => {
                    poller.send(
                        &bus,
                        Event::new(
                            "calendar",
                            "meeting_started",
                            serde_json::json!({ "summary": ev.summary }),
                        ),
                    );
                    current = Some(ev.uid.clone());
                }
                (None, Some(_)) => {
                    poller.send(
                        &bus,
                        Event::new("calendar", "meeting_ended", serde_json::Value::Null),
                    );
                    current = None;
                }
                _ => {}
            }
        }
    });
}

async fn fetch(client: &reqwest::Client, url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    let response = client.get(parsed).send().await.ok()?;
    String::from_utf8(super::read_body(response, MAX_ICS_BYTES).await?).ok()
}

fn minutes_until(start: Timestamp, now: Timestamp) -> Option<i64> {
    let seconds = start.as_second() - now.as_second();
    (1..=SOON_MINUTES * 60)
        .contains(&seconds)
        .then_some((seconds + 59) / 60)
}

struct CalEvent {
    uid: String,
    summary: String,
    start: Timestamp,
    end: Timestamp,
}

#[derive(Default)]
struct CalEventDraft {
    start: Option<ZonedDateTime>,
    end: Option<ZonedDateTime>,
    summary: String,
    uid: String,
    skip: bool,
    rrule: Option<String>,
    recurrence_id: Option<Timestamp>,
    excluded: HashSet<Timestamp>,
}

fn occurrence_uid(uid: &str, original_start: Timestamp) -> String {
    format!("{uid}@{}", original_start.as_second())
}

/// Minimal RFC 5545 parse: unfold continuation lines, walk VEVENT blocks,
/// keep timed, opaque, non-cancelled events and common recurrences.
fn parse_ics(body: &str, now: Timestamp) -> Vec<CalEvent> {
    // Unfold: a line starting with space/tab continues the previous line.
    let mut lines: Vec<String> = Vec::new();
    for raw in body.lines() {
        let raw = raw.trim_end_matches('\r');
        if let Some(cont) = raw.strip_prefix(' ').or_else(|| raw.strip_prefix('\t')) {
            if let Some(last) = lines.last_mut() {
                last.push_str(cont);
                continue;
            }
        }
        if !raw.is_empty() {
            lines.push(raw.to_string());
        }
    }

    let mut events = Vec::new();
    let mut recurring = Vec::new();
    let mut replaced = HashSet::new();
    let mut cur: Option<CalEventDraft> = None;
    for line in &lines {
        match line.as_str() {
            "BEGIN:VEVENT" => cur = Some(CalEventDraft::default()),
            "END:VEVENT" => {
                if let Some(mut draft) = cur.take() {
                    // A detached cancellation can omit both DTSTART and DTEND.
                    // It replaces the original slot even when it follows the series.
                    if let Some(original) = draft.recurrence_id {
                        draft.uid = occurrence_uid(&draft.uid, original);
                        replaced.insert(draft.uid.clone());
                    }
                    if let (Some(start), Some(end), false) = (draft.start, draft.end, draft.skip) {
                        if end <= start {
                            continue;
                        }
                        let event = CalEvent {
                            uid: draft.uid,
                            summary: draft.summary,
                            start: start.timestamp(),
                            end: end.timestamp(),
                        };
                        if let Some(rule) = draft.rrule {
                            recurring.extend(
                                expand_recurrence(event, &start, &rule, now)
                                    .into_iter()
                                    .filter(|ev| !draft.excluded.contains(&ev.start)),
                            );
                        } else {
                            events.push(event);
                        }
                    }
                }
            }
            _ => {
                let Some(state) = cur.as_mut() else { continue };
                let Some((name_params, value)) = line.split_once(':') else {
                    continue;
                };
                let name = name_params.split(';').next().unwrap_or("");
                match name {
                    "DTSTART" => state.start = parse_dt(name_params, value),
                    "DTEND" => state.end = parse_dt(name_params, value),
                    "SUMMARY" => state.summary = value.to_string(),
                    "UID" => state.uid = value.to_string(),
                    // The false-positive traps + unexpandable recurrences.
                    "TRANSP" if value == "TRANSPARENT" => state.skip = true,
                    "STATUS" if value == "CANCELLED" => state.skip = true,
                    "RRULE" => state.rrule = Some(value.to_string()),
                    "RECURRENCE-ID" => {
                        state.recurrence_id = parse_dt(name_params, value).map(|dt| dt.timestamp());
                    }
                    "EXDATE" => {
                        for date in value.split(',') {
                            if let Some(exclusion) = parse_dt(name_params, date) {
                                state.excluded.insert(exclusion.timestamp());
                            } else {
                                state.skip = true;
                            }
                        }
                    }
                    "RDATE" => state.skip = true,
                    _ => {}
                }
            }
        }
    }
    events.extend(
        recurring
            .into_iter()
            .filter(|ev| !replaced.contains(&ev.uid)),
    );
    events
}

// Only this poll's ongoing and imminent occurrences matter. Jump directly
// to the current interval, then advance by civil days in the original zone
// so the meeting stays at its local time across daylight saving changes.
fn expand_recurrence(
    event: CalEvent,
    first: &ZonedDateTime,
    rule: &str,
    now: Timestamp,
) -> Vec<CalEvent> {
    let mut fields = std::collections::HashMap::new();
    for part in rule.split(';') {
        let Some((key, value)) = part.split_once('=') else {
            return Vec::new();
        };
        if !matches!(key, "FREQ" | "INTERVAL" | "COUNT" | "UNTIL" | "WKST")
            || fields.insert(key, value).is_some()
        {
            return Vec::new();
        }
    }
    let days = match fields.get("FREQ").copied() {
        Some("DAILY") => 1,
        Some("WEEKLY") => 7,
        _ => return Vec::new(),
    };
    let interval = match fields.get("INTERVAL").unwrap_or(&"1").parse::<i64>() {
        Ok(n @ 1..=365) => n,
        _ => return Vec::new(),
    };
    let count = match fields.get("COUNT") {
        Some(n) => match n.parse::<i64>() {
            Ok(n) if n > 0 => n,
            _ => return Vec::new(),
        },
        None => i64::MAX,
    };
    let until = match fields.get("UNTIL") {
        Some(v) => match parse_dt("UNTIL", v) {
            Some(z) => z.timestamp(),
            None => return Vec::new(),
        },
        None => Timestamp::MAX,
    };
    let step = days * interval;
    let duration = event.end.duration_since(event.start);
    let elapsed = now.as_second() - event.start.as_second();
    let index = (elapsed / (step * 86_400) - 1).max(0);
    let mut out = Vec::new();
    for n in index..(index + 4).min(count) {
        let Ok(local) = first.checked_add(Span::new().days(n * step)) else {
            break;
        };
        let start = local.timestamp();
        if start > until || start.as_second() > now.as_second() + SOON_MINUTES * 60 {
            break;
        }
        let Ok(end) = start.checked_add(duration) else {
            break;
        };
        if end > now {
            out.push(CalEvent {
                uid: occurrence_uid(&event.uid, start),
                summary: event.summary.clone(),
                start,
                end,
            });
        }
    }
    out
}

/// UTC, named IANA time zones, and floating times on the local clock.
/// Skip unknown zones and date-only (all-day) entries.
fn parse_dt(params: &str, value: &str) -> Option<ZonedDateTime> {
    let zone = if value.ends_with('Z') {
        TimeZone::UTC
    } else if let Some(name) = params.split(';').find_map(|p| p.strip_prefix("TZID=")) {
        TimeZone::get(name.trim_matches('"')).ok()?
    } else {
        TimeZone::system()
    };
    let dt = DateTime::strptime("%Y%m%dT%H%M%S", value.strip_suffix('Z').unwrap_or(value)).ok()?;
    dt.to_zoned_datetime(zone).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_timed_event_and_unfolds_summary() {
        let events = parse_ics("BEGIN:VEVENT\nUID:1\nDTSTART:20260717T010000Z\nDTEND:20260717T020000Z\nSUMMARY:Design \n review\nEND:VEVENT", Timestamp::now());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].summary, "Design review");
    }

    #[test]
    fn skips_cancelled_free_and_all_day_events() {
        for extra in ["STATUS:CANCELLED", "TRANSP:TRANSPARENT"] {
            let body = format!("BEGIN:VEVENT\nUID:1\nDTSTART:20260717T010000Z\nDTEND:20260717T020000Z\n{extra}\nEND:VEVENT");
            assert!(parse_ics(&body, Timestamp::now()).is_empty());
        }
        assert!(parse_ics("BEGIN:VEVENT\nUID:1\nDTSTART;VALUE=DATE:20260717\nDTEND;VALUE=DATE:20260718\nEND:VEVENT",Timestamp::now()).is_empty());
    }

    #[test]
    fn daily_recurrence_respects_dst_exclusions_and_limits() {
        let now = "2026-10-03T22:30:00Z".parse().unwrap(); // 09:30 Sydney, first day of DST
        let events = |extra| {
            parse_ics(&format!("BEGIN:VEVENT\nUID:daily\nDTSTART;TZID=Australia/Sydney:20261003T090000\nDTEND;TZID=Australia/Sydney:20261003T100000\nRRULE:FREQ=DAILY{extra}\nEND:VEVENT"), now)
        };
        assert_eq!(
            events(";COUNT=2")[0].start,
            "2026-10-03T22:00:00Z".parse::<Timestamp>().unwrap()
        );
        for extra in [
            ";COUNT=1",
            ";INTERVAL=0",
            ";BYDAY=MO",
            "\nEXDATE;TZID=Australia/Sydney:20261004T090000",
        ] {
            assert!(events(extra).is_empty(), "{extra}");
        }
    }

    #[test]
    fn detached_exceptions_replace_the_original_occurrence_in_either_order() {
        let now = "2026-10-03T22:30:00Z".parse().unwrap();
        let series = "BEGIN:VEVENT\nUID:daily\nDTSTART;TZID=Australia/Sydney:20261003T090000\nDTEND;TZID=Australia/Sydney:20261003T100000\nRRULE:FREQ=DAILY\nEND:VEVENT";
        let exception = "BEGIN:VEVENT\nUID:daily\nRECURRENCE-ID:20261003T220000Z";
        let cancelled = format!("{exception}\nSTATUS:CANCELLED\nEND:VEVENT");
        assert!(parse_ics(&format!("{series}\n{cancelled}"), now).is_empty());
        let moved = format!("{exception}\nDTSTART:20261003T223500Z\nDTEND:20261003T233500Z\nSUMMARY:Moved\nEND:VEVENT");
        let events = parse_ics(&format!("{moved}\n{series}"), now);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].summary, "Moved");
        let another = series.replace("UID:daily", "UID:other");
        assert_eq!(parse_ics(&format!("{cancelled}\n{another}"), now).len(), 1);
    }

    #[test]
    fn only_warn_before_start_and_within_five_minutes() {
        let now = Timestamp::now();
        let offset = |seconds| {
            minutes_until(
                Timestamp::from_second(now.as_second() + seconds).unwrap(),
                now,
            )
        };
        assert_eq!(offset(-30), None);
        assert_eq!(offset(0), None);
        assert_eq!(offset(1), Some(1));
        assert_eq!(offset(300), Some(5));
        assert_eq!(offset(301), None);
    }
}
