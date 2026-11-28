//! YAML text → `fw_core::spec` types, and the JSON form kept in the config cache.

use fw_core::control::Kind;
use fw_core::spec::{RuleSpec, Settings, TriggerSpec};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// A parsed trigger or rule file.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Parsed {
    Trigger(Box<TriggerSpec>),
    Rule(RuleSpec),
}

impl Parsed {
    pub(crate) fn description(&self) -> Option<&str> {
        match self {
            Parsed::Trigger(s) => s.description.as_deref(),
            Parsed::Rule(s) => s.description.as_deref(),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        match self {
            Parsed::Trigger(s) => s.enabled.unwrap_or(true),
            Parsed::Rule(s) => s.enabled.unwrap_or(true),
        }
    }

    /// The JSON form stored in the config cache, when it round-trips exactly (so a cache hit
    /// can never differ from a fresh parse).
    pub(crate) fn to_cache(&self) -> Option<Value> {
        match self {
            Parsed::Trigger(s) => to_cache(s.as_ref()),
            Parsed::Rule(s) => to_cache(s),
        }
    }

    pub(crate) fn from_cache(kind: Kind, v: Value) -> Option<Self> {
        match kind {
            Kind::Trigger => serde_json::from_value(v).ok().map(|s| Parsed::Trigger(Box::new(s))),
            Kind::Rule => serde_json::from_value(v).ok().map(Parsed::Rule),
        }
    }
}

pub(crate) fn to_cache<T: Serialize + DeserializeOwned + PartialEq>(spec: &T) -> Option<Value> {
    let v = serde_json::to_value(spec).ok()?;
    let back: T = serde_json::from_value(v.clone()).ok()?;
    (back == *spec).then_some(v)
}

pub(crate) fn parse(kind: Kind, text: &str) -> Result<Parsed, String> {
    match kind {
        Kind::Trigger => yaml::<TriggerSpec>(text).map(|s| Parsed::Trigger(Box::new(s))),
        Kind::Rule if is_blank(text) => Err("empty file; a rule needs `on` and `do`".into()),
        Kind::Rule => yaml::<RuleSpec>(text).map(Parsed::Rule),
    }
}

/// Only whitespace, comments and document markers.
fn is_blank(text: &str) -> bool {
    text.lines()
        .map(str::trim)
        .all(|l| l.is_empty() || l.starts_with('#') || l == "---" || l == "...")
}

pub(crate) fn parse_settings(text: &str) -> Result<Settings, String> {
    yaml::<Settings>(text)
}

/// Deserialize one YAML document. The error is serde-saphyr's message with its location text
/// (`… at line 2, column 1`), without the source snippet; messages for the untagged enums are
/// rewritten into something a user can act on.
fn yaml<T: DeserializeOwned>(text: &str) -> Result<T, String> {
    serde_saphyr::from_str_with_options::<T>(text, budget())
        .map_err(|e| friendly(&e.without_snippet().to_string()))
}

/// Limits for one parse, well above any config file but far below serde-saphyr's defaults (64
/// MiB of text, a million events replayed from aliases), which let a 1 KB file with nested
/// anchors and aliases (an "alias bomb") take tens of MB of memory before it is refused. Text
/// replayed from aliases counts against both limits.
fn budget() -> serde_saphyr::Options {
    serde_saphyr::options! {
        budget: serde_saphyr::budget! {
            max_total_scalar_bytes: 4 << 20,
            max_recorded_anchor_bytes: 4 << 20,
        },
        alias_limits: serde_saphyr::alias_limits! {
            max_total_replayed_events: 100_000,
        },
    }
}

fn friendly(msg: &str) -> String {
    const UNTAGGED: &str = "data did not match any variant of untagged enum ";
    let Some(start) = msg.find(UNTAGGED) else {
        return msg.to_string();
    };
    let rest = &msg[start + UNTAGGED.len()..];
    let end = rest.find(|c: char| !c.is_alphanumeric()).unwrap_or(rest.len());
    let hint = match &rest[..end] {
        "RetrySpec" => "`retry` must be a number of attempts or {attempts, backoff}",
        "StdinSpec" => "`stdin` must be text or {template: <name>}",
        "OneOrMany" => "expected a string or a list of strings",
        _ => return msg.to_string(),
    };
    format!("{}{hint}{}", &msg[..start], &rest[end..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_carry_location_text() {
        let e = parse(Kind::Trigger, "every: 2m\nevry: 3\n").unwrap_err();
        assert!(e.contains("unknown field `evry`"), "{e}");
        assert!(e.contains("line 2, column 1"), "{e}");
    }

    #[test]
    fn untagged_messages_are_rewritten() {
        let e = parse(Kind::Rule, "on: a\ndo:\n  - exec: [echo]\n    retry: {attempts: 2, x: 1}\n")
            .unwrap_err();
        assert!(e.starts_with("`retry` must be"), "{e}");
        assert!(e.contains("line 4"), "{e}");
        let e = parse(Kind::Rule, "on: {a: 1}\ndo: []\n").unwrap_err();
        assert!(e.contains("expected a string or a list of strings"), "{e}");
        let e =
            parse(Kind::Rule, "on: a\ndo:\n  - exec: [cat]\n    stdin: {file: x}\n").unwrap_err();
        assert!(e.contains("`stdin` must be text"), "{e}");
    }

    #[test]
    fn empty_file_is_all_defaults() {
        assert_eq!(parse(Kind::Trigger, "# nothing\n").unwrap(), Parsed::Trigger(Box::default()));
        assert_eq!(parse_settings("").unwrap(), Settings::default());
        let e = parse(Kind::Rule, "# todo\n").unwrap_err();
        assert!(e.contains("a rule needs `on` and `do`"), "{e}");
        let e = parse(Kind::Rule, "description: x\n").unwrap_err();
        assert!(e.contains("missing field `on`"), "{e}");
    }

    /// Nested anchors and aliases: `levels` levels of ten aliases each, under a probe's `json`
    /// (any YAML is accepted there), expanding to 1 KB × 10^levels of text.
    fn alias_bomb(levels: usize) -> String {
        let mut y = format!(
            "every: 1m\nprobe:\n  http:\n    url: https://x/\n    json:\n      l0: &l0 \"{}\"\n",
            "x".repeat(1000)
        );
        for l in 1..=levels {
            let refs = vec![format!("*l{}", l - 1); 10].join(", ");
            y.push_str(&format!("      l{l}: &l{l} [{refs}]\n"));
        }
        y
    }

    #[test]
    fn alias_bombs_are_refused_early() {
        // Four levels expand to 10 MB of text, five to 100 MB: both are over the budget.
        for levels in [4, 5] {
            let bomb = alias_bomb(levels);
            assert!(bomb.len() < 1500, "{}", bomb.len());
            let t0 = std::time::Instant::now();
            let e = parse(Kind::Trigger, &bomb).unwrap_err();
            assert!(e.contains("budget") || e.contains("replay"), "{e}");
            assert!(t0.elapsed() < std::time::Duration::from_secs(2), "{:?}", t0.elapsed());
        }
        // Anchors and aliases within the budget still work.
        let p = parse(Kind::Trigger, &alias_bomb(2)).unwrap();
        let Parsed::Trigger(t) = p else { panic!("a trigger") };
        assert!(serde_json::to_string(&t.probe).unwrap().len() > 100_000);
    }

    #[test]
    fn cache_form_round_trips() {
        let p = parse(
            Kind::Trigger,
            "every: 90s\nprobe: {http: {url: 'https://x/', json: {a: [1, 2.5]}}}\n",
        )
        .unwrap();
        let v = p.to_cache().unwrap();
        assert_eq!(Parsed::from_cache(Kind::Trigger, v), Some(p));
        // Sub-millisecond durations don't survive the JSON form, so they are not cached.
        let p = parse(Kind::Trigger, "every: 0.5ms\n").unwrap();
        assert!(p.to_cache().is_none());
    }
}
