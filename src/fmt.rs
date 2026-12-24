//! Formatting, numeric, and time helpers (`:g`, paise, median, rounding, ISO datetimes).

use std::time::{SystemTime, UNIX_EPOCH};

use chrono::NaiveDateTime;

/// Formats a float like Python's `{value:g}` (default 6 significant digits, trimming trailing zeros).
pub fn fmt_g(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-inf".to_string()
        } else {
            "inf".to_string()
        };
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0".to_string()
        } else {
            "0".to_string()
        };
    }

    let neg = value.is_sign_negative();
    let abs = value.abs();
    let exp = abs.log10().floor() as i32;
    let prefix = if neg { "-" } else { "" };

    if (-4..6).contains(&exp) {
        let decimals = (5 - exp).max(0) as usize;
        let raw = format!("{abs:.decimals$}");
        // Rounding may carry to 10^6 (e.g. 999999.9 -> 1000000); check scientific threshold.
        if raw.split('.').next().is_some_and(|int| int.len() > 6) {
            return format_sci(neg, abs);
        }
        let trimmed = if raw.contains('.') {
            raw.trim_end_matches('0').trim_end_matches('.')
        } else {
            raw.as_str()
        };
        format!("{prefix}{trimmed}")
    } else {
        format_sci(neg, abs)
    }
}

fn format_sci(neg: bool, abs: f64) -> String {
    let raw = format!("{abs:.5e}");
    let (mantissa, exp_str) = raw.split_once('e').unwrap();
    let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
    let exp: i32 = exp_str.parse().unwrap();
    let sign = if exp < 0 { '-' } else { '+' };
    let exp_abs = exp.unsigned_abs();
    let prefix = if neg { "-" } else { "" };
    format!("{prefix}{mantissa}e{sign}{exp_abs:02}")
}

/// Formats a paise integer into rupees: `3000 -> "₹30"`, `13250 -> "₹132.50"`.
pub fn rupees_from_paise(paise: i64) -> String {
    if paise % 100 == 0 {
        format!("₹{}", paise / 100)
    } else {
        format!("₹{:.2}", paise as f64 / 100.0)
    }
}

/// Parses a naive ISO-8601 datetime (`T` or space separator, optional fractional seconds).
pub fn parse_naive_datetime(s: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f"))
        .ok()
}

pub fn now_epoch_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn round_decimals(value: f64, places: i32) -> f64 {
    let factor = 10_f64.powi(places);
    (value * factor).round() / factor
}

/// Median of a non-empty slice, matching Python's `statistics.median`.
pub fn median_f64(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[mid])
    } else {
        Some((sorted[mid - 1] + sorted[mid]) / 2.0)
    }
}

/// Upper-cases the first Unicode scalar value, leaving the rest unchanged (matches `f"{s[:1].upper()}{s[1:]}"`).
pub fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => {
            let mut out = first.to_uppercase().to_string();
            out.push_str(chars.as_str());
            out
        }
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_g_matches_python() {
        assert_eq!(fmt_g(0.0), "0");
        assert_eq!(fmt_g(60.0), "60");
        assert_eq!(fmt_g(100.0), "100");
        assert_eq!(fmt_g(132.5), "132.5");
        assert_eq!(fmt_g(132.50), "132.5");
        assert_eq!(fmt_g(1.5), "1.5");
        assert_eq!(fmt_g(0.35), "0.35");
        assert_eq!(fmt_g(1000.0), "1000");
        assert_eq!(fmt_g(1500.0), "1500");
        assert_eq!(fmt_g(1990.0), "1990");
        assert_eq!(fmt_g(1_000_000.0), "1e+06");
        assert_eq!(fmt_g(0.0001), "0.0001");
        assert_eq!(fmt_g(0.00001), "1e-05");
        assert_eq!(fmt_g(-42.25), "-42.25");
    }

    #[test]
    fn paise_formatting() {
        assert_eq!(rupees_from_paise(3000), "₹30");
        assert_eq!(rupees_from_paise(13250), "₹132.50");
        assert_eq!(rupees_from_paise(22000), "₹220");
    }

    #[test]
    fn parses_naive_datetimes() {
        let dt = parse_naive_datetime("2026-10-05T09:15:30").unwrap();
        assert_eq!(parse_naive_datetime("2026-10-05 09:15:30"), Some(dt));
        assert!(parse_naive_datetime("2026-10-05T09:15:30.123456").is_some());
        assert_eq!(parse_naive_datetime("not-a-date"), None);
    }

    #[test]
    fn median_odd_and_even() {
        assert_eq!(median_f64(&[]), None);
        assert_eq!(median_f64(&[4.0]), Some(4.0));
        assert_eq!(median_f64(&[10.0, 2.0, 4.0]), Some(4.0));
        assert_eq!(median_f64(&[1.0, 2.0, 3.0, 4.0]), Some(2.5));
    }

    #[test]
    fn capitalize_first_char() {
        assert_eq!(capitalize_first("cow milk"), "Cow milk");
        assert_eq!(capitalize_first(""), "");
        assert_eq!(capitalize_first("bread"), "Bread");
    }
}
