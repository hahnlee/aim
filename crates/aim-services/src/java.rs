//! Values as Java parses and prints them, for the services' shell
//! commands and dumps.

use std::fmt::{Display, UpperExp};

use aim_binder_host::parcel::{
    EX_ILLEGAL_ARGUMENT, EX_NULL_POINTER, EX_SECURITY, EX_UNSUPPORTED_OPERATION, Exception,
};

/// `Float.toString` or `Double.toString`.
pub(crate) fn float<T: Copy + Display + UpperExp + Into<f64>>(v: T) -> String {
    let d: f64 = v.into();
    if d.is_infinite() {
        return if d > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if d.is_nan() {
        return "NaN".into();
    }
    if d != 0.0 && !(1e-3..1e7).contains(&d.abs()) {
        let text = format!("{v:E}");
        return if text.contains('.') {
            text
        } else {
            text.replacen('E', ".0E", 1)
        };
    }
    let text = format!("{v}");
    if text.contains('.') {
        text
    } else {
        text + ".0"
    }
}

/// `Integer.parseInt` or `Long.parseLong`, or its exception as `toString`
/// prints it.
pub(crate) fn parse_int<T: std::str::FromStr>(s: &str) -> Result<T, String> {
    s.parse().map_err(|_| number_format(s))
}

/// `Float.parseFloat` or `Double.parseDouble` of a decimal with an
/// optional `f` or `d` suffix, `NaN` or `Infinity`, around blanks.
pub(crate) fn parse_float<T: std::str::FromStr>(s: &str) -> Result<T, String> {
    let t = s.trim();
    let number = t.strip_suffix(['f', 'F', 'd', 'D']).unwrap_or(t);
    let body = number.strip_prefix(['+', '-']).unwrap_or(number);
    let decimal = body.starts_with(|c: char| c.is_ascii_digit() || c == '.')
        && body
            .chars()
            .all(|c| c.is_ascii_digit() || ".eE+-".contains(c));
    if decimal || matches!(t.trim_start_matches(['+', '-']), "NaN" | "Infinity") {
        if let Ok(v) = number.parse() {
            return Ok(v);
        }
    }
    Err(if t.is_empty() {
        "java.lang.NumberFormatException: empty String".into()
    } else {
        number_format(s)
    })
}

fn number_format(s: &str) -> String {
    format!("java.lang.NumberFormatException: For input string: \"{s}\"")
}

/// An exception as its `toString` prints it.
pub(crate) fn exception(e: &Exception) -> String {
    let class = match e.code {
        EX_SECURITY => "java.lang.SecurityException",
        EX_ILLEGAL_ARGUMENT => "java.lang.IllegalArgumentException",
        EX_NULL_POINTER => "java.lang.NullPointerException",
        EX_UNSUPPORTED_OPERATION => "java.lang.UnsupportedOperationException",
        _ => "java.lang.IllegalStateException",
    };
    format!("{class}: {}", e.message)
}

/// `android.util.TimeUtils.formatDuration`.
pub(crate) fn duration(ms: i64) -> String {
    if ms == 0 {
        return "0".into();
    }
    let total = (ms.unsigned_abs() / 1000).min(i32::MAX as u64);
    let mut text = String::from(if ms > 0 { "+" } else { "-" });
    for (amount, unit) in [
        (total / 86400, "d"),
        (total / 3600 % 24, "h"),
        (total / 60 % 60, "m"),
        (total % 60, "s"),
    ] {
        if amount > 0 || text.len() > 1 {
            text += &format!("{amount}{unit}");
        }
    }
    text + &format!("{}ms", ms.unsigned_abs() % 1000)
}

/// `TimeUtils.logTimeOfDay` of an epoch millisecond.
pub(crate) fn log_time_of_day(ms: i64) -> String {
    let secs = ms.div_euclid(1000) as libc::time_t;
    // SAFETY: localtime_r fills the zeroed struct from a valid time.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm
    };
    format!(
        "{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        ms.rem_euclid(1000)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_print_as_java_prints_them() {
        assert_eq!(float(f32::NAN), "NaN");
        assert_eq!(float(48.9f32), "48.9");
        assert_eq!(float(100.0f32), "100.0");
        assert_eq!(float(0.0f64), "0.0");
        assert_eq!(float(1e7f64), "1.0E7");
        assert_eq!(float(1.5e-4f64), "1.5E-4");
        assert_eq!(float(f64::NEG_INFINITY), "-Infinity");
    }

    #[test]
    fn numbers_parse_as_java_parses_them() {
        assert_eq!(parse_float("41.5f"), Ok(41.5f32));
        assert_eq!(parse_float(" -2 "), Ok(-2.0f64));
        assert_eq!(parse_float("-Infinity"), Ok(f32::NEG_INFINITY));
        assert!(parse_float::<f32>("NaN").unwrap().is_nan());
        for bad in ["inf", "abc", "--1", ""] {
            assert!(parse_float::<f32>(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_int("7"), Ok(7));
        assert_eq!(
            parse_int::<i32>("x"),
            Err("java.lang.NumberFormatException: For input string: \"x\"".into())
        );
    }

    #[test]
    fn durations_print_as_time_utils_prints_them() {
        assert_eq!(duration(0), "0");
        assert_eq!(duration(5), "+5ms");
        assert_eq!(duration(1000), "+1s0ms");
        assert_eq!(duration(600_000), "+10m0s0ms");
        assert_eq!(duration(-86_400_001), "-1d0h0m0s1ms");
    }
}
