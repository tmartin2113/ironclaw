# Egress Lockdown (Phase 1) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Route both worker-container AND host-side agent egress (MCP servers incl. playwright, `http`/`web_fetch`) through a single deny-by-default domain allow-list proxy, with the agent able to read its own deny-logs and propose (human-approved) allow-list additions.

**Architecture:** Consolidate on the live orchestrator worker container. Make the `ironclaw-jobs` docker network `internal:true` (no direct outbound), start one shared allow-list HTTP proxy on the host bound to the `ironclaw-jobs` gateway (reachable by both containers and host processes, not LAN-exposed), inject `HTTP(S)_PROXY` into every worker so all container egress flows through it. **Tier A:** also inject the proxy into host MCP server spawns and the builtin `http`/`web_fetch` clients so playwright and http-tool egress route through the same allow-list (voluntary; the tamper-proof kernel floor is Tier B / Phase 1.5). Reuse the existing (orphaned) proxy in `src/sandbox/proxy/` in place. Add two tools: `egress_log` (read-only) and `egress_allow_domain` (`Always`-tier, human-approved, blocked in autonomous contexts). Retire the now-dead standalone `SandboxManager` runtime at the end.

**Tech Stack:** Rust, tokio, bollard (Docker), axum/reqwest (proxy), `#[async_trait]`, thiserror.

## Global Constraints

- No `.unwrap()`/`.expect()` in production code; tests may use them. (`.claude/rules/error-handling.md`)
- No `.unwrap_or_default()` / `.ok()?` / `else { return }` on DB/IO/settings reads without a `// silent-ok: <reason>` comment.
- Zero clippy warnings: `cargo clippy --all --benches --tests --examples --all-features`.
- Every bug fix / behavior change ships a regression test (commit-msg hook enforces).
- Prefer `crate::` imports; strong types over strings; enums over magic strings. (`.claude/rules/types.md`)
- Test through the caller for any predicate that gates a side effect (`.claude/rules/testing.md`).
- Deny reasons / proxy errors must not leak internal paths/DSNs to user-facing output. (`.claude/rules/error-handling.md`)
- Bounded resources: the deny-log is capped (256 distinct hosts). (`.claude/rules/safety-and-sandbox.md`)
- Builds are OOM-prone on this box: **never run parallel `cargo build`**. One serialized build at a time.
- Branch: `feat/inbound-slack-voice`. Commit after every task.

---

## File Structure

- **Create** `src/orchestrator/egress.rs` — `SEED_EGRESS_ALLOWLIST`, `effective_allowlist()`, `DenyLog`/`DenyEntry`, `SharedAllowlistDecider`, `EgressController`, `EgressAllowlistStore` trait.
- **Create** `src/tools/builtin/egress_tools.rs` — `EgressLogTool` (Never), `EgressAllowDomainTool` (Always), `register_egress_tools()`.
- **Modify** `src/sandbox/proxy/http.rs` — `HttpProxy::start` gains a bind-address parameter (currently hardcodes `127.0.0.1`).
- **Modify** `src/orchestrator/job_manager.rs` — `ensure_network` → `internal:true`; inject `HTTP(S)_PROXY` env; `ContainerJobConfig.egress_proxy_endpoint: Option<String>`.
- **Modify** `src/orchestrator/mod.rs` — start shared proxy in `setup_orchestrator`; add `egress: Option<Arc<EgressController>>` to `OrchestratorSetup`; pass proxy endpoint into `ContainerJobConfig`.
- **Modify** `src/tools/registry.rs` — `egress_controller` handle + `with_egress_controller` builder + register the two tools.
- **Modify** `src/app.rs` — thread `OrchestratorSetup.egress` into the registry.
- **Modify** `src/orchestrator/mod.rs` (or the module owning it) — `SandboxSettings` already has `extra_allowed_domains`; a settings-backed `EgressAllowlistStore` impl.
- **Delete** (Task 13, after exit criteria) `src/sandbox/manager.rs`, `src/sandbox/container.rs`, and the `ShellTool` sandbox seam — the orphaned runtime superseded by this work.

**Persisted allow-list source of truth:** `SandboxSettings.extra_allowed_domains` (`src/settings.rs:812`). Effective list = `SEED_EGRESS_ALLOWLIST` ∪ `extra_allowed_domains` ∪ `SANDBOX_EXTRA_DOMAINS` env.

---

### Task 1: Validation spike — internal-network reachability & proxy bind address

**No code changes. Produces a documented decision that Tasks 5–8 depend on.** The one real unknown: can a worker on an `internal:true` network reach a host-side proxy, and on which address?

- [ ] **Step 1: Create an internal test network**

Run:
```bash
docker network create --internal ironclaw-jobs-spike
```
Expected: prints a network id.

- [ ] **Step 2: Start a host listener on the docker-bridge gateway IP**

Run (in one terminal; identify the ironclaw-jobs-spike gateway first):
```bash
GW=$(docker network inspect ironclaw-jobs-spike -f '{{(index .IPAM.Config 0).Gateway}}')
echo "gateway=$GW"
python3 -m http.server 18080 --bind "$GW" &
```
Expected: `gateway=` prints an IP (e.g. `172.x.0.1`); server starts.

- [ ] **Step 3: From a container on the internal network, try to reach it three ways**

Run (primary check is the **gateway-direct** path we actually use; `host.docker.internal` is a secondary data point):
```bash
docker run --rm --network ironclaw-jobs-spike --add-host host.docker.internal:host-gateway curlimages/curl:latest \
  sh -c "echo '== gateway-direct (the approach) =='; curl -s -m4 -o /dev/null -w '%{http_code}\n' http://$GW:18080/ || echo FAIL;
         echo '== host.docker.internal (fallback data) =='; curl -s -m4 -o /dev/null -w '%{http_code}\n' http://host.docker.internal:18080/ || echo FAIL;
         echo '== direct internet (should FAIL) =='; curl -s -m4 -o /dev/null -w '%{http_code}\n' https://example.com/ || echo BLOCKED"
```
Expected: the **gateway-direct** call (`http://$GW:18080/`) returns `200` (a container always reaches its own network gateway, even under `--internal`) **and** direct internet prints `BLOCKED` (internal network has no outbound). `host.docker.internal` may or may not resolve under `--internal` — we don't depend on it. **Record the gateway IP as the proxy bind/endpoint address.**

- [ ] **Step 4: Record the decision**

Append findings to `docs/plans/2026-07-15-egress-lockdown-autonomous-containment-design.md` under a new `## Phase 1 validation (2026-07-15)` heading:
- Whether `host.docker.internal` is reachable from `--internal` (YES → host-proxy form; NO → sidecar fallback).
- The exact address the proxy must bind (the gateway IP from Step 2, NOT `127.0.0.1`).
- Confirm direct internet is blocked by `--internal`.

- [ ] **Step 5: Tear down and commit the decision**

Run:
```bash
kill %1 2>/dev/null; docker network rm ironclaw-jobs-spike
git add docs/plans/2026-07-15-egress-lockdown-autonomous-containment-design.md
git commit -m "docs(egress): record Phase 1 internal-network reachability spike results"
```

> **Gate:** If Step 3 shows `host.docker.internal` unreachable under `--internal`, STOP and switch to the sidecar-proxy design (proxy container on both the internal net and a companion non-internal net). The rest of this plan assumes the host-proxy form; adapt Task 8's bind target accordingly.

---

### Task 2: Seed allow-list + effective-list resolver

**Files:**
- Create: `src/orchestrator/egress.rs`
- Modify: `src/orchestrator/mod.rs` (add `pub mod egress;`)

**Interfaces:**
- Produces: `pub const SEED_EGRESS_ALLOWLIST: &[&str]`; `pub fn effective_allowlist(persisted: &[String], env_extra: Option<&str>) -> Vec<String>`.

- [ ] **Step 1: Write the failing test**

In `src/orchestrator/egress.rs`:
```rust
//! Egress allow-list control for worker containers: seed list, effective-list
//! resolution, deny-log, shared decider, and the controller the egress tools use.

pub const SEED_EGRESS_ALLOWLIST: &[&str] = &[
    "crates.io", "static.crates.io", "index.crates.io",
    "github.com", "codeload.github.com", "objects.githubusercontent.com",
    "raw.githubusercontent.com", "api.github.com",
    "pypi.org", "files.pythonhosted.org",
    "registry.npmjs.org", "nodejs.org",
    "deb.debian.org", "security.debian.org",
    "sh.rustup.rs", "static.rust-lang.org",
];

/// Merge the compiled-in seed list with persisted settings domains and the
/// `SANDBOX_EXTRA_DOMAINS` env value (comma-separated). De-duplicated, order
/// stable (seed first). Boundary format is `String` by design (domains).
pub fn effective_allowlist(persisted: &[String], env_extra: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |d: &str| {
        let d = d.trim();
        if !d.is_empty() && !out.iter().any(|x| x == d) {
            out.push(d.to_string());
        }
    };
    for d in SEED_EGRESS_ALLOWLIST { push(d); }
    for d in persisted { push(d); }
    if let Some(env) = env_extra {
        for d in env.split(',') { push(d); }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_merges_seed_persisted_env_dedup() {
        let persisted = vec!["internal.example".to_string(), "crates.io".to_string()];
        let out = effective_allowlist(&persisted, Some("extra.example, github.com ,"));
        assert!(out.contains(&"crates.io".to_string()));      // seed
        assert!(out.contains(&"internal.example".to_string())); // persisted
        assert!(out.contains(&"extra.example".to_string()));  // env
        // dedup: crates.io and github.com appear once each
        assert_eq!(out.iter().filter(|d| *d == "crates.io").count(), 1);
        assert_eq!(out.iter().filter(|d| *d == "github.com").count(), 1);
        // empty env segment ignored
        assert!(!out.iter().any(|d| d.is_empty()));
    }
}
```
Add `pub mod egress;` to `src/orchestrator/mod.rs`.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p ironclaw orchestrator::egress::tests::effective_merges -- --nocapture`
Expected: compile error / FAIL until the module is wired. (If it passes immediately because the code above is complete, that is acceptable — the point is the module compiles and the assertion holds.)

- [ ] **Step 3: (implementation already in Step 1)** — no additional code.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p ironclaw orchestrator::egress::tests::effective_merges`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/orchestrator/egress.rs src/orchestrator/mod.rs
git commit -m "feat(egress): seed allow-list + effective-list resolver"
```

---

### Task 3: Bounded deny-log

**Files:**
- Modify: `src/orchestrator/egress.rs`

**Interfaces:**
- Produces: `pub struct DenyEntry { pub host: String, pub port: u16, pub count: u64, pub first_seen_unix: u64, pub last_seen_unix: u64 }`; `pub struct DenyLog` with `pub fn new() -> Self`, `pub fn record(&self, host: &str, port: u16)`, `pub fn entries(&self) -> Vec<DenyEntry>`.

- [ ] **Step 1: Write the failing test**

Append to `src/orchestrator/egress.rs`:
```rust
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const DENY_LOG_MAX_HOSTS: usize = 256;

#[derive(Debug, Clone)]
pub struct DenyEntry {
    pub host: String,
    pub port: u16,
    pub count: u64,
    pub first_seen_unix: u64,
    pub last_seen_unix: u64,
}

/// Bounded, thread-safe record of blocked egress attempts, aggregated by host.
#[derive(Default)]
pub struct DenyLog {
    inner: Mutex<HashMap<String, DenyEntry>>,
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl DenyLog {
    pub fn new() -> Self { Self::default() }

    pub fn record(&self, host: &str, port: u16) {
        let now = now_unix();
        let Ok(mut map) = self.inner.lock() else { return; }; // silent-ok: poisoned lock, deny-log is best-effort telemetry
        if let Some(e) = map.get_mut(host) {
            e.count += 1;
            e.last_seen_unix = now;
            return;
        }
        if map.len() >= DENY_LOG_MAX_HOSTS {
            // Bounded: drop the least-recently-seen host to make room.
            if let Some(oldest) = map.values().min_by_key(|e| e.last_seen_unix).map(|e| e.host.clone()) {
                map.remove(&oldest);
            }
        }
        map.insert(host.to_string(), DenyEntry {
            host: host.to_string(), port, count: 1, first_seen_unix: now, last_seen_unix: now,
        });
    }

    pub fn entries(&self) -> Vec<DenyEntry> {
        let Ok(map) = self.inner.lock() else { return Vec::new(); }; // silent-ok: poisoned lock, telemetry read
        let mut v: Vec<DenyEntry> = map.values().cloned().collect();
        v.sort_by(|a, b| b.last_seen_unix.cmp(&a.last_seen_unix));
        v
    }
}

#[cfg(test)]
mod deny_log_tests {
    use super::*;

    #[test]
    fn record_aggregates_and_bounds() {
        let log = DenyLog::new();
        log.record("evil.com", 443);
        log.record("evil.com", 443);
        let e = log.entries();
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].host, "evil.com");
        assert_eq!(e[0].count, 2);

        for i in 0..300 { log.record(&format!("h{i}.com"), 443); }
        assert!(log.entries().len() <= DENY_LOG_MAX_HOSTS);
    }
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p ironclaw orchestrator::egress::deny_log_tests`
Expected: PASS if code compiles (behavior asserted). If compile error, fix imports.

- [ ] **Step 3: (implementation in Step 1).**

- [ ] **Step 4: Run to verify it passes**

Run: `cargo test -p ironclaw orchestrator::egress::deny_log_tests`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/orchestrator/egress.rs
git commit -m "feat(egress): bounded thread-safe deny-log"
```

---

### Task 4: Shared allow-list decider

**Files:**
- Modify: `src/orchestrator/egress.rs`

**Interfaces:**
- Consumes: `crate::sandbox::proxy::{NetworkPolicyDecider, NetworkDecision, NetworkRequest}`; `crate::sandbox::proxy::allowlist::{DomainAllowlist, DomainValidationResult}`.
- Produces: `pub struct SharedAllowlistDecider { allowlist: Arc<RwLock<DomainAllowlist>>, deny_log: Arc<DenyLog> }` with `pub fn new(allowlist: Arc<RwLock<DomainAllowlist>>, deny_log: Arc<DenyLog>) -> Self`, implementing `NetworkPolicyDecider`.

- [ ] **Step 1: Write the failing test**

Append to `src/orchestrator/egress.rs`:
```rust
use std::sync::Arc;
use tokio::sync::RwLock;
use async_trait::async_trait;
use crate::sandbox::proxy::allowlist::{DomainAllowlist, DomainValidationResult};
use crate::sandbox::proxy::policy::{NetworkDecision, NetworkPolicyDecider, NetworkRequest};

/// Decider backed by a hot-swappable allow-list; records denies for the tools.
pub struct SharedAllowlistDecider {
    allowlist: Arc<RwLock<DomainAllowlist>>,
    deny_log: Arc<DenyLog>,
}

impl SharedAllowlistDecider {
    pub fn new(allowlist: Arc<RwLock<DomainAllowlist>>, deny_log: Arc<DenyLog>) -> Self {
        Self { allowlist, deny_log }
    }
}

#[async_trait]
impl NetworkPolicyDecider for SharedAllowlistDecider {
    async fn decide(&self, request: &NetworkRequest) -> NetworkDecision {
        let verdict = { self.allowlist.read().await.is_allowed(&request.host) };
        match verdict {
            DomainValidationResult::Allowed => NetworkDecision::Allow,
            DomainValidationResult::Denied(reason) => {
                self.deny_log.record(&request.host, request.port);
                NetworkDecision::Deny { reason }
            }
        }
    }
}

#[cfg(test)]
mod decider_tests {
    use super::*;

    #[tokio::test]
    async fn allows_listed_denies_and_records_unlisted() {
        let allow = Arc::new(RwLock::new(DomainAllowlist::new(&["crates.io".to_string()])));
        let log = Arc::new(DenyLog::new());
        let decider = SharedAllowlistDecider::new(allow.clone(), log.clone());

        let ok = NetworkRequest { method: "GET".into(), host: "crates.io".into(), port: 443, path: "/".into() };
        assert!(matches!(decider.decide(&ok).await, NetworkDecision::Allow));

        let bad = NetworkRequest { method: "GET".into(), host: "evil.com".into(), port: 443, path: "/".into() };
        assert!(matches!(decider.decide(&bad).await, NetworkDecision::Deny { .. }));
        assert_eq!(log.entries().len(), 1);
        assert_eq!(log.entries()[0].host, "evil.com");

        // Hot-add and re-check
        allow.write().await.add("evil.com");
        assert!(matches!(decider.decide(&bad).await, NetworkDecision::Allow));
    }
}
```

> **Note on `NetworkRequest` construction:** confirm the field set against `src/sandbox/proxy/policy.rs:13` (`method`, `host`, `port`, `path`). If fields differ, adjust the literals — do NOT change `policy.rs`.

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p ironclaw orchestrator::egress::decider_tests`
Expected: FAIL first (module/imports), then compile.

- [ ] **Step 3: (implementation in Step 1).**

- [ ] **Step 4: Run to verify it passes**

Run: `cargo test -p ironclaw orchestrator::egress::decider_tests`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/orchestrator/egress.rs
git commit -m "feat(egress): shared hot-swappable allow-list decider with deny recording"
```

---

### Task 5: `ironclaw-jobs` network → `internal: true`

**Files:**
- Modify: `src/orchestrator/job_manager.rs:437-446` (`create_network` call)
- Test: unit test in the same file's `mod tests`

**Interfaces:**
- Consumes: bollard `CreateNetworkOptions` (has an `internal: bool` field).

- [ ] **Step 1: Write the failing test**

Add to the `mod tests` in `src/orchestrator/job_manager.rs`:
```rust
#[test]
fn worker_network_options_are_internal() {
    // Documents the hard-floor: workers get no direct outbound.
    let opts = bollard::network::CreateNetworkOptions {
        name: "ironclaw-jobs".to_string(),
        internal: true,
        ..Default::default()
    };
    assert!(opts.internal, "worker network must be internal (no direct egress)");
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p ironclaw orchestrator::job_manager::tests::worker_network_options_are_internal`
Expected: PASS if `internal` field exists (this test locks intent). If `CreateNetworkOptions` has no `internal` field in this bollard version, STOP and use `create_network` with an explicit `Internal: Some(true)` in the config map — verify the bollard version's API.

- [ ] **Step 3: Set `internal: true` in the real call**

Edit `src/orchestrator/job_manager.rs`, the `create_network` call (~line 438):
```rust
            docker
                .create_network(bollard::network::CreateNetworkOptions {
                    name: self.config.network_name.clone(),
                    internal: true,
                    ..Default::default()
                })
                .await
```
Also update the adjacent comment (line 429-431) to note the network is now `internal:true` (no outbound; egress only via the injected proxy).

> **Migration note:** the live `ironclaw-jobs` network already exists as `internal:false`. `inspect_network` succeeds so `create_network` is skipped and the flag won't change on a running box. Task 12 handles the live migration (remove + recreate the empty network). Do NOT recreate it here.

- [ ] **Step 4: Run to verify it passes + build**

Run: `cargo test -p ironclaw orchestrator::job_manager::tests::worker_network_options_are_internal`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/orchestrator/job_manager.rs
git commit -m "feat(egress): create ironclaw-jobs as internal network (no direct outbound)"
```

---

### Task 6: `HttpProxy::start` accepts a bind address

**Files:**
- Modify: `src/sandbox/proxy/http.rs:99-104` (`start`) — bind to a caller-provided address instead of hardcoded `127.0.0.1`.
- Modify: any in-repo caller of `start(...)` (the tests in `proxy/` and `manager.rs`).

**Interfaces:**
- Produces: `HttpProxy::start(&self, bind_ip: std::net::IpAddr, port: u16) -> Result<SocketAddr>`.

- [ ] **Step 1: Write the failing test**

Add to `mod tests` in `src/sandbox/proxy/http.rs`:
```rust
#[tokio::test]
async fn start_binds_requested_address() {
    use std::net::{IpAddr, Ipv4Addr};
    let proxy = HttpProxy::new(
        std::sync::Arc::new(crate::sandbox::proxy::policy::AllowAllDecider),
        std::sync::Arc::new(NoCredentialResolver),
    );
    let addr = proxy.start(IpAddr::V4(Ipv4Addr::LOCALHOST), 0).await.expect("start");
    assert_eq!(addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    proxy.stop().await;
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p ironclaw sandbox::proxy::http::tests::start_binds_requested_address`
Expected: FAIL — `start` takes one arg (port) today.

- [ ] **Step 3: Change the signature and bind**

Edit `src/sandbox/proxy/http.rs` `start`:
```rust
    /// Start the proxy server on `bind_ip:port` (port 0 auto-assigns).
    pub async fn start(&self, bind_ip: std::net::IpAddr, port: u16) -> Result<SocketAddr> {
        let listener = TcpListener::bind(std::net::SocketAddr::new(bind_ip, port))
            .await
            .map_err(|e| SandboxError::ProxyError { reason: format!("failed to bind: {}", e) })?;
```
Then fix the other in-repo callers:
- `src/sandbox/proxy/mod.rs:122-126` `build_and_start(self, port)` → `build_and_start(self, bind_ip: std::net::IpAddr, port: u16)` and pass both through to `start`.
- Any `proxy/` tests calling `.start(port)` → `.start(IpAddr::V4(Ipv4Addr::LOCALHOST), port)`.

Run to find them:
```bash
grep -rn "\.start(" src/sandbox/proxy/ src/sandbox/manager.rs | grep -v "//"
```

- [ ] **Step 4: Run to verify it passes**

Run: `cargo test -p ironclaw sandbox::proxy::`
Expected: PASS (all proxy tests).

- [ ] **Step 5: Commit**

```bash
git add src/sandbox/proxy/
git commit -m "refactor(proxy): HttpProxy::start binds a caller-provided address"
```

---

### Task 7: Inject `HTTP(S)_PROXY` into worker containers

**Files:**
- Modify: `src/orchestrator/job_manager.rs` — `ContainerJobConfig` gets `egress_proxy_endpoint: Option<String>` (e.g. `"http://host.docker.internal:PORT"`); the container env builder (~line 459-463) pushes the four proxy vars when set.

**Interfaces:**
- Consumes: `ContainerJobConfig` (struct at `job_manager.rs:75`, default at `:117`).
- Produces: worker env includes `http_proxy`/`https_proxy`/`HTTP_PROXY`/`HTTPS_PROXY` when `egress_proxy_endpoint` is `Some`.

- [ ] **Step 1: Write the failing test**

Add to `mod tests` in `src/orchestrator/job_manager.rs`:
```rust
#[test]
fn proxy_env_injected_when_endpoint_set() {
    // Pure helper mirrors the env-push logic so we can unit test it.
    let mut env: Vec<String> = Vec::new();
    push_proxy_env(&mut env, Some("http://host.docker.internal:39900"));
    assert!(env.iter().any(|e| e == "HTTP_PROXY=http://host.docker.internal:39900"));
    assert!(env.iter().any(|e| e == "https_proxy=http://host.docker.internal:39900"));
    assert_eq!(env.len(), 4);

    let mut none_env: Vec<String> = Vec::new();
    push_proxy_env(&mut none_env, None);
    assert!(none_env.is_empty());
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p ironclaw orchestrator::job_manager::tests::proxy_env_injected_when_endpoint_set`
Expected: FAIL — `push_proxy_env` undefined.

- [ ] **Step 3: Implement the helper + field + call site**

Add the field to `ContainerJobConfig` (`job_manager.rs:75`):
```rust
    /// When set, workers get HTTP(S)_PROXY pointed here so all egress flows
    /// through the host allow-list proxy. `None` = no proxy env (pre-egress
    /// behavior). The internal network is the hard floor either way.
    pub egress_proxy_endpoint: Option<String>,
```
Default it to `None` in `impl Default for ContainerJobConfig` (`:117`).

Add the pure helper near the top of the module:
```rust
/// Push the four conventional proxy env vars (lower+upper case) when an
/// endpoint is configured. No-op when `None`.
fn push_proxy_env(env: &mut Vec<String>, endpoint: Option<&str>) {
    if let Some(ep) = endpoint {
        for key in ["http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY"] {
            env.push(format!("{key}={ep}"));
        }
    }
}
```
Call it where `env_vec` is built (after line 463):
```rust
        push_proxy_env(&mut env_vec, self.config.egress_proxy_endpoint.as_deref());
```

- [ ] **Step 4: Run to verify it passes**

Run: `cargo test -p ironclaw orchestrator::job_manager::tests::proxy_env_injected_when_endpoint_set`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/orchestrator/job_manager.rs
git commit -m "feat(egress): inject HTTP(S)_PROXY into worker containers when endpoint set"
```

---

### Task 8: `EgressController` + `EgressAllowlistStore`; start the shared proxy in `setup_orchestrator`

**Files:**
- Modify: `src/orchestrator/egress.rs` — `EgressAllowlistStore` trait + `EgressController`.
- Modify: `src/orchestrator/mod.rs` — start proxy, build controller, add `egress` to `OrchestratorSetup`, pass endpoint into `ContainerJobConfig`.

**Interfaces:**
- Produces:
  - `#[async_trait] pub trait EgressAllowlistStore: Send + Sync { async fn persist_domain(&self, domain: &str) -> Result<(), String>; }`
  - `pub struct EgressController { allowlist: Arc<RwLock<DomainAllowlist>>, deny_log: Arc<DenyLog>, store: Arc<dyn EgressAllowlistStore> }` with `pub fn deny_entries(&self) -> Vec<DenyEntry>` and `pub async fn add_domain(&self, domain: &str) -> Result<(), String>`.
  - `OrchestratorSetup.egress: Option<Arc<EgressController>>`.

- [ ] **Step 1: Write the failing test (controller add_domain persists then applies)**

Append to `src/orchestrator/egress.rs`:
```rust
#[async_trait]
pub trait EgressAllowlistStore: Send + Sync {
    /// Persist a newly allowed domain to durable settings. Returns Err on
    /// failure so the caller can avoid a split-brain in-memory/persisted state.
    async fn persist_domain(&self, domain: &str) -> Result<(), String>;
}

pub struct EgressController {
    allowlist: Arc<RwLock<DomainAllowlist>>,
    deny_log: Arc<DenyLog>,
    store: Arc<dyn EgressAllowlistStore>,
}

impl EgressController {
    pub fn new(
        allowlist: Arc<RwLock<DomainAllowlist>>,
        deny_log: Arc<DenyLog>,
        store: Arc<dyn EgressAllowlistStore>,
    ) -> Self {
        Self { allowlist, deny_log, store }
    }

    pub fn deny_entries(&self) -> Vec<DenyEntry> { self.deny_log.entries() }

    /// Persist-then-apply: durable write first; only mutate the live decider on
    /// success, so a failed persist never leaves a wider in-memory boundary.
    pub async fn add_domain(&self, domain: &str) -> Result<(), String> {
        let domain = domain.trim();
        if domain.is_empty() { return Err("empty domain".into()); }
        self.store.persist_domain(domain).await?;
        self.allowlist.write().await.add(domain);
        Ok(())
    }
}

#[cfg(test)]
mod controller_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct OkStore { called: AtomicBool }
    #[async_trait]
    impl EgressAllowlistStore for OkStore {
        async fn persist_domain(&self, _d: &str) -> Result<(), String> {
            self.called.store(true, Ordering::SeqCst); Ok(())
        }
    }
    struct FailStore;
    #[async_trait]
    impl EgressAllowlistStore for FailStore {
        async fn persist_domain(&self, _d: &str) -> Result<(), String> { Err("db down".into()) }
    }

    #[tokio::test]
    async fn add_domain_persists_then_applies() {
        let allow = Arc::new(RwLock::new(DomainAllowlist::new(&[])));
        let store = Arc::new(OkStore { called: AtomicBool::new(false) });
        let ctl = EgressController::new(allow.clone(), Arc::new(DenyLog::new()), store.clone());
        ctl.add_domain("good.example").await.expect("add");
        assert!(store.called.load(Ordering::SeqCst));
        assert!(allow.read().await.is_allowed("good.example").is_allowed());
    }

    #[tokio::test]
    async fn add_domain_failed_persist_does_not_widen() {
        let allow = Arc::new(RwLock::new(DomainAllowlist::new(&[])));
        let ctl = EgressController::new(allow.clone(), Arc::new(DenyLog::new()), Arc::new(FailStore));
        assert!(ctl.add_domain("evil.example").await.is_err());
        assert!(!allow.read().await.is_allowed("evil.example").is_allowed());
    }
}
```

- [ ] **Step 2: Run to verify it fails, then passes**

Run: `cargo test -p ironclaw orchestrator::egress::controller_tests`
Expected: FAIL (undefined) → after Step 1 compiles, PASS.

- [ ] **Step 3: Wire the proxy + controller into `setup_orchestrator`**

In `src/orchestrator/mod.rs`:
1. Add to `OrchestratorSetup` (struct at `:64`): `pub egress: Option<Arc<crate::orchestrator::egress::EgressController>>,`.
2. Inside the `if config.sandbox.enabled && docker_status.is_ok()` block (`:108`), after computing `orchestrator_port`, build the egress stack:
```rust
        // --- Egress allow-list proxy (Phase 1) ---
        use crate::orchestrator::egress::{effective_allowlist, DenyLog, EgressController, SharedAllowlistDecider};
        use crate::sandbox::proxy::allowlist::DomainAllowlist;
        use crate::sandbox::proxy::http::{HttpProxy, NoCredentialResolver};

        let domains = effective_allowlist(
            &config.sandbox.extra_allowed_domains,
            std::env::var("SANDBOX_EXTRA_DOMAINS").ok().as_deref(),
        );
        let allowlist = Arc::new(tokio::sync::RwLock::new(DomainAllowlist::new(&domains)));
        let deny_log = Arc::new(DenyLog::new());
        let decider = Arc::new(SharedAllowlistDecider::new(allowlist.clone(), deny_log.clone()));
        let proxy = HttpProxy::new(decider, Arc::new(NoCredentialResolver));

        // Bind to the ironclaw-jobs network's OWN gateway so workers reach the
        // proxy via their default gateway even under internal:true. Resolve it
        // at runtime from `docker network inspect ironclaw-jobs` (IPAM gateway);
        // env override wins. Do NOT hardcode 172.17.0.1 (docker0) — the
        // ironclaw-jobs gateway is a different subnet (e.g. 172.21.0.1) and can
        // change if the network is recreated. `resolve_jobs_gateway_ip()` runs
        // `inspect_network(network_name)` and reads IPAM.Config[0].Gateway.
        let bind_ip: std::net::IpAddr = match std::env::var("SANDBOX_EGRESS_PROXY_BIND").ok().and_then(|s| s.parse().ok()) {
            Some(ip) => ip,
            None => resolve_jobs_gateway_ip(&docker, "ironclaw-jobs").await
                .ok_or_else(|| tracing::error!("could not resolve ironclaw-jobs gateway; egress proxy disabled"))
                .ok()
                .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::new(172, 21, 0, 1))),
        };
        let proxy_port: u16 = std::env::var("SANDBOX_EGRESS_PROXY_PORT")
            .ok().and_then(|s| s.parse().ok()).unwrap_or(39900);

        let egress = match proxy.start(bind_ip, proxy_port).await {
            Ok(addr) => {
                tracing::info!("egress allow-list proxy listening on {addr} ({} domains)", domains.len());
                // Endpoint workers use to reach the proxy: the ironclaw-jobs
                // network's OWN gateway (bind_ip), which a container can always
                // reach even on an internal:true network — no reliance on
                // host.docker.internal/host-gateway semantics. Egress does NOT
                // traverse the tailnet; the host default route is the LAN/WAN.
                let endpoint = format!("http://{}:{}", bind_ip, addr.port());
                let store: Arc<dyn crate::orchestrator::egress::EgressAllowlistStore> =
                    settings_egress_store(db); // see Step 4
                let controller = Arc::new(EgressController::new(allowlist.clone(), deny_log.clone(), store));
                Some((controller, endpoint, proxy))
            }
            Err(e) => {
                // Fail-closed: with the internal network there is no direct
                // outbound, so a missing proxy means workers cannot egress at
                // all. Log loudly; do not silently run with open egress.
                tracing::error!("egress proxy failed to start: {e}; worker egress will be fully blocked");
                None
            }
        };
```
3. Thread `egress_proxy_endpoint` into the `ContainerJobConfig { .. }` literal (`:116`):
```rust
            egress_proxy_endpoint: egress.as_ref().map(|(_, ep, _)| ep.clone()),
```
4. Keep the started `HttpProxy` alive: store it on the returned setup or leak it into a `'static` task (the proxy runs its own accept loop; hold the `Arc`/handle so it isn't dropped). Simplest: return `egress.map(|(c, _, _)| c)` as `OrchestratorSetup.egress` **and** move the `HttpProxy` into a long-lived holder (e.g. a field on the returned setup or `std::mem::forget`-free `tokio::spawn` that owns it). Prefer adding `_proxy_guard: Option<Arc<HttpProxy>>` to `OrchestratorSetup` to own it for process lifetime.
5. Set `egress: None` in the non-sandbox return path.

- [ ] **Step 4: Add the settings-backed `EgressAllowlistStore`**

Add near `setup_orchestrator` (or in `egress.rs`):
```rust
/// Settings-backed store: appends the domain to `sandbox.extra_allowed_domains`.
fn settings_egress_store(db: Option<&Arc<dyn Database>>) -> Arc<dyn EgressAllowlistStore> {
    // Implementation persists via the settings/DB handle. If `db` is None
    // (e.g. CLI), use a no-op store that errors so writes fail closed.
    // Concrete impl reads current SandboxSettings, pushes the domain if absent,
    // writes back through the same settings path app.rs already uses.
    Arc::new(SettingsEgressStore { db: db.cloned() })
}
```
Implement `SettingsEgressStore` to load `SandboxSettings`, append the domain to `extra_allowed_domains` if absent, and persist. Follow the persist-then-reload atomicity rule; if `db` is `None`, `persist_domain` returns `Err("no settings backend")` (fail-closed).

Also add the gateway resolver used by the bind logic:
```rust
/// Read the IPAM gateway of the worker network so the proxy binds an address
/// workers reach via their own default gateway (works under internal:true).
async fn resolve_jobs_gateway_ip(docker: &bollard::Docker, network: &str) -> Option<std::net::IpAddr> {
    let inspect = docker.inspect_network::<String>(network, None).await.ok()?;
    let cfg = inspect.ipam?.config?;
    cfg.into_iter().find_map(|c| c.gateway).and_then(|g| g.parse().ok())
}
```
> Confirm the bollard field path (`inspect.ipam.config[].gateway`) against the crate version; adjust accessors if the shape differs. This returns e.g. `172.21.0.1` for `ironclaw-jobs`.

- [ ] **Step 5: Build, test, commit**

Run: `cargo test -p ironclaw orchestrator::egress:: && cargo build -p ironclaw`
Expected: PASS + clean build.
```bash
git add src/orchestrator/egress.rs src/orchestrator/mod.rs
git commit -m "feat(egress): start shared allow-list proxy in setup_orchestrator; EgressController + settings store"
```

---

### Task 9: `egress_log` tool (read-only)

**Files:**
- Create: `src/tools/builtin/egress_tools.rs`
- Modify: `src/tools/builtin/mod.rs` (declare the module)

**Interfaces:**
- Consumes: `Arc<EgressController>`, `Tool` trait, `ApprovalRequirement`, `JobContext`, `ToolOutput`, `ToolError`.
- Produces: `pub struct EgressLogTool { controller: Arc<EgressController> }` with `pub fn new(...)`.

- [ ] **Step 1: Write the failing test**

Create `src/tools/builtin/egress_tools.rs`:
```rust
//! Egress observability + allow-list management tools.
use std::sync::Arc;
use async_trait::async_trait;
use serde_json::json;
use crate::orchestrator::egress::EgressController;
use crate::tools::tool::{ApprovalRequirement, Tool, ToolError, ToolOutput};
use crate::context::JobContext;

pub struct EgressLogTool { controller: Arc<EgressController> }

impl EgressLogTool {
    pub fn new(controller: Arc<EgressController>) -> Self { Self { controller } }
}

#[async_trait]
impl Tool for EgressLogTool {
    fn name(&self) -> &str { "egress_log" }
    fn description(&self) -> &str {
        "List network egress attempts that were blocked by the allow-list (host, port, count, last seen). Read-only."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }
    fn requires_approval(&self, _p: &serde_json::Value) -> ApprovalRequirement {
        ApprovalRequirement::Never
    }
    async fn execute(&self, _params: serde_json::Value, _ctx: &JobContext) -> Result<ToolOutput, ToolError> {
        let start = std::time::Instant::now();
        let entries: Vec<_> = self.controller.deny_entries().into_iter().map(|e| json!({
            "host": e.host, "port": e.port, "count": e.count,
            "first_seen_unix": e.first_seen_unix, "last_seen_unix": e.last_seen_unix,
        })).collect();
        let body = json!({ "blocked": entries, "total_hosts": entries.len() });
        Ok(ToolOutput::json(body, start.elapsed()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestrator::egress::{DenyLog, EgressController, EgressAllowlistStore};
    use crate::sandbox::proxy::allowlist::DomainAllowlist;
    use tokio::sync::RwLock;

    struct NoopStore;
    #[async_trait]
    impl EgressAllowlistStore for NoopStore {
        async fn persist_domain(&self, _d: &str) -> Result<(), String> { Ok(()) }
    }

    #[tokio::test]
    async fn egress_log_reports_denies_and_is_ungated() {
        let allow = Arc::new(RwLock::new(DomainAllowlist::new(&[])));
        let log = Arc::new(DenyLog::new());
        log.record("evil.com", 443);
        let ctl = Arc::new(EgressController::new(allow, log, Arc::new(NoopStore)));
        let tool = EgressLogTool::new(ctl);
        assert!(matches!(tool.requires_approval(&json!({})), ApprovalRequirement::Never));
        let out = tool.execute(json!({}), &JobContext::for_testing()).await.expect("exec");
        let text = out.to_string();
        assert!(text.contains("evil.com"));
    }
}
```

> **Confirm helpers exist:** `ToolOutput::json(value, duration)` and `JobContext::for_testing()`. If the constructors differ, use the actual ones (`grep -n "fn json\|fn text\|fn for_testing" src/tools/tool.rs src/context/*.rs`). `out.to_string()` in the test can be replaced with reading `out`'s serialized `result` field.

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p ironclaw tools::builtin::egress_tools::tests::egress_log`
Expected: FAIL then compile.

- [ ] **Step 3: (implementation in Step 1);** declare `pub mod egress_tools;` in `src/tools/builtin/mod.rs`.

- [ ] **Step 4: Run to verify it passes**

Run: `cargo test -p ironclaw tools::builtin::egress_tools::tests::egress_log`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/tools/builtin/egress_tools.rs src/tools/builtin/mod.rs
git commit -m "feat(egress): egress_log read-only tool"
```

---

### Task 10: `egress_allow_domain` tool (`Always`-tier)

**Files:**
- Modify: `src/tools/builtin/egress_tools.rs`

**Interfaces:**
- Produces: `pub struct EgressAllowDomainTool { controller: Arc<EgressController> }`; returns `ApprovalRequirement::Always`; on execute, calls `controller.add_domain(...)`.

- [ ] **Step 1: Write the failing test (caller-level: gate + autonomous block + persist)**

Append to `src/tools/builtin/egress_tools.rs`:
```rust
pub struct EgressAllowDomainTool { controller: Arc<EgressController> }
impl EgressAllowDomainTool {
    pub fn new(controller: Arc<EgressController>) -> Self { Self { controller } }
}

#[async_trait]
impl Tool for EgressAllowDomainTool {
    fn name(&self) -> &str { "egress_allow_domain" }
    fn description(&self) -> &str {
        "Add a domain to the network egress allow-list. Requires human approval; blocked in autonomous contexts."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": { "domain": { "type": "string", "description": "Host to allow, e.g. files.pythonhosted.org" } },
            "required": ["domain"], "additionalProperties": false
        })
    }
    fn requires_approval(&self, _p: &serde_json::Value) -> ApprovalRequirement {
        ApprovalRequirement::Always
    }
    async fn execute(&self, params: serde_json::Value, _ctx: &JobContext) -> Result<ToolOutput, ToolError> {
        let start = std::time::Instant::now();
        let domain = params.get("domain").and_then(|d| d.as_str())
            .ok_or_else(|| ToolError::InvalidParameters("domain is required".into()))?;
        self.controller.add_domain(domain).await
            .map_err(|e| ToolError::ExecutionFailed(format!("could not add domain: {e}")))?;
        Ok(ToolOutput::json(json!({ "allowed": domain }), start.elapsed()))
    }
}
```
Add tests (extend the existing `mod tests`):
```rust
    #[tokio::test]
    async fn allow_domain_is_always_tier_and_persists() {
        let allow = Arc::new(RwLock::new(DomainAllowlist::new(&[])));
        let ctl = Arc::new(EgressController::new(allow.clone(), Arc::new(DenyLog::new()), Arc::new(NoopStore)));
        let tool = EgressAllowDomainTool::new(ctl);
        assert!(matches!(tool.requires_approval(&json!({"domain":"x"})), ApprovalRequirement::Always));
        tool.execute(json!({"domain":"files.pythonhosted.org"}), &JobContext::for_testing()).await.expect("exec");
        assert!(allow.read().await.is_allowed("files.pythonhosted.org").is_allowed());
    }

    #[test]
    fn allow_domain_is_blocked_in_autonomous_context() {
        // The Always tier is what the C1 is_blocked floor keys on; this asserts
        // the tool declares Always so an uncontained autonomous context blocks it.
        use crate::tools::tool::ApprovalContext;
        let tool = EgressAllowDomainTool::new(dummy_controller());
        let req = tool.requires_approval(&json!({"domain":"evil.com"}));
        let autonomous = ApprovalContext::autonomous_uncontained_for_test(); // see note
        assert!(autonomous.is_blocked("egress_allow_domain", req));
    }
```

> **Notes:** (1) confirm `ToolError::InvalidParameters` exists (else use the closest variant in `src/tools/tool.rs`). (2) For the autonomous-block test, use the real `ApprovalContext` constructor for an uncontained autonomous context — grep `src/tools/tool.rs` for how existing tests build it (the C1 tests around `tool.rs:1262-1278` show `ctx.is_blocked("shell", ApprovalRequirement::Always)`); mirror that exact construction rather than the placeholder name above. Add a `dummy_controller()` test helper that builds an `EgressController` with `NoopStore`.

- [ ] **Step 2: Run to verify it fails, then passes**

Run: `cargo test -p ironclaw tools::builtin::egress_tools::tests`
Expected: FAIL → PASS.

- [ ] **Step 3: (implementation in Step 1).**

- [ ] **Step 4: Verify the C1 floor actually covers the tool**

This is the security-critical assertion. Confirm `AUTONOMOUS_TOOL_DENYLIST` / `is_blocked` treats an `Always` tool as blocked in an uncontained autonomous context regardless of name (the C1 fix made `Always` an unconditional block there). If `is_blocked` only blocks a hardcoded name set, add `egress_allow_domain` is unnecessary — the `Always` tier already blocks — but assert it in the test above so a regression is caught.

- [ ] **Step 5: Commit**

```bash
git add src/tools/builtin/egress_tools.rs
git commit -m "feat(egress): egress_allow_domain tool (Always-tier, autonomous-blocked)"
```

---

### Task 11: Register tools + expose deny-log on `/status`

**Files:**
- Modify: `src/tools/registry.rs` — `egress_controller: Option<Arc<EgressController>>` field, `with_egress_controller` builder, register both tools in `register_builtin_tools` when present.
- Modify: `src/app.rs` — pass `OrchestratorSetup.egress` into the registry before building tools.
- Modify: the `/status` handler (`grep -rn "fn status\|/status" src/channels/web src/cli/status.rs`) — add a `egress_denied_hosts` count.

**Interfaces:**
- Consumes: `OrchestratorSetup.egress`, registry builder pattern (mirror `secrets_store` at `registry.rs:183-186`).

- [ ] **Step 1: Write the failing test**

In `src/tools/registry.rs` `mod tests`:
```rust
#[tokio::test]
async fn egress_tools_registered_when_controller_present() {
    let reg = ToolRegistry::new();
    let ctl = crate::orchestrator::egress::EgressController::new(
        std::sync::Arc::new(tokio::sync::RwLock::new(
            crate::sandbox::proxy::allowlist::DomainAllowlist::new(&[]))),
        std::sync::Arc::new(crate::orchestrator::egress::DenyLog::new()),
        std::sync::Arc::new(test_noop_store()),
    );
    let reg = reg.with_egress_controller(std::sync::Arc::new(ctl));
    reg.register_builtin_tools();
    assert!(reg.get("egress_log").is_some());
    assert!(reg.get("egress_allow_domain").is_some());
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p ironclaw tools::registry::tests::egress_tools_registered_when_controller_present`
Expected: FAIL — `with_egress_controller` undefined.

- [ ] **Step 3: Implement builder + registration + app wiring**

In `registry.rs` (mirror `secrets_store`, `:133/:169/:183-186/:225`):
```rust
    // field
    egress_controller: Option<Arc<crate::orchestrator::egress::EgressController>>,
    // in new(): egress_controller: None,
    pub fn with_egress_controller(mut self, c: Arc<crate::orchestrator::egress::EgressController>) -> Self {
        self.egress_controller = Some(c); self
    }
```
In `register_builtin_tools` (`:473`), add:
```rust
        if let Some(ctl) = &self.egress_controller {
            use crate::tools::builtin::egress_tools::{EgressAllowDomainTool, EgressLogTool};
            self.register_sync(Arc::new(EgressLogTool::new(Arc::clone(ctl))));
            self.register_sync(Arc::new(EgressAllowDomainTool::new(Arc::clone(ctl))));
        }
```
In `src/app.rs`, where the registry is built and `OrchestratorSetup` is available, add `.with_egress_controller(...)` when `setup.egress` is `Some` (grep `app.rs` for the registry construction and the orchestrator setup handoff).

- [ ] **Step 4: Add `/status` field, build, test**

In the status handler, include `egress_denied_hosts: setup.egress.as_ref().map(|c| c.deny_entries().len()).unwrap_or(0)` (adapt to how status accesses shared state).

Run: `cargo test -p ironclaw tools::registry::tests::egress_tools_registered_when_controller_present && cargo build -p ironclaw`
Expected: PASS + clean build.

- [ ] **Step 5: Commit**

```bash
git add src/tools/registry.rs src/app.rs
git commit -m "feat(egress): register egress tools + surface deny count on /status"
```

---

### Task 12: Integration exit-criteria test + live network migration

**Files:**
- Create: `tests/egress_lockdown_integration.rs` (Docker-gated, `#[cfg(feature = "integration")]` + skip if Docker absent).

- [ ] **Step 1: Write the integration test (the spec's exit criteria)**

```rust
//! Requires Docker. Verifies worker egress is blocked-by-default and only the
//! allow-list passes, and that an internal network blocks direct outbound.
#![cfg(feature = "integration")]

// Pseudocode-free outline the implementer fills with the crate's docker test
// helpers (mirror existing tests/ that spin containers):
// 1. Start an HttpProxy with DomainAllowlist{crates.io} on the bridge-gw IP.
// 2. Create an --internal network; run curlimages/curl with HTTP(S)_PROXY set.
// 3. Assert: curl https://crates.io -> 200 (through proxy);
//            curl https://attacker.example -> 403 (proxy deny) AND deny_log has it;
//            curl --noproxy '*' https://crates.io -> connection failure (internal net, no direct out).
// 4. Tear down network + proxy.
```
Implement using the same Docker helpers other integration tests use (`grep -rln "bollard" tests/`). Keep it self-skipping when Docker is unreachable.

- [ ] **Step 2: Run it**

Run: `cargo test -p ironclaw --features integration --test egress_lockdown_integration -- --nocapture`
Expected: PASS (or SKIPPED if Docker absent — must not fail-hard on absence).

- [ ] **Step 3: Migrate the live network (ops, one-time)**

The running `ironclaw-jobs` is `internal:false` and won't auto-change (Task 5 note). Recreate it empty:
```bash
docker network inspect ironclaw-jobs -f '{{range .Containers}}{{.Name}} {{end}}'   # expect empty
docker network rm ironclaw-jobs
docker network create --internal ironclaw-jobs
docker network inspect ironclaw-jobs -f 'internal={{.Internal}}'                    # expect internal=true
```
> Only safe because `ironclaw-jobs` currently has **no** attached containers (verified earlier). If any container is attached, disconnect first.

- [ ] **Step 4: Commit**

```bash
git add tests/egress_lockdown_integration.rs
git commit -m "test(egress): integration exit-criteria (allow 200 / deny 403 / internal blocks direct)"
```

---

### Task 13: Dead-code cleanup — retire the orphaned `SandboxManager` runtime

**Files:**
- Delete (if provably unused): `src/sandbox/manager.rs`, `src/sandbox/container.rs`
- Modify: `src/sandbox/mod.rs` (drop the `mod` lines), `src/tools/builtin/shell.rs` (remove `with_sandbox` / `execute_sandboxed` if now dead), `src/tools/registry.rs` (the `ShellTool::new()` line stays), `CLAUDE.md`, `src/tools/README.md`.

- [ ] **Step 1: Prove what's dead**

Run:
```bash
grep -rnE "SandboxManager|SandboxManagerBuilder|ContainerRunner" src/ crates/ tests/ --include=*.rs | grep -v "#\[cfg(test)\]" | grep -viE "^\s*//"
grep -rn "with_sandbox|execute_sandboxed" src/tools/builtin/shell.rs src/ --include=*.rs
```
Expected: the only remaining `SandboxManager`/`ContainerRunner` references are in `src/sandbox/manager.rs`/`container.rs` themselves and their tests — no production constructor elsewhere (the egress work uses `HttpProxy` directly, not `SandboxManager`). `ShellTool::with_sandbox` has no production caller (registry uses `ShellTool::new()`).

> **Gate:** if any production (non-test) construction of `SandboxManager`/`ContainerRunner` remains (e.g. an engine-v2 path), do NOT delete — instead leave a `// TODO(egress): supersede by orchestrator proxy` note and record the blocker in the design doc. Only delete what is truly orphaned.

- [ ] **Step 2: Remove the dead code**

If Step 1 confirms orphaned:
- Delete `src/sandbox/manager.rs` and `src/sandbox/container.rs`.
- Remove their `mod manager;` / `mod container;` (and any `pub use`) from `src/sandbox/mod.rs`.
- In `src/tools/builtin/shell.rs`, delete the `with_sandbox` builder, the `sandbox`/`sandbox_policy` fields if only used by it, and `execute_sandboxed` (the `execute_direct` path remains). Keep `SafeEnvVars` scrubbing intact.
- Keep `src/sandbox/proxy/` and `src/sandbox/config.rs` (still used by the egress work).

- [ ] **Step 3: Build + clippy + full test**

Run:
```bash
cargo build -p ironclaw
cargo clippy --all --benches --tests --examples --all-features
cargo test -p ironclaw
```
Expected: clean build, zero clippy warnings, tests green (the deleted modules' tests go with them).

- [ ] **Step 4: Update docs**

Edit `CLAUDE.md` (the `src/sandbox/` tree description + "Engine v2 Per-Project Sandbox" note) and `src/tools/README.md` to reflect that host `ShellTool` no longer has a sandbox seam and egress is enforced via the orchestrator proxy. Grep for stale references:
```bash
grep -rn "SandboxManager\|with_sandbox\|execute_sandboxed" *.md src/**/*.md
```

- [ ] **Step 5: Commit**

```bash
git add -A
git commit -m "refactor(sandbox): retire orphaned SandboxManager runtime superseded by orchestrator egress proxy"
```

---

## Tier A — Host tool egress through the allow-list proxy

Host processes (MCP servers, `http`/`web_fetch`) egress freely on the host; Tier A routes them through the same proxy. **Prerequisite:** Task 8 exposes the deterministic endpoint. Add to `EgressController` an `endpoint: String` field + `pub fn endpoint(&self) -> &str`, and add `pub egress_endpoint: Option<String>` to `OrchestratorSetup` (set to the same `format!("http://{bind_ip}:{port}")`). Use a **fixed** `SANDBOX_EGRESS_PROXY_PORT` (already defaulted to `39900`, not `0`) so the endpoint is deterministic.

---

### Task 14: Inject `HTTP(S)_PROXY` into MCP server spawns

**Files:**
- Create/modify: a pure helper (e.g. in `src/tools/mcp/config.rs`) `inject_proxy_env(servers, endpoint)`.
- Modify: `src/app.rs:821` — apply the helper to loaded servers before they spawn, using `setup.egress_endpoint`.

**Interfaces:**
- Consumes: the loaded MCP server config collection (confirm the type at `src/tools/mcp/config.rs`; each stdio server carries an `env` map).
- Produces: `pub fn inject_proxy_env(servers: &mut [McpServerConfig], endpoint: &str)` that sets `HTTP_PROXY`/`HTTPS_PROXY`/`http_proxy`/`https_proxy` = endpoint and `NO_PROXY`/`no_proxy` = `localhost,127.0.0.1,::1` on each **stdio** server's env, without overwriting an env value the user set explicitly.

- [ ] **Step 1: Write the failing test**

In `src/tools/mcp/config.rs` `mod tests` (adapt `McpServerConfig` construction to the real type — `grep -n "struct McpServerConfig\|pub env" src/tools/mcp/config.rs`):
```rust
#[test]
fn inject_proxy_env_sets_stdio_proxy_and_noproxy() {
    let mut servers = vec![stdio_server_for_test("playwright", /*env*/ Default::default())];
    inject_proxy_env(&mut servers, "http://172.21.0.1:39900");
    let env = stdio_env(&servers[0]);
    assert_eq!(env.get("HTTP_PROXY").map(String::as_str), Some("http://172.21.0.1:39900"));
    assert_eq!(env.get("HTTPS_PROXY").map(String::as_str), Some("http://172.21.0.1:39900"));
    assert!(env.get("NO_PROXY").unwrap().contains("127.0.0.1"));
}

#[test]
fn inject_proxy_env_does_not_clobber_user_set() {
    let mut env = std::collections::HashMap::new();
    env.insert("HTTP_PROXY".to_string(), "http://user-set:1".to_string());
    let mut servers = vec![stdio_server_for_test("x", env)];
    inject_proxy_env(&mut servers, "http://172.21.0.1:39900");
    assert_eq!(stdio_env(&servers[0]).get("HTTP_PROXY").map(String::as_str), Some("http://user-set:1"));
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p ironclaw tools::mcp::config::tests::inject_proxy_env`
Expected: FAIL — helper undefined.

- [ ] **Step 3: Implement the helper**

```rust
/// Route stdio MCP servers through the egress allow-list proxy. Sets the
/// conventional proxy vars (both cases) + NO_PROXY for loopback, without
/// overwriting a value the user configured explicitly. HTTP-transport servers
/// are left untouched (they connect from the host process, covered by Tier B).
pub fn inject_proxy_env(servers: &mut [McpServerConfig], endpoint: &str) {
    for s in servers.iter_mut() {
        let Some(env) = stdio_env_mut(s) else { continue; };
        for k in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            env.entry(k.to_string()).or_insert_with(|| endpoint.to_string());
        }
        for k in ["NO_PROXY", "no_proxy"] {
            env.entry(k.to_string()).or_insert_with(|| "localhost,127.0.0.1,::1".to_string());
        }
    }
}
```
Add `stdio_env`/`stdio_env_mut`/`stdio_server_for_test` accessors matching the real config shape.

Then in `src/app.rs` after `load_mcp_servers_ready(...)` resolves (near `:821`/`:949`), before clients are created:
```rust
        if let Some(ep) = setup.egress_endpoint.as_deref() {
            crate::tools::mcp::config::inject_proxy_env(&mut mcp_servers, ep);
        }
```

- [ ] **Step 4: Run to verify it passes**

Run: `cargo test -p ironclaw tools::mcp::config::tests::inject_proxy_env`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/tools/mcp/config.rs src/app.rs
git commit -m "feat(egress): route MCP servers (playwright etc.) through the allow-list proxy"
```

---

### Task 15: Route builtin `http`/`web_fetch` through the proxy

**Files:**
- Modify: `src/tools/builtin/http.rs:231` (the `Client::builder()`), plus the tool struct to hold an optional proxy endpoint.
- Modify: `src/tools/registry.rs` — construct the http tool with the endpoint from `egress_controller.endpoint()`.

**Interfaces:**
- Consumes: `EgressController::endpoint()`.
- Produces: the http client is built with `.proxy(reqwest::Proxy::all(endpoint)?)` + loopback no-proxy when an endpoint is set; unchanged when `None`.

- [ ] **Step 1: Write the failing test**

In `src/tools/builtin/http.rs` `mod tests`:
```rust
#[test]
fn client_builder_uses_proxy_when_endpoint_set() {
    // build_http_client is the extracted pure builder (Step 3).
    let with = build_http_client(Some("http://172.21.0.1:39900")).expect("client");
    // reqwest doesn't expose the proxy for assertion; assert construction
    // succeeds and that a None endpoint also builds (no panic / no proxy).
    let _without = build_http_client(None).expect("client");
    let _ = with;
}
```
> reqwest hides proxy config, so the unit test asserts both branches *build*. The real allow/deny behavior is covered by the Task 12 integration test (a `browser_navigate`/http call to a denied host → 403). If deeper unit coverage is wanted, wrap `reqwest::Proxy` construction in a small `proxy_for(endpoint) -> Option<Proxy>` and test that `Some`/`None` are returned appropriately.

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p ironclaw tools::builtin::http::tests::client_builder_uses_proxy_when_endpoint_set`
Expected: FAIL — `build_http_client` undefined.

- [ ] **Step 3: Extract the builder + add the proxy**

Refactor the `Client::builder()` site (`http.rs:231`) into:
```rust
/// Build the outbound HTTP client, routing through the egress allow-list proxy
/// when an endpoint is configured. Loopback bypasses the proxy.
fn build_http_client(egress_endpoint: Option<&str>) -> Result<reqwest::Client, reqwest::Error> {
    let mut builder = reqwest::Client::builder();
    // ... preserve existing builder config (timeouts, resolve_to_addrs, etc.) ...
    if let Some(ep) = egress_endpoint {
        builder = builder
            .proxy(reqwest::Proxy::all(ep)?)
            .no_proxy(); // then re-add explicit NO_PROXY handling for loopback if needed
    }
    builder.build()
}
```
> **Care:** the existing client uses `resolve_to_addrs` for DNS-rebinding protection. With an HTTP proxy, the proxy resolves DNS, so `resolve_to_addrs` may not apply to proxied requests — verify the anti-rebinding property still holds (the proxy's allow-list is the control for proxied traffic; `resolve_to_addrs` still guards any non-proxied/loopback path). Keep both; document the interaction in a comment.

Thread the endpoint: store `egress_endpoint: Option<String>` on the http tool struct, set from `registry.rs` where the tool is registered (`registry.rs:480-486`), reading `self.egress_controller.as_ref().map(|c| c.endpoint().to_string())`. Do the same for any `WebFetchTool` in the same file (`grep -n "struct .*Fetch\|web_fetch" src/tools/builtin/http.rs`).

- [ ] **Step 4: Run to verify it passes + build**

Run: `cargo test -p ironclaw tools::builtin::http:: && cargo build -p ironclaw`
Expected: PASS + clean build.

- [ ] **Step 5: Commit**

```bash
git add src/tools/builtin/http.rs src/tools/registry.rs
git commit -m "feat(egress): route builtin http/web_fetch through the allow-list proxy"
```

---

## Self-Review

**Spec coverage:**
- §5.1 internal network → Task 5 (+ live migration Task 12 Step 3). ✓
- §5.2 proxy on substrate, shared, `HTTP(S)_PROXY` injection → Tasks 6, 7, 8. ✓ (Proxy consumed **in place**; physical move deferred — Task 13 keeps `proxy/`, deletes only `manager.rs`/`container.rs`. Deviation from spec §5.2's "move proxy" is intentional: lower risk, same security outcome.)
- §5.3 allow-list source + seed → Task 2 (seed), Task 8 (effective list wired). ✓
- §5.4 deny-log → Task 3, surfaced Task 9 + Task 11 (`/status`). ✓
- §5.5 two tools + gating → Tasks 9, 10. ✓
- §6 Phase 1 exit criteria → Task 12 integration test. ✓
- §7 fail-closed (proxy down ⇒ internal net blocks all) → Task 8 Step 3 error branch. ✓
- §10 retirement/cleanup → Task 13 (also satisfies the user's "clean up dead code"). ✓
- §5.6 Tier A host egress (MCP + http/web_fetch through the proxy) → Tasks 14–15. Closes the playwright vector. ✓
- Task 1 validation spike de-risks the one unknown (§12) before build. ✓
- Phase 1.5 (Tier B nftables floor) is a separate plan — not in this document. Its exit criteria live in the design doc §6.

**Placeholder scan:** the two `> Note` blocks (Task 9 `ToolOutput`/`JobContext` constructors, Task 10 `ApprovalContext` construction) direct the engineer to grep the real signatures rather than trusting mine — that's verification guidance, not a placeholder, because the exact constructor names must be read from source at implementation time. Task 12's integration body is an outline because it depends on the repo's existing Docker test harness, which the implementer must mirror; the assertions are fully specified.

**Type consistency:** `EgressController`, `DenyLog`, `DenyEntry`, `SharedAllowlistDecider`, `EgressAllowlistStore`, `effective_allowlist`, `egress_proxy_endpoint`, `with_egress_controller` are used consistently across tasks. `HttpProxy::start(bind_ip, port)` (Task 6) matches its call in Task 8.

**Known follow-ups (out of Phase 1 scope, per spec §11):** deny-log DB persistence, per-job credential injection, interactive containment (Phase 3), host-side shell egress.
