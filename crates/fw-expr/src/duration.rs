//! `dur("1h30m")`: the config duration syntax (SPEC.md §4), in whole seconds.
//!
//! Same grammar as `fw_core::util::parse_duration` (which this crate cannot depend on): a bare
//! integer is seconds; otherwise numbers with units `ms`, `s`, `m`, `h`, `d`, optionally combined
//! and separated by whitespace.

/// Parse `s` into seconds (fractional parts kept).
pub(crate) fn parse_secs(s: &str) -> Result<f64, String> {
    let t = s.trim();
    if t.is_empty() {
        return Err("empty duration".into());
    }
    if let Ok(n) = t.parse::<u64>() {
        return Ok(n as f64);
    }
    let bad = || format!("invalid duration `{s}` (examples: 500ms, 30s, 2m, 1h30m)");
    let mut total = 0.0f64;
    let mut num = String::new();
    let mut parts = 0;
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        if c.is_whitespace() {
            continue;
        }
        let mut unit = String::from(c);
        while let Some(&n) = chars.peek() {
            if !n.is_ascii_alphabetic() {
                break;
            }
            unit.push(n);
            chars.next();
        }
        let v: f64 = num.parse().map_err(|_| bad())?;
        num.clear();
        total += match unit.as_str() {
            "ms" => v / 1000.0,
            "s" => v,
            "m" => v * 60.0,
            "h" => v * 3600.0,
            "d" => v * 86400.0,
            _ => return Err(bad()),
        };
        parts += 1;
    }
    if !num.is_empty() || parts == 0 {
        return Err(bad());
    }
    if !total.is_finite() || total >= i64::MAX as f64 {
        return Err(format!("duration `{s}` is too large"));
    }
    Ok(total)
}

/// Whole seconds, truncated (`500ms` → 0).
pub(crate) fn parse_whole_secs(s: &str) -> Result<i64, String> {
    parse_secs(s).map(|v| v.trunc() as i64)
}

#[cfg(test)]
mod tests {
    use super::parse_whole_secs as p;

    #[test]
    fn grammar() {
        assert_eq!(p("30"), Ok(30));
        assert_eq!(p("500ms"), Ok(0));
        assert_eq!(p("1500ms"), Ok(1));
        assert_eq!(p("90s"), Ok(90));
        assert_eq!(p("2m"), Ok(120));
        assert_eq!(p("1h30m"), Ok(5400));
        assert_eq!(p("1h 30m"), Ok(5400));
        assert_eq!(p("1d"), Ok(86400));
        assert_eq!(p("1.5h"), Ok(5400));
        for bad in ["", "m", "5x", "10m5", "-5m", "1.2.3s", "99999999999999999999999d"] {
            assert!(p(bad).is_err(), "{bad}");
        }
    }
}
