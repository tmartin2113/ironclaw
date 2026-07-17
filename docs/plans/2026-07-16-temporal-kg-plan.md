# Temporal Knowledge Graph Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Temporal entity-relationship knowledge graph inside IronClaw's own store (spec: `docs/plans/2026-07-16-temporal-knowledge-graph-design.md`) — schema + store, five `kg_*` tools, worker-model auto-extraction, prompt injection.

**Architecture:** New `src/kg/` domain module (types, normalization, resolution, extraction parsing); `KnowledgeGraphStore` sub-trait on `Database` with PostgreSQL + libSQL impls; tools in `src/tools/builtin/kg.rs`; `KgExtractionHook` on `OnSessionEnd` calling the standalone cheap provider; fact injection in the workspace prompt-build path.

**Tech Stack:** Rust (tokio, async-trait, thiserror, serde, uuid, chrono, rust_decimal), refinery migrations (PG), libSQL incremental migrations, pgvector, `ironclaw_llm` (cheap provider, `StubLlm` for tests), `ironclaw_embeddings`.

## Global Constraints

- Branch: `feat/temporal-kg` in the IronClaw source repo (based on the deployed lineage @ 084edb2f). All work commits here.
- Dual backend mandatory: every store method implemented for PostgreSQL AND libSQL; PG migration is `V31__knowledge_graph.sql`; libSQL entry version **23** in `INCREMENTAL_MIGRATIONS`.
- No `.unwrap()`/`.expect()`/`.unwrap_or_default()`-on-Result in production code; errors via `thiserror` with context.
- Typed internals: no raw `String`/`Uuid` ids across module boundaries (`.claude/rules/types.md` newtype template).
- Prompt templates in `.md` files via `include_str!()`, never inline Rust strings.
- Background/hook code logs at `debug!` (never `info!` — corrupts REPL).
- All timestamps normalized to UTC RFC3339 before storage.
- Commands: `cargo fmt`, `cargo clippy --all --benches --tests --examples --all-features` (zero warnings), `cargo test`, `cargo test --features integration` (needs local PG).
- Commit format: conventional commits; commit after every green task.

---

### Task 1: Domain types + normalization (`src/kg/`)

**Files:**
- Create: `src/kg/mod.rs`
- Create: `src/kg/types.rs`
- Create: `src/kg/normalize.rs`
- Modify: `src/lib.rs` (add `pub mod kg;` beside existing module decls)

**Interfaces:**
- Produces: `kg::types::{EntityId(Uuid), FactId(Uuid), PredicateName, EntityType, FactSource, FactObject, KgError}`; `kg::normalize::{slugify, normalize_timestamp}`.
- `PredicateName::new(&str) -> Result<Self, KgError>` — lowercases, maps spaces/hyphens to `_`, validates `[a-z][a-z0-9_]{0,63}`.
- `slugify(&str) -> String` — lowercase, alphanumeric runs joined by `_`, strips apostrophes.
- `normalize_timestamp(&str) -> Result<DateTime<Utc>, KgError>` — accepts RFC3339, `YYYY-MM-DD`, `YYYY-MM`, `YYYY` (partial dates → first instant, UTC).

- [ ] **Step 1: Write the failing tests** (`src/kg/normalize.rs` bottom `#[cfg(test)]` + `src/kg/types.rs` bottom)

```rust
// src/kg/normalize.rs tests
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_basics() {
        assert_eq!(slugify("Prime Box"), "prime_box");
        assert_eq!(slugify("  qwen3.6:27b "), "qwen3_6_27b");
        assert_eq!(slugify("O'Brien's Lab"), "obriens_lab");
    }

    #[test]
    fn timestamps_normalize_to_utc_rfc3339() {
        assert_eq!(
            normalize_timestamp("2026-05").unwrap().to_rfc3339(),
            "2026-05-01T00:00:00+00:00"
        );
        assert_eq!(
            normalize_timestamp("2026-05-15").unwrap().to_rfc3339(),
            "2026-05-15T00:00:00+00:00"
        );
        assert!(normalize_timestamp("2026-07-16T21:00:00-05:00")
            .unwrap()
            .to_rfc3339()
            .starts_with("2026-07-17T02:00:00"));
        assert!(normalize_timestamp("not a date").is_err());
    }
}

// src/kg/types.rs tests
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predicate_normalizes_and_validates() {
        assert_eq!(PredicateName::new("Lives In").unwrap().as_str(), "lives_in");
        assert_eq!(PredicateName::new("runs-model").unwrap().as_str(), "runs_model");
        assert!(PredicateName::new("").is_err());
        assert!(PredicateName::new("9starts_with_digit").is_err());
    }

    #[test]
    fn fact_source_wire_format() {
        assert_eq!(
            serde_json::to_string(&FactSource::AutoExtract).unwrap(),
            "\"auto_extract\""
        );
    }
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test kg:: 2>&1 | tail -5`
Expected: compile error (module doesn't exist) — that counts as the red step for new modules.

- [ ] **Step 3: Implement**

```rust
// src/kg/mod.rs
//! Temporal entity-relationship knowledge graph (design:
//! docs/plans/2026-07-16-temporal-knowledge-graph-design.md).

pub mod normalize;
pub mod types;

// src/kg/types.rs
use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum KgError {
    #[error("Invalid predicate '{raw}': {reason}")]
    InvalidPredicate { raw: String, reason: String },
    #[error("Invalid timestamp '{raw}': {reason}")]
    InvalidTimestamp { raw: String, reason: String },
    #[error("Entity not found: {0}")]
    EntityNotFound(String),
    #[error("Database error: {reason}")]
    Database { reason: String },
    #[error("Invalid fact: {reason}")]
    InvalidFact { reason: String },
}

macro_rules! uuid_newtype {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub Uuid);

        impl $name {
            pub fn new_random() -> Self {
                Self(Uuid::new_v4())
            }
            pub fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

uuid_newtype!(EntityId);
uuid_newtype!(FactId);

/// Normalized snake_case predicate. Validated on construction and on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct PredicateName(String);

impl PredicateName {
    fn validate(s: &str) -> Result<(), KgError> {
        let mut chars = s.chars();
        let first_ok = chars.next().is_some_and(|c| c.is_ascii_lowercase());
        let rest_ok = s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if first_ok && rest_ok && s.len() <= 64 {
            Ok(())
        } else {
            Err(KgError::InvalidPredicate {
                raw: s.to_string(),
                reason: "must match [a-z][a-z0-9_]{0,63}".to_string(),
            })
        }
    }

    /// Normalize free text (lowercase, spaces/hyphens -> `_`) then validate.
    pub fn new(raw: impl AsRef<str>) -> Result<Self, KgError> {
        let s: String = raw
            .as_ref()
            .trim()
            .to_lowercase()
            .chars()
            .map(|c| if c == ' ' || c == '-' { '_' } else { c })
            .collect();
        Self::validate(&s)?;
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for PredicateName {
    type Error = KgError;
    fn try_from(value: String) -> Result<Self, KgError> {
        Self::new(value)
    }
}

impl fmt::Display for PredicateName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where a fact came from. Wire-stable snake_case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactSource {
    AgentTool,
    AutoExtract,
    Import,
}

impl FactSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AgentTool => "agent_tool",
            Self::AutoExtract => "auto_extract",
            Self::Import => "import",
        }
    }
}

/// A fact's object: another entity or a literal value (XOR, enforced by type).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactObject {
    Entity(EntityId),
    Literal(String),
}
```

```rust
// src/kg/normalize.rs
use chrono::{DateTime, NaiveDate, TimeZone, Utc};

use crate::kg::types::KgError;

/// Lowercase, alphanumeric runs joined by `_`, apostrophes stripped.
pub fn slugify(raw: &str) -> String {
    let cleaned: String = raw.chars().filter(|c| *c != '\'' && *c != '’').collect();
    let mut slug = String::with_capacity(cleaned.len());
    let mut last_was_sep = true;
    for c in cleaned.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
            last_was_sep = false;
        } else if !last_was_sep {
            slug.push('_');
            last_was_sep = true;
        }
    }
    while slug.ends_with('_') {
        slug.pop();
    }
    slug
}

/// Accepts RFC3339, `YYYY-MM-DD`, `YYYY-MM`, `YYYY`; partial dates become the
/// first instant of the period. Everything is converted to UTC.
pub fn normalize_timestamp(raw: &str) -> Result<DateTime<Utc>, KgError> {
    let raw = raw.trim();
    let err = |reason: &str| KgError::InvalidTimestamp {
        raw: raw.to_string(),
        reason: reason.to_string(),
    };

    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Ok(dt.with_timezone(&Utc));
    }
    let date = match raw.len() {
        10 => NaiveDate::parse_from_str(raw, "%Y-%m-%d").map_err(|e| err(&e.to_string()))?,
        7 => NaiveDate::parse_from_str(&format!("{raw}-01"), "%Y-%m-%d")
            .map_err(|e| err(&e.to_string()))?,
        4 => NaiveDate::parse_from_str(&format!("{raw}-01-01"), "%Y-%m-%d")
            .map_err(|e| err(&e.to_string()))?,
        _ => return Err(err("unrecognized format")),
    };
    let naive = date.and_hms_opt(0, 0, 0).ok_or_else(|| err("invalid time"))?;
    Ok(Utc.from_utc_datetime(&naive))
}
```

- [ ] **Step 4: Run to verify pass**

Run: `cargo test kg:: 2>&1 | tail -5`
Expected: all new tests PASS.

- [ ] **Step 5: fmt/clippy + commit**

```bash
cargo fmt && cargo clippy --all-features 2>&1 | tail -3
git add src/kg src/lib.rs && git commit -m "feat(kg): domain types and normalization for temporal knowledge graph"
```

---

### Task 2: Migrations + `KnowledgeGraphStore` trait + PostgreSQL impl

**Files:**
- Create: `migrations/V31__knowledge_graph.sql` (DDL verbatim from the spec's Schema section — copy it exactly)
- Create: `src/kg/store.rs` (trait + row structs)
- Modify: `src/kg/mod.rs` (`pub mod store;`)
- Modify: `src/db/mod.rs` (re-export trait; add `+ KnowledgeGraphStore` to the `Database` supertrait bounds at line ~1292)
- Create: `src/db/postgres_kg.rs` (impl; keep `postgres.rs` from growing — declare `mod postgres_kg;` in `src/db/mod.rs`)
- Test: `tests/kg_store.rs` (integration, `#![cfg(feature = "integration")]`, mirror an existing integration test's PG setup harness — copy the setup fn from `tests/workspace.rs`)

**Interfaces:**
- Produces (trait `KnowledgeGraphStore`, all methods `async`, all return `Result<_, KgError>`):

```rust
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::kg::types::{EntityId, FactId, FactObject, FactSource, KgError, PredicateName};

#[derive(Debug, Clone)]
pub struct KgEntity {
    pub id: EntityId,
    pub user_id: String,
    pub name: String,
    pub slug: String,
    pub entity_type: String,
    pub properties: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct KgFact {
    pub id: FactId,
    pub user_id: String,
    pub subject_id: EntityId,
    pub predicate: PredicateName,
    pub object: FactObject,
    pub valid_from: Option<DateTime<Utc>>,
    pub valid_to: Option<DateTime<Utc>>,
    pub recorded_at: DateTime<Utc>,
    pub superseded_by: Option<FactId>,
    pub confidence: f32,
    pub source: FactSource,
    pub provenance: serde_json::Value,
}

/// Input for the atomic assert (see spec "Write semantics").
#[derive(Debug, Clone)]
pub struct AssertFact {
    pub user_id: String,
    pub subject_id: EntityId,
    pub predicate: PredicateName,
    pub object: FactObject,
    pub exclusive: bool,
    pub valid_from: Option<DateTime<Utc>>,
    pub confidence: f32,
    pub source: FactSource,
    pub provenance: serde_json::Value,
}

#[derive(Debug, Clone)]
pub struct AssertOutcome {
    pub fact_id: FactId,
    pub deduped: bool,
    pub superseded: Vec<FactId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactDirection {
    Outgoing,
    Incoming,
    Both,
}

#[derive(Debug, Clone, Default)]
pub struct KgStats {
    pub entities: i64,
    pub facts: i64,
    pub current_facts: i64,
    pub expired_facts: i64,
    pub top_predicates: Vec<(String, i64)>,
}

#[async_trait]
pub trait KnowledgeGraphStore: Send + Sync {
    async fn create_entity(
        &self,
        user_id: &str,
        name: &str,
        slug: &str,
        entity_type: &str,
        embedding: Option<&[f32]>,
    ) -> Result<KgEntity, KgError>;
    async fn find_entity_by_slug(&self, user_id: &str, slug: &str)
        -> Result<Option<KgEntity>, KgError>;
    async fn find_entity_by_alias(&self, user_id: &str, alias_slug: &str)
        -> Result<Option<KgEntity>, KgError>;
    async fn add_alias(&self, entity_id: EntityId, user_id: &str, alias: &str, alias_slug: &str)
        -> Result<(), KgError>;
    /// Entities ranked by cosine similarity to `embedding`; returns (entity, similarity).
    async fn entities_by_embedding(&self, user_id: &str, embedding: &[f32], limit: i64)
        -> Result<Vec<(KgEntity, f32)>, KgError>;
    async fn get_entity(&self, id: EntityId) -> Result<Option<KgEntity>, KgError>;
    /// The atomic dedup/supersede/insert described in the spec. Single transaction.
    async fn assert_fact(&self, input: AssertFact) -> Result<AssertOutcome, KgError>;
    /// Stamp valid_to on open facts matching subject(+predicate)(+object). No successor.
    async fn invalidate_facts(
        &self,
        user_id: &str,
        subject_id: EntityId,
        predicate: &PredicateName,
        object: Option<&FactObject>,
        ended: DateTime<Utc>,
    ) -> Result<Vec<FactId>, KgError>;
    async fn facts_for_entity(
        &self,
        user_id: &str,
        entity_id: EntityId,
        as_of: Option<DateTime<Utc>>,
        direction: FactDirection,
        include_expired: bool,
    ) -> Result<Vec<KgFact>, KgError>;
    async fn timeline(&self, user_id: &str, entity_id: Option<EntityId>, limit: i64)
        -> Result<Vec<KgFact>, KgError>;
    async fn stats(&self, user_id: &str) -> Result<KgStats, KgError>;
}
```

- Temporal filter (use in every query; both backends):
  `(valid_from IS NULL OR valid_from <= $as_of) AND (valid_to IS NULL OR valid_to >= $as_of)`; "current" = `valid_to IS NULL`.
- `assert_fact` transaction (PG): `SELECT ... FROM kg_facts WHERE user_id=$1 AND subject_id=$2 AND predicate=$3 AND valid_to IS NULL FOR UPDATE`, then: identical object → `UPDATE` confidence=GREATEST(...), provenance = provenance || $new, return `deduped: true`; else if `exclusive` → `UPDATE kg_facts SET valid_to=$vt, superseded_by=$new_id WHERE id = ANY($open_ids)`; then `INSERT` the new row (id generated in Rust so `superseded_by` can reference it before insert — insert new fact FIRST, then update old rows, still one transaction).

- [ ] **Step 1: Write the failing integration test** (`tests/kg_store.rs`)

```rust
#![cfg(feature = "integration")]
// Copy the PG pool/database setup helper from tests/workspace.rs verbatim
// (fn that reads DATABASE_URL/TEST_DATABASE_URL and runs migrations).

use ironclaw::db::KnowledgeGraphStore;
use ironclaw::kg::store::{AssertFact, FactDirection};
use ironclaw::kg::types::{FactObject, FactSource, PredicateName};

#[tokio::test]
async fn assert_dedup_supersede_roundtrip() {
    let db = test_pg_backend().await; // from copied harness
    let user = "kg-test-user";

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
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test --features integration --test kg_store 2>&1 | tail -5`
Expected: compile failure (trait/migration don't exist).

- [ ] **Step 3: Implement** — migration file (copy spec DDL), `src/kg/store.rs` (the Interfaces block above verbatim), `src/db/mod.rs` supertrait bound + `pub use crate::kg::store::KnowledgeGraphStore;`, and `src/db/postgres_kg.rs` with `#[async_trait] impl KnowledgeGraphStore for PgBackend`. SQL specifics: map `FactObject` to `(object_id, object_value)`; `entities_by_embedding` uses `ORDER BY embedding <=> $1::vector` returning `1 - (embedding <=> $1)` as similarity, `WHERE embedding IS NOT NULL`; `stats` uses one aggregate query plus `GROUP BY predicate ORDER BY count DESC LIMIT 10`. Map all DB errors with `.map_err(|e| KgError::Database { reason: e.to_string() })`.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test --features integration --test kg_store 2>&1 | tail -5`
Expected: PASS. Also run `cargo test --features integration 2>&1 | tail -3` — existing suites unchanged.

- [ ] **Step 5: fmt/clippy + commit**

```bash
cargo fmt && cargo clippy --all --benches --tests --examples --all-features 2>&1 | tail -3
git add migrations src/kg src/db tests/kg_store.rs && git commit -m "feat(kg): schema V31, KnowledgeGraphStore trait, PostgreSQL impl"
```

---

### Task 3: libSQL impl + backend parity

**Files:**
- Modify: `src/db/libsql_migrations.rs` (append entry `(23, "knowledge_graph", r#"..."#)` — SQLite dialect: TEXT ids (uuid strings), TEXT RFC3339 timestamps, TEXT JSON, `BLOB` embedding column, plain indexes instead of partial)
- Create: `src/db/libsql/knowledge_graph.rs` (`impl KnowledgeGraphStore for LibSqlBackend` — mirror module layout of `src/db/libsql/workspace.rs`)
- Modify: `src/db/libsql/mod.rs` (declare module)
- Test: extend `tests/kg_store.rs` — extract the test body into `async fn kg_contract<D: KnowledgeGraphStore>(db: &D)` and add a second `#[tokio::test]` running it against the libSQL backend (in-memory libSQL, same construction as existing libSQL tests in `tests/`).

**Interfaces:**
- Consumes: trait + structs from Task 2, `normalize_timestamp` guarantee (all stored timestamps are UTC RFC3339 strings → lexicographic compare is valid on libSQL).
- Produces: nothing new — parity.
- libSQL `entities_by_embedding`: fetch all entities with non-null embedding for the user (entity counts are small), deserialize `Vec<f32>` from the BLOB (little-endian f32s, same encoding as existing libSQL vector code), compute cosine in Rust, sort, truncate. Transactions via `conn.transaction()` as in `libsql/workspace.rs`.

- [ ] **Step 1: Write the failing test** — refactor to `kg_contract` + add:

```rust
#[tokio::test]
async fn libsql_backend_passes_kg_contract() {
    let db = test_libsql_backend().await; // same helper style as existing libSQL tests
    kg_contract(&db).await;
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test --features integration --test kg_store libsql 2>&1 | tail -5`
Expected: compile failure (no libSQL impl).

- [ ] **Step 3: Implement** migration entry + impl. Every temporal comparison uses the string columns directly (`valid_from <= ?1` etc.) — valid because of the RFC3339-UTC invariant; add one extra test in the contract asserting an `as_of` between two facts' windows returns only the covering fact.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test --features integration --test kg_store 2>&1 | tail -5` → PASS (both backends).

- [ ] **Step 5: Commit**

```bash
cargo fmt && git add src/db tests/kg_store.rs && git commit -m "feat(kg): libSQL backend + cross-backend contract tests"
```

---

### Task 4: Entity resolution (`src/kg/resolution.rs`)

**Files:**
- Create: `src/kg/resolution.rs`; Modify: `src/kg/mod.rs`
- Test: unit tests in-module with a hand-rolled `MockKgStore` (implement `KnowledgeGraphStore` over `parking_lot`/`std::sync::Mutex` HashMaps — only the four methods resolution touches need real behavior; the rest `unimplemented!()` is fine in the mock) and `MockEmbeddings` (fixed vectors keyed by input string) implementing `ironclaw_embeddings::EmbeddingProvider`.

**Interfaces:**
- Produces:

```rust
pub struct EntityResolver {
    store: std::sync::Arc<dyn crate::db::KnowledgeGraphStore>,
    embeddings: Option<std::sync::Arc<dyn ironclaw_embeddings::EmbeddingProvider>>,
}

pub struct Resolved {
    pub entity: crate::kg::store::KgEntity,
    pub created: bool,
}

impl EntityResolver {
    pub fn new(
        store: std::sync::Arc<dyn crate::db::KnowledgeGraphStore>,
        embeddings: Option<std::sync::Arc<dyn ironclaw_embeddings::EmbeddingProvider>>,
    ) -> Self;

    /// slug -> alias -> embedding >= 0.85 (records surface form as new alias) -> create.
    pub async fn resolve_or_create(
        &self,
        user_id: &str,
        name: &str,
        entity_type: Option<&str>,
    ) -> Result<Resolved, crate::kg::types::KgError>;
}
pub const SIMILARITY_THRESHOLD: f32 = 0.85;
```

- Behavior detail: embedding text is `format!("{name} ({ty})")`; embeddings `None` (unconfigured) skips step 3 silently; on create with embeddings, embed and store; on alias-match via embedding, call `add_alias` with the raw surface form.

- [ ] **Step 1: failing tests** — four cases: exact slug hit (no create), alias hit, embedding hit ≥0.85 records alias + returns existing, no match creates with type default `"unknown"`.
- [ ] **Step 2:** `cargo test kg::resolution 2>&1 | tail -3` → compile fail.
- [ ] **Step 3:** implement.
- [ ] **Step 4:** tests pass.
- [ ] **Step 5:** `git add src/kg && git commit -m "feat(kg): entity resolution with alias + embedding fallback"`

---

### Task 5: Write-path tools (`kg_assert`, `kg_invalidate`)

**Files:**
- Create: `src/tools/builtin/kg.rs`; Modify: `src/tools/builtin/mod.rs` (export), `src/tools/registry.rs` (add `register_kg_tools`, called from the same sites as `register_memory_tools*` — grep call sites of `register_memory_tools_with_resolver` and add the KG call beside each), `src/app.rs` (construct `EntityResolver` and pass `Arc<dyn KnowledgeGraphStore>` — upcast `Arc::clone(db) as Arc<dyn crate::db::KnowledgeGraphStore>` in the same block that wires memory tools)
- Test: `tests/kg_tools.rs` (integration; drive `Tool::execute` directly — "test through the caller")

**Interfaces:**
- Consumes: Task 2 store, Task 4 resolver, `Tool` trait (`src/tools/tool.rs:433`: `name/description/parameters_schema/execute(params, ctx) -> Result<ToolOutput, ToolError>`; build output with `ToolOutput { result, cost: None, duration, raw: None }` following `memory.rs`'s pattern).
- Produces tools:
  - `kg_assert` params: `{subject: string, predicate: string, object: string, object_is_literal?: bool=false, entity_type?: string, object_entity_type?: string, exclusive?: bool=false, valid_from?: string, confidence?: number=1.0}` → result `{fact_id, deduped, superseded: [ids], subject_id, object}`.
  - `kg_invalidate` params: `{subject: string, predicate: string, object?: string, ended?: string}` → result `{closed: [fact_ids]}`. Description must state: omitting `object` closes ALL open facts for subject+predicate.
- Both tools: resolve subject (and entity object) via `EntityResolver`; normalize `valid_from`/`ended` via `normalize_timestamp`; predicate via `PredicateName::new`; map `KgError` → `ToolError::ExecutionFailed(user-safe message)` (no paths/ids beyond the returned JSON); `provenance` = `{"conversation_id": ctx.conversation_id}` if available on `JobContext` (check `JobContext` fields; else `{}`); `source: FactSource::AgentTool`; user_id from ctx (same accessor `memory.rs` uses).

- [ ] **Step 1: failing integration test** — assert → invalidate → store shows closed fact:

```rust
#![cfg(feature = "integration")]
// setup: PG backend + EntityResolver(embeddings: None) + KgAssertTool::new(...)
#[tokio::test]
async fn kg_assert_and_invalidate_via_tools() {
    let (db, assert_tool, invalidate_tool, ctx) = kg_tool_harness().await;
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

    let closed = invalidate_tool
        .execute(
            serde_json::json!({"subject": "prime box", "predicate": "runs_model"}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(closed.result["closed"][0], fact_id.as_str());
}
```

- [ ] **Step 2:** run → compile fail. **Step 3:** implement (schemas as `serde_json::json!` blocks mirroring `memory.rs`; `requires_sanitization: false` — output is our own DB content — match whatever `memory_write` returns and copy its approval posture/rate-limiter usage). **Step 4:** pass + full integration suite unchanged. **Step 5:**

```bash
git add src/tools src/app.rs tests/kg_tools.rs && git commit -m "feat(kg): kg_assert and kg_invalidate tools"
```

---

### Task 6: Read-path tools (`kg_query`, `kg_timeline`, `kg_stats`)

**Files:** same `src/tools/builtin/kg.rs` + registry; extend `tests/kg_tools.rs`.

**Interfaces:**
- `kg_query` params `{entity: string, as_of?: string, direction?: "outgoing"|"incoming"|"both"="both", include_expired?: bool=false}` → `{entity: {id,name,type}, facts: [{predicate, object, object_kind: "entity"|"literal", valid_from, valid_to, current, confidence, source}], count}`. Resolution WITHOUT create (resolver gets a `resolve_existing` variant returning `Option<Resolved>`; entity miss → result `{entity: null, facts: [], count: 0}` — not an error).
- `kg_timeline` params `{entity?: string, limit?: number=50}` → chronological rows incl. `superseded_by`.
- `kg_stats` params `{}` → `KgStats` serialized.

- [ ] **Step 1:** failing tests: query current vs `include_expired`; `as_of` before supersession returns the old fact; timeline ordering; stats counts. (Extend the Task 5 harness — one new `#[tokio::test]` per tool.)
- [ ] **Step 2:** run → fail. **Step 3:** implement (+ `resolve_existing` in resolver + unit test for it). **Step 4:** pass. **Step 5:** commit `feat(kg): kg_query, kg_timeline, kg_stats tools`.

---

### Task 7: Extraction parsing + prompt template

**Files:**
- Create: `src/kg/extraction.rs`; Modify: `src/kg/mod.rs`
- Create: `src/hooks/prompts/kg_extraction.md`
- Test: in-module unit tests (canned LLM outputs)

**Interfaces:**
- Produces:

```rust
#[derive(Debug, Deserialize)]
pub struct ExtractedFact {
    pub subject: String,
    #[serde(default)]
    pub subject_type: Option<String>,
    pub predicate: String,
    pub object: String,
    #[serde(default)]
    pub object_is_literal: bool,
    #[serde(default)]
    pub object_type: Option<String>,
    #[serde(default)]
    pub exclusive: bool,
    #[serde(default)]
    pub valid_from: Option<String>,
    #[serde(default = "default_confidence")]
    pub confidence: f32,
}

/// Parse the model's reply: strip code fences/thinking remnants, find the first
/// JSON array, deserialize items INDIVIDUALLY (one bad item is skipped with a
/// debug log; the rest survive). Cap at MAX_FACTS_PER_SESSION = 30.
pub fn parse_extraction(reply: &str) -> Vec<ExtractedFact>;

pub const KG_EXTRACTION_PROMPT: &str = include_str!("../hooks/prompts/kg_extraction.md");
```

- Prompt template content (write exactly):

```markdown
You extract durable facts from a conversation summary for a personal knowledge graph.

Rules:
- Only durable facts (people, projects, systems, preferences, decisions, states). No conversational ephemera, no plans that were merely discussed, no facts about this extraction.
- `predicate`: short snake_case verb phrase (e.g. lives_in, runs_model, prefers, status, depends_on).
- `exclusive`: true only when the subject can have ONE current value for this predicate (lives_in, status, primary_model). Multi-valued predicates (knows, depends_on) are false.
- `object_is_literal`: true when the object is a plain value ("62 GiB", "enabled"), false when it is a named entity.
- `valid_from`: ISO date if the summary states when this became true; otherwise omit.
- `confidence`: 0.5-1.0. Facts stated directly = 0.9+; inferred = lower.
- At most 30 facts. Fewer, higher-quality facts beat many weak ones.

Reply with ONLY a JSON array, no prose:
[{"subject": "...", "subject_type": "person|project|service|tool|host|place|org|concept|unknown", "predicate": "...", "object": "...", "object_is_literal": false, "object_type": "...", "exclusive": false, "valid_from": "2026-07-16", "confidence": 0.9}]

Conversation summary and recent excerpt follow.
```

- [ ] **Step 1:** failing tests: clean array parses; array inside ```json fences parses; one malformed item among three yields two; non-JSON reply yields empty vec; >30 items truncates to 30.
- [ ] **Step 2:** run → fail. **Step 3:** implement (`serde_json::Value` array walk, per-item `serde_json::from_value`). **Step 4:** pass. **Step 5:** commit `feat(kg): extraction prompt and fault-tolerant parser`.

---

### Task 8: `KgExtractionHook`

**Files:**
- Create: `src/hooks/kg_extraction.rs`; Modify: `src/hooks/mod.rs` (export)
- Modify: `src/app.rs` — register AFTER the `SessionSummaryHook` block (~line 1176), **only when `cheap_llm.is_some()` and db + workspace_resolver exist**; never falls back to primary:

```rust
if let (Some(db), Some(ws_resolver), Some(cheap)) = (&self.db, &workspace_resolver, &cheap_llm) {
    hooks
        .register(Arc::new(crate::hooks::KgExtractionHook::new(
            Arc::clone(db) as Arc<dyn crate::db::ConversationStore>,
            Arc::clone(db) as Arc<dyn crate::db::KnowledgeGraphStore>,
            Arc::clone(ws_resolver),
            Arc::clone(cheap),
            embeddings.clone(), // Option<Arc<dyn EmbeddingProvider>> — same handle the workspace got
        )))
        .await;
}
```

- Test: `tests/kg_extraction_hook.rs` (integration) with `StubLlm` (from `ironclaw_llm` `testing` feature) scripted to return a canned JSON array.

**Interfaces:**
- Consumes: `Hook` trait exactly as `SessionSummaryHook` (`src/hooks/session_summary.rs:49-66`): `hook_points = [HookPoint::OnSessionEnd]`, `FailOpen`, `timeout Duration::from_secs(240)` (CPU prompt-eval headroom), `Semaphore::new(1)`.
- Behavior in `execute`: match `HookEvent::SessionEnd { user_id, thread_ids, .. }` (same destructure as session_summary); pull the most recent messages for the thread via `ConversationStore` (copy session_summary's fetch, cap ~8K tokens by chars/4 heuristic); read the session summary markdown if present (workspace `memory/recent.md` NOT needed — use the messages + `SessionSummary` file when locatable; keep v1 to messages+gist like session_summary does); build `CompletionRequest` with `KG_EXTRACTION_PROMPT` as system + content; call `self.llm.complete(...)`; `parse_extraction`; for each fact: `PredicateName::new`, resolver `resolve_or_create` subject/object, `normalize_timestamp` on `valid_from`, `assert_fact` with `source: FactSource::AutoExtract`, `provenance: {"conversation_id": ..., "hook": "kg_extraction"}`. Per-fact failures: `debug!` + continue. Return `HookOutcome::ok()` always.

- [ ] **Step 1:** failing integration test: harness = PG backend + `StubLlm` returning two facts (one exclusive) → fire hook `execute` with a synthetic `SessionEnd` event → store contains 2 current facts with `source = auto_extract`; re-fire → still 2 (idempotent).
- [ ] **Step 2:** run → fail. **Step 3:** implement hook + app wiring. **Step 4:** pass; `cargo test` clean. **Step 5:** commit `feat(kg): session-end extraction hook on cheap provider`.

---

### Task 9: Prompt injection of matched facts

**Files:**
- Modify: `src/workspace/mod.rs` — in the prompt-parts assembly, directly after the `memory/recent.md` block (~line 1813); `Workspace` gains `kg: Option<Arc<dyn KnowledgeGraphStore>>` + `pub fn with_kg(mut self, kg: Arc<dyn KnowledgeGraphStore>) -> Self`. Annotate the field: `// arch-exempt: optional_arc, workspace is constructed without a database in seeds/tests and libSQL-less paths; plan docs/plans/2026-07-16-temporal-kg-plan.md`
- Modify: `src/kg/mod.rs` — add `pub mod inject;` with the matcher
- Modify: `src/app.rs` — `.with_kg(Arc::clone(db) as Arc<dyn KnowledgeGraphStore>)` where the production `Workspace` is built
- Test: unit tests for the matcher in `src/kg/inject.rs`; integration test in `tests/kg_injection.rs` asserting the prompt block appears

**Interfaces:**
- Produces `src/kg/inject.rs`:

```rust
/// Extract candidate entity references from a message: every 1-3 word window,
/// slugified; returns deduped slugs (only windows with >=3 chars).
pub fn candidate_slugs(message: &str) -> Vec<String>;

/// Format current facts for matched entities, hard-capped at `max_chars`
/// (~300 tokens = 1200 chars). Entities ordered by match position; facts by
/// recorded_at desc. Returns None when nothing matched.
pub async fn build_fact_block(
    kg: &dyn crate::db::KnowledgeGraphStore,
    user_id: &str,
    message: &str,
    max_chars: usize,
) -> Option<String>;
```

- Injection call site (inside the same `!is_group_chat` gating, message text available in that assembly path — confirm the inbound message is reachable there; if the assembly fn lacks it, add an `latest_user_message: Option<&str>` parameter threaded from the caller — the diff must show both ends): appends
  `## Known facts (knowledge graph)\n- prime box — runs_model: qwen3.6-worker (since 2026-07-16)`
- Lookup is slug/alias SQL only (`find_entity_by_slug` / `find_entity_by_alias` per candidate, capped at 20 candidates) — **no embedding calls**.
- DB errors here are `debug!`-logged and skipped (`// silent-ok: prompt enrichment, degraded prompt beats failed turn`).

- [ ] **Step 1:** failing tests — `candidate_slugs("what model does the prime box run?")` contains `"prime_box"`; `build_fact_block` with seeded store returns block containing `runs_model`; unmatched message → None; cap truncates.
- [ ] **Step 2:** run → fail. **Step 3:** implement matcher + wire injection + app. **Step 4:** unit + integration pass; full `cargo test --features integration` green. **Step 5:** commit `feat(kg): knowledge-graph fact injection into system prompt`.

---

### Task 10: Final verification sweep

**Files:** none new.

- [ ] **Step 1:** `cargo fmt --check && cargo clippy --all --benches --tests --examples --all-features 2>&1 | tail -5` → zero warnings.
- [ ] **Step 2:** `cargo test 2>&1 | tail -5` and `cargo test --features integration 2>&1 | tail -5` → all green.
- [ ] **Step 3:** `bash scripts/pre-commit-safety.sh` (dispatch/projection/arch checks) → clean.
- [ ] **Step 4:** grep committed docs for absolute paths (`grep -rn '/home/' docs/plans/2026-07-16-temporal-kg*.md`) → none (doc-hygiene rule).
- [ ] **Step 5:** `git log --oneline 084edb2f..HEAD` — review the series reads as coherent increments; commit any final fixups as `chore(kg): final sweep`.
