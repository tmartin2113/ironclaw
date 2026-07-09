# IronClaw Adaptive Routing — Design Spec

**Date:** 2026-07-08
**Status:** Draft for review
**Scope:** Engine feature (Rust). Makes the agent fast *and* fully capable by
selecting the right tools and model *per turn*, automatically. Foundation for the
low-latency voice layer (Phase 3).

---

## 1. Problem

Every turn injects **all enabled MCP tools + skills** into the prompt. With 6 MCP
servers (~200 tools; TREK alone = 120, Vibe-Trading = 54) the context reached
**~59K tokens → ~16–60s time-to-first-token**. Disabling the heavy servers dropped
it to ~18.8K / ~16s cold / ~2.4s warm — but the agent then *literally cannot use*
those tools. Manual toggling is unacceptable (user requirement).

**Goal:** the agent keeps access to *all* tools, but only the handful relevant to
each message are injected, and trivial turns use a fast small model. No toggling.

**Success criteria:**
- Full-tool capability retained (any tool reachable when relevant) with a lean
  per-turn context (target ≤ ~12K tokens on a typical turn).
- Warm-turn latency stays in the low-single-digit seconds; simple/chit-chat turns
  sub-second-to-first-token via the fast model.
- Feature-flagged: instantly revertable to current behavior via config.

## 2. Non-goals
- Not changing tool implementations, MCP servers, the gateway, or Open WebUI.
- Not building the voice pipeline itself (this is the routing layer it rides on).
- Not touching skills gating/budget (already exists and works).

## 3. Existing hooks (why this is a feed, not a rebuild)
- Turn loop assembles tools via `ToolRegistry::tool_definitions_visible_under(policy)`
  (`src/worker/job.rs:357`), and **`RuntimePolicy.selected_tools`** already restricts
  visibility (see `src/channels/web/handlers/traces.rs`). We *populate* `selected_tools`;
  the filter path already exists.
- `EmbeddingProvider::embed(text)` (nomic) is wired (`crates/ironclaw_embeddings`).
- Skills already do gate→score→budget→attenuate (`crates/ironclaw_skills/src/selector.rs`);
  tool-retrieval mirrors that shape for tools.

## 4. Components

### 4A. Tool-Retrieval (per-turn tool selection) — *Phase 1, highest value*
New module `crates/ironclaw_engine/src/tool_retrieval.rs` (or `src/tools/retrieval.rs`):
- **Index (once):** for each registered tool, embed `"{name}: {description}"` and cache
  the vector. Rebuild the index on tool-registry change (MCP add/remove/toggle) and at
  startup. Cache keyed by a hash of the tool set.
- **Per turn:** embed the user's latest message (optionally + last assistant turn for
  context); cosine-rank all tools; take **top-K** (config, default 10) above a **min score**.
- **Core set:** always include a small always-on set (`memory_*`, `message`, and any
  configured essentials) regardless of score, so the agent never loses baseline function.
- **Output:** `selected_tools = core ∪ top-K`. Feed into the turn's `RuntimePolicy`.
- **Fallback (fail toward capability):** if embeddings error/unavailable, use *all*
  tools + `warn!` (never silently drop tools). Documented, rare; reverts latency only
  on failure.

### 4B. Model Routing (fast/deep tier) — *Phase 2*
`src/agent/model_router.rs` (extends the existing command-router concept):
- **Classify each turn** as `Fast` or `Deep`:
  - `Deep` if: retrieval's top tool score ≥ threshold (message likely needs a tool),
    OR the message matches tool/command intent, OR conversation state requires it.
  - `Fast` otherwise (greetings, simple Q&A, acknowledgements).
- **Fast path:** `qwen3:0.6b` (already pulled), `selected_tools = ∅` (or core-only),
  trimmed context (skip heavy skills + full memory retrieval). Near-instant TTFT.
- **Deep path:** `qwen3.6:27b` + retrieved tools + full context.
- **Escalation (speculative fast):** if the fast model's output indicates it needs a
  tool/more depth, re-run the turn on the deep path. Start with pre-turn classification;
  add escalation only if misroutes are common.
- Classifier starts **rules + retrieval-score based** (cheap, deterministic). A tiny
  `qwen3:0.6b` classifier call is a later option if rules underperform.

## 5. Data flow (one turn)
```
message → model_router.classify()
  ├─ Fast:  model=qwen3:0.6b, policy.selected_tools=core-only, trimmed ctx → run
  │          └─ if needs-tools signal → escalate to Deep
  └─ Deep:  tool_retrieval.select(message) → policy.selected_tools = core ∪ topK
             model=qwen3.6:27b, full ctx → run full agent loop
tools injected via tool_definitions_visible_under(policy) → stream response
```

## 6. Config (env / DB, `db_first` like the rest)
| Key | Default | Meaning |
|---|---|---|
| `TOOL_RETRIEVAL_ENABLED` | `true` | master flag for 4A |
| `TOOL_RETRIEVAL_TOP_K` | `10` | max retrieved tools/turn |
| `TOOL_RETRIEVAL_MIN_SCORE` | `0.2` | similarity floor |
| `TOOL_CORE_SET` | `memory_search,memory_write,memory_tree,memory_read,message` | always-on |
| `MODEL_ROUTING_ENABLED` | `true` | master flag for 4B |
| `FAST_MODEL` | `qwen3:0.6b` | fast tier |
| `DEEP_MODEL` | `qwen3.6:27b` | deep tier |
| `ROUTING_DEEP_SCORE` | `0.35` | retrieval score that forces Deep |

Both flags default on but flip to `false` → **exact current behavior** (safety valve).

## 7. Error handling (IronClaw "fail loud" rules)
- Embedding failure → all-tools fallback + `warn!` (capability preserved; never silent).
- Router failure/uncertainty → default **Deep** (safe: full capability).
- Index staleness → rebuild on registry mutation + startup; hash-guarded.
- No `.unwrap()`/`.expect()` in production paths; `thiserror` error types.

## 8. Testing (regression test required per change)
- **Unit:** retriever ranks `"plan a trip to Tokyo"` → trip/place tools high; `"what's 6×7"`
  → no high scorers (core-only). Core set always present. Score floor respected.
- **Unit:** router classifies greetings→Fast, tool-intent→Deep; fallback→Deep on error.
- **Integration (`--features integration`):** a turn asserts `available_tools` = core∪topK
  (count-bounded), not the full 200. Fast-path turn uses `FAST_MODEL`, deep uses `DEEP_MODEL`.
- **Measurement harness:** `/v1/responses` `input_tokens` and cold/warm timing before/after,
  for a fixed prompt set (chit-chat, travel, trading, mixed).

## 9. Rollout & safety
- **Phased:** Phase 1 = tool-retrieval (biggest win, lowest risk). Phase 2 = model routing.
  Phase 3 = voice hooks (streaming fast-path for TTS).
- **Feature-flagged** — disable to revert instantly.
- **Deploy out-of-band:** build `target/release/ironclaw`, test the new binary manually
  (as during the gateway debug), keep the current `/usr/local/bin/ironclaw` for instant
  rollback, cut over + restart, verify `/v1/responses` + a measured turn, then done.

## 10. Voice hooks (why this unblocks Phase 3)
The fast/deep split *is* the voice "adaptive routing": conversational voice turns take the
Fast path (sub-second first token) → feed streaming TTS; substantive requests take Deep +
tools. The voice layer (streaming STT → agent → streaming TTS) sits directly on this. This
spec must ensure the **fast path streams tokens** (already the engine default) so TTS can
speak sentence-by-sentence.

## 11. Open questions (resolve during planning)
1. Exact **core always-on set** — is `sandbox`/`ocr`/`browser` core, or retrieval-only?
2. Retrieval granularity — per **tool**, or per **MCP server group** (coarser, cheaper)?
3. Fast-path **escalation** — pre-classify only (v1) vs. add "fast model asked for a tool"
   detection (v2)?
4. Where model selection currently happens per turn (confirm the exact injection point in
   `reason_ctx`/`ToolCompletionRequest`) before wiring the router.
