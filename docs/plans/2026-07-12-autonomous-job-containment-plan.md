# Autonomous Job Containment — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Route autonomous jobs (`/job`, routines→`full_job`) through the existing container-worker path so a prompt-injected job's blast radius is a disposable `/workspace` container — no host secrets, no host FS, no docker socket — while the interactive path keeps host execution + the `Always`-tier approval gate.

**Architecture:** Reuse `ContainerJobManager` (`src/orchestrator/job_manager.rs`) + `ContainerDelegate` (`src/worker/container.rs`), which already run tools in-container with orchestrator-injected creds and a hardened `HostConfig` (`cap_drop:ALL`, `no-new-privileges`, tmpfs, bind only `/workspace`). Add a dedicated `agent.autonomous_sandbox` flag to gate autonomous→container routing independently of the interactive `sandbox.enabled` guard; make the routing fail-closed (park+notify, never host fallback); harden the network (dedicated docker network + orchestrator bind fix); and wire the existing egress proxy in log mode.

**Tech Stack:** Rust, tokio, bollard (Docker), axum (orchestrator API), Postgres/libSQL settings store.

## STATUS (2026-07-13)

| Task | State |
|---|---|
| C2 shell-classifier fix (prereq, separate) | ✅ **DONE + DEPLOYED-LIVE** (commit d07f3264, live 783d8af3) |
| Task 1 — `agent.autonomous_sandbox` flag | ✅ **DONE** (802c1bb0), dormant (default off) |
| Task 2 — orchestrator bind off 0.0.0.0 | ✅ **DONE** (58e65936), dormant until orchestrator runs |
| Task 3 — dedicated worker network | ✅ **DONE** (58e65936), dormant until orchestrator runs |
| Task 4 — autonomous → container routing | ✅ **CODE-COMPLETE** (ad387562) — compile-green, clippy-clean, decision matrix unit-tested, gated off |
| Task 5 — fail-closed park+notify | ✅ **DONE** (ad387562) — `park_autonomous_job`, never host fallback |
| Task 6 — egress proxy wiring | ◻ optional follow-up (box has no host secrets, so lower priority) |
| Task 7 — integration assertions | ◑ **containment property FUNCTIONALLY PROVEN** (see below); full agent-loop E2E still needs the orchestrator running |

**Design blocker RESOLVED (07-13):** the scheduler `jobs` map is built around a host `ScheduledJob { handle, tx }`; a container job has no local handle. Solution: wrap the container job in a **local supervisor task** that presents the same `ScheduledJob` shape — so concurrency counting, per-job cleanup (`handle.is_finished()`), listing, and stop all work unchanged. Implemented in `spawn_container_supervisor` (create_job → poll `get_handle` until terminal → finalize `JobState`; Stop → stop_job+cleanup). Flag defaults off → host path byte-identical.

**Containment FUNCTIONALLY PROVEN (07-13):** ran `ironclaw-worker:latest` with the exact hardened HostConfig (`--cap-drop ALL --security-opt no-new-privileges --user 1000 --network ironclaw-jobs -v ws:/workspace`). A destructive `rm -rf /workspace` inside: wiped only the disposable workspace; host `.env`/master key **invisible** (No such file), host `/home/prime` **invisible**, **no docker socket**, no sudo, non-root; host sentinel outside the workspace **survived**, host `.env` **untouched**. Blast radius = the box, as designed.

**Still remaining for full activation:** end-to-end test of the *routing* (dispatch an autonomous job → supervisor → worker runs the agent loop → completes) needs the orchestrator running (`sandbox.enabled`) so the worker can call back for LLM/creds. That's an operational standup, not more core code.

**CORRECTION (2026-07-13): functional testing IS achievable on this box** — an earlier claim that it "can't be verified here" was too strong. Docker works; `ironclaw-worker:latest` is now **BUILT + verified** via a host-binary bake (`scratchpad/worker-build/Dockerfile`, base `ubuntu:24.04` to match the host's glibc 2.39 — the stock `Dockerfile.worker` compiles inside `bookworm` only to get bookworm's glibc; the bake skips the OOM-risk cold `cargo build`). The baked binary runs in-container (`ironclaw 0.29.1`). So the remaining work to *finish + test* Task 4 is: (1) resolve the scheduler↔container tracking design, (2) write the routing (TDD against the now-available worker image), (3) run the orchestrator + enable the flag, (4) integration-test. The only genuine hardware caveat is that a *cold* from-scratch image/integration-test compile is OOM-risky (mitigated by the bake + release-mode host builds; further eased once the box gets more RAM).

**Net effect on C1:** the newline/substitution bypass (C2) is closed live; the containment *substrate* (network hardening + flag) is built. The actual autonomous-job containment (routing jobs into the disposable worker container) remains **open** pending the integration work above.

---

## Global Constraints

- **Build/test in RELEASE mode** to reuse the dependency cache and avoid OOM: `CARGO_BUILD_JOBS=6 cargo test --release --lib -- <name>`. Never run a full debug `cargo test` on this box.
- **Zero clippy warnings**: `CARGO_BUILD_JOBS=6 cargo clippy --release --lib`.
- **No `.unwrap()`/`.expect()` in production code** (tests OK); map errors with context (`.claude/rules/error-handling.md`).
- **Fail loud, never silent**: no `unwrap_or_default()`/`.ok()?` on DB/IO without a `// silent-ok:` justification.
- **Every behavior change ships with a regression test** (commit-msg hook enforces it).
- **Config flags follow the existing pattern**: `Option<T>` field in `settings.rs::AgentSettings`, resolved via `db_first_bool`/`db_first_bool_opt` in `src/config/agent.rs`, with an env fallback.
- Interactive path (`ChatDelegate`, `src/agent/dispatcher.rs`) MUST remain unchanged.

---

### Task 1: Add `agent.autonomous_sandbox` config flag

**Files:**
- Modify: `src/settings.rs` (AgentSettings struct ~597, Default impl ~697)
- Modify: `src/config/agent.rs` (AgentConfig struct ~48, loader, `for_testing`)
- Test: inline `#[cfg(test)] mod tests` in `src/config/agent.rs`

**Interfaces:**
- Produces: `AgentConfig::autonomous_sandbox: bool` (default `false`); DB key `agent.autonomous_sandbox`; env `AUTONOMOUS_SANDBOX`.

- [ ] **Step 1: Write the failing test** (in `src/config/agent.rs` tests)

```rust
#[test]
fn autonomous_sandbox_defaults_false_and_reads_db() {
    // default when unset
    let s = crate::settings::AgentSettings::default();
    assert_eq!(s.autonomous_sandbox, None);
    // resolves true from a DB-style Some(true)
    let resolved = crate::config::helpers::db_first_bool_opt(Some(true), false, "AUTONOMOUS_SANDBOX");
    assert!(resolved);
}
```

- [ ] **Step 2: Run it, verify it fails**

Run: `CARGO_BUILD_JOBS=6 cargo test --release --lib -- autonomous_sandbox_defaults_false_and_reads_db`
Expected: FAIL — `no field autonomous_sandbox on AgentSettings`.

- [ ] **Step 3: Add the settings field**

In `src/settings.rs`, in `pub struct AgentSettings` (near `auto_approve_tools: Option<bool>` at :639):
```rust
    /// Run autonomous jobs (background /job + routines→full_job) inside the
    /// container worker instead of on the host. Independent of the interactive
    /// `sandbox.enabled` guard.
    pub autonomous_sandbox: Option<bool>,
```
In the `Default` impl (near `auto_approve_tools: None` at :702):
```rust
            autonomous_sandbox: None,
```

- [ ] **Step 4: Add the config field + loader + test default**

In `src/config/agent.rs`, in `pub struct AgentConfig` (near `engine_v2: bool`):
```rust
    /// Route autonomous jobs through the container worker (fail-closed).
    pub autonomous_sandbox: bool,
```
In the config loader (where other agent settings resolve, near `auto_approve_tools:`):
```rust
            autonomous_sandbox: db_first_bool_opt(
                settings.agent.autonomous_sandbox,
                parse_bool_env("AUTONOMOUS_SANDBOX", false)?,
                "AUTONOMOUS_SANDBOX",
            ),
```
In `for_testing()` (near `auto_approve_tools: true`):
```rust
            autonomous_sandbox: false,
```

- [ ] **Step 5: Run test, verify pass**

Run: `CARGO_BUILD_JOBS=6 cargo test --release --lib -- autonomous_sandbox_defaults_false_and_reads_db`
Expected: PASS.

- [ ] **Step 6: Commit**

```bash
git add src/settings.rs src/config/agent.rs
git commit -m "feat(config): add agent.autonomous_sandbox flag (default off)"
```

---

### Task 2: Rebind orchestrator API off `0.0.0.0`

**Files:**
- Modify: `src/orchestrator/api.rs:160-163` (bind block in `start`)
- Test: inline tests in `src/orchestrator/api.rs`

**Interfaces:**
- Produces: `fn orchestrator_bind_addr(port: u16) -> SocketAddr` — on Linux binds the docker-bridge gateway IP (env `ORCHESTRATOR_BIND_IP`, default `172.17.0.1`), else loopback. Worker still reaches it via `host.docker.internal:host-gateway`.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn orchestrator_bind_is_not_all_interfaces_on_linux() {
    let addr = orchestrator_bind_addr(50051);
    assert_ne!(addr.ip(), std::net::IpAddr::from([0, 0, 0, 0]),
        "orchestrator must not bind 0.0.0.0 — exposes credential-injection to the LAN");
}
```

- [ ] **Step 2: Run it, verify it fails**

Run: `CARGO_BUILD_JOBS=6 cargo test --release --lib -- orchestrator_bind_is_not_all_interfaces_on_linux`
Expected: FAIL — `orchestrator_bind_addr` not found.

- [ ] **Step 3: Implement the helper and use it**

Add above `start`:
```rust
/// Resolve the orchestrator's bind address. On Linux, bind the docker-bridge
/// gateway IP (reachable by worker containers via `host.docker.internal`) —
/// NOT 0.0.0.0, which would expose the credential-injection API to the LAN.
fn orchestrator_bind_addr(port: u16) -> std::net::SocketAddr {
    if cfg!(target_os = "linux") {
        let ip = std::env::var("ORCHESTRATOR_BIND_IP")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| std::net::IpAddr::from([172, 17, 0, 1]));
        std::net::SocketAddr::new(ip, port)
    } else {
        std::net::SocketAddr::from(([127, 0, 0, 1], port))
    }
}
```
Replace the `let addr = if cfg!(target_os = "linux") { ... }` block with:
```rust
        let addr = orchestrator_bind_addr(port);
```

- [ ] **Step 4: Run test, verify pass**

Run: `CARGO_BUILD_JOBS=6 cargo test --release --lib -- orchestrator_bind_is_not_all_interfaces_on_linux`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/orchestrator/api.rs
git commit -m "fix(orchestrator): bind bridge-gateway IP not 0.0.0.0"
```

---

### Task 3: Dedicated docker network for the worker

**Files:**
- Modify: `src/orchestrator/job_manager.rs` (HostConfig `network_mode` ~530; add network-ensure before create)
- Test: inline tests in `src/orchestrator/job_manager.rs`

**Interfaces:**
- Consumes: `ContainerJobConfig` (add `network_name: String`, default `"ironclaw-jobs"`).
- Produces: worker containers attach to `network_name`, not the default `bridge`.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn worker_uses_dedicated_network_not_default_bridge() {
    let cfg = ContainerJobConfig::default();
    assert_eq!(cfg.network_name, "ironclaw-jobs");
    assert_ne!(cfg.network_name, "bridge");
}
```

- [ ] **Step 2: Run it, verify it fails**

Run: `CARGO_BUILD_JOBS=6 cargo test --release --lib -- worker_uses_dedicated_network_not_default_bridge`
Expected: FAIL — `no field network_name`.

- [ ] **Step 3: Add the field + use it**

In `ContainerJobConfig` add `pub network_name: String,`; in its `Default`, `network_name: "ironclaw-jobs".to_string(),`. In the HostConfig block replace `network_mode: Some("bridge".to_string()),` with `network_mode: Some(self.config.network_name.clone()),`. Before `create_container`, ensure the network exists (idempotent):
```rust
    // Ensure the dedicated job network exists (isolates workers from the
    // default bridge — they must not reach pg/neighbor containers).
    if docker.inspect_network::<String>(&self.config.network_name, None).await.is_err() {
        docker.create_network(bollard::network::CreateNetworkOptions {
            name: self.config.network_name.clone(),
            ..Default::default()
        }).await.map_err(|e| JobError::Backend { reason: format!("create_network: {e}") })?;
    }
```
(Keep `extra_hosts: host.docker.internal:host-gateway` so the worker still reaches the orchestrator.)

- [ ] **Step 4: Run test, verify pass** — same command; Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/orchestrator/job_manager.rs
git commit -m "feat(sandbox): isolate job workers on a dedicated docker network"
```

---

### Task 4: Route autonomous jobs to the container path when the flag is on

**Files:**
- Modify: `src/agent/scheduler.rs` (`dispatch_job_inner` ~206 / `schedule_with_context` ~341)
- Reference (read first): `src/worker/job.rs` (JobDelegate, host path), `src/orchestrator/job_manager.rs` (`ContainerJobManager::execute_*`), `src/main.rs:874` (existing gating)
- Test: inline tests in `src/agent/scheduler.rs`

**Interfaces:**
- Consumes: `AgentConfig::autonomous_sandbox` (Task 1), `ContainerJobManager` (already on the scheduler/deps when present).
- Produces: `fn should_containerize_autonomous(cfg: &AgentConfig, mgr: Option<&Arc<ContainerJobManager>>) -> ContainerDecision` where `enum ContainerDecision { Containerize, HostAllowed, MustParkFailClosed }`.

- [ ] **Step 1: DISCOVERY (no code).** Read `scheduler.rs::dispatch_job_inner`/`schedule_with_context` and `job.rs`/`container.rs` to locate the exact point where a job is handed to the host `JobDelegate` vs the `ContainerJobManager`. Record the call site and the value currently deciding it (today: only `config.sandbox.enabled` gating in `main.rs:874`). Write the finding as a comment at the top of the diff.

- [ ] **Step 2: Write the failing test** for the pure decision helper

```rust
#[test]
fn autonomous_routing_decision() {
    use super::{should_containerize_autonomous, ContainerDecision};
    let mut cfg = crate::config::AgentConfig::for_testing();
    // flag off → host allowed (back-compat)
    cfg.autonomous_sandbox = false;
    assert!(matches!(should_containerize_autonomous(&cfg, None), ContainerDecision::HostAllowed));
    // flag on + manager present → containerize
    cfg.autonomous_sandbox = true;
    // NOTE: replace `dummy_mgr()` with a test ContainerJobManager per the
    // pattern in job_manager.rs tests (ContainerJobManager::new(cfg, TokenStore::new()))
    let mgr = dummy_mgr();
    assert!(matches!(should_containerize_autonomous(&cfg, Some(&mgr)), ContainerDecision::Containerize));
    // flag on + NO manager → fail closed (never host)
    assert!(matches!(should_containerize_autonomous(&cfg, None), ContainerDecision::MustParkFailClosed));
}
```

- [ ] **Step 3: Run it, verify it fails**

Run: `CARGO_BUILD_JOBS=6 cargo test --release --lib -- autonomous_routing_decision`
Expected: FAIL — `should_containerize_autonomous` not found.

- [ ] **Step 4: Implement the decision helper**

```rust
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ContainerDecision { Containerize, HostAllowed, MustParkFailClosed }

/// Decide how an autonomous job executes. Fail-closed: when containment is
/// required (`autonomous_sandbox`) but no container manager is available, the
/// job must NOT run on the host — it parks (see Task 5).
pub(crate) fn should_containerize_autonomous(
    cfg: &crate::config::AgentConfig,
    mgr: Option<&std::sync::Arc<crate::orchestrator::job_manager::ContainerJobManager>>,
) -> ContainerDecision {
    if !cfg.autonomous_sandbox {
        return ContainerDecision::HostAllowed;
    }
    match mgr {
        Some(_) => ContainerDecision::Containerize,
        None => ContainerDecision::MustParkFailClosed,
    }
}
```

- [ ] **Step 5: Wire it at the dispatch site found in Step 1.** At that call site, branch on `should_containerize_autonomous(...)`: `Containerize` → route to `ContainerJobManager`; `HostAllowed` → existing `JobDelegate`; `MustParkFailClosed` → return the park outcome from Task 5. Show the exact diff at the located site.

- [ ] **Step 6: Run test, verify pass** — same command; Expected: PASS.

- [ ] **Step 7: Commit**

```bash
git add src/agent/scheduler.rs
git commit -m "feat(sandbox): route autonomous jobs to container when flag on"
```

---

### Task 5: Fail-closed — park + notify instead of host fallback

**Files:**
- Modify: `src/agent/scheduler.rs` (park path), `src/agent/job.rs`/state (a `Parked`/blocked outcome)
- Reference: `src/agent/self_repair.rs` (`JobState`), notification via the channel manager (Slack/DM)
- Test: inline tests in `src/agent/scheduler.rs`

**Interfaces:**
- Consumes: `ContainerDecision::MustParkFailClosed` (Task 4).
- Produces: `async fn park_autonomous_job(&self, job_id, reason) -> Result<(), JobError>` — sets the job to a parked state and emits an operator notification; NEVER executes tools on host.

- [ ] **Step 1: Write the failing test**

```rust
#[tokio::test]
async fn fail_closed_parks_never_runs_on_host() {
    // With autonomous_sandbox=true and no container manager, dispatching an
    // autonomous job must yield a Parked outcome and emit a notification —
    // and must NOT invoke the host JobDelegate.
    let sched = test_scheduler_with(/* autonomous_sandbox */ true, /* mgr */ None);
    let outcome = sched.dispatch_autonomous_for_test("do work").await;
    assert!(matches!(outcome, DispatchOutcome::Parked { .. }));
    assert_eq!(sched.host_job_spawn_count(), 0, "must not fall back to host");
}
```

- [ ] **Step 2: Run it, verify it fails**

Run: `CARGO_BUILD_JOBS=6 cargo test --release --lib -- fail_closed_parks_never_runs_on_host`
Expected: FAIL — park path / counter not present.

- [ ] **Step 3: Implement `park_autonomous_job` + wire the `MustParkFailClosed` arm** to call it and return `DispatchOutcome::Parked`. Notification reuses the channel manager's operator-DM path (grep `notify`/`inject_sender` in scheduler deps). No host spawn on this arm.

- [ ] **Step 4: Run test, verify pass** — same command; Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/agent/scheduler.rs
git commit -m "feat(sandbox): fail-closed park+notify for autonomous jobs (no host fallback)"
```

---

### Task 6: Wire the egress proxy in log mode

**Files:**
- Modify: `src/orchestrator/job_manager.rs` (start a `NetworkProxyBuilder` per job network; inject proxy env into the worker)
- Reference: `src/sandbox/proxy/mod.rs` (`NetworkProxyBuilder::from_config().with_policy().build_and_start(port)`)
- Test: inline tests in `src/orchestrator/job_manager.rs`

**Interfaces:**
- Consumes: `NetworkProxyBuilder`, `SandboxPolicy`.
- Produces: worker env `HTTP_PROXY`/`HTTPS_PROXY` pointing at the per-job proxy; proxy runs in log mode (no credential injection to non-allowlisted domains). Egress is logged, not blocked.

- [ ] **Step 1: Write the failing test** — assert the worker env includes a proxy pointing at the started proxy port, and the proxy policy is the log/no-inject variant (not `FullAccess` with credential injection). Use the builder's public surface.

- [ ] **Step 2: Run it, verify it fails.**

Run: `CARGO_BUILD_JOBS=6 cargo test --release --lib -- egress_proxy_wired_log_mode`
Expected: FAIL.

- [ ] **Step 3: Build+start the proxy per job and inject `HTTP(S)_PROXY` env** into the worker's env list (alongside `IRONCLAW_ORCHESTRATOR_URL`). Policy = allowlist-empty + no credential injection ⇒ log-only. (Because the box holds no host secrets, this bounds exfil visibility without blocking arbitrary fetches.)

- [ ] **Step 4: Run test, verify pass.**

- [ ] **Step 5: Commit**

```bash
git add src/orchestrator/job_manager.rs
git commit -m "feat(sandbox): route worker egress through logged proxy"
```

---

### Task 7: Integration containment assertions (OOM-gated)

**Files:**
- Create: `tests/autonomous_containment_integration.rs` (feature `integration`)

**Interfaces:**
- Consumes: the whole path (Tasks 1–6). Requires Docker + the `ironclaw-worker:latest` image.

- [ ] **Step 1: Write the integration tests** (gated `#[cfg(feature = "integration")]`, `#[ignore]` if Docker absent):
  1. A job running `rm -rf /workspace/x && echo done` mutates only `/workspace`; a host sentinel file under `$HOME` is untouched.
  2. From inside the worker, `pg` (`5432`) and Ollama (`11434`) are unreachable; `~/.ironclaw/.env` is not present in the container FS.
  3. The orchestrator API is reachable from the worker (via `host.docker.internal`) but NOT from a `0.0.0.0`/LAN address.

- [ ] **Step 2: Run (only if Docker present):**

Run: `CARGO_BUILD_JOBS=4 cargo test --release --features integration --test autonomous_containment_integration -- --nocapture`
Expected: PASS, or SKIP with a clear message if Docker/image absent. (Do NOT run a full debug build — OOM.)

- [ ] **Step 3: Commit**

```bash
git add tests/autonomous_containment_integration.rs
git commit -m "test(sandbox): integration assertions for autonomous containment"
```

---

## Rollout (post-merge, operator step)

- Build the worker image on the prime box: `docker build -f crates/Dockerfile.sandbox -t ironclaw-worker:latest .` (confirm the exact Dockerfile path during Task 4 discovery).
- Enable: set DB `agent.autonomous_sandbox=true` (interactive `sandbox.enabled` stays `false`), restart `ironclaw` via the guarded deploy pattern.
- Verify: dispatch a benign autonomous job, confirm it runs in a `ironclaw-worker` container on the `ironclaw-jobs` network; confirm interactive tools still work on host.

## Not in this plan
- **C2** shell-classifier newline/`$()` fix — separate small TDD change (do first, independently).
- **Ingested-content scanner** (#3) — separate spec/plan.
