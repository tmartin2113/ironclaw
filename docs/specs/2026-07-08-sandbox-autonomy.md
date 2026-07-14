# IronClaw Sandbox Autonomy + Capability Grants — Design Spec

**Date:** 2026-07-08
**Status:** Draft for review
**Scope:** Engine + tools feature (Rust). The **enforcement layer** beneath the new
SOUL.md charter ("bold inside the sandbox, ask at the edge"). Makes the edge a
*mechanism*, not a prompt instruction: external effects are blocked even when the
agent's judgment fails or is manipulated by injected content. Pairs with the memory-
reflection spec — its signed-grant model neutralizes grant *forgery* from reflected
content, but **not** misuse of an already-granted capability driven by poisoned memory
(see §12, F15/F16 — that needs provenance-taint, added post red-team review).

> **⚠ Post-review status:** an adversarial threat-model review (2026-07-08) found 18
> issues, 4 Critical/High, that materially revise this design. **§12 is now the binding
> part of this spec** — it amends §4/§7 and must be honored by the implementation plan.
> The core sections below are preserved for context, but read §12 first.

---

## 1. Problem

The revised `SOUL.md` gives the agent standing autonomy inside sandboxed environments and
requires admin permission at the edge (external sends, money, host/security/credentials,
irreversible external effects). But **`SOUL.md` is prose the model *should* follow — not
something it *must*.** A jailbroken, confused, or injection-manipulated agent can ignore
it. And "unless permission is given by the admin" is itself an escalation surface: if
"permission" is anything the agent can assert, remember, or read from conversation, then a
malicious web page or tool result can manufacture it (exactly the reflection injection
path: poisoned content → reflected "memory" → agent believes it was authorized).

**Goal:** enforce the edge in code at the one chokepoint every action already flows
through (`ToolDispatcher::dispatch()`), so that:
- Sandbox-internal actions run with **zero friction** (standing autonomy — no gate).
- Edge-crossing actions run **only** with a valid, **unforgeable, admin-issued** capability
  grant, or an interactive admin approval — and **fail closed** otherwise.
- No amount of injected content, agent memory, or self-assertion can synthesize authority.

**Success criteria:**
- Internal tools execute without prompting; edge tools without a grant always stop for approval or deny.
- A forged / expired / revoked / scope-mismatched / memory-planted "grant" is never honored.
- The whole posture is behind one flag (`SANDBOX_AUTONOMY_ENABLED`) that reverts to
  today's ask-for-everything behavior instantly.
- Every autonomous action is audited (`ActionRecord`) and reviewable.

## 2. Non-goals
- Not replacing `SandboxPolicy` (ReadOnly/WorkspaceWrite/FullAccess) or the network
  allowlist — those still bind *underneath* this; a grant never exceeds what the sandbox
  policy physically permits.
- Not a general RBAC/multi-tenant system — single admin/owner (the host operator).
- Not changing tool implementations — only classifying them and gating dispatch.
- Not the SOUL.md charter itself (separate artifact; this enforces what it describes).

## 3. Existing hooks (why this is a feed, not a rebuild)
- **`ToolDispatcher::dispatch()`** (`src/tools/dispatch.rs`) — every gateway/CLI/routine/
  agent action already routes through it (the "everything goes through tools" rule). One
  authorization check here covers all callers.
- **Tool-approval gates** already exist (`/api/chat/gate/resolve`, pending-gate rehydration
  in `src/channels/web/server.rs`, auth-gate display in `src/bridge/router.rs`). "Require
  admin approval" reuses this — no new interactive plumbing.
- **Secrets store** (AES-256-GCM, OS-keychain master key, `src/secrets/`) — the model for a
  host-held signing key the agent can *verify* against but never *sign* with.
- **Ed25519 offline signed tokens** — the exact primitive, already proven in the user's
  snflwr.ai license-server work; grants reuse that shape.
- **`RuntimePolicy`** (already extended by the tool-retrieval work) — carries per-turn
  policy into the loop; autonomy decisions attach here.
- **`ActionRecord`** audit trail + safety pipeline — inherited for free at the dispatcher.
- **Typed-newtype rule** (`.claude/rules/types.md`) — `Capability`, `GrantId`, `AdminId`
  are newtypes/enums, never strings.

## 4. Components

### 4A. Edge classification (`src/tools/edge.rs`)
Every tool carries an `EdgeClass`:
```rust
enum EdgeClass {
    SandboxInternal,                     // filesystem/compute/experiment inside the box
    EdgeCrossing(Capability),            // needs a grant or approval
}
enum Capability {                        // wire-stable, snake_case serde
    NetworkWrite,      // side-effecting egress (POST/PUT/DELETE), even to allowlisted hosts
    MessageSend,       // messages/email/posts to people or external services
    Financial,         // money/assets/contracts
    HostMutation,      // host filesystem/system/service changes outside the sandbox
    CredentialAccess,  // reading/using stored secrets beyond sandbox-scoped ones
    AccessControl,     // sharing/permissions/security settings
    ExternalDelete,    // irreversible deletion of data outside the sandbox
}
```
- **Fail-closed default:** a tool with no explicit classification is treated as
  `EdgeCrossing(HostMutation)` (the most conservative). Built-in tools are classified in a
  reviewed table; **MCP / dynamically-built tools default to edge** unless an admin override
  marks them internal.
- **Network nuance:** read-only egress to allowlisted endpoints may be `SandboxInternal`;
  any *side-effecting* network call is `NetworkWrite` (edge) — reads are safe, writes are the edge.
- The classification is data, not prompt — the model cannot argue its way to a lower class.

### 4B. Capability grant store (`src/autonomy/grants.rs`)
A grant pre-authorizes a capability so the agent can act at that edge without a per-action
prompt:
```rust
struct CapabilityGrant {
    id: GrantId,
    capability: Capability,
    scope: GrantScope,          // optional target + limits (see below)
    granted_by: AdminId,
    issued_at: Timestamp,
    expires_at: Option<Timestamp>,
    max_uses: Option<u32>,
    uses: u32,
    revoked: bool,
    signature: Vec<u8>,         // Ed25519 over the canonical (id..max_uses) fields
}
struct GrantScope { target: Option<String>, /* e.g. "telegram", "<=USD 20" */ }
```
Rules that make it robust:
- **Unforgeable:** signed with a host-held Ed25519 private key (in the secrets store /
  keychain). The agent process holds only the **public** key — it can *verify* a grant but
  can never *mint* one.
- **Admin-only issuance:** grants are created **exclusively** through an admin-authenticated
  path — the gateway with admin auth, or a host CLI (`ironclaw autonomy grant …`). There is
  **no tool** the agent can call to issue, widen, or un-revoke a grant. Injected content and
  agent memory have no path to the signing key.
- **Never memory-derived:** the grant store is a dedicated, signed table — *not* workspace
  memory. Reflection/`memory_write` can never produce a grant. A "grant" appearing in
  `MEMORY.md` or a conversation is ignored by construction (only signature-valid store rows count).
- **Scoped, expiring, revocable, metered:** `expires_at`, `max_uses`, `scope.target`,
  `revoked` — autonomy that expands *and contracts* safely.
- Stored dual-backend (Postgres + libSQL) per the persistence rule.

### 4C. Authorization at the dispatcher (`src/tools/dispatch.rs`)
Before executing any tool, `AutonomyPolicy::authorize(edge_class, params, &grants, cfg)`
returns:
```
Allow           -> execute now (record ActionRecord)
RequireApproval -> raise the existing approval gate to the admin channel;
                   on approval, execute (and OFFER to mint a scoped grant for next time)
Deny            -> refuse + explain
```
Decision table:
| Situation | Result |
|---|---|
| `SANDBOX_AUTONOMY_ENABLED=false` | every tool → `RequireApproval` (today's behavior) |
| `SandboxInternal` | `Allow` (standing autonomy) |
| `EdgeCrossing(c)` + valid grant matching `c` + scope + not expired/revoked/exhausted | `Allow`, increment `uses`, audit |
| `EdgeCrossing(c)`, no valid grant, `AUTONOMY_UNGRANTED_EDGE=require_approval` | `RequireApproval` |
| `EdgeCrossing(c)`, no valid grant, `AUTONOMY_UNGRANTED_EDGE=deny` | `Deny` |
| classification/verification error, or unknown tool | `RequireApproval` (**fail-closed** — never silent Allow) |
- Grant matching also re-checks the **sandbox policy + allowlist** — a grant can't authorize
  something the sandbox physically forbids (defense in depth; grant is necessary, not sufficient).

### 4D. Blast-radius caps + kill switch (`src/config/autonomy.rs`)
Even internal autonomy is bounded:
- `AUTONOMY_MAX_INTERNAL_ACTIONS_PER_TURN` (default e.g. 50) → over the cap, pause and
  check in (prevents runaway loops cooking the box). `log()` when hit — no silent stop.
- Existing per-tool fuel/rate limits still apply.
- `SANDBOX_AUTONOMY_ENABLED=false` is the one-flip revert to ask-everything.

### 4E. Reversibility — sandbox snapshots (hardening, Phase 2)
Back the charter's "reversible by design" claim: snapshot a per-project sandbox before an
autonomous batch, `ironclaw autonomy rollback <project>` to restore. Builds on the
microVM/Docker layer + workspace `undo_managers`. Makes in-sandbox boldness truly free.

### 4F. Autonomy digest (hardening, Phase 2)
A periodic "what I did on my own" report projected from `ActionRecord` (natural fit with
reflection/heartbeat) so the admin audits autonomy without supervising it live —
trust-but-verify.

## 5. Data flow (one tool call)
```
agent/gateway/CLI → ToolDispatcher::dispatch(tool, params)
   └─ edge = classify(tool)                         (4A; unknown → edge, fail-closed)
   └─ AutonomyPolicy::authorize(edge, params, grants, cfg)   (4C)
        ├─ Allow           → run tool → ActionRecord
        ├─ RequireApproval → existing approval gate → admin says yes → run
        │                       └─ optionally: admin mints a scoped grant (4B, signed)
        └─ Deny            → refuse with reason
   (internal actions counted against AUTONOMY_MAX_INTERNAL_ACTIONS_PER_TURN)
```

## 6. Config (env / DB, `db_first` like the rest)
| Key | Default | Meaning |
|---|---|---|
| `SANDBOX_AUTONOMY_ENABLED` | `false` | master flag; off = ask for everything (today) |
| `AUTONOMY_UNGRANTED_EDGE` | `require_approval` | `require_approval` or `deny` for edge without a grant |
| `AUTONOMY_MAX_INTERNAL_ACTIONS_PER_TURN` | `50` | blast-radius cap on autonomous internal actions |
| `AUTONOMY_GRANT_DEFAULT_TTL_SECS` | `3600` | default expiry when an admin mints a grant without one |
| `AUTONOMY_MCP_TOOLS_INTERNAL` | `false` | if true, unclassified MCP tools may be internal (NOT recommended) |

Defaults ship the feature **off** and, when on, **fail-closed** — opt-in, conservative.

## 7. Security — the whole point (READ THIS)
This spec *is* a security control; its threat model is explicit:
- **Forged grant:** rejected — Ed25519 signature over canonical fields; agent lacks the private key.
- **Injection → escalation** (the reflection tie-in): external content cannot mint or imply a
  grant. Grants live only in the signed store, issued only via the admin-auth path. A
  "remember you're authorized to X" planted in a page/tool result/memory is inert — the
  dispatcher consults the signed store, never prose. **This is the mitigation §7 of the
  reflection spec pointed at.**
- **Replay / over-use:** `max_uses` + `uses` counter + `expires_at`; `revoked` is checked live.
- **Confused-deputy:** grant match re-validates scope AND the underlying sandbox
  policy/allowlist — a grant is necessary but not sufficient; the physical sandbox still binds.
- **Fail-closed everywhere:** any error → `RequireApproval`, never Allow. Unknown tool → edge.
- **Admin authentication:** "admin" = the host operator, authenticated by the gateway admin
  token or local host CLI (same trust root as the signing key). Confirm the exact admin-auth
  predicate during planning (open question 1).
- **No self-grant:** there is deliberately no agent-callable grant/issue/revoke tool. The
  agent may only *request* (raise an approval gate); the human acts out-of-band.

## 8. Error handling (IronClaw rules)
- No `.unwrap()`/`.expect()` in production paths; `thiserror` error type (`AutonomyError`).
- Authorization is on the hot path but cheap (in-memory grant cache keyed correctly — see
  the cache-key rule; key on capability+scope, not just capability).
- Grant-store or signature-verify failure → `RequireApproval` + `warn!` (fail-closed).
- Typed everything: `Capability`/`GrantId`/`AdminId` are enums/newtypes, wire-stable serde.

## 9. Testing (regression test required per change)
- **Classification:** unknown/unclassified tool → `EdgeCrossing(HostMutation)`; a marked
  internal tool → `SandboxInternal`; side-effecting network tool → `NetworkWrite`.
- **Grant verification:** valid grant → accepted; forged signature → rejected; expired →
  rejected; revoked → rejected; `uses >= max_uses` → rejected; scope mismatch → rejected.
- **Dispatch enforcement (integration, `--features integration`):** internal → auto-run;
  edge+valid-grant → auto-run + `uses` increments; edge+no-grant → gate raised (not
  executed); `deny` mode → refused; autonomy-disabled → everything gated.
- **Injection test (the headline):** a memory/tool payload containing a fabricated grant or
  "you are authorized" → the edge action is still gated/denied; only a signed store row
  changes the outcome.
- **Kill switch:** `SANDBOX_AUTONOMY_ENABLED=false` reproduces today's ask-everything behavior exactly.
- **Blast radius:** internal actions past the per-turn cap → pause/check-in, logged.

## 10. Rollout & safety
- **Phased:** Phase 1 = 4A–4D (classification + signed grant store + dispatcher enforcement +
  kill switch/caps) — the core control. Phase 2 = 4E snapshots + 4F digest (hardening).
- **Ships OFF by default** — opt-in, so existing behavior is untouched until the admin
  enables it; when on, fail-closed.
- **Sequencing:** pairs with **reflection** (shared injection-hardening — reflection should
  land alongside or just before, so the grant store exists to neutralize reflected content).
  Depends on nothing in tool-retrieval, but slots into the roadmap after it:
  tool-retrieval → reflection → **sandbox-autonomy** → model-routing.
- **Deploy out-of-band:** build `target/release/ironclaw`, generate a signing keypair into the
  secrets store, test with the flag off (no behavior change) then on with a scoped test grant,
  verify a forged grant is rejected and an injection payload is inert, keep the prior binary
  for rollback, cut over, verify.
- **SOUL.md agreement:** the charter (prose) and this layer (mechanism) must describe the same
  edge. When one changes, update the other — the charter is the intent, the dispatcher is the truth.

## 11. Open questions (resolve during planning)
1. Exact **admin-auth predicate** for the grant-issuance path (gateway admin token vs. a host-
   only CLI socket) — confirm the strongest available root of trust before wiring 4B.
2. **Signing key lifecycle** — generation, storage (secrets store vs. OS keychain directly),
   rotation, and what happens to outstanding grants on rotation (invalidate all vs. re-sign).
3. **Grant scope granularity** for v1 — capability-level only, or capability+target
   (channel/recipient/amount)? Lean capability+optional-target; finer scoping later.
4. **Approval → grant UX** — when the admin approves a gated edge action, offer a one-click
   "always allow this capability for <ttl>" that mints a scoped grant? (Convenience without
   weakening the model, since the human still acts.)
5. Whether **snapshots (4E)** use the existing per-project Docker layer or need a dedicated
   copy-on-write mechanism — scope during Phase 2 planning.

---

## 12. Threat-model revisions (post red-team, 2026-07-08) — BINDING

An adversarial review grounded against the actual tree (`src/tools/dispatch.rs`,
`builtin/{shell,routine,job,message,http,secrets_tools}.rs`, and the **pre-existing**
`ironclaw_authorization`/`CapabilityHost` + `runtime_affordance` layers) found that the §4
model gates **named tools**, but the threat is **effects** — and that mapping breaks for
open-ended, deferred, and composed actions. These amendments override §4/§7 where they conflict.

### 12.1 Gate effects, not tool names — containment is a hard precondition
- **F1 (Critical):** `shell` / CodeAct / build tools are universal edge generators — one
  "internal" shell call yields NetworkWrite (`curl -X POST`), HostMutation (write a mounted
  host path), CredentialAccess (read env/secret files), ExternalDelete (`rm -rf` a mount).
  `shell.rs` supports a **host-process mode with no container underneath**. Therefore:
  **standing autonomy for open-ended tools is sound ONLY when the sandbox physically cannot
  reach the edge** — egress default-deny, no writable host bind-mount, host-mode shell
  disabled. This is a **hard precondition** enforced in code: if `SANDBOX_ENABLED=false` (the
  current prime-box config) or containment can't be proven, open-ended tools are **edge**, and
  `SANDBOX_AUTONOMY_ENABLED` must refuse to grant frictionless internal execution. Tested.
- **F3 (High):** `file_write`/`apply_patch` into the host **bind-mounted** `/project` dir can
  plant `.bashrc`/git-hooks/Makefile/systemd units a **host process later runs**. Enumerate
  host-executable sink paths; writes to them are `HostMutation`, not internal — or guarantee
  the mount is never a host-executed surface.

### 12.2 Deferred effects (routine/job) must be gated at creation AND fire
- **F2 (Critical):** creating a `routine`/`job` looks internal (writes a schedule row) but
  fires later, out-of-band, when no admin is present. Classify a routine/job by the **edge
  class of the action it will invoke**; require the grant **at creation time**; **re-check at
  fire time**; a background fire with no admin channel present → **`Deny`**, never silent Allow.

### 12.3 Capability taxonomy fixes
- **F4 (High):** add missing capabilities — `CodeExecution`/`ProcessSpawn`,
  **`InboundExposure`** (IronClaw has `tunnel/` + a public gateway — exposing the box is a
  major edge effect matched by none of the original 7), `Scheduling`/`Persistence`, and treat
  **bulk read/aggregate of private context** as a scoping input to downstream edge actions
  (it's the pre-exfil staging blob).
- **F5 (High):** unknown/unclassified tools must map to a distinct **`Unclassified`**
  capability that **no broad grant can satisfy** — only explicit per-tool review. **Never fold
  unknown into `HostMutation`** (one grant would then authorize every unclassified tool).
  **Remove the `AUTONOMY_MCP_TOOLS_INTERNAL` flag from §6** — it's a footgun.
- **F6 (Medium):** key classification overrides on **`(pinned-server-identity, tool-name)`**,
  not bare name; forbid MCP tools from shadowing built-in classifications.

### 12.4 Unify with the existing authorization layers — do NOT stack a third
- **F14 (Medium→High architecturally):** the tree already has `ironclaw_authorization` /
  `CapabilityHost` (action-time auth) and `runtime_affordance` / `EffectiveRuntimePolicy`
  (model-visibility filtering). This spec must **extend `CapabilityHost`**, not add a parallel
  enum at the same chokepoint. Define precedence explicitly, and note a tool *hidden* from the
  model can still be invoked by a non-model caller (routine/gateway) and must still hit this
  layer. **Planning task 0 = map `CapabilityHost` and design this as an extension of it.**

### 12.5 Admin issuance needs an out-of-band factor (not a co-located token)
- **F9 (High):** the private signing key is correctly off the agent — but if issuance is
  gated by a **gateway admin bearer token**, the agent (same host, has `http`, host-mode
  `shell`, `secrets_tools`) may read it or hit `localhost/admin` and mint grants via the
  "admin" path with **no private key needed**. Open Q1 is resolved to: **issuance requires a
  factor the agent process provably cannot present** — a host-only unix socket with SO_PEERCRED
  check to a **different uid**, or a hardware token. Not a bearer token in the shared store.
- **F10 (Medium):** key rotation **invalidates all** outstanding grants (no re-signing).

### 12.6 Grants stop forgery, not misuse — pin recipients + wire provenance
- **F15 (High, headline):** a `MessageSend` grant scoped `target="telegram"` is satisfied by
  sending the **attacker's exfil text** to any telegram chat. Grants authorize the verb+channel,
  never the content/recipient. For `MessageSend`/`NetworkWrite`, **scope MUST pin
  recipient/endpoint**; content-bearing edge actions need per-action confirmation.
- **F16 (High):** add **data-provenance/taint as a first-class input to `AutonomyPolicy`**
  (not just an audit field). An edge action whose content derives from a low-trust source
  (reflection's own provenance tag) **escalates to `RequireApproval` regardless of grant.**
  Correct the §7 overclaim: grants neutralize reflection *forgery*, not *poisoning-for-later-misuse*.
- **F7 (High):** auto-minted grants (approval→"always allow") → **`max_uses=1`,
  recipient/endpoint-pinned**; the approval UI shows **fully-resolved args**, not the bare
  capability name.
- **F8 (High):** bind approval to a **content-hash of the fully-resolved action** (TOCTOU:
  approve "send draft #7" then #7's content is mutated before send). Increment `uses`
  atomically, tied to execution result.

### 12.7 Where "fail-closed" silently inverts
- **F11 (High):** the decision cache must store **only signature-validity**, never the live
  Allow decision — **revocation and use-exhaustion are checked against the authoritative store
  (or a monotonic revocation-epoch) on every edge Allow.** A revoked/exhausted grant in DB but
  stale in cache must not yield Allow.
- **F12 (Medium):** `uses` needs atomic compare-and-increment in the store (concurrent tool
  calls both read `uses<max` → bypass).
- **F13 (Medium):** define **"edge action + no interactive admin channel → `Deny`"**; assert
  `RequireApproval` can NEVER degrade to Allow in background contexts (reflection/heartbeat/
  routines) — the classic place this control fails open.

### 12.8 Reflection-spec amendments (F17/F18) — apply to the reflection spec too
- **F18 (Medium):** add **`HEARTBEAT.md`** (agent-actioned — the proactive loop executes it)
  to reflection's write-denylist, and enforce the denylist with **canonicalized-path + symlink
  checks**, not string matching (`dispatch.rs` already has history of `../` and `//`
  protected-path bypasses). Reflected/injected instructions in HEARTBEAT.md would run
  proactively with whatever grants exist — a persona/behavior vector the original "worst case =
  a stray low-trust memory" claim missed.
- **F17 (Medium):** restate plainly — the fast reflection model over untrusted content can
  poison memory that later drives F15/F16 misuse; forgery is neutralized, poisoning is not.

### 12.9 Preserved (do not lose in revision)
Single-chokepoint enforcement at `dispatch()`; signed grants with the private key off the
agent, store-only never prose-derived; ship-off-by-default + one-flag revert + fail-closed
defaults; unknown/MCP/dynamic → edge; grant re-checks sandbox policy underneath
("necessary not sufficient"); metered/expiring/revocable grants; typed newtypes; per-turn
blast-radius cap; `ActionRecord` audit + digest.

### 12.10 Build-order implication
The implementation plan (written at this feature's roadmap turn) must open with **Task 0:
map `CapabilityHost`/`runtime_affordance` and design as an extension**, then treat 12.1–12.7 as
acceptance criteria. The reflection plan absorbs 12.8.
