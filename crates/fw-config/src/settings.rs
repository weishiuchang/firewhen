//! `firewhen.yaml`: validation, defaults and environment overrides (SPEC.md §4.1).

use fw_core::spec::{FileWatchMode, McpServerSpec, Settings};
use fw_core::util::valid_name;
use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

/// Defaults from SPEC.md §4.1.
pub mod defaults {
    use std::time::Duration;
    pub const LISTEN: &str = "127.0.0.1:7790";
    pub const HISTORY_MAX_BYTES: u64 = 5 << 30;
    pub const OUTPUT_MAX_BYTES: u64 = 64 << 10;
    pub const MAX_CONCURRENT_ACTIONS: usize = 16;
    pub const FILE_POLL_INTERVAL: Duration = Duration::from_secs(2);
    pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(300);
    /// Smallest accepted `history_max_bytes`.
    pub const HISTORY_MIN_BYTES: u64 = 1 << 20;
}

/// Settings with every default and environment override applied.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveSettings {
    /// `FIREWHEN_LISTEN`, else `listen`, else `127.0.0.1:7790`.
    pub listen: String,
    /// `allowed_hosts` plus the comma list in `FIREWHEN_ALLOWED_HOSTS`.
    pub allowed_hosts: Vec<String>,
    pub history_max_bytes: u64,
    pub output_max_bytes: u64,
    /// See [`effective_tz`](crate::effective_tz).
    pub tz: chrono_tz::Tz,
    /// Where `tz` came from.
    pub tz_source: TzSource,
    pub max_concurrent_actions: usize,
    /// `FIREWHEN_FILE_WATCH` (`native`/`poll`), else `file_watch`, else native.
    pub file_watch: FileWatchMode,
    pub file_poll_interval: Duration,
    pub sample_interval: Duration,
    pub mcp_servers: BTreeMap<String, McpServerSpec>,
    pub paused: bool,
    /// Serve the web page (default true).
    pub web: bool,
    /// The trigger emitted when a run fails (SPEC.md §8.2).
    pub failures: Option<String>,
}

impl EffectiveSettings {
    /// Resolve against the process environment and the system's time zone.
    pub fn resolve(s: &Settings) -> Self {
        Self::resolve_with(s, &ProcessEnv)
    }

    /// Resolve with `env` as the environment (tests pass a closure: no system time zone).
    pub(crate) fn resolve_with(s: &Settings, env: &impl Env) -> Self {
        let listen = env
            .var("FIREWHEN_LISTEN")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .or_else(|| s.listen.clone())
            .unwrap_or_else(|| defaults::LISTEN.to_string());
        let mut allowed_hosts = s.allowed_hosts.clone();
        if let Some(extra) = env.var("FIREWHEN_ALLOWED_HOSTS") {
            for h in extra.split(',').map(str::trim).filter(|h| !h.is_empty()) {
                if !allowed_hosts.iter().any(|a| a == h) {
                    allowed_hosts.push(h.to_string());
                }
            }
        }
        let file_watch = match env.var("FIREWHEN_FILE_WATCH").map(|v| v.trim().to_ascii_lowercase())
        {
            Some(v) if v == "native" => FileWatchMode::Native,
            Some(v) if v == "poll" => FileWatchMode::Poll,
            Some(v) if !v.is_empty() => {
                tracing::warn!("ignoring FIREWHEN_FILE_WATCH={v:?} (expected native or poll)");
                s.file_watch.unwrap_or_default()
            }
            _ => s.file_watch.unwrap_or_default(),
        };
        let (tz, tz_source) = tz_with(s, env);
        EffectiveSettings {
            listen,
            allowed_hosts,
            history_max_bytes: s.history_max_bytes.map_or(defaults::HISTORY_MAX_BYTES, |b| b.0),
            output_max_bytes: s.output_max_bytes.map_or(defaults::OUTPUT_MAX_BYTES, |b| b.0),
            tz,
            tz_source,
            max_concurrent_actions: s
                .max_concurrent_actions
                .unwrap_or(defaults::MAX_CONCURRENT_ACTIONS),
            file_watch,
            file_poll_interval: s.file_poll_interval.map_or(defaults::FILE_POLL_INTERVAL, |d| d.0),
            sample_interval: s.sample_interval.map_or(defaults::SAMPLE_INTERVAL, |d| d.0),
            mcp_servers: s.mcp_servers.clone(),
            paused: s.paused.unwrap_or(false),
            web: s.web.unwrap_or(true),
            failures: s.failures.clone(),
        }
    }
}

/// What settings are resolved against: environment variables and the system's time zone.
pub(crate) trait Env {
    fn var(&self, key: &str) -> Option<String>;

    /// The system's time zone name, if it has one.
    fn system_tz(&self) -> Option<String> {
        None
    }
}

/// A closure is an environment without a system time zone (tests).
impl<F: Fn(&str) -> Option<String>> Env for F {
    fn var(&self, key: &str) -> Option<String> {
        self(key)
    }
}

/// The process environment, and the system's time zone (macOS and Linux `/etc/localtime`), so
/// a service started without `TZ` (launchd, systemd) keeps local time.
pub(crate) struct ProcessEnv;

impl Env for ProcessEnv {
    fn var(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }

    fn system_tz(&self) -> Option<String> {
        iana_time_zone::get_timezone().ok()
    }
}

/// Where the effective time zone came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TzSource {
    /// `tz` in `firewhen.yaml`.
    Settings,
    /// The `TZ` environment variable.
    Env,
    /// The system's time zone.
    System,
    /// None of them named a known zone: UTC.
    Default,
}

impl fmt::Display for TzSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TzSource::Settings => "`tz` in firewhen.yaml",
            TzSource::Env => "the TZ environment variable",
            TzSource::System => "the system's time zone",
            TzSource::Default => {
                "the default: no `tz` in firewhen.yaml, and neither TZ nor the system names a \
                 known zone; set one of them for local time"
            }
        })
    }
}

/// Settings `tz`, else env `TZ` (a leading `:` is ignored), else the system's zone, else UTC.
/// Names that aren't known zones fall through to the next source, so `TZ=:/etc/localtime` gives
/// the system's zone.
pub(crate) fn tz_with(s: &Settings, env: &impl Env) -> (chrono_tz::Tz, TzSource) {
    let known = |name: Option<&str>| name.and_then(|t| t.trim().parse().ok());
    let env_tz = env.var("TZ");
    if let Some(tz) = known(s.tz.as_deref()) {
        (tz, TzSource::Settings)
    } else if let Some(tz) = known(env_tz.as_deref().map(|t| t.trim().trim_start_matches(':'))) {
        (tz, TzSource::Env)
    } else if let Some(tz) = known(env.system_tz().as_deref()) {
        (tz, TzSource::System)
    } else {
        (chrono_tz::UTC, TzSource::Default)
    }
}

/// HTTP header names and methods: RFC 9110 `token` characters.
pub(crate) fn is_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

pub(crate) fn is_http_url(s: &str) -> bool {
    let lower = s.trim_start().to_ascii_lowercase();
    ["http://", "https://"].iter().any(|p| lower.starts_with(p) && lower.len() > p.len())
}

/// MCP server names: letters, digits, `_`, `.`, `-` (1–64); they appear in URL paths.
pub(crate) fn valid_server_name(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// Every problem in `s`, as `field: message`.
pub(crate) fn validate(s: &Settings) -> Vec<String> {
    let mut errors = Vec::new();
    if let Some(listen) = &s.listen {
        let ok = listen
            .rsplit_once(':')
            .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok());
        if !ok {
            errors.push(format!("listen: `{listen}` is not host:port"));
        }
    }
    if s.allowed_hosts.iter().any(|h| h.trim().is_empty()) {
        errors.push("allowed_hosts: empty entry".into());
    }
    if let Some(b) = s.history_max_bytes
        && b.0 < defaults::HISTORY_MIN_BYTES
    {
        errors.push("history_max_bytes: must be at least 1MB".into());
    }
    if s.output_max_bytes.is_some_and(|b| b.0 == 0) {
        errors.push("output_max_bytes: must be greater than 0".into());
    }
    if let Some(tz) = &s.tz
        && tz.trim().parse::<chrono_tz::Tz>().is_err()
    {
        errors.push(format!("tz: unknown time zone `{tz}` (example: Europe/London)"));
    }
    if let Some(f) = &s.failures
        && !valid_name(f)
    {
        errors.push(format!(
            "failures: `{f}` is not a trigger name (lowercase letters, digits, _ -)"
        ));
    }
    if s.max_concurrent_actions == Some(0) {
        errors.push("max_concurrent_actions: must be at least 1".into());
    }
    for (field, d) in
        [("file_poll_interval", s.file_poll_interval), ("sample_interval", s.sample_interval)]
    {
        if d.is_some_and(|d| d.0.is_zero()) {
            errors.push(format!("{field}: must be greater than 0"));
        }
    }
    for (name, server) in &s.mcp_servers {
        let at = format!("mcp_servers.{name}");
        if !valid_server_name(name) {
            errors.push(format!("{at}: invalid server name (letters, digits, _ . -)"));
        }
        if !is_http_url(&server.url) {
            errors.push(format!("{at}.url: must be an http:// or https:// URL"));
        }
        for header in server.headers.keys() {
            if !is_token(header) {
                errors.push(format!("{at}.headers: invalid header name `{header}`"));
            }
        }
        if server.timeout.is_some_and(|d| d.0.is_zero()) {
            errors.push(format!("{at}.timeout: must be greater than 0"));
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use fw_core::util::{ByteSize, Dur};

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    }

    #[test]
    fn defaults_apply() {
        let e = EffectiveSettings::resolve_with(&Settings::default(), &env(&[]));
        assert_eq!(e.listen, "127.0.0.1:7790");
        assert_eq!(e.history_max_bytes, 5 << 30);
        assert_eq!(e.output_max_bytes, 64 << 10);
        assert_eq!((e.tz, e.tz_source), (chrono_tz::UTC, TzSource::Default));
        assert_eq!(e.max_concurrent_actions, 16);
        assert_eq!(e.file_watch, FileWatchMode::Native);
        assert_eq!(e.file_poll_interval, Duration::from_secs(2));
        assert_eq!(e.sample_interval, Duration::from_secs(300));
    }

    #[test]
    fn env_overrides() {
        let s = Settings {
            listen: Some("127.0.0.1:1".into()),
            allowed_hosts: vec!["a.local".into()],
            file_watch: Some(FileWatchMode::Native),
            ..Default::default()
        };
        let vars = [
            ("FIREWHEN_LISTEN", "0.0.0.0:7790"),
            ("FIREWHEN_ALLOWED_HOSTS", "b.local, a.local,,c.local"),
            ("FIREWHEN_FILE_WATCH", "POLL"),
            ("TZ", ":Europe/London"),
        ];
        let e = EffectiveSettings::resolve_with(&s, &env(&vars));
        assert_eq!(e.listen, "0.0.0.0:7790");
        assert_eq!(e.allowed_hosts, ["a.local", "b.local", "c.local"]);
        assert_eq!(e.file_watch, FileWatchMode::Poll);
        assert_eq!(e.tz, chrono_tz::Europe::London);
        // The settings file's tz wins over TZ; a bad FIREWHEN_FILE_WATCH is ignored.
        let s = Settings { tz: Some("Asia/Tokyo".into()), ..s };
        let e = EffectiveSettings::resolve_with(
            &s,
            &env(&[("FIREWHEN_FILE_WATCH", "x"), ("TZ", "UTC")]),
        );
        assert_eq!(e.tz, chrono_tz::Asia::Tokyo);
        assert_eq!(e.file_watch, FileWatchMode::Native);
        // An unknown TZ falls back to UTC.
        let e =
            EffectiveSettings::resolve_with(&Settings::default(), &env(&[("TZ", "Mars/Olympus")]));
        assert_eq!(e.tz, chrono_tz::UTC);
    }

    /// An environment with a system time zone.
    struct System(&'static [(&'static str, &'static str)], Option<&'static str>);

    impl Env for System {
        fn var(&self, key: &str) -> Option<String> {
            env(self.0)(key)
        }

        fn system_tz(&self) -> Option<String> {
            self.1.map(String::from)
        }
    }

    #[test]
    fn time_zone_sources() {
        use chrono_tz::{America, Asia, Europe, UTC};
        let tokyo = Settings { tz: Some("Asia/Tokyo".into()), ..Default::default() };
        let none = Settings::default();
        let lisbon = Some("Europe/Lisbon");
        let cases: [(&Settings, System, _); 8] = [
            (&tokyo, System(&[("TZ", "UTC")], lisbon), (Asia::Tokyo, TzSource::Settings)),
            (
                &none,
                System(&[("TZ", ":America/Chicago")], lisbon),
                (America::Chicago, TzSource::Env),
            ),
            (&none, System(&[], lisbon), (Europe::Lisbon, TzSource::System)),
            // Empty or unknown names fall through to the next source.
            (&none, System(&[("TZ", "")], lisbon), (Europe::Lisbon, TzSource::System)),
            (&none, System(&[("TZ", "Mars/Olympus")], lisbon), (Europe::Lisbon, TzSource::System)),
            (
                &none,
                System(&[("TZ", ":/etc/localtime")], lisbon),
                (Europe::Lisbon, TzSource::System),
            ),
            (&none, System(&[], Some("Nowhere/City")), (UTC, TzSource::Default)),
            (&none, System(&[], None), (UTC, TzSource::Default)),
        ];
        for (s, e, want) in cases {
            assert_eq!(tz_with(s, &e), want, "{:?} {:?}", e.0, e.1);
        }
        assert!(TzSource::Default.to_string().contains("set one of them"));
    }

    #[test]
    fn validation_errors() {
        let mut s = Settings {
            listen: Some("localhost".into()),
            allowed_hosts: vec![" ".into()],
            history_max_bytes: Some(ByteSize(1000)),
            output_max_bytes: Some(ByteSize(0)),
            tz: Some("Nowhere/City".into()),
            max_concurrent_actions: Some(0),
            file_poll_interval: Some(Dur(Duration::ZERO)),
            sample_interval: Some(Dur(Duration::ZERO)),
            ..Default::default()
        };
        s.mcp_servers.insert(
            "bad name".into(),
            McpServerSpec {
                url: "ftp://x".into(),
                headers: [("Bad Header".to_string(), "v".to_string())].into(),
                timeout: Some(Dur(Duration::ZERO)),
            },
        );
        let errors = validate(&s).join("\n");
        for want in [
            "listen:",
            "allowed_hosts:",
            "history_max_bytes:",
            "output_max_bytes:",
            "tz: unknown time zone",
            "max_concurrent_actions:",
            "file_poll_interval:",
            "sample_interval:",
            "invalid server name",
            ".url: must be",
            "invalid header name",
            ".timeout: must be",
        ] {
            assert!(errors.contains(want), "missing {want:?} in:\n{errors}");
        }
        assert!(
            validate(&Settings { listen: Some("[::1]:7790".into()), ..Default::default() })
                .is_empty()
        );
    }
}
