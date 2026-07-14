# Inbound Slack Voice Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Transcribe inbound Slack voice messages to text so IronClaw understands them; no voice output.

**Architecture:** Reuse the already-built `TranscriptionMiddleware` (audio attachment → text via the OpenAI-compatible voice-bridge). Two infra/config tasks make the bridge reachable + enable STT; two Rust tasks add Slack audio-file extraction on the reborn ingress and invoke the middleware on that turn (today it is passed `None`).

**Tech Stack:** Rust, tokio, the reborn composition crate (`crates/ironclaw_reborn_composition`), `ironclaw_llm::transcription`, `ironclaw_common` attachment types, the voice-bridge (Wyoming STT behind an OpenAI-compatible API), Docker Compose for the voice stack.

**Spec:** `docs/superpowers/specs/2026-07-11-inbound-slack-voice-design.md`

## Global Constraints

- No `.unwrap()` / `.expect()` in production code (tests fine). Map errors with `?` + context.
- Every feature/bugfix commit includes a regression test (commit-msg hook enforces); docs-only or `[skip-regression-check]` where a test is genuinely infeasible.
- Zero clippy warnings on touched files: `cargo clippy -p <crate> --tests`.
- Build/test with `~/.cargo/bin/cargo`. Do NOT run a full-workspace `cargo test` (earlyoom-killable); scope with `-p <crate>` + a test filter.
- **Fail-soft:** a voice message must never crash or drop a turn — on any STT/download failure, substitute placeholder text and continue.
- Never log the Slack bot token or raw audio bytes.
- Local only — no push, no PR.

## Key interfaces (already in the tree — do not redefine)

- `ironclaw_llm::transcription::TranscriptionMiddleware::process(&self, attachments: &mut [ironclaw_common::IncomingAttachment], content: &mut String)` — transcribes audio attachments that have inline `data`, sets each `extracted_text`, and if `content` is empty or `"[Voice note]"` replaces it with the first transcription.
- `ironclaw_common::IncomingAttachment { id: String, kind: AttachmentKind, mime_type: String, filename: Option<String>, size_bytes: Option<u64>, source_url: Option<String>, storage_key: Option<String>, local_path: Option<String>, extracted_text: Option<String>, data: Vec<u8>, duration_secs: Option<u32> }`.
- `ironclaw_common::AttachmentKind::Audio`, and `AttachmentKind::from_mime_type(mime) -> AttachmentKind`.
- `TranscriptionConfig::resolve` (`src/config/transcription.rs`) already reads `TRANSCRIPTION_ENABLED` / `TRANSCRIPTION_PROVIDER` / `TRANSCRIPTION_MODEL` / `TRANSCRIPTION_BASE_URL` / `TRANSCRIPTION_API_KEY`, and `TranscriptionConfig::build_provider(...)` constructs the provider. The middleware is built from it in `src/main.rs` (~line 1382).

---

### Task 1: Make the voice-bridge reachable from the host

**Files:**
- Modify: `~/tool-integrations/voice/docker-compose.yml` (publish the bridge port)

The bridge listens on container `:8080` but is unpublished; IronClaw runs on the host and cannot reach `voice-bridge:8080`. Publish it to host loopback so `http://127.0.0.1:8090` works (loopback keeps it off the LAN and satisfies the transcription SSRF allowlist).

- [ ] **Step 1: Add a loopback port publish to the voice-bridge service**

In the `voice-bridge` service, add:
```yaml
    ports:
      - "127.0.0.1:8090:8080"
```

- [ ] **Step 2: Recreate the bridge and verify from the host**

Run:
```bash
cd ~/tool-integrations/voice && docker compose up -d voice-bridge
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:8090/v1/models || true
ss -tlnp 2>/dev/null | grep 127.0.0.1:8090
```
Expected: the socket is listening on `127.0.0.1:8090`; curl reaches the bridge (any HTTP status, not a connection refusal).

- [ ] **Step 3: Confirm the transcription endpoint shape**

Run (any short wav/ogg for `AUDIO`):
```bash
curl -s -X POST http://127.0.0.1:8090/v1/audio/transcriptions \
  -H "Authorization: Bearer local" -F model=whisper-1 -F file=@AUDIO | head
```
Expected: a JSON body with a `text` field. Record the exact request form the bridge accepts (multipart field names) — Task 4's provider must match it. If it differs from OpenAI-Whisper's shape, note it for Task 4's confirm-first.

- [ ] **Step 4: Commit** (infra file is outside the repo; record the change in the voice repo)
```bash
git -C ~/tool-integrations/voice add docker-compose.yml && \
git -C ~/tool-integrations/voice commit -m "voice: publish bridge to host loopback for gateway STT"
```

---

### Task 2: Enable transcription pointed at the bridge

**Files:**
- Modify: the ironclaw runtime env (`/home/ironclaw/.ironclaw/.env`) — via the deploy env, not committed.

**Interfaces:**
- Produces: at process start, `Config.transcription.enabled == true` and a provider pointed at `http://127.0.0.1:8090/v1`, so `main.rs` constructs a non-`None` `TranscriptionMiddleware`.

- [ ] **Step 1: Set the transcription env keys**

Add to the ironclaw `.env` (sudo; do NOT print secrets):
```
TRANSCRIPTION_ENABLED=true
TRANSCRIPTION_PROVIDER=openai
TRANSCRIPTION_BASE_URL=http://127.0.0.1:8090/v1
TRANSCRIPTION_MODEL=whisper-1
TRANSCRIPTION_API_KEY=local
```

- [ ] **Step 2: Confirm the config resolves + a provider is built**

Add a temporary unit assertion (or run existing config tests) proving `TranscriptionConfig::resolve` returns `enabled=true` with the base URL set when those env keys are present. Run:
```bash
~/.cargo/bin/cargo test -p ironclaw --lib transcription -- --nocapture
```
Expected: PASS. (No restart yet — deploy happens in Task 6, after the Rust work.)

- [ ] **Step 3: Commit** — env is not committed; note the required keys in the voice repo README.
```bash
git -C ~/tool-integrations/voice commit --allow-empty -m "voice: document TRANSCRIPTION_* env for gateway STT"
```

---

### Task 3: Extract audio files from Slack events (reborn ingress)

**Files:**
- Modify: the reborn Slack event-parse path (CONFIRM-FIRST — see below).
- Test: a new unit test in the same module.

**Interfaces:**
- Produces: `fn slack_audio_attachments(event: &<SlackEvent>, token: &str, transport: &<Transport>) -> Vec<ironclaw_common::IncomingAttachment>` (name/exact types per confirm-first) — returns one `IncomingAttachment { kind: Audio, mime_type, data, filename, size_bytes, duration_secs }` per audio file on the event, with bytes downloaded from `url_private_download`.

**Confirm-first (do these reads first — the reborn turn assembly is abstracted):**
- `grep -n "process_verified_webhook_immediate_ack" crates/ironclaw_reborn_composition/src/*.rs` and follow it to where the Slack **event JSON is parsed into the message** that becomes the agent turn (the `NativeProductAdapterRunner` / dispatcher). That parse site is where message `content` (text) is produced — the insertion point for audio.
- Identify the event's `files` array shape (Slack `message`/`file_share` events carry `files: [{ id, mimetype, url_private_download, name, size, ... }]`). Audio voice notes have `mimetype` like `audio/mp4`, `audio/ogg`, `audio/webm`.
- Find the HTTP client + bot token already available on that path — the crate uses `ironclaw_network::ReqwestNetworkTransport` (see `factory.rs:656`) and holds the Slack bot token for egress (`SlackEgressCredential::bearer_token`). Reuse them; do not add a new HTTP stack.

- [ ] **Step 1: Write the failing test** (parse a sample event → audio attachments; download stubbed)

```rust
#[tokio::test]
async fn extracts_audio_files_from_slack_event() {
    // A Slack event JSON with one audio file. Use a stub transport that
    // returns fixed bytes for the download URL.
    let event = sample_event_with_audio_file(); // mimetype "audio/ogg", url_private_download set
    let token = "xoxb-test";
    let transport = StubTransport::returning(b"OGGDATA".to_vec());
    let atts = slack_audio_attachments(&event, token, &transport).await;
    assert_eq!(atts.len(), 1);
    assert_eq!(atts[0].kind, ironclaw_common::AttachmentKind::Audio);
    assert_eq!(atts[0].mime_type, "audio/ogg");
    assert_eq!(atts[0].data, b"OGGDATA");
}
```

- [ ] **Step 2: Run → fail** (function not defined).
Run: `~/.cargo/bin/cargo test -p ironclaw_reborn_composition extracts_audio_files_from_slack_event`

- [ ] **Step 3: Implement `slack_audio_attachments`**

For each `files[]` entry whose `mimetype` starts with `audio/`:
```rust
// size cap: skip files larger than the limit (bytes)
const MAX_AUDIO_BYTES: u64 = 1024 * 1024; // 1 MiB, matches SLACK_EVENTS_BODY_LIMIT_BYTES
// GET url_private_download with `Authorization: Bearer {token}` via the shared transport.
// On non-2xx / oversize / transport error: skip this file (log at debug, no token in logs).
let att = ironclaw_common::IncomingAttachment {
    id: file.id.clone(),
    kind: ironclaw_common::AttachmentKind::Audio,
    mime_type: file.mimetype.clone(),
    filename: Some(file.name.clone()),
    size_bytes: file.size,
    source_url: None,        // don't persist the authed URL
    storage_key: None,
    local_path: None,
    extracted_text: None,
    data: downloaded_bytes,
    duration_secs: None,
};
```
Return `Vec<IncomingAttachment>`. Wire the exact download call to the transport signature found in confirm-first (mirror an existing `ReqwestNetworkTransport` GET in the crate).

- [ ] **Step 4: Run → pass.**
- [ ] **Step 5: Commit**
```bash
git add crates/ironclaw_reborn_composition/src/<file>.rs
git commit -m "feat(slack): extract audio files from Slack events into audio attachments"
```

---

### Task 4: Transcribe on the reborn Slack turn (wire the middleware)

**Files:**
- Modify: the reborn Slack turn-assembly site (same site found in Task 3 confirm-first).
- Modify: `src/bridge/router.rs` (the `transcription: None` sites at ~8561/10345) OR the reborn deps that carry the middleware — CONFIRM-FIRST which path the Slack turn actually uses.
- Test: unit test with `MockProvider`.

**Interfaces:**
- Consumes: `slack_audio_attachments` (Task 3); `TranscriptionMiddleware::process(&mut [IncomingAttachment], &mut String)`.
- Produces: before the agent turn runs, the Slack message's `content` reflects the transcribed audio (or a fail-soft placeholder).

**Confirm-first:**
- `grep -n "transcription" src/bridge/router.rs crates/ironclaw_reborn*/src/*.rs` — determine how the reborn Slack turn accesses (or should access) the `Option<Arc<TranscriptionMiddleware>>`. It already exists on `AgentDeps` (`src/agent/agent_loop.rs:510`) and is built in `main.rs`; thread that same `Arc` to the reborn Slack ingress (mirror how other optional deps reach it). The `transcription: None` at `router.rs:8561/10345` are the concrete "not wired" markers.

- [ ] **Step 1: Write the failing test** (audio attachment + empty content → transcribed content, via MockProvider)

```rust
#[tokio::test]
async fn slack_turn_transcribes_audio_to_content() {
    use ironclaw_common::{IncomingAttachment, AttachmentKind};
    let mw = TranscriptionMiddleware::new(Box::new(MockProvider::returning("hello there")));
    let mut atts = vec![IncomingAttachment {
        kind: AttachmentKind::Audio, mime_type: "audio/ogg".into(),
        data: b"OGG".to_vec(), extracted_text: None,
        id: "F1".into(), filename: None, size_bytes: None, source_url: None,
        storage_key: None, local_path: None, duration_secs: None,
    }];
    let mut content = String::new();
    apply_transcription(Some(&mw), &mut atts, &mut content).await;
    assert_eq!(content, "hello there");
}

#[tokio::test]
async fn slack_turn_failsoft_when_transcription_absent_or_errors() {
    let mut atts = vec![/* one audio attachment */];
    let mut content = String::new();
    apply_transcription(None, &mut atts, &mut content).await;      // no middleware
    assert_eq!(content, "[voice message — transcription unavailable]");
}
```

- [ ] **Step 2: Run → fail.**

- [ ] **Step 3: Implement `apply_transcription` (fail-soft wrapper) + call it on the Slack turn**

```rust
/// Fail-soft transcription for an inbound turn. Never panics; on absent
/// middleware or empty result for an audio-only message, leaves a placeholder.
pub(crate) async fn apply_transcription(
    mw: Option<&TranscriptionMiddleware>,
    attachments: &mut [ironclaw_common::IncomingAttachment],
    content: &mut String,
) {
    let has_audio = attachments.iter().any(|a| a.kind == ironclaw_common::AttachmentKind::Audio);
    if let Some(mw) = mw {
        mw.process(attachments, content).await;
    }
    if has_audio && content.trim().is_empty() {
        *content = "[voice message — transcription unavailable]".to_string();
    }
}
```
Call site (in the Slack turn assembly): after `slack_audio_attachments` produces the attachments and the event text is read into `content`, call `apply_transcription(self.transcription.as_deref(), &mut attachments, &mut content).await` before dispatching the agent turn. Thread the `Option<Arc<TranscriptionMiddleware>>` to the ingress per confirm-first (replace the `transcription: None` on the Slack path).

- [ ] **Step 4: Run → pass** (both tests).
- [ ] **Step 5: Commit**
```bash
git add crates/ironclaw_reborn_composition/src/<file>.rs src/bridge/router.rs
git commit -m "feat(slack): transcribe inbound audio to text on the reborn turn (fail-soft)"
```

---

### Task 5: Full build + integration test + gate

**Files:**
- Test: `crates/ironclaw_reborn_composition/tests/` (integration).

- [ ] **Step 1: Integration test** — a Slack event carrying an audio file, with a stub transport (download) and a `MockProvider` (STT), drives the ingress and asserts the assembled turn's text equals the transcription. Mirror an existing reborn Slack ingress test harness (`grep -rn "process_verified_webhook_immediate_ack\|handler_tests" crates/ironclaw_reborn_composition`).

- [ ] **Step 2: Gate**
```bash
~/.cargo/bin/cargo build -p ironclaw
~/.cargo/bin/cargo test -p ironclaw_reborn_composition slack
~/.cargo/bin/cargo clippy -p ironclaw_reborn_composition --tests 2>&1 | grep -E "warning|error" || echo "clippy clean"
grep -nE '\.unwrap\(|\.expect\(' <touched files> | grep -v test || echo "no prod panics"
```
Expected: all pass; clippy clean; no prod panics.

- [ ] **Step 3: Commit** any test-only additions.

---

### Task 6: Deploy + end-to-end verification

- [ ] **Step 1:** Rebuild the release binary (`~/.cargo/bin/cargo build --release -p ironclaw`) and redeploy via the existing deploy pattern (backup → stop → install → start → health), then re-clean `target/debug` afterward.
- [ ] **Step 2:** Ensure the voice-bridge is published to `127.0.0.1:8090` (Task 1) and the `TRANSCRIPTION_*` env is set (Task 2) before the restart.
- [ ] **Step 3: Manual e2e:** send a Slack voice message to the bot; confirm the agent responds to its spoken content (check that `content` was transcribed, not the placeholder). If it shows the placeholder, check bridge reachability + the transcription request shape from Task 1 Step 3.

---

## Self-Review

**Spec coverage:** networking (T1) ✓; config (T2) ✓; Slack audio extraction (T3) ✓; middleware wiring into the reborn turn (T4) ✓; fail-soft + size cap + no-secret-logging (T3/T4 constraints) ✓; tests unit+integration (T3/T4/T5) ✓; rollout + e2e (T6) ✓; out-of-scope (voice-out, OWUI, other channels, `speak` tool) — not implemented, per spec ✓.

**Placeholders / confirm-first:** T3 and T4 carry explicit confirm-first reads because the reborn Slack turn assembly is behind `process_verified_webhook_immediate_ack` (a trait → `NativeProductAdapterRunner`) and there is no existing Slack file-download to copy. Each names the exact grep, the exact interface to produce, and the concrete code (attachment construction, `apply_transcription`, the download recipe). These are in-situ lookups, not design gaps — same pattern as the episodic-memory plan.

**Type consistency:** `IncomingAttachment` fields, `AttachmentKind::Audio`, `TranscriptionMiddleware::process(&mut [IncomingAttachment], &mut String)`, `slack_audio_attachments(...) -> Vec<IncomingAttachment>`, and `apply_transcription(Option<&TranscriptionMiddleware>, &mut [IncomingAttachment], &mut String)` are used consistently across T3–T5.

**Watch items:** the bridge's transcription request shape vs the OpenAI-Whisper provider (T1 Step 3 records it); the exact reborn Slack turn-assembly insertion point and how the `TranscriptionMiddleware` `Arc` reaches it (T3/T4 confirm-first); Slack `files[]` mimetypes for voice notes.
