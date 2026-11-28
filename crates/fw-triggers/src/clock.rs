//! The wall clock and the shared clock watcher (SPEC.md §4.2.2).
//!
//! Timers sleep on tokio's monotonic clock, which stops while the machine sleeps. One task
//! compares wall-clock and monotonic progress once a minute; a difference above 2 s (sleep,
//! wake, clock change) bumps `jumps`, and time triggers recompute their next due time. Every
//! check also bumps `ticks`, which file triggers use to retry natively watched paths that don't
//! exist (yet, or any more); polled ones are retried on their own timer.
//!
//! The checks run only while something needs them: a time trigger with a time to wait for, or
//! a file trigger with a missing natively watched path, each holding a [`Need`]. Otherwise the
//! task waits with no timer at all.

use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

/// How often the watcher compares the clocks.
pub(crate) const CHECK_INTERVAL: Duration = Duration::from_secs(60);
/// Differences up to this are treated as drift, not a jump.
pub(crate) const JUMP_THRESHOLD_MS: i64 = 2_000;

/// Wall-clock source (replaced in tests to simulate clock jumps).
pub(crate) trait WallClock: Send + Sync + 'static {
    fn now_ms(&self) -> i64;
}

pub(crate) struct SystemClock;

impl WallClock for SystemClock {
    fn now_ms(&self) -> i64 {
        fw_core::util::now_ms()
    }
}

/// Generation counters published by the watcher, and how many sources need them.
pub(crate) struct Signals {
    pub jumps: watch::Sender<u64>,
    pub ticks: watch::Sender<u64>,
    needs: watch::Sender<usize>,
}

impl Signals {
    pub fn new() -> Arc<Self> {
        Arc::new(Signals {
            jumps: watch::channel(0).0,
            ticks: watch::channel(0).0,
            needs: watch::channel(0).0,
        })
    }

    /// Keeps the checks running until the returned value is dropped.
    pub fn need(self: &Arc<Self>) -> Need {
        self.needs.send_modify(|n| *n += 1);
        Need(Arc::clone(self))
    }
}

/// A source's claim on the clock checks.
pub(crate) struct Need(Arc<Signals>);

impl Drop for Need {
    fn drop(&mut self) {
        self.0.needs.send_modify(|n| *n -= 1);
    }
}

/// Runs until aborted.
pub(crate) async fn watch_clock(clock: Arc<dyn WallClock>, every: Duration, signals: Arc<Signals>) {
    let mut needs = signals.needs.subscribe();
    loop {
        // `signals` keeps the sender, so these never fail.
        let _ = needs.wait_for(|n| *n > 0).await;
        // Nothing waited while the checks were off, so their progress starts from here.
        let mut mono = Instant::now();
        let mut wall = clock.now_ms();
        loop {
            tokio::select! {
                _ = tokio::time::sleep(every) => {}
                _ = needs.wait_for(|n| *n == 0) => break,
            }
            let (m, w) = (Instant::now(), clock.now_ms());
            let drift = (w - wall) - (m - mono).as_millis() as i64;
            (mono, wall) = (m, w);
            if drift.abs() > JUMP_THRESHOLD_MS {
                tracing::info!(drift_ms = drift, "wall clock jumped; recomputing schedules");
                signals.jumps.send_modify(|g| *g += 1);
            }
            signals.ticks.send_modify(|g| *g += 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wall time that follows tokio's (paused) clock, so no check sees a jump.
    struct Follow(Instant);

    impl WallClock for Follow {
        fn now_ms(&self) -> i64 {
            self.0.elapsed().as_millis() as i64
        }
    }

    #[tokio::test(start_paused = true)]
    async fn checks_run_only_while_needed() {
        let every = Duration::from_secs(60);
        let signals = Signals::new();
        let task = tokio::spawn(watch_clock(
            Arc::new(Follow(Instant::now())),
            every,
            Arc::clone(&signals),
        ));
        let ticks = || *signals.ticks.borrow();
        tokio::time::sleep(every * 10).await;
        assert_eq!(ticks(), 0, "no need, no checks");

        let a = signals.need();
        let b = signals.need();
        tokio::time::sleep(every * 3 + every / 2).await;
        assert_eq!(ticks(), 3);
        drop(a);
        tokio::time::sleep(every).await;
        assert_eq!(ticks(), 4, "one need left");
        drop(b);
        tokio::time::sleep(every * 10).await;
        assert_eq!(ticks(), 4, "the last need gone stops the checks at once");

        let _c = signals.need();
        tokio::time::sleep(every + every / 2).await;
        assert_eq!(ticks(), 5, "a new need restarts them");
        assert_eq!(*signals.jumps.borrow(), 0);
        task.abort();
    }
}
