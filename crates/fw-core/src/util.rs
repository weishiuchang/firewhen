//! Time, ids, hashing, names, durations, byte sizes and JSON sizes.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// `PATH` for the commands firewhen starts (exec steps, probes, stream triggers): `bin_dir`
/// first, then the inherited PATH.
pub fn command_path(bin_dir: &std::path::Path) -> std::ffi::OsString {
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::iter::once(bin_dir.to_path_buf()).chain(std::env::split_paths(&inherited));
    std::env::join_paths(dirs).unwrap_or_else(|_| {
        // A PATH entry containing ':' can't be joined; keep the inherited PATH verbatim.
        let mut p = bin_dir.as_os_str().to_owned();
        p.push(":");
        p.push(&inherited);
        p
    })
}

/// Current wall-clock time in unix milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Current wall-clock time in unix seconds.
pub fn now_secs() -> i64 {
    now_ms().div_euclid(1000)
}

static LAST_ID: AtomicI64 = AtomicI64::new(0);

/// Time-ordered unique id: unix ms × 1024 plus a counter (monotonic within the process).
pub fn new_id() -> i64 {
    let base = now_ms() << 10;
    let mut last = LAST_ID.load(Ordering::Relaxed);
    loop {
        let next = if base > last { base } else { last + 1 };
        match LAST_ID.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(actual) => last = actual,
        }
    }
}

/// The unix ms an id was created at.
pub fn id_time_ms(id: i64) -> i64 {
    id >> 10
}

/// The smallest id [`new_id`] returns at unix ms `ms`. A record whose id is taken right after
/// its time (runs, events) has an id at least this, so a lower time bound is also an id bound.
pub fn min_id_at(ms: i64) -> i64 {
    ms.saturating_mul(1 << 10)
}

/// About the length of `v` as compact JSON, without serializing it (string escapes are not
/// counted): for size budgets.
pub fn json_len(v: &Value) -> usize {
    match v {
        Value::Null | Value::Bool(_) => 5,
        Value::Number(_) => 8,
        Value::String(s) => s.len() + 2,
        Value::Array(a) => 2 + a.iter().map(|v| json_len(v) + 1).sum::<usize>(),
        Value::Object(m) => 2 + m.iter().map(|(k, v)| k.len() + 4 + json_len(v)).sum::<usize>(),
    }
}

/// What stands in for JSON whose compact `text` is too long:
/// `{"truncated": true, "bytes": <text length>, "head": <the text's start>}`, itself at most `max`
/// bytes as JSON (`max` of at least 256).
pub fn truncated_json(text: &str, max: usize) -> Value {
    let mut cut = max.saturating_sub(256).min(text.len());
    loop {
        cut = text.floor_char_boundary(cut);
        let marker =
            serde_json::json!({"truncated": true, "bytes": text.len(), "head": &text[..cut]});
        let len = marker.to_string().len();
        if len <= max || cut == 0 {
            return marker;
        }
        cut -= (len - max).min(cut);
    }
}

/// Content hash used for ETags, `If-Match` and config snapshots (32 lowercase hex chars).
pub fn content_hash(bytes: &[u8]) -> String {
    format!("{:032x}", xxhash_rust::xxh3::xxh3_128(bytes))
}

/// [`content_hash`] of everything `r` yields, read in 64 KB pieces (for large files).
pub fn content_hash_of(mut r: impl std::io::Read) -> std::io::Result<String> {
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    let mut buf = vec![0; 64 << 10];
    loop {
        match r.read(&mut buf) {
            Ok(0) => return Ok(format!("{:032x}", h.digest128())),
            Ok(n) => h.update(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Object names: `^[a-z0-9][a-z0-9_-]{0,63}$`.
pub fn valid_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

/// Parse `500ms`, `30s`, `2m`, `1h`, `1d`, combinations like `1h30m`, or a bare integer (seconds).
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let t = s.trim();
    if t.is_empty() {
        return Err("empty duration".into());
    }
    if let Ok(n) = t.parse::<u64>() {
        return Ok(Duration::from_secs(n));
    }
    let bad = || format!("invalid duration `{s}` (examples: 500ms, 30s, 2m, 1h30m)");
    let mut total = Duration::ZERO;
    let mut num = String::new();
    let mut chars = t.chars().peekable();
    let mut parts = 0;
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        if c.is_whitespace() {
            continue;
        }
        let mut unit = c.to_string();
        while let Some(&n) = chars.peek() {
            if n.is_ascii_alphabetic() {
                unit.push(n);
                chars.next();
            } else {
                break;
            }
        }
        let v: f64 = num.parse().map_err(|_| bad())?;
        num.clear();
        let secs = match unit.as_str() {
            "ms" => v / 1000.0,
            "s" => v,
            "m" => v * 60.0,
            "h" => v * 3600.0,
            "d" => v * 86400.0,
            _ => return Err(bad()),
        };
        total = Duration::try_from_secs_f64(secs)
            .ok()
            .and_then(|d| total.checked_add(d))
            .ok_or_else(|| format!("duration `{s}` is out of range"))?;
        parts += 1;
    }
    if !num.is_empty() || parts == 0 {
        return Err(bad());
    }
    Ok(total)
}

/// Format a duration compactly (`250ms`, `45s`, `2m`, `1h30m`, `2d`).
pub fn format_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms == 0 {
        return "0s".into();
    }
    if !ms.is_multiple_of(1000) {
        return format!("{ms}ms");
    }
    let mut s = d.as_secs();
    let mut out = String::new();
    for (unit, size) in [("d", 86400), ("h", 3600), ("m", 60), ("s", 1)] {
        if s >= size {
            out.push_str(&format!("{}{unit}", s / size));
            s %= size;
        }
    }
    out
}

/// Parse `64KB`, `512MB`, `5GB` (powers of 1024; `KiB` etc. also accepted) or a bare integer.
pub fn parse_bytes(s: &str) -> Result<u64, String> {
    let t = s.trim();
    let split = t.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let v: f64 = num.parse().map_err(|_| format!("invalid size `{s}` (examples: 64KB, 5GB)"))?;
    let mult: u64 = match unit.trim().to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1 << 10,
        "M" | "MB" | "MIB" => 1 << 20,
        "G" | "GB" | "GIB" => 1 << 30,
        "T" | "TB" | "TIB" => 1 << 40,
        _ => return Err(format!("invalid size unit in `{s}`")),
    };
    Ok((v * mult as f64) as u64)
}

/// Format a byte count with a 1024-based unit (`64KB`, `5GB`, `1.5MB`).
pub fn format_bytes(n: u64) -> String {
    let units = [("TB", 1u64 << 40), ("GB", 1 << 30), ("MB", 1 << 20), ("KB", 1 << 10)];
    for (u, size) in units {
        if n >= size {
            let v = n as f64 / size as f64;
            return if v.fract() == 0.0 {
                format!("{}{u}", v as u64)
            } else {
                format!("{v:.1}{u}")
            };
        }
    }
    format!("{n}B")
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StrOrNum {
    S(String),
    N(u64),
}

/// A duration in config files: a string like `2m` or an integer number of seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Dur(pub Duration);

impl Serialize for Dur {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format_duration(self.0))
    }
}

impl<'de> Deserialize<'de> for Dur {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match StrOrNum::deserialize(d)? {
            StrOrNum::S(s) => parse_duration(&s).map(Dur).map_err(serde::de::Error::custom),
            StrOrNum::N(n) => Ok(Dur(Duration::from_secs(n))),
        }
    }
}

/// A byte size in config files: a string like `5GB` or an integer number of bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct ByteSize(pub u64);

impl Serialize for ByteSize {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format_bytes(self.0))
    }
}

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match StrOrNum::deserialize(d)? {
            StrOrNum::S(s) => parse_bytes(&s).map(ByteSize).map_err(serde::de::Error::custom),
            StrOrNum::N(n) => Ok(ByteSize(n)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streamed_hash_matches() {
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        assert_eq!(content_hash_of(&data[..]).unwrap(), content_hash(&data));
        assert_eq!(content_hash_of(&b""[..]).unwrap(), content_hash(b""));
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("30").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_duration("2d").unwrap(), Duration::from_secs(172800));
        assert!(parse_duration("5x").is_err());
        assert!(parse_duration("m").is_err());
        assert!(parse_duration("").is_err());
        assert!(parse_duration("99999999999999999999999d").is_err());
        assert_eq!(format_duration(Duration::from_millis(250)), "250ms");
        assert_eq!(format_duration(Duration::from_secs(5400)), "1h30m");
        assert_eq!(format_duration(Duration::from_secs(45)), "45s");
    }

    #[test]
    fn bytes() {
        assert_eq!(parse_bytes("5GB").unwrap(), 5 << 30);
        assert_eq!(parse_bytes("64KB").unwrap(), 64 << 10);
        assert_eq!(parse_bytes("100").unwrap(), 100);
        assert!(parse_bytes("5XB").is_err());
        assert_eq!(format_bytes(5 << 30), "5GB");
    }

    #[test]
    fn ids_are_monotonic() {
        let t = now_ms();
        let a = new_id();
        let b = new_id();
        assert!(b > a);
        assert!((id_time_ms(b) - now_ms()).abs() < 1000);
        assert!(a >= min_id_at(t));
        assert_eq!(id_time_ms(min_id_at(t)), t);
        assert_eq!(min_id_at(i64::MAX), i64::MAX);
    }

    #[test]
    fn json_sizes() {
        let v = serde_json::json!({"a": [1, "xy", null], "b": {"c": true}});
        let real = v.to_string().len();
        assert!(json_len(&v) >= real / 2 && json_len(&v) <= real * 2, "{} vs {real}", json_len(&v));
        let text = "\"".repeat(10_000);
        let marker = truncated_json(&text, 1024);
        assert!(marker.to_string().len() <= 1024, "{}", marker.to_string().len());
        assert_eq!((&marker["truncated"], &marker["bytes"]), (&Value::Bool(true), &10_000.into()));
        assert!(marker["head"].as_str().unwrap().len() > 100);
        let wide = "é".repeat(1000);
        assert!(truncated_json(&wide, 300)["head"].as_str().unwrap().starts_with('é'));
    }

    #[test]
    fn names() {
        assert!(valid_name("wce-5xx"));
        assert!(valid_name("a_1"));
        assert!(!valid_name("Bad"));
        assert!(!valid_name("-x"));
        assert!(!valid_name(""));
    }
}
