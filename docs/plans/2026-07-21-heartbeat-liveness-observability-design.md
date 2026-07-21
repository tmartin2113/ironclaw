# Heartbeat Liveness Observability — Design

**Date:** 2026-07-21
**Status:** Design (approved)
**Scope:** Make the agent's background liveness legible and alert when it stops.

## Problem

The 2026-07-19 stack audit found the agent's background work is "journal-silent —
you can't tell idle from broken without DB spelunking." Investigation confirmed
it is worse than silent:

- The `Observer` trait (`src/observability/`) with its rich event/metric enum is
  **dead scaffolding** — `record_event`/`record_metric` are called **zero times**
  anywhere in the tree. Only `log`/`noop`/`multi` backends exist and nothing feeds
  them.
- The `heartbeat_state` table exists with exactly the right columns (`last_run`,
  `next_run`, `interval_seconds`, `enabled`, `consecutive_failures`) but is
  **never written** — the heartbeat persists conversations/messages, not liveness.
- Live DB inspection (2026-07-21): **zero** heartbeat conversations and **zero**
  `llm_calls` with `purpose='heartbeat'` have ever existed, despite the startup
  banner advertising `heartbeat:30m`. The heartbeat appears to never execute or
  leave any trace. The blind spot is total: you cannot tell the heartbeat is
  (apparently) dead because nothing observes it.

There is therefore no readable liveness truth to watch. It must be created before
it can be alerted on. A pure host-side watchdog on existing DB byproducts is not
viable — the only fresh activity (`chat` llm_calls) proves chat works, not that
background/heartbeat health is fine.

## Goal (scoped)

Answer one question reliably, by alert: **is the agent's background work alive, or
stuck?** Specifically detect and page (Slack, via the existing `notify.sh`):

- heartbeat stopped ticking,
- heartbeat failing repeatedly,
- a background job wedged,
- the service down / restart-looping, or the gateway unhealthy.

Explicitly **out of scope** (the "trends" option, not chosen): token-spend,
tool-latency/error-rate metrics, dashboards, distributed tracing.

## Architecture — two components, clean seam

### Component 1 — Liveness emission (binary; `src/agent/heartbeat.rs` + DB store)

On each heartbeat tick, upsert the `heartbeat_state` row keyed by
`(agent_id, user_id)`:

- `last_run = now`, `next_run = now + interval`, `interval_seconds`, `enabled = true`,
- `consecutive_failures`: increment when a tick errors, reset to 0 on success.

Add one method to the owning store sub-trait (dual-backend mandatory —
PostgreSQL + libSQL impls, per `.claude/rules/database.md`):

```rust
async fn upsert_heartbeat_state(&self, state: &HeartbeatLiveness) -> Result<(), DatabaseError>;
```

`HeartbeatLiveness { agent_id, user_id, last_run, next_run, interval_seconds,
enabled, consecutive_failures }`. Also emit one `debug!` line per tick (never
`info!` — REPL corruption rule).

**First implementation step is a bounded verification that the heartbeat loop
actually fires** (spawn site, config gate, tick cadence). Two outcomes:

- It runs but never persisted → this change makes it observable. Done.
- It genuinely never runs → that is the real bug; fixing the scheduler is then in
  scope, because "liveness emission" is meaningless if the loop is dead. The design
  surfaces this either way.

### Component 2 — Host-side dead-man watchdog (no binary; `~/tool-integrations/`)

`ironclaw-liveness-check.sh`, run as `prime` on a systemd timer (~15 min, with a
post-boot grace so a fresh boot never false-fires). Reads state read-only via
`docker exec ironclaw-pg` (same technique as the backup scripts; SELECT only) and
alerts through `notify.sh` (component `liveness`). Checks:

| Check | Condition | Source |
|---|---|---|
| heartbeat stale | `now - last_run > 2 × interval_seconds` (after grace) | `heartbeat_state` |
| heartbeat failing | `consecutive_failures >= 3` | `heartbeat_state` |
| job wedged | `status='in_progress' AND started_at < now - 2h`, or `status='stuck'` | `agent_jobs` |
| service down | `systemctl is-active ironclaw` != active, or `NRestarts` climbing | systemd |
| gateway unhealthy | `/api/health/deep` not `status:healthy` | curl loopback/tailnet |

**Edge-triggered alerting** (design decision): a small state file
(`state/liveness.state`) records each check's last-known good/bad. Alert once on a
good→bad transition and once ("all-clear") on bad→good. This avoids re-paging every
15 min during an ongoing outage while still signalling recovery.

Packaged in the existing `install-nightly-timers.sh` sibling style: a service +
timer written by a small sudo installer, `WantedBy=timers.target`, logs to
`logs/liveness-check.cron.log`.

## Data flow

```
heartbeat tick ──upsert──▶ heartbeat_state (PG)
                                   │
agent_jobs (already written) ──────┤
systemd / gateway health ──────────┤
                                   ▼
        ironclaw-liveness-check.sh (timer, ~15m)
                                   │  edge-triggered
                                   ▼
                            notify.sh ──▶ Slack
```

## Error handling

- Watchdog always `exit 0` — the alert is the product, not the exit code.
- DB unreachable from the watchdog is itself an alert (agent DB down is a real
  problem), distinct from "heartbeat stale".
- Post-boot grace (e.g. 10 min) on the staleness checks so a cold boot doesn't page.
- Emission upsert failures are `debug!`-logged and swallowed — a liveness-write
  failure must never break a heartbeat tick (fail-open; the watchdog will notice
  the resulting staleness).

## Testing

- Unit: `upsert_heartbeat_state` round-trip on **both** backends (mirror the KG
  cross-backend contract test); insert → read back → update → confirm
  `consecutive_failures` increments/resets.
- Watchdog: a `--dry-run` / injected-values path exercising each branch
  (stale / failing / wedged / down / unhealthy / all-healthy) without a real
  outage; assert the correct `notify.sh` category fires and edge-triggering
  suppresses duplicates.

## Deployment

- Binary: guarded `deploy-ironclaw-binary.sh` (one sudo), same path as the KG
  deploy. Migration: none — `heartbeat_state` already exists in both schemas.
- Watchdog: `sudo bash install-ironclaw-liveness-timer.sh`.
- Verify: after deploy, confirm `heartbeat_state` gains a row within one interval
  (proves the heartbeat runs); force a stale condition in dry-run to confirm the
  Slack path.

## Rollback

- Binary: guarded deploy keeps the prior snapshot; auto-rollback on unhealthy.
- Watchdog: `systemctl disable --now ironclaw-liveness-check.timer`.
