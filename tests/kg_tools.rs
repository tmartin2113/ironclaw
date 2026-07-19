#![cfg(feature = "integration")]
//! Integration tests for the knowledge-graph tools, driven through
//! `Tool::execute` ("test through the caller", `.claude/rules/testing.md`).
//! Requires PostgreSQL (DATABASE_URL); skips gracefully when unreachable.

use std::sync::Arc;

use secrecy::SecretString;

use ironclaw::config::{DatabaseBackend, DatabaseConfig, SslMode};
use ironclaw::context::JobContext;
use ironclaw::db::postgres::PgBackend;
use ironclaw::db::{Database, KnowledgeGraphStore};
use ironclaw::kg::resolution::EntityResolver;
use ironclaw::tools::Tool;
use ironclaw::tools::builtin::{KgAssertTool, KgInvalidateTool};

fn get_database_url() -> String {
    std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://localhost/ironclaw_test".to_string())
}

const TEST_USER: &str = "kg-tools-test-user";

async fn kg_tool_harness() -> Option<(KgAssertTool, KgInvalidateTool, JobContext)> {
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

    // Clean slate for this test user.
    let conn = backend.pool().get().await.expect("pg connection");
    conn.execute("DELETE FROM kg_facts WHERE user_id = $1", &[&TEST_USER])
        .await
        .ok();
    conn.execute("DELETE FROM kg_entities WHERE user_id = $1", &[&TEST_USER])
        .await
        .ok();

    let store: Arc<dyn KnowledgeGraphStore> = Arc::new(backend);
    let resolver = Arc::new(EntityResolver::new(Arc::clone(&store), None));
    let assert_tool = KgAssertTool::new(Arc::clone(&store), Arc::clone(&resolver));
    let invalidate_tool = KgInvalidateTool::new(store, resolver);
    let ctx = JobContext::with_user(TEST_USER, "kg test", "kg tool integration test");
    Some((assert_tool, invalidate_tool, ctx))
}

#[tokio::test]
async fn kg_assert_and_invalidate_via_tools() {
    let Some((assert_tool, invalidate_tool, ctx)) = kg_tool_harness().await else {
        return;
    };

    let out = assert_tool
        .execute(
            serde_json::json!({
                "subject": "Prime Box", "predicate": "runs model",
                "object": "qwen3.6:27b", "exclusive": true
            }),
            &ctx,
        )
        .await
        .unwrap();
    let fact_id = out.result["fact_id"].as_str().unwrap().to_string();
    assert_eq!(out.result["deduped"], false);
    assert_eq!(out.result["subject_created"], true);
    assert_eq!(out.result["object"]["kind"], "entity");

    // Free-text predicate normalized: "runs model" == "runs_model".
    // Different-case subject resolves to the same entity via its slug.
    let closed = invalidate_tool
        .execute(
            serde_json::json!({"subject": "prime box", "predicate": "runs_model"}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(closed.result["closed"][0], fact_id.as_str());

    // Second invalidation finds nothing open.
    let closed_again = invalidate_tool
        .execute(
            serde_json::json!({"subject": "prime box", "predicate": "runs_model"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(closed_again.result["closed"].as_array().unwrap().is_empty());

    // Unknown subject: graceful empty result, no phantom entity minted.
    let unknown = invalidate_tool
        .execute(
            serde_json::json!({"subject": "never seen", "predicate": "status"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(unknown.result["closed"].as_array().unwrap().is_empty());

    // Literal objects round-trip.
    let lit = assert_tool
        .execute(
            serde_json::json!({
                "subject": "Prime Box", "predicate": "ram",
                "object": "62 GiB", "object_is_literal": true,
                "valid_from": "2026-07-15"
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(lit.result["object"]["kind"], "literal");
    assert_eq!(lit.result["subject_created"], false);
}
