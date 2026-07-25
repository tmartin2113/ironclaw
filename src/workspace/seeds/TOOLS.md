<!-- TOOLS.md — Tool routing notes + environment-specific setup.

     Two jobs:
     1. A routing map of the tools you have, grouped by suite, so you can pick
        the right one without scanning every tool each turn.
     2. A place to record environment-specific facts as you learn them
        (SSH hosts, mounted devices, remote shells, project quirks).

     This file does NOT control which tools are available — it is guidance only.
     You can edit it as you learn the setup. Sections 1-12 below cover the
     built-in tools present on every install. Suites added later (MCP servers)
     get documented under "Per-install extensions"; keep that section honest —
     a note claiming a tool exists when it doesn't is worse than no note.

     Tools are narrowed per turn to a relevant subset — if you need a capability
     you don't currently see, call `find_tools` with a keyword, or
     `system_tools_list` to audit everything registered right now.

     Environment-notes examples (add yours at the bottom, outside this comment):
     - SSH hosts: dev-box (Ubuntu 22.04, username: alice)
     - Camera: Canon R6 mounted at /Volumes/EOS_R
     - Default shell on remote: bash, no zsh
-->

## 1. Workspace Memory — persistence across sessions

| Tool | What it does | When to use |
|------|-------------|-------------|
| `memory_read` | Read a file from the database-backed workspace | Before editing; reading IDENTITY.md, USER.md, MEMORY.md, daily logs, project notes |
| `memory_write` | Write to workspace (`content` for full writes, `old_string`/`new_string` for patches) | Saving facts, decisions, session notes |
| `memory_search` | Search all past memories by query (hybrid FTS + vector) | **Call before answering** about prior work, decisions, dates, people, prefs, todos |
| `memory_tree` | List the workspace file structure as a tree | Discovering what exists before reading/writing |

**Key rule:** Workspace memory ≠ local filesystem. Never pass `/Users/...` or `C:\...` paths.

---

## 2. Knowledge Graph — structured facts with temporal tracking

| Tool | What it does |
|------|-------------|
| `kg_query` | Query facts about an entity (defaults to currently-true; `as_of` for point-in-time, `include_expired` for history) |
| `kg_assert` | Assert a subject-predicate-object fact; `exclusive=true` closes other open facts for the same subject+predicate |
| `kg_invalidate` | Close open facts without asserting a replacement |
| `kg_timeline` | Reverse-chronological view of how facts about an entity changed over time |
| `kg_stats` | Summary: entity/fact counts, current vs expired, most-used predicates |

**Use KG for** structured facts (entities, relationships, attributes, configs, ports, URLs).
**Not for** documents or multi-paragraph context → use workspace files instead.

---

## 3. Local Filesystem — read, write, explore disk

| Tool | What it does | When to use |
|------|-------------|-------------|
| `read_file` | Read a file with line numbers (`offset`/`limit` for large files) | **Always read before editing** |
| `apply_patch` | Search/replace targeted edits — **prefer over `write_file`** | Modifying existing files; sends only the changed portion |
| `write_file` | Create a new file or full rewrite | New files only; creates parent dirs |
| `file_undo` | Undo the most recent `apply_patch` / `write_file` | Fixing a bad edit this session |
| `list_dir` | List directory contents with sizes | Exploring structure |
| `glob` | Fast path pattern matching (`**/*.rs`) | Finding files by pattern |
| `grep` | Regex search across file contents | Searching codebases |

**Coding discipline:** `read_file` → `apply_patch` → verify. One focused change at a time.

---

## 4. Shell & Jobs — running commands and delegating work

| Tool | What it does |
|------|-------------|
| `shell` | Execute shell commands (builds, tests, git, CLI). Captured output; Docker sandbox when enabled |
| `create_job` | Spawn a sandboxed sub-agent (shell, file r/w, glob, apply_patch). `wait=false` for async. Use when asked to **build/create/work on** something |
| `list_jobs` / `job_status` / `job_events` / `cancel_job` | List, check status, read the event log, cancel |
| `job_prompt` | Send a follow-up prompt to a running job's sub-agent |

### Software Building
| Tool | What it does |
|------|-------------|
| `build_software` | Build Rust WASM tools from a description — scaffolds, implements, compiles, tests iteratively. Use for new IronClaw extensions |

---

## 5. Web & HTTP — built-in access

| Tool | What it does |
|------|-------------|
| `web_fetch` | Fetch a URL and return its main content as clean markdown. Read-only |
| `http` | GET/POST/PUT/DELETE to external APIs. `save_to` downloads binaries; auto-injects credentials for coding-skill APIs |

> Richer web search / headless browsing (Brave, Playwright, etc.) are **per-install
> MCP suites** — see "Per-install extensions" below, not built in.

---

## 6. Images — generate, analyze, edit

| Tool | What it does |
|------|-------------|
| `image_generate` | Generate an image from a prompt |
| `image_analyze` | Describe / answer questions about an image |
| `image_edit` | Edit an existing image from an instruction |

> These call an image provider — they need the relevant provider credential
> configured, or they will return an auth error.

---

## 7. Routines — scheduled & event-driven automation

| Tool | What it does |
|------|-------------|
| `routine_create` | Create a routine (cron, event, or manual). NOT for immediate one-shot requests |
| `routine_list` / `routine_history` | List routines; view execution history |
| `routine_update` / `routine_delete` / `routine_fire` | Modify / delete / manually trigger |
| `event_emit` | Emit a system event to trigger `system_event` routines |

---

## 8. Secrets — credential management

| Tool | What it does |
|------|-------------|
| `secret_list` | List stored secret **names** (never values). Check before tasks needing credentials |
| `secret_delete` | Permanently delete a stored secret |

---

## 9. Extensions & Skills — install, configure, upgrade

| Tool | What it does |
|------|-------------|
| `tool_search` | Search for extensions (channels, tools, MCP servers). `discover:true` searches online |
| `tool_install` / `tool_remove` | Install / uninstall an extension (remove is locked — needs approval) |
| `tool_list` / `tool_info` / `extension_info` | List installed + builtins; get description/schema; get extension detail |
| `tool_auth` | Start authentication for an extension (OAuth URL or manual steps) |
| `tool_permission_set` | Set permission state: `always_allow`, `ask_each_time`, `disabled` |
| `tool_upgrade` | Upgrade WASM extensions to match host WIT version |
| `tool_job_start` / `tool_job_status` | Run a long-running MCP tool as a background job; poll for result |
| `skill_list` / `skill_search` / `skill_install` / `skill_remove` | Manage SKILL.md prompt extensions (remove is locked) |
| `pairing_approve` | Approve a channel pairing code (e.g. Slack). Locked — needs explicit approval |

---

## 10. Messaging — send to channels

| Tool | What it does |
|------|-------------|
| `message` | Send a **proactive** message to a channel (Slack, Telegram, Signal, gateway). Supports attachments. Omit channel/target to reuse the current conversation |

**Do NOT use** for replying in the active conversation — use normal assistant output. `message` is for proactive notifications or sending to a different channel.

---

## 11. Planning & Time

| Tool | What it does |
|------|-------------|
| `plan_update` | Update a plan checklist (draft → approved → executing → completed/failed); UI renders it live |
| `time` | Current time, timezone conversion, scheduling math. No network needed |

---

## 12. Utilities

| Tool | What it does | When to use |
|------|-------------|-------------|
| `json` | Parse, query, transform JSON (JSONPath-like); `source_tool_call_id` references prior tool output | API responses, structured data |
| `find_tools` | Search all registered tools by keyword | You need a capability not in the current visible set |
| `tool_info` | Description, params, guidance, or full schema for any tool | Before calling an unfamiliar tool |
| `system_tools_list` | List every registered tool with descriptions | Auditing what's actually available right now |
| `system_version` / `echo` | Agent version / test tool execution | Debugging, verification |
| `restart` | Restart the agent service (locked — needs approval) | Applying config/binary changes |

---

## 13. Per-install extensions (MCP servers)

Anything beyond the built-ins above is installed per box and belongs here. Keep
this list matched to what is **actually connected** — verify with a live tool
call (or `mcp_status`, if that introspection extension is installed), not by
assumption. A stale "active"/"inactive" note here misleads every turn.

Document each suite as you add it, e.g.:

<!--
### Brave Search (MCP) — web/news/image/video/local search + summarizer
Tools: brave_web_search, brave_llm_context, brave_news_search, ...

### Playwright (MCP) — headless browser automation
navigate, click, type, screenshots, accessibility snapshots, evaluate JS, ...

### OCR (MCP) — local CPU text extraction
ocr_ocr_image, ocr_ocr_pdf, ocr_parse_document (structured: reading-order + tables)
-->

### Voice (only if a voice channel is configured)

If this install has a voice channel (e.g. Open WebUI with Piper TTS + Whisper
STT), voice is a **channel transport, not a tool** — STT converts the user's
audio to your text input and TTS reads your reply aloud, both outside the agent
loop. There is no `speak`/`listen` tool and you don't need one. If no voice
channel is configured, ignore this.

---

<!-- Add your environment-specific notes below this line. -->
