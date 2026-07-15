# Podman Rootless Autonomous Containment (Phase 2) — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans. Steps use checkbox (`- [ ]`). Most steps are sudo-gated host ops the operator runs; the assistant verifies via output files.

**Goal:** Run autonomous jobs in hardened, network-isolated **Podman-rootless** worker containers (user-namespaced — no host-root escape), so `autonomous_sandbox=true` containerizes instead of parking.

**Architecture:** A rootless Podman socket owned by `ironclaw` exposes a Docker-compatible API; the orchestrator connects via `DOCKER_HOST` (no code change). Worker egress rides `slirp4netns` as uid-`ironclaw` traffic → governed by the Phase 1 host firewall. The live root `docker.io` (pg/owui/MCP) is untouched.

**Tech Stack:** Podman 4.9.3 (rootless), `slirp4netns`, `uidmap`, `fuse-overlayfs`, systemd user instance (linger), bollard (unchanged).

## Global Constraints
- **Additive + reversible:** never modify the root `docker.io` daemon or its containers. Every task has a revert.
- Sudo needs a password (operator runs privileged steps in a real TTY, no `!` prefix); assistant reads results from `scratchpad/*.out`.
- `ironclaw` = uid **994**, home `/home/ironclaw`, `XDG_RUNTIME_DIR=/run/user/994`.
- Pick subuid/subgid range **200000:65536** (prime uses 100000–165535; no overlap).
- Two hard gates before activation: **G0** (Podman Docker-API compat) and **G2** (worker→orchestrator reachability). If either fails, STOP and reassess — do not flip `autonomous_sandbox`.
- OOM-prone box: no parallel heavy work; watch RAM during a real job.

---

### Task 1: Install rootless toolchain + user-namespace ranges + linger

- [ ] **Step 1: Install packages (operator)**
```bash
sudo apt-get update && sudo apt-get install -y podman uidmap slirp4netns fuse-overlayfs 2>&1 | tail -5 | tee /tmp/claude-1000/-home-prime/85b3613a-10b6-4809-ac94-00604233f406/scratchpad/p2-install.out
command -v newuidmap slirp4netns podman >> /tmp/claude-1000/-home-prime/85b3613a-10b6-4809-ac94-00604233f406/scratchpad/p2-install.out
```
Expected: podman/newuidmap/slirp4netns resolve.

- [ ] **Step 2: Add subuid/subgid + linger (operator, single sudo)**
```bash
sudo sh -c 'grep -q "^ironclaw:" /etc/subuid || echo "ironclaw:200000:65536" >> /etc/subuid; grep -q "^ironclaw:" /etc/subgid || echo "ironclaw:200000:65536" >> /etc/subgid; loginctl enable-linger ironclaw; echo "--- subuid ---"; grep ironclaw /etc/subuid /etc/subgid; echo "--- linger ---"; loginctl show-user ironclaw -p Linger' 2>&1 | tee /tmp/claude-1000/-home-prime/85b3613a-10b6-4809-ac94-00604233f406/scratchpad/p2-userns.out
```
Expected: `ironclaw:200000:65536` in both files; `Linger=yes`; `/run/user/994` now exists.

- [ ] **Step 3: (assistant) verify** the two out-files show the ranges + linger. **Revert if needed:** remove the `ironclaw:` lines from /etc/subuid|subgid, `loginctl disable-linger ironclaw`.

---

### Task 2 (GATE G0): Podman socket + Docker-API compatibility

- [ ] **Step 1: Start the rootless Podman API socket as ironclaw (operator)**
```bash
sudo -u ironclaw env XDG_RUNTIME_DIR=/run/user/994 systemctl --user enable --now podman.socket 2>&1 | tee /tmp/claude-1000/-home-prime/85b3613a-10b6-4809-ac94-00604233f406/scratchpad/p2-sock.out
ls -la /run/user/994/podman/podman.sock 2>&1 | tee -a /tmp/claude-1000/-home-prime/85b3613a-10b6-4809-ac94-00604233f406/scratchpad/p2-sock.out
```
Expected: socket exists at `/run/user/994/podman/podman.sock`.

- [ ] **Step 2: Load the worker image into the rootless Podman store (operator)**
```bash
docker save ironclaw-worker:latest -o /tmp/ironclaw-worker.tar && chmod 644 /tmp/ironclaw-worker.tar
sudo -u ironclaw env XDG_RUNTIME_DIR=/run/user/994 podman load -i /tmp/ironclaw-worker.tar 2>&1 | tail -3 | tee /tmp/claude-1000/-home-prime/85b3613a-10b6-4809-ac94-00604233f406/scratchpad/p2-imgload.out
sudo -u ironclaw env XDG_RUNTIME_DIR=/run/user/994 podman images ironclaw-worker:latest >> /tmp/claude-1000/-home-prime/85b3613a-10b6-4809-ac94-00604233f406/scratchpad/p2-imgload.out
rm -f /tmp/ironclaw-worker.tar
```
Expected: `ironclaw-worker:latest` present in podman.

- [ ] **Step 3: GATE G0 — drive the Docker API through bollard's path (operator)**

Point the Docker CLI (a bollard-equivalent Docker-API client) at the Podman socket and run the hardened worker spec:
```bash
sudo -u ironclaw env XDG_RUNTIME_DIR=/run/user/994 DOCKER_HOST=unix:///run/user/994/podman/podman.sock sh -c '
  echo "== api version =="; docker version --format "{{.Server.Version}}" 2>&1
  echo "== hardened create/run =="; docker run --rm \
    --cap-drop ALL --cap-add CHOWN --security-opt no-new-privileges \
    --user 1000:1000 --tmpfs /tmp:size=64M --dns 1.1.1.1 \
    ironclaw-worker:latest sh -c "id; echo containment-ok" 2>&1
' 2>&1 | tee /tmp/claude-1000/-home-prime/85b3613a-10b6-4809-ac94-00604233f406/scratchpad/p2-g0.out
```
Expected: server version prints (Podman via Docker API); the hardened container runs and prints `containment-ok`.

> **GATE:** if `docker version`/`docker run` fail against the Podman socket, the Docker-API path is incompatible → STOP and reassess (fall back to rootless Docker via Docker's repo, or adapt). Do not proceed to activation.

- [ ] **Step 4: (assistant) verify G0 green.** **Revert:** `systemctl --user disable --now podman.socket` (as ironclaw); `podman rmi ironclaw-worker:latest`.

---

### Task 3 (GATE G1): Egress inheritance + containment probe

- [ ] **Step 1: Prove worker egress is governed by the Phase 1 host firewall (operator)**
```bash
sudo -u ironclaw env XDG_RUNTIME_DIR=/run/user/994 DOCKER_HOST=unix:///run/user/994/podman/podman.sock sh -c '
  docker run --rm --dns 1.1.1.1 ironclaw-worker:latest sh -c "
    echo internet:;  curl -s -m6 -o /dev/null -w \"%{http_code}\n\" https://example.com/ || echo FAIL
    echo LAN:;       curl -s -m4 -o /dev/null -w \"%{http_code}\n\" http://192.168.1.1/ && echo REACHABLE-BAD || echo BLOCKED-GOOD
    echo host-fs:;   ls /host 2>/dev/null && echo HOST-VISIBLE-BAD || echo host-invisible-good
  "' 2>&1 | tee /tmp/claude-1000/-home-prime/85b3613a-10b6-4809-ac94-00604233f406/scratchpad/p2-g1.out
```
Expected: internet `200`, LAN `BLOCKED-GOOD` (proves slirp traffic is uid-`ironclaw` → host firewall applies), host-fs `host-invisible-good`.

> **GATE G1:** if LAN is REACHABLE from the worker, slirp egress is NOT uid-attributed as expected → add explicit rootless-network egress rules before activation (fallback; note in the design doc).

- [ ] **Step 2: (assistant) verify G1.** No revert needed (`--rm` containers).

---

### Task 4 (GATE G2): Wire the orchestrator + worker→orchestrator reachability

- [ ] **Step 1: Point the orchestrator at Podman + re-apply Phase 2 flags (operator, single sudo)**

Write the drop-in (assistant provides `~/tool-integrations/podman-phase2.conf`), then:
```bash
sudo sh -c 'cp /home/prime/tool-integrations/podman-phase2.conf /etc/systemd/system/ironclaw.service.d/ && systemctl daemon-reload && echo installed' | tee /tmp/claude-1000/-home-prime/85b3613a-10b6-4809-ac94-00604233f406/scratchpad/p2-dropin.out
sudo -u ironclaw bash -c 'set -a; . /home/ironclaw/.ironclaw/.env 2>/dev/null; set +a; ironclaw config set sandbox.enabled true 2>&1 | tail -1'
```
Drop-in contents (`Environment=` lines): `DOCKER_HOST=unix:///run/user/994/podman/podman.sock`, `XDG_RUNTIME_DIR=/run/user/994`, `ALLOW_LOCAL_TOOLS=true`, `AUTONOMOUS_SANDBOX=true`.

- [ ] **Step 2: Restart + confirm the orchestrator starts (operator)**
```bash
sudo systemctl restart ironclaw && sleep 6 && sudo -u ironclaw env XDG_RUNTIME_DIR=/run/user/994 DOCKER_HOST=unix:///run/user/994/podman/podman.sock true
ss -tln | grep -E ':50051' || echo '(no :50051 — orchestrator may bind a bridge IP; confirm via journal/job)'
curl -s -m6 http://100.72.16.52:3001/api/health/deep 2>&1 | tee /tmp/claude-1000/-home-prime/85b3613a-10b6-4809-ac94-00604233f406/scratchpad/p2-orch.out
```
Expected: agent healthy; orchestrator now constructed (Docker detection succeeds via the Podman socket).

- [ ] **Step 2b: GATE G2 — worker→orchestrator reachability**

Reuse the design's slirp-gateway question: run a worker that curls the orchestrator via `host.docker.internal`/`host.containers.internal` and the slirp gateway, to find the address that reaches it:
```bash
sudo -u ironclaw env XDG_RUNTIME_DIR=/run/user/994 DOCKER_HOST=unix:///run/user/994/podman/podman.sock sh -c '
  docker run --rm --add-host host.docker.internal:host-gateway ironclaw-worker:latest sh -c "
    for t in host.docker.internal host.containers.internal 10.0.2.2; do
      printf \"%s -> \" \$t; curl -s -m4 -o /dev/null -w \"%{http_code}\n\" http://\$t:50051/ 2>/dev/null || echo unreachable
    done"' 2>&1 | tee /tmp/claude-1000/-home-prime/85b3613a-10b6-4809-ac94-00604233f406/scratchpad/p2-g2.out
```
Expected: at least one target returns a response (even 404/000-with-connection). If none connect, the orchestrator's bind address / the worker's `IRONCLAW_ORCHESTRATOR_URL` must be adjusted for rootless (env override if available, else a small code change to bind an address reachable from slirp — this becomes a follow-up task before activation completes).

> **GATE G2:** activation is only "done" once a worker can reach the orchestrator. If this step fails, resolve the bind/URL before Task 5.

- [ ] **Step 3: (assistant) verify G2.** **Revert path (if pausing):** remove the drop-in, `config set sandbox.enabled false`, restart (same as the Phase 2 revert already proven).

---

### Task 5 (GATE G3): End-to-end autonomous job → Podman worker

- [ ] **Step 1: Dispatch a real autonomous job (operator, via the agent)**

Ask the agent (OWUI/DM) to run a background job that does host-effect work, e.g. *"run a background job that runs `uname -a` and `cat /etc/os-release` and reports the output."* While it runs:
```bash
watch -n1 "sudo -u ironclaw env XDG_RUNTIME_DIR=/run/user/994 podman ps --format '{{.Names}} {{.Status}} {{.Image}}'"
```
Expected: an `ironclaw-worker` container appears, runs, exits; the job **completes** (not parked/failed) and returns the command output to the agent.

- [ ] **Step 2: Containment + egress probes on the live path (assistant reads operator output)**
Confirm from the job/logs: the worker could NOT read host FS / master-key / the root `docker.sock`; internet worked; a LAN target was blocked.

> **GATE G3:** a real autonomous job runs contained end-to-end. This is the definition of Phase 2 done.

---

### Task 6: Persist, harden the Podman service, memory + report card

- [ ] **Step 1: Confirm the Podman socket auto-starts on boot** (it's a linger-enabled user unit; verify after a `systemctl --user` check). Document the dependency (ironclaw user `podman.socket` must be up before autonomous jobs).
- [ ] **Step 2: Update memory** ([[ironclaw-network-isolation]] Phase 2 → DONE; engine=Podman rootless; socket path; gates G0–G3 results; any bind/URL adjustment).
- [ ] **Step 3: Update the report card** artifact (autonomous containment ACTIVE; the docker-access blocker + Podman resolution).
- [ ] **Step 4: (optional follow-up)** restrict the agent shell's access to the Podman socket (blast radius is already non-root, but tightening it is a later hardening).

---

## Self-Review
- **Goal coverage:** rootless engine (Podman) → Task 1–2; egress inheritance → Task 3 (G1); orchestrator wiring no-code → Task 4; e2e contained job → Task 5 (G3). ✓
- **Gates:** G0 (API compat) Task 2, G1 (egress) Task 3, G2 (reachability) Task 4, G3 (e2e) Task 5 — each a hard STOP if failed. ✓
- **Reversibility:** every task lists a revert; root Docker never touched. ✓
- **Known unknowns surfaced:** G0 Docker-API compat and G2 slirp reachability are the two real risks, validated before the irreversible-feeling activation (which is itself reversible). ✓
- **Deferred:** tightening the agent's own access to the Podman API (§10 design); Phase 3 interactive containment.
