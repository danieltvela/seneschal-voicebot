# Seneschal model services

Docker Compose definitions for the local LLM / STT / TTS servers used by
Seneschal. These services were moved here from the previous host-level
`docker-compose.yml` so the voice assistant stack can be versioned and
operated alongside the application.

The compose file contains **no host paths, tokens or credentials**. Every
machine-specific value is read from environment variables in
[`docker/.env`](#configuration), which is git-ignored.

The file defines **two vendor profiles**:

| Profile  | Model family | LLM | STT | TTS |
|----------|--------------|-----|-----|-----|
| `qwen`   | Qwen         | Qwen3.8-Flash-Next FP4 (TP=1) | Qwen3-ASR 1.7B (`qwen-asr`) | Qwen3-TTS 1.7B Base (`qwen-tts`) |
| `nvidia` | NVIDIA       | Gemma 4 31B IT NVFP4 (TP=2) | Nemotron 3.5 ASR Streaming 0.6B (`nemotron-asr`) | Magpie TTS Multilingual 357M (`magpie-tts`) |

Start one profile at a time. Both profiles are complete stacks, but they use
the GPUs differently. In `qwen` the LLM runs on the primary GPU and the
STT/TTS services share the secondary GPU. In `nvidia` the LLM spans **both**
GPUs with TP=2, and each voice service owns one GPU: STT the primary, TTS the
secondary. The LLM caps itself at 0.85 of each card so the voice services fit
in the remaining ~14 GiB. Their LLM ports differ (`8005` for qwen, `8007` for
nvidia), but both publish TTS on `8025`, so they cannot run simultaneously.

> The Gemma 4 checkpoint is NVIDIA's FP4 quantization of a Google model, and
> the Qwen3.8 checkpoint is NVIDIA's quantization of a Qwen model. The former
> is grouped under `nvidia` because NVIDIA publishes it; the latter stays
> under `qwen` because the model family is Qwen. NVIDIA-quantized checkpoints
> of other families (GLM) and the image-generation services from the source
> file are intentionally **not** included.

## Layout

```
docker/
├── docker-compose.yml          # services + qwen/nvidia profiles
├── .env.example                # configuration template (safe to commit)
├── .gitignore                  # ignores .env
├── README.md
├── gemma4/
│   └── google-gemma-4-31B-it-interleaved.jinja  # canonical Gemma 4 chat template
├── magpie-tts/
│   ├── build-image.sh          # builds the NeMo-Speech.cpp image (TTS + ASR)
│   ├── download-weights.sh     # downloads Magpie TTS weights
│   └── tts.yaml                # Magpie TTS runtime config
├── nemotron-asr/
│   ├── download-weights.sh     # downloads Nemotron 3.5 ASR weights
│   └── asr.yaml                # ASR-only runtime config
└── vllm-omni/
    └── qwen3_tts.base.yaml     # Qwen3-TTS vLLM-Omni deploy config
```

## Configuration

1. Create the local environment file from the template:

   ```bash
   cd docker
   cp .env.example .env
   chmod 600 .env
   ```

2. Edit `.env` and replace the example `/srv/seneschal/...` values with the
   real directories on your host:

   ```bash
   $EDITOR .env
   ```

3. Validate that Compose can resolve every variable:

   ```bash
   docker compose --profile qwen config -q
   docker compose --profile nvidia config -q
   ```

   If a required variable is missing, Compose stops with an error such as
   `required variable QWEN38_MODEL_DIR is missing a value`. Compose
   interpolates the whole file, so every path variable must be set even if
   you only plan to start one service.

4. Keep `.env` private. It is already listed in `docker/.gitignore`; do not
   commit it, and do not paste real paths or tokens into `docker-compose.yml`
   or this README.

### Variables

Model directories (absolute paths on the Docker host):

| Variable | Used by |
|---|---|
| `QWEN38_MODEL_DIR` | `qwen38-flash-next-fp4-local` |
| `QWEN_ASR_MODEL_DIR` | `qwen-asr` |
| `QWEN_TTS_MODEL_DIR` | `qwen-tts` |
| `NEMOTRON_ASR_MODEL_DIR` | `nemotron-asr` |
| `MAGPIE_TTS_MODEL_DIR` | `magpie-tts` |

Runtime caches:

| Variable | Container mount |
|---|---|
| `HF_CACHE_DIR` | `/root/.cache/huggingface` |
| `VLLM_CACHE_DIR` | `/root/.cache/vllm` |
| `TRITON_CACHE_DIR` | `/root/.triton` |
| `FLASHINFER_CACHE_DIR` | `/root/.cache/flashinfer` |
| `LIL_CACHE_DIR` | `/cache` (Qwen3.8 JIT root) |
| `VLLM_OMNI_SPEAKERS_DIR` | `/root/.cache/vllm-omni/speakers` |
| `VLLM_OMNI_VOICES_DIR` | `/voices_precomputed` (read-only) |

`HF_CACHE_DIR` is usually by far the largest directory (hundreds of GB), so
it may point to a different, larger volume than the other caches.

Other settings:

| Variable | Default | Purpose |
|---|---|---|
| `HF_TOKEN` | empty | Hugging Face token for gated/private repos. Optional when checkpoints are already on disk. |
| `GPU_PRIMARY` | `0` | Primary GPU: the qwen LLM; in `nvidia`, `nemotron-asr` and the first Gemma 4 TP=2 shard. |
| `GPU_SECONDARY` | `1` | Secondary GPU: `qwen-asr`/`qwen-tts`; in `nvidia`, `magpie-tts` and the second Gemma 4 TP=2 shard. |
| `GEMMA4_GPU_MEMORY_UTILIZATION` | `0.85` | Per-GPU VRAM cap for the Gemma 4 LLM (TP=2). Leaves ~14 GiB on each 96 GiB card for the co-located voice service; raise towards `0.90` for more KV cache. |
| `MAGPIE_TTS_IMAGE` | `magpie-tts:latest` | Local image or registry copy used by `magpie-tts` and `nemotron-asr`. |
| `NEMOTRON_ASR_RNNT_RIGHT_CONTEXT` | `1` | Nemotron RNNT streaming chunk: `1`=160 ms; `0`, `3`, `6`, `13` map to 80, 320, 560, 1120 ms. |

The helper scripts read the same model variables. Load `.env` into the shell
before running them:

```bash
cd docker
set -a
. ./.env
set +a
```

## Prerequisites

- Linux host with Docker Engine and Docker Compose v2.
- NVIDIA driver + `nvidia-container-toolkit` (`runtime: nvidia`).
- Two NVIDIA GPUs. In `qwen` the LLM runs on `GPU_PRIMARY` and the voice
  services share `GPU_SECONDARY`; in `nvidia` the LLM spans both GPUs with
  TP=2, with STT on `GPU_PRIMARY` and TTS on `GPU_SECONDARY` (the recipes
  were tuned on 2x RTX PRO 6000 Blackwell 96 GB). Override `GPU_PRIMARY` /
  `GPU_SECONDARY` if your indices differ.
- Model weights pre-downloaded on the host. The containers mount them
  read-only and do **not** download at runtime.
- Optional: a Hugging Face token in `HF_TOKEN` for gated repositories.

## Downloading model checkpoints

With `.env` loaded (`set -a; . ./.env; set +a`):

```bash
HF_HUB_DISABLE_XET=1 hf download nvidia/Qwen3.8-Flash-Next-FP4-Local \
  --local-dir "$QWEN38_MODEL_DIR"

# nvidia profile: the LLM and its MTP assistant are loaded by repo id from
# the mounted HF cache.
HF_HUB_DISABLE_XET=1 hf download nvidia/gemma-4-31B-it-NVFP4 \
  --cache-dir "$HF_CACHE_DIR"
HF_HUB_DISABLE_XET=1 hf download google/gemma-4-31B-it-assistant \
  --cache-dir "$HF_CACHE_DIR"
```

The `hf` CLI uses `HF_TOKEN` from the environment when it is set.

## Preparing the NVIDIA voice assets

`magpie-tts` and `nemotron-asr` use a locally built
[`NVIDIA/NeMo-Speech.cpp`](https://github.com/NVIDIA/NeMo-Speech.cpp) image
(Apache-2.0, no NGC). The same image serves both TTS and ASR.

```bash
cd docker
set -a
. ./.env
set +a

# Build magpie-tts:latest, magpie-tts-builder:latest and
# magpie-tts-converter:latest (the latter converts the provider VAD).
./magpie-tts/build-image.sh

# Download Magpie TTS weights into $MAGPIE_TTS_MODEL_DIR.
./magpie-tts/download-weights.sh

# Download Nemotron 3.5 ASR weights and convert the provider's Silero VAD
# into the same model directory.
./nemotron-asr/download-weights.sh
```

Script overrides:

- `BUILD_DIR` (default `${XDG_CACHE_HOME:-$HOME/.cache}/nemo-speech-cpp`),
  `IMAGE`, `REGISTRY`, `CUDA_ARCH` for the image build.
- `PATCH_DIR` (default `docker/nemotron-asr/patches`) with the local
  NeMo-Speech.cpp patches applied after the source checkout.
- `BUILDER_IMAGE` (binary/weight builder) and `CONVERTER_IMAGE` (Python model
  converter) for the additional images created by `build-image.sh`;
  `PYTHON_IMAGE` (default `python:3.12-slim`) is the converter base.
- `MAGPIE_TTS_MODEL_DIR` / `NEMOTRON_ASR_MODEL_DIR` for the weight downloads
  (`MODELS_DIR` is also accepted for backwards compatibility).
- `MAGPIE_TTS_IMAGE` (Compose) to use a registry copy, e.g.
  `MAGPIE_TTS_IMAGE=localhost:5000/magpie-tts:latest`.
- `NEMOTRON_ASR_RNNT_RIGHT_CONTEXT` to change the Nemotron streaming chunk:
  `1` is the 160 ms default; `0`, `3`, `6` and `13` map to 80, 320, 560 and
  1120 ms respectively.

`build-image.sh` applies
`nemotron-asr/patches/realtime-delta-transcript.patch` to the NeMo-Speech.cpp
checkout. The patch adds an additive `transcript` snapshot to every non-final
realtime ASR delta and leaves `delta` unchanged. Upstream sends a rewrite (a
hypothesis that no longer extends the previous one) as the complete replacement
inside `delta` with no marker, so without the snapshot clients can only append
and the diagnostic partial text is corrupted. The build fails clearly if
upstream drift makes the patch inapplicable: update the patch or pin `REF`
instead of silently building a degraded server. After rebuilding and restarting
`nemotron-asr`, the ignored conformance test
(`ASR_INTEGRATION_WAV=... cargo test -p asr --test service -- --ignored`) reports
a warning if any partial lacks the snapshot; finals are authoritative and
unaffected. In normal operation `stt_shadow_report.legacy_delta_count` should
be `0`.

`asr.yaml` loads the provider VAD but **does not use it for endpointing**:
Seneschal owns the end of utterance and sends `input_audio_buffer.commit`, so
the server never cuts a sentence on a VAD disagreement. `nemotron-asr` still
loads `/models/asr/silero-v6.2.0.gguf` at startup and refuses to run without
it. If the container restart-loops with
`configuration validation failed: VAD model file does not exist:
/models/asr/silero-v6.2.0.gguf`, the VAD GGUF is missing from
`$NEMOTRON_ASR_MODEL_DIR`: build the converter image
(`./magpie-tts/build-image.sh`), run `./nemotron-asr/download-weights.sh`
(which converts Silero VAD 6.2.0 into that directory) and then
`docker compose --profile nvidia up -d nemotron-asr`.

## Resource map

| Service | Profile | Role | Host port | GPU(s) | VRAM |
|---|---|---|---|---|---|
| `qwen38-flash-next-fp4-local` | `qwen` | LLM (TP=1) | 8005 | `GPU_PRIMARY` | ~0.96 of that GPU |
| `qwen-asr` | `qwen` | STT | 8024 | `GPU_SECONDARY` | 0.15 |
| `qwen-tts` | `qwen` | TTS | 8025 | `GPU_SECONDARY` | 0.09 + 0.06 |
| `vllm-gemma4-31b-nvfp4` | `nvidia` | LLM (TP=2) | 8007 | `GPU_PRIMARY` + `GPU_SECONDARY` | 0.85 of each GPU |
| `nemotron-asr` | `nvidia` | STT | 8026 | `GPU_PRIMARY` | small |
| `magpie-tts` | `nvidia` | TTS | 8025 | `GPU_SECONDARY` | small |

### What can run together

- **qwen:** the complete stack is designed to run together. The LLM takes
  ~0.96 of `GPU_PRIMARY`; `qwen-asr` (0.15) and `qwen-tts` (0.09 + 0.06) share
  `GPU_SECONDARY`. Start the whole profile with one command:
  `docker compose --profile qwen up -d`.
- **nvidia:** the complete stack is designed to run together. The LLM takes
  0.85 of **each** GPU (TP=2); `nemotron-asr` sits on `GPU_PRIMARY` and
  `magpie-tts` on `GPU_SECONDARY`, inside the ~14 GiB each card has left.
  Start the whole profile with one command:
  `docker compose --profile nvidia up -d`.

The two profiles are **mutually exclusive** and cannot be started at once:
in `qwen` the LLM reserves ~0.96 of `GPU_PRIMARY`, while in `nvidia` it
reserves 0.85 of both GPUs; on top of that, both TTS services publish host
port `8025`. Start one, then `docker compose --profile <name> down` before
switching to the other.

## Quick start: Qwen profile

```bash
cd docker

# LLM on GPU_PRIMARY; ASR + TTS on GPU_SECONDARY.
docker compose --profile qwen up -d

# Check health
docker compose ps
docker compose logs -f qwen38-flash-next-fp4-local
curl -s http://localhost:8005/health
curl -s http://localhost:8024/health
curl -s http://localhost:8025/health
```

Chat request:

```bash
curl -s http://localhost:8005/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"qwen38-flash-next","max_tokens":64,
       "messages":[{"role":"user","content":"hello"}]}' \
  | jq -r .choices[0].message.content
```

Voice services (already started by the profile):

```bash
# STT
curl -s http://localhost:8024/v1/audio/transcriptions \
  -F file=@sample.wav -F model=qwen3-asr | jq -r .text

# Qwen3-TTS Base has no built-in voices. Register a reference voice once
# (the uploaded voice persists in VLLM_OMNI_SPEAKERS_DIR):
curl -s -X POST http://localhost:8025/v1/audio/voices \
  -F name=speaker_test \
  -F consent=local-test-fixture \
  -F audio_sample=@sample.wav \
  -F ref_text='transcript of sample.wav'

# TTS (the first request warms up the model, ~90 s)
curl -s -X POST http://localhost:8025/v1/audio/speech \
  -H 'Content-Type: application/json' \
  -d '{"input":"hello, I am Seneschal","voice":"speaker_test","language":"English"}' \
  --output /tmp/tts.wav
```

## Quick start: NVIDIA profile

```bash
cd docker

# LLM on both GPUs (TP=2); ASR on GPU_PRIMARY and TTS on GPU_SECONDARY.
docker compose --profile nvidia up -d

docker compose ps
curl -s http://localhost:8007/health
curl -s http://localhost:8026/ready
curl -s http://localhost:8025/ready
```

Chat request (thinking is enabled by default, allow generous `max_tokens`):

```bash
curl -s http://localhost:8007/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"gemma4","max_tokens":2048,
       "messages":[{"role":"user","content":"hello"}]}' \
  | jq -r .choices[0].message.content
```

ASR / TTS requests:

```bash
# STT
curl -s http://localhost:8026/v1/models | jq .
curl -s -X POST http://localhost:8026/v1/audio/transcriptions \
  -F file=@sample.wav -F model=nemotron-3.5 | jq -r .text

# TTS (Magpie voices: John, Sofia, Aria, Jason, Leo)
curl -s -X POST http://localhost:8025/v1/audio/speech \
  -H 'Content-Type: application/json' \
  -d '{"input":"hello, I am Magpie","voice":"John","language":"en-US"}' \
  --output /tmp/magpie.wav
```

## Seneschal configuration

Set the matching provider variables in the project `.env`. Remote STT requires
the `openai-stt` feature; remote TTS requires `openai-tts`
(`cargo run --features full`, or the equivalent release build).

### Qwen profile

```dotenv
# LLM
LLM_URL=http://127.0.0.1:8005
LLM_MODEL=qwen38-flash-next

# STT (Nemotron 3.5 realtime WebSocket; the legacy openai STT provider is no
# longer selected by the runtime, so start nemotron-asr from the nvidia profile)
STT_URL=http://localhost:8026
STT_MODEL=nemotron-3.5

# TTS (Qwen3-TTS Base)
# Base has no presets: register a voice first (see the Qwen quick start) and
# use its name here.
TTS_PROVIDER=openai
OPENAI_TTS_URL=http://localhost:8025
OPENAI_TTS_VOICE=speaker_test
OPENAI_TTS_LANGUAGE=auto
OPENAI_TTS_SAMPLE_RATE=24000
```

### NVIDIA profile

```dotenv
# LLM
LLM_URL=http://127.0.0.1:8007
LLM_MODEL=gemma4

# STT (Nemotron 3.5 realtime WebSocket)
STT_URL=http://localhost:8026
STT_MODEL=nemotron-3.5

# TTS (Magpie)
TTS_PROVIDER=openai
OPENAI_TTS_URL=http://localhost:8025
OPENAI_TTS_VOICE=John
OPENAI_TTS_LANGUAGE=en-US    # Magpie rejects "auto"/"Auto"
OPENAI_TTS_SAMPLE_RATE=22050 # NanoCodec rate
```

`STT_PROVIDER` remains accepted as legacy configuration but the runtime now
always uses the Nemotron realtime provider. The client commits each utterance
(`input_audio_buffer.commit`); the session still sends a large
`endpointing_ms` as a compatibility guard, so `VAD_SILENCE_MS` is no longer the
server-side turn authority.

## Operations

```bash
# Status and logs (run from docker/)
docker compose --profile qwen ps
docker compose --profile nvidia ps
docker compose logs -f --tail=100 qwen-asr

# Stop a service
docker compose stop <service>

# Stop everything in one profile
docker compose --profile qwen stop
docker compose --profile nvidia stop

# Remove containers (keeps host model files)
docker compose --profile qwen down
docker compose --profile nvidia down
```

The LLM containers publish vLLM metrics. To inspect KV cache sizing and
concurrency:

```bash
docker compose logs <llm-service> 2>&1 \
  | grep -E 'KV cache size|Maximum concurrency|preempted|OOM|ERROR'
```

## Migrating from the previous stack

Container names mostly match the old stack. `qwen-asr` and `qwen-tts` replace
the old `seneschal-asr` and `seneschal-tts`. The TP=2 variant
`qwen38-flash-next-fp4-local-tp2` was removed (the qwen LLM now uses a single
GPU and the voice services use the other), and `nemotron-super-vl-120b-nvfp4*`
was replaced by `vllm-gemma4-31b-nvfp4`: the nvidia LLM now spans both GPUs
with TP=2, with one voice service per GPU. The old stack and this stack cannot
run at the same time. Stop the old services before starting these. Set
`OLD_STACK_DIR` to the directory that contains the previous compose file:

```bash
cd "$OLD_STACK_DIR"
docker compose stop \
  qwen38-flash-next-fp4-local \
  qwen38-flash-next-fp4-local-tp2 \
  seneschal-asr \
  seneschal-tts \
  nemotron-super-vl-120b-nvfp4 \
  nemotron-super-vl-120b-nvfp4-tp1 \
  nemotron-asr \
  magpie-tts
```

Once the new stack is verified, the corresponding definitions can be removed
from the old `docker-compose.yml`. This repository does not modify that file.

## Notes and caveats

- **Exclusive services:** the LLM ports differ (`8005` for qwen, `8007` for
  nvidia), but both profiles publish TTS on `8025`. `qwen-tts` and `magpie-tts`
  are mutually exclusive, so run one profile at a time.
- **`qwen-tts` served name:** the vLLM-Omni `qwen3_tts` pipeline does not
  accept a global `--served-model-name`, so the served model is `/model`.
- **`qwen-tts` voices:** the Base checkpoint has no presets. Register a voice
  with `POST /v1/audio/voices` (the `consent` field is required) and set
  `OPENAI_TTS_VOICE` to that registered name.
- **Gemma 4 assets:** `vllm-gemma4-31b-nvfp4` loads both
  `nvidia/gemma-4-31B-it-NVFP4` and the MTP assistant
  `google/gemma-4-31B-it-assistant` by repo id from `HF_CACHE_DIR`, so both
  must be pre-downloaded there. The canonical chat template is vendored in
  `docker/gemma4/` and mounted read-only.
- **Gemma 4 VRAM:** `GEMMA4_GPU_MEMORY_UTILIZATION=0.85` is a per-GPU cap
  because TP=2 spans both cards. It leaves ~14 GiB free on each 96 GiB GPU for
  `nemotron-asr` or `magpie-tts`; the source recipe lists 0.35 as its minimum
  for a reduced-VRAM run. Measured on 2x RTX PRO 6000: 81.3 GiB reserved per
  card, ~1.6 GiB for ASR, ~1.8 GiB for TTS, ~12.5 GiB still free.
- **Gemma 4 TP=2:** the service passes `--disable-custom-all-reduce`. vLLM's
  custom all-reduce kernel fails to capture on the RTX PRO 6000
  (`custom_all_reduce.cuh:164 'invalid argument'`), so TP=2 uses NCCL over
  PCIe instead.
- **Host RAM:** the Qwen3.8 runtime keeps its PLE table in host RAM (~27 GiB).
  Check `free -g` before starting it. To move the table to disk, set
  `VLLM_PLE_TABLE_MEMORY=disk` and `B12X_DISK_BACKEND=io_uring`.
- **First start:** LLM services can take minutes to tens of minutes (JIT
  compilation plus ~96 GiB of weights for Qwen3.8 or ~30 GiB for Gemma 4).
  Health checks use generous `start_period` values.
- **Configuration safety:** `docker-compose.yml` only contains `${VAR}`
  references. Real paths, tokens and GPU indices belong in `.env`, which is
  git-ignored. Run `git status` before committing to make sure `.env` is not
  staged. Note that `docker compose config` prints resolved values, including
  host paths, so do not paste its output into issues or logs.
- **Restart behavior:** Qwen3.8 services use `restart: on-failure` so a
  configuration error does not reload ~96 GiB in a loop. The rest use
  `unless-stopped`.
