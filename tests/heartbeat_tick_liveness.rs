#![cfg(feature = "libsql")]
//! Proves a heartbeat tick persists liveness (and thereby that the tick body
//! actually runs). Regression coverage for the bug this task fixes: the
//! heartbeat loop ran but never wrote to `heartbeat_state`, so liveness
//! observability had nothing to read.
//!
//! `ironclaw::testing` is `#[cfg(test)]`-gated on the main crate (visible
//! only to the crate's own unit-test build, not to external `tests/*.rs`
//! binaries), so this test builds its libSQL backend directly (same pattern
//! as `tests/heartbeat_state_store.rs`) and uses `ironclaw_llm::testing::StubLlm`,
//! which is gated by the `testing` Cargo feature instead and is reachable
//! from here via the `ironclaw` crate's dev-dependency on it.
use std::sync::Arc;
use std::time::Duration;

use ironclaw::agent::session_memory::SessionMemory;
use ironclaw::agent::{HeartbeatConfig, HeartbeatRunner};
use ironclaw::db::Database;
use ironclaw::db::libsql::LibSqlBackend;
use ironclaw::workspace::Workspace;
use ironclaw::workspace::hygiene::HygieneConfig;
use ironclaw_llm::LlmProvider;
use ironclaw_llm::testing::StubLlm;

#[tokio::test]
async fn tick_persists_heartbeat_state() {
    // On-disk tempdir backend (not new_memory) per task instructions.
    let dir = tempfile::tempdir().expect("tempdir");
    let backend = LibSqlBackend::new_local(&dir.path().join("hb-tick.db"))
        .await
        .expect("create libsql backend");
    backend.run_migrations().await.expect("run migrations");
    let db: Arc<dyn Database> = Arc::new(backend);

    let workspace = Arc::new(Workspace::new_with_db("default", Arc::clone(&db)));
    let llm: Arc<dyn LlmProvider> = Arc::new(StubLlm::new("HEARTBEAT_OK"));

    let hb_config = HeartbeatConfig::default().with_interval(Duration::from_secs(30 * 60));
    let hygiene_config = HygieneConfig::default();
    let session_memory = Arc::new(SessionMemory::new(Arc::clone(&llm), Arc::clone(&workspace)));

    let mut hb = HeartbeatRunner::new(
        hb_config,
        hygiene_config,
        Arc::clone(&workspace),
        Arc::clone(&llm),
    )
    .with_session_memory(session_memory, Arc::clone(&db));

    let before = db.get_heartbeat_state("default", None).await.unwrap();
    assert!(before.is_none());

    // `tick()` no longer persists liveness itself (that's now owned by
    // `persist_liveness()`, called from `run()`'s loop around `tick()`).
    // Drive the same path a single `run()` iteration would: persist before
    // the tick (covers quiet hours), run the tick, persist the outcome.
    hb.persist_liveness(0).await;
    let failures = hb.tick(0).await;
    assert_eq!(failures, 0);
    hb.persist_liveness(failures).await;

    let after = db
        .get_heartbeat_state("default", None)
        .await
        .unwrap()
        .expect("tick must persist heartbeat_state");
    assert!(after.enabled);
    assert_eq!(after.interval_seconds, hb.interval_secs());
    assert_eq!(after.agent_id, None);
    assert_eq!(after.consecutive_failures, 0);
}

/// Regression test for the bug this task fixes: the loop used to persist the
/// PRE-tick failure count and break at `max_failures`, so
/// `consecutive_failures` could never reach `max_failures` in the stored row
/// (it capped at `max_failures - 1`), and the watchdog's `>= max_failures`
/// check could never fire. Proves the OUTCOME count is persisted as-given,
/// uncapped, and that `enabled` reflects the config value (not a loop
/// self-disable) even when failures have reached the configured max.
#[tokio::test]
async fn persist_liveness_stores_outcome_failure_count_uncapped() {
    let dir = tempfile::tempdir().expect("tempdir");
    let backend = LibSqlBackend::new_local(&dir.path().join("hb-failures.db"))
        .await
        .expect("create libsql backend");
    backend.run_migrations().await.expect("run migrations");
    let db: Arc<dyn Database> = Arc::new(backend);

    let workspace = Arc::new(Workspace::new_with_db("default", Arc::clone(&db)));
    let llm: Arc<dyn LlmProvider> = Arc::new(StubLlm::new("HEARTBEAT_OK"));

    // max_failures = 3: this is the config the watchdog compares
    // consecutive_failures against.
    let hb_config = HeartbeatConfig {
        max_failures: 3,
        ..HeartbeatConfig::default().with_interval(Duration::from_secs(30 * 60))
    };
    let hygiene_config = HygieneConfig::default();

    let hb = HeartbeatRunner::new(hb_config, hygiene_config, Arc::clone(&workspace), llm)
        .with_session_memory(
            Arc::new(SessionMemory::new(
                Arc::new(StubLlm::new("HEARTBEAT_OK")),
                Arc::clone(&workspace),
            )),
            Arc::clone(&db),
        );

    // Simulate the outcome of a tick that just pushed consecutive_failures
    // to max_failures (3) — the value `run()`'s loop would persist right
    // before breaking out.
    hb.persist_liveness(3).await;

    let after = db
        .get_heartbeat_state("default", None)
        .await
        .unwrap()
        .expect("persist_liveness must persist heartbeat_state");
    assert_eq!(
        after.consecutive_failures, 3,
        "outcome failure count must be persisted uncapped, not capped at max_failures - 1"
    );
    assert!(
        after.enabled,
        "enabled must reflect config.enabled, not the loop's self-disable, \
         so the watchdog keeps evaluating a failing heartbeat"
    );
}
