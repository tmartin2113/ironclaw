# Autonomous Job Containment — Design

**Date:** 2026-07-12
**Status:** Design approved; pending implementation plan
**Related risks:** C1 (autonomous jobs bypass the approval gate), H1 (sandbox-off ⇒ host code-exec via builds), H3 (sandbox egress unenforced), plus a network HIGH (orchestrator API binds `0.0.0.0:50051`) and a network MED (flat default docker bridge). See the 2026-07-12 remaining-risk re-audit.

## Problem

The interactive approval-gate fix (`d910a738`) hardened only the *interactive* dispatcher (`tool_call_needs_approval` in `src/agent/dispatcher.rs`). Autonomous work — background `/job`s and routines dispatched as `full_job` — takes a **different** gate, `ApprovalContext::is_blocked` (`src/tools/tool.rs:67`), which allows an `Always`-tier tool when it is in the autonomous allow-list. `AUTONOMOUS_TOOL_DENYLIST` (`src/tools/autonomy.rs:8`) omits `shell`/`file_write`/`apply_patch`, so a background job can run destructive shell on the host with no approval.

We cannot simply block destructive tools in autonomous contexts: **autonomous jobs must run while the operator is away**, so there is no human to approve. The fix must bound *impact*, not remove the capability.

## Threat model (established with the operator)

- **Injection surface:** indirect prompt injection. The initiating job prompt is operator-authored and trusted; the danger is untrusted content the job *ingests mid-run* (web pages, repos, API responses) steering it toward destructive tool calls.
- **Workload:** broad dev/project work — arbitrary repos, build tools, scripts, network — but **not** host administration (no managing host services/docker/system files). This is the tractable case: the job needs "anything inside a box," not host-level reach.

## Approach (chosen)

Defense in depth. This spec covers **Layer 1 (containment)** only; Layers 2–3 are separate specs.

1. **Containment (this spec):** autonomous jobs execute their tools inside a per-job worker container whose blast radius is a disposable workspace — no host secrets, no host filesystem, no docker socket. A hijacked job's worst case is trashing a throwaway `/workspace`, which is recoverable.
2. **Ingested-content scanner (separate spec, #3):** extend the safety layer to scan fetched content for injection/malcode; lowers probability, adds telemetry. Defense-in-depth on top of containment — never the load-bearing control.
3. **C2 classifier fix (separate spec, #4):** the shell risk classifier is newline/`$()`-blind; a pure correctness bug, fixed regardless of this design.

## What already exists (reused, not built)

- `ContainerJobManager` (`src/orchestrator/job_manager.rs`) — worker container lifecycle; image `ironclaw-worker:latest`; `validate_bind_mount_path` restricts binds to `~/.ironclaw/projects/`.
- `ContainerDelegate` (`src/worker/container.rs`) — runs *inside* the container, executes tools sequentially, calls the orchestrator over HTTP for LLM + credential injection (zero-exposure: raw creds never resident in the container).
- Current worker `HostConfig`: `security_opt: ["no-new-privileges:true"]`, `network_mode: "bridge"`, `extra_hosts: ["host.docker.internal:host-gateway"]`, bind `"<workspace>:/workspace:rw"` — **no docker socket mount**.
- Gating: `container_job_manager` + `prompt_queue` are wired only when `config.sandbox.enabled` (`src/main.rs:874`).
- Egress proxy: `src/sandbox/proxy/` (`allowlist.rs`, `policy.rs`, `http.rs`) — exists, not yet wired to the worker.

So the work is **turn-on + harden + correctly scope + fail-closed**, not build-from-scratch.

## Design

### §1 Execution model
Autonomous work (`/job`, routines → `full_job`) dispatches to `ContainerJobManager` → `ContainerDelegate` (tools run in-container). The **interactive** path is unchanged: host execution with the `Always`-tier approval gate from `d910a738`. Net: containment where there is no human (autonomous), human approval where there is one (interactive).

### §2 Containment guarantees
Already true (assert + regression-test): no docker socket; `no-new-privileges`; **`cap_drop: ["ALL"]` + `cap_add: ["CHOWN"]`** (verified in `job_manager.rs` HostConfig); tmpfs `/tmp`; memory/cpu limits; FS limited to the validated `/workspace`; per-job creds injected via the orchestrator, never resident.

Add:
- A **dedicated docker network** for the worker (currently `network_mode: "bridge"`) so it cannot reach `pg:5432` or neighbor containers on the default bridge.

Fix (folds in the network HIGH + MED):
- Rebind the orchestrator API from `0.0.0.0:50051` to the **docker-bridge gateway IP** (`src/orchestrator/api.rs:160-163`). The worker still reaches it via `host.docker.internal` (host-gateway = bridge IP); the LAN cannot reach the credential-injection endpoint.

Egress (**decision:** logged, no strict allowlist):
- Wire `src/sandbox/proxy` in **log + no-credential-injection** mode. The operator fetches arbitrary content by design, so a strict domain allowlist is impractical. Because the box holds no host secrets, unrestricted egress can exfil only the workspace + content the job itself pulled — acceptable, and now logged/visible. A tighter allowlist remains a later option.

### §3 Fail-closed (hard invariant)
If the container path is unavailable (Docker down, image missing, create fails), an autonomous job that needs shell/FS **must not fall back to host execution**. It parks the action and notifies the operator (Slack/DM). **Decision:** park-and-notify, never host fallback. Silent host fallback would re-open C1; this invariant has its own test.

### §4 Toggle scoping
Enabling autonomous containment must not break the interactive host path. Today `sandbox.enabled` is a global flag that also gates interactive local-tool registration (`allow_local_tools || !sandbox.enabled` in `src/app.rs:687,1117`). Design decision: drive autonomous containment off the **job-dispatch path** (container manager present) rather than flipping global interactive behavior, so interactive keeps working unchanged. Exact flag wiring to be confirmed in the plan (candidate: a dedicated `agent.autonomous_sandbox` setting independent of the interactive `sandbox.enabled` guard).

### §5 Error handling & observability
- Container create/exec failures surface as parked actions with an operator notification, not silent drops (mirrors `.claude/rules/error-handling.md` fail-loud).
- Egress and every in-container tool call are logged/streamed to the orchestrator event pipeline (existing) for after-the-fact review.

## Testing
- **Unit:** dispatch routing (autonomous → container, interactive → host); fail-closed (container-unavailable → park+notify, never host); toggle scoping (interactive tool registration unaffected when autonomous containment is on).
- **Integration (OOM-gated):** a job running `rm -rf /` inside the container harms only `/workspace`, host untouched; worker cannot reach `pg`/Ollama/`.env`; orchestrator API unreachable from a non-bridge address.

## Out of scope
- Ingested-content scanner (#3) — separate spec.
- C2 shell-classifier fix (#4) — separate spec, do independently.
- Deferred-approval for genuine host-level actions — the operator scoped autonomous work to non-host-admin (d2), so this is a backstop, not a flow.

## Open items for the plan
- Confirm the exact autonomous → container dispatch wiring and whether a new `agent.autonomous_sandbox` flag (independent of interactive `sandbox.enabled`) is the cleanest scope.
- Confirm `ironclaw-worker:latest` image build + availability on the prime box.
- Decide the dedicated-network name and migration for the existing IronClaw containers.
