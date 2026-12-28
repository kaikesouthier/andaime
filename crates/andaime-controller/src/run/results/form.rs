//! What the files a project writes for its owner's page have in common: plain texts of a sensible
//! length, days and moments, and a reason a person understands when one cannot be read.
//!
//! Whoever wrote the file, it is untrusted: the panel shows all of it as text.

use crate::run::budget::utc_day;

/// The most of a reason that is told.
const REASON_CHARS: usize = 240;
/// A clock that is a little ahead, or another time zone, is no fault.
const AHEAD_MS: i64 = 24 * 3_600_000;

/// Characters that show nothing, or turn the text around them.
fn unseen(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

/// `text` without the space around it, if it is one line of at most `max` characters.
pub(super) fn line(what: &str, text: &str, max: usize) -> Result<String, String> {
    let text = text.trim();
    if text.chars().any(unseen) {
        return Err(format!("`{what}` holds a line break or a character that cannot be seen"));
    }
    short(what, text, max)
}

/// As [`line`], for a text that may go over several lines.
pub(super) fn lines(what: &str, text: &str, max: usize) -> Result<String, String> {
    let text = text.replace("\r\n", "\n");
    let text = text.trim();
    if text.chars().any(|c| unseen(c) && !matches!(c, '\n' | '\t')) {
        return Err(format!("`{what}` holds a character that cannot be seen"));
    }
    short(what, text, max)
}

fn short(what: &str, text: &str, max: usize) -> Result<String, String> {
    match text.chars().count() {
        n if n > max => Err(format!("`{what}` has {n} characters; at most {max} fit")),
        _ => Ok(text.to_owned()),
    }
}

/// `text`, unless it is empty.
pub(super) fn some(what: &str, text: String) -> Result<String, String> {
    if text.is_empty() { Err(format!("`{what}` is empty")) } else { Ok(text) }
}

/// When something was, in Unix milliseconds: a day, or a moment with its time zone.
///
/// # Errors
/// It is neither, or it is still to come.
pub(super) fn when(what: &str, text: &str, now: i64) -> Result<i64, String> {
    let at = moment(text)
        .ok_or_else(|| format!("`{what}` is no day and no moment: write `2026-12-26` or `2026-12-26T14:05:00Z`"))?;
    if at > now.saturating_add(AHEAD_MS) { Err(format!("`{what}` is still to come")) } else { Ok(at) }
}

fn moment(text: &str) -> Option<i64> {
    let (day, clock) = text.split_once('T').map_or((text, None), |(day, clock)| (day, Some(clock)));
    let mut parts = day.split('-');
    let (year, month, date) = (digits(parts.next()?, 4)?, digits(parts.next()?, 2)?, digits(parts.next()?, 2)?);
    // The days since 1970, by the calendar (Howard Hinnant's `days_from_civil`).
    let y = if month <= 2 { year - 1 } else { year };
    let (era, of_era) = (y.div_euclid(400), y.rem_euclid(400));
    let of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + date - 1;
    let days = era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468;
    let midnight = days * 86_400_000;
    // A day that the month does not have would count as one of the next.
    (utc_day(midnight) == day).then_some(())?;
    Some(midnight + clock.map_or(Some(0), of_day)?)
}

/// `14:05:00Z` or `14:05+02:00`, in milliseconds after midnight in UTC.
fn of_day(clock: &str) -> Option<i64> {
    let (clock, zone) = if let Some(clock) = clock.strip_suffix('Z') {
        (clock, 0)
    } else {
        let (clock, zone) = clock.split_at_checked(clock.rfind(['+', '-'])?)?;
        let (hours, minutes) = zone.get(1..)?.split_once(':')?;
        let minutes = digits(hours, 2)? * 60 + digits(minutes, 2)?;
        (clock, if zone.starts_with('-') { -minutes } else { minutes })
    };
    let mut parts = clock.split(':');
    let (hours, minutes) = (digits(parts.next()?, 2)?, digits(parts.next()?, 2)?);
    let seconds = match parts.next() {
        Some(seconds) => digits(seconds.split('.').next()?, 2)?,
        None => 0,
    };
    let fits = parts.next().is_none() && hours < 24 && minutes < 60 && seconds < 61 && zone.abs() < 24 * 60;
    fits.then_some(((hours * 60 + minutes - zone) * 60 + seconds) * 1000)
}

fn digits(text: &str, len: usize) -> Option<i64> {
    if text.len() == len && text.bytes().all(|b| b.is_ascii_digit()) { text.parse().ok() } else { None }
}

/// Why JSON is not in the form, in words for a person, without the place.
pub(super) fn reason(error: &serde_json::Error) -> String {
    let mut text = error.to_string();
    if let Some(at) = text.rfind(" at line ") {
        text.truncate(at);
    }
    for (of_rust, plain) in [
        ("floating point `", "the number `"),
        ("integer `", "the number `"),
        ("string \"", "the text \""),
        ("expected f64", "expected a number"),
        ("expected u64", "expected a whole number that is not below 0"),
        ("expected u32", "expected a whole number that is not below 0"),
        ("expected a sequence", "expected a list"),
        ("expected a string", "expected a text"),
        ("invalid type: ", "it has the wrong type: "),
        ("EOF while parsing", "it ends in the middle of"),
    ] {
        text = text.replace(of_rust, plain);
    }
    if let Some(at) = text.find("expected struct ") {
        text.truncate(at);
        text.push_str("expected an object `{…}`");
    }
    told(&text)
}

/// A list is no object, although it could be read as one by the order of its fields.
pub(super) fn object(text: &str) -> Result<&str, String> {
    if text.trim_start().starts_with('[') {
        return Err("it has the wrong type: a list, expected an object `{…}`".into());
    }
    Ok(text)
}

/// A reason as it is told: it may quote what the file says.
pub(super) fn told(text: &str) -> String {
    let seen: String = text.chars().map(|c| if unseen(c) { ' ' } else { c }).collect();
    match seen.char_indices().nth(REASON_CHARS) {
        Some((at, _)) => format!("{}…", seen.get(..at).unwrap_or_default()),
        None => seen,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_and_moments_are_read_and_nothing_else() {
        let now = 1_798_300_000_000;
        for (text, ms) in [
            ("1970-01-01", 0),
            ("2024-02-29", 1_709_164_800_000),
            ("2026-12-26", 1_798_243_200_000),
            ("2026-12-26T14:05:00Z", 1_798_293_900_000),
            ("2026-12-26T14:05Z", 1_798_293_900_000),
            ("2026-12-26T14:05:00.123Z", 1_798_293_900_000),
            ("2026-12-26T16:05:00+02:00", 1_798_293_900_000),
            ("2026-12-26T11:05:00-03:00", 1_798_293_900_000),
        ] {
            assert_eq!(when("at", text, now), Ok(ms), "{text}");
        }
        for bad in [
            "",
            "today",
            "26.12.2026",
            "2026-2-3",
            "2026-02-30",
            "2025-02-29",
            "2026-13-01",
            "2026-12-26T14:05",
            "2026-12-26T25:00Z",
            "2026-12-26T14Z",
            "2026-12-26T14:05:00+2",
            "2026-12-26T",
            "-026-12-26",
            "2026-12-26-1x",
            "2026-12-26T14:05:00é",
        ] {
            assert!(when("at", bad, now).unwrap_err().contains("no day and no moment"), "{bad}");
        }
        assert_eq!(when("at", "2027-12-26", now).unwrap_err(), "`at` is still to come");
        assert!(when("at", "2026-12-27", now).is_ok(), "it is tomorrow somewhere");
    }

    #[test]
    fn a_text_is_seen_as_it_is_or_refused() {
        assert_eq!(line("title", "  <img onerror=x>  ", 40).unwrap(), "<img onerror=x>", "the panel shows it as text");
        assert!(line("title", "abc", 2).unwrap_err().contains("has 3 characters; at most 2 fit"));
        assert_eq!(line("title", "ação", 4).unwrap(), "ação", "characters, not bytes");
        for hidden in ["a\nb", "a\u{202e}b", "a\u{0}b", "a\u{200b}b"] {
            assert!(line("title", hidden, 40).unwrap_err().contains("cannot be seen"), "{hidden:?}");
        }
        assert_eq!(lines("note", "a\r\nb\tc\n", 40).unwrap(), "a\nb\tc");
        assert!(lines("note", "a\u{202e}b", 40).is_err());
        assert!(some("title", String::new()).is_err());
        assert_eq!(told(&"x".repeat(500)).chars().count(), REASON_CHARS + 1);
        assert_eq!(told("a\u{202e}\nb"), "a  b");
    }
}
