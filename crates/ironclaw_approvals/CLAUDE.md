# ironclaw_approvals guardrails

- Own approval resolution workflow: pending approval record to scoped lease or denial.
- Do not prompt users, dispatch capabilities, manage processes, reserve resources, or import runtime/dispatcher/capability workflow crates.
- Approve fail-closed: persist `approve` (the authority record) first, then issue the lease. If the lease store fails after approval is persisted, the request stays `Approved` and the caller surfaces the lease error — no rollback to `Pending`. The approval record is the durable decision; lease re-issuance against an already-decided request is recoverable.
- Denials issue no lease.
- Audit emission is metadata-only and best-effort. Failures are logged at `debug!` and never alter resolution outcomes.

> **Deployed-gate note:** this crate is the **Reborn-track** authority path. The currently-deployed agent's runtime approval/authorization gate is enforced in `src/tools/tool.rs` (host-effect tool block, `is_blocked`), `src/tools/autonomy.rs` (`AUTONOMOUS_TOOL_DENYLIST`), and `src/agent/dispatcher.rs` — both layers run for every invocation that reaches dispatch (see `src/agent/CLAUDE.md`). Don't assume this crate is the sole gate for the shipped binary.
