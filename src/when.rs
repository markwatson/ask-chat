//! Date filters: a word or date becomes a half-open range of unix milliseconds.

use anyhow::{Result, bail};
use jiff::civil::Date;
use jiff::{Span, Timestamp, ToSpan, ZonedDateTime};

/// Parses `s` into `[start, end)`. Periods are in `now`'s time zone; relative
/// forms (`3d`) run from that long ago until now.
pub fn range(s: &str, now: &ZonedDateTime) -> Result<(i64, i64)> {
    let s = s.trim();
    match parse(s, now) {
        Some((a, b)) => Ok((a.as_millisecond(), b.as_millisecond())),
        None => bail!(
            "invalid date {s:?}: use today, yesterday, 12h, 3d, 2w, 6m (months), 2026, 2026-01, 2026-01-31 or RFC 3339"
        ),
    }
}

fn parse(s: &str, now: &ZonedDateTime) -> Option<(Timestamp, Timestamp)> {
    let day = |d: Date| {
        d.to_zoned_datetime(now.time_zone().clone())
            .ok()
            .map(|z| z.timestamp())
    };
    let period = |start: Date, len: Span| Some((day(start)?, day(start.checked_add(len).ok()?)?));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());

    match s {
        "today" => return period(now.date(), 1.day()),
        "yesterday" => return period(now.date().yesterday().ok()?, 1.day()),
        _ => {}
    }
    if let Some((i, unit)) = s.char_indices().last()
        && digits(&s[..i])
    {
        let n: i64 = s[..i].parse().ok()?;
        let span = match unit {
            'h' => Span::new().try_hours(n),
            'd' => Span::new().try_days(n),
            'w' => Span::new().try_weeks(n),
            'm' => Span::new().try_months(n),
            _ => return year_or_none(s, digits, period),
        };
        return Some((
            now.checked_sub(span.ok()?).ok()?.timestamp(),
            now.timestamp(),
        ));
    }
    let parts: Vec<&str> = s.split('-').collect();
    if parts.iter().all(|p| digits(p)) {
        let num = |p: &str, len| (p.len() == len).then(|| p.parse::<i16>().ok()).flatten();
        return match parts[..] {
            [y, m] => period(Date::new(num(y, 4)?, num(m, 2)? as i8, 1).ok()?, 1.month()),
            [y, m, d] => period(
                Date::new(num(y, 4)?, num(m, 2)? as i8, num(d, 2)? as i8).ok()?,
                1.day(),
            ),
            _ => None,
        };
    }
    // An instant covers its own millisecond, so `until` includes it.
    let t: Timestamp = s.parse().ok()?;
    Some((t, t.checked_add(1.millisecond()).ok()?))
}

fn year_or_none(
    s: &str,
    digits: impl Fn(&str) -> bool,
    period: impl Fn(Date, Span) -> Option<(Timestamp, Timestamp)>,
) -> Option<(Timestamp, Timestamp)> {
    if s.len() != 4 || !digits(s) {
        return None;
    }
    period(Date::new(s.parse().ok()?, 1, 1).ok()?, 1.year())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(s: &str) -> Option<(String, String)> {
        let now: ZonedDateTime = "2026-03-31T15:30:00[America/New_York]".parse().unwrap();
        let (a, b) = range(s, &now).ok()?;
        let f = |ms| {
            Timestamp::from_millisecond(ms)
                .unwrap()
                .to_zoned_datetime(now.time_zone().clone())
                .strftime("%Y-%m-%dT%H:%M")
                .to_string()
        };
        Some((f(a), f(b)))
    }

    #[test]
    fn ranges() {
        for (s, a, b) in [
            ("today", "2026-03-31T00:00", "2026-04-01T00:00"),
            ("yesterday", "2026-03-30T00:00", "2026-03-31T00:00"),
            ("2h", "2026-03-31T13:30", "2026-03-31T15:30"),
            ("3d", "2026-03-28T15:30", "2026-03-31T15:30"),
            ("1w", "2026-03-24T15:30", "2026-03-31T15:30"),
            ("1m", "2026-02-28T15:30", "2026-03-31T15:30"),
            ("2025", "2025-01-01T00:00", "2026-01-01T00:00"),
            ("2025-12", "2025-12-01T00:00", "2026-01-01T00:00"),
            // 23 hours long: clocks went forward
            ("2026-03-08", "2026-03-08T00:00", "2026-03-09T00:00"),
            (
                "2026-03-31T12:00:00-04:00",
                "2026-03-31T12:00",
                "2026-03-31T12:00",
            ),
        ] {
            assert_eq!(show(s), Some((a.into(), b.into())), "{s}");
        }
    }

    #[test]
    fn rejects_everything_else() {
        for s in [
            "",
            "d",
            "tomorrow",
            "3x",
            "-3d",
            "3 d",
            "26",
            "20261",
            "2026-1",
            "2026-13",
            "2026-02-30",
            "2026-01-01-01",
            "2026-03-31T12:00:00",
            "99999999999999999999d",
            "9999999d",
            "é",
            "3é",
        ] {
            assert_eq!(show(s), None, "{s:?}");
        }
    }
}
