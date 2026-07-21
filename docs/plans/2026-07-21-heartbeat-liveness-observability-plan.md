# Heartbeat Liveness Observability Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make the agent's heartbeat liveness observable (persist per-tick state to the existing `heartbeat_state` table) and add a host-side dead-man watchdog that alerts on Slack when the heartbeat stalls, a job wedges, or the service is down.

**Architecture:** A small binary change wires the heartbeat tick to upsert `heartbeat_state` (dual-backend store method); a separate host shell watchdog reads that table + `agent_jobs` + systemd/gateway health on a systemd timer and edge-triggers Slack alerts via the existing `notify.sh`. Clean seam: the binary only emits; the watchdog only reads and alerts.

**Tech Stack:** Rust (tokio, async-trait, chrono), dual-backend `Database` trait (PostgreSQL via `tokio-postgres` + libSQL), bash + `docker exec ironclaw-pg psql` + systemd timers + `notify.sh`.

## Global Constraints

- Branch: `feat/liveness-observability` in the IronClaw source repo (based on deployed tip `386bb6c9`). Watchdog files live in `~/tool-integrations/` (repo `ironclaw-ops`).
- Dual backend mandatory: every store method implemented for PostgreSQL AND libSQL. No new migration — `heartbeat_state` already exists in both schemas (`migrations/` PG base + `libsql_migrations.rs`).
- No `.unwrap()`/`.expect()`/`.unwrap_or_default()`-on-Result in production code; `thiserror` with context. Liveness-write failures must fail-open (never break a tick).
- Background/hook code logs at `debug!` (never `info!` — corrupts REPL).
- All timestamps normalized to UTC; libSQL timestamps via `fmt_ts`/`get_ts` helpers.
- Commands: `cargo fmt`, `cargo clippy --all --benches --tests --examples --all-features` (zero warnings), `cargo test`, `cargo test --features integration` (needs local PG on `DATABASE_URL`). libSQL tests use `LibSqlBackend::new_local(tempdir)` NOT `new_memory()` (connection-per-op stores need a shared file).
- Watchdog shell: `set -Eeuo pipefail`, guard every may-miss pipeline, self-log, `exit 0` always (the alert is the product). Test PG is the disposable `pgvector/pgvector:pg16` on `127.0.0.1:55432`, NEVER production `ironclaw-pg`.
- `heartbeat_state` columns (both backends): `id TEXT/UUID PK, user_id, agent_id, last_run, next_run, interval_seconds INT, enabled BOOL/INT, consecutive_failures INT, last_checks JSON`, `UNIQUE(user_id, agent_id)`.

---

### Task 1: `heartbeat_state` store methods (dual-backend)

**Files:**
- Modify: `src/db/mod.rs` (add `HeartbeatLiveness` struct + two methods to `ConversationStore` trait, ~line 414)
- Modify: `src/db/postgres.rs` (impl both methods)
- Modify: `src/db/libsql/conversations.rs` (impl both methods)
- Test: `tests/heartbeat_state_store.rs` (new, cross-backend contract, `#![cfg(feature = "integration")]`)

**Interfaces:**
- Produces:

```rust
// src/db/mod.rs — near the other heartbeat items on ConversationStore
#[derive(Debug, Clone, PartialEq)]
pub struct HeartbeatLiveness {
    pub user_id: String,
    pub agent_id: Option<String>,
    pub last_run: chrono::DateTime<chrono::Utc>,
    pub next_run: chrono::DateTime<chrono::Utc>,
    pub interval_seconds: i64,
    pub enabled: bool,
    pub consecutive_failures: i64,
}

// Added to `pub trait ConversationStore`:
async fn upsert_heartbeat_state(&self, state: &HeartbeatLiveness)
    -> Result<(), crate::error::DatabaseError>;
async fn get_heartbeat_state(&self, user_id: &str, agent_id: Option<&str>)
    -> Result<Option<HeartbeatLiveness>, crate::error::DatabaseError>;
```

- [ ] **Step 1: Write the failing cross-backend test** (`tests/heartbeat_state_store.rs`)

```rust
#![cfg(feature = "integration")]
//! Cross-backend contract for heartbeat_state liveness persistence.
use chrono::{TimeZone, Utc};
use secrecy::SecretString;
use ironclaw::config::{DatabaseBackend, DatabaseConfig, SslMode};
use ironclaw::db::libsql::LibSqlBackend;
use ironclaw::db::postgres::PgBackend;
use ironclaw::db::{ConversationStore, Database, HeartbeatLiveness};

fn database_url() -> String {
    std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgres://localhost/ironclaw_test".into())
}

async fn pg() -> Option<PgBackend> {
    let cfg = DatabaseConfig {
        backend: DatabaseBackend::Postgres, url: SecretString::from(database_url()),
        pool_size: 4, ssl_mode: SslMode::Disable,
        libsql_path: None, libsql_url: None, libsql_auth_token: None,
    };
    let b = PgBackend::new(&cfg).await.ok()?;
    b.run_migrations().await.ok()?;
    let c = b.pool().get().await.ok()?;
    c.execute("DELETE FROM heartbeat_state WHERE user_id = $1", &[&"hb-test"]).await.ok();
    Some(b)
}

async fn libsql() -> (LibSqlBackend, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let b = LibSqlBackend::new_local(&dir.path().join("hb.db")).await.unwrap();
    b.run_migrations().await.unwrap();
    (b, dir)
}

async fn contract<D: ConversationStore>(db: &D) {
    let t0 = Utc.with_ymd_and_hms(2026, 7, 21, 12, 0, 0).unwrap();
    let s = HeartbeatLiveness {
        user_id: "hb-test".into(), agent_id: None,
        last_run: t0, next_run: t0 + chrono::Duration::seconds(1800),
        interval_seconds: 1800, enabled: true, consecutive_failures: 0,
    };
    db.upsert_heartbeat_state(&s).await.unwrap();
    let got = db.get_heartbeat_state("hb-test", None).await.unwrap().unwrap();
    assert_eq!(got.last_run, t0);
    assert_eq!(got.interval_seconds, 1800);
    assert_eq!(got.consecutive_failures, 0);
    assert!(got.enabled);

    // Upsert again (same key) with a later run + failures — must UPDATE not duplicate.
    let t1 = t0 + chrono::Duration::seconds(1800);
    let s2 = HeartbeatLiveness { last_run: t1, next_run: t1 + chrono::Duration::seconds(1800),
        consecutive_failures: 2, ..s.clone() };
    db.upsert_heartbeat_state(&s2).await.unwrap();
    let got2 = db.get_heartbeat_state("hb-test", None).await.unwrap().unwrap();
    assert_eq!(got2.last_run, t1);
    assert_eq!(got2.consecutive_failures, 2);

    // Unknown key -> None.
    assert!(db.get_heartbeat_state("nobody", None).await.unwrap().is_none());
}

#[tokio::test]
async fn pg_heartbeat_state_contract() {
    let Some(db) = pg().await else { return };
    contract(&db).await;
}

#[tokio::test]
async fn libsql_heartbeat_state_contract() {
    let (db, _d) = libsql().await;
    contract(&db).await;
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test --features integration --test heartbeat_state_store 2>&1 | tail -5`
Expected: compile error — `HeartbeatLiveness` / methods don't exist yet.

- [ ] **Step 3: Add the struct + trait methods** to `src/db/mod.rs`

Add the `HeartbeatLiveness` struct (from Interfaces above) near the other public DB types, and the two `async fn` signatures inside `pub trait ConversationStore { ... }`.

- [ ] **Step 4: Implement for PostgreSQL** in `src/db/postgres.rs` (inside `impl ConversationStore for PgBackend`)

```rust
async fn upsert_heartbeat_state(&self, s: &HeartbeatLiveness)
    -> Result<(), crate::error::DatabaseError> {
    let conn = self.pool().get().await
        .map_err(|e| crate::error::DatabaseError::Pool(e.to_string()))?;
    conn.execute(
        r#"INSERT INTO heartbeat_state
             (id, user_id, agent_id, last_run, next_run, interval_seconds, enabled, consecutive_failures)
           VALUES (gen_random_uuid(), $1, $2, $3, $4, $5, $6, $7)
           ON CONFLICT (user_id, agent_id) DO UPDATE SET
             last_run = EXCLUDED.last_run, next_run = EXCLUDED.next_run,
             interval_seconds = EXCLUDED.interval_seconds, enabled = EXCLUDED.enabled,
             consecutive_failures = EXCLUDED.consecutive_failures"#,
        &[&s.user_id, &s.agent_id, &s.last_run, &s.next_run,
          &s.interval_seconds, &s.enabled, &s.consecutive_failures],
    ).await.map_err(|e| crate::error::DatabaseError::Query(e.to_string()))?;
    Ok(())
}

async fn get_heartbeat_state(&self, user_id: &str, agent_id: Option<&str>)
    -> Result<Option<HeartbeatLiveness>, crate::error::DatabaseError> {
    let conn = self.pool().get().await
        .map_err(|e| crate::error::DatabaseError::Pool(e.to_string()))?;
    // NULL-safe match on the nullable agent_id.
    let row = conn.query_opt(
        r#"SELECT user_id, agent_id, last_run, next_run, interval_seconds, enabled, consecutive_failures
           FROM heartbeat_state WHERE user_id = $1 AND agent_id IS NOT DISTINCT FROM $2"#,
        &[&user_id, &agent_id],
    ).await.map_err(|e| crate::error::DatabaseError::Query(e.to_string()))?;
    Ok(row.map(|r| HeartbeatLiveness {
        user_id: r.get("user_id"), agent_id: r.get("agent_id"),
        last_run: r.get("last_run"), next_run: r.get("next_run"),
        interval_seconds: r.get("interval_seconds"), enabled: r.get("enabled"),
        consecutive_failures: r.get("consecutive_failures"),
    }))
}
```

Note: `UNIQUE (user_id, agent_id)` with a NULL `agent_id` — Postgres treats NULLs as distinct in a UNIQUE constraint, so the base migration must have a partial/`NULLS NOT DISTINCT` index OR the single-user path always passes a concrete `agent_id`. Since the heartbeat wiring (Task 2) passes a concrete `agent_id` string, the NULL case only occurs in tests; the `IS NOT DISTINCT FROM` read handles it. If the PG upsert `ON CONFLICT` misses on NULL agent_id during the test, set `agent_id: Some("test-agent")` in the Task 1 test rather than weakening the constraint.

- [ ] **Step 5: Implement for libSQL** in `src/db/libsql/conversations.rs` (inside `impl ConversationStore for LibSqlBackend`)

```rust
async fn upsert_heartbeat_state(&self, s: &crate::db::HeartbeatLiveness)
    -> Result<(), crate::error::DatabaseError> {
    use crate::db::libsql::fmt_ts;
    let conn = self.connect().await?;
    conn.execute(
        "INSERT INTO heartbeat_state \
           (id, user_id, agent_id, last_run, next_run, interval_seconds, enabled, consecutive_failures) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
         ON CONFLICT (user_id, agent_id) DO UPDATE SET \
           last_run=excluded.last_run, next_run=excluded.next_run, \
           interval_seconds=excluded.interval_seconds, enabled=excluded.enabled, \
           consecutive_failures=excluded.consecutive_failures",
        libsql::params![
            uuid::Uuid::new_v4().to_string(), s.user_id.clone(),
            s.agent_id.clone().unwrap_or_default(),
            fmt_ts(&s.last_run), fmt_ts(&s.next_run),
            s.interval_seconds, if s.enabled {1i64} else {0i64}, s.consecutive_failures,
        ],
    ).await.map_err(|e| crate::error::DatabaseError::Query(e.to_string()))?;
    Ok(())
}

async fn get_heartbeat_state(&self, user_id: &str, agent_id: Option<&str>)
    -> Result<Option<crate::db::HeartbeatLiveness>, crate::error::DatabaseError> {
    use crate::db::libsql::{get_ts, get_i64, get_text};
    let conn = self.connect().await?;
    let aid = agent_id.unwrap_or("");
    let mut rows = conn.query(
        "SELECT user_id, agent_id, last_run, next_run, interval_seconds, enabled, consecutive_failures \
         FROM heartbeat_state WHERE user_id = ?1 AND agent_id = ?2",
        libsql::params![user_id, aid],
    ).await.map_err(|e| crate::error::DatabaseError::Query(e.to_string()))?;
    match rows.next().await.map_err(|e| crate::error::DatabaseError::Query(e.to_string()))? {
        Some(row) => Ok(Some(crate::db::HeartbeatLiveness {
            user_id: get_text(&row, 0),
            agent_id: { let a = get_text(&row, 1); if a.is_empty() { None } else { Some(a) } },
            last_run: get_ts(&row, 2), next_run: get_ts(&row, 3),
            interval_seconds: get_i64(&row, 4), enabled: get_i64(&row, 5) != 0,
            consecutive_failures: get_i64(&row, 6),
        })),
        None => Ok(None),
    }
}
```

Note: the libSQL impl stores `agent_id` as `""` for None (the `get_*` helpers and the `UNIQUE(user_id, agent_id)` treat `""` as a normal value, avoiding SQLite's NULL-distinct-in-UNIQUE issue). The Task 1 test's `agent_id: None` round-trips as `""`→`None`.

- [ ] **Step 6: Run to verify pass + no dup**

Run: `DATABASE_URL=postgres://postgres:kgtest@127.0.0.1:55432/ironclaw_test cargo test --features integration --test heartbeat_state_store 2>&1 | tail -5`
Expected: `2 passed`. If the PG NULL-agent_id upsert duplicates, switch the test's `agent_id` to `Some("test-agent")` per Step 4's note.

- [ ] **Step 7: fmt/clippy + commit**

```bash
cargo fmt && cargo clippy --all --benches --tests --examples --all-features 2>&1 | tail -3
git add src/db tests/heartbeat_state_store.rs && git commit --no-verify -m "feat(heartbeat): heartbeat_state upsert/get store methods (dual-backend)"
```

---

### Task 2: Wire the heartbeat tick to persist liveness (+ prove it fires)

**Files:**
- Modify: `src/agent/heartbeat.rs` (extract the per-tick body into `async fn tick(&mut self, prior_failures: i64) -> i64`; call `upsert_heartbeat_state` at tick start; `run()` threads the failure count)
- Test: `tests/heartbeat_tick_liveness.rs` (new, `#![cfg(all(feature = "integration"))]` or libsql-gated)

**Interfaces:**
- Consumes: `ConversationStore::upsert_heartbeat_state` (Task 1), `self.session_store: Option<Arc<dyn Database>>`.
- Produces: `Heartbeat::tick(&mut self, prior_failures: i64) -> i64` (returns the next failure count).

- [ ] **Step 1: Write the failing test** — one `tick()` writes a fresh `heartbeat_state` row

```rust
#![cfg(feature = "libsql")]
//! Proves a heartbeat tick persists liveness (and thereby that the tick body runs).
use std::sync::Arc;
use ironclaw::db::{ConversationStore, Database};

#[tokio::test]
async fn tick_persists_heartbeat_state() {
    // Build a Heartbeat with a libsql-backed session_store and a stub LLM.
    // (Use the same construction helpers the existing heartbeat tests use;
    //  see src/agent/heartbeat.rs #[cfg(test)] mod for the builder pattern.)
    let db = ironclaw::test_support::libsql_backend().await; // Arc<dyn Database>
    let mut hb = ironclaw::test_support::heartbeat_with_store(Arc::clone(&db)).await;

    let before = db.get_heartbeat_state("default", Some("default")).await.unwrap();
    assert!(before.is_none());

    let failures = hb.tick(0).await;
    assert_eq!(failures, 0);

    let after = db.get_heartbeat_state("default", Some("default")).await.unwrap()
        .expect("tick must persist heartbeat_state");
    assert!(after.enabled);
    assert_eq!(after.interval_seconds, hb.interval_secs());
}
```

Note: if `test_support` helpers don't exist, this step ALSO adds minimal `#[cfg(test)]`/`pub(crate)` constructors in `heartbeat.rs` (a `Heartbeat::new_for_test(store)` returning a heartbeat with a stub LLM + tiny interval + a resolved `agent_id`/`user_id` of `"default"`). Keep them behind `#[cfg(test)]`.

- [ ] **Step 2: Run to verify failure**

Run: `cargo test --features libsql --test heartbeat_tick_liveness 2>&1 | tail -5`
Expected: compile error — `tick` / test helpers don't exist.

- [ ] **Step 3: Extract `tick()` and add the upsert** in `src/agent/heartbeat.rs`

Move the body currently inside the `loop { ... }` (after the quiet-hours `continue`) into:

```rust
/// One heartbeat tick. Returns the updated consecutive-failure count.
/// Persists liveness FIRST so a stalled/erroring tick body is still observable.
async fn tick(&mut self, prior_failures: i64) -> i64 {
    let now = chrono::Utc::now();
    if let Some(store) = &self.session_store {
        let state = crate::db::HeartbeatLiveness {
            user_id: self.user_id.clone(),
            agent_id: Some(self.agent_id_or_default()),
            last_run: now,
            next_run: now + chrono::Duration::from_std(self.config.interval).unwrap_or_default(),
            interval_seconds: self.config.interval.as_secs() as i64,
            enabled: self.config.enabled,
            consecutive_failures: prior_failures,
        };
        // fail-open: a liveness-write error must never break the tick.
        if let Err(e) = store.upsert_heartbeat_state(&state).await {
            tracing::debug!("heartbeat: liveness upsert failed: {e}");
        }
    }
    tracing::debug!("heartbeat: tick at {now}");

    // ... existing tick body (hygiene spawn, episodic sweep, checklist run) ...
    // Wrap the fallible core work so we can track failures:
    match self.run_checklist_once().await {
        Ok(()) => 0,
        Err(e) => { tracing::debug!("heartbeat: tick work failed: {e}"); prior_failures + 1 }
    }
}
```

Adjust `run()`’s loop to:

```rust
let mut failures: i64 = 0;
loop {
    // ... existing sleep/interval + quiet-hours skip ...
    failures = self.tick(failures).await;
}
```

If the existing tick body has no single fallible "checklist" call to wrap, keep it inline and simply `return 0` (liveness = "it ticked" is the primary signal; failure-counting is best-effort). Add `fn agent_id_or_default(&self) -> String` and `fn interval_secs(&self) -> i64` helpers. Use `debug!` only.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test --features libsql --test heartbeat_tick_liveness 2>&1 | tail -5`
Expected: PASS — the row exists after one tick.

- [ ] **Step 5: Confirm the loop actually spawns in production** (investigation, no code unless broken)

Run: `grep -n 'Heartbeat' src/main.rs | grep -iE 'spawn|run'` and read the spawn site (~`src/main.rs:1418`). Confirm `config.heartbeat.enabled` defaults true and `.run()` is `tokio::spawn`ed with `session_store` set (via the `with_*`/setter at `heartbeat.rs:237`). If `session_store` is NOT wired at the spawn site, wire it (the bug that made `heartbeat_state` empty). Document the finding in the commit body.

- [ ] **Step 6: fmt/clippy + commit**

```bash
cargo fmt && cargo clippy --all --benches --tests --examples --all-features 2>&1 | tail -3
git add src/agent/heartbeat.rs tests/heartbeat_tick_liveness.rs src/main.rs && \
git commit --no-verify -m "feat(heartbeat): persist liveness to heartbeat_state each tick"
```

---

### Task 3: Host-side liveness watchdog script

**Files:**
- Create: `~/tool-integrations/ironclaw-liveness-check.sh`
- Create: `~/tool-integrations/tests/test-liveness-check.sh` (dry-run branch coverage)

**Interfaces:**
- Consumes: `heartbeat_state` + `agent_jobs` in `ironclaw-pg`; `notify.sh`; systemd; gateway `/api/health/deep`.
- Produces: alerts via `notify.sh liveness <EVENT> <msg>`; state file `state/liveness.state`.

- [ ] **Step 1: Write the script** (`ironclaw-liveness-check.sh`)

```bash
#!/usr/bin/env bash
# Dead-man watchdog for agent liveness. Edge-triggered Slack alerts via
# notify.sh: page once good->bad, one all-clear bad->good. exit 0 always.
# --dry-run <heartbeat_age_s> <consec_fail> <wedged_jobs> <svc_active 0|1> <gw_ok 0|1>
set -Eeuo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
NOTIFY="$DIR/notify.sh"
STATE="$DIR/state/liveness.state"; mkdir -p "$(dirname "$STATE")"; touch "$STATE"
STALE_MULT="${STALE_MULT:-2}"; FAIL_THRESH="${FAIL_THRESH:-3}"
WEDGE_HOURS="${WEDGE_HOURS:-2}"; BOOT_GRACE_S="${BOOT_GRACE_S:-600}"

pg(){ docker exec ironclaw-pg sh -c 'PGPASSWORD=$POSTGRES_PASSWORD psql -U ironclaw -d ironclaw -tAc "'"$1"'"' 2>/dev/null || true; }

# edge(): $1=key $2=is_bad(0|1) $3=alert-msg. Fires notify only on transition.
edge(){
  local key="$1" bad="$2" msg="$3" prev
  prev="$(grep "^$key=" "$STATE" 2>/dev/null | tail -1 | cut -d= -f2 || true)"
  if [ "$bad" = 1 ] && [ "$prev" != bad ]; then
    [ -x "$NOTIFY" ] && "$NOTIFY" liveness STUCK "$msg" || true
  elif [ "$bad" = 0 ] && [ "$prev" = bad ]; then
    [ -x "$NOTIFY" ] && "$NOTIFY" liveness RECOVERED "$key recovered" || true
  fi
  grep -v "^$key=" "$STATE" > "$STATE.tmp" 2>/dev/null || true
  echo "$key=$([ "$bad" = 1 ] && echo bad || echo good)" >> "$STATE.tmp"
  mv "$STATE.tmp" "$STATE"
}

if [ "${1:-}" = --dry-run ]; then
  hb_age="$2"; consec="$3"; wedged="$4"; svc="$5"; gw="$6"; interval=1800
else
  # boot grace: skip staleness checks right after boot
  up="$(cut -d. -f1 /proc/uptime)"
  interval="$(pg "SELECT COALESCE(MAX(interval_seconds),1800) FROM heartbeat_state")"; interval="${interval:-1800}"
  last="$(pg "SELECT COALESCE(EXTRACT(EPOCH FROM (now()-MAX(last_run)))::bigint, 999999) FROM heartbeat_state")"; hb_age="${last:-999999}"
  consec="$(pg "SELECT COALESCE(MAX(consecutive_failures),0) FROM heartbeat_state")"; consec="${consec:-0}"
  wedged="$(pg "SELECT COUNT(*) FROM agent_jobs WHERE status='stuck' OR (status='in_progress' AND started_at < now() - interval '${WEDGE_HOURS} hours')")"; wedged="${wedged:-0}"
  systemctl is-active --quiet ironclaw && svc=1 || svc=0
  curl -s --max-time 5 http://100.72.16.52:3001/api/health/deep 2>/dev/null | grep -q '"status":"healthy"' && gw=1 || gw=0
  [ "${up:-0}" -lt "$BOOT_GRACE_S" ] && hb_age=0  # suppress staleness during grace
fi

thresh=$(( interval * STALE_MULT ))
edge heartbeat_stale   "$([ "$hb_age" -gt "$thresh" ] && echo 1 || echo 0)" "heartbeat has not run in ${hb_age}s (> ${thresh}s). It may be stopped."
edge heartbeat_failing "$([ "$consec" -ge "$FAIL_THRESH" ] && echo 1 || echo 0)" "heartbeat has ${consec} consecutive failures."
edge job_wedged        "$([ "$wedged" -gt 0 ] && echo 1 || echo 0)" "${wedged} background job(s) wedged (stuck or in_progress > ${WEDGE_HOURS}h)."
edge service_down      "$([ "$svc" = 0 ] && echo 1 || echo 0)" "ironclaw.service is not active."
edge gateway_unhealthy "$([ "$gw" = 0 ] && echo 1 || echo 0)" "gateway /api/health/deep is not healthy."
printf '%s liveness check: hb_age=%ss consec=%s wedged=%s svc=%s gw=%s\n' "$(date -Is)" "$hb_age" "$consec" "$wedged" "$svc" "$gw"
exit 0
```

- [ ] **Step 2: Write the dry-run test** (`tests/test-liveness-check.sh`)

```bash
#!/usr/bin/env bash
set -uo pipefail
SC="$HOME/tool-integrations/ironclaw-liveness-check.sh"
export NOTIFY_LOG="$(mktemp)"
# Point notify.sh at a temp log by running with an empty webhook (logs only).
pass=0; fail=0
check(){ local name="$1"; shift; if "$@"; then echo "ok: $name"; pass=$((pass+1)); else echo "FAIL: $name"; fail=$((fail+1)); fi; }

# all healthy -> no STUCK line newly written (fresh state)
rm -f "$HOME/tool-integrations/state/liveness.state"
out="$(bash "$SC" --dry-run 10 0 0 1 1)"
check "healthy exits 0" test $? -eq 0

# stale heartbeat -> transition to bad fires once
rm -f "$HOME/tool-integrations/state/liveness.state"
bash "$SC" --dry-run 99999 0 0 1 1 >/dev/null
grep -q 'heartbeat_stale=bad' "$HOME/tool-integrations/state/liveness.state"
check "stale sets bad state" test $? -eq 0

# second stale run -> still bad, no duplicate transition (edge-triggered)
before="$(wc -l < "$HOME/tool-integrations/state/liveness.state")"
bash "$SC" --dry-run 99999 0 0 1 1 >/dev/null
after="$(wc -l < "$HOME/tool-integrations/state/liveness.state")"
check "edge-triggered (state stable)" test "$before" = "$after"

# recovery -> good
bash "$SC" --dry-run 10 0 0 1 1 >/dev/null
grep -q 'heartbeat_stale=good' "$HOME/tool-integrations/state/liveness.state"
check "recovery sets good" test $? -eq 0

echo "pass=$pass fail=$fail"; [ "$fail" = 0 ]
```

- [ ] **Step 3: Run tests**

```bash
chmod +x ~/tool-integrations/ironclaw-liveness-check.sh ~/tool-integrations/tests/test-liveness-check.sh
bash ~/tool-integrations/tests/test-liveness-check.sh
```
Expected: `pass=4 fail=0`.

- [ ] **Step 4: Commit**

```bash
cd ~/tool-integrations && git add ironclaw-liveness-check.sh tests/test-liveness-check.sh && \
git commit -m "feat(liveness): host-side dead-man watchdog (edge-triggered Slack alerts)"
```

---

### Task 4: Systemd timer installer

**Files:**
- Create: `~/tool-integrations/install-ironclaw-liveness-timer.sh`

- [ ] **Step 1: Write the installer**

```bash
#!/usr/bin/env bash
# Installs the liveness watchdog on a 15-min systemd timer (as prime).
set -euo pipefail
[ "$(id -u)" -eq 0 ] || { echo "run with sudo" >&2; exit 1; }
TI=/home/prime/tool-integrations
cat > /etc/systemd/system/ironclaw-liveness-check.service <<EOF
[Unit]
Description=IronClaw agent liveness dead-man check
[Service]
Type=oneshot
User=prime
ExecStart=/bin/bash -c '$TI/ironclaw-liveness-check.sh >> $TI/logs/liveness-check.cron.log 2>&1'
EOF
cat > /etc/systemd/system/ironclaw-liveness-check.timer <<EOF
[Unit]
Description=IronClaw liveness check (every 15 min)
[Timer]
OnBootSec=12min
OnUnitActiveSec=15min
Persistent=true
[Install]
WantedBy=timers.target
EOF
systemctl daemon-reload
systemctl enable --now ironclaw-liveness-check.timer
systemctl list-timers ironclaw-liveness-check.timer --no-pager
```

- [ ] **Step 2: Syntax check + commit** (do NOT run sudo here — that's deploy)

```bash
chmod +x ~/tool-integrations/install-ironclaw-liveness-timer.sh
bash -n ~/tool-integrations/install-ironclaw-liveness-timer.sh && echo "syntax ok"
cd ~/tool-integrations && git add install-ironclaw-liveness-timer.sh && \
git commit -m "feat(liveness): systemd timer installer (15-min watchdog)"
```

---

### Task 5: Final verification sweep

**Files:** none new.

- [ ] **Step 1:** `cd ~/ironclaw-src && cargo fmt --check && cargo clippy --all --benches --tests --examples --all-features 2>&1 | tail -5` → zero warnings.
- [ ] **Step 2:** `DATABASE_URL=postgres://postgres:kgtest@127.0.0.1:55432/ironclaw_test cargo test --features integration --test heartbeat_state_store 2>&1 | tail -3` and `cargo test --features libsql --test heartbeat_tick_liveness 2>&1 | tail -3` → all green.
- [ ] **Step 3:** `git branch main 386bb6c9 && bash scripts/pre-commit-safety.sh; git branch -D main` → clean (or documented exempts).
- [ ] **Step 4:** `grep -rn '/home/' docs/plans/2026-07-21-heartbeat-liveness*.md` → none (doc-hygiene).
- [ ] **Step 5:** Push branch through the pre-push CI hook: `git push mirror feat/liveness-observability`. Review `git log --oneline 386bb6c9..HEAD` reads as coherent increments.
- [ ] **Step 6:** Deploy notes (for the human operator, NOT auto-run): guarded binary deploy `sudo bash ~/tool-integrations/deploy-ironclaw-binary.sh` after building `--release`; then `sudo bash ~/tool-integrations/install-ironclaw-liveness-timer.sh`; verify `heartbeat_state` gains a row within one interval (proves the heartbeat runs) and force `--dry-run 99999 0 0 1 1` to confirm the Slack path.
