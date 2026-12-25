# Build Features & Dependencies

## Workspace crate features

These control which workspace crates are linked into the binary. The default
set includes the voice pipeline + essential tools + agents + plugins.

| Feature | Enables crate | Implies |
|---------|--------------|---------|
| (default) | `common`, `core`, `asr`, `memory`, `tools-core`, `search`, `mcp`, `agents`, `plugins`, `extras` | — |
| `memory` | `seneschal-memory` | — |
| `tools-core` | `seneschal-tools-core` | — |
| `search` | `seneschal-search` | — |
| `mcp` | `seneschal-mcp` | — |
| `agents` | `seneschal-agents` | — |
| `classifier` | `seneschal-classifier` | — |
| `plugins` | `seneschal-plugins` | agents, mcp |
| `control` | `seneschal-control` | axum, tower |
| `remote` | `seneschal-remote` | control |
| `tui` | `seneschal-tui` | agents, ratatui, crossterm |
| `extras` | `seneschal-extras` | agents, plugins, search, mcp |
| `full` | all of the above | meta-feature |

`seneschal-presentation` is linked into the workspace as the bounded document
model/store used by the deep worker. The read-only HTTP/SSE adapter and
embedded browser assets live in `seneschal-control` and are therefore compiled
only with the `control` feature; `PRESENTATION_PORT` fails fast at startup if
that feature is absent.

## TTS/STT backend features

Runtime STT is **not feature-gated**: `crates/asr` is always linked and uses
local VAD plus the Nemotron REST endpoint (`STT_URL`, `STT_MODEL`). The table
below lists the remaining optional TTS providers and the legacy STT providers
retained in `seneschal-core`.

| Feature | Enables | Extra deps | Requirements |
|---------|---------|------------|--------------|
| `kokoro` | Kokoro ONNX TTS | kokorox | `brew install espeak-ng` |
| `phonon` | Phonon 40m CPU TTS | ptts (pinned 0.8.5, local-only) | checkpoint + voices downloaded by the installer/model manager |
| `avspeech` | macOS AVSpeechSynthesizer | objc2*, block2 | macOS only |
| `openai-tts` | OpenAI-compatible TTS (Qwen3-TTS via vLLM-Omni) | — (reqwest already present) | reachable speech service (`OPENAI_TTS_URL`) |
| `parakeet` | Legacy NVIDIA Parakeet STT (ONNX) | parakeet-rs | ParakeetTDT model files |
| `speech` | Legacy macOS SFSpeechRecognizer STT | speech | macOS only, microphone permission |
| `speaker` | Speaker verification | sherpa-rs | `models/speaker_embedding.onnx` |
| `cuda` | CUDA for whisper.cpp + ONNX Runtime (Parakeet/Kokoro) | — | Linux/NVIDIA host, CUDA toolkit (`nvcc`); ONNX Runtime GPU binaries are downloaded at build time |

`eot-smart-turn` is a separate opt-in feature for the issue #42 Smart Turn v3
adapter (`crates/seneschal-eot`). It is deliberately **not** in `default` or
`full`: it links ONNX Runtime and still requires an explicit `EOT_MODEL_PATH`
plus SHA-256 at runtime. `make qa` never loads a model.

**On macOS**: whisper-cpp-plus uses Metal by default for the legacy Whisper provider.
Model files: `models/ggml-large-v3-turbo.bin` + `models/*-encoder.mlmodelc` for CoreML encoder fallback.

**On Linux**: whisper-cpp-plus-sys compiles ggml-cpu with OpenMP but does not link
`libgomp`, so the final link fails with undefined `GOMP_*` symbols. The workspace
`.cargo/config.toml` adds `-C link-arg=-fopenmp` for Linux targets to fix this.

`whisper-cpp-plus` is **not optional**: `seneschal-core` declares it for every
target (legacy providers plus the Silero VAD loaded through
`WhisperVadProcessor`), so it compiles even when the runtime STT is the Nemotron
service. There is no `whisper` cargo feature to drop it.

Its `bindgen` step must use a compatible `libclang`. With LLVM >= 21 the
generated bindings make `whisper_full_params` opaque and the build fails with
`no field 'n_threads' ... available field: '_address'`. Homebrew's LLVM (23 on
this host) is first in `PATH`, so `linux-seneschal.sh` pins `LIBCLANG_PATH` to a
system LLVM <= 20 (here `/usr/lib/llvm-19/lib`); set `LIBCLANG_PATH` yourself
when building outside the launcher.

## Multi-GPU (issue #14)

On CUDA builds the legacy local models can be spread across GPUs. `GPU_AUTO` (default
on) assigns Silero VAD, Parakeet and Kokoro round-robin over the GPUs with the
most free VRAM; `VAD_GPU`, `PARAKEET_GPU` and `TTS_GPU` pin a model to a device
index or to `cpu`. Whisper follows whisper.cpp's default device (GPU 0 of the
visible devices) — use `CUDA_VISIBLE_DEVICES` to reorder devices for it. The
runtime Nemotron ASR and Magpie TTS services are pinned separately in Docker
(`GPU_PRIMARY` for ASR and `GPU_SECONDARY` for TTS in the `nvidia` profile).

```bash
# Build with CUDA on a Linux/NVIDIA host
cargo build --features "kokoro,parakeet,cuda"

# Inspect detected GPUs and the resolved assignment
./linux-seneschal.sh --list-devices
SENECHAL_CUDA=1 ./linux-seneschal.sh   # opt-in CUDA build via the launcher
```

Device indices refer to the devices visible to the process (after
`CUDA_VISIBLE_DEVICES` filtering). Phonon 40m is always CPU (`ptts` q8) and
ignores `TTS_GPU`; that variable only pins the Kokoro ONNX session. The external
LLM server is pinned separately: the `nvidia` profile's Gemma 4 spans both GPUs
with TP=2, while the `qwen` profile's Qwen3.8 uses `GPU_PRIMARY`.

## Build commands

```bash
cargo build                         # default features (core + tools + agents)
cargo build --features full         # everything
cargo build --no-default-features   # core pipeline only (no tools, no agents)
cargo build --features tui          # default + TUI
cargo build --features control      # default + Control API
```
