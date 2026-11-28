//! Time wake sources: `every`, `cron`, `at` (SPEC.md §4.2, §4.2.2).

use crate::clock::{Need, Signals, WallClock};
use crate::task::CellRef;
use chrono::TimeZone;
use chrono_tz::Tz;
use croner::Cron;
use fw_core::event::{Wake, WakeKind};
use fw_core::spec::Missed;
use serde_json::json;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

/// A wake later than this after its due time counts as missed (sleep, clock jump, busy probe).
pub(crate) const MISSED_GRACE_MS: i64 = 2_000;
/// Longest single sleep; the loop re-checks the wall clock after it.
const MAX_SLEEP: Duration = Duration::from_secs(30 * 86_400);

/// Wall-clock schedule arithmetic (unix ms).
#[derive(Debug, Clone)]
pub(crate) enum Schedule {
    Every { interval_ms: i64, anchor_ms: i64 },
    Cron { cron: Box<Cron>, tz: Tz },
    At(i64),
}

impl Schedule {
    pub fn every(interval: Duration, now_ms: i64) -> Self {
        Schedule::Every { interval_ms: (interval.as_millis() as i64).max(1), anchor_ms: now_ms }
    }

    pub fn cron(pattern: &str, tz: Tz) -> Result<Self, String> {
        let cron = Cron::from_str(pattern).map_err(|e| format!("cron `{pattern}`: {e}"))?;
        Ok(Schedule::Cron { cron: Box::new(cron), tz })
    }

    /// First due time when the trigger starts at `now`: `every` one interval later, `cron` the
    /// next match, `at` only when still in the future.
    pub fn first(&self, now: i64) -> Result<Option<i64>, String> {
        match self {
            Schedule::At(t) => Ok((*t > now).then_some(*t)),
            _ => self.next_after(now),
        }
    }

    /// The earliest scheduled time strictly after `t`.
    pub fn next_after(&self, t: i64) -> Result<Option<i64>, String> {
        match self {
            Schedule::Every { interval_ms, anchor_ms } => {
                Ok(Some(anchor_ms + ((t - anchor_ms).div_euclid(*interval_ms) + 1) * interval_ms))
            }
            Schedule::At(at) => Ok((*at > t).then_some(*at)),
            Schedule::Cron { cron, tz } => {
                let mut from = t;
                // croner works in whole seconds; step past results that are not after `t`.
                for _ in 0..3 {
                    let dt = tz.timestamp_millis_opt(from).single().ok_or("time out of range")?;
                    let next =
                        cron.find_next_occurrence(&dt, false).map_err(|e| format!("cron: {e}"))?;
                    let ms = next.timestamp_millis();
                    if ms > t {
                        return Ok(Some(ms));
                    }
                    from = ms + 1_000;
                }
                Err("cron: no next time found".into())
            }
        }
    }

    /// The latest scheduled time at or before `t` (used as `scheduled_ms` of a missed wake).
    pub fn latest_at_or_before(&self, t: i64) -> Option<i64> {
        match self {
            Schedule::Every { interval_ms, anchor_ms } => {
                Some(anchor_ms + (t - anchor_ms).div_euclid(*interval_ms) * interval_ms)
            }
            Schedule::At(at) => (*at <= t).then_some(*at),
            Schedule::Cron { cron, tz } => {
                let dt = tz.timestamp_millis_opt(t).single()?;
                cron.find_previous_occurrence(&dt, true).ok().map(|d| d.timestamp_millis())
            }
        }
    }

    /// After a clock jump: a due time still in the future may now be too far away (the clock
    /// went back); bring it to the next scheduled time after `now`. Past due times are left for
    /// the missed-time handling.
    pub fn after_jump(&mut self, now: i64, due: Option<i64>) -> Result<Option<i64>, String> {
        let Some(due) = due else { return Ok(None) };
        if due <= now {
            return Ok(Some(due));
        }
        match self {
            Schedule::Every { interval_ms, anchor_ms } => {
                if due - now > *interval_ms {
                    *anchor_ms = now;
                    return Ok(Some(now + *interval_ms));
                }
                Ok(Some(due))
            }
            Schedule::At(_) => Ok(Some(due)),
            Schedule::Cron { .. } => Ok(self.next_after(now)?.map(|n| n.min(due))),
        }
    }
}

/// Wakes at each scheduled time (SPEC.md §4.2.2 missed-time semantics).
pub(crate) struct TimeSource {
    sched: Schedule,
    due: Option<i64>,
    missed: Missed,
    jumps: watch::Receiver<u64>,
    jumps_closed: bool,
    signals: Arc<Signals>,
    /// Held while there is a due time: clock jumps matter only then.
    need: Option<Need>,
    clock: Arc<dyn WallClock>,
    cell: CellRef,
}

impl TimeSource {
    pub fn new(
        sched: Result<Schedule, String>,
        missed: Missed,
        signals: &Arc<Signals>,
        clock: Arc<dyn WallClock>,
        cell: CellRef,
    ) -> Self {
        let now = clock.now_ms();
        let (sched, due) = match sched.and_then(|s| s.first(now).map(|d| (s, d))) {
            Ok((s, d)) => (s, d),
            Err(e) => {
                cell.lock().source_error = Some(e);
                (Schedule::At(0), None)
            }
        };
        let mut src = TimeSource {
            sched,
            due,
            missed,
            jumps: signals.jumps.subscribe(),
            jumps_closed: false,
            signals: Arc::clone(signals),
            need: None,
            clock,
            cell,
        };
        src.publish();
        src
    }

    fn publish(&mut self) {
        self.cell.lock().next_ms = self.due;
        match (self.due, &self.need) {
            (Some(_), None) => self.need = Some(self.signals.need()),
            (None, Some(_)) => self.need = None,
            _ => {}
        }
    }

    fn set_due(&mut self, due: Result<Option<i64>, String>) {
        self.due = due.unwrap_or_else(|e| {
            self.cell.lock().source_error = Some(e);
            None
        });
        self.publish();
    }

    /// Cancel-safe: state only changes right before returning.
    pub async fn next(&mut self) -> Wake {
        loop {
            let Some(due) = self.due else {
                return std::future::pending().await;
            };
            let now = self.clock.now_ms();
            if due <= now {
                let missed = now - due > MISSED_GRACE_MS;
                let scheduled = if missed {
                    self.sched.latest_at_or_before(now).unwrap_or(due).max(due)
                } else {
                    due
                };
                let next = self.sched.next_after(now);
                self.set_due(next);
                if missed && self.missed == Missed::Skip {
                    tracing::debug!(scheduled_ms = scheduled, "missed scheduled time skipped");
                    continue;
                }
                return Wake {
                    kind: WakeKind::Time,
                    at_ms: now,
                    data: json!({ "scheduled_ms": scheduled }),
                    depth: 0,
                };
            }
            let wait = Duration::from_millis((due - now) as u64).min(MAX_SLEEP);
            tokio::select! {
                _ = tokio::time::sleep_until(Instant::now() + wait) => {}
                changed = self.jumps.changed(), if !self.jumps_closed => match changed {
                    Ok(()) => {
                        let now = self.clock.now_ms();
                        let due = self.sched.after_jump(now, self.due);
                        self.set_due(due);
                    }
                    Err(_) => self.jumps_closed = true,
                },
            }
        }
    }
}
