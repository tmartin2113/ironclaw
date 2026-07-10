# Phase 3a — Local Voice in Open WebUI (Wyoming-first) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add fully-local speech-to-text and text-to-speech to the IronClaw assistant, usable by voice through Open WebUI (browser + phone PWA), with the engines in Home-Assistant-native (Wyoming) form so Phase 3b can consume them with no rework.

**Architecture:** Two Wyoming engine containers (`wyoming-faster-whisper`, `wyoming-piper`) plus a thin custom FastAPI `voice-bridge` that exposes an OpenAI-compatible `/v1/audio/*` API translating to Wyoming. OWUI's STT/TTS point at the bridge. All CPU, all on an internal Docker network, no externally-exposed ports.

**Tech Stack:** Docker + Docker Compose, Python 3.11 / FastAPI / uvicorn, the `wyoming` client library, ffmpeg, Open WebUI.

**Spec:** `docs/superpowers/specs/2026-07-09-phase3a-voice-owui-design.md`

## Global Constraints

- **All local, CPU-only.** No voice container may request the GPU (no `deploy.resources.devices` / `--gpus`). The GPU stays reserved for `qwen3.6:27b`.
- **No externally-reachable ports.** Voice containers publish ports only on `127.0.0.1` (loopback, for host-side tests/debug) or not at all — never `0.0.0.0` / a tailnet IP.
- **Voice failure must never break text chat.** Every bridge endpoint returns a clean HTTP error on failure; it never hangs (bounded timeouts) and never crashes the process on one bad request.
- **Models download once** into named Docker volumes, then run offline.
- **Work directory:** everything lives under `~/tool-integrations/voice/` (the box's ops-artifact home). This is NOT the Rust crate.
- **Ports:** whisper Wyoming `10300`, piper Wyoming `10200`, bridge HTTP `8080` (in-network name `voice-bridge:8080`). Engine ports are published on `127.0.0.1` for tests; the bridge is not published (OWUI reaches it over the shared network).
- Commit after every task with the exact message given.

## File Structure

```
~/tool-integrations/voice/
├── docker-compose.yml            # wyoming-piper, wyoming-faster-whisper, voice-bridge; voice_net; volumes
├── voice-bridge/
│   ├── app.py                    # FastAPI: /health, /v1/audio/transcriptions, /v1/audio/speech
│   ├── audio.py                  # ffmpeg decode → PCM; PCM → WAV/MP3 encode (pure functions)
│   ├── wyoming_bridge.py         # transcribe()/synthesize() over the wyoming client
│   ├── requirements.txt
│   ├── Dockerfile                # python:3.11-slim + ffmpeg + app
│   └── tests/
│       ├── test_audio.py         # unit: encode/decode, no engines needed
│       └── test_integration.py   # integration: TTS→STT round-trip against running engines
├── owui-audio-config.md          # exact OWUI Settings → Audio values
├── deploy-voice.sh               # up the stack + connect owui + health
└── README.md                     # how it fits; Phase 3b (Home Assistant) note
```

---

### Task 1: Stand up the two Wyoming engines

**Files:**
- Create: `~/tool-integrations/voice/docker-compose.yml` (engines only; bridge added in Task 6)

**Interfaces:**
- Produces: `wyoming-faster-whisper` reachable at `tcp://127.0.0.1:10300` (host) / `tcp://wyoming-faster-whisper:10300` (voice_net); `wyoming-piper` at `tcp://127.0.0.1:10200` / `tcp://wyoming-piper:10200`.

- [ ] **Step 1: Write the compose file (engines only)**

`~/tool-integrations/voice/docker-compose.yml`:
```yaml
name: ironclaw-voice

networks:
  voice_net:
    name: voice_net

volumes:
  whisper-data:
  piper-data:

services:
  wyoming-faster-whisper:
    image: rhasspy/wyoming-faster-whisper:latest
    container_name: wyoming-faster-whisper
    restart: unless-stopped
    command: ["--model", "small-int8", "--language", "en", "--uri", "tcp://0.0.0.0:10300", "--data-dir", "/data"]
    volumes:
      - whisper-data:/data
    networks: [voice_net]
    ports:
      - "127.0.0.1:10300:10300"   # loopback only, for host tests/debug

  wyoming-piper:
    image: rhasspy/wyoming-piper:latest
    container_name: wyoming-piper
    restart: unless-stopped
    command: ["--voice", "en_US-lessac-medium", "--uri", "tcp://0.0.0.0:10200", "--data-dir", "/data"]
    volumes:
      - piper-data:/data
    networks: [voice_net]
    ports:
      - "127.0.0.1:10200:10200"   # loopback only, for host tests/debug
```

- [ ] **Step 2: Bring the engines up**

Run: `cd ~/tool-integrations/voice && docker compose up -d wyoming-faster-whisper wyoming-piper`
Expected: both containers pull, download their model into the volume (first run may take a minute), and reach `running`.

- [ ] **Step 3: Verify they are up and listening**

Run: `docker compose ps && (ss -ltn | grep -E '127.0.0.1:(10200|10300)')`
Expected: both services `running`; both loopback ports `LISTEN`.

- [ ] **Step 4: Commit**

```bash
cd ~/tool-integrations/voice
git init -q 2>/dev/null; git add docker-compose.yml
git commit -q -m "feat(voice): wyoming-piper + wyoming-faster-whisper engines"
```
(If this dir isn't a git repo and you don't want one, skip git and note the file is saved. The box keeps `~/tool-integrations` unversioned by default — check with the user; the commands above are safe either way.)

---

### Task 2: Bridge scaffold + `/health`

**Files:**
- Create: `voice-bridge/app.py`, `voice-bridge/requirements.txt`, `voice-bridge/tests/test_audio.py`

**Interfaces:**
- Produces: FastAPI `app` in `voice-bridge/app.py` with `GET /health` → `{"status":"ok"}`.

- [ ] **Step 1: Write requirements**

`voice-bridge/requirements.txt`:
```
fastapi==0.115.*
uvicorn==0.32.*
python-multipart==0.0.*
wyoming==1.5.*
httpx==0.27.*
pytest==8.*
```

- [ ] **Step 2: Create a venv and install (host-side dev)**

Run:
```bash
cd ~/tool-integrations/voice/voice-bridge
python3 -m venv .venv && . .venv/bin/activate && pip -q install -r requirements.txt
command -v ffmpeg >/dev/null || { echo "ffmpeg missing — install: sudo apt-get install -y ffmpeg"; }
```
Expected: install succeeds; ffmpeg present (needed by Task 3 tests).

- [ ] **Step 3: Write the failing test**

`voice-bridge/tests/test_audio.py`:
```python
from fastapi.testclient import TestClient
from app import app

client = TestClient(app)

def test_health():
    r = client.get("/health")
    assert r.status_code == 200
    assert r.json() == {"status": "ok"}
```

- [ ] **Step 4: Run it to see it fail**

Run: `cd ~/tool-integrations/voice/voice-bridge && . .venv/bin/activate && PYTHONPATH=. pytest tests/test_audio.py::test_health -q`
Expected: FAIL — `ModuleNotFoundError: app` / app has no routes.

- [ ] **Step 5: Write minimal app**

`voice-bridge/app.py`:
```python
import os
from fastapi import FastAPI

STT_URI = os.environ.get("STT_URI", "tcp://wyoming-faster-whisper:10300")
TTS_URI = os.environ.get("TTS_URI", "tcp://wyoming-piper:10200")

app = FastAPI(title="ironclaw voice-bridge")


@app.get("/health")
def health():
    return {"status": "ok"}
```

- [ ] **Step 6: Run it to see it pass**

Run: `PYTHONPATH=. pytest tests/test_audio.py::test_health -q`
Expected: PASS.

- [ ] **Step 7: Commit**

```bash
git add voice-bridge/requirements.txt voice-bridge/app.py voice-bridge/tests/test_audio.py
git commit -q -m "feat(voice): bridge scaffold + health"
```

---

### Task 3: Audio helpers (decode → PCM, encode PCM → WAV/MP3)

**Files:**
- Create: `voice-bridge/audio.py`
- Modify: `voice-bridge/tests/test_audio.py` (add cases)

**Interfaces:**
- Produces:
  - `audio.to_pcm16k_mono(data: bytes) -> bytes` — decode any container (webm/opus/wav/mp3) to 16 kHz mono s16le PCM via ffmpeg. Raises `ValueError` on decode failure.
  - `audio.pcm_to_wav(pcm: bytes, rate: int = 22050, width: int = 2, channels: int = 1) -> bytes`
  - `audio.pcm_to_mp3(pcm: bytes, rate: int = 22050) -> bytes` (ffmpeg encode)

- [ ] **Step 1: Write the failing tests**

Append to `voice-bridge/tests/test_audio.py`:
```python
import io, wave
import audio


def _sine_wav(rate=16000, secs=0.2):
    import math, struct
    buf = io.BytesIO()
    with wave.open(buf, "wb") as w:
        w.setnchannels(1); w.setsampwidth(2); w.setframerate(rate)
        frames = b"".join(
            struct.pack("<h", int(3000 * math.sin(2 * math.pi * 440 * i / rate)))
            for i in range(int(rate * secs))
        )
        w.writeframes(frames)
    return buf.getvalue()


def test_pcm_to_wav_has_riff_header_and_length():
    pcm = b"\x00\x01" * 8000  # 0.5s @16k mono s16le
    wav = audio.pcm_to_wav(pcm, rate=16000)
    assert wav[:4] == b"RIFF" and wav[8:12] == b"WAVE"
    assert len(wav) > len(pcm)  # header added


def test_to_pcm16k_mono_decodes_wav():
    pcm = audio.to_pcm16k_mono(_sine_wav())
    assert len(pcm) > 1000  # non-trivial PCM out


def test_to_pcm16k_mono_rejects_garbage():
    import pytest
    with pytest.raises(ValueError):
        audio.to_pcm16k_mono(b"not audio at all")
```

- [ ] **Step 2: Run → fail**

Run: `PYTHONPATH=. pytest tests/test_audio.py -q -k "pcm or decode or garbage"`
Expected: FAIL — `ModuleNotFoundError: audio`.

- [ ] **Step 3: Implement `audio.py`**

`voice-bridge/audio.py`:
```python
import io
import subprocess
import wave


def to_pcm16k_mono(data: bytes) -> bytes:
    """Decode arbitrary audio to 16 kHz mono signed-16-bit little-endian PCM."""
    proc = subprocess.run(
        ["ffmpeg", "-hide_banner", "-loglevel", "error",
         "-i", "pipe:0", "-ac", "1", "-ar", "16000", "-f", "s16le", "pipe:1"],
        input=data, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    if proc.returncode != 0 or not proc.stdout:
        detail = proc.stderr.decode("utf-8", "replace")[:200]
        raise ValueError(f"audio decode failed: {detail}")
    return proc.stdout


def pcm_to_wav(pcm: bytes, rate: int = 22050, width: int = 2, channels: int = 1) -> bytes:
    buf = io.BytesIO()
    with wave.open(buf, "wb") as w:
        w.setnchannels(channels)
        w.setsampwidth(width)
        w.setframerate(rate)
        w.writeframes(pcm)
    return buf.getvalue()


def pcm_to_mp3(pcm: bytes, rate: int = 22050) -> bytes:
    proc = subprocess.run(
        ["ffmpeg", "-hide_banner", "-loglevel", "error",
         "-f", "s16le", "-ac", "1", "-ar", str(rate), "-i", "pipe:0",
         "-f", "mp3", "-b:a", "64k", "pipe:1"],
        input=pcm, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    if proc.returncode != 0 or not proc.stdout:
        detail = proc.stderr.decode("utf-8", "replace")[:200]
        raise ValueError(f"mp3 encode failed: {detail}")
    return proc.stdout
```

- [ ] **Step 4: Run → pass**

Run: `PYTHONPATH=. pytest tests/test_audio.py -q`
Expected: PASS (all audio tests + health).

- [ ] **Step 5: Commit**

```bash
git add voice-bridge/audio.py voice-bridge/tests/test_audio.py
git commit -q -m "feat(voice): ffmpeg audio decode/encode helpers"
```

---

### Task 4: Wyoming client — `transcribe()` and `synthesize()`

**Files:**
- Create: `voice-bridge/wyoming_bridge.py`

**Interfaces:**
- Consumes: `wyoming` client library; engines from Task 1.
- Produces:
  - `async wyoming_bridge.transcribe(pcm16k: bytes, uri: str, timeout: float = 30.0) -> str`
  - `async wyoming_bridge.synthesize(text: str, uri: str, timeout: float = 30.0) -> tuple[bytes, int]` returns `(pcm, rate)`

- [ ] **Step 1: Implement `wyoming_bridge.py`**

`voice-bridge/wyoming_bridge.py`:
```python
import asyncio

from wyoming.client import AsyncClient
from wyoming.asr import Transcribe, Transcript
from wyoming.audio import AudioChunk, AudioStart, AudioStop
from wyoming.tts import Synthesize

_CHUNK_BYTES = 1600 * 2  # 100 ms of 16 kHz s16le mono


async def transcribe(pcm16k: bytes, uri: str, timeout: float = 30.0) -> str:
    async def _run() -> str:
        async with AsyncClient.from_uri(uri) as client:
            await client.write_event(Transcribe(language="en").event())
            await client.write_event(AudioStart(rate=16000, width=2, channels=1).event())
            for i in range(0, len(pcm16k), _CHUNK_BYTES):
                chunk = pcm16k[i:i + _CHUNK_BYTES]
                await client.write_event(
                    AudioChunk(rate=16000, width=2, channels=1, audio=chunk).event()
                )
            await client.write_event(AudioStop().event())
            while True:
                event = await client.read_event()
                if event is None:
                    raise RuntimeError("STT connection closed before transcript")
                if Transcript.is_type(event.type):
                    return Transcript.from_event(event).text
    return await asyncio.wait_for(_run(), timeout)


async def synthesize(text: str, uri: str, timeout: float = 30.0) -> tuple[bytes, int]:
    async def _run() -> tuple[bytes, int]:
        async with AsyncClient.from_uri(uri) as client:
            await client.write_event(Synthesize(text=text).event())
            pcm = bytearray()
            rate = 22050
            got_audio = False
            while True:
                event = await client.read_event()
                if event is None:
                    break
                if AudioStart.is_type(event.type):
                    rate = AudioStart.from_event(event).rate
                elif AudioChunk.is_type(event.type):
                    pcm += AudioChunk.from_event(event).audio
                    got_audio = True
                elif AudioStop.is_type(event.type):
                    break
            if not got_audio:
                raise RuntimeError("TTS produced no audio")
            return bytes(pcm), rate
    return await asyncio.wait_for(_run(), timeout)
```

- [ ] **Step 2: Commit** (exercised via the endpoints + integration test in Tasks 5–6)

```bash
git add voice-bridge/wyoming_bridge.py
git commit -q -m "feat(voice): wyoming transcribe/synthesize client"
```

---

### Task 5: OpenAI-compatible endpoints on the bridge

**Files:**
- Modify: `voice-bridge/app.py`

**Interfaces:**
- Consumes: `audio` (Task 3), `wyoming_bridge` (Task 4), `STT_URI`/`TTS_URI` (Task 2).
- Produces: `POST /v1/audio/transcriptions` → `{"text": str}`; `POST /v1/audio/speech` → audio bytes (`audio/wav` or `audio/mpeg`).

- [ ] **Step 1: Extend `app.py`**

Replace `voice-bridge/app.py` with:
```python
import os
from fastapi import FastAPI, File, Form, HTTPException, Response, UploadFile
from pydantic import BaseModel

import audio
import wyoming_bridge

STT_URI = os.environ.get("STT_URI", "tcp://wyoming-faster-whisper:10300")
TTS_URI = os.environ.get("TTS_URI", "tcp://wyoming-piper:10200")

app = FastAPI(title="ironclaw voice-bridge")


@app.get("/health")
def health():
    return {"status": "ok"}


@app.post("/v1/audio/transcriptions")
async def transcriptions(file: UploadFile = File(...), model: str = Form("whisper-1")):
    raw = await file.read()
    try:
        pcm = audio.to_pcm16k_mono(raw)
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e))
    try:
        text = await wyoming_bridge.transcribe(pcm, STT_URI)
    except Exception as e:  # engine down / timeout — never 200 on failure
        raise HTTPException(status_code=502, detail=f"STT engine error: {e}")
    return {"text": text}


class SpeechRequest(BaseModel):
    model: str = "tts-1"
    input: str
    voice: str = "default"
    response_format: str = "mp3"


@app.post("/v1/audio/speech")
async def speech(req: SpeechRequest):
    if not req.input.strip():
        raise HTTPException(status_code=400, detail="empty input")
    try:
        pcm, rate = await wyoming_bridge.synthesize(req.input, TTS_URI)
    except Exception as e:
        raise HTTPException(status_code=502, detail=f"TTS engine error: {e}")
    if req.response_format == "wav":
        return Response(content=audio.pcm_to_wav(pcm, rate=rate), media_type="audio/wav")
    return Response(content=audio.pcm_to_mp3(pcm, rate=rate), media_type="audio/mpeg")
```

- [ ] **Step 2: Sanity-run the app against the live engines (from Task 1, on 127.0.0.1)**

Run:
```bash
cd ~/tool-integrations/voice/voice-bridge && . .venv/bin/activate
STT_URI=tcp://127.0.0.1:10300 TTS_URI=tcp://127.0.0.1:10200 \
  uvicorn app:app --port 8099 &
sleep 2
curl -s http://127.0.0.1:8099/health
curl -s -X POST http://127.0.0.1:8099/v1/audio/speech \
  -H 'content-type: application/json' \
  -d '{"input":"voice bridge online","response_format":"wav"}' --output /tmp/tts.wav
head -c 4 /tmp/tts.wav; echo; ls -l /tmp/tts.wav
kill %1
```
Expected: `{"status":"ok"}`, `/tmp/tts.wav` starts with `RIFF` and is > 1 KB.

- [ ] **Step 3: Commit**

```bash
git add voice-bridge/app.py
git commit -q -m "feat(voice): OpenAI-compatible /v1/audio/{transcriptions,speech}"
```

---

### Task 6: Integration test — TTS→STT round-trip

**Files:**
- Create: `voice-bridge/tests/test_integration.py`

**Interfaces:**
- Consumes: the running engines on `127.0.0.1:10200/10300` (Task 1); the FastAPI `app`.

- [ ] **Step 1: Write the round-trip test**

`voice-bridge/tests/test_integration.py`:
```python
"""Integration: requires the Wyoming engines up on 127.0.0.1 (Task 1).

Synthesize a phrase with Piper, feed the audio back to Whisper, and assert the
transcript contains the key word. Self-contained — no pre-recorded fixtures.
"""
import os
os.environ["STT_URI"] = "tcp://127.0.0.1:10300"
os.environ["TTS_URI"] = "tcp://127.0.0.1:10200"

from fastapi.testclient import TestClient
from app import app

client = TestClient(app)


def test_speech_returns_wav():
    r = client.post("/v1/audio/speech", json={"input": "testing one two three", "response_format": "wav"})
    assert r.status_code == 200
    assert r.content[:4] == b"RIFF"
    assert len(r.content) > 1000


def test_tts_then_stt_roundtrip():
    tts = client.post("/v1/audio/speech", json={"input": "the quick brown fox", "response_format": "wav"})
    assert tts.status_code == 200
    stt = client.post(
        "/v1/audio/transcriptions",
        files={"file": ("speech.wav", tts.content, "audio/wav")},
        data={"model": "whisper-1"},
    )
    assert stt.status_code == 200
    text = stt.json()["text"].lower()
    assert "fox" in text or "brown" in text  # allow minor ASR variance
```

- [ ] **Step 2: Run it (engines must be up from Task 1)**

Run: `cd ~/tool-integrations/voice/voice-bridge && . .venv/bin/activate && PYTHONPATH=. pytest tests/test_integration.py -q`
Expected: PASS (first run may be slow while Whisper warms).

- [ ] **Step 3: Commit**

```bash
git add voice-bridge/tests/test_integration.py
git commit -q -m "test(voice): TTS→STT round-trip integration"
```

---

### Task 7: Containerize the bridge + add it to the stack

**Files:**
- Create: `voice-bridge/Dockerfile`
- Modify: `docker-compose.yml` (add `voice-bridge` service)

**Interfaces:**
- Produces: `voice-bridge` container on `voice_net`, reachable in-network at `http://voice-bridge:8080`.

- [ ] **Step 1: Write the Dockerfile**

`voice-bridge/Dockerfile`:
```dockerfile
FROM python:3.11-slim
RUN apt-get update && apt-get install -y --no-install-recommends ffmpeg curl \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY requirements.txt .
RUN pip install --no-cache-dir -r requirements.txt
COPY app.py audio.py wyoming_bridge.py ./
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --retries=3 \
  CMD curl -fsS http://127.0.0.1:8080/health || exit 1
CMD ["uvicorn", "app:app", "--host", "0.0.0.0", "--port", "8080"]
```

- [ ] **Step 2: Add the bridge service to `docker-compose.yml`**

Under `services:` add:
```yaml
  voice-bridge:
    build: ./voice-bridge
    container_name: voice-bridge
    restart: unless-stopped
    environment:
      - STT_URI=tcp://wyoming-faster-whisper:10300
      - TTS_URI=tcp://wyoming-piper:10200
    depends_on: [wyoming-faster-whisper, wyoming-piper]
    networks: [voice_net]
    # no ports: reachable only in-network (OWUI joins voice_net in Task 8)
```

- [ ] **Step 3: Build + bring up the whole stack**

Run: `cd ~/tool-integrations/voice && docker compose up -d --build`
Expected: `voice-bridge` builds and reaches `healthy`; all three services `running`.

- [ ] **Step 4: Verify the bridge in-network**

Run: `docker run --rm --network voice_net curlimages/curl -fsS http://voice-bridge:8080/health`
Expected: `{"status":"ok"}`.

- [ ] **Step 5: Commit**

```bash
git add voice-bridge/Dockerfile docker-compose.yml
git commit -q -m "feat(voice): containerize bridge + full compose stack"
```

---

### Task 8: Wire Open WebUI to the bridge

**Files:**
- Create: `owui-audio-config.md` (the exact values, for the record)

**Interfaces:**
- Consumes: `voice-bridge:8080` on `voice_net`.

**Confirm first:** `docker inspect ironclaw-owui --format '{{range $k,$v := .NetworkSettings.Networks}}{{$k}} {{end}}'` — OWUI is on `bridge`; it must also join `voice_net` to resolve `voice-bridge`.

- [ ] **Step 1: Join OWUI to the voice network (non-destructive)**

Run: `docker network connect voice_net ironclaw-owui`
Then verify: `docker exec ironclaw-owui curl -fsS http://voice-bridge:8080/health`
Expected: `{"status":"ok"}` (OWUI can now reach the bridge by name).

- [ ] **Step 2: Configure OWUI audio (admin UI, persists in the OWUI DB)**

In OWUI → **Admin Settings → Audio**:
- **STT:** Engine = `OpenAI`; Base URL = `http://voice-bridge:8080/v1`; API Key = `local` (any non-empty); Model = `whisper-1`.
- **TTS:** Engine = `OpenAI`; Base URL = `http://voice-bridge:8080/v1`; API Key = `local`; Model = `tts-1`; Voice = `default`; Response format = `mp3`.
- Save.

Record the exact values in `owui-audio-config.md` for reproducibility (they persist in `ironclaw-owui-data`, so they survive restarts but not a volume wipe).

- [ ] **Step 3: Disable OWUI's built-in Whisper (avoid a redundant second STT)**

OWUI now routes STT to the bridge, so the built-in `WHISPER_MODEL` engine is unused. Leave the env var (harmless) but confirm the STT engine selector is `OpenAI`, not `Local Whisper`, in the Audio settings. No container recreate needed.

- [ ] **Step 4: Verify from the OWUI UI**

In an OWUI chat: click the microphone, say a sentence → the transcript appears in the input. Send it; enable "read aloud" on the reply → you hear the Piper voice.
Expected: both directions work.

- [ ] **Step 5: Commit the config record**

```bash
cd ~/tool-integrations/voice
git add owui-audio-config.md
git commit -q -m "docs(voice): OWUI audio config wired to the bridge"
```

**Durability note (write into `owui-audio-config.md`):** `docker network connect` persists until `ironclaw-owui` is *recreated* (e.g. an OWUI image update). After any OWUI recreate, re-run `docker network connect voice_net ironclaw-owui`. Capture OWUI's full `docker run` command into a start script that includes `--network voice_net` when you next touch it.

---

### Task 9: End-to-end verification + docs + deploy script

**Files:**
- Create: `deploy-voice.sh`, `README.md`

**Interfaces:** none new.

- [ ] **Step 1: End-to-end voice conversation**

- Desktop: open OWUI, hold a spoken back-and-forth with IronClaw (mic in, Piper out).
- Phone: open the OWUI PWA over Tailscale, repeat. Confirm mic capture + playback work on mobile.

- [ ] **Step 2: Resource guard — GPU/qwen undisturbed**

Run: `nvidia-smi --query-gpu=memory.used --format=csv,noheader && docker exec snflwr-ollama ollama ps 2>/dev/null || ollama ps`
Expected: GPU memory ≈ unchanged from before voice (qwen still resident, 100% GPU); the voice containers show only CPU/RAM use (`docker stats --no-stream wyoming-piper wyoming-faster-whisper voice-bridge`).

- [ ] **Step 3: Write `deploy-voice.sh`**

`~/tool-integrations/voice/deploy-voice.sh`:
```bash
#!/bin/bash
# Bring up the local voice stack and wire OWUI to it. Idempotent.
set -euo pipefail
cd "$(dirname "$0")"
docker compose up -d --build
# ensure OWUI can resolve the bridge
docker network connect voice_net ironclaw-owui 2>/dev/null || true
echo "== health =="
docker run --rm --network voice_net curlimages/curl -fsS http://voice-bridge:8080/health && echo
echo "OWUI audio config is set in the OWUI admin UI (see owui-audio-config.md); persists in ironclaw-owui-data."
```
Run: `chmod +x deploy-voice.sh`

- [ ] **Step 4: Write `README.md`**

`~/tool-integrations/voice/README.md`:
```markdown
# IronClaw local voice (Phase 3a)

Local STT/TTS for the IronClaw assistant, used through Open WebUI (browser + phone PWA).

- `wyoming-faster-whisper` (STT) + `wyoming-piper` (TTS): CPU, Wyoming protocol, model volumes.
- `voice-bridge` (FastAPI): OpenAI-compatible `/v1/audio/*` front door so OWUI can use the engines.
- OWUI Audio settings → STT/TTS = OpenAI → `http://voice-bridge:8080/v1`.

Bring up: `./deploy-voice.sh`. Tests: `cd voice-bridge && . .venv/bin/activate && PYTHONPATH=. pytest -q` (engines must be up).

## Phase 3b — Home Assistant (later)
The Wyoming engines here are exactly what HA's Assist consumes. When you stand up
Home Assistant, point its Assist STT/TTS at `wyoming-faster-whisper:10300` /
`wyoming-piper:10200` on `voice_net`, wire IronClaw in as the conversation agent,
and add hardware voice satellites. No engine rework — this stack is HA-ready.
```

- [ ] **Step 5: Commit**

```bash
cd ~/tool-integrations/voice
git add deploy-voice.sh README.md
git commit -q -m "docs(voice): deploy script + README (incl. Phase 3b HA note)"
```

---

## Self-Review

**Spec coverage:** engines (T1) ✓; bridge STT+TTS OpenAI shim (T2–T6) ✓; OWUI wiring incl. disabling built-in whisper (T8) ✓; CPU-only / no external ports / voice-never-breaks-chat constraints (compose + endpoint error handling) ✓; testing bridge/round-trip/e2e/resource-guard (T6, T9) ✓; phone PWA (T9) ✓; HA-3b out-of-scope note (T9 README) ✓; security/locality (loopback-only ports, internal net) ✓.

**Placeholders:** none — every step has concrete files, code, and commands.

**Type consistency:** `to_pcm16k_mono`/`pcm_to_wav`/`pcm_to_mp3` (audio.py) and `transcribe`/`synthesize` (wyoming_bridge.py) are used with the same signatures in app.py and the tests. `STT_URI`/`TTS_URI` names consistent across app.py, compose, and tests.

**Open risks to watch at execution time (not blockers):**
- `wyoming` library API (event class names / `AsyncClient.from_uri`) may differ slightly by version — verify against the installed `wyoming==1.5.*` at Task 4; adjust imports if the API moved.
- OWUI's OpenAI-TTS default `response_format` — if OWUI sends `mp3`, the bridge already encodes mp3; if it sends `wav`, also handled.
- If `~/tool-integrations/voice` should stay unversioned, skip the `git` steps (they're local-only convenience).
