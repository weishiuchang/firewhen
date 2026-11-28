//! Hourly rollups: counts, failures, durations and a 32-bucket log-scale histogram.

use crate::schema::BUCKETS;
use rusqlite::types::Value as Sql;
use rusqlite::{Transaction, params_from_iter};
use std::collections::HashMap;
use std::sync::OnceLock;

pub(crate) const HOUR_MS: i64 = 3_600_000;

/// Bucket `i` holds durations in `[2^i − 1, 2^(i+1) − 1)` ms; the last bucket is open-ended.
pub(crate) fn bucket(duration_ms: u64) -> usize {
    let n = duration_ms.saturating_add(1);
    ((63 - n.leading_zeros()) as usize).min(BUCKETS - 1)
}

/// Exclusive upper bound of bucket `i` in ms.
pub(crate) fn bucket_upper(i: usize) -> u64 {
    (1u64 << (i + 1)) - 1
}

/// Percentile `q` (0..1) from bucket counts: the upper bound of the bucket holding the
/// rank-`ceil(q·count)` sample, capped at the observed maximum.
pub(crate) fn percentile(buckets: &[u64; BUCKETS], q: f64, max_ms: u64) -> u64 {
    let count: u64 = buckets.iter().sum();
    if count == 0 {
        return 0;
    }
    let rank = ((q * count as f64).ceil() as u64).clamp(1, count);
    let mut seen = 0;
    for (i, &c) in buckets.iter().enumerate() {
        seen += c;
        if seen >= rank {
            return bucket_upper(i).min(max_ms);
        }
    }
    max_ms
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RollKind {
    Rule,
    Trigger,
}

impl RollKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            RollKind::Rule => "rule",
            RollKind::Trigger => "trigger",
        }
    }
}

#[derive(Default)]
struct Agg {
    count: u64,
    failures: u64,
    total_ms: u64,
    max_ms: u64,
    queue_ms: u64,
    buckets: [u64; BUCKETS],
}

/// Rollup increments collected over one batch, written with one upsert per (kind, key, hour).
#[derive(Default)]
pub(crate) struct RollupAcc {
    rows: HashMap<(RollKind, String, i64), Agg>,
}

impl RollupAcc {
    pub(crate) fn add(
        &mut self,
        kind: RollKind,
        key: &str,
        at_ms: i64,
        duration_ms: u64,
        queue_ms: u64,
        failure: bool,
    ) {
        let hour = at_ms.div_euclid(HOUR_MS);
        let agg = self.rows.entry((kind, key.to_string(), hour)).or_default();
        agg.count += 1;
        agg.failures += failure as u64;
        agg.total_ms += duration_ms;
        agg.max_ms = agg.max_ms.max(duration_ms);
        agg.queue_ms += queue_ms;
        agg.buckets[bucket(duration_ms)] += 1;
    }

    pub(crate) fn write(self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let mut stmt = tx.prepare_cached(upsert_sql())?;
        for ((kind, key, hour), a) in self.rows {
            let mut vals: Vec<Sql> = Vec::with_capacity(8 + BUCKETS);
            vals.push(Sql::Text(kind.as_str().into()));
            vals.push(Sql::Text(key));
            vals.push(Sql::Integer(hour));
            for v in [a.count, a.failures, a.total_ms, a.max_ms, a.queue_ms] {
                vals.push(Sql::Integer(v as i64));
            }
            vals.extend(a.buckets.iter().map(|&b| Sql::Integer(b as i64)));
            stmt.execute(params_from_iter(vals))?;
        }
        Ok(())
    }
}

fn upsert_sql() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| {
        let cols: String = (0..BUCKETS).map(|i| format!(", b{i}")).collect();
        let marks: String = (0..BUCKETS).map(|_| ", ?").collect();
        let sets: String = (0..BUCKETS).map(|i| format!(", b{i} = b{i} + excluded.b{i}")).collect();
        format!(
            "INSERT INTO rollups (kind, key, hour, count, failures, total_ms, max_ms, queue_ms{cols})
             VALUES (?, ?, ?, ?, ?, ?, ?, ?{marks})
             ON CONFLICT (kind, key, hour) DO UPDATE SET
               count = count + excluded.count,
               failures = failures + excluded.failures,
               total_ms = total_ms + excluded.total_ms,
               max_ms = max(max_ms, excluded.max_ms),
               queue_ms = queue_ms + excluded.queue_ms{sets}"
        )
    })
}

/// `SELECT` list summing every bucket column (for stats queries).
pub(crate) fn bucket_sums() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| (0..BUCKETS).map(|i| format!(", sum(b{i})")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_follow_the_spec_ranges() {
        assert_eq!(bucket(0), 0);
        assert_eq!(bucket(1), 1);
        assert_eq!(bucket(2), 1);
        assert_eq!(bucket(3), 2);
        assert_eq!(bucket(6), 2);
        assert_eq!(bucket(7), 3);
        assert_eq!(bucket(u64::MAX), BUCKETS - 1);
        for i in 0..BUCKETS - 1 {
            let lo = (1u64 << i) - 1;
            assert_eq!(bucket(lo), i);
            assert_eq!(bucket(bucket_upper(i) - 1), i);
            assert_eq!(bucket(bucket_upper(i)), i + 1);
        }
    }

    #[test]
    fn percentiles_use_bucket_upper_bounds() {
        let mut b = [0u64; BUCKETS];
        for d in 1..=100u64 {
            b[bucket(d)] += 1;
        }
        assert_eq!(percentile(&b, 0.5, 100), 63);
        assert_eq!(percentile(&b, 0.95, 100), 100);
        assert_eq!(percentile(&[0; BUCKETS], 0.5, 0), 0);
        let mut zero = [0u64; BUCKETS];
        zero[0] = 5;
        assert_eq!(percentile(&zero, 0.95, 0), 0);
    }
}
