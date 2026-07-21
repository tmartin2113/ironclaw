#![cfg(feature = "integration")]
//! Cross-backend contract for heartbeat_state liveness persistence.
use chrono::{TimeZone, Utc};
use ironclaw::config::{DatabaseBackend, DatabaseConfig, SslMode};
use ironclaw::db::libsql::LibSqlBackend;
use ironclaw::db::postgres::PgBackend;
use ironclaw::db::{ConversationStore, Database, HeartbeatLiveness};
use secrecy::SecretString;

// PostgreSQL's heartbeat_state.agent_id column is UUID-typed (same convention
// as memory_documents.agent_id), so the test's agent_id must be a valid UUID
// string even though the cross-backend HeartbeatLiveness.agent_id field is a
// plain String (libSQL stores it as free-form TEXT).
const TEST_AGENT_ID: &str = "11111111-1111-1111-1111-111111111111";

fn database_url() -> String {
    std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgres://localhost/ironclaw_test".into())
}

async fn pg() -> Option<PgBackend> {
    let cfg = DatabaseConfig {
        backend: DatabaseBackend::Postgres,
        url: SecretString::from(database_url()),
        pool_size: 4,
        ssl_mode: SslMode::Disable,
        libsql_path: None,
        libsql_url: None,
        libsql_auth_token: None,
    };
    let b = PgBackend::new(&cfg).await.ok()?;
    b.run_migrations().await.ok()?;
    let c = b.pool().get().await.ok()?;
    c.execute(
        "DELETE FROM heartbeat_state WHERE user_id = $1",
        &[&"hb-test"],
    )
    .await
    .ok();
    Some(b)
}

async fn libsql() -> (LibSqlBackend, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let b = LibSqlBackend::new_local(&dir.path().join("hb.db"))
        .await
        .unwrap();
    b.run_migrations().await.unwrap();
    (b, dir)
}

async fn contract<D: ConversationStore>(db: &D) {
    let t0 = Utc.with_ymd_and_hms(2026, 7, 21, 12, 0, 0).unwrap();
    let s = HeartbeatLiveness {
        user_id: "hb-test".into(),
        agent_id: Some(TEST_AGENT_ID.into()),
        last_run: t0,
        next_run: t0 + chrono::Duration::seconds(1800),
        interval_seconds: 1800,
        enabled: true,
        consecutive_failures: 0,
    };
    db.upsert_heartbeat_state(&s).await.unwrap();
    let got = db
        .get_heartbeat_state("hb-test", Some(TEST_AGENT_ID))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.last_run, t0);
    assert_eq!(got.interval_seconds, 1800);
    assert_eq!(got.consecutive_failures, 0);
    assert!(got.enabled);

    // Upsert again (same key) with a later run + failures — must UPDATE not duplicate.
    let t1 = t0 + chrono::Duration::seconds(1800);
    let s2 = HeartbeatLiveness {
        last_run: t1,
        next_run: t1 + chrono::Duration::seconds(1800),
        consecutive_failures: 2,
        ..s.clone()
    };
    db.upsert_heartbeat_state(&s2).await.unwrap();
    let got2 = db
        .get_heartbeat_state("hb-test", Some(TEST_AGENT_ID))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got2.last_run, t1);
    assert_eq!(got2.consecutive_failures, 2);

    // Unknown key -> None.
    assert!(
        db.get_heartbeat_state("nobody", Some(TEST_AGENT_ID))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn pg_heartbeat_state_contract() {
    let Some(db) = pg().await else { return };
    contract(&db).await;
}

#[tokio::test]
async fn libsql_heartbeat_state_contract() {
    let (db, _d) = libsql().await;
    contract(&db).await;
}
