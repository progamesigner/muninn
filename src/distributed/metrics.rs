//! Process-local Prometheus counters. Never export scope, URL, or note identifiers.
use axum::http::header;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(super) static ELECTIONS: AtomicU64 = AtomicU64::new(0);
pub(super) static DISCONNECTS: AtomicU64 = AtomicU64::new(0);
pub(super) static CONFLICTS: AtomicU64 = AtomicU64::new(0);
pub(super) static RETRIES: AtomicU64 = AtomicU64::new(0);
pub(super) static PUBLISHER: AtomicU64 = AtomicU64::new(0);
pub(super) static PEER_RECOVERIES: AtomicU64 = AtomicU64::new(0);
pub(super) static CHECKPOINT: AtomicU64 = AtomicU64::new(0);
pub(super) static CHECKPOINT_FAILURES: AtomicU64 = AtomicU64::new(0);
pub(super) static PENDING: AtomicU64 = AtomicU64::new(0);
pub(super) static SEQUENCE: AtomicU64 = AtomicU64::new(0);
pub(super) static SYNCS: AtomicU64 = AtomicU64::new(0);
pub(super) static ATTEMPTS: AtomicU64 = AtomicU64::new(0);
pub(super) static OPEN_MICROS: AtomicU64 = AtomicU64::new(0);
pub(super) static LAST_SYNC_MICROS: AtomicU64 = AtomicU64::new(0);
pub(super) static SYNC_MICROS: AtomicU64 = AtomicU64::new(0);
pub(super) static FALLBACKS: AtomicU64 = AtomicU64::new(0);
pub(super) static UNKNOWN_WRITES: AtomicU64 = AtomicU64::new(0);
pub(super) static REFUSED_WRITES: AtomicU64 = AtomicU64::new(0);
pub(super) static LOCK_WAIT_MICROS: AtomicU64 = AtomicU64::new(0);
pub(crate) static DUPLICATE_IDS: AtomicU64 = AtomicU64::new(0);

pub(crate) async fn scrape() -> impl axum::response::IntoResponse {
    use std::fmt::Write;
    let mut body = String::new();
    for (name, kind, value) in [
        ("publisher_elections_total", "counter", &ELECTIONS),
        ("campaign_disconnects_total", "counter", &DISCONNECTS),
        ("revision_conflicts_total", "counter", &CONFLICTS),
        ("subscription_retries_total", "counter", &RETRIES),
        ("search_publisher", "gauge", &PUBLISHER),
        ("peer_recoveries_total", "counter", &PEER_RECOVERIES),
        ("checkpoint_sequence", "gauge", &CHECKPOINT),
        ("checkpoint_pending", "gauge", &PENDING),
        ("checkpoint_failures_total", "counter", &CHECKPOINT_FAILURES),
        ("sequence", "gauge", &SEQUENCE),
        ("sync_attempts_total", "counter", &ATTEMPTS),
        ("snapshot_installs_total", "counter", &SYNCS),
        ("stale_reads_total", "counter", &FALLBACKS),
        ("unknown_writes_total", "counter", &UNKNOWN_WRITES),
        ("refused_writes_total", "counter", &REFUSED_WRITES),
        ("duplicate_note_ids", "gauge", &DUPLICATE_IDS),
    ] {
        writeln!(
            body,
            "# TYPE muninn_{name} {kind}\nmuninn_{name} {}",
            value.load(Relaxed)
        )
        .unwrap();
    }
    writeln!(
        body,
        "# TYPE muninn_sync_seconds_total counter\nmuninn_sync_seconds_total {:.6}",
        SYNC_MICROS.load(Relaxed) as f64 / 1e6
    )
    .unwrap();
    writeln!(
        body,
        "# TYPE muninn_last_sync_seconds gauge\nmuninn_last_sync_seconds {:.6}",
        LAST_SYNC_MICROS.load(Relaxed) as f64 / 1e6
    )
    .unwrap();
    writeln!(
        body,
        "# TYPE muninn_lock_wait_seconds gauge\nmuninn_lock_wait_seconds {:.6}",
        LOCK_WAIT_MICROS.load(Relaxed) as f64 / 1e6
    )
    .unwrap();
    writeln!(
        body,
        "# TYPE muninn_view_open_seconds gauge\nmuninn_view_open_seconds {:.6}",
        OPEN_MICROS.load(Relaxed) as f64 / 1e6
    )
    .unwrap();
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
}
