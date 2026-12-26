//! Strict 5-field UTC cron parser and exact Gregorian UTC calendar iterator (A24 · P24 / #169).
//!
//! Format: `<minute> <hour> <dom> <month> <dow>` (all evaluated strictly in UTC).
//! Supports `*`, `*/step`, `N`, `A-B`, `A-B/step`, and comma-separated lists. `dow` accepts `0..=7`
//! where both `0` and `7` mean Sunday. Zero external date/cron dependencies.

use std::fmt;

/// Error parsing a 5-field UTC cron expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronError(pub String);

impl fmt::Display for CronError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CronError {}

const MS_PER_MIN: i64 = 60_000;
const SECS_PER_DAY: i64 = 86_400;
/// Search horizon: 8 years in minutes (covers leap years including non-leap century boundaries).
const MAX_SEARCH_MINUTES: i64 = 8 * 366 * 24 * 60;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Field {
    /// Bitset of allowed values (`bit i` means value `i` matches).
    bits: u64,
    wildcard: bool,
}

impl Field {
    fn matches(&self, value: u8) -> bool {
        value < 64 && (self.bits & (1u64 << value)) != 0
    }
}

/// Validated 5-field UTC cron expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronExpr {
    raw: String,
    minute: Field,
    hour: Field,
    dom: Field,
    month: Field,
    dow: Field,
}

impl CronExpr {
    /// Parse a strict 5-field UTC cron expression (`minute hour dom month dow`).
    pub fn parse(input: &str) -> Result<Self, CronError> {
        let trimmed = input.trim();
        if trimmed.is_empty() || trimmed.len() > 256 {
            return Err(CronError(
                "cron expression must be 1..=256 ASCII bytes".into(),
            ));
        }
        if !trimmed.bytes().all(|b| b.is_ascii_graphic() || b == b' ') {
            return Err(CronError(
                "cron expression contains invalid non-ASCII or control characters".into(),
            ));
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() != 5 {
            return Err(CronError(format!(
                "expected 5 UTC cron fields (minute hour dom month dow), got {}",
                parts.len()
            )));
        }
        let minute = parse_field(parts[0], 0, 59, false, "minute")?;
        let hour = parse_field(parts[1], 0, 23, false, "hour")?;
        let dom = parse_field(parts[2], 1, 31, false, "day-of-month")?;
        let month = parse_field(parts[3], 1, 12, false, "month")?;
        let dow = parse_field(parts[4], 0, 6, true, "day-of-week")?;
        Ok(Self {
            raw: parts.join(" "),
            minute,
            hour,
            dom,
            month,
            dow,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Whether the exact UTC minute (`minute_epoch * 60_000`) matches this expression.
    pub fn matches_epoch_minute(&self, epoch_minute: i64) -> bool {
        let total_secs = epoch_minute.saturating_mul(60);
        let days = total_secs.div_euclid(SECS_PER_DAY);
        let secs_in_day = total_secs.rem_euclid(SECS_PER_DAY);
        let hour = (secs_in_day / 3600) as u8;
        let minute = ((secs_in_day % 3600) / 60) as u8;
        if !self.minute.matches(minute) || !self.hour.matches(hour) {
            return false;
        }
        let (_year, month, dom) = civil_from_days(days);
        if !self.month.matches(month) {
            return false;
        }
        // 1970-01-01 was Thursday (dow = 4, where 0 = Sunday).
        let dow = (days + 4).rem_euclid(7) as u8;
        let dom_ok = self.dom.matches(dom);
        let dow_ok = self.dow.matches(dow);
        match (self.dom.wildcard, self.dow.wildcard) {
            (true, true) => true,
            (true, false) => dow_ok,
            (false, true) => dom_ok,
            // Standard POSIX cron semantics: when both dom and dow are restricted, either matches.
            (false, false) => dom_ok || dow_ok,
        }
    }

    /// Return the next matching UTC instant strictly after `after_ms` (aligned to `:00.000`).
    pub fn next_after(&self, after_ms: i64) -> Option<i64> {
        let first_min = after_ms.div_euclid(MS_PER_MIN) + 1;
        self.next_from_minute(first_min)
    }

    /// Return the first matching UTC instant at or after `from_ms` (aligned to `:00.000`).
    pub fn next_at_or_after(&self, from_ms: i64) -> Option<i64> {
        let rem = from_ms.rem_euclid(MS_PER_MIN);
        let first_min = if rem == 0 {
            from_ms.div_euclid(MS_PER_MIN)
        } else {
            from_ms.div_euclid(MS_PER_MIN) + 1
        };
        self.next_from_minute(first_min)
    }

    fn next_from_minute(&self, start_min: i64) -> Option<i64> {
        let mut cur = start_min;
        let limit = start_min.saturating_add(MAX_SEARCH_MINUTES);
        while cur <= limit {
            let total_secs = cur.saturating_mul(60);
            let days = total_secs.div_euclid(SECS_PER_DAY);
            let secs_in_day = total_secs.rem_euclid(SECS_PER_DAY);
            let hour = (secs_in_day / 3600) as u8;
            let minute = ((secs_in_day % 3600) / 60) as u8;
            let (_year, month, dom) = civil_from_days(days);
            let dow = (days + 4).rem_euclid(7) as u8;

            // Fast-skip whole days if month/dom/dow do not match.
            let day_ok = self.month.matches(month)
                && match (self.dom.wildcard, self.dow.wildcard) {
                    (true, true) => true,
                    (true, false) => self.dow.matches(dow),
                    (false, true) => self.dom.matches(dom),
                    (false, false) => self.dom.matches(dom) || self.dow.matches(dow),
                };
            if !day_ok {
                // Jump straight to 00:00 of the next UTC day.
                cur = (days + 1).saturating_mul(24 * 60);
                continue;
            }
            if !self.hour.matches(hour) {
                // Jump straight to the top of the next UTC hour.
                cur = cur.saturating_add(i64::from(60 - minute));
                continue;
            }
            if self.minute.matches(minute) {
                return cur.checked_mul(MS_PER_MIN);
            }
            cur = cur.saturating_add(1);
        }
        None
    }

    /// Collect all matching UTC instants in `[start_inclusive_ms, end_inclusive_ms]`, up to `limit`.
    pub fn occurrences_in_range(
        &self,
        start_inclusive_ms: i64,
        end_inclusive_ms: i64,
        limit: usize,
    ) -> Vec<i64> {
        if start_inclusive_ms > end_inclusive_ms || limit == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut next = self.next_at_or_after(start_inclusive_ms);
        while let Some(ts) = next {
            if ts > end_inclusive_ms || out.len() >= limit {
                break;
            }
            out.push(ts);
            next = self.next_after(ts);
        }
        out
    }
}

fn parse_field(
    token: &str,
    min: u8,
    max: u8,
    allow_sunday_7: bool,
    label: &str,
) -> Result<Field, CronError> {
    if token.is_empty() {
        return Err(CronError(format!("empty {label} field")));
    }
    let wildcard = token == "*";
    let mut bits = 0u64;
    for part in token.split(',') {
        if part.is_empty() {
            return Err(CronError(format!("empty list entry in {label} field")));
        }
        let (range_str, step) = match part.split_once('/') {
            Some((r, s)) => {
                let step: u8 = s
                    .parse()
                    .map_err(|_| CronError(format!("invalid step {s:?} in {label} field")))?;
                if step == 0 {
                    return Err(CronError(format!("step cannot be 0 in {label} field")));
                }
                (r, step)
            }
            None => (part, 1u8),
        };
        let (start, end) = if range_str == "*" {
            (min, max)
        } else if let Some((a, b)) = range_str.split_once('-') {
            let mut s = parse_num(a, min, max, allow_sunday_7, label)?;
            let mut e = parse_num(b, min, max, allow_sunday_7, label)?;
            if allow_sunday_7 && e == 7 {
                // Allow ranges like 5-7 (Fri, Sat, Sun) by setting bit 0 explicitly if needed.
                if s == 7 {
                    s = 0;
                    e = 0;
                } else {
                    bits |= 1u64 << 0;
                    e = 6;
                }
            }
            if s > e {
                return Err(CronError(format!(
                    "inverted range {range_str:?} in {label} field"
                )));
            }
            (s, e)
        } else {
            let mut v = parse_num(range_str, min, max, allow_sunday_7, label)?;
            if allow_sunday_7 && v == 7 {
                v = 0;
            }
            if part.contains('/') { (v, max) } else { (v, v) }
        };
        let mut cur = start;
        while cur <= end {
            bits |= 1u64 << cur;
            match cur.checked_add(step) {
                Some(n) => cur = n,
                None => break,
            }
        }
    }
    if bits == 0 {
        return Err(CronError(format!("no valid values in {label} field")));
    }
    Ok(Field { bits, wildcard })
}

fn parse_num(
    raw: &str,
    min: u8,
    max: u8,
    allow_sunday_7: bool,
    label: &str,
) -> Result<u8, CronError> {
    let val: u8 = raw
        .parse()
        .map_err(|_| CronError(format!("invalid integer {raw:?} in {label} field")))?;
    let upper = if allow_sunday_7 { 7 } else { max };
    if val < min || val > upper {
        return Err(CronError(format!(
            "value {val} out of range {min}..={upper} in {label} field"
        )));
    }
    Ok(val)
}

/// Convert Unix epoch days (1970-01-01 = 0) to proleptic Gregorian `(year, month 1..=12, day 1..=31)`.
/// Howard Hinnant's exact civil-from-days algorithm.
pub(crate) fn civil_from_days(z: i64) -> (i32, u8, u8) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = (y + i64::from(m <= 2)) as i32;
    (year, m as u8, d as u8)
}

/// Convert proleptic Gregorian UTC `(year, month 1..=12, day 1..=31)` to Unix epoch days.
#[cfg(test)]
pub(crate) fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Helper to construct a UTC timestamp in milliseconds for deterministic tests.
#[cfg(test)]
pub(crate) fn utc_ms(year: i32, month: u8, day: u8, hour: u8, min: u8, sec: u8) -> i64 {
    let days = days_from_civil(year, month, day);
    let secs = days * SECS_PER_DAY + i64::from(hour) * 3600 + i64::from(min) * 60 + i64::from(sec);
    secs * 1000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_five_field_utc_cron_and_rejects_malformed() {
        assert!(CronExpr::parse("*/5 * * * *").is_ok());
        assert!(CronExpr::parse("0 9 * * 1-5").is_ok());
        assert!(CronExpr::parse("30 14 1,15 * 0,7").is_ok());
        assert!(CronExpr::parse("").is_err());
        assert!(CronExpr::parse("* * * *").is_err());
        assert!(CronExpr::parse("* * * * * *").is_err());
        assert!(CronExpr::parse("*/0 * * * *").is_err());
        assert!(CronExpr::parse("60 * * * *").is_err());
        assert!(CronExpr::parse("* 24 * * *").is_err());
        assert!(CronExpr::parse("* * 0 * *").is_err());
        assert!(CronExpr::parse("* * * 13 *").is_err());
        assert!(CronExpr::parse("* * * * 8").is_err());
    }

    #[test]
    fn leap_year_and_every_five_minutes_are_exact_in_utc() {
        let expr = CronExpr::parse("*/5 * * * *").unwrap();
        let t0 = utc_ms(2026, 12, 27, 10, 0, 0);
        assert_eq!(expr.next_after(t0), Some(utc_ms(2026, 12, 27, 10, 5, 0)));
        assert_eq!(
            expr.next_at_or_after(t0),
            Some(utc_ms(2026, 12, 27, 10, 0, 0))
        );
        let range = expr.occurrences_in_range(t0, utc_ms(2026, 12, 27, 10, 18, 0), 32);
        assert_eq!(
            range,
            vec![
                utc_ms(2026, 12, 27, 10, 0, 0),
                utc_ms(2026, 12, 27, 10, 5, 0),
                utc_ms(2026, 12, 27, 10, 10, 0),
                utc_ms(2026, 12, 27, 10, 15, 0),
            ]
        );

        // Feb 29 matches 2024 and skips 2025/2026/2027 straight to 2028.
        let leap = CronExpr::parse("0 0 29 2 *").unwrap();
        assert_eq!(
            leap.next_after(utc_ms(2024, 2, 28, 23, 59, 0)),
            Some(utc_ms(2024, 2, 29, 0, 0, 0))
        );
        assert_eq!(
            leap.next_after(utc_ms(2024, 2, 29, 0, 0, 0)),
            Some(utc_ms(2028, 2, 29, 0, 0, 0))
        );
    }

    #[test]
    fn sunday_alias_7_matches_sunday_in_utc() {
        // 2026-12-27 is a Sunday.
        let sun = CronExpr::parse("0 8 * * 7").unwrap();
        assert_eq!(
            sun.next_after(utc_ms(2026, 12, 26, 23, 0, 0)),
            Some(utc_ms(2026, 12, 27, 8, 0, 0))
        );
    }
}
