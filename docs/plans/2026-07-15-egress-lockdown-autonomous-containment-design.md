# Egress Lockdown + Autonomous Containment — Design

**Date:** 2026-07-15
**Branch:** `feat/inbound-slack-voice`
**Status:** Design — approved shape, pending spec review
**Addresses:** security-audit items **H3** (sandbox egress allow-list unenforced) and **H1** (sandbox-off host code-exec), autonomous half only. Interactive H1 explicitly deferred.

## 1. Problem

The IronClaw box runs three separate container/sandbox subsystems, and network egress is unrestricted on every path that is actually live:

| Subsystem | Code | Egress control | Live? |
|---|---|---|---|
| `SandboxManager` + `ContainerRunner` | `src/sandbox/manager.rs`, `src/sandbox/container.rs`, `src/sandbox/proxy/` | **Yes** — allow-list proxy + `HTTP(S)_PROXY` injection | **No** — never constructed in production |
| Engine-v2 per-project sandbox | `src/bridge/sandbox/lifecycle.rs` | No — default bridge, full egress | **No** — `engine_v2=false` live |
| Orchestrator worker container | `src/orchestrator/job_manager.rs` | No — `ironclaw-jobs` net, full egress | **Yes** (autonomous jobs) |

Consequences:
- **H3:** The `ironclaw-jobs` network is `internal:false`; a worker container (and the host `shell` tool) has unrestricted outbound. The only host-side control is the IMDS substring block + `detect_command_injection` heuristics (`src/tools/builtin/shell.rs`). The complete, tested allow-list proxy in `src/sandbox/proxy/` (1,439 LOC) is orphaned — its sole consumer `SandboxManager` is never instantiated.
- **H1 (autonomous half):** Today the C1 fix (`5df6f4f8` + `389459ff`) *blocks* `shell`/`write_file`/`read_file`/`list_dir`/`apply_patch` on the host for uncontained autonomous threads. Safe, but autonomous jobs cannot do real work. The built-but-dormant containment routing (`agent.autonomous_sandbox`, worker container) would let them run *contained* instead of *blocked* — but it has never been activated, and activating it before egress is locked would trade a blocked path for a contained-but-exfil-capable one.

## 2. Goal

Autonomous jobs run **robustly** (real shell/file/build work) inside a **hardened, egress-locked container** — "still does autonomous work, but within a secure environment." Interactive turns stay on-host for now (user is present; lower risk); interactive containment is a later phase.

## 3. Threat model

Indirect prompt injection: content the agent ingests (web page, email, file, tool output) coerces a tool call in an autonomous/background context. Attacker-influenced execution must not be able to:
- reach the host filesystem, the master key, or `~/.ironclaw/.env`;
- reach arbitrary internet destinations (exfiltration);
- silently widen its own network boundary.

Out of scope: a malicious *operator*; kernel/hypervisor escape; supply-chain compromise of an allow-listed host.

## 4. Core decision — one substrate

Consolidate on the **orchestrator worker container** (the C1-hardened `ironclaw-worker:latest` image + `ironclaw-jobs` network + orchestrator bridge) as the single sandbox. Salvage the one asset it lacks — the egress allow-list proxy — by porting it onto this path. Do **not** revive `SandboxManager` as a second runtime and do **not** depend on the engine-v2 migration. After the proxy is ported and tested, retire the standalone `SandboxManager` runtime (delete `manager.rs`/`container.rs`; keep `proxy/` moved under the orchestrator).

Rationale: the worker path is already live, hardened (`cap_drop:ALL`, `no-new-privileges`, non-root `1000:1000`, `/workspace`-only bind, tmpfs `/tmp`), and proven by C1. One containment model = least attack surface and least maintenance. The proxy is the only reusable part of the orphaned system.

## 5. Architecture

### 5.1 Network isolation (hard floor)
- Set the `ironclaw-jobs` network to `internal: true` at creation (`src/orchestrator/job_manager.rs` `ensure_network`, currently `CreateNetworkOptions { name, ..Default::default() }`). An internal network has no NAT to the outside → **no direct outbound** from workers. This is the hard floor: even if the proxy is misconfigured, workers cannot reach the internet directly.
- **Validation gate (first task in Phase 1):** confirm a worker on an `internal:true` network can still reach a host-side listener via `host.docker.internal` (host-gateway). A prior probe proved reachability *without* `internal:true`; `internal:true` removes external NAT but retains the bridge's host-facing interface, so host-gateway *should* still route. If it does not, fall back to the **sidecar pattern**: run the proxy as a container attached to both `ironclaw-jobs` (internal) and a second non-internal `ironclaw-egress` network, bridging internal→external. The design supports either; the host-proxy form is preferred for simplicity.

### 5.2 Egress proxy (allow-list, block mode)
- Move `src/sandbox/proxy/` → `src/orchestrator/proxy/` (mechanical move; keep the `NetworkPolicyDecider` trait, `HttpProxy`, `NetworkProxyBuilder`, `allowlist.rs`, `policy.rs` intact). No behavior change in the move commit.
- **One shared proxy** managed by the orchestrator (not per-job): started in `setup_orchestrator` (`src/main.rs:461`), bound to a host loopback/host-gateway port. Single-tenant box → a global allow-list is sufficient; per-job proxies add lifecycle complexity with no security gain here.
- Inject `HTTP_PROXY`/`HTTPS_PROXY`/`http_proxy`/`https_proxy = http://host.docker.internal:<port>` into every worker container's env (`job_manager.rs` container `Config.env`). Template already exists in the orphaned `src/sandbox/container.rs:410-427`.
- Proxy behavior: allow-listed host → forward (HTTP) / `CONNECT`-tunnel (HTTPS); non-allow-listed → **403**, recorded to the deny-log. This is the plan's "Task 6" but in **block** mode, not log-only.

### 5.3 Allow-list source & seed
- Persisted allow-list in settings (`SandboxSettings`, `src/settings.rs`) as `egress_allowlist: Vec<String>` (domains / suffix matches), merged with the existing `SANDBOX_EXTRA_DOMAINS` env.
- **Seed (broad, curated, block mode from day one):** `crates.io`, `static.crates.io`, `index.crates.io`, `github.com`, `codeload.github.com`, `objects.githubusercontent.com`, `raw.githubusercontent.com`, `pypi.org`, `files.pythonhosted.org`, `registry.npmjs.org`, `nodejs.org`, `deb.debian.org`, `security.debian.org`, `sh.rustup.rs`, `static.rust-lang.org`. (Refined during Phase 1 testing against real `cargo`/`npm`/`pip` runs.)
- Decider matches on registrable-domain suffix (so `foo.github.com` ⊆ `github.com` only if explicitly intended — default is exact-host + explicit-suffix entries; no implicit wildcards).

### 5.4 Deny-log
- The proxy maintains a bounded in-memory ring buffer of deny events `{ host, port, count, first_seen, last_seen, job_id? }` (cap ~256 distinct hosts, aggregated by host). Exposed to the agent (§5.5) and via a `/status` field. Persistence to DB is a follow-up (in-memory is enough for the read-and-approve loop; survives within a process lifetime).

### 5.5 Two new tools

**`egress_log` (read-only, no gate).** Returns the current deny-log (blocked hosts, counts, recency). `ApprovalRequirement::Never`, `requires_sanitization` on output. Lets the agent see exactly what its egress hit a wall on.

**`egress_allow_domain` (write, human-approved).** Adds a domain to the persisted allow-list. `ApprovalRequirement::Always` — so:
- **Interactive:** prompts the operator (one approval) before committing.
- **Autonomous / uncontained:** **blocked** by the existing `is_blocked` floor (the C1 mechanism) — an injected autonomous job can *not* widen the boundary. It fails loudly, naming the denied domain, for the operator to approve and re-run.
- Change is audited (`ActionRecord`), persisted to settings, and hot-applied to the running decider.

This is the security-preserving answer to "can the agent manage its own allow-list?": **read freely, widen only by human decision.** The allow-list stays a real anti-exfil control.

### 5.6 Host-side egress (the larger surface)

The container path is the *smaller* slice. The agent brain and most tools run on the **host** as uid `ironclaw`, egressing freely via the LAN — bypassing the container network entirely:
- **All MCP servers** (`playwright`, `msb`, `ocr`, `vibe-trading`, `worldmonitor`, `trek`) run as host children of the ironclaw process. `browser_navigate` can reach any URL → exfil via URL params, or ingest attacker content.
- **Builtin `http` / `web_fetch` tools** make in-process host calls.
- **Interactive `shell`** runs on the host (Phase 3 / Tier B).

Two tiers close this:

**Tier A — route host tool egress through the same allow-list proxy (Phase 1, voluntary).**
- Inject `HTTP_PROXY`/`HTTPS_PROXY = http://<jobs-gateway>:<port>` + `NO_PROXY=localhost,127.0.0.1,::1` into every MCP stdio server spawn (`src/tools/mcp/factory.rs:65`, merged into the `env` map before `spawn_stdio`).
- Configure the builtin `http`/`web_fetch` reqwest client (`src/tools/builtin/http.rs:231`) with `.proxy(reqwest::Proxy::all(endpoint))` + a `NO_PROXY` for loopback.
- Chromium/playwright honor `HTTP_PROXY`, so a non-allow-listed `browser_navigate` gets a `403`. **Fail-closed:** if the proxy is down, the pointed-at endpoint refuses → no egress.
- **Rollout note:** forcing MCP servers through the allow-list may break ones that hit un-seeded domains (`worldmonitor`, `trek`, `vibe-trading`). Expected — they fail loudly, the domain lands in `egress_log`, the operator approves via `egress_allow_domain`. Seed those domains up front where known.
- **Limit:** voluntary. A raw host `shell curl` that unsets `HTTP_PROXY` still egresses. Tier B closes that.

**Tier B — tamper-proof kernel floor (Phase 1.5).** See Phase 1.5 below.

**Deterministic endpoint:** use a fixed `SANDBOX_EGRESS_PROXY_PORT` (not port 0) so the endpoint `http://<jobs-gateway>:<port>` is knowable before the proxy starts and can be injected into MCP spawns + http clients regardless of startup ordering. The gateway IP is reachable from both host processes and `ironclaw-jobs` containers, and is not LAN-routable (not exposed).

## 6. Phasing

### Phase 1 — Egress lockdown (H3)
Build + test entirely against **manual worker runs** (no autonomous flip yet → no exfil window).
1. Validate `internal:true` + host-gateway reachability (§5.1); pick host-proxy vs sidecar.
2. Move `proxy/` under orchestrator (no-behavior-change commit).
3. `ensure_network` → `internal:true`.
4. Start shared proxy in `setup_orchestrator`; inject `HTTP(S)_PROXY` into worker env.
5. `egress_allowlist` setting + seed + `SANDBOX_EXTRA_DOMAINS` merge; wire decider.
6. `egress_log` + `egress_allow_domain` tools (gating per §5.5).
7. Deny-log ring buffer + `/status` field.

**Exit criteria:** a manually-launched worker on the internal network — (a) `curl https://crates.io` → 200 through the proxy; (b) `curl https://attacker.example` → 403 + deny-log entry; (c) direct `curl` bypassing the proxy env → connection refused/timeout (internal net enforced); (d) `egress_allow_domain` blocked in an autonomous context, approved in interactive.

### Phase 2 — Activate autonomous containment (H1 autonomous half)
1. Flip `agent.autonomous_sandbox=true` (config/DB), orchestrator present ⇒ `Containerize`.
2. End-to-end smoke: dispatch an autonomous job → runs in `ironclaw-worker` → completes → returns; observe `docker logs`.
3. Containment probe: an autonomous `rm -rf`/read attempt cannot reach host FS, master key, `.env`, or docker socket (re-run the C1 probe under the live flag).
4. Egress probe: the contained job cannot exfil (Phase 1 lock holds inside the real autonomous path).

**Exit criteria:** autonomous job does real contained work; host FS + secrets invisible; egress denied except allow-list; `H9` hung-worker reaper confirmed active.

### Phase 1.5 — Tamper-proof host egress floor (Tier B)
Make host egress unbypassable, not merely cooperative:
1. Run the allow-list proxy under a dedicated uid `ironclaw-egress` (separate service/process) that *is* permitted outbound.
2. `nftables` owner-match on the `output` chain: for uid `ironclaw`, `drop` all outbound except → loopback (Ollama `127.0.0.1:11434`, pg `127.0.0.1:5432`), DNS (`53`), and the proxy listen address:port; allow uid `ironclaw-egress` out.
3. Result: playwright, MCP, `http`/`web_fetch`, and raw `shell curl` alike physically cannot egress except through the allow-list — regardless of `HTTP_PROXY` cooperation. Also covers interactive `shell` without waiting for Phase 3.
4. Careful, reversible bring-up (this is a host firewall): snapshot ruleset, apply, smoke-test (agent LLM call, an allowed fetch, pg, a denied fetch), rollback on any break. Guard against locking out the box's own management paths.

**Exit criteria:** with `HTTP_PROXY` unset, a host `curl https://attacker.example` from uid `ironclaw` is dropped at the kernel; `curl` to an allow-listed host via the proxy succeeds; Ollama/pg/DNS unaffected.

### Phase 3 — Interactive containment (H1 interactive half) — **DEFERRED**
Not in this spec. Would route the six side-effecting tools through the worker for interactive turns and fix the `app.rs` registration gate so `sandbox.enabled=true` contains rather than removes tools. (Tier B already covers the interactive `shell` *egress* even before Phase 3 lands the *filesystem/exec* containment.)

## 7. Error handling & fail-closed
- **Proxy down / not started:** with `internal:true`, workers have no direct outbound, so a missing proxy = egress simply fails (fail-closed by construction). The orchestrator logs loudly and refuses to mark itself egress-ready.
- **Allow-list write race:** setting update + decider hot-apply is a persist-then-reload; snapshot-and-rollback on reload failure (per `.claude/rules/error-handling.md`).
- **Channel-edge:** proxy 403s and deny reasons never leak internal paths/DSNs to user output; redacted per the error-boundary rule.

## 8. Testing (TDD, per phase)
- **Proxy unit:** allow/deny decisions, suffix matching, `CONNECT` tunnel, 403 body redaction (extend existing `proxy/` tests).
- **Tool caller-level (per `.claude/rules/testing.md`):** drive `egress_allow_domain` through the dispatcher — assert `Always` gate fires, autonomous context blocks, interactive approves, settings persist, decider updates. Drive `egress_log` for read-only shape.
- **Integration (`--features integration`):** worker-on-internal-net egress matrix (allow 200 / deny 403 / direct-bypass refused). Requires Docker.
- **Phase 2 integration:** job → worker → completion; containment + egress probes.

## 9. Config / wire additions
- `SandboxSettings.egress_allowlist: Vec<String>` (default = seed). `SandboxSettings` already has `enabled`, `policy`, `image`, extra-domains plumbing.
- Env: reuse `SANDBOX_EXTRA_DOMAINS`; add `SANDBOX_EGRESS_PROXY_PORT` (default fixed loopback/host-gateway port).
- `agent.autonomous_sandbox` (exists) flipped in Phase 2.
- No new wire-unstable enums; allow-list is `Vec<String>` (boundary format).

## 10. Retirement / cleanup
After Phase 1 exit criteria pass: delete `src/sandbox/manager.rs` + `src/sandbox/container.rs` (the orphaned runtime), keep the proxy under `src/orchestrator/proxy/`, and remove the now-dead `ShellTool::with_sandbox` seam if nothing else uses it. Grep for references; update `CLAUDE.md` (the "Engine v2 Per-Project Sandbox" and sandbox sections) and `src/tools/README.md`.

## 11. Out of scope
- Interactive tool *filesystem/exec* containment (Phase 3). Interactive `shell` *egress* is covered by Tier B (Phase 1.5).
- Per-job credential injection through the proxy (proxy supports it; not wired here).
- Deny-log DB persistence (in-memory for v1).
- H5 (master-key placement), H8 (off-host backup) — separate items.

## 12. Risks
- **`internal:true` host-gateway reachability** — the one real unknown; Phase 1 task 1 validates, sidecar fallback documented.
- **Allow-list breakage** of real builds — mitigated by broad seed + loud deny-log + one-click approved additions.
- **OOM on release builds** — one serialized build per phase on the box; no parallel compiles.
- **Behavioral drift in the proxy move** — move commit asserts "no behavior change"; tests move with it.
