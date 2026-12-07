#!/usr/bin/env bash
# Lanzador de seneschal en Linux (contraparte de mac-seneschal.sh).
#
# Diferencias frente a macOS:
#   - Los features `speech` (SFSpeechRecognizer) y `avspeech` (AVSpeechSynthesizer)
#     son exclusivos de macOS y NO se compilan aquí.
#   - LLM: perfil `nvidia` de docker/docker-compose.yml: vllm-gemma4-31b-nvfp4
#     sirve "gemma4" en :8007 con TP=2 (las dos GPU). El STT ocupa la GPU
#     primaria y el TTS la secundaria, dentro de la VRAM que el LLM deja libre
#     (GEMMA4_GPU_MEMORY_UTILIZATION=0.85 por GPU).
#   - STT: Parakeet TDT 0.6B v3 ONNX LOCAL (feature `parakeet`, parakeet-rs
#     0.3.5): Silero VAD + ONNX Runtime, sin servicio externo. El modelo v3 es
#     multilingüe (25 idiomas europeos, español incluido) y autodetecta el
#     idioma. Alternativa remota: nemotron-asr (:8026) vía STT_PROVIDER=nemotron.
#   - TTS: Kokoro local (ONNX + espeak-ng embebido) fijado a CPU con
#     `TTS_GPU=cpu`, para dejar toda la VRAM al LLM (magpie-tts no se usa).
#   - Turn-taking: política conversacional (merge de pausas), backchannel,
#     re-engage, interrupción adaptativa y EOT Smart Turn v3.2 local.
#
# Requisitos de build en Debian/Ubuntu (una sola vez):
#   sudo apt-get install -y pkg-config libssl-dev libasound2-dev libclang-dev cmake build-essential

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

# Load environment variables
if [[ -f "$SCRIPT_DIR/.env" ]]; then
    set -a
    # shellcheck source=.env
    source "$SCRIPT_DIR/.env"
    set +a
fi

# ── Preflight: dependencias nativas de build en Linux ────────────────────────
# (si falta alguna, cargo fallaría a mitad de la compilación con errores opacos)
missing=()
command -v cargo >/dev/null 2>&1 || missing+=("cargo (rustup: https://rustup.rs)")
command -v cmake >/dev/null 2>&1 || missing+=("cmake")
command -v g++   >/dev/null 2>&1 || missing+=("g++ (build-essential)")
command -v curl  >/dev/null 2>&1 || missing+=("curl (descarga del modelo EOT)")

# openssl-sys 0.9.x (sqlx/reqwest native-tls) solo soporta OpenSSL 1.x/3.x.
# Homebrew en Linux coloca su pkg-config antes en PATH y, si tiene openssl@4,
# `pkg-config openssl` devuelve 4.x y la build aborta con un error de versión.
# Preferimos el pkg-config del sistema (libssl-dev 3.x) cuando existe.
if [[ -x /usr/bin/pkg-config ]]; then
    PKGCONFIG=/usr/bin/pkg-config
else
    PKGCONFIG="$(command -v pkg-config || command -v pkgconf || true)"
fi
if [[ -z "$PKGCONFIG" ]]; then
    missing+=("pkg-config")
else
    if "$PKGCONFIG" --exists openssl 2>/dev/null; then
        # openssl-sys aborta con OpenSSL >= 4: "only compatible ... 1.0.2 through 1.1.1, or 3"
        openssl_version="$("$PKGCONFIG" --modversion openssl 2>/dev/null)"
        if [[ -n "$openssl_version" ]] && (( ${openssl_version%%.*} > 3 )); then
            echo "OpenSSL ${openssl_version} no es compatible con openssl-sys 0.9.x (máx. 3.x)." >&2
            echo "Usa el OpenSSL del sistema (libssl-dev 3.x), no el de Homebrew (openssl@4)." >&2
            exit 1
        fi
        # Fija las rutas del sistema para que cargo no vuelva a resolver el de Homebrew.
        export OPENSSL_LIB_DIR="$("$PKGCONFIG" --variable=libdir openssl)"
        export OPENSSL_INCLUDE_DIR="$("$PKGCONFIG" --variable=includedir openssl)"
    else
        missing+=("libssl-dev")
    fi
    # alsa-sys (cpal) también se localiza vía pkg-config
    "$PKGCONFIG" --exists alsa 2>/dev/null || missing+=("libasound2-dev")
    export PKG_CONFIG="$PKGCONFIG"
fi

# bindgen (espeak-rs-sys, que compila espeak-ng embebido para Kokoro) necesita libclang
# Ojo: no usar `ls glob1 glob2 | grep` con pipefail: ls sale con error si algún
# glob no casa y eso contaminaría el exit status del pipeline aunque hubiera hits.
libclang_found=0
for p in /usr/lib/libclang.so* /usr/lib/*/libclang.so* /usr/lib/llvm-*/lib/libclang.so* \
         /usr/lib/*/libclang-*.so*; do
    if [[ -e "$p" ]]; then libclang_found=1; break; fi
done
(( libclang_found )) || missing+=("libclang-dev")

# bindgen 0.69 (whisper-cpp-plus-sys) genera bindings incorrectas con libclang
# >= 21: `whisper_full_params` queda como struct opaco y whisper-cpp-plus no
# compila ("no field `n_threads` ... available field: `_address`"). Homebrew en
# Linux instala LLVM 23 y su llvm-config va primero en PATH, así que clang-sys
# lo elige por defecto. Fijamos un LLVM del sistema <= 20 cuando exista.
# Nota: whisper.cpp se compila siempre (dependencia no opcional de
# seneschal-core, que también aporta el VAD Silero de los providers legacy),
# aunque el STT en runtime sea Nemotron.
if [[ -z "${LIBCLANG_PATH:-}" ]]; then
    for d in $(compgen -G "/usr/lib/llvm-*/lib" | sort -V -r); do
        ver="${d#/usr/lib/llvm-}"
        ver="${ver%/lib}"
        [[ "$ver" =~ ^[0-9]+$ ]] || continue
        (( ver <= 20 )) || continue
        if compgen -G "$d/libclang.so*" >/dev/null; then
            export LIBCLANG_PATH="$d"
            break
        fi
    done
    if [[ -z "${LIBCLANG_PATH:-}" ]] && compgen -G "/usr/lib/*/libclang-*.so*" >/dev/null; then
        for d in /usr/lib/*/; do
            if compgen -G "${d}libclang-*.so*" >/dev/null; then
                export LIBCLANG_PATH="${d%/}"
                break
            fi
        done
    fi
    if [[ -n "${LIBCLANG_PATH:-}" ]]; then
        echo "libclang: $LIBCLANG_PATH"
    else
        echo "libclang: no hay un LLVM del sistema <= 20; bindgen usará el de PATH" >&2
        echo "libclang: LLVM >= 21 rompe whisper-cpp-plus-sys; instala libclang-dev o fija LIBCLANG_PATH" >&2
    fi
fi

if ((${#missing[@]} > 0)); then
    echo "Faltan dependencias de build para Linux:" >&2
    printf '  - %s\n' "${missing[@]}" >&2
    echo >&2
    echo "Instálalas con:" >&2
    echo "  sudo apt-get install -y pkg-config libssl-dev libasound2-dev libclang-dev cmake build-essential" >&2
    exit 1
fi

# --- LLM
# Perfil `nvidia` de docker/docker-compose.yml: Gemma 4 31B NVFP4 en TP=2
# (las dos GPU) servido como "gemma4" en :8007. Kokoro TTS corre en CPU
# (TTS_GPU=cpu); el STT (Parakeet) corre en CPU salvo SENECHAL_CUDA=1.
# El LLM reserva el 85 % de cada tarjeta (GEMMA4_GPU_MEMORY_UTILIZATION=0.85).
export LLM_MODEL="${LLM_MODEL:-tesla-model}"
export LLM_URL="${LLM_URL:-http://127.0.0.1:8005}"
if command -v curl >/dev/null 2>&1 && curl -fsS -m 2 "${LLM_URL}/v1/models" >/dev/null 2>&1; then
    echo "LLM: ${LLM_MODEL} en ${LLM_URL}"
else
    echo "LLM: no responde en ${LLM_URL}/v1/models; se reintentará en el runtime" >&2
    echo "LLM: revisa 'docker compose --profile nvidia logs vllm-gemma4-31b-nvfp4'" >&2
fi

## Remove speaker verification
export SPEAKER_ENABLED=0 

# ── STT: Parakeet TDT 0.6B v3 (local, ONNX) ──────────────────────────────────
# Proveedor legacy de seneschal-core seleccionado por STT_PROVIDER=parakeet:
# Silero VAD local + parakeet-rs 0.3.5 sobre ONNX Runtime. No hay servicio
# externo ni endpointing remoto: el VAD local cierra cada utterance y se hace
# una transcripción por segmento. El modelo v3 autodetecta idioma entre 25
# lenguas europeas (español incluido), así que STT_LANGUAGE no lo condiciona.
#
# El .env fija STT_PROVIDER=nemotron; aquí lo sobreescribimos para que el
# binario cargue Parakeet. Es obligatorio exportar también PARAKEET_MODEL_DIR.
export STT_PROVIDER=parakeet
PARAKEET_MODEL_DIR="${PARAKEET_MODEL_DIR:-$SCRIPT_DIR/models/parakeet-tdt-0.6b-v3-onnx}"
export PARAKEET_MODEL_DIR
export STT_LANGUAGE="${STT_LANGUAGE:-es}"

# parakeet-rs 0.3.5 exige estos ficheros dentro de PARAKEET_MODEL_DIR.
parakeet_missing=()
for f in encoder-model.onnx encoder-model.onnx.data decoder_joint-model.onnx vocab.txt; do
    [[ -f "$PARAKEET_MODEL_DIR/$f" ]] || parakeet_missing+=("$f")
done
if (( ${#parakeet_missing[@]} > 0 )); then
    echo "STT: faltan ficheros del modelo Parakeet en $PARAKEET_MODEL_DIR:" >&2
    printf '  - %s\n' "${parakeet_missing[@]}" >&2
    echo >&2
    echo "Descárgalos (ONNX de istupakov/parakeet-tdt-0.6b-v3-onnx):" >&2
    echo "  mkdir -p \"$PARAKEET_MODEL_DIR\"" >&2
    for f in "${parakeet_missing[@]}"; do
        echo "  curl -L -o \"$PARAKEET_MODEL_DIR/$f\" \\" >&2
        echo "    https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/$f" >&2
    done
    echo "  # o ejecuta ./install.sh, que instala el modelo y el VAD" >&2
    exit 1
fi
echo "STT: Parakeet TDT 0.6B v3 (local, ONNX) en ${PARAKEET_MODEL_DIR}"

# ── TTS: Kokoro local en CPU ─────────────────────────────────────────────────
# TTS fuera de la GPU: Kokoro (ONNX, ~305 MB) corre en CPU (RTF ≪ 1) y
# `TTS_GPU=cpu` gana sobre GPU_AUTO, así que toda la VRAM queda para el LLM.
# La feature `kokoro` ya está incluida en FEATURES más abajo.
export TTS_PROVIDER=kokoro
export TTS_GPU=cpu

KOKORO_MODEL="${KOKORO_MODEL:-$SCRIPT_DIR/models/kokoro-v1.0.onnx}"
KOKORO_VOICES="${KOKORO_VOICES:-$SCRIPT_DIR/models/voices-v1.0.bin}"
export KOKORO_MODEL KOKORO_VOICES
export KOKORO_LANGUAGE="${KOKORO_LANGUAGE:-es}"

kokoro_missing=()
[[ -f "$KOKORO_MODEL" ]] || kokoro_missing+=("$KOKORO_MODEL")
[[ -f "$KOKORO_VOICES" ]] || kokoro_missing+=("$KOKORO_VOICES")
if (( ${#kokoro_missing[@]} > 0 )); then
    echo "TTS: faltan ficheros del modelo Kokoro:" >&2
    printf '  - %s\n' "${kokoro_missing[@]}" >&2
    echo >&2
    echo "Descárgalos desde https://huggingface.co/onnx-community/Kokoro-82M-v1.0-ONNX" >&2
    echo "  (kokoro-v1.0.onnx y voices-v1.0.bin en models/)" >&2
    exit 1
fi
echo "TTS: Kokoro en CPU (model=${KOKORO_MODEL}, lang=${KOKORO_LANGUAGE}, voice=${KOKORO_VOICE:-<config>})"

# ── Turn-taking conversacional ──────────────────────────────────────────────
# La política nueva separa el cierre acústico del fin de turno. El .env fija
# VAD_SILENCE_MS=600; con la gracia de 900 ms eso supone ~1.5–1.8 s antes de
# responder. El lanzador mantiene el cierre acústico corto para que los
# comandos sigan siendo rápidos; la política añade su propia ventana.
export VAD_SILENCE_MS="${SENECHAL_VAD_SILENCE_MS:-300}"
export TURN_POLICY="${TURN_POLICY:-conversation}"
export INTERRUPTION_MODE="${INTERRUPTION_MODE:-adaptive}"
echo "Turn-taking: ${TURN_POLICY} / ${INTERRUPTION_MODE} / VAD close ${VAD_SILENCE_MS}ms"

# ── EOT: Smart Turn v3.2 (ONNX local, CPU) ───────────────────────────────────
# El artefacto se descarga una vez y se verifica con SHA-256. Requiere la
# feature `eot-smart-turn` (incluida en FEATURES más abajo). El modelo corre
# en CPU y no compite con Parakeet ni con el LLM.
EOT_MODEL_URL="${EOT_MODEL_URL:-https://huggingface.co/pipecat-ai/smart-turn-v3/resolve/main/smart-turn-v3.2-cpu.onnx}"
EOT_MODEL_PATH="${EOT_MODEL_PATH:-$SCRIPT_DIR/models/smart-turn-v3.2-cpu.onnx}"
mkdir -p "$(dirname "$EOT_MODEL_PATH")"
if [[ ! -f "$EOT_MODEL_PATH" ]]; then
    echo "EOT: descargando Smart Turn v3.2 en $EOT_MODEL_PATH ..." >&2
    curl -L --fail --retry 3 --progress-bar -o "$EOT_MODEL_PATH" "$EOT_MODEL_URL"
fi
if command -v sha256sum >/dev/null 2>&1; then
    EOT_ACTUAL_SHA="$(sha256sum "$EOT_MODEL_PATH" | awk '{print $1}')"
else
    EOT_ACTUAL_SHA="$(shasum -a 256 "$EOT_MODEL_PATH" | awk '{print $1}')"
fi
EOT_EXPECTED_SHA="${EOT_MODEL_SHA256:-}"
EOT_EXPECTED_SHA="$(printf '%s' "$EOT_EXPECTED_SHA" | tr '[:upper:]' '[:lower:]')"
if [[ -n "$EOT_EXPECTED_SHA" && "$EOT_EXPECTED_SHA" != "$EOT_ACTUAL_SHA" ]]; then
    echo "EOT: SHA-256 no coincide con EOT_MODEL_SHA256." >&2
    echo "  esperado: $EOT_EXPECTED_SHA" >&2
    echo "  real:     $EOT_ACTUAL_SHA" >&2
    echo "Borra el fichero o corrige EOT_MODEL_SHA256." >&2
    exit 1
fi
if [[ ! "$EOT_ACTUAL_SHA" =~ ^[0-9a-f]{64}$ ]]; then
    echo "EOT: no se pudo calcular un SHA-256 válido para $EOT_MODEL_PATH" >&2
    exit 1
fi
export EOT_MODEL_PATH
export EOT_MODEL_SHA256="${EOT_EXPECTED_SHA:-$EOT_ACTUAL_SHA}"
echo "EOT: Smart Turn v3.2 (SHA ${EOT_MODEL_SHA256:0:12}…) en $EOT_MODEL_PATH"

# ── GPU (issue #14): CUDA opt-in ─────────────────────────────────────────────
# Con SENECHAL_CUDA=1 se compila con CUDA (whisper.cpp + ONNX Runtime GPU) y,
# por defecto, GPU_AUTO reparte VAD/Parakeet/Kokoro entre las GPUs visibles.
# Aquí TTS_GPU=cpu (arriba) mantiene Kokoro en CPU; usa VAD_GPU/PARAKEET_GPU
# si quieres fijar los demás modelos en un reparto manual.
# Requiere toolkit CUDA instalado (nvcc) en el host.
FEATURES="control,parakeet,kokoro,tui,remote,openai-tts,openai-stt,eot-smart-turn"
if [[ "${SENECHAL_CUDA:-0}" == "1" ]]; then
    FEATURES="$FEATURES,cuda"
fi
echo "Building with features: $FEATURES"

RUST_LOG=debug exec cargo run --bin seneschal --features "$FEATURES" --release -- "$@" 2> >(grep -vE "^(whisper_|ggml_)" >&2)

## Tools and agent debugging
# RUST_LOG=pipeline=debug,llm=debug,tools=debug,agent=debug exec cargo run --bin seneschal --features control,parakeet,kokoro,tui,remote --release -- "$@" 2> >(grep -vE "^(whisper_|ggml_)" >&2)
