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
use ironclaw::tools::builtin::{
    KgAssertTool, KgInvalidateTool, KgQueryTool, KgStatsTool, KgTimelineTool,
};

fn get_database_url() -> String {
    std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://localhost/ironclaw_test".to_string())
}

async fn kg_tool_harness(test_user: &str) -> Option<(KgToolSet, JobContext)> {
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
    conn.execute("DELETE FROM kg_facts WHERE user_id = $1", &[&test_user])
        .await
        .ok();
    conn.execute("DELETE FROM kg_entities WHERE user_id = $1", &[&test_user])
        .await
        .ok();

    let store: Arc<dyn KnowledgeGraphStore> = Arc::new(backend);
    let resolver = Arc::new(EntityResolver::new(Arc::clone(&store), None));
    let tools = KgToolSet {
        assert: KgAssertTool::new(Arc::clone(&store), Arc::clone(&resolver)),
        invalidate: KgInvalidateTool::new(Arc::clone(&store), Arc::clone(&resolver)),
        query: KgQueryTool::new(Arc::clone(&store), Arc::clone(&resolver)),
        timeline: KgTimelineTool::new(Arc::clone(&store), Arc::clone(&resolver)),
        stats: KgStatsTool::new(store),
    };
    let ctx = JobContext::with_user(test_user, "kg test", "kg tool integration test");
    Some((tools, ctx))
}

struct KgToolSet {
    assert: KgAssertTool,
    invalidate: KgInvalidateTool,
    query: KgQueryTool,
    timeline: KgTimelineTool,
    stats: KgStatsTool,
}

#[tokio::test]
async fn kg_assert_and_invalidate_via_tools() {
    let Some((tools, ctx)) = kg_tool_harness("kg-tools-write-user").await else {
        return;
    };
    let (assert_tool, invalidate_tool) = (&tools.assert, &tools.invalidate);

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

#[tokio::test]
async fn kg_read_tools_query_timeline_stats() {
    let Some((tools, ctx)) = kg_tool_harness("kg-tools-read-user").await else {
        return;
    };

    // Seed: exclusive status with explicit windows, then a supersession.
    tools
        .assert
        .execute(
            serde_json::json!({
                "subject": "Snflwr API", "predicate": "status",
                "object": "building", "object_is_literal": true,
                "exclusive": true, "valid_from": "2026-01-01"
            }),
            &ctx,
        )
        .await
        .unwrap();
    tools
        .assert
        .execute(
            serde_json::json!({
                "subject": "Snflwr API", "predicate": "status",
                "object": "live", "object_is_literal": true,
                "exclusive": true, "valid_from": "2026-06-01"
            }),
            &ctx,
        )
        .await
        .unwrap();

    // Current view: only "live".
    let current = tools
        .query
        .execute(serde_json::json!({"entity": "snflwr api"}), &ctx)
        .await
        .unwrap();
    let facts = current.result["facts"].as_array().unwrap();
    let status_facts: Vec<_> = facts
        .iter()
        .filter(|f| f["predicate"] == "status")
        .collect();
    assert_eq!(status_facts.len(), 1);
    assert_eq!(status_facts[0]["object"]["value"], "live");
    assert_eq!(status_facts[0]["current"], true);

    // include_expired: both, with supersession link on the old one.
    let history = tools
        .query
        .execute(
            serde_json::json!({"entity": "Snflwr API", "include_expired": true}),
            &ctx,
        )
        .await
        .unwrap();
    let hfacts = history.result["facts"].as_array().unwrap();
    assert_eq!(
        hfacts.iter().filter(|f| f["predicate"] == "status").count(),
        2
    );
    let old = hfacts
        .iter()
        .find(|f| f["object"]["value"] == "building")
        .unwrap();
    assert!(old["superseded_by"].is_string());
    assert_eq!(old["current"], false);

    // as_of before the supersession sees the OLD fact only.
    let march = tools
        .query
        .execute(
            serde_json::json!({"entity": "Snflwr API", "as_of": "2026-03-01"}),
            &ctx,
        )
        .await
        .unwrap();
    let mfacts = march.result["facts"].as_array().unwrap();
    let mstatus: Vec<_> = mfacts
        .iter()
        .filter(|f| f["predicate"] == "status")
        .collect();
    assert_eq!(mstatus.len(), 1);
    assert_eq!(mstatus[0]["object"]["value"], "building");

    // Unknown entity: empty result, not an error.
    let unknown = tools
        .query
        .execute(serde_json::json!({"entity": "never heard of it"}), &ctx)
        .await
        .unwrap();
    assert!(unknown.result["entity"].is_null());
    assert_eq!(unknown.result["count"], 0);

    // Timeline: newest-first recorded_at ordering, supersession visible.
    let tl = tools
        .timeline
        .execute(serde_json::json!({"entity": "Snflwr API"}), &ctx)
        .await
        .unwrap();
    let rows = tl.result["facts"].as_array().unwrap();
    assert!(rows.len() >= 2);
    let stamps: Vec<&str> = rows
        .iter()
        .map(|f| f["recorded_at"].as_str().unwrap())
        .collect();
    let mut sorted = stamps.clone();
    sorted.sort_by(|a, b| b.cmp(a));
    assert_eq!(stamps, sorted, "timeline must be newest-first");

    // Stats: counts reflect the seeded facts.
    let stats = tools
        .stats
        .execute(serde_json::json!({}), &ctx)
        .await
        .unwrap();
    assert!(stats.result["entities"].as_i64().unwrap() >= 1);
    assert!(stats.result["current_facts"].as_i64().unwrap() >= 1);
    assert!(stats.result["expired_facts"].as_i64().unwrap() >= 1);
    assert!(
        stats.result["top_predicates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["predicate"] == "status")
    );
}
