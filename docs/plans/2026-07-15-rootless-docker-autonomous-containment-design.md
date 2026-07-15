# Rootless Container Engine for Autonomous Containment — Design

**Date:** 2026-07-15
**Branch:** `feat/inbound-slack-voice`
**Status:** Design — engine chosen: **Podman rootless**
**Unblocks:** Phase 2 (autonomous containment) of the network-isolation work.

## 0. Engine decision — Podman rootless (not rootless Docker)

This box runs **Ubuntu's `docker.io`** (no rootless daemon scripts) and Docker's `docker-ce-rootless-extras` isn't in its repos; adding Docker's official repo would risk the live root Docker daemon (pg/owui/MCP containers). **Podman 4.9.3 is in Ubuntu's repos**, rootless-native, and exposes a **Docker-compatible API socket** — so the orchestrator connects via `DOCKER_HOST` with **no code change**, with the *same* security (user-ns, no host-root escape) and *same* egress inheritance (Podman rootless also uses `slirp4netns` → worker traffic is uid-`ironclaw`). It does **not** touch the live root Docker. Everywhere below, "rootless Docker" ⇒ **Podman rootless**; deltas: socket `unix:///run/user/994/podman/podman.sock` (via `podman system service`); image load `docker save | podman load`; **new bring-up gate G0 — Docker-API compatibility** (`bollard` create/start/wait/logs + the hardened HostConfig against Podman's socket).

## 1. Problem

Phase 2 activation (flip `autonomous_sandbox=true`) failed: the agent runs as uid `ironclaw` (994), which is **deliberately not in the `docker` group** (`docker.sock` is `root:docker 660`). So the orchestrator's Docker detection fails at startup, the orchestrator never starts, and `should_containerize_autonomous(true, has_manager=false)` **parks autonomous jobs fail-closed** — worse than the C1 baseline. Reverted to `sandbox.enabled=false`.

**The tension:** autonomous *containment* needs the orchestrator to spawn worker containers → needs Docker access. But Docker socket access is **root-equivalent** (a caller can start a privileged container that mounts `/`). Adding `ironclaw` to the `docker` group would hand a prompt-injected agent a host-root escape — strictly worse than the gap being closed. Since the orchestrator and the agent's shell share the uid, "orchestrator gets Docker" cannot be separated from "agent shell gets Docker" at the group level.

## 2. Goal

Let the orchestrator spawn hardened worker containers **without** granting host-root-equivalent access — so a compromised agent that reaches the Docker API still cannot escape to host root. Then Phase 2 (contained + network-isolated autonomous jobs) can be activated safely.

## 3. Approach — rootless Docker for `ironclaw`

Run a **rootless Docker daemon owned by `ironclaw`**, separate from the host's root Docker. Containers run inside a **user namespace**: "root" in a rootless container maps to an unprivileged `ironclaw` subuid on the host, and the daemon cannot perform privileged host operations. Even if the agent gains full access to *this* Docker API, the blast radius is the `ironclaw` user, not host root. The host's root Docker (running pg, owui, the MCP/data containers) is untouched.

Chosen over the alternatives: a socket-proxy would need body/spec-level validation (the common endpoint-filtering proxies can't reject a `privileged` create), and sysbox still leaves the agent able to run non-sysbox containers. Rootless gives true privilege separation via the kernel, which is on this box (`unprivileged_userns` enabled, Docker 29.1.3).

## 4. Architecture

### 4.1 Rootless daemon
- A rootless `dockerd` runs as `ironclaw` via `dockerd-rootless-setuptool.sh install`, managed by the `ironclaw` **user systemd instance** (requires `loginctl enable-linger ironclaw` so it runs without an interactive login).
- API socket: `unix:///run/user/994/docker.sock`. Data root: `/home/ironclaw/.local/share/docker` (separate image/container store from root Docker).
- Requires: `/etc/subuid` + `/etc/subgid` ranges for `ironclaw`; packages `uidmap` (`newuidmap`/`newgidmap`), `slirp4netns`, `fuse-overlayfs`, and `docker-ce-rootless-extras` (`dockerd-rootless.sh`).

### 4.2 Orchestrator wiring (no code change)
- `connect_docker()` already honors `DOCKER_HOST` (and falls back to user/rootless socket paths). Set `DOCKER_HOST=unix:///run/user/994/docker.sock` + `XDG_RUNTIME_DIR=/run/user/994` in the `ironclaw.service` env (drop-in). The orchestrator then talks to the rootless daemon.
- The hardened worker spec (`cap_drop:ALL`, `no-new-privileges`, non-root 1000:1000, `/workspace` bind validated under `~/.ironclaw/projects`, `/tmp` tmpfs) is unchanged — and is now *inside* the user namespace, so its "non-root 1000" is doubly unprivileged.

### 4.3 Worker image
- The `ironclaw-worker:latest` image lives in the **root** Docker store; the rootless daemon has its own store. Transfer once: `docker save ironclaw-worker:latest | (rootless) docker load`. (Rebuild-in-rootless is the fallback.)

### 4.4 Networking — egress isolation likely inherited
- Rootless Docker uses **`slirp4netns`** for container networking: worker outbound traffic is forwarded by a process running **as uid `ironclaw`**, so at the host it appears as `ironclaw`-owned packets → **already governed by the Phase 1 host `nftables` owner-match** (internet allowed, internal LAN/tailnet blocked). If confirmed, worker egress isolation comes *for free* and the `DOCKER-USER` rules (which don't apply to rootless's user-mode net) are moot for this path.
- `worker_dns` (`1.1.1.1`/`8.8.8.8`, already shipped) still applies — workers resolve over the allowed internet path.
- **Worker → orchestrator:** under rootless/slirp, the host is reached via slirp's gateway (not `172.17.0.1`). `host.docker.internal` mapping differs; the worker's `IRONCLAW_ORCHESTRATOR_URL` must resolve to the rootless host gateway. This is the main integration unknown — verify reachability at bring-up; may need the orchestrator to bind an address reachable from the slirp net, or an env override of the worker's orchestrator URL.

## 5. Security properties
- Container-root ↔ unprivileged host `ironclaw` subuid (user-ns). No privileged host ops, no `--privileged` escape to host root, no access to the **root** `docker.sock`.
- Agent shell (uid `ironclaw`) reaching the *rootless* Docker API can still only spawn user-namespaced containers — blast radius = the `ironclaw` user, not host root. (Follow-up hardening: restrict even that, but it is no longer a host-root escape.)
- Egress isolation inherited from the Phase 1 host firewall (§4.4, to verify).
- Root Docker + its containers (pg/owui/etc.) untouched and still `root:docker`-gated.

## 6. Setup sequence (all reversible, sudo-gated; detailed in the plan)
1. Install packages (`uidmap slirp4netns fuse-overlayfs docker-ce-rootless-extras`).
2. Add `subuid`/`subgid` ranges for `ironclaw`; `loginctl enable-linger ironclaw`.
3. `dockerd-rootless-setuptool.sh install` as `ironclaw` → user `docker.service` + socket.
4. Load the worker image into the rootless store.
5. `ironclaw.service` drop-in: `DOCKER_HOST` + `XDG_RUNTIME_DIR` (and re-add the Phase 2 flags `ALLOW_LOCAL_TOOLS=true` + `AUTONOMOUS_SANDBOX=true`); `sandbox.enabled=true`.
6. Restart; verify orchestrator up (listener), a real autonomous job → rootless worker → completion, containment probe, egress probe (internal blocked / internet ok via the inherited firewall).

## 7. Reversibility
Rootless is **additive** — a separate daemon + store, root Docker untouched. Revert = stop the `ironclaw` user `docker.service`, unset `DOCKER_HOST`, revert `sandbox.enabled`/flags, restart. No change to the host's root Docker or existing containers.

## 8. Bring-up verification gates
- **G1 — slirp uid attribution:** a rootless worker's `curl` to a LAN host is BLOCKED and to the internet is ALLOWED under the existing host firewall (confirms egress inheritance). If NOT attributed to uid `ironclaw`, add explicit rootless-net egress rules (fallback).
- **G2 — worker→orchestrator reachability** under rootless networking.
- **G3 — end-to-end:** dispatch an autonomous job; it runs in a rootless worker and completes; host FS / master-key / root-socket invisible.

## 9. Risks
- **Rootless networking integration (G2)** — the main unknown; worker→orchestrator URL/bind may need adjustment.
- **Performance/overlay:** `fuse-overlayfs` is slower than native overlay2; acceptable for background jobs. Memory pressure on the OOM-prone box — watch during a real job.
- **User-systemd-under-linger** quirks (XDG_RUNTIME_DIR availability for a non-login user).
- **Image drift:** the rootless store must be kept in sync when the worker image is rebuilt (re-`save|load`).

## 10. Out of scope
- Replacing the host's root Docker (pg/owui/etc. stay on it).
- Further restricting the agent's access to the *rootless* API (blast radius already reduced to non-root; a later hardening).
- Phase 3 (interactive fs/exec containment).
