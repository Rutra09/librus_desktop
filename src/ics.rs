//! iCalendar export (RFC 5545).
//!
//! Librus gives the calendar dates but no feed, so the way to get the terminarz
//! into a phone is a file you import once. Only what a phone actually needs is
//! emitted: all-day VEVENTs, one per test or event.
//!
//! Two rules do most of the work here and both are easy to get wrong:
//!
//! * text values escape `\`, `;` and `,` and turn newlines into a literal `\n`;
//!   a comma left raw splits a SUMMARY into two fields and the import fails.
//! * content lines are folded at 75 **octets**, not characters, and the fold
//!   may not land inside a UTF-8 sequence — a split `ł` is two invalid bytes and
//!   Google Calendar rejects the whole file.

use chrono::{Datelike, NaiveDate};
use sha2::{Digest, Sha256};

/// One thing that goes into the calendar.
#[derive(Debug, Clone)]
pub struct CalEvent {
    /// Date in `YYYY-MM-DD`; the same string the UI shows.
    pub date: String,
    pub summary: String,
    pub description: String,
    pub category: String,
}

/// Escape a TEXT value per RFC 5545 §3.3.11.
pub fn escape_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 8);
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\r' => {}
            '\n' => out.push_str("\\n"),
            _ => out.push(ch),
        }
    }
    out
}

/// Fold one content line at 75 octets, continuation lines prefixed with a space.
///
/// The budget on continuation lines is 74 octets because the leading space
/// counts toward the limit. Folding happens on a character boundary, so the
/// line can come out shorter than the limit but never invalid.
pub fn fold(line: &str) -> String {
    const LIMIT: usize = 75;
    if line.len() <= LIMIT {
        return line.to_string();
    }

    let mut out = String::with_capacity(line.len() + line.len() / 70 + 8);
    let mut used = 0usize;
    for ch in line.chars() {
        let width = ch.len_utf8();
        // A continuation line starts with a space, so it can only carry 74.
        let budget = if out.is_empty() { LIMIT } else { LIMIT - 1 };
        if used + width > budget {
            out.push_str("\r\n ");
            used = 1;
        }
        out.push(ch);
        used += width;
    }
    out
}

/// `20261112` for an all-day event, or `None` if the date does not parse.
fn compact_date(iso: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(iso.trim(), "%Y-%m-%d").ok()
}

/// Stable id per event: re-importing an updated file replaces the old entry
/// instead of duplicating it, which is what a phone does when the UID matches.
fn uid(event: &CalEvent) -> String {
    let mut hasher = Sha256::new();
    hasher.update(event.date.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(event.summary.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(event.description.as_bytes());
    let digest = hasher.finalize();
    let mut id = String::with_capacity(32);
    for byte in &digest[..16] {
        id.push_str(&format!("{byte:02x}"));
    }
    format!("{id}@librus-front")
}

/// Build the full VCALENDAR. Events with an unparseable date are skipped
/// rather than emitted with a broken DTSTART, which would poison the import.
pub fn build(events: &[CalEvent], stamp: &str) -> String {
    let mut out = String::with_capacity(256 + events.len() * 320);
    out.push_str("BEGIN:VCALENDAR\r\n");
    out.push_str("VERSION:2.0\r\n");
    out.push_str("PRODID:-//Librus Desktop//Terminarz//PL\r\n");
    out.push_str("CALSCALE:GREGORIAN\r\n");
    out.push_str("METHOD:PUBLISH\r\n");
    out.push_str("X-WR-CALNAME:Librus — terminarz\r\n");
    out.push_str("X-WR-TIMEZONE:Europe/Warsaw\r\n");

    for event in events {
        let Some(day) = compact_date(&event.date) else {
            continue;
        };
        let Some(next) = day.succ_opt() else {
            continue;
        };

        out.push_str("BEGIN:VEVENT\r\n");
        out.push_str(&fold(&format!("UID:{}", uid(event))));
        out.push_str("\r\n");
        out.push_str(&fold(&format!("DTSTAMP:{}", stamp)));
        out.push_str("\r\n");
        // All-day: DTEND is exclusive, so it is the following day.
        out.push_str(&fold(&format!(
            "DTSTART;VALUE=DATE:{:04}{:02}{:02}",
            day.year(),
            day.month(),
            day.day()
        )));
        out.push_str("\r\n");
        out.push_str(&fold(&format!(
            "DTEND;VALUE=DATE:{:04}{:02}{:02}",
            next.year(),
            next.month(),
            next.day()
        )));
        out.push_str("\r\n");

        let mut summary = event.summary.trim().to_string();
        if summary.is_empty() {
            summary = "Wydarzenie".to_string();
        }
        out.push_str(&fold(&format!("SUMMARY:{}", escape_text(&summary))));
        out.push_str("\r\n");

        if !event.description.trim().is_empty() {
            out.push_str(&fold(&format!(
                "DESCRIPTION:{}",
                escape_text(event.description.trim())
            )));
            out.push_str("\r\n");
        }
        if !event.category.trim().is_empty() {
            out.push_str(&fold(&format!(
                "CATEGORIES:{}",
                escape_text(event.category.trim())
            )));
            out.push_str("\r\n");
        }

        out.push_str("TRANSP:TRANSPARENT\r\n");
        out.push_str("END:VEVENT\r\n");
    }

    out.push_str("END:VCALENDAR\r\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> CalEvent {
        CalEvent {
            date: "2026-11-12".into(),
            summary: "Sprawdzian: matematyka".into(),
            description: "Dział 3, funkcja liniowa".into(),
            category: "Sprawdzian".into(),
        }
    }

    #[test]
    fn escaping_handles_the_four_specials() {
        assert_eq!(escape_text("a,b"), "a\\,b");
        assert_eq!(escape_text("a;b"), "a\\;b");
        assert_eq!(escape_text("a\\b"), "a\\\\b");
        assert_eq!(escape_text("linia1\nlinia2"), "linia1\\nlinia2");
        // CRLF in the source collapses to one \n, not \n\r.
        assert_eq!(escape_text("a\r\nb"), "a\\nb");
        // Backslash first, so an escaped comma does not double up.
        assert_eq!(escape_text("\\,"), "\\\\\\,");
    }

    #[test]
    fn folding_never_exceeds_75_octets_and_never_splits_a_char() {
        let long: String = "Zażółć gęślą jaźń ".repeat(12);
        let folded = fold(&format!("DESCRIPTION:{}", escape_text(&long)));

        for line in folded.split("\r\n") {
            assert!(
                line.len() <= 75,
                "line of {} octets: {:?}",
                line.len(),
                line
            );
            // Every line must be valid UTF-8 on its own; `str` guarantees it,
            // but the byte check above is the one that matters for the fold.
        }

        // Unfolding (drop the CRLF + single leading space) must reproduce the
        // input exactly, otherwise an import shows mangled text.
        let unfolded = folded.replace("\r\n ", "");
        assert_eq!(unfolded, format!("DESCRIPTION:{}", escape_text(&long)));
    }

    #[test]
    fn short_lines_are_not_touched() {
        assert_eq!(fold("SUMMARY:test"), "SUMMARY:test");
        // Exactly 75 is still legal.
        let exact = "x".repeat(75);
        assert_eq!(fold(&exact), exact);
    }

    #[test]
    fn calendar_is_well_formed_and_dated() {
        let stamp = "20261101T120000Z";
        let out = build(&[sample()], stamp);

        assert!(out.starts_with("BEGIN:VCALENDAR\r\nVERSION:2.0\r\n"));
        assert!(out.ends_with("END:VCALENDAR\r\n"));
        assert!(out.contains("BEGIN:VEVENT\r\n"));
        assert!(out.contains("DTSTART;VALUE=DATE:20261112\r\n"));
        // DTEND is exclusive: the day after.
        assert!(out.contains("DTEND;VALUE=DATE:20261113\r\n"));
        assert!(out.contains("SUMMARY:Sprawdzian: matematyka\r\n"));
        assert!(out.contains(&format!("DTSTAMP:{stamp}\r\n")));
        // Every line ends with CRLF, no bare LF anywhere.
        assert!(!out.replace("\r\n", "").contains('\n'));
    }

    #[test]
    fn uid_is_stable_and_escapes_nothing() {
        let a = uid(&sample());
        let b = uid(&sample());
        assert_eq!(a, b);
        assert!(a.ends_with("@librus-front"));
        assert!(!a.contains('\n'));

        let mut changed = sample();
        changed.date = "2026-11-13".into();
        assert_ne!(uid(&changed), a);
    }

    #[test]
    fn bad_dates_are_skipped_not_emitted() {
        let mut broken = sample();
        broken.date = "12.11.2026".into();
        let out = build(&[broken], "20261101T120000Z");
        assert!(!out.contains("BEGIN:VEVENT"));
        // The envelope still has to be valid.
        assert!(out.starts_with("BEGIN:VCALENDAR"));
        assert!(out.ends_with("END:VCALENDAR\r\n"));
    }

    #[test]
    fn month_end_rolls_into_the_next_month() {
        let mut e = sample();
        e.date = "2026-11-30".into();
        let out = build(&[e], "20261101T120000Z");
        assert!(out.contains("DTEND;VALUE=DATE:20261201\r\n"));
    }

    #[test]
    fn empty_summary_gets_a_placeholder() {
        let mut e = sample();
        e.summary = "   ".into();
        let out = build(&[e], "20261101T120000Z");
        assert!(out.contains("SUMMARY:Wydarzenie\r\n"));
    }
}
