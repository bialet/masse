//! The clock the model is told about.
//!
//! The system prompt is a cacheable prefix, so the date must not live there: a
//! session left open past midnight would keep reporting yesterday, and putting
//! "now" in the prefix would invalidate the provider's prompt cache on every
//! turn. The date and timezone are therefore injected as a leading `<env>`
//! block on the user turn, rebuilt every time.
//!
//! `MASSE_NOW` pins the instant so a date-dependent bug can be reproduced and a
//! date-sensitive conversation can be deterministic. The pin only changes what
//! the model is told; the app and the tools still see the real clock.

use std::sync::Once;

use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveDateTime, TimeZone};

/// Pins the clock the model sees.
///
/// Accepts RFC 3339 (`2026-11-29T14:03:11-03:00`) or an offset-less local value
/// (`2026-11-29 14:03:11`, `2026-11-29T14:03`, `2026-11-29` = local midnight).
/// The zone itself comes from the standard `TZ` variable, which `chrono::Local`
/// already honours. A malformed value is reported once and the real clock is
/// used, so a typo never silently fakes a date.
pub const NOW_ENV: &str = "MASSE_NOW";

/// Offset-less forms accepted besides RFC 3339.
const LOCAL_FORMATS: [&str; 3] = ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M"];

/// Parse a `MASSE_NOW` value. `None` when empty or malformed.
pub fn parse_pinned(spec: &str) -> Option<DateTime<FixedOffset>> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    if let Ok(at) = DateTime::parse_from_rfc3339(spec) {
        return Some(at);
    }
    for format in LOCAL_FORMATS {
        if let Ok(naive) = NaiveDateTime::parse_from_str(spec, format) {
            return local_instant(naive);
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(spec, "%Y-%m-%d") {
        return local_instant(date.and_hms_opt(0, 0, 0)?);
    }
    None
}

/// Interpret a wall-clock time in the local zone.
///
/// `earliest()` covers the DST gap, where a local time does not exist.
fn local_instant(naive: NaiveDateTime) -> Option<DateTime<FixedOffset>> {
    Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|at| at.fixed_offset())
}

/// The instant to show the model and whether `MASSE_NOW` pinned it.
pub fn current() -> (DateTime<FixedOffset>, bool) {
    resolve(std::env::var(NOW_ENV).ok().as_deref())
}

/// Resolve a `MASSE_NOW` spec against the real clock, split out from the
/// environment so the override can be tested without mutating the process.
fn resolve(spec: Option<&str>) -> (DateTime<FixedOffset>, bool) {
    let Some(spec) = spec.filter(|s| !s.trim().is_empty()) else {
        return (Local::now().fixed_offset(), false);
    };
    match parse_pinned(spec) {
        Some(at) => (at, true),
        None => {
            warn_bad_pin(spec);
            (Local::now().fixed_offset(), false)
        }
    }
}

fn warn_bad_pin(spec: &str) {
    static WARN: Once = Once::new();
    WARN.call_once(|| {
        eprintln!("[masse] warning: {NOW_ENV}={spec:?} is not a date; using the real clock");
    });
}

/// The IANA name of the local zone, when it can be determined.
///
/// `TZ` wins because it is what `chrono::Local` reads; otherwise the
/// `/etc/localtime` link names the zone on both macOS and Linux.
pub fn tz_name() -> Option<String> {
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim().trim_start_matches(':');
        if !tz.is_empty() {
            return Some(tz.to_string());
        }
    }
    let link = std::fs::read_link("/etc/localtime").ok()?;
    let text = link.to_string_lossy();
    let rest = &text[text.find("zoneinfo/")? + "zoneinfo/".len()..];
    let name = rest.trim_end_matches('/');
    (!name.is_empty()).then(|| name.to_string())
}

/// Render the block for one instant. `tz` is the display name, if known.
pub fn render(at: DateTime<FixedOffset>, tz: Option<&str>, pinned: bool) -> String {
    let weekday = at.format("%A");
    let note = if pinned { ", pinned by MASSE_NOW" } else { "" };
    let offset = at.format("UTC%:z");
    let mut out = format!(
        "<env>\nnow: {} ({weekday}{note})\n",
        at.format("%Y-%m-%dT%H:%M:%S%:z")
    );
    match tz {
        Some(name) => out.push_str(&format!("tz: {name} ({offset})\n")),
        None => out.push_str(&format!("tz: local ({offset})\n")),
    }
    out.push_str("</env>");
    out
}

/// The `<env>` block for the current turn.
pub fn turn_block() -> String {
    let (at, pinned) = current();
    render(at, tz_name().as_deref(), pinned)
}

/// Prefix `text` with the current `<env>` block.
///
/// Called on every user turn so the date is never stale. The block is part of
/// the in-memory message only, never of the stored event, so `session.csv`
/// keeps exactly what the user typed.
pub fn with_block(text: &str) -> String {
    format!("{}\n\n{text}", turn_block())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_supported_forms() {
        let rfc = parse_pinned("2026-11-29T14:03:11-03:00").unwrap();
        assert_eq!(
            rfc.format("%Y-%m-%dT%H:%M:%S%:z").to_string(),
            "2026-11-29T14:03:11-03:00"
        );
        assert!(parse_pinned("2026-11-29T17:03:11Z").is_some());
        assert!(parse_pinned("2026-11-29 07:30:00").is_some());
        assert!(parse_pinned("2026-11-29T07:30").is_some());

        // A bare date is local midnight, not UTC midnight.
        let day = parse_pinned("2026-11-29").unwrap();
        assert_eq!(day.format("%H:%M:%S").to_string(), "00:00:00");

        for bad in ["", "   ", "tomorrow", "2026-13-01", "next friday"] {
            assert!(parse_pinned(bad).is_none(), "{bad:?} should not parse");
        }
    }

    #[test]
    fn block_carries_iso_time_weekday_and_zone() {
        let at = parse_pinned("2026-11-29T14:03:11-03:00").unwrap();
        assert_eq!(
            render(at, Some("America/Argentina/Buenos_Aires"), false),
            "<env>\n\
             now: 2026-11-29T14:03:11-03:00 (Sunday)\n\
             tz: America/Argentina/Buenos_Aires (UTC-03:00)\n\
             </env>"
        );
        // An unknown zone still states the offset.
        assert!(render(at, None, false).contains("tz: local (UTC-03:00)"));
    }

    #[test]
    fn a_pinned_clock_says_so() {
        let at = parse_pinned("2026-11-29T14:03:11-03:00").unwrap();
        let block = render(at, None, true);
        assert!(block.contains("(Sunday, pinned by MASSE_NOW)"));
    }

    #[test]
    fn the_override_wins_over_the_clock() {
        let (at, pinned) = resolve(Some("2026-11-29T14:03:11-03:00"));
        assert!(pinned);
        assert_eq!(
            at.format("%Y-%m-%dT%H:%M:%S%:z").to_string(),
            "2026-11-29T14:03:11-03:00"
        );

        // Unset, blank or malformed: the real clock, honestly reported.
        for spec in [None, Some(""), Some("   "), Some("not a date")] {
            let (_, pinned) = resolve(spec);
            assert!(!pinned, "{spec:?} must not look pinned");
        }
    }

    #[test]
    fn the_user_text_survives_the_block() {
        let wrapped = with_block("build me a guestbook");
        assert!(wrapped.starts_with("<env>\nnow: "));
        assert!(wrapped.contains("\n</env>\n\n"));
        assert!(wrapped.ends_with("\n\nbuild me a guestbook"));
        // The block is regenerated, not accumulated.
        assert_eq!(wrapped.matches("<env>").count(), 1);
    }
}
