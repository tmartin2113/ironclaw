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

    let failures = hb.tick(0).await;
    assert_eq!(failures, 0);

    let after = db
        .get_heartbeat_state("default", None)
        .await
        .unwrap()
        .expect("tick must persist heartbeat_state");
    assert!(after.enabled);
    assert_eq!(after.interval_seconds, hb.interval_secs());
    assert_eq!(after.agent_id, None);
}
