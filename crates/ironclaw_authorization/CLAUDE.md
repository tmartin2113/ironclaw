# ironclaw_authorization guardrails

- Own grant matching, lease state, and dispatch/spawn authorization decisions.
- Do not execute capabilities, persist run-state, resolve approvals, reserve resources, prompt users, or import runtime/process/dispatcher/capability workflow crates.
- Authorization is default-deny and resource-owner/invocation scoped (tenant/user/agent/project/mission/thread plus invocation where applicable).
- Filesystem-backed leases must use async filesystem calls, not nested `block_on`.
- The filesystem lease store is an early/local backend: its per-owner keyed mutation locks are process-local and not a cross-process transaction/CAS mechanism. Production shared roots must use a transactional backend or explicit compare-and-swap before real concurrent callers.
- Fingerprinted approval leases are resume-only authority and must not become ambient grants.

> **Deployed-gate note:** this crate is the **Reborn-track** authority path. The currently-deployed agent's runtime approval/authorization gate is enforced in `src/tools/tool.rs` (host-effect tool block, `is_blocked`), `src/tools/autonomy.rs` (`AUTONOMOUS_TOOL_DENYLIST`), and `src/agent/dispatcher.rs` — both layers run for every invocation that reaches dispatch (see `src/agent/CLAUDE.md`). Don't assume this crate is the sole gate for the shipped binary.
