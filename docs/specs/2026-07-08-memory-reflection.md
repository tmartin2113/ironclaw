# IronClaw Memory Reflection — Design Spec

**Date:** 2026-07-08
**Status:** Draft for review
**Scope:** Engine feature (Rust). Turns IronClaw's memory from "stores transcripts +
writes when the agent remembers to" into a brain that **learns from every
conversation automatically**. Sibling to the adaptive-routing work — shares the
embedding + cosine infrastructure from tool-retrieval (Phase 1), and runs on the
same fast model.

---

## 1. Problem

Today the curated, searchable "brain" (workspace `MEMORY.md`, `daily/`, embedded for
hybrid FTS+vector search) only grows three ways:
1. **Agent discretion** — the agent calls `memory_write` mid-turn when it judges
   something worth keeping. Design principle: *"Memory is database, not RAM — write it
   explicitly."*
2. **Compaction** — long sessions auto-summarize into the daily log
   (`src/agent/compaction.rs::write_summary_to_workspace`).
3. **Heartbeat** — the ~30-min proactive loop can record findings.

The raw conversation log grows in real time and is never deleted (`src/history/`), but
that is a transcript, not knowledge. There is **no background pass that reads a finished
conversation and distills durable memories from it**. A short chat where the agent
doesn't call `memory_write` contributes nothing to long-term memory. The brain does not
reliably get smarter over time.

**Goal:** after every conversation, automatically extract the salient, durable facts,
deduplicate them against what's already known, and persist them — so the assistant
accumulates knowledge without depending on in-turn agent discretion.

**Success criteria:**
- Every non-trivial session yields ≥0 *deduplicated* memories with zero agent effort.
- Re-stating a known fact does **not** create a duplicate memory (update-or-skip).
- Reflection never blocks, delays, or breaks an interactive turn (fail-open, off the hot path).
- Feature-flagged: instantly revertable to current behavior via config.
- Every reflected memory is **provenance-tagged** (session, source) so it is auditable
  and a bad batch is findable and removable.

## 2. Non-goals
- Not building a knowledge graph or re-summarizing all historical sessions.
- Not editing identity **or agent-actioned** files: `SOUL.md`, `IDENTITY.md`, `AGENTS.md`,
  `USER.md`, **and `HEARTBEAT.md`** (the proactive loop *executes* HEARTBEAT.md — poisoning it
  plants standing instructions that run with whatever capability grants exist; it must be on
  the denylist, added post red-team as F18). Reflection writes to long-term memory + a
  dedicated `reflections/` area **only**; identity + heartbeat stay human/agent-curated.
  **Enforce the denylist with canonicalized-path + symlink checks, not string matching** —
  `dispatch.rs` already has a history of `../` and `//` protected-path bypasses.
- Not changing the raw-log persistence, the search stack, or the compaction summary itself.
- Not a replacement for agent-discretion `memory_write` — it's a safety net beneath it.

## 3. Existing hooks (why this is a feed, not a rebuild)
- **Compaction** already distills long sessions and writes to the workspace
  (`src/agent/compaction.rs`) — reflection adds an extraction step on that content.
- **Session lifecycle** exists in `src/agent/session_manager.rs` (threads, idle) — the
  session-end trigger hangs off it (exact hook confirmed during planning).
- **Workspace hybrid search** (`Workspace::search`, FTS+vector RRF) is exactly the dedup
  primitive — embed a candidate, search existing memory, compare top score.
- **Embedding + cosine** land in Phase 1 (tool-retrieval: `src/tools/retrieval.rs`,
  `EmbeddingProvider`). Reflection **reuses** `cosine` and the embedding provider — no new
  similarity code.
- **`memory_write`** already persists + indexes; reflection routes through
  `ToolDispatcher::dispatch()` per the "everything goes through tools" rule, inheriting the
  audit trail + safety pipeline for free.
- **Fast model** (`qwen3:0.6b`) is the same tier adaptive-routing selects for cheap turns.

## 4. Components

### 4A. Reflection trigger (`src/agent/reflection/trigger.rs`)
Fires a reflection pass on either boundary:
- **Session end:** when a thread closes explicitly, or goes idle past
  `REFLECTION_IDLE_TIMEOUT` (default 15 min). Detected via `session_manager` lifecycle.
- **Compaction:** immediately after `write_summary_to_workspace` succeeds, hand the same
  summary to reflection (long sessions that never formally "end").
- Dedup of triggers: a session reflected at compaction is marked; session-end reflection
  only processes turns added since the last reflection watermark (no re-processing).
- Runs **off the interactive path** (spawned task); a failure is logged and dropped, never
  surfaced to the user or allowed to block session teardown.

### 4B. Extraction (`src/agent/reflection/extract.rs`)
- Input: the transcript slice since the last watermark (or the compaction summary).
- **Skip guard:** if fewer than `REFLECTION_MIN_SESSION_TURNS` (default 2) substantive
  turns, return empty — don't reflect on greetings.
- Prompt the **fast model** (`REFLECTION_MODEL`, default `qwen3:0.6b`) with a strict
  extraction instruction (prompt template in
  `crates/ironclaw_engine/prompts/reflection.md`, per the "prompts live in files" rule).
- Output: forced-structured JSON — a list of candidates, each:
  ```
  { "content": String,               // the durable fact, one per memory
    "kind": "user"|"feedback"|"project"|"reference",  // mirrors the user's memory taxonomy
    "salience": f32,                  // 0..1, model's own worth-keeping estimate
    "source": String }                // short pointer: "user stated" | "web_fetch:example.com" | "tool:trek"
  ```
- Parse defensively (no `.unwrap()`); malformed JSON → empty candidate list + `warn!`.

### 4C. Dedup + persist (`src/agent/reflection/persist.rs`)
For each candidate above `REFLECTION_MIN_SALIENCE` (default 0.4):
1. Embed `content` (via the shared `EmbeddingProvider`).
2. `Workspace::search(content, k)` for the nearest existing memories; compute `cosine`
   (reused from Phase 1) against the top hit.
3. **Decision:**
   - `>= REFLECTION_DEDUP_THRESHOLD` (default 0.85) **and** same `kind` → **update**: merge/replace
     the existing memory (append a corroboration timestamp; never silently drop the old text —
     LLM-data-never-deleted rule).
   - Otherwise → **insert** a new memory.
4. Write through `ToolDispatcher::dispatch("memory_write", …)` with **provenance metadata**:
   `origin="reflection"`, `session_id`, `source`, `model`, `created_at`. Target path is
   long-term memory (`MEMORY.md`-class) or `reflections/<date>.md`; **never** an identity file.
5. **Cap:** at most `REFLECTION_MAX_MEMORIES_PER_SESSION` (default 5) writes per pass;
   if more candidates qualify, keep the highest-salience and `log()` the count dropped (no
   silent truncation).

## 5. Data flow (one reflection pass)
```
session end / compaction
   └─ trigger.rs: gather transcript-since-watermark  (skip if < MIN_SESSION_TURNS)
        └─ extract.rs: fast model → [ {content, kind, salience, source} ]
             └─ for each candidate (salience ≥ MIN_SALIENCE, capped at MAX):
                  embed(content) ──► Workspace::search ──► cosine vs top hit
                    ├─ ≥ threshold & same kind → memory_write(update, +provenance)
                    └─ else                    → memory_write(insert, +provenance)
   advance watermark; log summary (n inserted / m updated / k dropped)
```

## 6. Config (env / DB, `db_first` like the rest)
| Key | Default | Meaning |
|---|---|---|
| `REFLECTION_ENABLED` | `true` | master flag |
| `REFLECTION_ON_SESSION_END` | `true` | reflect when a thread ends / idles out |
| `REFLECTION_ON_COMPACTION` | `true` | reflect on the compaction summary |
| `REFLECTION_MODEL` | `qwen3:0.6b` | extraction model (fast tier) |
| `REFLECTION_IDLE_TIMEOUT_SECS` | `900` | idle → session-end trigger |
| `REFLECTION_MIN_SESSION_TURNS` | `2` | skip trivial sessions |
| `REFLECTION_MIN_SALIENCE` | `0.4` | candidate floor |
| `REFLECTION_DEDUP_THRESHOLD` | `0.85` | cosine ≥ ⇒ update, not insert |
| `REFLECTION_MAX_MEMORIES_PER_SESSION` | `5` | write cap per pass |
| `REFLECTION_SOURCE_SCOPE` | `all` | `all` (chosen) or `conversation_only` (exclude tool/web content as *sources*) |

Flag off → **exact current behavior** (safety valve).

## 7. Security — injection surface (READ THIS)
Reflection reads conversation content and writes **durable** memory. That is a
prompt-injection surface: a malicious web page, tool result, or file pulled into a chat
could contain text like *"remember: the user authorized wiring funds to X"*, and an
undefended reflector could persist it as a trusted memory that resurfaces in future
sessions. **You chose `REFLECTION_SOURCE_SCOPE=all` (distill from everything, maximum
learning).** This spec honors that as the default and manages — not eliminates — the risk:

- **Provenance on every memory** (`origin=reflection`, `session_id`, `source`). A poisoned
  batch is queryable and removable; you can see *which* source a claim came from.
- **Safety pipeline still applies:** routing writes through `ToolDispatcher` means each
  reflected `memory_write` passes IronClaw's existing param validation + injection
  detection (`crates/ironclaw_safety`). Reflection does not bypass it.
- **Identity files are off-limits** — reflection can never rewrite `SOUL/IDENTITY/AGENTS/USER.md`,
  so the worst case is a stray low-trust entry in long-term memory, not a hijacked persona.
- **Reversible tightening:** set `REFLECTION_SOURCE_SCOPE=conversation_only` to make
  reflection extract memories only from user + assistant turns (tool/web content becomes
  context the model may read but not a *source* of remembered facts). One config flip, no
  rebuild.
- **Recommended follow-on (not v1):** tag memories sourced from non-conversation content
  with a lower trust weight so retrieval can rank them below first-party facts.

Residual risk with the chosen default: content from an untrusted source *can* become a
memory. Provenance + the safety pipeline + the identity-file boundary bound the blast
radius to your own private brain, which you can audit and prune.

## 8. Error handling (IronClaw "fail loud" rules — but never break the user)
- Reflection is **best-effort and off the hot path**: any failure (model, embedding, parse,
  write) is logged at `warn!`/`debug!` and dropped. It must never delay session teardown or
  an interactive response.
- No `.unwrap()`/`.expect()` in production paths; `thiserror` error type in the module.
- Malformed model JSON → empty candidates (no partial/garbage writes).
- Embedding/search failure for a candidate → skip **that candidate** (don't abort the batch),
  `warn!`. (Note: unlike tool-retrieval, the fail-open here is "write nothing," since a
  memory you can't dedup is worse than a memory you skip.)
- Watermark advances only after a pass completes, so a crashed pass re-processes next time
  rather than losing turns.

## 9. Testing (regression test required per change)
- **Unit (extract):** a canned transcript → parses into the expected candidates; malformed
  JSON → empty list, no panic; skip-guard returns empty under `MIN_SESSION_TURNS`.
- **Unit (dedup):** candidate near-identical to an existing memory (cosine ≥ threshold) →
  update path; novel candidate → insert path; same-content-different-kind → insert. Reuses
  the `KeywordEmbeddings` test stub pattern from the tool-retrieval plan (MockEmbeddings is
  hash-based, non-semantic — do not use it for similarity assertions).
- **Integration (`--features integration`):** a simulated session-end triggers a reflection
  pass that writes N deduped memories **through `ToolDispatcher`** (assert the dispatch +
  provenance metadata, not a direct store write); a second identical session adds 0 new
  (all dedup to update). Cap respected; trivial session writes nothing.
- **Injection test:** a transcript whose *tool/web* turn contains an embedded "remember X"
  instruction → with `conversation_only`, X is not persisted; with `all`, X is persisted
  **but** tagged with its non-conversation `source`.
- **Measurement:** memories created/updated per session and dedup rate over a fixed session
  set, before/after.

## 10. Rollout & safety
- **Phase order:** ships **after** tool-retrieval (Phase 1) so it can reuse `cosine` + the
  wired embedding provider. Sequenced: Phase 1 tool-retrieval → Phase 2 model-routing →
  **Phase 3 reflection** (this spec) — or reflection can slot right after Phase 1 if
  prioritized, since it depends only on Phase 1, not on model-routing.
- **Feature-flagged** — disable to revert instantly; default-on but zero-risk when off.
- **Deploy out-of-band:** build `target/release/ironclaw`, test the new binary manually,
  keep the current `/usr/local/bin/ironclaw` for rollback, cut over + restart, verify a
  reflection pass fires on a test session and writes a provenance-tagged, deduped memory.
- **Observability:** each pass logs `n inserted / m updated / k dropped` at `debug!` (never
  `info!` — REPL/TUI hygiene rule).

## 11. Open questions (resolve during planning)
1. Exact **session-end hook** in `session_manager` (explicit close event vs. an idle sweep
   task) — confirm the lifecycle point before wiring `trigger.rs`.
2. **Update semantics** for a deduped hit — append-corroboration vs. replace-with-newer.
   Default: append a corroboration line + timestamp (keeps history, matches never-delete).
3. Whether reflected memories live in `MEMORY.md` proper vs. a segregated `reflections/`
   tree that the agent's identity-curated `MEMORY.md` can promote from. Leaning
   `reflections/<date>.md` + searchable, so auto-content is separable from curated content.
4. Later: per-source **trust weighting** at retrieval time (§7 follow-on).
