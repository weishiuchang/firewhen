//! Capped output capture: keeps the first half and the last half of a stream (SPEC.md §6.1).

use serde_json::Value;

/// Collects a byte stream, keeping at most `cap` bytes: the first `cap / 2` and the last
/// `cap - cap / 2`. Counts every byte seen.
pub(crate) struct Capture {
    head_cap: usize,
    tail_cap: usize,
    head: Vec<u8>,
    /// Ring buffer of the newest bytes once `head` is full. Oldest byte at `tail_pos` when full.
    tail: Vec<u8>,
    tail_pos: usize,
    total: u64,
}

/// A finished capture.
pub(crate) struct Captured {
    pub text: String,
    pub truncated: bool,
    pub bytes: u64,
}

impl Capture {
    pub fn new(cap: usize) -> Self {
        let head_cap = cap / 2;
        Capture {
            head_cap,
            tail_cap: cap - head_cap,
            head: Vec::new(),
            tail: Vec::new(),
            tail_pos: 0,
            total: 0,
        }
    }

    pub fn push(&mut self, mut data: &[u8]) {
        self.total += data.len() as u64;
        if self.head.len() < self.head_cap {
            let take = (self.head_cap - self.head.len()).min(data.len());
            self.head.extend_from_slice(&data[..take]);
            data = &data[take..];
        }
        if data.is_empty() || self.tail_cap == 0 {
            return;
        }
        let tc = self.tail_cap;
        if data.len() >= tc {
            self.tail.clear();
            self.tail.extend_from_slice(&data[data.len() - tc..]);
            self.tail_pos = 0;
            return;
        }
        if self.tail.len() < tc {
            let take = (tc - self.tail.len()).min(data.len());
            self.tail.extend_from_slice(&data[..take]);
            data = &data[take..];
            if data.is_empty() {
                return;
            }
        }
        // Ring is full: overwrite the oldest bytes, wrapping once at most (data.len() < tc).
        let first = (tc - self.tail_pos).min(data.len());
        self.tail[self.tail_pos..self.tail_pos + first].copy_from_slice(&data[..first]);
        let rest = &data[first..];
        if rest.is_empty() {
            self.tail_pos = (self.tail_pos + first) % tc;
        } else {
            self.tail[..rest.len()].copy_from_slice(rest);
            self.tail_pos = rest.len();
        }
    }

    fn tail_ordered(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.tail.len());
        out.extend_from_slice(&self.tail[self.tail_pos..]);
        out.extend_from_slice(&self.tail[..self.tail_pos]);
        out
    }

    /// Decode as UTF-8 (lossily). A truncated capture is `head`, a one-line marker naming the
    /// omitted byte count, then `tail`.
    pub fn finish(mut self) -> Captured {
        let kept = (self.head.len() + self.tail.len()) as u64;
        let truncated = self.total > kept;
        let text = if !truncated {
            let tail = self.tail_ordered();
            self.head.extend_from_slice(&tail);
            utf8_lossy(self.head)
        } else {
            let tail = self.tail_ordered();
            let mut s = utf8_lossy(std::mem::take(&mut self.head));
            s.push_str(&format!("\n… [{} bytes omitted] …\n", self.total - kept));
            s.push_str(&utf8_lossy(tail));
            s
        };
        Captured { text, truncated, bytes: self.total }
    }
}

/// Collect a whole byte slice through a capture of `cap` bytes.
pub(crate) fn capture_all(data: &[u8], cap: usize) -> Captured {
    let mut c = Capture::new(cap);
    c.push(data);
    c.finish()
}

fn utf8_lossy(v: Vec<u8>) -> String {
    String::from_utf8(v).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Whether text plausibly holds one JSON value: its first non-blank character starts one.
pub(crate) fn looks_like_json(s: &str) -> bool {
    matches!(
        s.trim_start().as_bytes().first(),
        Some(b'{' | b'[' | b'"' | b'0'..=b'9' | b'-' | b't' | b'f' | b'n')
    )
}

/// Parse text as JSON when it looks like JSON.
pub(crate) fn parse_json(s: &str) -> Option<Value> {
    if looks_like_json(s) { serde_json::from_str(s).ok() } else { None }
}

/// An error and its sources, deduplicated, joined by `: `.
pub(crate) fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut s = e.to_string();
    let mut src = e.source();
    while let Some(x) = src {
        let t = x.to_string();
        if !t.is_empty() && !s.contains(&t) {
            s.push_str(": ");
            s.push_str(&t);
        }
        src = x.source();
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(cap: usize, chunks: &[&[u8]]) -> Captured {
        let mut c = Capture::new(cap);
        for ch in chunks {
            c.push(ch);
        }
        c.finish()
    }

    #[test]
    fn under_cap_is_exact() {
        let r = feed(10, &[b"abc", b"de", b"fghij"]);
        assert_eq!(r.text, "abcdefghij");
        assert!(!r.truncated);
        assert_eq!(r.bytes, 10);
    }

    #[test]
    fn over_cap_keeps_head_and_tail() {
        let data: Vec<u8> = (0..100u8).map(|i| b'a' + (i % 26)).collect();
        // Feed in odd-sized chunks so the ring wraps at varied offsets.
        for chunk in [1usize, 3, 7, 13, 50, 100] {
            let mut c = Capture::new(10);
            for ch in data.chunks(chunk) {
                c.push(ch);
            }
            let r = c.finish();
            assert!(r.truncated);
            assert_eq!(r.bytes, 100);
            let expect_head = String::from_utf8(data[..5].to_vec()).unwrap();
            let expect_tail = String::from_utf8(data[95..].to_vec()).unwrap();
            assert!(r.text.starts_with(&expect_head), "chunk {chunk}: {}", r.text);
            assert!(r.text.ends_with(&expect_tail), "chunk {chunk}: {}", r.text);
            assert!(r.text.contains("[90 bytes omitted]"), "{}", r.text);
        }
    }

    #[test]
    fn zero_cap() {
        let r = feed(0, &[b"abc"]);
        assert!(r.truncated);
        assert_eq!(r.bytes, 3);
        assert!(!feed(0, &[]).truncated);
    }

    #[test]
    fn lossy_utf8() {
        let r = feed(100, &[&[0x66, 0xff, 0x67]]);
        assert_eq!(r.text, "f\u{fffd}g");
    }

    #[test]
    fn json_detection() {
        assert_eq!(parse_json(" {\"a\":1}\n"), Some(serde_json::json!({"a": 1})));
        assert_eq!(parse_json("42\n"), Some(serde_json::json!(42)));
        assert_eq!(parse_json("true"), Some(serde_json::json!(true)));
        assert_eq!(parse_json("null"), Some(serde_json::Value::Null));
        assert_eq!(parse_json("-1.5"), Some(serde_json::json!(-1.5)));
        assert_eq!(parse_json("hello"), None);
        assert_eq!(parse_json("no changes"), None);
        assert_eq!(parse_json(""), None);
    }
}
