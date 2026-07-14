# Inbound Slack Voice v2 — Design (2026-07-11, supersedes v1)

## Why v2

The v1 design (gateway-side STT: download the Slack audio bytes and run the
`TranscriptionMiddleware`) is **architecturally blocked** in the reborn v2 Slack
path — verified during implementation: `ironclaw_slack_v2_adapter::parse_slack_event`
assembles content synchronously with no LLM dep / no transport, and attachments
are deliberately reduced to metadata-only `ProductAttachmentDescriptor`s with the
private download URLs stripped (locked by a test). The byte-bearing attachment
STT needs never exists on that path; wiring it would be a cross-crate change that
fights a deliberate security decision.

**v2 uses Slack's own transcription instead.** Slack auto-transcribes native
voice clips and delivers the transcript as *metadata* on the file object
(`file.transcription.preview.content`). A transcript is metadata — exactly what
the descriptor model already carries — so surfacing it is small and
architecture-aligned: no voice-bridge, no byte download, no cross-crate seam, no
`ironclaw_llm` dependency.

## Scope

**In:** parse Slack's `file.transcription` and, when the message has no typed
text, use the transcript preview as the inbound message content — entirely within
`crates/ironclaw_slack_v2_adapter/src/payload.rs`.

**Out:** gateway-side STT (v1, shelved); voice output/TTS; OWUI (already does its
own STT; hardened separately by the self-heal timer); arbitrary uploaded audio
files (Slack only transcribes native voice clips — those would need a shim, not in
scope); the async transcript-ready follow-up (see Caveats).

## Change

1. Extend `SlackFile` with a `transcription` field:
   ```rust
   struct SlackFile { id, mimetype, name, size, transcription: Option<SlackTranscription> }
   struct SlackTranscription { status: Option<String>, preview: Option<SlackTranscriptionPreview> }
   struct SlackTranscriptionPreview { content: Option<String> }
   ```
   All `#[serde(default)]` / `Option` so non-audio events are unaffected.

2. In `parse_slack_event`, after computing `text` from `event.text`: if `text`
   is empty (trimmed) and a file carries a non-empty
   `transcription.preview.content`, use that as `text`. Helper:
   `fn slack_files_transcript(files: &Option<Vec<SlackFile>>) -> Option<String>`
   returning the first non-empty preview content.

## Error handling / caveats

- Fail-soft: no transcript present (e.g. `status: "processing"`, or a non-clip
  upload) → behavior unchanged (empty text + the existing audio descriptor). No
  panics; all new fields are optional.
- **Async caveat (documented, out of scope):** Slack transcription is generated
  asynchronously, so the first `message`/`file_share` event may arrive with
  `status: "processing"` and no content; the transcript lands slightly later via a
  file-update event or `files.info`. v2 uses the preview when present; catching the
  later update is a follow-up.
- Native voice clips only — Slack does not transcribe arbitrary uploaded audio.

## Testing

- Unit (in `payload.rs` tests): a Slack message event with empty `text` and a
  file carrying `transcription.preview.content` → parsed payload `text` equals the
  transcript.
- Unit: a message with typed text AND a transcript → typed text wins (transcript
  only fills empty text).
- Unit: an audio file with `status: "processing"` / no preview → `text` stays
  empty (no panic, behavior unchanged).

## Shelved from v1 (kept on the branch as building blocks, not wired)

- `slack_voice_attachments.rs` (audio byte download) and `slack_voice_transcription.rs`
  (`apply_transcription`) — only useful if a future descriptor-resolution seam is
  built; currently `#[allow(dead_code)]`.
- The `127.0.0.1:8090` voice-bridge host publish is no longer needed for Slack
  (OWUI reaches the bridge in-network); it can be reverted as cleanup.
