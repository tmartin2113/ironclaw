#![cfg(feature = "integration")]
//! Cross-backend contract tests for `KnowledgeGraphStore`.
//!
//! The PostgreSQL test requires a running PostgreSQL with pgvector. Set
//! DATABASE_URL, else defaults to postgres://localhost/ironclaw_test. Skips
//! gracefully if unreachable, mirroring the pool/skip harness in
//! `tests/workspace_integration.rs`. The libSQL test runs on a tempdir file.

use chrono::{TimeZone, Utc};
use secrecy::SecretString;

use ironclaw::config::{DatabaseBackend, DatabaseConfig, SslMode};
use ironclaw::db::libsql::LibSqlBackend;
use ironclaw::db::postgres::PgBackend;
use ironclaw::db::{Database, KnowledgeGraphStore};
use ironclaw::kg::store::{AssertFact, FactDirection};
use ironclaw::kg::types::{FactObject, FactSource, PredicateName};

fn get_database_url() -> String {
    std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://localhost/ironclaw_test".to_string())
}

/// Build a `PgBackend` and run migrations, or return `None` if Postgres is
/// unreachable (tests skip gracefully in CI where no database is available).
async fn test_pg_backend() -> Option<PgBackend> {
    let config = DatabaseConfig {
        backend: DatabaseBackend::Postgres,
        url: SecretString::from(get_database_url()),
        pool_size: 4,
        ssl_mode: SslMode::Disable,
        libsql_path: None,
        libsql_url: None,
        libsql_auth_token: None,
    };

    let backend = match PgBackend::new(&config).await {
        Ok(backend) => backend,
        Err(e) => {
            eprintln!("skipping: database unavailable ({e})");
            return None;
        }
    };

    if let Err(e) = backend.run_migrations().await {
        eprintln!("skipping: migrations failed ({e})");
        return None;
    }

    Some(backend)
}

/// File-backed libSQL on a tempdir: the KG store opens a connection per
/// operation, and in-memory databases do NOT share state between connections
/// (see `src/db/CLAUDE.md`), so `new_memory()` is unusable here.
async fn test_libsql_backend() -> (LibSqlBackend, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let backend = LibSqlBackend::new_local(&dir.path().join("kg_test.db"))
        .await
        .expect("local libSQL backend");
    backend.run_migrations().await.expect("libSQL migrations");
    (backend, dir)
}

/// Delete any rows left over from a previous run for this test user.
/// `kg_facts` first (FK references `kg_entities`); `kg_entities` cascades
/// to `kg_entity_aliases`.
async fn cleanup_user(db: &PgBackend, user_id: &str) {
    let conn = db.pool().get().await.expect("failed to get connection");
    conn.execute("DELETE FROM kg_facts WHERE user_id = $1", &[&user_id])
        .await
        .ok();
    conn.execute("DELETE FROM kg_entities WHERE user_id = $1", &[&user_id])
        .await
        .ok();
}

/// The backend-agnostic behavioral contract: create/dedup/supersede/query.
/// Both backends must pass it byte-for-byte.
async fn kg_contract<D: KnowledgeGraphStore>(db: &D, user: &str) {
    let prime = db
        .create_entity(user, "Prime Box", "prime_box", "host", None)
        .await
        .unwrap();
    let m27 = db
        .create_entity(user, "qwen3.6:27b", "qwen3_6_27b", "tool", None)
        .await
        .unwrap();
    let m35 = db
        .create_entity(user, "qwen3.6-worker", "qwen3_6_worker", "tool", None)
        .await
        .unwrap();

    // Slug + alias lookup.
    let found = db.find_entity_by_slug(user, "prime_box").await.unwrap();
    assert_eq!(found.as_ref().map(|e| e.id), Some(prime.id));
    db.add_alias(prime.id, user, "the prime machine", "the_prime_machine")
        .await
        .unwrap();
    let via_alias = db
        .find_entity_by_alias(user, "the_prime_machine")
        .await
        .unwrap();
    assert_eq!(via_alias.map(|e| e.id), Some(prime.id));

    let pred = PredicateName::new("runs_model").unwrap();
    let a1 = db
        .assert_fact(AssertFact {
            user_id: user.into(),
            subject_id: prime.id,
            predicate: pred.clone(),
            object: FactObject::Entity(m27.id),
            exclusive: true,
            valid_from: None,
            confidence: 1.0,
            source: FactSource::AgentTool,
            provenance: serde_json::json!({}),
        })
        .await
        .unwrap();
    assert!(!a1.deduped);

    // Identical re-assert dedupes.
    let a2 = db
        .assert_fact(AssertFact {
            user_id: user.into(),
            subject_id: prime.id,
            predicate: pred.clone(),
            object: FactObject::Entity(m27.id),
            exclusive: true,
            valid_from: None,
            confidence: 0.9,
            source: FactSource::AutoExtract,
            provenance: serde_json::json!({}),
        })
        .await
        .unwrap();
    assert!(a2.deduped);
    assert_eq!(a2.fact_id, a1.fact_id);

    // Exclusive assert with a different object supersedes.
    let a3 = db
        .assert_fact(AssertFact {
            user_id: user.into(),
            subject_id: prime.id,
            predicate: pred.clone(),
            object: FactObject::Entity(m35.id),
            exclusive: true,
            valid_from: None,
            confidence: 1.0,
            source: FactSource::AgentTool,
            provenance: serde_json::json!({}),
        })
        .await
        .unwrap();
    assert_eq!(a3.superseded, vec![a1.fact_id]);

    // Current facts: only the new one.
    let current = db
        .facts_for_entity(user, prime.id, None, FactDirection::Outgoing, false)
        .await
        .unwrap();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0].id, a3.fact_id);

    // History keeps both; superseded links back.
    let all = db
        .facts_for_entity(user, prime.id, None, FactDirection::Outgoing, true)
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
    let old = all.iter().find(|f| f.id == a1.fact_id).unwrap();
    assert_eq!(old.superseded_by, Some(a3.fact_id));
    assert!(old.valid_to.is_some());

    // Incoming direction sees the fact from the object side.
    let incoming = db
        .facts_for_entity(user, m35.id, None, FactDirection::Incoming, false)
        .await
        .unwrap();
    assert_eq!(incoming.len(), 1);
    assert_eq!(incoming[0].id, a3.fact_id);

    // Timeline + stats sanity.
    let tl = db.timeline(user, Some(prime.id), 50).await.unwrap();
    assert_eq!(tl.len(), 2);
    let stats = db.stats(user).await.unwrap();
    assert_eq!(stats.current_facts, 1);
    assert_eq!(stats.expired_facts, 1);

    // Point-in-time (`as_of`) between two explicit windows returns only the
    // covering fact: status=building [2026-01-01 .. 2026-06-01), then
    // status=live [2026-06-01 ..].
    let status = PredicateName::new("status").unwrap();
    let t_start = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let t_switch = Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap();
    let s1 = db
        .assert_fact(AssertFact {
            user_id: user.into(),
            subject_id: prime.id,
            predicate: status.clone(),
            object: FactObject::Literal("building".into()),
            exclusive: true,
            valid_from: Some(t_start),
            confidence: 1.0,
            source: FactSource::AgentTool,
            provenance: serde_json::json!({}),
        })
        .await
        .unwrap();
    let s2 = db
        .assert_fact(AssertFact {
            user_id: user.into(),
            subject_id: prime.id,
            predicate: status.clone(),
            object: FactObject::Literal("live".into()),
            exclusive: true,
            valid_from: Some(t_switch),
            confidence: 1.0,
            source: FactSource::AgentTool,
            provenance: serde_json::json!({}),
        })
        .await
        .unwrap();
    assert_eq!(s2.superseded, vec![s1.fact_id]);

    let mid = Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).unwrap();
    let at_mid = db
        .facts_for_entity(user, prime.id, Some(mid), FactDirection::Outgoing, false)
        .await
        .unwrap();
    let status_at_mid: Vec<_> = at_mid
        .iter()
        .filter(|f| f.predicate.as_str() == "status")
        .collect();
    assert_eq!(status_at_mid.len(), 1);
    assert_eq!(status_at_mid[0].id, s1.fact_id);

    // Invalidate without object closes ALL open facts for subject+predicate.
    let closed = db
        .invalidate_facts(user, prime.id, &status, None, Utc::now())
        .await
        .unwrap();
    assert_eq!(closed, vec![s2.fact_id]);
    let after = db
        .facts_for_entity(user, prime.id, None, FactDirection::Outgoing, false)
        .await
        .unwrap();
    assert!(after.iter().all(|f| f.predicate.as_str() != "status"));
}

#[tokio::test]
async fn pg_backend_passes_kg_contract() {
    let Some(db) = test_pg_backend().await else {
        return;
    };
    let user = "kg-test-user";
    cleanup_user(&db, user).await;
    kg_contract(&db, user).await;
}

#[tokio::test]
async fn libsql_backend_passes_kg_contract() {
    let (db, _dir) = test_libsql_backend().await;
    // Fresh tempdir DB — no cleanup needed.
    kg_contract(&db, "kg-test-user").await;
}
