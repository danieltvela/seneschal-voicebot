#!/usr/bin/env bash
# Deterministic self-checks for scripts/qa.sh.
#
# Uses fake cargo/rustc/curl binaries so the harness can be verified without
# building the Rust workspace or contacting live services.
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
QA="$ROOT/scripts/qa.sh"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/seneschal-qa-selfcheck.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
BIN="$TMP/bin"
LOG="$TMP/cargo.log"
mkdir -p "$BIN"
: >"$LOG"

cat >"$BIN/cargo" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"${FAKE_CARGO_LOG:?}"
if [[ "${1:-}" == "--version" ]]; then
    echo "cargo 0.0.0-fake"
    exit 0
fi
args="$*"
if [[ " $args " == *" fmt "* && "${FAKE_FAIL_FMT:-0}" == "1" ]]; then
    echo "fake fmt failure" >&2
    exit 1
fi
if [[ " $args " == *" --list "* ]]; then
    printf 'e2e_tests::e2e_barge_in_before_first_byte_cancels_llm: test\n'
    printf 'e2e_tests::e2e_barge_in_interrupts_stream_and_tts_and_next_turn_is_clean: test\n'
    if [[ "${FAKE_OMIT_AGENT_BARGE_IN:-0}" != "1" ]]; then
        printf 'e2e_tests::e2e_agent_owned_barge_in_interrupts_stream_and_tts: test\n'
    fi
    exit 0
fi
if [[ " $args " == *" test "* ]]; then
    printf 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n'
fi
exit 0
EOF
chmod +x "$BIN/cargo"

cat >"$BIN/rustc" <<'EOF'
#!/usr/bin/env bash
echo "rustc 0.0.0-fake"
EOF
chmod +x "$BIN/rustc"

cat >"$BIN/curl" <<'EOF'
#!/usr/bin/env bash
if [[ "${FAKE_CURL_OK:-0}" == "1" ]]; then
    exit 0
fi
exit 7
EOF
chmod +x "$BIN/curl"

QA_OUT=""
QA_RC=0
run_qa() {
    local mode="$1"
    shift
    : >"$LOG"
    local -a envs=(
        "PATH=$BIN:$PATH"
        "QA_NO_COLOR=1"
        "FAKE_CARGO_LOG=$LOG"
    )
    if [[ -n "${RUN_CARGO:-}" ]]; then
        envs+=("CARGO=$RUN_CARGO")
    else
        envs+=("CARGO=$BIN/cargo")
    fi
    envs+=("$@")
    set +e
    QA_OUT="$(cd "$ROOT" && env "${envs[@]}" bash "$QA" "$mode" 2>&1)"
    QA_RC=$?
    set -e
}

failures=0
pass_case() { printf 'PASS %s\n' "$1"; }
fail_case() {
    printf 'FAIL %s\n' "$1"
    if [[ -n "${2:-}" ]]; then
        printf '%s\n' "$2" | sed 's/^/    /'
    fi
    failures=$((failures + 1))
}
assert_rc() {
    local name="$1" expected="$2"
    if [[ "$QA_RC" -eq "$expected" ]]; then
        pass_case "$name"
    else
        fail_case "$name" "expected exit $expected, got $QA_RC; output:\n$QA_OUT"
    fi
}
assert_log_contains() {
    local name="$1" needle="$2"
    if grep -qF -- "$needle" "$LOG"; then
        pass_case "$name"
    else
        fail_case "$name" "cargo log missing '$needle':\n$(cat "$LOG")"
    fi
}
assert_log_not_contains() {
    local name="$1" needle="$2"
    if ! grep -qF -- "$needle" "$LOG"; then
        pass_case "$name"
    else
        fail_case "$name" "cargo log unexpectedly contains '$needle':\n$(cat "$LOG")"
    fi
}
assert_out_contains() {
    local name="$1" needle="$2"
    if grep -qF -- "$needle" <<<"$QA_OUT"; then
        pass_case "$name"
    else
        fail_case "$name" "output missing '$needle':\n$QA_OUT"
    fi
}

# 1. Required-tool preflight fails clearly before any stage runs.
RUN_CARGO="/nonexistent/cargo" run_qa fmt
unset RUN_CARGO
assert_rc "missing cargo fails" 1
assert_out_contains "missing cargo names the tool" "required tool not found: /nonexistent/cargo"

# 2. Clippy and test-ci cover the whole workspace and are locked.
run_qa lint
assert_rc "lint stage passes" 0
assert_log_contains "lint invokes clippy --workspace --locked" "clippy --workspace --all-targets --locked"

run_qa test-ci
assert_rc "test-ci stage passes" 0
assert_log_contains "test-ci invokes workspace full locked" "test --workspace --features full --locked"

# 3. QA_KEEP_GOING continues after failure, still exits nonzero.
run_qa fast QA_KEEP_GOING=1 FAKE_FAIL_FMT=1
assert_rc "keep-going fast exits 1 when a stage failed" 1
assert_out_contains "keep-going records fmt failure" "[FAIL] fmt"
assert_log_contains "keep-going reached clippy" "clippy --workspace --all-targets --locked"
assert_log_contains "keep-going reached build" "build --features full --locked"

# Without QA_KEEP_GOING, fast stops at the first failing stage.
run_qa fast FAKE_FAIL_FMT=1
assert_rc "fast aborts on failure" 1
assert_log_not_contains "aborted fast does not reach clippy" "clippy"
assert_log_contains "aborted fast ran fmt" "fmt --all -- --check"

# 4. LLM health check probes LLM_URL even when explicitly set.
run_qa test-llm LLM_URL=http://127.0.0.1:59999 FAKE_CURL_OK=0
assert_rc "unreachable LLM_URL is skipped" 0
assert_out_contains "LLM skip names configured URL" "no LLM server reachable on http://127.0.0.1:59999"
assert_log_not_contains "unreachable LLM does not run cargo test" "test --workspace --locked"

run_qa test-llm LLM_URL=http://127.0.0.1:59999 FAKE_CURL_OK=1
assert_rc "reachable LLM runs tests" 0
assert_log_contains "LLM tests run workspace locked" "test --workspace --locked --quiet -- --ignored llm"

# 5. All three contractual barge-in tests are guarded, and test-barge-in runs all three.
run_qa test-e2e
assert_rc "test-e2e passes with all guards" 0
assert_log_contains "test-e2e lists barge-in tests" "--ignored --list"
assert_log_contains "test-e2e runs all e2e tests" "e2e -- --ignored"

run_qa test-e2e FAKE_OMIT_AGENT_BARGE_IN=1
assert_rc "test-e2e fails when agent-owned barge-in test is missing" 1
assert_out_contains "test-e2e names missing agent-owned test" "e2e_agent_owned_barge_in_interrupts_stream_and_tts"

run_qa test-barge-in
assert_rc "test-barge-in passes with all guards" 0
assert_log_contains "test-barge-in selects before-first-byte test" "e2e_barge_in_before_first_byte_cancels_llm"
assert_log_contains "test-barge-in selects mid-stream test" "e2e_barge_in_interrupts_stream_and_tts_and_next_turn_is_clean"
assert_log_contains "test-barge-in selects agent-owned test" "e2e_agent_owned_barge_in_interrupts_stream_and_tts"

run_qa test-barge-in FAKE_OMIT_AGENT_BARGE_IN=1
assert_rc "test-barge-in fails when agent-owned test is missing" 1
assert_out_contains "test-barge-in names missing agent-owned test" "e2e_agent_owned_barge_in_interrupts_stream_and_tts"

if [[ "$failures" -gt 0 ]]; then
    printf '\n%d QA self-check(s) failed\n' "$failures"
    exit 1
fi
printf '\nAll QA self-checks passed\n'
