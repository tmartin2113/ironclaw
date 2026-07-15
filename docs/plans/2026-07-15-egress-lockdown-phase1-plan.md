# Network Isolation (Phase 1) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Give the agent (host processes + worker containers) open outbound internet while blocking all reach *into* the internal network (LAN, tailnet, pg, sibling containers) — one-way isolation — without breaking localhost tools or DNS.

**Architecture:** A kernel firewall, not a proxy. Host processes under uid `ironclaw` get an `nftables` owner-match `output` policy (*allow loopback + established + internet; drop private ranges*). Worker containers get `DOCKER-USER` rules on the `ironclaw-jobs` subnet (*allow internet + orchestrator; drop other private*). Worker DNS is pointed at a public resolver. The domain-allow-list proxy and `SandboxManager` become dead code and are deleted.

**Tech Stack:** `nftables` (host owner-match), `iptables` (`DOCKER-USER` chain — Docker-managed), systemd, Rust/bollard (worker DNS), bash guarded scripts.

## Global Constraints

- **Reversible firewall bring-up:** snapshot ruleset → apply → smoke → auto-rollback on any smoke failure. Never leave a half-applied ruleset. Idempotent re-apply.
- **No lockout:** inbound management (SSH `:22`/`:2222`, tailnet gateway) must stay reachable; the owner-match governs only uid `ironclaw` *output*, so inbound is unaffected — verify explicitly before persisting.
- **Confirm the uid:** `id -u ironclaw` (memory says 994) — use the resolved value/name in rules.
- Scripts live in `~/tool-integrations/` (host ops, like the existing guarded deploys); sudo steps are run by the operator in a real TTY (the `!sudo` prefix no-ops at root checks).
- Repo code changes follow `.claude/rules/*`: no `.unwrap()` in prod, zero clippy warnings, regression test per change, `crate::` imports, strong types.
- OOM-prone box: never run parallel `cargo build`.
- Branch: `feat/inbound-slack-voice`. Commit after every task.

## Private ranges to DROP (destinations)

IPv4: `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `169.254.0.0/16`, `100.64.0.0/10`.
IPv6: `fd7a:115c:a1e0::/48` (tailnet), `fc00::/7` (ULA), `fe80::/10` (link-local).
Exceptions (ACCEPT above the drop): host → loopback only; workers → orchestrator `172.21.0.1:<port>` only.

---

## File Structure

- **Create** `~/tool-integrations/ironclaw-netfilter.nft` — host `nftables` ruleset (uid `ironclaw` output policy).
- **Create** `~/tool-integrations/ironclaw-docker-user.sh` — `DOCKER-USER` worker rules (idempotent insert).
- **Create** `~/tool-integrations/apply-ironclaw-netfilter.sh` — guarded wrapper: snapshot → apply both → smoke → rollback-on-fail.
- **Create** `/etc/systemd/system/ironclaw-netfilter.service` — loads the ruleset at boot (after docker).
- **Modify** `src/orchestrator/job_manager.rs` — `ContainerJobConfig.worker_dns: Vec<String>` (default `["1.1.1.1","8.8.8.8"]`); set `HostConfig.dns`.
- **Delete** (Task 6) `src/sandbox/proxy/`, `src/sandbox/manager.rs`, `src/sandbox/container.rs`, the `ShellTool` sandbox seam.

---

### Task 1: Validation spike — prove the policy reversibly

**No persistent changes. Confirms loopback/internet/DNS survive and LAN/tailnet are blocked, host + worker, before persisting anything.**

- [ ] **Step 1: Snapshot current rulesets**

Run:
```bash
sudo nft list ruleset > /tmp/nft.snapshot.$$ ; sudo iptables-save > /tmp/ipt.snapshot.$$
echo "ironclaw uid: $(id -u ironclaw)"
```
Expected: snapshots written; uid printed (confirm it matches rules below).

- [ ] **Step 2: Apply a TEMPORARY host owner-match table**

Run (uses uid name; adjust if `nft` needs numeric):
```bash
sudo nft -f - <<'EOF'
table inet ironclaw_egress_test {
  chain output {
    type filter hook output priority 0; policy accept;
    meta skuid != ironclaw accept
    oifname "lo" accept
    ip daddr 127.0.0.0/8 accept
    ip6 daddr ::1 accept
    ct state established,related accept
    ip daddr { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16, 100.64.0.0/10 } drop
    ip6 daddr { fd7a:115c:a1e0::/48, fc00::/7, fe80::/10 } drop
  }
}
EOF
```

- [ ] **Step 3: Probe as uid ironclaw**

Run:
```bash
sudo -u ironclaw bash -c '
  echo "internet:"; curl -s -m5 -o /dev/null -w "%{http_code}\n" https://example.com/ || echo FAIL;
  echo "dns:"; getent hosts crates.io >/dev/null && echo OK || echo FAIL;
  echo "ollama(loopback):"; curl -s -m3 -o /dev/null -w "%{http_code}\n" http://127.0.0.1:11434/ || echo FAIL;
  echo "LAN device (should FAIL/timeout):"; curl -s -m3 -o /dev/null -w "%{http_code}\n" http://192.168.1.1/ || echo BLOCKED;
  echo "tailnet peer (should BLOCKED):"; curl -s -m3 -o /dev/null -w "%{http_code}\n" http://100.72.16.52:3001/ || echo BLOCKED;
'
```
Expected: internet `200`, dns `OK`, ollama `200` (or connection but not blocked), LAN `BLOCKED`, tailnet `BLOCKED`. **If internet or dns or ollama fails, the policy is wrong — record and fix before proceeding.**

- [ ] **Step 4: Remove the temporary table**

Run: `sudo nft delete table inet ironclaw_egress_test`
Expected: removed; `sudo -u ironclaw curl https://example.com` works again unrestricted.

- [ ] **Step 5: Record + commit findings**

Append results to the design doc under `## Phase 1 validation (2026-07-15)` (host probe outcomes, confirmed uid, any rule adjustment). Commit:
```bash
git add docs/plans/2026-07-15-egress-lockdown-autonomous-containment-design.md
git commit -m "docs(netfilter): record Phase 1 host owner-match validation results"
```

> **Gate:** proceed only if internet + DNS + loopback survive and LAN + tailnet are blocked as uid ironclaw.

---

### Task 2: Worker public DNS (code)

**Files:** Modify `src/orchestrator/job_manager.rs` — `ContainerJobConfig` + `HostConfig.dns`.

**Interfaces:** Produces `ContainerJobConfig.worker_dns: Vec<String>` (default `["1.1.1.1".into(),"8.8.8.8".into()]`); the create spec sets `HostConfig.dns`.

- [ ] **Step 1: Write the failing test**

In `mod tests` of `src/orchestrator/job_manager.rs`:
```rust
#[test]
fn worker_config_defaults_public_dns() {
    let cfg = ContainerJobConfig::default();
    assert_eq!(cfg.worker_dns, vec!["1.1.1.1".to_string(), "8.8.8.8".to_string()],
        "workers must use a public resolver so DNS rides the allowed internet path, not the blocked LAN forwarder");
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p ironclaw orchestrator::job_manager::tests::worker_config_defaults_public_dns`
Expected: FAIL — field missing.

- [ ] **Step 3: Add the field, default, and wire `HostConfig.dns`**

In `ContainerJobConfig` (struct `:75`) add:
```rust
    /// Public DNS resolvers for workers. The worker network blocks the host's
    /// LAN/tailnet forwarders, so containers must resolve via a public server
    /// reached over the (allowed) internet path.
    pub worker_dns: Vec<String>,
```
In `impl Default` (`:117`): `worker_dns: vec!["1.1.1.1".to_string(), "8.8.8.8".to_string()],`.
In the `HostConfig { .. }` builder (`:552`): add `dns: Some(self.config.worker_dns.clone()),`.

- [ ] **Step 4: Run to verify it passes**

Run: `cargo test -p ironclaw orchestrator::job_manager::tests::worker_config_defaults_public_dns && cargo build -p ironclaw`
Expected: PASS + clean build.

- [ ] **Step 5: Commit**

```bash
git add src/orchestrator/job_manager.rs
git commit -m "feat(netfilter): worker containers use public DNS (LAN forwarder is blocked)"
```

---

### Task 3: Host `nftables` ruleset + guarded apply + systemd

**Files:** `~/tool-integrations/ironclaw-netfilter.nft`, `~/tool-integrations/apply-ironclaw-netfilter.sh`, `/etc/systemd/system/ironclaw-netfilter.service`.

- [ ] **Step 1: Write the ruleset**

`~/tool-integrations/ironclaw-netfilter.nft`:
```
#!/usr/sbin/nft -f
# Host egress owner-match: uid ironclaw may reach loopback + internet, never the
# internal network. Non-ironclaw traffic is untouched. Idempotent (flush first).
table inet ironclaw_egress
delete table inet ironclaw_egress
table inet ironclaw_egress {
  chain output {
    type filter hook output priority 0; policy accept;
    meta skuid != ironclaw accept
    oifname "lo" accept
    ip daddr 127.0.0.0/8 accept
    ip6 daddr ::1 accept
    ct state established,related accept
    ip  daddr { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16, 100.64.0.0/10 } drop
    ip6 daddr { fd7a:115c:a1e0::/48, fc00::/7, fe80::/10 } drop
  }
}
```

- [ ] **Step 2: Write the guarded apply wrapper**

`~/tool-integrations/apply-ironclaw-netfilter.sh` — snapshot → apply nft + DOCKER-USER (Task 4) → smoke → rollback on fail. Smoke = the Task 1 Step 3 probe (internet/dns/ollama OK; LAN/tailnet BLOCKED) run as uid ironclaw, plus a live agent health check (`curl -s -m5 http://100.72.16.52:3001/api/health/deep`). On any smoke failure: `nft delete table inet ironclaw_egress`, restore `iptables-restore < snapshot`, exit non-zero.

- [ ] **Step 3: Systemd unit (boot persistence)**

`/etc/systemd/system/ironclaw-netfilter.service`:
```ini
[Unit]
Description=IronClaw egress network isolation (uid ironclaw + worker containers)
After=docker.service network-online.target
Wants=network-online.target

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/bin/env bash /home/prime/tool-integrations/apply-ironclaw-netfilter.sh
ExecReload=/usr/bin/env bash /home/prime/tool-integrations/apply-ironclaw-netfilter.sh

[Install]
WantedBy=multi-user.target
```

- [ ] **Step 4: Operator applies + verifies (sudo TTY)**

Operator runs:
```bash
sudo bash ~/tool-integrations/apply-ironclaw-netfilter.sh    # snapshots, applies, smokes, rolls back on fail
sudo systemctl enable ironclaw-netfilter.service
sudo -u ironclaw curl -s -m5 -o /dev/null -w 'internet=%{http_code}\n' https://example.com/
sudo -u ironclaw bash -c 'curl -s -m3 http://192.168.1.1/ >/dev/null && echo LAN-REACHABLE-BAD || echo LAN-BLOCKED-GOOD'
```
Expected: apply reports smoke PASS; internet `200`; `LAN-BLOCKED-GOOD`.

- [ ] **Step 5: Commit the scripts**

```bash
git -C ~/tool-integrations add ironclaw-netfilter.nft apply-ironclaw-netfilter.sh 2>/dev/null || true
# (tool-integrations may be its own repo; commit there. The systemd unit lives in /etc, not the repo.)
```

---

### Task 4: `DOCKER-USER` worker rules

**Files:** `~/tool-integrations/ironclaw-docker-user.sh` (invoked by the Task 3 wrapper).

- [ ] **Step 1: Write the idempotent rule installer**

`~/tool-integrations/ironclaw-docker-user.sh`:
```bash
#!/usr/bin/env bash
# Worker egress: 172.21.0.0/16 (ironclaw-jobs) may reach the orchestrator + the
# internet, but not pg/LAN/tailnet/siblings. Idempotent: flush our marks first.
set -euo pipefail
SUBNET=172.21.0.0/16
ORCH=172.21.0.1
# Remove any prior IronClaw rules (match on comment) then reinsert in order.
iptables-save | grep -q 'ironclaw-egress' && \
  iptables-save | grep 'ironclaw-egress' | sed 's/^-A/-D/' | while read -r r; do iptables $r || true; done
# Insert drops first, then the orchestrator ACCEPT last so ACCEPT ends up on top
# (172.21.0.1 is inside 172.16/12 and must win over that drop).
for cidr in 10.0.0.0/8 172.16.0.0/12 192.168.0.0/16 169.254.0.0/16 100.64.0.0/10; do
  iptables -I DOCKER-USER -s "$SUBNET" -d "$cidr" -m comment --comment ironclaw-egress -j DROP
done
iptables -I DOCKER-USER -s "$SUBNET" -d "$ORCH" -m comment --comment ironclaw-egress -j ACCEPT
# Everything else (public internet) falls through DOCKER-USER (RETURN) -> Docker accepts.
```

- [ ] **Step 2: Have the Task 3 wrapper call it**

Ensure `apply-ironclaw-netfilter.sh` invokes `ironclaw-docker-user.sh` after the nft apply and before smoke.

- [ ] **Step 3: Worker smoke (operator, needs the worker image)**

```bash
docker run --rm --network ironclaw-jobs --dns 1.1.1.1 curlimages/curl:latest sh -c "
  echo internet:; curl -s -m5 -o /dev/null -w '%{http_code}\n' https://example.com/ || echo FAIL;
  echo orchestrator:; curl -s -m3 -o /dev/null -w '%{http_code}\n' http://172.21.0.1:50051/ || echo FAIL-OR-EMPTY;
  echo pg-should-block:; curl -s -m3 -o /dev/null -w '%{http_code}\n' http://172.21.0.1:5432/ 2>/dev/null || echo BLOCKED;
  echo LAN-should-block:; curl -s -m3 -o /dev/null -w '%{http_code}\n' http://192.168.1.1/ || echo BLOCKED"
```
Expected: internet `200`; orchestrator reachable (or connection, port-specific); LAN `BLOCKED`. (pg is on `ironclaw-data`/loopback, not this subnet, so a worker never had a route regardless; the LAN block is the key assertion.)

- [ ] **Step 4: Commit**

```bash
git -C ~/tool-integrations add ironclaw-docker-user.sh 2>/dev/null || true
```

---

### Task 5: Live smoke matrix + persist + memory

- [ ] **Step 1: Full matrix (operator)**

Confirm, live: host agent internet ✓ / Ollama ✓ / pg ✓ / LAN ✗ / tailnet ✗; worker internet ✓ / orchestrator ✓ / LAN ✗; agent `/api/health/deep` still `db:ok llm:ok`; a trek/worldmonitor MCP call still reaches its internet API (open-internet check).

- [ ] **Step 2: Confirm no regressions**

Run an actual agent turn that uses playwright/web_fetch to fetch a public URL → succeeds (open internet). Run an agent action that would touch a LAN host → blocked.

- [ ] **Step 3: Write memory**

Add a memory file `ironclaw-network-isolation.md` (uid-ironclaw owner-match + DOCKER-USER worker rules; allow internet+loopback, block private; worker public DNS; scripts in `~/tool-integrations/`; systemd unit `ironclaw-netfilter.service`). Update `MEMORY.md` index.

- [ ] **Step 4: Commit (repo docs only)**

```bash
git add docs/plans/2026-07-15-egress-lockdown-autonomous-containment-design.md
git commit -m "docs(netfilter): Phase 1 live-verified; smoke matrix results"
```

---

### Task 6: Dead-code retirement (proxy + SandboxManager)

**Files:** delete `src/sandbox/proxy/`, `src/sandbox/manager.rs`, `src/sandbox/container.rs`; remove the `ShellTool` sandbox seam; update `src/sandbox/mod.rs`, `CLAUDE.md`, `src/tools/README.md`.

- [ ] **Step 1: Prove dead**

```bash
grep -rnE "SandboxManager|ContainerRunner|NetworkProxyBuilder|HttpProxy|sandbox::proxy" src/ crates/ tests/ --include=*.rs | grep -viE "#\[cfg\(test\)\]|^\s*//"
grep -rn "with_sandbox|execute_sandboxed" src/tools/builtin/shell.rs
```
Expected: only definitions in the to-be-deleted files + their tests; no production consumer (the firewall model uses none of them).

> **Gate:** if a production consumer remains, do NOT delete — note it and stop.

- [ ] **Step 2: Delete + de-register**

Delete the files; remove `mod proxy;`/`mod manager;`/`mod container;` from `src/sandbox/mod.rs`; delete `ShellTool::with_sandbox` + `execute_sandboxed` + now-unused `sandbox`/`sandbox_policy` fields (keep `execute_direct` + env scrubbing). Keep `src/sandbox/config.rs` only if still referenced.

- [ ] **Step 3: Build, clippy, test**

```bash
cargo build -p ironclaw
cargo clippy --all --benches --tests --examples --all-features
cargo test -p ironclaw
```
Expected: clean build, zero warnings, green.

- [ ] **Step 4: Docs**

Update `CLAUDE.md` (`src/sandbox/` tree + "Engine v2 Per-Project Sandbox" note) and `src/tools/README.md`; grep for stale references.

- [ ] **Step 5: Commit**

```bash
git add -A
git commit -m "refactor(sandbox): delete unused proxy + SandboxManager runtime (superseded by network-isolation firewall)"
```

---

## Self-Review

**Goal coverage:**
- Open internet for host agent + all MCP (incl. trek) → Task 3 host policy (allow internet, drop private). ✓
- Open internet for workers → Task 4 (`DOCKER-USER` fall-through). ✓
- Block reach into LAN/tailnet/pg/siblings → Task 3 (host) + Task 4 (workers). ✓
- Localhost tools + DNS unbroken → Task 3 loopback/established accepts + Task 2 worker public DNS; verified Task 1 spike + Task 5 matrix. ✓
- Reversible / no-lockout → guarded wrapper (snapshot/smoke/rollback), owner-match governs output-only. ✓
- Dead-code cleanup → Task 6. ✓

**Placeholder scan:** the guarded wrapper (Task 3 Step 2) is described, not fully written, because it composes the Task 1 probe + Task 4 script + rollback — the implementer assembles those concrete pieces. All rules and probes are concrete.

**Type consistency:** `worker_dns` (Task 2) is the only new repo symbol; used consistently. Firewall CIDRs match §4 of the design across host + worker tasks.

**Deferred (design §11):** interactive fs/exec containment (Phase 3), internet-exfil (accepted residual), LAN-inbound listeners (§10 separate item).
