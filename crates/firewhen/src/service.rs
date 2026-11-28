//! The running service: start-up order, reload, watcher, sampler, HTTP server and shutdown.

use crate::lock::{DataLock, Locked};
use crate::{CONFIG_DIR, DB_FILE, sampler, seed};
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use axum::serve::ListenerExt;
use fw_actions::{ActionRunner, ActionSettings};
use fw_api::ApiOptions;
use fw_config::{ConfigManager, EffectiveSettings, LoadReport};
use fw_core::LiveTx;
use fw_core::action::{ActionResult, EmitSpec, ResolvedAction, Runner};
use fw_core::compiled::CompiledTrigger;
use fw_core::compiled::defaults::EMIT_DEPTH_MAX;
use fw_core::control::{Kind, LiveEvent};
use fw_core::event::{Event, WakeKind};
use fw_core::history::{ConfigCache, HistoryQuery, HistoryRecord, HistorySink, RunQuery};
use fw_core::spec::FileWatchMode;
use fw_core::state::StateStore;
use fw_engine::{Engine, RunFailure};
use fw_store::{Store, StoreOptions};
use fw_triggers::{TriggerHost, TriggerSettings};
use serde_json::{Map, Value, json};
use std::fs::{DirBuilder, OpenOptions, Permissions};
use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

/// Fired events waiting for the engine.
const EVENT_QUEUE: usize = 1024;
/// Failed runs waiting to be emitted to the `failures` trigger.
const FAILURE_QUEUE: usize = 1024;
/// Runs read back at start-up for cooldowns and last status.
const RESTORE_RUNS: u32 = 500;
/// How long shutdown waits for open HTTP requests to finish.
const HTTP_DRAIN: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct ServeOptions {
    /// Holds `firewhen.db` (and `config/` by default). Created when missing, readable by its
    /// owner only; see [`Service::start`].
    pub data_dir: PathBuf,
    /// The config directory. Created when missing, readable by its owner only.
    pub config_dir: PathBuf,
    /// Listen address; overrides `FIREWHEN_LISTEN` and the settings. `127.0.0.1:0` picks a
    /// free port (see [`Service::local_addr`]).
    pub listen: Option<String>,
    /// Required bearer token / cookie (SPEC.md §11); `main` passes `FIREWHEN_TOKEN`.
    pub token: Option<String>,
}

impl ServeOptions {
    /// Defaults for `data_dir`: config in `<data_dir>/config`, no token.
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        let data_dir = data_dir.into();
        ServeOptions { config_dir: data_dir.join(CONFIG_DIR), data_dir, listen: None, token: None }
    }
}

/// Everything the `Control` implementation and the reload loop share.
pub(crate) struct Core {
    pub(crate) store: Arc<Store>,
    pub(crate) config: Arc<ConfigManager>,
    pub(crate) runner: Arc<ActionRunner>,
    pub(crate) engine: Arc<Engine>,
    pub(crate) triggers: Arc<TriggerHost>,
    pub(crate) state: StateStore,
    pub(crate) live: LiveTx,
    /// One reload at a time.
    reloading: tokio::sync::Mutex<()>,
    /// Files with errors (settings included) as of the last load.
    pub(crate) config_errors: AtomicUsize,
    pub(crate) started_ms: i64,
    /// `DaemonStatus.build`.
    pub(crate) build: Option<String>,
    pub(crate) data_dir: PathBuf,
    /// The bound address.
    pub(crate) listen: String,
    pub(crate) file_watch: FileWatchMode,
    /// `web` in the settings: serve the web page.
    pub(crate) web: AtomicBool,
    /// `failures` in the settings: the trigger failed runs are emitted to.
    pub(crate) failures: parking_lot::RwLock<Option<String>>,
}

impl Core {
    /// Turn triggers on or off in their files, with one reload; enabling a spent `once`
    /// trigger whose file already says `enabled: true` re-arms it. The `enable`/`disable` step
    /// (SPEC.md §6.4) and the end of a `once` trigger (§4.2.4).
    ///
    /// `out` has a line per trigger, `json` maps each name to `enabled`, `disabled`,
    /// `re-armed`, `already enabled`, `already disabled` or `failed`.
    pub(crate) async fn switch(&self, names: &[String], enabled: bool) -> ActionResult {
        let (started_ms, t0) = (fw_core::util::now_ms(), Instant::now());
        let config = Arc::clone(&self.config);
        let list = names.to_vec();
        let written = tokio::task::spawn_blocking(move || {
            list.into_iter()
                .map(|name| {
                    let r = config.read(Kind::Trigger, &name).and_then(|before| {
                        config
                            .set_enabled(Kind::Trigger, &name, enabled)
                            .map(|after| after.info.hash != before.info.hash)
                    });
                    (name, r)
                })
                .collect::<Vec<_>>()
        })
        .await;
        let written = match written {
            Ok(w) => w,
            Err(e) => return ActionResult::failed(format!("internal: {e}")),
        };
        if written.iter().any(|(_, r)| matches!(r, Ok(true))) {
            self.reload().await;
        }
        let word = if enabled { "enabled" } else { "disabled" };
        let (mut out, mut errors, mut json) = (String::new(), Vec::new(), Map::new());
        for (name, r) in written {
            let what = match r {
                Ok(true) => word.to_string(),
                Ok(false) if enabled && self.triggers.rearm(&name) => "re-armed".to_string(),
                Ok(false) => format!("already {word}"),
                Err(e) => {
                    errors.push(format!("{name}: {e}"));
                    "failed".to_string()
                }
            };
            out.push_str(&format!("{name}: {what}\n"));
            json.insert(name, Value::String(what));
        }
        ActionResult {
            ok: errors.is_empty(),
            out,
            json: Some(Value::Object(json)),
            error: (!errors.is_empty()).then(|| errors.join("; ")),
            started_ms,
            duration_ms: t0.elapsed().as_millis() as u64,
            ..Default::default()
        }
    }

    /// An `emit` step (SPEC.md §6.5): wake the trigger with the step's data, kind `rule`. Not
    /// firing (disabled, value unchanged, paused) is a result, not a failure; an unknown trigger
    /// or a chain longer than `EMIT_DEPTH_MAX` fails the step.
    ///
    /// `out` is `<trigger>: <note>`, `json` the `EmitResult`.
    pub(crate) async fn emit_step(&self, spec: EmitSpec) -> ActionResult {
        let (started_ms, t0) = (fw_core::util::now_ms(), Instant::now());
        let done = |r: Result<fw_core::control::EmitResult, String>| {
            let mut a = match r {
                Ok(e) => ActionResult {
                    ok: true,
                    out: format!("{}: {}\n", spec.trigger, e.note.as_deref().unwrap_or("fired")),
                    json: serde_json::to_value(&e).ok(),
                    ..Default::default()
                },
                Err(e) => ActionResult::failed(e),
            };
            (a.started_ms, a.duration_ms) = (started_ms, t0.elapsed().as_millis() as u64);
            a
        };
        if spec.depth > EMIT_DEPTH_MAX {
            return done(Err(format!(
                "not emitted: {EMIT_DEPTH_MAX} rule emits in a row already (a loop?); the chain \
                 stops here"
            )));
        }
        if self.engine.paused() {
            let note = Some("not fired: firewhen is paused".into());
            return done(Ok(fw_core::control::EmitResult { event_id: None, fired: false, note }));
        }
        let r = self.triggers.emit_as(&spec.trigger, spec.data.clone(), WakeKind::Rule, spec.depth);
        done(r.await.map_err(|e| e.to_string()))
    }

    /// Scan the config (blocking pool) and apply it. Returns the number of files with errors.
    pub(crate) async fn reload(&self) -> usize {
        let _one = self.reloading.lock().await;
        let config = Arc::clone(&self.config);
        match tokio::task::spawn_blocking(move || config.load()).await {
            Ok(report) => self.install(report),
            Err(e) => {
                tracing::error!("config reload failed: {e}");
                self.config_errors.load(Ordering::Relaxed)
            }
        }
    }

    /// Record new versions, apply the settings that can change at runtime, then rules, then
    /// triggers, and announce the reload.
    fn install(&self, report: LoadReport) -> usize {
        for (hash, text) in report.new_versions {
            self.store.record(HistoryRecord::Snapshot { hash, text });
        }
        // `tz` needs nothing here: fw-config recompiles the triggers it affects, and
        // `TriggerHost::apply` restarts every recompiled trigger.
        let eff = EffectiveSettings::resolve(&report.settings);
        self.runner.set_mcp_servers(eff.mcp_servers);
        self.runner.set_max_concurrent(eff.max_concurrent_actions);
        self.store.set_max_bytes(eff.history_max_bytes);
        let (triggers, rules) = (report.triggers.len(), report.rules.len());
        // The emergency stop goes first: pausing cancels runs before triggers stop, so events
        // in between are dropped; resuming lets the engine take events before triggers start.
        if self.engine.paused() != eff.paused {
            tracing::warn!(
                "{}",
                if eff.paused {
                    "paused: every trigger stops, runs are stopped"
                } else {
                    "resumed"
                }
            );
        }
        self.engine.set_paused(eff.paused);
        if self.web.swap(eff.web, Ordering::Relaxed) != eff.web {
            tracing::info!("web page {}", if eff.web { "on" } else { "off" });
        }
        if let Some(name) = &eff.failures
            && !report.triggers.iter().any(|t| &t.name == name)
        {
            tracing::warn!("failures: no valid trigger `{name}`; failed runs are not emitted");
        }
        *self.failures.write() = eff.failures;
        self.engine.apply(report.rules);
        self.triggers.apply(if eff.paused { stopped(report.triggers) } else { report.triggers });
        if let Some(e) = &report.settings_error {
            tracing::warn!("{e}");
        }
        for o in report.objects.iter().filter(|o| !o.valid) {
            tracing::warn!("{}", o.error.as_deref().unwrap_or("invalid"));
        }
        tracing::info!("config: {triggers} triggers, {rules} rules, {} errors", report.errors);
        self.config_errors.store(report.errors, Ordering::Relaxed);
        if self.live.receiver_count() > 0 {
            let _ = self.live.send(LiveEvent::ConfigReloaded { errors: report.errors });
        }
        report.errors
    }
}

/// While paused, every trigger runs as disabled; its state is kept, and resuming applies the
/// real versions (new `Arc`s), which start again.
fn stopped(triggers: Vec<Arc<CompiledTrigger>>) -> Vec<Arc<CompiledTrigger>> {
    triggers
        .into_iter()
        .map(|t| {
            if t.enabled { Arc::new(CompiledTrigger { enabled: false, ..(*t).clone() }) } else { t }
        })
        .collect()
}

/// The engine's runner: `enable`, `disable` and `emit` steps go to the service
/// (`Core::switch`, `Core::emit_step`); every other action to the `ActionRunner`.
struct StepRunner {
    actions: Arc<ActionRunner>,
    /// Set once the core exists (the core owns the engine, which owns this).
    core: OnceLock<Weak<Core>>,
}

#[async_trait]
impl Runner for StepRunner {
    async fn run(&self, action: ResolvedAction) -> ActionResult {
        if !matches!(
            action,
            ResolvedAction::Enable(_) | ResolvedAction::Disable(_) | ResolvedAction::Emit(_)
        ) {
            return self.actions.run(action).await;
        }
        let Some(core) = self.core.get().and_then(Weak::upgrade) else {
            return ActionResult::failed("firewhen is starting or stopping");
        };
        match action {
            ResolvedAction::Enable(s) => core.switch(&s.triggers, true).await,
            ResolvedAction::Disable(s) => core.switch(&s.triggers, false).await,
            ResolvedAction::Emit(s) => core.emit_step(s).await,
            _ => unreachable!("other actions went to the ActionRunner"),
        }
    }
}

/// Events of `once` triggers: turn the trigger off in its file first, then hand the event to
/// the engine, so no rule runs before the trigger is off (SPEC.md §4.2.4).
async fn once_loop(
    core: Arc<Core>,
    mut once: mpsc::UnboundedReceiver<Event>,
    engine: mpsc::Sender<Event>,
) {
    while let Some(event) = once.recv().await {
        let r = core.switch(std::slice::from_ref(&event.trigger), false).await;
        if let Some(e) = r.error.filter(|_| !r.ok) {
            tracing::warn!(trigger = %event.trigger, "once: {e}");
            core.triggers.once_failed(&event.trigger, &e);
        }
        if engine.send(event).await.is_err() {
            return;
        }
    }
}

/// Failed runs: emit the `failures` trigger with `{rule, run, status, error, trigger, event}`,
/// kind `rule` (SPEC.md §8.2). A failed run of an event of that trigger is not emitted (an
/// alert rule that fails would emit itself again), and the chain limit applies.
async fn failure_loop(core: Arc<Core>, mut failures: mpsc::Receiver<RunFailure>) {
    while let Some(f) = failures.recv().await {
        let Some(target) = core.failures.read().clone() else { continue };
        let run = &f.run;
        if run.trigger == target {
            tracing::warn!(rule = %run.rule, run = run.id, "a run on the failures trigger failed; not emitted again");
            continue;
        }
        let depth = f.depth.saturating_add(1);
        if depth > EMIT_DEPTH_MAX || core.engine.paused() {
            continue;
        }
        let payload = json!({
            "rule": run.rule,
            "run": run.id,
            "status": run.status.as_str(),
            "error": run.reason,
            "trigger": run.trigger,
            "event": run.event_id,
        });
        if let Err(e) = core.triggers.emit_as(&target, payload, WakeKind::Rule, depth).await {
            tracing::warn!(rule = %run.rule, run = run.id, "failures: cannot emit `{target}`: {e}");
        }
    }
}

/// A running service. Stop it with [`Service::shutdown`] (or [`Service::run_until`]).
pub struct Service {
    core: Arc<Core>,
    addr: SocketAddr,
    /// Ends the sampler and the watcher loop.
    stop: watch::Sender<bool>,
    /// Starts the HTTP server's graceful shutdown.
    http_stop: Option<oneshot::Sender<()>>,
    server: Option<JoinHandle<std::io::Result<()>>>,
    dispatch: JoinHandle<()>,
    /// `once_loop`.
    once: JoinHandle<()>,
    /// `failure_loop`.
    failures: JoinHandle<()>,
    watcher: Option<JoinHandle<()>>,
    sampler: JoinHandle<()>,
    /// Released last, when the service is dropped.
    _lock: Option<DataLock>,
}

/// What the blocking part of start-up opens.
struct Opened {
    lock: Option<DataLock>,
    data_dir: PathBuf,
    store: Arc<Store>,
    state: StateStore,
    recent_runs: Vec<fw_core::history::RunSummary>,
    config: Arc<ConfigManager>,
    report: LoadReport,
}

fn open(opts: &ServeOptions) -> Result<Opened> {
    let data = &opts.data_dir;
    create_private_dir(data).with_context(|| format!("creating {}", data.display()))?;
    let data_dir = data.canonicalize().with_context(|| data.display().to_string())?;
    make_private(&data_dir);
    let lock = match DataLock::try_acquire(&data_dir)
        .with_context(|| format!("locking {}", data_dir.display()))?
    {
        Locked::Acquired(l) => Some(l),
        Locked::Busy => bail!(
            "another firewhen is already using {} (stop it first, or use another --data)",
            data_dir.display()
        ),
        Locked::Unsupported(e) => {
            tracing::warn!("cannot lock {} ({e}); not guarding it", data_dir.display());
            None
        }
    };
    let config_dir = &opts.config_dir;
    let new_config = !config_dir.exists();
    create_private_dir(config_dir).with_context(|| format!("creating {}", config_dir.display()))?;
    let config_real = config_dir.canonicalize()?;
    check_layout(&data_dir, &config_real)?;
    // The default config directory; one chosen with --config is left as its owner set it.
    if config_real == data_dir.join(CONFIG_DIR) {
        make_private(&config_real);
    }
    if new_config {
        let n = seed::seed_config(config_dir)
            .with_context(|| format!("filling the new {}", config_dir.display()))?;
        tracing::info!(
            "new config directory {}: wrote {n} starter files (settings, bin/); no triggers or rules",
            config_dir.display()
        );
    }
    let db = data_dir.join(DB_FILE);
    for suffix in ["", "-wal", "-shm"] {
        make_private(&data_dir.join(format!("{DB_FILE}{suffix}")));
    }
    create_private_file(&db).with_context(|| format!("creating {}", db.display()))?;
    let store = Store::open(&db, StoreOptions::default())?;
    let state = match store.latest_states() {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("trigger state not restored, triggers start from a baseline: {e}");
            Default::default()
        }
    };
    let recent_runs = store
        .runs(&RunQuery { limit: Some(RESTORE_RUNS), ..Default::default() })
        .unwrap_or_else(|e| {
            tracing::warn!("cooldowns not restored: {e}");
            Vec::new()
        });
    let cache: Arc<dyn ConfigCache> = store.clone();
    let config = ConfigManager::open(config_dir, Some(cache))?;
    let report = config.load();
    Ok(Opened { lock, data_dir, store, state: StateStore::new(state), recent_runs, config, report })
}

/// Create `dir` (its parents as usual) with mode 0700, unless it exists.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    match DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
        r => r,
    }
}

/// Create an empty `path` with mode 0600, unless it exists. For the database: SQLite gives its
/// `-wal` and `-shm` files the database file's mode.
fn create_private_file(path: &Path) -> io::Result<()> {
    match OpenOptions::new().write(true).create_new(true).mode(0o600).open(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        r => r.map(drop),
    }
}

/// Take group and other permissions off `path` when it has any, with a warning: history and
/// config kept before the data directory was made private (or set up by other tools) may be
/// open to other accounts. Missing paths are skipped.
fn make_private(path: &Path) {
    let Ok(meta) = std::fs::metadata(path) else { return };
    let mode = meta.permissions().mode() & 0o7777;
    if mode & 0o077 == 0 {
        return;
    }
    let private = mode & !0o077;
    match std::fs::set_permissions(path, Permissions::from_mode(private)) {
        Ok(()) => tracing::warn!(
            "{} had group or other permissions (mode {mode:o}); changed to {private:o}",
            path.display()
        ),
        Err(e) => tracing::warn!(
            "{} has group or other permissions (mode {mode:o}) and cannot be changed: {e}",
            path.display()
        ),
    }
}

/// The database must not live inside the config directory: every history write would look
/// like a config change and reload it.
fn check_layout(data_dir: &Path, config_dir: &Path) -> Result<()> {
    if data_dir.starts_with(config_dir) {
        bail!(
            "the config directory {} contains the data directory {}; use a config directory \
             inside or beside it (default: <data>/config)",
            config_dir.display(),
            data_dir.display()
        );
    }
    Ok(())
}

/// The running executable's hash, read once at start (about 30 MB; a few ms from the page cache).
fn build_id() -> Option<String> {
    std::env::current_exe()
        .and_then(std::fs::File::open)
        .and_then(fw_core::util::content_hash_of)
        .inspect_err(|e| tracing::warn!("build id: cannot read the executable: {e}"))
        .ok()
}

impl Service {
    /// Start everything, in order: history store, trigger state from history, config, action
    /// runner, rule engine, triggers, config watcher, self-sampler, HTTP server. Call inside a
    /// tokio runtime.
    ///
    /// The data directory, the database files and the default config directory are made
    /// readable by their owner only (0700 directories, 0600 files), with a warning when an
    /// existing one had group or other permissions.
    pub async fn start(opts: ServeOptions) -> Result<Service> {
        let started_ms = fw_core::util::now_ms();
        if std::process::id() == 1 {
            tracing::warn!(
                "firewhen is process 1 (a container's first process), which must reap orphaned \
                 processes: background processes that steps leave behind become zombies. Run the \
                 container with an init: docker run --init, or `init: true` in compose"
            );
        }
        let build = tokio::task::spawn_blocking(build_id);
        let o = {
            let opts = opts.clone();
            tokio::task::spawn_blocking(move || open(&opts)).await??
        };
        let eff = EffectiveSettings::resolve(&o.report.settings);
        tracing::info!("time zone {} (from {})", eff.tz.name(), eff.tz_source);
        let listen = opts.listen.clone().unwrap_or_else(|| eff.listen.clone());
        // Bind before anything fires, so a taken port fails start-up without side effects.
        let listener = tokio::net::TcpListener::bind(&listen)
            .await
            .with_context(|| format!("cannot listen on {listen}"))?;
        let addr = listener.local_addr()?;

        let runner = ActionRunner::new(ActionSettings {
            output_max_bytes: eff.output_max_bytes as usize,
            bin_dir: o.config.bin_dir(),
            default_cwd: o.config.root().to_path_buf(),
            max_concurrent: eff.max_concurrent_actions,
            user_agent: format!("firewhen/{}", fw_core::VERSION),
            mcp_idle: ActionSettings::MCP_IDLE,
        })?;
        runner.set_mcp_servers(eff.mcp_servers.clone());
        let (live, _) = tokio::sync::broadcast::channel(fw_core::LIVE_CAPACITY);
        let steps = Arc::new(StepRunner { actions: runner.clone(), core: OnceLock::new() });
        let engine = Engine::new(steps.clone(), o.store.clone(), o.state.clone(), live.clone());
        engine.restore_runs(&o.recent_runs);
        let (events_tx, events_rx) = mpsc::channel(EVENT_QUEUE);
        let dispatch = engine.spawn(events_rx);
        let triggers = TriggerHost::new(
            runner.clone(),
            o.store.clone(),
            o.state.clone(),
            live.clone(),
            events_tx.clone(),
            TriggerSettings {
                file_watch: eff.file_watch,
                file_poll_interval: eff.file_poll_interval,
                command_path: fw_core::util::command_path(&o.config.bin_dir()),
                command_cwd: o.config.root().to_path_buf(),
            },
        );
        let core = Arc::new(Core {
            store: o.store.clone(),
            config: o.config.clone(),
            runner,
            engine,
            triggers,
            state: o.state,
            live,
            reloading: tokio::sync::Mutex::new(()),
            config_errors: AtomicUsize::new(0),
            started_ms,
            build: build.await?,
            data_dir: o.data_dir,
            listen: addr.to_string(),
            file_watch: eff.file_watch,
            web: AtomicBool::new(eff.web),
            failures: parking_lot::RwLock::new(None),
        });
        let _ = steps.core.set(Arc::downgrade(&core));
        let once_events = core.triggers.take_once_events().expect("taken only here");
        let once = tokio::spawn(once_loop(core.clone(), once_events, events_tx));
        let (failures_tx, failures_rx) = mpsc::channel(FAILURE_QUEUE);
        core.engine.report_failures(failures_tx);
        let failures = tokio::spawn(failure_loop(core.clone(), failures_rx));
        core.install(o.report);

        let (stop, stop_rx) = watch::channel(false);
        let watcher = match o.config.watch(eff.file_watch, eff.file_poll_interval) {
            Ok(changes) => Some(tokio::spawn(watch_loop(core.clone(), changes, stop_rx.clone()))),
            Err(e) => {
                tracing::error!("{e}; config changes are picked up only through the API");
                None
            }
        };
        let sampler = tokio::spawn(sampler::run(o.store.clone(), eff.sample_interval, stop_rx));

        let (router, streams) = fw_api::router_with_shutdown(
            core.clone(),
            o.store.clone(),
            ApiOptions {
                port: addr.port(),
                allowed_hosts: eff.allowed_hosts.clone(),
                token: opts.token.clone().filter(|t| !t.is_empty()),
            },
        );
        let (http_stop, http_stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            // No Nagle delay: SSE and MCP replies go out as small writes, and Linux would hold
            // each one ~40 ms waiting for the previous one's (delayed) ACK.
            let listener = listener.tap_io(|tcp| {
                let _ = tcp.set_nodelay(true);
            });
            axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = http_stopped.await;
                    streams.shutdown();
                })
                .await
        });
        tracing::info!(
            "firewhen {} listening on http://{addr} (data {}, config {}, file watch {})",
            fw_core::VERSION,
            core.data_dir.display(),
            o.config.root().display(),
            watch_mode(eff.file_watch),
        );
        Ok(Service {
            core,
            addr,
            stop,
            http_stop: Some(http_stop),
            server: Some(server),
            dispatch,
            once,
            failures,
            watcher,
            sampler,
            _lock: o.lock,
        })
    }

    /// The address the HTTP server is bound to.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Run until `signal` resolves (or the HTTP server fails), then shut down.
    pub async fn run_until(mut self, signal: impl Future<Output = ()>) -> Result<()> {
        let server = self.server.as_mut().expect("the server runs until shutdown");
        let ended = tokio::select! {
            _ = signal => None,
            r = server => Some(r),
        };
        let Some(ended) = ended else { return self.shutdown().await };
        self.server = None;
        let err = match ended {
            Ok(Ok(())) => anyhow!("the HTTP server stopped"),
            Ok(Err(e)) => anyhow!(e).context("HTTP server"),
            Err(e) => anyhow!("HTTP server task: {e}"),
        };
        self.shutdown().await?;
        Err(err)
    }

    /// Stop accepting requests, stop triggers, cancel runs, flush and close the store.
    pub async fn shutdown(mut self) -> Result<()> {
        tracing::info!("shutting down");
        let _ = self.stop.send(true);
        if let Some(stop) = self.http_stop.take() {
            let _ = stop.send(());
        }
        self.core.triggers.shutdown().await;
        self.once.abort();
        self.failures.abort();
        self.dispatch.abort();
        self.core.engine.shutdown().await;
        if let Some(server) = self.server.take() {
            let abort = server.abort_handle();
            match tokio::time::timeout(HTTP_DRAIN, server).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(e))) => tracing::warn!("HTTP server: {e}"),
                Ok(Err(e)) => tracing::warn!("HTTP server task: {e}"),
                Err(_) => {
                    tracing::warn!("HTTP requests still open after {HTTP_DRAIN:?}; closing them");
                    abort.abort();
                }
            }
        }
        // The watcher finishes a reload in progress; the sampler a sample in progress.
        for task in [self.watcher.take(), Some(self.sampler)].into_iter().flatten() {
            let _ = task.await;
        }
        let _ = (&mut self.once).await;
        let _ = (&mut self.failures).await;
        let _ = self.dispatch.await;
        let store = self.core.store.clone();
        tokio::task::spawn_blocking(move || {
            store.flush();
            store.shutdown();
        })
        .await?;
        tracing::info!("stopped");
        Ok(())
    }
}

/// Reload on each change message until stopped (or the watcher ends).
async fn watch_loop(
    core: Arc<Core>,
    mut changes: mpsc::Receiver<()>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => return,
            msg = changes.recv() => match msg {
                Some(()) => {
                    core.reload().await;
                }
                None => {
                    tracing::error!("the config watcher stopped; changes are picked up only \
                                     through the API");
                    return;
                }
            },
        }
    }
}

pub(crate) fn watch_mode(m: FileWatchMode) -> &'static str {
    match m {
        FileWatchMode::Native => "native",
        FileWatchMode::Poll => "poll",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_inside_the_config_dir_is_refused() {
        assert!(check_layout(Path::new("/d"), Path::new("/d")).is_err());
        assert!(check_layout(Path::new("/d/x"), Path::new("/d")).is_err());
        assert!(check_layout(Path::new("/d"), Path::new("/d/config")).is_ok());
        assert!(check_layout(Path::new("/d"), Path::new("/e")).is_ok());
    }
}
