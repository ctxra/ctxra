//! Small shared helpers: clock formatting, JS-compatible number serialization,
//! and the human-readable amount formatters used in budget messages and the CLI.

use chrono::{Datelike, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};
use serde::Serializer;

pub use crate::tokens::js_f64_string;

/// Number formatting for the config error messages (`>= 0`, `<= 65535`).
pub fn fmt_config_number(f: f64) -> String {
    js_f64_string(f)
}

pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// RFC3339 UTC timestamp with milliseconds, e.g. `2026-12-30T01:00:00.000Z`
/// (the shape `Date#toISOString()` produces).
pub fn iso_string(ms: i64) -> String {
    match Utc.timestamp_millis_opt(ms).single() {
        Some(dt) => dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        None => "1970-01-01T00:00:00.000Z".to_string(),
    }
}

/// Best-effort mirror of `Date.parse`: RFC3339, naive local date-times, and dates.
pub fn parse_iso_ms(text: &str) -> Option<i64> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(t) {
        return Some(dt.timestamp_millis());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(t, fmt) {
            if let Some(dt) = Local.from_local_datetime(&ndt).single() {
                return Some(dt.timestamp_millis());
            }
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(t, "%Y-%m-%d") {
        if let Some(ndt) = d.and_hms_opt(0, 0, 0) {
            return Some(Utc.from_utc_datetime(&ndt).timestamp_millis());
        }
    }
    None
}

/// Local-time day key, e.g. `2026-12-30`. Caps reset at local midnight.
pub fn day_key_of(ms: i64) -> String {
    match Local.timestamp_millis_opt(ms).single() {
        Some(dt) => format!("{:04}-{:02}-{:02}", dt.year(), dt.month(), dt.day()),
        None => "1970-01-01".to_string(),
    }
}

/// Local-time month key, e.g. `2026-12`.
pub fn month_key_of(ms: i64) -> String {
    match Local.timestamp_millis_opt(ms).single() {
        Some(dt) => format!("{:04}-{:02}", dt.year(), dt.month()),
        None => "1970-01".to_string(),
    }
}

/// Local midnight at the start of the day, or of the month, that `ms` is in.
pub fn local_start_ms(ms: i64, of_month: bool) -> i64 {
    let day = Local.timestamp_millis_opt(ms).single();
    let day = day.map(|at| at.date_naive());
    day.and_then(|day| if of_month { day.with_day(1) } else { Some(day) })
        .and_then(|day| day.and_hms_opt(0, 0, 0))
        .and_then(|start| Local.from_local_datetime(&start).earliest())
        .map_or(ms, |start| start.timestamp_millis())
}

/// UTC `YYYYMMDD`, used by handoff packet ids.
pub fn utc_yyyymmdd(ms: i64) -> String {
    match Utc.timestamp_millis_opt(ms).single() {
        Some(dt) => format!("{:04}{:02}{:02}", dt.year(), dt.month(), dt.day()),
        None => "19700101".to_string(),
    }
}

/// Serialize an f64 like JavaScript's `JSON.stringify` would: integral values
/// lose the `.0`, non-finite values become `null`.
pub fn ser_js_f64<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    if value.is_finite() {
        if value.fract() == 0.0 && value.abs() < 9.007_199_254_740_992e15 {
            serializer.serialize_i64(*value as i64)
        } else {
            serializer.serialize_f64(*value)
        }
    } else {
        serializer.serialize_none()
    }
}

pub fn ser_js_opt_f64<S: Serializer>(
    value: &Option<f64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(v) => ser_js_f64(v, serializer),
        None => serializer.serialize_none(),
    }
}

/// `1234567` → `1,234,567` (en-US grouping like `Number#toLocaleString('en-US')`).
pub fn group_thousands(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if neg {
        format!("-{}", out)
    } else {
        out
    }
}

fn group_thousands_f64(value: f64) -> String {
    let rounded = value.round();
    if rounded.is_finite() && rounded.abs() < 9.007_199_254_740_992e15 {
        group_thousands(rounded as i64)
    } else {
        format!("{}", value.round())
    }
}

/// `fmtAmount(isUsd, value)` from the FinOps engine's decision messages.
pub fn fmt_amount(is_usd: bool, value: f64) -> String {
    if is_usd {
        fmt_usd(value)
    } else {
        format!("{} tok", group_thousands_f64(value))
    }
}

/// Compact token count for the CLI (`2.00M`, `12.3k`, `512`).
pub fn fmt_tokens(value: f64) -> String {
    if value >= 1_000_000_000.0 {
        format!("{:.2}B", value / 1_000_000_000.0)
    } else if value >= 1_000_000.0 {
        format!("{:.2}M", value / 1_000_000.0)
    } else if value >= 1_000.0 {
        format!("{:.1}k", value / 1_000.0)
    } else {
        format!("{}", value.round() as i64)
    }
}

/// USD amount (`$8,504.54`, or `$0.0412` below a dollar).
pub fn fmt_usd(value: f64) -> String {
    if value >= 1.0 {
        let fixed = format!("{:.2}", value);
        let (dollars, cents) = fixed.split_at(fixed.len() - 3);
        match dollars.parse() {
            Ok(dollars) => format!("${}{}", group_thousands(dollars), cents),
            Err(_) => format!("${fixed}"), // infinite, or too big to group
        }
    } else {
        format!("${:.4}", value)
    }
}

/// Ratio as a percentage (`76.9%`), or `∞` for an exceeded zero cap.
pub fn fmt_pct(ratio: f64) -> String {
    if !ratio.is_finite() {
        "∞".to_string()
    } else {
        format!("{:.1}%", ratio * 100.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_string_has_millis_and_z() {
        assert_eq!(iso_string(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_string(1_798_592_400_000), "2026-12-30T01:00:00.000Z");
    }

    #[test]
    fn parse_iso_round_trips() {
        let ms = parse_iso_ms("2026-12-30T01:00:00.000Z").unwrap();
        assert_eq!(iso_string(ms), "2026-12-30T01:00:00.000Z");
        assert!(parse_iso_ms("not-a-date").is_none());
    }

    #[test]
    fn amount_formatters() {
        assert_eq!(fmt_amount(true, 25.0), "$25.00");
        assert_eq!(fmt_amount(true, 0.01234), "$0.0123");
        assert_eq!(fmt_amount(false, 2000.0), "2,000 tok");
        assert_eq!(fmt_amount(false, 1234567.4), "1,234,567 tok");
        assert_eq!(fmt_tokens(2_000_000.0), "2.00M");
        assert_eq!(fmt_tokens(1234.0), "1.2k");
        assert_eq!(fmt_tokens(42.0), "42");
        assert_eq!(fmt_usd(25.0), "$25.00");
        assert_eq!(fmt_usd(0.5), "$0.5000");
        assert_eq!(fmt_usd(999.99), "$999.99");
        assert_eq!(fmt_usd(999.996), "$1,000.00");
        assert_eq!(fmt_usd(8504.54), "$8,504.54");
        assert_eq!(fmt_usd(1234567.891), "$1,234,567.89");
        assert_eq!(fmt_amount(true, 8504.54), "$8,504.54");
        assert_eq!(fmt_pct(0.769), "76.9%");
        assert_eq!(fmt_pct(f64::INFINITY), "∞");
    }

    #[test]
    fn day_and_month_keys_use_local_time() {
        let ms = parse_iso_ms("2026-12-30T01:00:00.000Z").unwrap();
        assert_eq!(day_key_of(ms).len(), 10);
        assert_eq!(month_key_of(ms).len(), 7);
        assert_eq!(utc_yyyymmdd(ms), "20261230");
    }
}
