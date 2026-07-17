# Temporal Knowledge Graph — Design

**Date:** 2026-07-16
**Status:** Approved design, pre-implementation
**Target lineage:** the deployed v1 line (branched from `feat/inbound-slack-voice` @ 084edb2f, which the live binary builds from). Fork `main` has diverged (upstream-synced, Reborn-first policy); this design deliberately targets the `src/` seams that exist and run in the deployed lineage.
**Origin:** MemPalace evaluation (2026-07-08) concluded "borrow the idea, not the system": build MemPalace's temporal entity-relationship graph natively inside IronClaw's own store, so there is one unified memory system, not two.

---

## Context

IronClaw's memory today is path-addressed markdown (`memory_documents` / `memory_chunks`) with hybrid FTS+vector search, plus episodic session summaries written as workspace files (`memory/sessions/*.md`, `memory/recent.md`). There is no structured representation of *entities* and *facts about them over time*. Questions like "what model does the prime box run?", "when did that change?", "what do I know about snflwr's launch blockers as of May?" are answered today by fuzzy retrieval over prose, not by structured facts with validity windows.

MemPalace (MIT, SQLite) demonstrates a minimal temporal triple store that works: entities + triples with `valid_from`/`valid_to`, NULL meaning unbounded, invalidation by stamping `valid_to`, rows never deleted. Its flaws are equally instructive: no atomic supersession (the agent must remember to invalidate before re-asserting), text-compared dates that break on mixed granularity, naive slug-only entity identity (collisions, no aliasing), and no automated extraction (population relies entirely on prompt discipline).

This design keeps the elegant core and fixes all four flaws.

## Goals

- **v1 (recall):** the agent answers entity questions from structured current facts via tools, with lightweight automatic injection of relevant facts into the prompt.
- **Temporal from day one:** validity windows, supersession chains, `as_of` queries, and full never-delete history are schema-level, even where the v1 query surface is minimal.
- **Self-populating:** a background extraction pass on the CPU-resident cheap model (`qwen3.6-worker`) turns finished sessions into facts at zero GPU cost, alongside explicit agent tools.
- **One store:** everything lives in IronClaw's database, both backends (PostgreSQL + libSQL), per the dual-backend rule.

## Non-goals (v1)

- Multi-hop graph traversal / shortest paths / communities (schema permits; recursive CTE later).
- Automatic contradiction *detection* (exclusivity is an explicit flag on assert; heartbeat consistency sweeps are phase 3).
- N-ary relations / reified statements (layer on later if triples prove too flat).
- Backfill of historical conversations (can be added as a one-shot job later).

---

## Schema

PostgreSQL migration `V31__knowledge_graph.sql` (verify V-number exceeds highest on `origin/staging` before landing). libSQL: same tables appended to `INCREMENTAL_MIGRATIONS` in `src/db/libsql_migrations.rs` with the standard dialect mapping (UUID→TEXT, TIMESTAMPTZ→TEXT RFC3339 UTC, JSONB→TEXT, `vector`→`F32_BLOB(N)`, partial indexes → plain indexes if unsupported).

```sql
CREATE TABLE kg_entities (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id TEXT NOT NULL,
    name TEXT NOT NULL,                 -- canonical display name
    slug TEXT NOT NULL,                 -- normalized: lowercase, [a-z0-9_]+
    entity_type TEXT NOT NULL DEFAULT 'unknown',  -- open set: person|project|service|tool|host|place|org|concept|animal|unknown|...
    properties JSONB NOT NULL DEFAULT '{}',
    embedding VECTOR,                   -- nomic embedding of "name (type)"; nullable, backfillable
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CONSTRAINT kg_unique_slug_per_user UNIQUE (user_id, slug)
);

CREATE TABLE kg_entity_aliases (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    entity_id UUID NOT NULL REFERENCES kg_entities(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL,              -- denormalized for direct alias lookup
    alias TEXT NOT NULL,
    alias_slug TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CONSTRAINT kg_unique_alias_per_user UNIQUE (user_id, alias_slug)
);

CREATE TABLE kg_facts (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id TEXT NOT NULL,
    subject_id UUID NOT NULL REFERENCES kg_entities(id),
    predicate TEXT NOT NULL,            -- normalized snake_case
    object_id UUID REFERENCES kg_entities(id),      -- entity object, XOR
    object_value TEXT,                              -- literal object ("62 GiB")
    valid_from TIMESTAMPTZ,             -- NULL = unbounded past / unknown start
    valid_to TIMESTAMPTZ,               -- NULL = currently true
    recorded_at TIMESTAMPTZ NOT NULL DEFAULT NOW(), -- transaction time (when learned)
    superseded_by UUID REFERENCES kg_facts(id),     -- change chain; set when closed by supersession
    confidence REAL NOT NULL DEFAULT 1.0,
    source TEXT NOT NULL,               -- 'agent_tool' | 'auto_extract' | 'import'
    provenance JSONB NOT NULL DEFAULT '{}',         -- {conversation_id, session_path, note}
    CONSTRAINT kg_object_xor CHECK ((object_id IS NULL) <> (object_value IS NULL))
);

CREATE INDEX idx_kg_facts_subject ON kg_facts(user_id, subject_id);
CREATE INDEX idx_kg_facts_object  ON kg_facts(user_id, object_id) WHERE object_id IS NOT NULL;
CREATE INDEX idx_kg_facts_pred    ON kg_facts(user_id, predicate);
CREATE INDEX idx_kg_facts_open    ON kg_facts(user_id, subject_id, predicate) WHERE valid_to IS NULL;
CREATE INDEX idx_kg_aliases_lookup ON kg_entity_aliases(user_id, alias_slug);
```

Temporal conventions (MemPalace's, kept):

- `valid_to IS NULL` ⇔ currently true. "Current facts" queries filter on exactly this.
- Point-in-time (`as_of T`): `(valid_from IS NULL OR valid_from <= T) AND (valid_to IS NULL OR valid_to >= T)`.
- Facts are **never deleted**. Ending a fact stamps `valid_to` (and `superseded_by` when a successor exists).
- All timestamps are normalized to UTC RFC3339 in Rust **before** storage. On libSQL this makes lexicographic TEXT comparison correct (fixes MemPalace's mixed-granularity date bug). Partial dates from tools/extraction are normalized (`2026-05` → `2026-05-01T00:00:00Z`) with the normalization noted in provenance.

## Write semantics — atomic assert

`kg_assert(subject, predicate, object, exclusive=false, valid_from=None, confidence=1.0, provenance)` executes in **one transaction**:

1. Resolve subject and object entities (below), creating them if new.
2. Look up open facts for `(user_id, subject_id, predicate)` (uses `idx_kg_facts_open`):
   - An identical open fact (same object) exists → update `confidence` (max), merge provenance, return existing id. **Dedup.**
   - `exclusive = true` → stamp `valid_to` on *all* open facts for `(subject, predicate)` regardless of object, set their `superseded_by` to the new fact's id. **Supersession.** (`valid_to` = new fact's `valid_from`, else now.)
   - `exclusive = false` → coexist (e.g. `depends_on` has many objects).
3. Insert the new fact.

Exclusivity is an explicit caller decision (functional predicates: `lives_in`, `runs_model`, `primary_model`, `status`), passed by the agent or set by the extraction prompt. No implicit mutual-exclusion magic.

`kg_invalidate(subject, predicate, object?, ended=None)` stamps `valid_to` on matching open facts without a successor (fact stopped being true, nothing replaced it). Omitting `object` closes all open facts for the pair — the tool description says so loudly.

## Entity resolution

On any name reference (tool call or extraction):

1. Exact slug match (`user_id, slug`).
2. Alias slug match (`kg_entity_aliases`).
3. Embedding cosine similarity against `kg_entities.embedding` ≥ **0.85** → match; record the surface form as a new alias.
4. No match → create entity (type from caller/extraction, else `unknown`), embed `"name (type)"` via the existing `EmbeddingProvider` (nomic, CPU), store.

Tools also accept a raw entity id to bypass resolution. Embedding is done at entity creation and on canonical rename; alias additions don't re-embed.

## Storage plumbing

- New sub-trait `KnowledgeGraphStore` in `src/db/mod.rs`, added to the `Database` supertrait. Methods (roughly): `upsert_entity`, `add_alias`, `find_entity_by_slug`, `find_entity_by_alias`, `entities_by_embedding`, `assert_fact` (the transactional op), `invalidate_facts`, `facts_for_entity(as_of, direction, include_expired)`, `facts_by_predicate`, `timeline(entity, limit)`, `kg_stats`.
- Implementations: `src/db/postgres.rs` and new `src/db/libsql/knowledge_graph.rs`. The transactional assert lives **in the store impl** (both backends support transactions), not composed in the caller.
- Typed internals per `.claude/rules/types.md`: `EntityId`, `FactId`, `PredicateName` (validated snake_case newtype), `EntityType`, `FactSource` enum (`#[serde(rename_all = "snake_case")]`). No stringly-typed ids cross module boundaries.
- Errors: `KgError` via `thiserror`; fail-loud on all DB reads (no `unwrap_or_default`).

## Tools (5)

Registered in `src/tools/builtin/kg.rs`, exported and wired in `src/tools/registry.rs` beside the four `memory_*` tools (both construction paths). All dispatch through `ToolDispatcher` like everything else.

| Tool | Signature (JSON params) | Notes |
|---|---|---|
| `kg_assert` | subject, predicate, object, `object_is_literal?`, `exclusive?`, `valid_from?`, `confidence?` | returns fact id + what it superseded |
| `kg_invalidate` | subject, predicate, `object?`, `ended?` | closes open facts; no successor |
| `kg_query` | entity, `as_of?`, `direction?` (out/in/both), `include_expired?` | current facts by default; each fact carries `current: bool`, dates, confidence, source |
| `kg_timeline` | `entity?`, `limit?` (default 50) | chronological fact history incl. supersession chains |
| `kg_stats` | — | entity/fact counts, current vs expired, top predicates |

Rate limiting mirrors `memory_write`. `kg_assert`/`kg_invalidate` follow the same approval posture as `memory_write`.

## Auto-extraction (the worker's lane)

New `KgExtractionHook` on `HookPoint::OnSessionEnd`, registered in `src/app.rs` next to `SessionSummaryHook`. Same hardening: `FailOpen`, concurrency `Semaphore(1)`, generous timeout (CPU prompt-eval; the cheap-lane `LLM_REQUEST_TIMEOUT_SECS=600` applies).

- **Input:** the episodic `SessionSummary` (gist, decisions, open threads — already produced) plus a bounded transcript tail (~8K tokens max). Never the full conversation.
- **Model:** calls the **standalone cheap provider** (`cheap_llm` in app deps) directly — guaranteed `qwen3.6-worker`, zero GPU contention. If no cheap provider is configured, the hook logs and skips (fail-open); it does not fall back to the primary.
- **Prompt:** instructs extraction of durable facts only (not conversational ephemera), returning strict JSON: `[{subject, subject_type, predicate, object, object_is_literal, exclusive, valid_from?, confidence}]`. Prompt template lives in `src/hooks/prompts/kg_extraction.md`, loaded via `include_str!()` — file-based per repo convention, **not** inline Rust strings.
- **Processing:** parse (reject malformed items individually, not the batch), sanitize predicates/names, cap at N=30 facts per session, run each through `assert_fact` with `source=auto_extract`, provenance `{conversation_id, session_path}`. Dedup makes re-runs idempotent.

## Recall injection (v1)

In the system-prompt build path (near the `memory/recent.md` injection in `src/workspace/mod.rs`): exact/alias slug matching of the inbound user message tokens against `kg_entity_aliases`/`kg_entities` (SQL lookup, **no embedding call on the hot path**), then inject matched entities' current facts, capped at ~300 tokens total, formatted compactly:

```
## Known facts (knowledge graph)
- prime box — runs_model: qwen3.6:27b (since 2026-07-16); ram: 62 GiB (since 2026-07-15)
```

Skipped in group chats (same rule as episodic recall). If nothing matches, nothing is injected.

## Phase 3+ (seams designed, not built)

- **Heartbeat consistency sweep:** via the existing `HeartbeatRunner` per-tick seam (the `with_session_memory` analog): stale high-confidence facts (`recorded_at` old, still open), predicates with suspicious multi-open sets, orphan entities. Reports via notification, does not auto-mutate.
- **Multi-hop `kg_path` / neighborhood queries:** recursive CTE on `kg_facts`.
- **`as_of` in injection** and richer timeline rendering.
- **Backfill job** over historical `memory/sessions/*.md`.

## Error handling

- Repository layer: fail loud, `KgError` with context; no silent empty results on DB failure.
- Hook: fail-open (extraction failure never blocks session end), one warn-level log per failure with conversation id.
- Channel edge: tool errors map to user-safe messages; no paths/internal ids leak (per error-handling rule).
- Extraction JSON: per-item rejection with a debug log of the rejected fragment; batch continues.

## Testing

- **Unit:** slug/alias normalization; timestamp normalization (incl. partial dates, non-UTC inputs); temporal predicate correctness (`as_of` boundaries, NULL conventions); assert semantics (dedup, exclusive supersession chain, XOR object); extraction JSON parsing against canned worker outputs (good, malformed, mixed).
- **Integration (`--features integration`, PG):** drive through the **tools** (per "test through the caller"): assert → query → supersede → timeline round-trips; injection path produces expected prompt block; hook end-to-end with a stub LLM (`StubLlm` from `ironclaw_llm` testing feature).
- **libSQL parity:** same store-level contract tests run against both backends (mirror existing dual-backend test patterns); explicit test for RFC3339 lexicographic comparison on libSQL.
- Existing suites must pass unchanged.

## File map

| Action | File |
|---|---|
| Create | `migrations/V31__knowledge_graph.sql` |
| Modify | `src/db/libsql_migrations.rs` (append KG tables) |
| Modify | `src/db/mod.rs` (`KnowledgeGraphStore` sub-trait) |
| Modify | `src/db/postgres.rs` (impl) |
| Create | `src/db/libsql/knowledge_graph.rs` (impl) |
| Create | `src/kg/` module (domain types, entity resolution, timestamp/slug normalization) |
| Create | `src/tools/builtin/kg.rs` (5 tools) |
| Modify | `src/tools/builtin/mod.rs`, `src/tools/registry.rs` (registration) |
| Create | `src/hooks/kg_extraction.rs` (`KgExtractionHook`) |
| Modify | `src/app.rs` (hook registration, injection wiring) |
| Modify | `src/workspace/mod.rs` (fact injection block) |
| Create | extraction prompt template file |
| Create | tests (unit + integration + parity) |

## Phasing

Phases 1–3 together are the v1 scope of this design (one implementation plan). Phase 4 is future work with its own plan.

1. **Phase 1 — store + tools:** schema, `KnowledgeGraphStore`, both backends, 5 tools, tests. Graph usable explicitly.
2. **Phase 2 — extraction:** `KgExtractionHook` on the cheap provider. Graph self-populates.
3. **Phase 3 — injection:** alias-match prompt injection. Recall becomes automatic.
4. **Phase 4 (later, separate plan):** heartbeat sweep, multi-hop, backfill.
