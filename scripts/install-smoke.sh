#!/usr/bin/env bash
# Real post-install smoke test for install.sh.
#
# Unlike scripts/test-installers.sh (strict fakes, fully offline), this script
# installs a real built seneschal binary through the tagged public install flow
# served from a local HTTP mirror, verifies the generated TOML against the
# binary's own --print-providers report, runs --doctor, then starts the
# installed daemon with null audio and completes one mock SSE LLM turn over the
# Control API.
#
# Requires: bash, curl, python3, sha256sum/shasum, tar, a built binary with
# `control` and `openai-tts` features (plus any other features you want to
# prove), and the Linux/macOS runtime libraries needed to run it.
#
# Usage:
#   SENESCHAL_BIN=target/release/seneschal bash scripts/install-smoke.sh
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
BIN="${SENESCHAL_BIN:-$PROJECT_ROOT/target/release/seneschal}"
TAG="${SENESCHAL_TAG:-v0.0.0-install-smoke}"

if [ ! -x "$BIN" ]; then
    echo "install-smoke: SENESCHAL_BIN is missing or not executable: $BIN" >&2
    echo "Build one first, e.g.: cargo build --release --locked --bin seneschal --features control,openai-tts,eot-smart-turn" >&2
    exit 2
fi

for tool in curl python3 tar; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "install-smoke: required tool not found: $tool" >&2
        exit 2
    fi
done
REAL_CURL="$(command -v curl)"

case "$(uname -s)" in
    Linux) PLATFORM="unknown-linux-gnu" ;;
    Darwin) PLATFORM="apple-darwin" ;;
    *) echo "install-smoke: unsupported OS $(uname -s)" >&2; exit 2 ;;
esac
case "$(uname -m)" in
    x86_64) ARCH_TRIPLE="x86_64" ;;
    arm64 | aarch64) ARCH_TRIPLE="aarch64" ;;
    *) echo "install-smoke: unsupported architecture $(uname -m)" >&2; exit 2 ;;
esac
TARGET="${ARCH_TRIPLE}-${PLATFORM}"
TARBALL="seneschal-${TARGET}.tar.gz"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/seneschal-install-smoke.XXXXXX")"
SERVER_PID=""
DAEMON_PID=""

cleanup() {
    if [ -n "$DAEMON_PID" ] && kill -0 "$DAEMON_PID" 2>/dev/null; then
        kill -TERM "$DAEMON_PID" 2>/dev/null || true
        for _ in $(seq 1 50); do
            kill -0 "$DAEMON_PID" 2>/dev/null || break
            sleep 0.1
        done
        kill -KILL "$DAEMON_PID" 2>/dev/null || true
    fi
    if [ -n "$SERVER_PID" ] && kill -0 "$SERVER_PID" 2>/dev/null; then
        kill -TERM "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
    fi
    rm -rf "$TMP"
}
trap cleanup EXIT

fail() {
    echo "install-smoke FAILED: $*" >&2
    if [ -f "$TMP/install.log" ]; then
        echo "--- install.log (tail) ---" >&2
        tail -60 "$TMP/install.log" >&2
    fi
    if [ -f "$TMP/doctor.log" ]; then
        echo "--- doctor.log ---" >&2
        cat "$TMP/doctor.log" >&2
    fi
    if [ -f "$TMP/daemon.log" ]; then
        echo "--- daemon.log (tail) ---" >&2
        tail -80 "$TMP/daemon.log" >&2
    fi
    exit 1
}

mkdir -p "$TMP/release" "$TMP/fixtures" "$TMP/mock-bin" "$TMP/runtime"
chmod 700 "$TMP/runtime"
cp "$BIN" "$TMP/release/seneschal"
chmod +x "$TMP/release/seneschal"
tar -czf "$TMP/release/$TARBALL" -C "$TMP/release" seneschal
if command -v sha256sum >/dev/null 2>&1; then
    HASH_TOOL="sha256sum"
    HASH_AWK="{print \$1}"
else
    HASH_TOOL="shasum"
    HASH_AWK="{print \$1}"
fi
if [ "$HASH_TOOL" = "shasum" ]; then
    TARBALL_SHA="$(shasum -a 256 "$TMP/release/$TARBALL" | awk "$HASH_AWK")"
else
    TARBALL_SHA="$(sha256sum "$TMP/release/$TARBALL" | awk "$HASH_AWK")"
fi
printf '%s  %s\n' "$TARBALL_SHA" "$TARBALL" > "$TMP/release/$TARBALL.sha256"

printf 'SENESCHAL_VAD_FIXTURE\n' > "$TMP/fixtures/vad.bin"
printf 'SENESCHAL_EOT_FIXTURE\n' > "$TMP/fixtures/smart-turn-v3.2-cpu.onnx"
if [ "$HASH_TOOL" = "shasum" ]; then
    EOT_SHA="$(shasum -a 256 "$TMP/fixtures/smart-turn-v3.2-cpu.onnx" | awk '{print $1}')"
else
    EOT_SHA="$(sha256sum "$TMP/fixtures/smart-turn-v3.2-cpu.onnx" | awk '{print $1}')"
fi

python3 "$SCRIPT_DIR/install-smoke-server.py" \
    --port-file "$TMP/port" \
    --log "$TMP/mock-requests.log" \
    --release-dir "$TMP/release" \
    --fixtures-dir "$TMP/fixtures" \
    --install-sh "$PROJECT_ROOT/install.sh" \
    --triple "$TARGET" \
    --tag "$TAG" > "$TMP/server.log" 2>&1 &
SERVER_PID=$!

for _ in $(seq 1 100); do
    [ -s "$TMP/port" ] && break
    kill -0 "$SERVER_PID" 2>/dev/null || fail "mock server exited before writing its port"
    sleep 0.1
done
[ -s "$TMP/port" ] || fail "mock server did not report a port"
PORT="$(cat "$TMP/port")"
BASE="http://127.0.0.1:$PORT"

# Rewrite only the GitHub release host to the local mirror; every other curl
# argument is forwarded unchanged so the real download path is exercised.
cat > "$TMP/mock-bin/curl" << EOF
#!/usr/bin/env bash
set -euo pipefail
args=()
for arg in "\$@"; do
    case "\$arg" in
        https://github.com/*/releases/*) args+=("$BASE/releases/\${arg#*releases/}") ;;
        *) args+=("\$arg") ;;
    esac
done
exec "$REAL_CURL" "\${args[@]}"
EOF
chmod +x "$TMP/mock-bin/curl"

echo "=== Checking the public releases/latest install.sh URL shape ==="
if ! env "PATH=$TMP/mock-bin:$PATH" curl -fsSL \
    "https://github.com/danieltvela/seneschal-voicebot/releases/latest/download/install.sh" \
    >/dev/null 2>&1; then
    fail "releases/latest/download/install.sh returned an error"
fi
grep -q 'GET /releases/latest/download/install.sh' "$TMP/mock-requests.log" \
    || fail "latest install.sh URL was not requested from the mirror"

echo "=== Installing from local tagged mirror ($TAG) ==="
INSTALL_HOME="$TMP/home"
mkdir -p "$INSTALL_HOME"
if ! env \
    "PATH=$TMP/mock-bin:$PATH" \
    "SENESCHAL_HOME=$INSTALL_HOME" \
    "BIN_DIR=$TMP/bin" \
    "SENESCHAL_VERSION=$TAG" \
    "GITHUB_REPO=danieltvela/seneschal-voicebot" \
    "SENESCHAL_PRESET=linux-nemo" \
    "LLM_URL=$BASE/llm" \
    "LLM_MODEL=mock-model" \
    "STT_URL=$BASE/stt" \
    "OPENAI_TTS_URL=$BASE/tts" \
    "VAD_MODEL_URL=$BASE/fixtures/vad.bin" \
    "EOT_MODEL_URL=$BASE/fixtures/smart-turn-v3.2-cpu.onnx" \
    "EOT_MODEL_SHA256=$EOT_SHA" \
    bash -c 'set -o pipefail; curl -fsSL "https://github.com/danieltvela/seneschal-voicebot/releases/download/'"$TAG"'/install.sh" | bash' \
    > "$TMP/install.log" 2>&1; then
    fail "install.sh failed"
fi

CONFIG="$INSTALL_HOME/seneschal.pro.toml"
[ -f "$CONFIG" ] || fail "missing generated config: $CONFIG"
[ -x "$INSTALL_HOME/bin/seneschal" ] || fail "missing installed binary"
[ -x "$TMP/bin/seneschal" ] || fail "missing installed launcher"
grep -q '^stt_provider = ' "$CONFIG" || fail "config missing stt_provider"
grep -q '^tts_provider = ' "$CONFIG" || fail "config missing tts_provider"

echo "=== Checking generated providers against the installed binary ==="
PROVIDERS="$("$INSTALL_HOME/bin/seneschal" --print-providers)"
printf '%s\n' "$PROVIDERS"
STT_LIST="$(printf '%s\n' "$PROVIDERS" | awk -F= '$1 == "stt" {print $2; exit}' | tr ',' ' ')"
TTS_LIST="$(printf '%s\n' "$PROVIDERS" | awk -F= '$1 == "tts" {print $2; exit}' | tr ',' ' ')"
CFG_STT="$(sed -n 's/^stt_provider = "\([^"]*\)"/\1/p' "$CONFIG" | head -n 1)"
CFG_TTS="$(sed -n 's/^tts_provider = "\([^"]*\)"/\1/p' "$CONFIG" | head -n 1)"
case " $STT_LIST " in *" $CFG_STT "*) ;; *) fail "config stt_provider '$CFG_STT' not in compiled [$STT_LIST]" ;; esac
case " $TTS_LIST " in *" $CFG_TTS "*) ;; *) fail "config tts_provider '$CFG_TTS' not in compiled [$TTS_LIST]" ;; esac
echo "  providers OK: stt=$CFG_STT tts=$CFG_TTS"

echo "=== Running installed --doctor health/config check ==="
if ! env "SENECHAL_HOME=$INSTALL_HOME" "$TMP/bin/seneschal" --doctor \
    > "$TMP/doctor.log" 2>&1; then
    fail "--doctor exited nonzero"
fi
grep -q 'seneschal.pro.toml' "$TMP/doctor.log" \
    || fail "--doctor did not report the active config file"
grep -q 'mock-model' "$TMP/doctor.log" \
    || fail "--doctor did not load the generated config (LLM model missing)"
# Headless containers intentionally have no audio device; the doctor audio
# checks are expected to report that. Config/endpoint checks still probe the
# local mock services, which the request log verifies below.
grep -q 'GET /llm/v1/models' "$TMP/mock-requests.log" \
    || fail "--doctor did not probe the LLM endpoint"
grep -q 'GET /tts/v1/models' "$TMP/mock-requests.log" \
    || fail "--doctor did not probe the OpenAI TTS endpoint"
echo "  --doctor config/endpoint health OK"

echo "=== Starting installed daemon with null audio ==="
read -r DAEMON_PORT < <(python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
)
CONTROL_TOKEN="smoke-token-0123456789abcdef0123456789abcdef"
env \
    "XDG_RUNTIME_DIR=$TMP/runtime" \
    "CONTROL_PORT=$DAEMON_PORT" \
    "CONTROL_HOST=127.0.0.1" \
    "CONTROL_ACCESS_TOKEN=$CONTROL_TOKEN" \
    "AUDIO_INPUT_DEVICE=__seneschal_no_input__" \
    "AUDIO_OUTPUT_DEVICE=__seneschal_no_output__" \
    "SENESCHAL_DEFER_STARTUP_GREETING=1" \
    "DEVICE_MONITOR_ENABLED=0" \
    "SPEAKER_ENABLED=0" \
    "SCHEDULER_ENABLED=0" \
    "DEEP_WORKER_ENABLED=0" \
    "RUST_LOG=info" \
    "$TMP/bin/seneschal" > "$TMP/daemon.log" 2>&1 &
DAEMON_PID=$!

READY=0
for _ in $(seq 1 300); do
    if ! kill -0 "$DAEMON_PID" 2>/dev/null; then
        fail "daemon exited before reaching ready state"
    fi
    if "$REAL_CURL" -fsS -H "Authorization: Bearer $CONTROL_TOKEN" \
        "http://127.0.0.1:$DAEMON_PORT/control/health" >/dev/null 2>&1; then
        READY=1
        break
    fi
    sleep 0.1
done
[ "$READY" = "1" ] || fail "daemon did not reach Control health ready state"
echo "  daemon ready on Control port $DAEMON_PORT"

STATE="$( "$REAL_CURL" -fsS -H "Authorization: Bearer $CONTROL_TOKEN" \
    "http://127.0.0.1:$DAEMON_PORT/control/state" )"
echo "  initial state: $STATE"

HTTP_CODE="$( "$REAL_CURL" -sS -o /dev/null -w '%{http_code}' \
    -X POST -H "Authorization: Bearer $CONTROL_TOKEN" \
    -H 'Content-Type: application/json' \
    -d '{"text":"Hola"}' \
    "http://127.0.0.1:$DAEMON_PORT/control/input" )"
[ "$HTTP_CODE" = "204" ] || fail "POST /control/input returned HTTP $HTTP_CODE"

TURN_OK=0
for _ in $(seq 1 300); do
    if ! kill -0 "$DAEMON_PID" 2>/dev/null; then
        fail "daemon exited during mock turn"
    fi
    HISTORY="$("$REAL_CURL" -fsS -H "Authorization: Bearer $CONTROL_TOKEN" \
        "http://127.0.0.1:$DAEMON_PORT/control/history" 2>/dev/null || true)"
    if grep -q 'Respuesta simulada\.' <<< "$HISTORY"; then
        TURN_OK=1
        break
    fi
    sleep 0.1
done
[ "$TURN_OK" = "1" ] || fail "daemon did not complete the mock SSE LLM turn"
grep -q 'POST /llm/v1/chat/completions' "$TMP/mock-requests.log" \
    || fail "local SSE LLM mock never received /v1/chat/completions"
grep -q 'POST /tts/v1/audio/speech' "$TMP/mock-requests.log" \
    || fail "local TTS mock never received /v1/audio/speech"
echo "  mock turn OK: SSE LLM response reached history and TTS mock"

echo "=== install-smoke PASSED ==="
