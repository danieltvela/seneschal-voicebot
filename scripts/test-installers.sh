#!/usr/bin/env bash
# Seneschal installer smoke-test harness
#
# Fast, deterministic, offline checks for install.sh using strict fakes:
# a mock curl serves local release fixtures and a strict fake binary emulates
# `--print-providers` and `--list-voices` (any unexpected call fails).
#
# The installer is run with stdin redirected from /dev/null, which forces
# non-interactive mode and verifies that all prompts fall back to defaults
# silently (the curl | bash use case).
#
# Usage:
#   bash scripts/test-installers.sh
#   SIMULATE_MISSING_VAD=1 bash scripts/test-installers.sh   # expected failure
#   SIMULATE_LLM_DOWN=1   bash scripts/test-installers.sh    # LLM probe returns down
#   SIMULATE_BAD_CHECKSUM=1 bash scripts/test-installers.sh  # run checksum test only
set -euo pipefail

# ── Setup ───────────────────────────────────────────────────────────────────
PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TEST_DIR=$(mktemp -d)
FIXTURE_DIR="$TEST_DIR/fixtures"
MOCK_BIN="$TEST_DIR/mock-bin"

# shellcheck disable=SC2329
cleanup() { rm -rf "$TEST_DIR"; }
trap cleanup EXIT

mkdir -p "$FIXTURE_DIR" "$MOCK_BIN"

echo "=== Setting up test fixtures ==="

# Strict fake binary. The installer must only invoke the documented CLI
# surface; anything else is an error so regressions surface immediately.
cat > "$FIXTURE_DIR/seneschal" << 'EOF'
#!/usr/bin/env bash
set -euo pipefail
if [ -n "${MOCK_BIN_LOG:-}" ]; then
    printf '%s\n' "$*" >> "$MOCK_BIN_LOG"
fi
case "${1:-}" in
    --print-providers)
        if [ -n "${MOCK_STT_PROVIDERS:-}" ] && [ -n "${MOCK_TTS_PROVIDERS:-}" ]; then
            printf 'stt=%s\ntts=%s\n' "$MOCK_STT_PROVIDERS" "$MOCK_TTS_PROVIDERS"
        elif [ "$(uname -s)" = "Darwin" ]; then
            printf 'stt=speech,parakeet,whisper,nemotron\ntts=avspeech\n'
        else
            printf 'stt=whisper,nemotron\ntts=phonon,kokoro,openai\n'
        fi
        exit 0
        ;;
    --list-voices)
        case "${TTS_PROVIDER:-}" in
            kokoro)
                printf 'Available Kokoro voices\nHeader\n---\n'
                printf 'es_xb  female  es\n'
                printf 'af_bella  female  en\n'
                exit 0
                ;;
            phonon)
                printf 'Available Phonon voices\nHeader\n---\n'
                printf 'Iker  male  es\n'
                printf 'Marisol  female  es\n'
                exit 0
                ;;
            *)
                echo "strict fake seneschal: --list-voices requires TTS_PROVIDER=kokoro|phonon (got '${TTS_PROVIDER:-}')" >&2
                exit 2
                ;;
        esac
        ;;
    *)
        echo "strict fake seneschal: unsupported invocation: $*" >&2
        exit 2
        ;;
esac
EOF
chmod +x "$FIXTURE_DIR/seneschal"
tar -czf "$FIXTURE_DIR/seneschal-stub.tar.gz" -C "$FIXTURE_DIR" seneschal
if command -v sha256sum >/dev/null 2>&1; then
    TARBALL_SHA="$(sha256sum "$FIXTURE_DIR/seneschal-stub.tar.gz" | awk '{print $1}')"
else
    TARBALL_SHA="$(shasum -a 256 "$FIXTURE_DIR/seneschal-stub.tar.gz" | awk '{print $1}')"
fi
printf '%s  seneschal-stub.tar.gz\n' "$TARBALL_SHA" \
    > "$FIXTURE_DIR/seneschal-stub.tar.gz.sha256"
# An all-zero digest that can never match the tarball.
printf '%064d  seneschal-stub.tar.gz\n' 0 \
    > "$FIXTURE_DIR/seneschal-bad.tar.gz.sha256"

echo "STUB_WHISPER_TINY"   > "$FIXTURE_DIR/ggml-tiny.bin"
echo "STUB_WHISPER_SMALL"  > "$FIXTURE_DIR/ggml-small.bin"
echo "STUB_WHISPER"        > "$FIXTURE_DIR/ggml-large-v3-turbo.bin"
echo "STUB_VAD"            > "$FIXTURE_DIR/silero_vad.onnx"
echo "STUB_KOKORO"         > "$FIXTURE_DIR/kokoro-v1.0.onnx"
echo "STUB_VOICES"         > "$FIXTURE_DIR/voices-v1.0.bin"
echo "STUB_PKE_ENCODER"      > "$FIXTURE_DIR/encoder-model.onnx"
echo "STUB_PKE_ENCODER_DATA" > "$FIXTURE_DIR/encoder-model.onnx.data"
echo "STUB_PKE_DECODER"      > "$FIXTURE_DIR/decoder_joint-model.onnx"
echo "STUB_PKE_VOCAB"        > "$FIXTURE_DIR/vocab.txt"
echo "STUB_SMART_TURN"       > "$FIXTURE_DIR/smart-turn-v3.2-cpu.onnx"

# The installer verifies the Smart Turn SHA-256. Use the fixture's hash so the
# smoke test exercises the verification path without the real 8 MB artifact.
if command -v sha256sum >/dev/null 2>&1; then
    EOT_FIXTURE_SHA="$(sha256sum "$FIXTURE_DIR/smart-turn-v3.2-cpu.onnx" | awk '{print $1}')"
else
    EOT_FIXTURE_SHA="$(shasum -a 256 "$FIXTURE_DIR/smart-turn-v3.2-cpu.onnx" | awk '{print $1}')"
fi
export EOT_MODEL_SHA256="$EOT_FIXTURE_SHA"

# ── Mock curl ───────────────────────────────────────────────────────────────
# Serves fixture files and fails on any unpinned URL so public URL regressions
# are caught instead of silently downloading something else.
cat > "$MOCK_BIN/curl" << 'MOCKEOF'
#!/usr/bin/env bash
set -euo pipefail
MOCK_FIXTURE_DIR="${MOCK_FIXTURE_DIR:?}"
OUT_FILE=""
URL=""
HEADER_FILE=""

while [ $# -gt 0 ]; do
    case "$1" in
        -o)
            shift
            OUT_FILE="$1"
            ;;
        -K)
            shift
            HEADER_FILE="$1"
            ;;
        --progress-bar|-fsSL|-S|-s|-f|-L|-k)
            ;;
        --max-time)
            shift
            ;;
        -I|-X|--head)
            ;;
        -*)
            ;;
        *)
            URL="$1"
            ;;
    esac
    shift
done

[ -n "$URL" ] || { echo "Mock curl: no URL" >&2; exit 1; }

# LLM probe — /v1/models. Honor SIMULATE_LLM_DOWN.
case "$URL" in
    */v1/models)
        if [ "${SIMULATE_LLM_DOWN:-0}" = "1" ]; then
            echo "Mock curl: LLM probe simulated as down" >&2
            exit 22
        fi
        if [ -n "$OUT_FILE" ]; then
            echo '{"object":"list","data":[]}' > "$OUT_FILE"
        else
            echo '{"object":"list","data":[]}'
        fi
        exit 0
        ;;
esac

# API calls (no -o) — return JSON
if [ -z "$OUT_FILE" ]; then
    case "$URL" in
        */api/v1/repos/*/releases/latest*)
            echo '{"tag_name":"v0.0.0-test"}'
            exit 0
            ;;
        */releases/latest/download/install.sh)
            cat "$MOCK_FIXTURE_DIR/../install.sh" 2>/dev/null || true
            exit 0
            ;;
    esac
    echo "Mock curl: unknown API call: $URL" >&2
    exit 1
fi

# File download — serve from fixtures based on URL pattern. The .sha256
# pattern must precede the tarball pattern.
case "$URL" in
    *seneschal-*.tar.gz.sha256)
        case "$URL" in
            */seneschal-bad/*)
                cp "$MOCK_FIXTURE_DIR/seneschal-bad.tar.gz.sha256" "$OUT_FILE" ;;
            *)
                cp "$MOCK_FIXTURE_DIR/seneschal-stub.tar.gz.sha256" "$OUT_FILE" ;;
        esac
        ;;
    *seneschal-bad.tar.gz)
        cp "$MOCK_FIXTURE_DIR/seneschal-stub.tar.gz" "$OUT_FILE" ;;
    *seneschal-*.tar.gz*)
        cp "$MOCK_FIXTURE_DIR/seneschal-stub.tar.gz" "$OUT_FILE" ;;
    *ggml-tiny.bin*)
        cp "$MOCK_FIXTURE_DIR/ggml-tiny.bin" "$OUT_FILE" ;;
    *ggml-small.bin*)
        cp "$MOCK_FIXTURE_DIR/ggml-small.bin" "$OUT_FILE" ;;
    *ggml-large-v3-turbo.bin*)
        cp "$MOCK_FIXTURE_DIR/ggml-large-v3-turbo.bin" "$OUT_FILE" ;;
    *silero_vad.onnx*)
        cp "$MOCK_FIXTURE_DIR/silero_vad.onnx" "$OUT_FILE" ;;
    *kokoro-v1.0.onnx*)
        cp "$MOCK_FIXTURE_DIR/kokoro-v1.0.onnx" "$OUT_FILE" ;;
    *voices-v1.0.bin*)
        cp "$MOCK_FIXTURE_DIR/voices-v1.0.bin" "$OUT_FILE" ;;
    *parakeet-tdt-0.6b-v3-onnx/resolve/main/encoder-model.onnx.data*)
        cp "$MOCK_FIXTURE_DIR/encoder-model.onnx.data" "$OUT_FILE" ;;
    *parakeet-tdt-0.6b-v3-onnx/resolve/main/encoder-model.onnx*)
        cp "$MOCK_FIXTURE_DIR/encoder-model.onnx" "$OUT_FILE" ;;
    *parakeet-tdt-0.6b-v3-onnx/resolve/main/decoder_joint-model.onnx*)
        cp "$MOCK_FIXTURE_DIR/decoder_joint-model.onnx" "$OUT_FILE" ;;
    *parakeet-tdt-0.6b-v3-onnx/resolve/main/vocab.txt*)
        cp "$MOCK_FIXTURE_DIR/vocab.txt" "$OUT_FILE" ;;
    *smart-turn-v3.2-cpu.onnx*)
        cp "$MOCK_FIXTURE_DIR/smart-turn-v3.2-cpu.onnx" "$OUT_FILE" ;;
    *)
        echo "Mock curl: unknown download URL: $URL" >&2
        exit 1
        ;;
esac

[ -f "$OUT_FILE" ]
MOCKEOF
chmod +x "$MOCK_BIN/curl"

# ── Mock osascript / say (macOS) ────────────────────────────────────────────
cat > "$MOCK_BIN/osascript" << 'OSAEOF'
#!/usr/bin/env bash
echo "[mock-osascript] $*" >&2
exit 0
OSAEOF
chmod +x "$MOCK_BIN/osascript"

cat > "$MOCK_BIN/say" << 'SAYEOF'
#!/usr/bin/env bash
case "${1:-}" in
    -v)
        case "${2:-}" in
            "?")
                cat <<'VOICES'
Marisol (Enhanced)  es_ES    # Hola! Me llamo Marisol.
Jorge (Enhanced)    es_ES    # Hola! Me llamo Jorge.
Mónica              es_ES    # Hola! Me llamo Mónica.
Paulina             es_MX    # Hola! Me llamo Paulina.
Eddy (Spanish (Spain))      es_ES    # Hola! Me llamo Eddy.
Eddy (Spanish (Mexico))     es_MX    # Hola! Me llamo Eddy.
VOICES
                exit 0
                ;;
            *)
                _voice_arg="$2"
                shift 2
                echo "[mock-say voice='$_voice_arg'] $*"
                exit 0
                ;;
        esac
        ;;
    *)
        echo "Mock say: unsupported invocation: $*" >&2
        exit 1
        ;;
esac
SAYEOF
chmod +x "$MOCK_BIN/say"

export MOCK_FIXTURE_DIR="$FIXTURE_DIR"
export PATH="$MOCK_BIN:$PATH"

# ── Helpers ─────────────────────────────────────────────────────────────────
check_file() {
    if [ -f "$1" ]; then
        echo "  [+] $2"
        return 0
    else
        echo "  [!!] $2 — MISSING"
        return 1
    fi
}

check_no_file() {
    if [ ! -e "$1" ]; then
        echo "  [+] $2"
        return 0
    else
        echo "  [!!] $2 — UNEXPECTED FILE: $1"
        return 1
    fi
}

check_grep() {
    if grep -qE "$2" "$1" 2>/dev/null; then
        echo "  [+] $3"
        return 0
    else
        echo "  [!!] $3 — pattern not found in $1"
        return 1
    fi
}

check_not_grep() {
    # $1=file, $2=pattern, $3=label
    if grep -qE "$2" "$1" 2>/dev/null; then
        echo "  [!!] $3 — unexpected pattern matched in $1"
        return 1
    else
        echo "  [+] $3"
        return 0
    fi
}

check_no_grep() {
    if ! grep -qE "$2" "$1" 2>/dev/null; then
        echo "  [+] $3"
        return 0
    else
        echo "  [!!] $3 — unexpected pattern '$2' in $1"
        return 1
    fi
}

# Verify the generated TOML only names providers reported by the installed
# strict-fake binary (`--print-providers`).
check_toml_providers_compiled() {
    _config="$1"
    _report="$("$FIXTURE_DIR/seneschal" --print-providers)"
    _stt_list="$(printf '%s\n' "$_report" | awk -F= '$1 == "stt" {print $2; exit}' | tr ',' ' ')"
    _tts_list="$(printf '%s\n' "$_report" | awk -F= '$1 == "tts" {print $2; exit}' | tr ',' ' ')"
    _cfg_stt="$(sed -n 's/^stt_provider = "\([^"]*\)"/\1/p' "$_config" | head -n 1)"
    _cfg_tts="$(sed -n 's/^tts_provider = "\([^"]*\)"/\1/p' "$_config" | head -n 1)"
    case " $_stt_list " in
        *" $_cfg_stt "*) echo "  [+] TOML stt_provider '$_cfg_stt' is compiled" ;;
        *) echo "  [!!] TOML stt_provider '$_cfg_stt' not in [$_stt_list]"; return 1 ;;
    esac
    case " $_tts_list " in
        *" $_cfg_tts "*) echo "  [+] TOML tts_provider '$_cfg_tts' is compiled" ;;
        *) echo "  [!!] TOML tts_provider '$_cfg_tts' not in [$_tts_list]"; return 1 ;;
    esac
}

# Host-specific TTS env for happy-path installs: Linux release compiles
# kokoro,phonon,openai (no avspeech); macOS fixture only compiles avspeech.
host_tts_env() {
    if [ "$(uname -s)" = "Darwin" ]; then
        printf 'TTS_PROVIDER=avspeech'
    else
        printf 'TTS_PROVIDER=kokoro'
    fi
}

# Run an installer in non-interactive mode (stdin from /dev/null). All prompts
# must fall back to defaults without blocking. Args after the installer path
# are forwarded as KEY=VAL env pairs to `env` (no eval, no quoting gotchas).
run_installer_noninteractive() {
    _installer="$1"; shift
    env "$@" </dev/null bash "$_installer"
}

# ═══════════════════════════════════════════════════════════════════════════════
# Test 1 — install.sh (non-interactive) with verified binary checksum
# ═══════════════════════════════════════════════════════════════════════════════
echo ""
echo "═══════════════════════════════════════════════"
echo "  Test 1: install.sh (non-interactive)"
echo "═══════════════════════════════════════════════"
echo ""

INSTALL_DIR="$TEST_DIR/install-test"
# shellcheck disable=SC2046
run_installer_noninteractive "$PROJECT_ROOT/install.sh" \
    "SENESCHAL_HOME=$INSTALL_DIR" \
    "BIN_DIR=$INSTALL_DIR/launcher" \
    "GITHUB_REPO=danieltvela/seneschal-voicebot" \
    "SENESCHAL_VERSION=" \
    $(host_tts_env) \
    "WHISPER_MODEL_URL=http://localhost:9876/ggml-large-v3-turbo.bin" \
    "VAD_MODEL_URL=http://localhost:9876/silero_vad.onnx" \
    "KOKORO_MODEL_URL=http://localhost:9876/kokoro-v1.0.onnx" \
    "KOKORO_VOICES_URL=http://localhost:9876/voices-v1.0.bin"

echo ""
echo "--- Verifying install.sh ---"
ERR=0
check_file "$INSTALL_DIR/bin/seneschal"                        "Binary installed"        || ERR=1
check_file "$INSTALL_DIR/models/ggml-silero-vad.bin"            "VAD model"               || ERR=1
if [ -f "$INSTALL_DIR/models/smart-turn-v3.2-cpu.onnx" ]; then
    echo "  [!!] Smart Turn EOT model should be opt-in (SENESCHAL_ENABLE_EOT=1)"
    ERR=1
else
    echo "  [+] Smart Turn EOT model not installed by default"
fi
check_file "$INSTALL_DIR/seneschal.pro.toml"                    "Default config (seneschal.pro.toml)" || ERR=1
check_file "$INSTALL_DIR/launcher/seneschal"                   "Launcher script"         || ERR=1
check_grep "$INSTALL_DIR/launcher/seneschal" "seneschal"        "Launcher references binary"            || ERR=1
check_no_grep "$INSTALL_DIR/launcher/seneschal" '2>/dev/null'   "Launcher does not suppress startup errors" || ERR=1
check_grep "$INSTALL_DIR/seneschal.pro.toml" '^eot_activation_enabled = false$' "TOML disables EOT activation by default" || ERR=1
check_grep "$INSTALL_DIR/seneschal.pro.toml" '^turn_policy = "legacy"$' "TOML keeps conservative legacy turn policy" || ERR=1
check_grep "$INSTALL_DIR/seneschal.pro.toml" '^interruption_mode = "vad"$' "TOML keeps conservative vad interruption" || ERR=1
check_not_grep "$INSTALL_DIR/seneschal.pro.toml" '^eot_model_path = ' "TOML does not activate Smart Turn by default" || ERR=1
check_not_grep "$INSTALL_DIR/seneschal.pro.toml" '^eot_model_sha256 = ' "TOML does not pin Smart Turn by default" || ERR=1
check_toml_providers_compiled "$INSTALL_DIR/seneschal.pro.toml" || ERR=1

if [ "$(uname -s)" = "Linux" ]; then
    check_file "$INSTALL_DIR/models/ggml-large-v3-turbo.bin" "Whisper model (Linux default)" || ERR=1
    check_no_file "$INSTALL_DIR/models/parakeet-tdt-0.6b-v3-onnx" "No Parakeet model on Linux" || ERR=1
    check_grep "$INSTALL_DIR/seneschal.pro.toml" '^stt_provider = "whisper"' "TOML has whisper STT default (Linux)" || ERR=1
    check_no_grep "$INSTALL_DIR/seneschal.pro.toml" '^parakeet_model_dir' "TOML does not reference Parakeet (Linux)" || ERR=1
    check_file "$INSTALL_DIR/models/kokoro-v1.0.onnx" "Kokoro model (Linux)" || ERR=1
    check_file "$INSTALL_DIR/models/voices-v1.0.bin"  "Kokoro voices (Linux)" || ERR=1
    check_grep "$INSTALL_DIR/seneschal.pro.toml" '^tts_provider = "kokoro"' "TOML has kokoro (Linux path)" || ERR=1
else
    check_grep "$INSTALL_DIR/seneschal.pro.toml" '^stt_provider = "speech"' "TOML has speech STT (macOS local preset)" || ERR=1
    check_grep "$INSTALL_DIR/seneschal.pro.toml" '^tts_provider = "avspeech"' "TOML has avspeech (macOS path)" || ERR=1
    check_grep "$INSTALL_DIR/seneschal.pro.toml" '^avspeech_voice = "' "TOML has avspeech_voice (macOS path)" || ERR=1
    check_no_file "$INSTALL_DIR/models/parakeet-tdt-0.6b-v3-onnx" "No Parakeet model on macOS local preset" || ERR=1
fi

if [ "$ERR" = "1" ]; then
    echo ""
    echo "FAILED: install.sh test — missing files or invalid config"
    exit 1
fi
echo ""
echo "  [+] install.sh test passed"

# ═══════════════════════════════════════════════════════════════════════════
# Test 1.5 — corrupt tarball checksum is rejected before extraction
# ═══════════════════════════════════════════════════════════════════════════
echo ""
echo "═══════════════════════════════════════════════"
echo "  Test 1.5: bad tarball SHA-256 is rejected"
echo "═══════════════════════════════════════════════"
echo ""

BAD_SHA_DIR="$TEST_DIR/install-bad-sha"
BAD_SHA_LOG="$TEST_DIR/bad-sha.log"
# The mock maps this sentinel version to a mismatching .sha256 fixture.
if env \
    "SENESCHAL_HOME=$BAD_SHA_DIR" \
    "BIN_DIR=$BAD_SHA_DIR/launcher" \
    "GITHUB_REPO=danieltvela/seneschal-voicebot" \
    "SENESCHAL_VERSION=seneschal-bad" \
    "TTS_PROVIDER=kokoro" \
    bash "$PROJECT_ROOT/install.sh" </dev/null >"$BAD_SHA_LOG" 2>&1; then
    echo "  [!!] installer accepted a tarball with a bad checksum"
    exit 1
fi
if ! grep -q 'SHA-256 mismatch' "$BAD_SHA_LOG"; then
    echo "  [!!] missing SHA-256 mismatch error"
    tail -40 "$BAD_SHA_LOG"
    exit 1
fi
check_no_file "$BAD_SHA_DIR/bin/seneschal" "No binary extracted after checksum mismatch" || exit 1
check_no_file "$BAD_SHA_DIR/models/ggml-silero-vad.bin" "No models installed after checksum mismatch" || exit 1
echo "  [+] checksum verification test passed"

# ═══════════════════════════════════════════════════════════════════════════
# Test 2 — STT_PROVIDER=whisper env override
# ═══════════════════════════════════════════════════════════════════════════
echo ""
echo "═══════════════════════════════════════════════"
echo "  Test 2: STT_PROVIDER=whisper env override"
echo "═══════════════════════════════════════════════"
echo ""

WHISPER_DIR="$TEST_DIR/install-whisper-test"
# shellcheck disable=SC2046
run_installer_noninteractive "$PROJECT_ROOT/install.sh" \
    "SENESCHAL_HOME=$WHISPER_DIR" \
    "BIN_DIR=$WHISPER_DIR/launcher" \
    "GITHUB_REPO=danieltvela/seneschal-voicebot" \
    "STT_PROVIDER=whisper" \
    $(host_tts_env) \
    "WHISPER_MODEL_URL=http://localhost:9876/ggml-large-v3-turbo.bin" \
    "VAD_MODEL_URL=http://localhost:9876/silero_vad.onnx" \
    "KOKORO_MODEL_URL=http://localhost:9876/kokoro-v1.0.onnx" \
    "KOKORO_VOICES_URL=http://localhost:9876/voices-v1.0.bin"

echo ""
echo "--- Verifying whisper-provider install ---"
ERR=0
check_file "$WHISPER_DIR/models/ggml-large-v3-turbo.bin" "Whisper model via STT_PROVIDER=whisper" || ERR=1
check_grep "$WHISPER_DIR/seneschal.pro.toml" '^stt_provider = "whisper"' "TOML has whisper provider" || ERR=1
check_toml_providers_compiled "$WHISPER_DIR/seneschal.pro.toml" || ERR=1
check_no_file "$WHISPER_DIR/models/parakeet-tdt-0.6b-v3-onnx" "Parakeet dir must not exist when STT_PROVIDER=whisper" || ERR=1

if [ "$ERR" = "1" ]; then
    echo ""
    echo "FAILED: whisper-provider test"
    exit 1
fi
echo ""
echo "  [+] whisper-provider test passed"

# ═══════════════════════════════════════════════════════════════════════════════
# Test 3 — custom Whisper model (tiny) via env override
# ═══════════════════════════════════════════════════════════════════════════════
echo ""
echo "═══════════════════════════════════════════════"
echo "  Test 3: WHISPER_MODEL override points to tiny"
echo "═══════════════════════════════════════════════"
echo ""

TINY_DIR="$TEST_DIR/install-tiny-test"
# shellcheck disable=SC2046
run_installer_noninteractive "$PROJECT_ROOT/install.sh" \
    "SENESCHAL_HOME=$TINY_DIR" \
    "BIN_DIR=$TINY_DIR/launcher" \
    "GITHUB_REPO=danieltvela/seneschal-voicebot" \
    "STT_PROVIDER=whisper" \
    $(host_tts_env) \
    "WHISPER_MODEL_URL=http://localhost:9876/ggml-tiny.bin" \
    "VAD_MODEL_URL=http://localhost:9876/silero_vad.onnx" \
    "KOKORO_MODEL_URL=http://localhost:9876/kokoro-v1.0.onnx" \
    "KOKORO_VOICES_URL=http://localhost:9876/voices-v1.0.bin"

ERR=0
check_file "$TINY_DIR/models/ggml-tiny.bin" "Whisper tiny model via env override" || ERR=1
if [ "$ERR" = "1" ]; then
    echo ""
    echo "FAILED: tiny model test"
    exit 1
fi
echo ""
echo "  [+] tiny model test passed"

# ═══════════════════════════════════════════════════════════════════════════════
# Test 3.5 — Phonon preflight without HF_TOKEN fails fast with guidance
# ═══════════════════════════════════════════════════════════════════════════════
echo ""
echo "═══════════════════════════════════════════════"
echo "  Test 3.5: Phonon preflight without HF_TOKEN"
echo "═══════════════════════════════════════════════"
echo ""

PHONON_GATED_DIR="$TEST_DIR/install-phonon-gated"
PHONON_GATED_LOG="$TEST_DIR/phonon-gated.log"
if env -u HF_TOKEN -u HF_TOKEN_PATH \
       "HF_HOME=$TEST_DIR/no-hf-home" \
       "TTS_PROVIDER=phonon" \
       "SENESCHAL_HOME=$PHONON_GATED_DIR" \
       "BIN_DIR=$PHONON_GATED_DIR/launcher" \
       "GITHUB_REPO=localhost:9876" \
       bash "$PROJECT_ROOT/install.sh" </dev/null >"$PHONON_GATED_LOG" 2>&1; then
    echo "  [!!] Phonon install without HF_TOKEN unexpectedly succeeded"
    exit 1
fi
if ! grep -q 'Phonon 40m needs a Hugging Face token' "$PHONON_GATED_LOG"; then
    echo "  [!!] missing actionable HF_TOKEN guidance"
    tail -40 "$PHONON_GATED_LOG"
    exit 1
fi
if [ -e "$PHONON_GATED_DIR/bin/seneschal" ]; then
    echo "  [!!] binary was downloaded before the Phonon token preflight"
    exit 1
fi
echo "  [+] Phonon token preflight fails fast with guidance"

# ═══════════════════════════════════════════════════════════════════════════
# Test 3.6 — unavailable provider is rejected (negative test)
# ═══════════════════════════════════════════════════════════════════════════
echo ""
echo "═══════════════════════════════════════════════"
echo "  Test 3.6: unavailable provider is rejected"
echo "═══════════════════════════════════════════════"
echo ""

UNAVAILABLE_DIR="$TEST_DIR/install-unavailable"
UNAVAILABLE_LOG="$TEST_DIR/unavailable.log"
if [ "$(uname -s)" = "Darwin" ]; then
    # The macOS fixture binary compiles only avspeech for TTS.
    _provider_env=("TTS_PROVIDER=phonon")
    _expected_error="TTS_PROVIDER='phonon' is not compiled"
else
    # The Linux release fixture compiles no parakeet.
    _provider_env=("TTS_PROVIDER=kokoro" "STT_PROVIDER=parakeet")
    _expected_error="STT_PROVIDER='parakeet' is not compiled"
fi
if env \
    "SENESCHAL_HOME=$UNAVAILABLE_DIR" \
    "BIN_DIR=$UNAVAILABLE_DIR/launcher" \
    "GITHUB_REPO=danieltvela/seneschal-voicebot" \
    "${_provider_env[@]}" \
    "WHISPER_MODEL_URL=http://localhost:9876/ggml-large-v3-turbo.bin" \
    "VAD_MODEL_URL=http://localhost:9876/silero_vad.onnx" \
    "KOKORO_MODEL_URL=http://localhost:9876/kokoro-v1.0.onnx" \
    "KOKORO_VOICES_URL=http://localhost:9876/voices-v1.0.bin" \
    bash "$PROJECT_ROOT/install.sh" </dev/null >"$UNAVAILABLE_LOG" 2>&1; then
    echo "  [!!] installer accepted an uncompiled provider"
    exit 1
fi
if ! grep -q "$_expected_error" "$UNAVAILABLE_LOG"; then
    echo "  [!!] missing actionable unavailable-provider error"
    tail -40 "$UNAVAILABLE_LOG"
    exit 1
fi
if [ -e "$UNAVAILABLE_DIR/models/parakeet-tdt-0.6b-v3-onnx" ]; then
    echo "  [!!] Parakeet models were downloaded for an unavailable provider"
    exit 1
fi
check_no_file "$UNAVAILABLE_DIR/seneschal.pro.toml" "No config written with uncompiled provider" || exit 1
echo "  [+] unavailable-provider test passed"

# ═══════════════════════════════════════════════════════════════════════════
# Test 4 — SIMULATE_LLM_DOWN (LLM probe returns failure)
# ═══════════════════════════════════════════════════════════════════════════
if [ "${SIMULATE_LLM_DOWN:-0}" = "1" ]; then
    echo ""
    echo "═══════════════════════════════════════════════"
    echo "  Test 4: LLM probe reports down — installer warns but completes"
    echo "═══════════════════════════════════════════════"
    echo ""

    LLM_DOWN_DIR="$TEST_DIR/llm-down-test"
    # shellcheck disable=SC2046
    run_installer_noninteractive "$PROJECT_ROOT/install.sh" \
        "SENESCHAL_HOME=$LLM_DOWN_DIR" \
        "BIN_DIR=$LLM_DOWN_DIR/launcher" \
        "GITHUB_REPO=danieltvela/seneschal-voicebot" \
        $(host_tts_env) \
        "WHISPER_MODEL_URL=http://localhost:9876/ggml-large-v3-turbo.bin" \
        "VAD_MODEL_URL=http://localhost:9876/silero_vad.onnx" \
        "KOKORO_MODEL_URL=http://localhost:9876/kokoro-v1.0.onnx" \
        "KOKORO_VOICES_URL=http://localhost:9876/voices-v1.0.bin"

    ERR=0
    check_file "$LLM_DOWN_DIR/bin/seneschal" "Binary installed even with LLM down" || ERR=1
    if [ "$ERR" = "1" ]; then
        echo ""
        echo "FAILED: LLM-down test"
        exit 1
    fi
    echo ""
    echo "  [+] LLM-down test passed"
fi

# ═══════════════════════════════════════════════════════════════════════════
# Test 5 — SIMULATE_MISSING_VAD (expected failure)
# ═══════════════════════════════════════════════════════════════════════════
if [ "${SIMULATE_MISSING_VAD:-0}" = "1" ]; then
    echo ""
    echo "═══════════════════════════════════════════════"
    echo "  Test 5: SIMULATE_MISSING_VAD"
    echo "═══════════════════════════════════════════════"
    echo ""

    echo "  Removing VAD model to simulate missing asset..."
    rm -f "$INSTALL_DIR/models/ggml-silero-vad.bin"

    if [ ! -f "$INSTALL_DIR/models/ggml-silero-vad.bin" ]; then
        echo ""
        echo "  VAD model missing as expected"
        echo "  Test 5 FAILED intentionally — missing VAD detected correctly."
        exit 1
    fi
fi

# ── Success ──────────────────────────────────────────────────────────────────
echo ""
echo "═══════════════════════════════════════════════"
echo "  All installer smoke tests passed"
echo "═══════════════════════════════════════════════"
exit 0
