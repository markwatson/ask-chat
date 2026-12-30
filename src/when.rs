//! The `date` filter: a length of time, a period, or a range of periods.

use anyhow::{Result, bail};
use jiff::civil::Date;
use jiff::{Span, Timestamp, ToSpan, ZonedDateTime};

/// Unix milliseconds: an inclusive start and an exclusive end, either open.
pub type Bounds = (Option<i64>, Option<i64>);

/// Parses one of:
/// - a length, `3d`: the last 3 days, up to now
/// - a period, `2026-01`: all of it, in `now`'s time zone
/// - a range, `2026-01..2026-03`: both periods and everything between. Either
///   end may be left out.
pub fn range(s: &str, now: &ZonedDateTime) -> Result<Bounds> {
    let s = s.trim();
    let millis = |(a, b): (Timestamp, Timestamp)| (a.as_millisecond(), b.as_millisecond());
    if let Some(r) = length(s, now) {
        let (a, b) = millis(r);
        return Ok((Some(a), Some(b)));
    }
    let end = |p: &str| -> Result<Option<(i64, i64)>> {
        let p = p.trim();
        if p.is_empty() {
            return Ok(None);
        }
        if length(p, now).is_some() {
            bail!("invalid date {s:?}: {p} is a length of time, so it can't start or end a range");
        }
        match period(p, now) {
            Some(r) => Ok(Some(millis(r))),
            None => bail!(
                "invalid date {p:?}: use a length (12h, 3d, 2w, 6m for months), a period (today, \
                 yesterday, 2026, 2026-01, 2026-01-31, RFC 3339) or a range (2026-01-05..2026-01-10, \
                 2026-01.., ..yesterday)"
            ),
        }
    };
    let (from, to) = match s.split_once("..") {
        Some((from, to)) => (end(from)?, end(to)?),
        None => {
            let p = end(s)?;
            (p, p)
        }
    };
    match (from, to) {
        (None, None) => bail!("invalid date {s:?}: it has no start or end"),
        (Some(a), Some(b)) if a.0 >= b.1 => bail!("invalid date {s:?}: it ends before it starts"),
        _ => Ok((from.map(|r| r.0), to.map(|r| r.1))),
    }
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn length(s: &str, now: &ZonedDateTime) -> Option<(Timestamp, Timestamp)> {
    let (i, unit) = s.char_indices().last()?;
    if !digits(&s[..i]) {
        return None;
    }
    let n: i64 = s[..i].parse().ok()?;
    let span = match unit {
        'h' => Span::new().try_hours(n),
        'd' => Span::new().try_days(n),
        'w' => Span::new().try_weeks(n),
        'm' => Span::new().try_months(n),
        _ => return None,
    };
    let start = now.checked_sub(span.ok()?).ok()?;
    Some((start.timestamp(), now.timestamp()))
}

fn period(s: &str, now: &ZonedDateTime) -> Option<(Timestamp, Timestamp)> {
    let midnight = |d: Date| {
        let z = d.to_zoned_datetime(now.time_zone().clone());
        z.ok().map(|z| z.timestamp())
    };
    let num = |p: &str, len| {
        (p.len() == len && digits(p))
            .then(|| p.parse::<i16>().ok())
            .flatten()
    };
    let parts: Vec<&str> = s.split('-').collect();
    let (start, len) = match parts[..] {
        ["today"] => (now.date(), 1.day()),
        ["yesterday"] => (now.date().yesterday().ok()?, 1.day()),
        [y] if digits(y) => (Date::new(num(y, 4)?, 1, 1).ok()?, 1.year()),
        [y, m] if digits(y) && digits(m) => {
            (Date::new(num(y, 4)?, num(m, 2)? as i8, 1).ok()?, 1.month())
        }
        [y, m, d] if digits(y) && digits(m) && digits(d) => (
            Date::new(num(y, 4)?, num(m, 2)? as i8, num(d, 2)? as i8).ok()?,
            1.day(),
        ),
        _ => {
            // An instant covers its own millisecond, so a range includes it.
            let t: Timestamp = s.parse().ok()?;
            return Some((t, t.checked_add(1.millisecond()).ok()?));
        }
    };
    Some((midnight(start)?, midnight(start.checked_add(len).ok()?)?))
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
        let f = |ms: Option<i64>| ms.map_or("open".to_string(), f);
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
            (
                "2026-01-05..2026-01-10",
                "2026-01-05T00:00",
                "2026-01-11T00:00",
            ),
            ("2025..2026-02", "2025-01-01T00:00", "2026-03-01T00:00"),
            ("yesterday..today", "2026-03-30T00:00", "2026-04-01T00:00"),
            ("today..today", "2026-03-31T00:00", "2026-04-01T00:00"),
            ("2026-01..", "2026-01-01T00:00", "open"),
            ("..yesterday", "open", "2026-03-31T00:00"),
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
            "..",
            "3d..",
            "..3d",
            "2026-02..2026-01",
            "2026-01...2026-02",
            "2026-01..2026-02..2026-03",
            "2026-01..tomorrow",
        ] {
            assert_eq!(show(s), None, "{s:?}");
        }
    }
}
