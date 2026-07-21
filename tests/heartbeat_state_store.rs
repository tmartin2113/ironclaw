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

/// The production heartbeat calls these store methods with `agent_id: None`
/// (there's no per-agent heartbeat yet), so the None-keyed path is the real
/// path and must upsert correctly: a second upsert on the same (user_id,
/// NULL) key must UPDATE the existing row, never insert a duplicate.
///
/// Backend-specific row-count assertions ("exactly one row for this key")
/// are done by the caller since raw SQL access differs per backend.
async fn contract_none_agent_id<D: ConversationStore>(db: &D) {
    let t0 = Utc.with_ymd_and_hms(2026, 7, 21, 12, 0, 0).unwrap();
    let s = HeartbeatLiveness {
        user_id: "hb-test-none".into(),
        agent_id: None,
        last_run: t0,
        next_run: t0 + chrono::Duration::seconds(1800),
        interval_seconds: 1800,
        enabled: true,
        consecutive_failures: 0,
    };
    db.upsert_heartbeat_state(&s).await.unwrap();
    let got = db
        .get_heartbeat_state("hb-test-none", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.last_run, t0);
    assert_eq!(got.consecutive_failures, 0);

    // Upsert again with the same None key, a later last_run, and different
    // consecutive_failures — must UPDATE the existing row, not insert a
    // second one.
    let t1 = t0 + chrono::Duration::seconds(1800);
    let s2 = HeartbeatLiveness {
        last_run: t1,
        next_run: t1 + chrono::Duration::seconds(1800),
        consecutive_failures: 3,
        ..s.clone()
    };
    db.upsert_heartbeat_state(&s2).await.unwrap();
    let got2 = db
        .get_heartbeat_state("hb-test-none", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got2.last_run, t1);
    assert_eq!(got2.consecutive_failures, 3);
}

#[tokio::test]
async fn pg_heartbeat_state_contract() {
    let Some(db) = pg().await else { return };
    contract(&db).await;

    let c = db.pool().get().await.unwrap();
    c.execute(
        "DELETE FROM heartbeat_state WHERE user_id = $1",
        &[&"hb-test-none"],
    )
    .await
    .ok();
    contract_none_agent_id(&db).await;
    let row: i64 = c
        .query_one(
            "SELECT count(*) FROM heartbeat_state WHERE user_id = $1 AND agent_id IS NULL",
            &[&"hb-test-none"],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        row, 1,
        "expected exactly one (user_id, NULL agent_id) row after two None-keyed upserts"
    );
}

#[tokio::test]
async fn libsql_heartbeat_state_contract() {
    let (db, _d) = libsql().await;
    contract(&db).await;

    contract_none_agent_id(&db).await;
    let conn = db.connect().await.unwrap();
    let mut rows = conn
        .query(
            "SELECT count(*) FROM heartbeat_state WHERE user_id = ?1 AND agent_id = ''",
            libsql::params!["hb-test-none"],
        )
        .await
        .unwrap();
    let row = rows.next().await.unwrap().unwrap();
    let count: i64 = row.get(0).unwrap();
    assert_eq!(
        count, 1,
        "expected exactly one (user_id, '' agent_id) row after two None-keyed upserts"
    );
}
