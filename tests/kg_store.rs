#![cfg(feature = "integration")]
//! Integration test for `KnowledgeGraphStore` (PostgreSQL).
//!
//! Requires a running PostgreSQL with pgvector. Set DATABASE_URL, else
//! defaults to postgres://localhost/ironclaw_test. Skips gracefully if
//! unreachable, mirroring the pool/skip harness in
//! `tests/workspace_integration.rs`.

use secrecy::SecretString;

use ironclaw::config::{DatabaseBackend, DatabaseConfig, SslMode};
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

#[tokio::test]
async fn assert_dedup_supersede_roundtrip() {
    let Some(db) = test_pg_backend().await else {
        return;
    };
    let user = "kg-test-user";
    cleanup_user(&db, user).await;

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

    // Timeline + stats sanity.
    let tl = db.timeline(user, Some(prime.id), 50).await.unwrap();
    assert_eq!(tl.len(), 2);
    let stats = db.stats(user).await.unwrap();
    assert_eq!(stats.current_facts, 1);
    assert_eq!(stats.expired_facts, 1);
}
