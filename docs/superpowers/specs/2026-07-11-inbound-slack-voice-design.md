# Inbound Slack Voice — Design (2026-07-11)

## Goal

Let IronClaw **understand voice messages sent on Slack**: transcribe inbound
Slack audio to text so the agent processes it as a normal text turn. Text
interaction is unchanged. There is **no voice output** — the agent replies in
text (per the agreed scope).

## Scope

**In scope**
- Speech-to-text for Slack voice messages / audio files, via the existing local
  voice-bridge (OpenAI-compatible `/v1/audio/transcriptions`).
- Wiring the already-built `TranscriptionMiddleware` into the reborn Slack turn
  path (today it is constructed but passed `None` on that path).
- The host↔bridge networking needed for IronClaw (host process) to reach the
  bridge (bridge currently lives only on OWUI's docker network).

**Out of scope (explicit)**
- Voice **output** / TTS on any channel (dropped by decision).
- OWUI voice — it already does its own client-side STT/TTS; the gateway does not
  transcribe for it.
- Other channels (Telegram, Signal, …). They may benefit for free *if* they
  already flow through the same middleware, but they are not a target and not
  tested here.
- Any `speak`/`transcribe` agent tool.

## Background — current state (verified)

- `TranscriptionMiddleware` exists (`crates/ironclaw_llm/src/transcription/mod.rs`):
  `new(provider)` + `process(...)` transcribes audio attachments on a message and
  replaces them with text. Ships with a `MockProvider` (tests) and OpenAI-Whisper
  / chat-completions providers.
- It is constructed at startup (`src/main.rs` ~1382) from `TranscriptionConfig`,
  and is a field on `AgentDeps` (`src/agent/agent_loop.rs` ~510).
- `TranscriptionConfig::resolve` already supports `TRANSCRIPTION_ENABLED`
  (tri-state), `TRANSCRIPTION_PROVIDER`, `TRANSCRIPTION_MODEL`,
  `TRANSCRIPTION_BASE_URL` (with SSRF validation that permits loopback).
- **Gap:** the bridge/reborn path passes `transcription: None`
  (`src/bridge/router.rs` ~8561/10345) — so the middleware is built but not
  invoked on the Slack/gateway flow.
- Slack is a **reborn** integration
  (`crates/ironclaw_reborn_composition/src/slack_*`): the Events API webhook
  `slack_serve.rs` (`/webhooks/slack/events`) dispatches to
  `NativeProductAdapterRunner`. `slack_serve.rs` shows no audio-attachment
  extraction today.
- The **voice-bridge** exposes an OpenAI-compatible audio API on `:8080` but only
  on OWUI's docker network (unpublished to the host). IronClaw runs on the host.

## Architecture / data flow

```
Slack voice message
  → Slack Events webhook (slack_serve)
  → [NEW] extract audio file ref from the event, download bytes via the Slack
          files API using the bot token → audio attachment on the inbound message
  → [WIRE] TranscriptionMiddleware.process(message)   (STT via voice-bridge)
          audio attachment  →  transcribed text
  → agent turn runs on text, exactly as a typed message
  → text reply back to Slack (unchanged; no audio)
```

## Components

1. **Networking (infra, no Rust).** Make the bridge reachable from the host —
   publish it to `127.0.0.1:8080` in the voice compose stack. Loopback keeps it
   off the LAN and satisfies the existing SSRF allowlist.

2. **Config (no Rust).** Enable + point transcription at the bridge:
   `TRANSCRIPTION_ENABLED=true`, `TRANSCRIPTION_PROVIDER=openai`,
   `TRANSCRIPTION_BASE_URL=http://127.0.0.1:8080/v1`,
   `TRANSCRIPTION_MODEL=whisper-1`, `TRANSCRIPTION_API_KEY=local`. Provider
   construction already exists in `config/transcription.rs`.

3. **Slack ingress audio extraction (new, reborn).** When a Slack event carries
   an audio file (voice message / uploaded audio), read the file reference from
   the event, download the bytes over the Slack files API with the bot token, and
   attach them as an audio `IncomingAttachment` on the message handed to the
   agent. Enforce a size cap.

4. **Wire the middleware into the reborn Slack turn (the core change).** Actually
   pass the constructed `TranscriptionMiddleware` into the Slack/reborn turn and
   invoke `process()` on the inbound message before the agent runs — replacing the
   `transcription: None` on that path.

## Error handling

Every path is **fail-soft** — a voice message must never crash or silently drop a
turn:
- STT failure, bridge unreachable, or unsupported audio format → replace the
  audio with a placeholder such as `[voice message — transcription unavailable]`
  and continue the turn on that text.
- Enforce an audio **size cap** (Slack events are already bounded at 1 MiB; cap
  the downloaded file similarly) to avoid unbounded downloads.
- Never log the bot token or raw audio bytes.

## Testing

- **Unit:** Slack audio-file extraction from a representative event payload
  (`files[]` with an audio mimetype) → an audio attachment.
- **Unit:** `TranscriptionMiddleware.process()` with the existing `MockProvider`
  (audio attachment in → text out; failure → placeholder).
- **Integration:** a Slack-event-with-audio drives the reborn ingress and the
  agent turn receives transcribed text (stub STT), asserting `process()` runs and
  the audio was replaced by text.

## Security

- The Slack file download uses the existing bot/egress credential; treat it like
  other secrets (no logging, no exposure).
- `TRANSCRIPTION_BASE_URL` SSRF validation already permits loopback, so the
  `127.0.0.1:8080` bridge is allowed; do not widen the allowlist.
- Size-cap the download; reject non-audio mimetypes early.

## Rollout

Local only (no PR): config + publish the bridge port + rebuild and redeploy the
`ironclaw` binary. Verify end-to-end by sending a Slack voice message and
confirming the agent responds to its content.

## Confirm-first (resolved during planning)

- Exact reborn Slack ingress assembly of the agent-turn message and the clean
  insertion point for `TranscriptionMiddleware.process()`.
- Slack's audio delivery shape: the event `files[]` entry, its authed
  `url_private_download`, and the download/auth mechanics already available in the
  reborn Slack code.
- Final host↔bridge networking choice (publish port vs. a host-reachable STT) and
  whether the bridge's `/v1/audio/transcriptions` matches the OpenAI-Whisper
  provider's request shape.
