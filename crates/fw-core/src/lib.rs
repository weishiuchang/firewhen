//! Shared types and traits for firewhen. Every crate except fw-expr and fw-watch depends on this
//! one; it depends only on fw-expr. Behaviour is specified in SPEC.md; this crate only fixes the
//! shapes.

pub mod action;
pub mod compiled;
pub mod control;
pub mod event;
pub mod history;
pub mod spec;
pub mod state;
pub mod util;

pub use fw_expr as expr;

/// Live updates for SSE and the web page.
pub type LiveTx = tokio::sync::broadcast::Sender<control::LiveEvent>;

/// Capacity of the live broadcast channel (slow subscribers lag and skip).
pub const LIVE_CAPACITY: usize = 1024;

/// Send the live event `event` builds, building it only while someone subscribes.
pub fn send_live(live: &LiveTx, event: impl FnOnce() -> control::LiveEvent) {
    if live.receiver_count() > 0 {
        let _ = live.send(event());
    }
}

/// Crate version string shared by the binary and API.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
