//! Config files: load, validate, compile, write, watch, cache (SPEC.md §4–§7).
//!
//! CONTRACT (fixed by the scaffold): the public items below keep their signatures.
//!
//! Guarantees beyond the signatures:
//! - An object whose inputs did not change between loads keeps the *same* `Arc` in
//!   `LoadReport`. Inputs are its file and, for triggers without their own `tz`, the effective
//!   time zone. A recompiled object gets a new `Arc` even when its file hash is unchanged
//!   (settings `tz` change), so compare with `Arc::ptr_eq` to find objects that must restart.
//! - `load`, `read`, `write`, `delete` and `validate` do blocking file IO: call them from
//!   `spawn_blocking` (or a dedicated thread) in async code.
//! - `ObjectInfo.path` is the absolute path of the file; cache keys are paths relative to the
//!   config directory (`triggers/x.yaml`, `firewhen.yaml`), so moving the data directory keeps
//!   the cache valid.

mod compile;
mod edit;
mod fsio;
mod parse;
mod settings;
mod watch;

use compile::{Compiled, Env};
use fw_core::compiled::{CompiledRule, CompiledTrigger};
use fw_core::control::{
    ControlError, Kind, ObjectFile, ObjectInfo, PutOutcome, SettingsPatch, Template,
};
use fw_core::history::{CacheEntry, ConfigCache};
use fw_core::spec::{FileWatchMode, Settings};
use fw_core::util::{ByteSize, content_hash, parse_bytes, valid_name};
use parking_lot::Mutex;
use parse::Parsed;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub use settings::{EffectiveSettings, TzSource, defaults};

/// Settings file name inside the config directory.
pub const SETTINGS_FILE: &str = "firewhen.yaml";

#[derive(Debug, thiserror::Error)]
#[error("config: {0}")]
pub struct ConfigError(pub String);

/// Result of a (re)load. Objects with errors keep their last valid compiled version.
#[derive(Debug, Clone)]
pub struct LoadReport {
    pub settings: Settings,
    /// Error in `firewhen.yaml` (the previous or default settings stay in effect).
    pub settings_error: Option<String>,
    /// Compiled objects in effect (enabled and disabled; callers check `.enabled`).
    pub triggers: Vec<Arc<CompiledTrigger>>,
    pub rules: Vec<Arc<CompiledRule>>,
    /// One entry per file, for listings.
    pub objects: Vec<ObjectInfo>,
    /// Number of files with errors (including settings).
    pub errors: usize,
    /// `(hash, text)` of every valid object version seen for the first time by this manager.
    pub new_versions: Vec<(String, String)>,
}

pub struct ConfigManager {
    root: PathBuf,
    cache: Option<Arc<dyn ConfigCache>>,
    state: Mutex<State>,
}

/// One trigger or rule file and the version of it in effect.
struct Entry {
    kind: Kind,
    name: String,
    path: PathBuf,
    hash: String,
    valid: bool,
    error: Option<String>,
    /// From the file when it parses, else from the running version.
    enabled: bool,
    description: Option<String>,
    /// The default time zone the current file was compiled against (None: own `tz`, a rule, or
    /// not compiled).
    default_tz: Option<chrono_tz::Tz>,
    /// Last valid compiled version.
    running: Option<Compiled>,
}

impl Entry {
    fn info(&self) -> ObjectInfo {
        ObjectInfo {
            kind: self.kind,
            name: self.name.clone(),
            path: self.path.display().to_string(),
            hash: Some(self.hash.clone()),
            enabled: self.enabled,
            valid: self.valid,
            error: self.error.clone(),
            running_hash: self.running.as_ref().map(|r| r.hash().to_string()),
            description: self.description.clone(),
        }
    }

    /// The current file must be compiled again.
    fn stale(&self, hash: &str, tz: chrono_tz::Tz) -> bool {
        self.hash != hash || self.default_tz.is_some_and(|t| t != tz)
    }
}

#[derive(Default)]
struct State {
    settings: Settings,
    settings_hash: Option<String>,
    settings_error: Option<String>,
    triggers: BTreeMap<String, Entry>,
    rules: BTreeMap<String, Entry>,
    /// Files that are not objects: invalid names, `.yml` duplicates of a `.yaml` file.
    odd: Vec<ObjectInfo>,
    /// Version hashes already reported in `new_versions`.
    seen: HashSet<String>,
    /// Versions first seen by `write`, reported by the next load.
    pending_versions: Vec<(String, String)>,
    /// Paths passed to the cache's last `retain`.
    cached_paths: Option<Vec<String>>,
}

/// What a load collects besides the objects. The cache entries are written once the state lock
/// is released: writing waits for the history writer, and readers of the state must not.
#[derive(Default)]
struct Collected {
    new_versions: Vec<(String, String)>,
    cache_puts: Vec<CacheEntry>,
}

impl State {
    fn map(&mut self, kind: Kind) -> &mut BTreeMap<String, Entry> {
        match kind {
            Kind::Trigger => &mut self.triggers,
            Kind::Rule => &mut self.rules,
        }
    }

    fn objects(&self) -> Vec<ObjectInfo> {
        let mut out: Vec<ObjectInfo> = self
            .triggers
            .values()
            .chain(self.rules.values())
            .map(Entry::info)
            .chain(self.odd.iter().cloned())
            .collect();
        out.sort_by(|a, b| {
            (a.kind != Kind::Trigger, &a.name, &a.path).cmp(&(
                b.kind != Kind::Trigger,
                &b.name,
                &b.path,
            ))
        });
        out
    }

    fn mcp_servers(&self) -> BTreeSet<String> {
        self.settings.mcp_servers.keys().cloned().collect()
    }

    fn trigger_names(&self) -> BTreeSet<String> {
        self.triggers.keys().cloned().collect()
    }
}

/// Parse `text` and compile it against the current state, for `validate` and `write`.
fn check(
    root: &Path,
    st: &State,
    kind: Kind,
    name: &str,
    text: &str,
) -> (Option<Parsed>, compile::Outcome) {
    let parsed = match parse::parse(kind, text) {
        Ok(p) => p,
        Err(e) => {
            let outcome = compile::Outcome {
                result: Err(vec![e]),
                warnings: Vec::new(),
                uses_default_tz: false,
            };
            return (None, outcome);
        }
    };
    let (mcp, triggers) = (st.mcp_servers(), st.trigger_names());
    let env = Env { root, tz: effective_tz(&st.settings), mcp_servers: &mcp, triggers: &triggers };
    let outcome = compile::compile(name, &content_hash(text.as_bytes()), &parsed, &env);
    (Some(parsed), outcome)
}

fn strip_etag(tag: &str) -> &str {
    let t = tag.trim();
    let t = t.strip_prefix("W/").unwrap_or(t);
    t.strip_prefix('"').and_then(|t| t.strip_suffix('"')).unwrap_or(t)
}

/// `If-Match` against the file's current hash (`*` matches any existing file).
fn check_if_match(current: Option<&str>, if_match: Option<&str>) -> Result<(), ControlError> {
    let Some(want) = if_match.map(strip_etag) else {
        return Ok(());
    };
    match current {
        Some(cur) if want == "*" || want == cur => Ok(()),
        cur => Err(ControlError::Conflict { current_hash: cur.map(str::to_string) }),
    }
}

fn internal(e: io::Error) -> ControlError {
    ControlError::Internal(e.to_string())
}

impl ConfigManager {
    /// Use `root` as the config directory (created with `triggers/ rules/ bin/` if
    /// missing). `cache` speeds up start-up (SPEC.md §4).
    pub fn open(
        root: &Path,
        cache: Option<Arc<dyn ConfigCache>>,
    ) -> Result<Arc<Self>, ConfigError> {
        for sub in ["triggers", "rules", "bin"] {
            std::fs::create_dir_all(root.join(sub)).map_err(|e| {
                ConfigError(format!("cannot create {}: {e}", root.join(sub).display()))
            })?;
        }
        let root =
            root.canonicalize().map_err(|e| ConfigError(format!("{}: {e}", root.display())))?;
        Ok(Arc::new(ConfigManager { root, cache, state: Mutex::new(State::default()) }))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn bin_dir(&self) -> PathBuf {
        self.root().join("bin")
    }

    /// Scan every file and compile what changed.
    pub fn load(&self) -> LoadReport {
        let mut out = Collected::default();
        let (report, retain) = self.load_locked(&mut out);
        if let Some(cache) = &self.cache {
            for entry in out.cache_puts {
                cache.put(entry);
            }
            if let Some(paths) = retain {
                cache.retain(&paths);
            }
        }
        report
    }

    /// `load` under the state lock; also returns the paths to `retain` in the cache, when they
    /// changed.
    fn load_locked(&self, out: &mut Collected) -> (LoadReport, Option<Vec<String>>) {
        let mut st = self.state.lock();
        out.new_versions = std::mem::take(&mut st.pending_versions);
        let mut cache_paths = vec![SETTINGS_FILE.to_string()];
        self.load_settings(&mut st, &mut out.cache_puts);
        st.odd.clear();
        let tz = effective_tz(&st.settings);
        let mcp = st.mcp_servers();
        for kind in [Kind::Trigger, Kind::Rule] {
            let files = fsio::scan(&self.root, kind.dir());
            // Names of the trigger files on disk, for rule warnings.
            let triggers = if kind == Kind::Rule { st.trigger_names() } else { BTreeSet::new() };
            let env = Env { root: &self.root, tz, mcp_servers: &mcp, triggers: &triggers };
            let mut old = std::mem::take(st.map(kind));
            let mut next = BTreeMap::new();
            for f in files {
                cache_paths.push(f.rel.clone());
                if let Some(odd) = self.odd_file(kind, &f, &next) {
                    st.odd.push(odd);
                    continue;
                }
                let prev = old.remove(&f.stem);
                let entry = self.load_file(kind, &f, prev, &env, &mut st.seen, out);
                next.insert(f.stem.clone(), entry);
            }
            // Entries left in `old` lost their file: they stop.
            *st.map(kind) = next;
        }
        let retain = (self.cache.is_some() && st.cached_paths.as_ref() != Some(&cache_paths))
            .then(|| st.cached_paths.insert(cache_paths).clone());
        let objects = st.objects();
        let errors =
            objects.iter().filter(|o| !o.valid).count() + usize::from(st.settings_error.is_some());
        let report = LoadReport {
            settings: st.settings.clone(),
            settings_error: st.settings_error.clone(),
            triggers: st
                .triggers
                .values()
                .filter_map(|e| match &e.running {
                    Some(Compiled::Trigger(t)) => Some(Arc::clone(t)),
                    _ => None,
                })
                .collect(),
            rules: st
                .rules
                .values()
                .filter_map(|e| match &e.running {
                    Some(Compiled::Rule(r)) => Some(Arc::clone(r)),
                    _ => None,
                })
                .collect(),
            objects,
            errors,
            new_versions: std::mem::take(&mut out.new_versions),
        };
        (report, retain)
    }

    /// An ObjectInfo error for files that are not objects (invalid name, duplicate `.yml`).
    fn odd_file(
        &self,
        kind: Kind,
        f: &fsio::Found,
        so_far: &BTreeMap<String, Entry>,
    ) -> Option<ObjectInfo> {
        let error = if !valid_name(&f.stem) {
            format!(
                "{}: invalid name `{}` (lowercase letters, digits, _ and -; at most 64)",
                f.rel, f.stem
            )
        } else if so_far.contains_key(&f.stem) {
            format!("{}: duplicate of {}/{}.yaml", f.rel, kind.dir(), f.stem)
        } else {
            return None;
        };
        Some(ObjectInfo {
            kind,
            name: f.stem.clone(),
            path: f.path.display().to_string(),
            hash: compile::hash_file(&f.path),
            enabled: false,
            valid: false,
            error: Some(error),
            running_hash: None,
            description: None,
        })
    }

    fn load_file(
        &self,
        kind: Kind,
        f: &fsio::Found,
        prev: Option<Entry>,
        env: &Env<'_>,
        seen: &mut HashSet<String>,
        out: &mut Collected,
    ) -> Entry {
        let running = prev.as_ref().and_then(|p| p.running.clone());
        let read = match fsio::read(&f.path) {
            Ok(r) => r,
            Err(e) => {
                let mut entry = prev.unwrap_or_else(|| Entry {
                    kind,
                    name: f.stem.clone(),
                    path: f.path.clone(),
                    hash: String::new(),
                    valid: false,
                    error: None,
                    enabled: false,
                    description: None,
                    default_tz: None,
                    running: None,
                });
                entry.valid = false;
                entry.error = Some(format!("{}: cannot read: {e}", f.rel));
                entry.hash.clear(); // forces a recompile once it is readable again
                return entry;
            }
        };
        let hash = content_hash(read.text.as_bytes());
        if let Some(mut p) = prev
            && !p.stale(&hash, env.tz)
        {
            p.path = f.path.clone();
            return p;
        }
        let parsed = self.parse_cached(kind, f, &read, &hash, &mut out.cache_puts);
        let mut entry = Entry {
            kind,
            name: f.stem.clone(),
            path: f.path.clone(),
            hash: hash.clone(),
            valid: false,
            error: None,
            enabled: false,
            description: None,
            default_tz: None,
            running,
        };
        let parsed = match parsed {
            Ok(p) => p,
            Err(e) => {
                entry.error = Some(format!("{}: {e}", f.rel));
                entry.enabled = entry.running.as_ref().is_some_and(Compiled::enabled);
                entry.description =
                    entry.running.as_ref().and_then(|r| r.description().map(str::to_string));
                return entry;
            }
        };
        entry.enabled = parsed.enabled();
        entry.description = parsed.description().map(str::to_string);
        let outcome = compile::compile(&f.stem, &hash, &parsed, env);
        for w in &outcome.warnings {
            tracing::warn!("{}: {w}", f.rel);
        }
        match outcome.result {
            Ok(compiled) => {
                entry.valid = true;
                entry.default_tz = outcome.uses_default_tz.then_some(env.tz);
                entry.running = Some(compiled);
                if seen.insert(hash.clone()) {
                    out.new_versions.push((hash, read.text));
                }
            }
            Err(errors) => {
                entry.error = Some(format!("{}: {}", f.rel, errors.join("; ")));
                // Recompile when the time zone changes too: it may be what is wrong.
                entry.default_tz = outcome.uses_default_tz.then_some(env.tz);
            }
        }
        entry
    }

    /// The parsed file, from the cache when its time, size and hash match; a new parse goes
    /// to `cache_puts`.
    fn parse_cached(
        &self,
        kind: Kind,
        f: &fsio::Found,
        read: &fsio::Read,
        hash: &str,
        cache_puts: &mut Vec<CacheEntry>,
    ) -> Result<Parsed, String> {
        let hit = self
            .cache
            .as_ref()
            .and_then(|c| c.get(&f.rel))
            .filter(|c| c.mtime_ms == read.mtime_ms && c.size == read.size && c.hash == hash);
        if let Some(p) = hit.and_then(|c| Parsed::from_cache(kind, c.parsed)) {
            return Ok(p);
        }
        let parsed = parse::parse(kind, &read.text)?;
        if self.cache.is_some()
            && let Some(v) = parsed.to_cache()
        {
            cache_puts.push(CacheEntry {
                path: f.rel.clone(),
                mtime_ms: read.mtime_ms,
                size: read.size,
                hash: hash.to_string(),
                parsed: v,
                valid: true,
            });
        }
        Ok(parsed)
    }

    fn load_settings(&self, st: &mut State, cache_puts: &mut Vec<CacheEntry>) {
        let path = self.root.join(SETTINGS_FILE);
        let read = match fsio::read(&path) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                st.settings = Settings::default();
                st.settings_hash = None;
                st.settings_error = None;
                return;
            }
            Err(e) => {
                st.settings_error = Some(format!("{SETTINGS_FILE}: cannot read: {e}"));
                st.settings_hash = None;
                return;
            }
        };
        let hash = content_hash(read.text.as_bytes());
        if st.settings_hash.as_deref() == Some(hash.as_str()) {
            return;
        }
        st.settings_hash = Some(hash.clone());
        let hit = self
            .cache
            .as_ref()
            .and_then(|c| c.get(SETTINGS_FILE))
            .filter(|c| c.mtime_ms == read.mtime_ms && c.size == read.size && c.hash == hash);
        let parsed = match hit.and_then(|c| serde_json::from_value::<Settings>(c.parsed).ok()) {
            Some(s) => Ok(s),
            None => parse::parse_settings(&read.text).inspect(|s| {
                if self.cache.is_some()
                    && let Some(v) = parse::to_cache(s)
                {
                    cache_puts.push(CacheEntry {
                        path: SETTINGS_FILE.into(),
                        mtime_ms: read.mtime_ms,
                        size: read.size,
                        hash: hash.clone(),
                        parsed: v,
                        valid: true,
                    });
                }
            }),
        };
        let errors = match parsed {
            Err(e) => vec![e],
            Ok(s) => {
                let errors = settings::validate(&s);
                if errors.is_empty() {
                    st.settings = s;
                }
                errors
            }
        };
        st.settings_error =
            (!errors.is_empty()).then(|| format!("{SETTINGS_FILE}: {}", errors.join("; ")));
    }

    /// Current per-file info (as of the last load or write).
    pub fn objects(&self) -> Vec<ObjectInfo> {
        self.state.lock().objects()
    }

    pub fn read(&self, kind: Kind, name: &str) -> Result<ObjectFile, ControlError> {
        if !valid_name(name) {
            return Err(ControlError::NotFound(format!("{} `{name}`", kind.as_str())));
        }
        let dir = self.root.join(kind.dir());
        let path = fsio::existing(&dir, name)
            .ok_or_else(|| ControlError::NotFound(format!("{} `{name}`", kind.as_str())))?;
        let text = fsio::read(&path)
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => {
                    ControlError::NotFound(format!("{} `{name}`", kind.as_str()))
                }
                _ => internal(e),
            })?
            .text;
        let hash = content_hash(text.as_bytes());
        let st = self.state.lock();
        let known = match kind {
            Kind::Trigger => st.triggers.get(name),
            Kind::Rule => st.rules.get(name),
        };
        let info = match known {
            Some(e) if e.hash == hash => e.info(),
            // Changed on disk since the last load: describe the file as it is now.
            known => {
                let (parsed, outcome) = check(&self.root, &st, kind, name, &text);
                let running = known.and_then(|e| e.running.as_ref());
                ObjectInfo {
                    kind,
                    name: name.to_string(),
                    path: path.display().to_string(),
                    hash: Some(hash),
                    enabled: parsed
                        .as_ref()
                        .map_or(running.is_some_and(Compiled::enabled), Parsed::enabled),
                    valid: outcome.result.is_ok(),
                    error: outcome
                        .result
                        .err()
                        .map(|e| format!("{}/{}: {}", kind.dir(), file_name(&path), e.join("; "))),
                    running_hash: running.map(|r| r.hash().to_string()),
                    description: parsed.as_ref().and_then(|p| p.description().map(str::to_string)),
                }
            }
        };
        Ok(ObjectFile { info, text })
    }

    /// Validate, then write atomically (temp file + rename). `if_match` must equal the current
    /// file's hash when given (Conflict otherwise). Invalid text is rejected with
    /// `ControlError::Invalid` and nothing is written. Callers reload afterwards.
    ///
    /// The new version is compiled here and is what the next `load` reports, so the returned
    /// `info.running_hash` is already the new hash.
    pub fn write(
        &self,
        kind: Kind,
        name: &str,
        text: &str,
        if_match: Option<&str>,
    ) -> Result<PutOutcome, ControlError> {
        if !valid_name(name) {
            return Err(ControlError::BadRequest(format!(
                "invalid name `{name}` (lowercase letters, digits, _ and -; at most 64)"
            )));
        }
        let mut st = self.state.lock();
        let (parsed, outcome) = check(&self.root, &st, kind, name, text);
        let compiled = outcome.result.map_err(ControlError::Invalid)?;
        let parsed = parsed.expect("compiled objects were parsed");
        let dir = self.root.join(kind.dir());
        let existing = fsio::existing(&dir, name);
        let current = existing.as_deref().and_then(compile::hash_file);
        check_if_match(current.as_deref(), if_match)?;
        let path = existing.clone().unwrap_or_else(|| dir.join(format!("{name}.yaml")));
        fsio::atomic_write(&path, text.as_bytes()).map_err(internal)?;
        let hash = compiled.hash().to_string();
        if st.seen.insert(hash.clone()) {
            st.pending_versions.push((hash.clone(), text.to_string()));
        }
        let entry = Entry {
            kind,
            name: name.to_string(),
            path,
            hash,
            valid: true,
            error: None,
            enabled: parsed.enabled(),
            description: parsed.description().map(str::to_string),
            default_tz: outcome.uses_default_tz.then(|| effective_tz(&st.settings)),
            running: Some(compiled),
        };
        let info = entry.info();
        st.map(kind).insert(name.to_string(), entry);
        Ok(PutOutcome { info, created: existing.is_none(), warnings: outcome.warnings })
    }

    pub fn delete(
        &self,
        kind: Kind,
        name: &str,
        if_match: Option<&str>,
    ) -> Result<(), ControlError> {
        let not_found = || ControlError::NotFound(format!("{} `{name}`", kind.as_str()));
        if !valid_name(name) {
            return Err(not_found());
        }
        let mut st = self.state.lock();
        let path = fsio::existing(&self.root.join(kind.dir()), name).ok_or_else(not_found)?;
        check_if_match(compile::hash_file(&path).as_deref(), if_match)?;
        std::fs::remove_file(&path).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => not_found(),
            _ => internal(e),
        })?;
        st.map(kind).remove(name);
        Ok(())
    }

    /// Set an object's top-level `enabled:` (adding `enabled: false` when it is missing) and keep
    /// the rest of the file, then write it like [`write`](Self::write): validated, atomic, and
    /// only over the version just read. Nothing is written when it already has that state, or
    /// when the file's layout keeps the line from taking effect. Callers reload afterwards.
    pub fn set_enabled(
        &self,
        kind: Kind,
        name: &str,
        enabled: bool,
    ) -> Result<PutOutcome, ControlError> {
        let file = self.read(kind, name)?;
        let path = format!("{}/{}", kind.dir(), file_name(Path::new(&file.info.path)));
        let parsed_enabled = |text: &str| {
            let st = self.state.lock();
            match check(&self.root, &st, kind, name, text) {
                (Some(p), _) => Ok(p.enabled()),
                (None, outcome) => Err(ControlError::Invalid(
                    outcome
                        .result
                        .err()
                        .unwrap_or_default()
                        .iter()
                        .map(|e| format!("{path}: {e}"))
                        .collect(),
                )),
            }
        };
        if parsed_enabled(&file.text)? == enabled {
            return Ok(PutOutcome { info: file.info, created: false, warnings: Vec::new() });
        }
        let text =
            edit::set_top_level(&file.text, "enabled", if enabled { "true" } else { "false" });
        // The original parsed, so a failure here is the edit's: the layout doesn't allow it.
        if !matches!(parsed_enabled(&text), Ok(e) if e == enabled) {
            return Err(ControlError::Invalid(vec![format!(
                "{path}: can't set `enabled:` in this file's layout; edit the file by hand"
            )]));
        }
        self.write(kind, name, &text, file.info.hash.as_deref())
    }

    /// Set keys of `firewhen.yaml` (created when missing), keeping the rest of the file. Refused,
    /// with nothing written, when a value is invalid, the result doesn't parse or fails
    /// validation, or the file's layout keeps an edit from taking effect. Callers reload
    /// afterwards.
    pub fn set_settings(&self, patch: &SettingsPatch) -> Result<(), ControlError> {
        let bad = |m: String| ControlError::Invalid(vec![format!("{SETTINGS_FILE}: {m}")]);
        let mut edits: Vec<(&str, String)> = Vec::new();
        let mut want_size = None;
        if let Some(v) = &patch.history_max_bytes {
            let (n, written) = match v {
                serde_json::Value::String(s) => {
                    let n = parse_bytes(s).map_err(|e| bad(format!("history_max_bytes: {e}")))?;
                    // Written as given when it is plainly a size (`10GB`, `1.5 GB`), else in bytes.
                    let plain =
                        s.trim().chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == ' ');
                    (n, if plain { s.trim().to_string() } else { n.to_string() })
                }
                serde_json::Value::Number(num) => match num.as_u64() {
                    Some(n) => (n, n.to_string()),
                    None => {
                        return Err(bad(
                            "history_max_bytes: must be a whole number of bytes".into()
                        ));
                    }
                },
                _ => {
                    return Err(bad(
                        "history_max_bytes: give a size such as 10GB or a number of bytes".into(),
                    ));
                }
            };
            want_size = Some(ByteSize(n));
            edits.push(("history_max_bytes", written));
        }
        if let Some(p) = patch.paused {
            edits.push(("paused", p.to_string()));
        }
        if let Some(w) = patch.web {
            edits.push(("web", w.to_string()));
        }
        let mut st = self.state.lock();
        let mut remove = None;
        match &patch.failures {
            Some(Some(name)) => {
                if !valid_name(name) {
                    return Err(bad(format!("failures: `{name}` is not a trigger name")));
                }
                if !st.triggers.contains_key(name) {
                    return Err(bad(format!(
                        "failures: no trigger named `{name}` (create it first, e.g. an \
                         event-only trigger with just a description)"
                    )));
                }
                edits.push(("failures", name.clone()));
            }
            Some(None) => remove = Some("failures"),
            None => {}
        }
        let path = self.root.join(SETTINGS_FILE);
        let mut text = match fsio::read(&path) {
            Ok(r) => r.text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(internal(e)),
        };
        for (key, value) in &edits {
            text = edit::set_top_level(&text, key, value);
        }
        if let Some(key) = remove {
            text = edit::remove_top_level(&text, key);
        }
        let s = parse::parse_settings(&text).map_err(|e| {
            bad(format!("{e} (after the edit; if the file parsed before, edit it by hand)"))
        })?;
        let errors = settings::validate(&s);
        if !errors.is_empty() {
            return Err(ControlError::Invalid(
                errors.iter().map(|e| format!("{SETTINGS_FILE}: {e}")).collect(),
            ));
        }
        if want_size.is_some_and(|w| s.history_max_bytes != Some(w))
            || patch.paused.is_some_and(|p| s.paused != Some(p))
            || patch.web.is_some_and(|w| s.web != Some(w))
            || patch.failures.as_ref().is_some_and(|f| s.failures != *f)
        {
            return Err(bad(
                "can't set these keys in this file's layout; edit the file by hand".into()
            ));
        }
        fsio::atomic_write(&path, text.as_bytes()).map_err(internal)?;
        // The next load reads the file again (its hash changed).
        st.settings_hash = None;
        Ok(())
    }

    /// Ok(warnings) or Err(errors), without writing.
    pub fn validate(&self, kind: Kind, text: &str) -> Result<Vec<String>, Vec<String>> {
        let st = self.state.lock();
        let (_, outcome) = check(&self.root, &st, kind, "validate", text);
        outcome.result.map(|_| outcome.warnings)
    }

    /// Start watching the config directory. Each message means "something changed; reload".
    /// `Native` uses OS file events; `Poll` re-scans every `poll_interval`.
    ///
    /// Must be called inside a tokio runtime. Watching stops when the receiver is dropped.
    pub fn watch(
        &self,
        mode: FileWatchMode,
        poll_interval: Duration,
    ) -> Result<tokio::sync::mpsc::Receiver<()>, ConfigError> {
        watch::watch(&self.root, mode, poll_interval)
    }
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// A template from an example's text: its description and, for a trigger, its type and probe
/// (none of them when the text doesn't parse).
pub fn template(kind: Kind, name: &str, text: &str) -> Template {
    let parsed = parse::parse(kind, text).ok();
    let trigger = match &parsed {
        Some(Parsed::Trigger(s)) => Some(s),
        _ => None,
    };
    Template {
        kind,
        name: name.to_string(),
        description: parsed.as_ref().and_then(|p| p.description()).map(String::from),
        source: trigger.map(|s| s.source().to_string()),
        probe: trigger.is_some_and(|s| s.probe.is_some()),
        text: text.to_string(),
    }
}

/// The effective time zone: settings `tz`, else env `TZ`, else the system's zone, else UTC
/// ([`EffectiveSettings::tz_source`] says which).
pub fn effective_tz(settings: &Settings) -> chrono_tz::Tz {
    settings::tz_with(settings, &settings::ProcessEnv).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn etags_and_if_match() {
        assert_eq!(strip_etag("\"abc\""), "abc");
        assert_eq!(strip_etag("W/\"abc\""), "abc");
        assert_eq!(strip_etag("abc"), "abc");
        assert!(check_if_match(Some("abc"), None).is_ok());
        assert!(check_if_match(Some("abc"), Some("\"abc\"")).is_ok());
        assert!(check_if_match(Some("abc"), Some("*")).is_ok());
        assert_eq!(
            check_if_match(Some("abc"), Some("x")),
            Err(ControlError::Conflict { current_hash: Some("abc".into()) })
        );
        assert_eq!(
            check_if_match(None, Some("*")),
            Err(ControlError::Conflict { current_hash: None })
        );
    }

    #[test]
    fn effective_tz_prefers_settings() {
        // The other sources depend on the machine: `settings::tests::time_zone_sources`.
        let s = Settings { tz: Some("America/New_York".into()), ..Default::default() };
        assert_eq!(effective_tz(&s), chrono_tz::America::New_York);
    }
}
