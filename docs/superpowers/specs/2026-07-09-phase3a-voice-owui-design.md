# Phase 3a — Local Voice in Open WebUI (Wyoming-first, HA-ready)

**Date:** 2026-07-09
**Status:** Approved design, pre-implementation
**Scope:** Add fully-local speech-to-text and text-to-speech to the IronClaw assistant, usable through Open WebUI (browser + phone PWA), with the speech engines run in their Home-Assistant-native (Wyoming) form so a later Phase 3b can plug Home Assistant in with zero engine rework.

## Problem / Goal

IronClaw has no voice. The assistant is text-only through OWUI. We want to **talk to it and hear it back**, fully on-device, without disturbing the GPU-resident model (`qwen3.6:27b`). The user may later run Home Assistant with hardware voice satellites, so the speech engines should be chosen and hosted such that HA can consume them directly in a future phase — but standing up Home Assistant itself is **out of scope here** (Phase 3b).

## Non-goals (Phase 3b or later)

- Installing/configuring Home Assistant, its Assist pipeline, or hardware voice satellites.
- Wake-word / always-listening.
- A custom PWA or voice-gateway broker (OWUI already provides the web/PWA voice UI and reaches the phone over Tailscale).
- GPU-accelerated STT/TTS (CPU is sufficient for turn-based voice and keeps the GPU free for qwen).

## Architecture

Run the speech engines in their **Wyoming-protocol** form (what Home Assistant consumes) and place a **thin OpenAI-compatible bridge** in front so OWUI — which does not speak Wyoming — can use the same engines. One set of models, two front doors: OWUI now (via the bridge), HA later (Wyoming direct).

```
OWUI (browser / phone PWA)                     Home Assistant (Phase 3b)
   │  OpenAI-compatible /v1/audio/*                   │  Wyoming (direct)
   ▼                                                  ▼
voice-bridge  ──Wyoming──►  wyoming-faster-whisper (STT, :10300)
(FastAPI,        └─────────►  wyoming-piper           (TTS, :10200)
 OpenAI-compat)
```

All components are Docker containers on the internal network, **CPU-only**, with **no new externally-exposed ports**. The phone reaches voice exactly as it already reaches chat: the OWUI PWA over Tailscale.

## Components

### 1. `wyoming-faster-whisper` (STT engine)
- Image: `rhasspy/wyoming-faster-whisper`, Wyoming on port 10300.
- Model: `base` or `small` int8 (CPU), en. Model cached in a named volume (download once, then offline-capable).
- Consumed by the bridge now; by Home Assistant Assist directly in 3b.

### 2. `wyoming-piper` (TTS engine)
- Image: `rhasspy/wyoming-piper`, Wyoming on port 10200.
- Voice: one natural en-US Piper voice (e.g. `en_US-lessac-medium`), cached in a named volume.
- Consumed by the bridge now; by HA directly in 3b.

### 3. `voice-bridge` (OpenAI-compatible front door for OWUI)
- A **thin custom FastAPI service** (~150 lines), auditable and all-local — the same "small local shim" pattern already used for `msb-mcp-shim.js`. No mystery third-party dependency. (Build-vs-adopt: if a mature off-the-shelf Wyoming→OpenAI bridge is found solid at plan time, it may be substituted; the custom shim is the default.)
- Endpoints:
  - `POST /v1/audio/transcriptions` (OpenAI STT shape: multipart `file` + `model`) → transcode input to 16 kHz mono PCM (ffmpeg) → Wyoming `AudioStart`/`AudioChunk`/`AudioStop` to `wyoming-faster-whisper` → return `{ "text": ... }`.
  - `POST /v1/audio/speech` (OpenAI TTS shape: json `model`, `input`, `voice`, `response_format`) → Wyoming `Synthesize` to `wyoming-piper` → assemble PCM → encode to WAV (or MP3) → return audio bytes.
- The **only substantive logic is audio format conversion** (ffmpeg): OWUI sends webm/opus/wav; Wyoming wants raw PCM; Piper returns PCM; OWUI wants WAV/MP3. Everything else is thin protocol glue over the `wyoming` Python client library.
- Accepts (and ignores/validates) a shared dummy API key that OWUI passes. Internal-network only; no external exposure.

### 4. OWUI wiring (config only)
- `AUDIO_STT_ENGINE=openai`, `AUDIO_STT_OPENAI_API_BASE_URL=http://voice-bridge:<port>/v1`, STT model name, shared key.
- `AUDIO_TTS_ENGINE=openai`, `AUDIO_TTS_OPENAI_API_BASE_URL=http://voice-bridge:<port>/v1`, TTS model + voice name, shared key.
- Disable OWUI's built-in Whisper (`WHISPER_MODEL`) so there is no redundant second STT.
- No other OWUI changes.

## Data flow (one voice turn)

1. User taps the mic in OWUI (browser / phone PWA), speaks → OWUI records (webm/opus).
2. OWUI `POST /v1/audio/transcriptions` → bridge transcodes → PCM → Wyoming → `wyoming-faster-whisper` → text → bridge returns `{text}`.
3. OWUI places the text in the chat input and sends it to IronClaw over the existing chat path.
4. IronClaw replies with text.
5. If read-aloud is enabled, OWUI `POST /v1/audio/speech` with the reply → bridge → Wyoming → `wyoming-piper` → PCM → WAV → bridge returns audio.
6. OWUI plays the audio.

## Error handling — voice never breaks text chat

- Engine down / bridge unreachable / transcode failure / timeout → the bridge returns a clean HTTP error (4xx/5xx with a message) and OWUI surfaces a voice hiccup, but **typing still works**.
- Empty transcript → return empty `text` (OWUI no-ops).
- The bridge sets sane connect/read timeouts to the Wyoming engines so a stuck engine can't hang a request indefinitely.
- The bridge never crashes on a single bad request — each request is isolated.

## Testing

1. **Bridge integration (engines up):** POST a known short WAV to `/v1/audio/transcriptions` → assert the expected transcript (allowing minor variance); POST text to `/v1/audio/speech` → assert valid WAV bytes (RIFF header + non-trivial length). Small pytest/shell harness runnable against the running stack.
2. **OWUI round-trip:** in OWUI, mic → transcript appears in the input; enable read-aloud → hear the Piper voice.
3. **End-to-end:** a full spoken conversation with IronClaw in OWUI on **desktop and the phone PWA** over Tailscale.
4. **Resource guard:** `nvidia-smi` and `ollama ps` unchanged before/after — STT/TTS stay on CPU, `qwen3.6:27b` undisturbed on the GPU.

## Security / locality

- All components on the internal Docker network; **no new externally-exposed ports**. Phone access is via the existing OWUI-over-Tailscale PWA.
- Models download once into named volumes, then run offline.
- The bridge is internal-only; the shared API key is a formality OWUI requires, not a security boundary (the network isolation is).

## Deliverable

Talking to IronClaw by voice in OWUI (desktop + phone PWA), fully local, GPU untouched — with `wyoming-piper` + `wyoming-faster-whisper` already proven in daily use and ready for Home Assistant to consume directly in Phase 3b.
