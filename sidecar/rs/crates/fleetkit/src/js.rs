//! The kept JS semantics (`String#trim`, `decodeURIComponent`, `Number()`, `Math.round`,
//! `JSON.stringify` number values, `Date.parse`, `toISOString`), one copy for the fleet.
//!
//! Core functions need no dependency; `json_number` needs feature `json`, `date_parse` and
//! `iso` need feature `time`.

use crate::radix::digit;

/// ECMAScript WhiteSpace + LineTerminator: the set `String.prototype.trim` strips and regex
/// `\s` matches.
pub fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// `String.prototype.trim`.
pub fn trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

/// Percent-decoding (`decodeURIComponent`): None on invalid UTF-8 or a malformed escape.
/// Both escape bytes must be hex digits, so `%+1` and `%-1` fail as in JS (X1); `+` is kept.
pub fn percent_decode(value: &str) -> Option<String> {
    crate::shared::percent_decode(value, false)
}

/// `Date.parse` for RFC 3339 timestamps and bare `YYYY-MM-DD` dates (UTC midnight).
/// Milliseconds since the epoch.
#[cfg(feature = "time")]
pub fn date_parse(value: &str) -> Option<i64> {
    if let Ok(ts) = value.parse::<jiff::Timestamp>() {
        return Some(ts.as_millisecond());
    }
    let date = value.parse::<jiff::civil::Date>().ok()?;
    if value.len() != 10 {
        return None;
    }
    date.to_zoned(jiff::tz::TimeZone::UTC)
        .ok()
        .map(|z| z.timestamp().as_millisecond())
}

/// `new Date(ms).toISOString()`.
#[cfg(feature = "time")]
pub fn iso(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms)
        .map(|t| t.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_default()
}

/// `Number.MAX_SAFE_INTEGER` (2^53 - 1).
pub const MAX_SAFE_INTEGER: i64 = crate::shared::MAX_SAFE_INTEGER as i64;

/// The `serde_json::Value` for `v`: an integer (`Number::from(i64)`) when `v` is integral and
/// within `±MAX_SAFE_INTEGER` (so `-0.0` becomes `0`), otherwise the f64 number, and `null`
/// for NaN and infinities. The JS print form comes from `jsout::stringify`, which needs no
/// pre-normalisation.
#[cfg(feature = "json")]
pub fn json_number(v: f64) -> serde_json::Value {
    if v.fract() == 0.0 && v.abs() <= MAX_SAFE_INTEGER as f64 {
        serde_json::Value::from(v as i64)
    } else {
        serde_json::Number::from_f64(v).map_or(serde_json::Value::Null, serde_json::Value::Number)
    }
}

/// `Math.round`: the nearest integer, halves toward +infinity. Floor-based rather than
/// `(x + 0.5).floor()`, which rounds `0.49999999999999994` up to 1.
pub fn math_round(x: f64) -> f64 {
    let f = x.floor();
    if x - f >= 0.5 {
        f + 1.0
    } else {
        f
    }
}

/// The value of a `0x`/`0o`/`0b` literal body as JS computes it: every byte must be a digit
/// of `radix` (no sign), accumulated in f64 so wide literals stay finite.
fn radix_literal(digits: &str, radix: u32) -> f64 {
    digits
        .bytes()
        .try_fold(0f64, |acc, b| {
            digit(b, radix).map(|d| acc * f64::from(radix) + f64::from(d))
        })
        .unwrap_or(f64::NAN)
}

/// `Number(s)` for strings: trimmed, empty → 0, decimal/exponent/`0x`/`0o`/`0b`/`Infinity`
/// forms, anything else NaN.
pub fn number(s: &str) -> f64 {
    let s = trim(s);
    if s.is_empty() {
        return 0.0;
    }
    let radix = |p: &str, r| {
        let digits = s.get(2..).unwrap_or("");
        if s.len() > 2 && s.as_bytes()[..2].eq_ignore_ascii_case(p.as_bytes()) && !digits.is_empty()
        {
            Some(radix_literal(digits, r))
        } else {
            None
        }
    };
    if let Some(v) = radix("0x", 16)
        .or_else(|| radix("0o", 8))
        .or_else(|| radix("0b", 2))
    {
        return v;
    }
    match s {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    if !s
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-'))
        || !s.bytes().any(|b| b.is_ascii_digit())
    {
        return f64::NAN;
    }
    s.parse().unwrap_or(f64::NAN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_is_byte_safe_on_multibyte_prefixes() {
        for s in ["€1", "0€", "é1", "0x€", "€€"] {
            assert!(number(s).is_nan(), "{s}");
        }
        assert_eq!(number("0X1f"), 31.0);
    }

    #[test]
    fn trims() {
        assert_eq!(trim("\u{FEFF} a\u{3000}\n"), "a");
    }

    #[cfg(feature = "time")]
    #[test]
    fn dates() {
        assert_eq!(date_parse("1970-01-02"), Some(86_400_000));
        assert_eq!(date_parse("1970-01-01T00:00:01Z"), Some(1000));
        assert_eq!(date_parse("nope"), None);
        assert_eq!(iso(1500), "1970-01-01T00:00:01.500Z");
    }

    #[cfg(feature = "json")]
    #[test]
    fn json_numbers() {
        use serde_json::json;
        assert_eq!(json_number(3.0), json!(3));
        assert_eq!(json_number(-0.0), json!(0));
        assert_eq!(json_number(1.5), json!(1.5));
        assert_eq!(json_number(f64::NAN), json!(null));
        assert_eq!(json_number(f64::INFINITY), json!(null));
        assert_eq!(
            json_number(9_007_199_254_740_992.0),
            json!(9_007_199_254_740_992.0)
        );
        assert_eq!(
            json_number(9_007_199_254_740_991.0),
            json!(9_007_199_254_740_991_i64)
        );
    }

    /// Boundary pins: integers up to 2^53-1 (either sign) become i64, beyond stay f64.
    #[cfg(feature = "json")]
    #[test]
    fn json_number_boundary() {
        use serde_json::json;
        assert_eq!(MAX_SAFE_INTEGER, (1 << 53) - 1);
        assert_eq!(
            json_number(-9_007_199_254_740_991.0),
            json!(-9_007_199_254_740_991_i64)
        );
        assert_eq!(
            json_number(-9_007_199_254_740_992.0),
            json!(-9_007_199_254_740_992.0)
        );
        assert_eq!(
            json_number(9_007_199_254_740_994.0),
            json!(9_007_199_254_740_994.0)
        );
        assert!(json_number(9_007_199_254_740_992.0).as_i64().is_none());
    }

    /// `%` escapes: malformed, truncated and non-UTF-8 reject; `+` is left alone.
    #[test]
    fn percent_decode_rules() {
        assert_eq!(percent_decode("a+b%20c").as_deref(), Some("a+b c"));
        assert_eq!(percent_decode("%"), None);
        assert_eq!(percent_decode("%4"), None);
        assert_eq!(percent_decode("%ff"), None);
    }

    #[test]
    fn rounding() {
        assert_eq!(math_round(2.5), 3.0);
        assert_eq!(math_round(-2.5), -2.0);
        assert_eq!(math_round(0.49999999999999994), 0.0);
    }

    #[test]
    fn number_matches_js() {
        for (s, v) in [
            ("", 0.0),
            (" 12 ", 12.0),
            ("1e2", 100.0),
            ("0x10", 16.0),
            ("1.5", 1.5),
        ] {
            assert_eq!(number(s), v, "{s}");
        }
        for s in ["abc", "1a", "-", "inf", "."] {
            assert!(number(s).is_nan(), "{s}");
        }
    }

    /// X1: signs inside an escape or a radix literal are not digits (Bun-measured).
    #[test]
    fn x1_signs_are_not_digits() {
        assert_eq!(percent_decode("%+1"), None);
        assert_eq!(percent_decode("%-1"), None);
        assert_eq!(percent_decode("%2B").as_deref(), Some("+"));
        assert_eq!(percent_decode("%1"), None);
        assert_eq!(percent_decode("%zz"), None);
        for s in ["0x+f", "0X-1", "0b+1", "0o+7"] {
            assert!(number(s).is_nan(), "{s}");
        }
    }

    /// Wide radix literals stay finite: `Number("0x10000000000000000")` = 18446744073709552000.
    #[test]
    fn wide_radix_literals_accumulate_in_f64() {
        assert_eq!(number("0x10000000000000000"), 18_446_744_073_709_552_000.0);
        assert_eq!(number("0b11"), 3.0);
        assert_eq!(number("0o17"), 15.0);
    }
}
