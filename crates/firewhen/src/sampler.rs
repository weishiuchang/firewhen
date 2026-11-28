//! Self-sampling: the service's own CPU, memory, database size and open files (SPEC.md §9.1).

use fw_core::history::{HistoryQuery, HistoryRecord, HistorySink, SampleRecord};
use fw_store::Store;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

/// CPU time used by the whole process since it started (all threads), as (user, system) ms.
pub(crate) fn cpu_ms() -> (u64, u64) {
    let Some(ru) = rusage_self() else { return (0, 0) };
    let ms = |tv: libc::timeval| tv.tv_sec.max(0) as u64 * 1000 + tv.tv_usec.max(0) as u64 / 1000;
    (ms(ru.ru_utime), ms(ru.ru_stime))
}

/// `getrusage(RUSAGE_SELF)`. The workspace's only `unsafe` outside fw-watch's FSEvents module:
/// neither std nor rustix has a safe wrapper for it, and it is not worth a dependency.
#[allow(unsafe_code)]
fn rusage_self() -> Option<libc::rusage> {
    // SAFETY: `rusage` is a C struct of integers and `timeval`s, for which all-zero bytes are a
    // valid value. getrusage only writes into the struct we pass, which lives for the call, and
    // returns 0 on success.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    (unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) } == 0).then_some(ru)
}

/// Resident memory now.
pub(crate) fn rss_bytes() -> u64 {
    memory_stats::memory_stats().map_or(0, |m| m.physical_mem as u64)
}

/// Open file descriptors now (blocking: lists a directory).
fn open_fds() -> u64 {
    let dir = if cfg!(target_os = "linux") { "/proc/self/fd" } else { "/dev/fd" };
    match std::fs::read_dir(dir) {
        // The listing includes the descriptor used to read it.
        Ok(entries) => (entries.count() as u64).saturating_sub(1),
        Err(_) => 0,
    }
}

/// One sample (blocking: asks the store for its size).
pub(crate) fn sample(store: &Store) -> SampleRecord {
    let (cpu_user_ms, cpu_sys_ms) = cpu_ms();
    let db_bytes = match store.status() {
        Ok(s) => s.db_bytes,
        Err(e) => {
            tracing::warn!("self-sample: {e}");
            0
        }
    };
    SampleRecord {
        at_ms: fw_core::util::now_ms(),
        cpu_user_ms,
        cpu_sys_ms,
        rss_bytes: rss_bytes(),
        db_bytes,
        open_fds: open_fds(),
    }
}

/// Record a sample now and then every `every`, until `stop` changes or its sender is dropped.
pub(crate) async fn run(store: Arc<Store>, every: Duration, mut stop: watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(every.max(Duration::from_secs(1)));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => return,
            _ = tick.tick() => {}
        }
        let store = Arc::clone(&store);
        let recorded = tokio::task::spawn_blocking(move || {
            let rec = sample(&store);
            store.record(HistoryRecord::Sample(rec));
        })
        .await;
        if let Err(e) = recorded {
            tracing::warn!("self-sample failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readings_are_plausible() {
        // Burn a little CPU so the totals are not both zero on a fast machine.
        let mut x = 0u64;
        for i in 0..5_000_000u64 {
            x = x.wrapping_mul(31).wrapping_add(i);
        }
        std::hint::black_box(x);
        let (user, sys) = cpu_ms();
        assert!(user + sys > 0);
        assert!(rss_bytes() > 1 << 20);
        let _f = std::fs::File::open("/dev/null").unwrap();
        assert!(open_fds() >= 3, "stdin, stdout, stderr and /dev/null");
    }
}
