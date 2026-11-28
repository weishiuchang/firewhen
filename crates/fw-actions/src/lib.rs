//! exec, http and mcp actions (SPEC.md §6).
//!
//! CONTRACT (fixed by the scaffold): the public items below keep their signatures.
//!
//! Every action first takes a slot from the global `max_concurrent_actions` limit; the time spent
//! waiting is `wait_ms`, and `started_ms` / `duration_ms` cover only the run itself.

mod capture;
mod exec;
mod http;
mod mcp;

use async_trait::async_trait;
use fw_core::action::{ActionResult, ResolvedAction, Runner};
use fw_core::control::McpServerStatus;
use fw_core::spec::McpServerSpec;
use parking_lot::RwLock;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

#[derive(Debug, Clone)]
pub struct ActionSettings {
    /// Per-stream cap on captured stdout/stderr/body (first half + last half). Default 64 KiB.
    pub output_max_bytes: usize,
    /// Prepended to PATH for every exec (`<config>/bin`).
    pub bin_dir: PathBuf,
    /// Working directory when an exec has no `cwd` (the config directory).
    pub default_cwd: PathBuf,
    /// Global cap on concurrently running actions. Default 16.
    pub max_concurrent: usize,
    /// HTTP User-Agent.
    pub user_agent: String,
    /// An MCP session with no call for this long is closed; the next call opens a new one.
    pub mcp_idle: Duration,
}

impl ActionSettings {
    pub const MCP_IDLE: Duration = Duration::from_secs(300);
}

#[derive(Debug, thiserror::Error)]
#[error("actions: {0}")]
pub struct ActionError(pub String);

/// Install the aws-lc-rs rustls provider as the process default (idempotent). Call before any
/// TLS. (ring can't verify P-521 signatures, which some TLS-inspecting proxies' certificate
/// chains use; SPEC.md §14.)
pub fn install_crypto_provider() {
    // Err means a provider is already installed, which is all this asks for.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

pub struct ActionRunner {
    exec: exec::ExecEnv,
    http: http::Http,
    mcp: mcp::Mcp,
    /// Swapped on resize: running actions keep their permit on the old semaphore, new ones wait
    /// on the new one, so the cap converges as running actions finish.
    limit: RwLock<(usize, Arc<Semaphore>)>,
}

impl ActionRunner {
    pub fn new(settings: ActionSettings) -> Result<Arc<Self>, ActionError> {
        install_crypto_provider();
        let max = settings.max_concurrent.max(1);
        Ok(Arc::new(ActionRunner {
            exec: exec::ExecEnv::new(
                &settings.bin_dir,
                settings.default_cwd,
                settings.output_max_bytes,
            ),
            http: http::Http::new(&settings.user_agent, settings.output_max_bytes)
                .map_err(ActionError)?,
            mcp: mcp::Mcp::new(&settings.user_agent, settings.output_max_bytes, settings.mcp_idle)
                .map_err(ActionError)?,
            limit: RwLock::new((max, Arc::new(Semaphore::new(max)))),
        }))
    }

    /// Replace the MCP server table (sessions of removed or changed servers are closed).
    pub fn set_mcp_servers(&self, servers: BTreeMap<String, McpServerSpec>) {
        self.mcp.set_servers(servers);
    }

    /// Change the global concurrency cap.
    pub fn set_max_concurrent(&self, n: usize) {
        let n = n.max(1);
        let mut limit = self.limit.write();
        if limit.0 != n {
            *limit = (n, Arc::new(Semaphore::new(n)));
        }
    }

    pub fn mcp_status(&self) -> Vec<McpServerStatus> {
        self.mcp.status()
    }
}

#[async_trait]
impl Runner for ActionRunner {
    async fn run(&self, action: ResolvedAction) -> ActionResult {
        let semaphore = self.limit.read().1.clone();
        let waiting = Instant::now();
        // The semaphore is never closed, so acquiring only fails if that changes.
        let Ok(_permit) = semaphore.acquire_owned().await else {
            return ActionResult::failed("actions: the action limiter is closed");
        };
        let wait_ms = waiting.elapsed().as_millis() as u64;
        let started_ms = fw_core::util::now_ms();
        let running = Instant::now();
        let mut result = match action {
            ResolvedAction::Exec(spec) => exec::run(&self.exec, spec).await,
            ResolvedAction::Http(spec) => self.http.run(spec).await,
            ResolvedAction::Mcp(spec) => self.mcp.run(spec).await,
            ResolvedAction::Enable(_) | ResolvedAction::Disable(_) | ResolvedAction::Emit(_) => {
                ActionResult::failed("enable, disable and emit steps are run by the service")
            }
        };
        result.started_ms = started_ms;
        result.duration_ms = running.elapsed().as_millis() as u64;
        result.wait_ms = wait_ms;
        result
    }
}
