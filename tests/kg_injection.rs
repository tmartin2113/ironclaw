#![cfg(feature = "integration")]
//! Knowledge-graph fact injection into the system prompt, driven through the
//! real `Workspace::system_prompt_for_context_tz_with_message` path (libSQL
//! tempdir backend — no external services needed).

use std::sync::Arc;

use ironclaw::db::{Database, KnowledgeGraphStore};
use ironclaw::kg::store::AssertFact;
use ironclaw::kg::types::{FactObject, FactSource, PredicateName};
use ironclaw::workspace::Workspace;

async fn kg_db() -> (Arc<ironclaw::db::libsql::LibSqlBackend>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let backend = ironclaw::db::libsql::LibSqlBackend::new_local(&dir.path().join("kg.db"))
        .await
        .expect("local libSQL backend");
    backend.run_migrations().await.expect("migrations");
    (Arc::new(backend), dir)
}

#[tokio::test]
async fn known_facts_block_appears_for_mentioned_entity() {
    let (db, _dir) = kg_db().await;
    let user = "inject-user";

    // Seed: prime_box runs_model qwen3.6-worker.
    let kg: Arc<dyn KnowledgeGraphStore> = db.clone();
    let prime = kg
        .create_entity(user, "Prime Box", "prime_box", "host", None)
        .await
        .unwrap();
    let model = kg
        .create_entity(user, "qwen3.6-worker", "qwen3_6_worker", "tool", None)
        .await
        .unwrap();
    kg.assert_fact(AssertFact {
        user_id: user.into(),
        subject_id: prime.id,
        predicate: PredicateName::new("runs_model").unwrap(),
        object: FactObject::Entity(model.id),
        exclusive: true,
        valid_from: None,
        confidence: 1.0,
        source: FactSource::AgentTool,
        provenance: serde_json::json!({}),
    })
    .await
    .unwrap();

    let ws = Workspace::new_with_db(user, db.clone() as Arc<dyn Database>).with_kg(Arc::clone(&kg));

    // Message mentions the entity -> block appears with the fact.
    let prompt = ws
        .system_prompt_for_context_tz_with_message(
            false,
            chrono_tz::UTC,
            Some("what model does the prime box run?"),
        )
        .await
        .unwrap();
    assert!(
        prompt.contains("## Known facts (knowledge graph)"),
        "expected fact block in prompt, got:\n{prompt}"
    );
    assert!(prompt.contains("runs_model"));
    assert!(prompt.contains("qwen3.6-worker"));

    // Unrelated message -> no block.
    let prompt_none = ws
        .system_prompt_for_context_tz_with_message(
            false,
            chrono_tz::UTC,
            Some("tell me a joke about databases"),
        )
        .await
        .unwrap();
    assert!(!prompt_none.contains("Known facts"));

    // Group chat -> personal facts never leak, even when mentioned.
    let prompt_group = ws
        .system_prompt_for_context_tz_with_message(
            true,
            chrono_tz::UTC,
            Some("what model does the prime box run?"),
        )
        .await
        .unwrap();
    assert!(!prompt_group.contains("Known facts"));

    // No message (legacy path) -> no block.
    let prompt_legacy = ws
        .system_prompt_for_context_tz(false, chrono_tz::UTC)
        .await
        .unwrap();
    assert!(!prompt_legacy.contains("Known facts"));
}
