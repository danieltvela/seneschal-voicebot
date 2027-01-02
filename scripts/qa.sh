#!/usr/bin/env bash
# scripts/qa.sh — Seneschal Quality Assurance harness.
#
# Public API:
#   bash scripts/qa.sh [MODE|STAGE]
#
# Modes:  fast (default) | full | all
# Stages: fmt | lint | test | test-ci | test-e2e | test-installers | test-barge-in
#         | test-stt | test-llm | test-openai | test-stt-openai | build | audit
#         | coverage
#
# Env overrides:
#   QA_NO_COLOR=1     disable ANSI colors
#   QA_SKIP=<csv>     stages to skip (e.g. "audit,coverage")
#   QA_KEEP_GOING=1   continue after a stage failure (default: abort)
#   CARGO=cargo       override the cargo binary
#
# Required tools: cargo and rustc must be available before any stage runs.
# Optional tools (curl for live-service stages, cargo-audit, cargo-llvm-cov)
# are checked by the stage that needs them; a missing tool is a stage failure,
# not a silent skip.
#
# Exit codes:
#   0   every requested stage ran to completion (or was explicitly skipped)
#   1   at least one stage failed
#   2   invalid mode/stage argument
#
# Each stage prints [PASS] / [FAIL] / [SKIP] with a one-line reason on failure.

set -uo pipefail

CARGO="${CARGO:-cargo}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
MODE="${1:-fast}"

if [[ -t 1 && -z "${QA_NO_COLOR:-}" ]]; then
    C_RED=$'\033[0;31m'
    C_GREEN=$'\033[0;32m'
    C_YELLOW=$'\033[1;33m'
    C_BLUE=$'\033[0;34m'
    C_BOLD=$'\033[1m'
    C_RESET=$'\033[0m'
else
    C_RED="" C_GREEN="" C_YELLOW="" C_BLUE="" C_BOLD="" C_RESET=""
fi

pass=0
fail=0
skip=0
declare -a STAGE_NAMES
declare -a STAGE_RESULTS

# Contractual strict-harness barge-in E2E tests. They must never silently drop
# out of QA because of a rename, a broken path or a filter that misses one.
REQUIRED_BARGE_IN_TESTS=(
    e2e_tests::e2e_barge_in_before_first_byte_cancels_llm
    e2e_tests::e2e_barge_in_interrupts_stream_and_tts_and_next_turn_is_clean
    e2e_tests::e2e_agent_owned_barge_in_interrupts_stream_and_tts
)

banner() {
    printf '\n%s%s=== %s ===%s\n' "$C_BOLD" "$C_BLUE" "$1" "$C_RESET"
}

stage_ok() {
    pass=$((pass + 1))
    STAGE_NAMES+=("$1")
    STAGE_RESULTS+=("ok")
    printf '%s[PASS]%s %s\n' "$C_GREEN" "$C_RESET" "$1"
}

stage_fail() {
    fail=$((fail + 1))
    STAGE_NAMES+=("$1")
    STAGE_RESULTS+=("fail")
    printf '%s[FAIL]%s %s — %s\n' "$C_RED" "$C_RESET" "$1" "$2"
}

stage_skip() {
    skip=$((skip + 1))
    STAGE_NAMES+=("$1")
    STAGE_RESULTS+=("skip")
    printf '%s[SKIP]%s %s — %s\n' "$C_YELLOW" "$C_RESET" "$1" "$2"
}

should_skip() {
    [[ -n "${QA_SKIP:-}" && ",${QA_SKIP}," == *",${1},"* ]]
}

require_tool() {
    local tool="$1"
    if ! command -v "$tool" >/dev/null 2>&1; then
        printf '%s[FAIL]%s required tool not found: %s\n' "$C_RED" "$C_RESET" "$tool" >&2
        return 1
    fi
    return 0
}

stage_fmt() {
    banner "Stage: fmt  (cargo fmt --all -- --check)"
    if (cd "$PROJECT_ROOT" && $CARGO fmt --all -- --check); then
        stage_ok "fmt"
    else
        stage_fail "fmt" "formatting issues — run 'cargo fmt' to fix"
        return 1
    fi
}

stage_lint() {
    banner "Stage: lint  (cargo clippy --workspace --all-targets --locked --no-deps -- -D warnings)"
    if (cd "$PROJECT_ROOT" && $CARGO clippy --workspace --all-targets --locked --no-deps -- -D warnings 2>&1 \
            | tail -n 80); then
        stage_ok "lint"
    else
        stage_fail "lint" "clippy reported warnings/errors"
        return 1
    fi
}

stage_test() {
    banner "Stage: test  (cargo test --workspace --locked, default features)"
    if (cd "$PROJECT_ROOT" && $CARGO test --workspace --locked --quiet 2>&1 | tail -n 50); then
        stage_ok "test"
    else
        stage_fail "test" "unit tests failed"
        return 1
    fi
}

stage_test_ci() {
    banner "Stage: test-ci  (cargo test --workspace --features full --locked)"
    if (cd "$PROJECT_ROOT" && $CARGO test --workspace --features "full" --locked --quiet 2>&1 \
            | tail -n 50); then
        stage_ok "test-ci"
    else
        stage_fail "test-ci" "feature-gated tests failed"
        return 1
    fi
}

verify_barge_in_discovery() {
    local stage="$1"
    local features="$2"
    local list
    if ! list="$(cd "$PROJECT_ROOT" && $CARGO test --workspace --features "$features" --locked --quiet barge_in_ -- --ignored --list 2>&1)"; then
        printf '%s\n' "$list" | tail -n 40
        stage_fail "$stage" "test discovery for barge-in tests failed"
        return 1
    fi
    local -a missing=()
    local required
    for required in "${REQUIRED_BARGE_IN_TESTS[@]}"; do
        if ! grep -qF "${required}: test" <<<"$list"; then
            missing+=("$required")
        fi
    done
    if [[ ${#missing[@]} -gt 0 ]]; then
        printf '%s\n' "$list" | tail -n 40
        stage_fail "$stage" "required barge-in tests not discovered: ${missing[*]}"
        return 1
    fi
    return 0
}

stage_test_e2e() {
    _e2e_features="full"
    if [ "$(uname -s)" = "Darwin" ]; then
        _e2e_features="$_e2e_features,avspeech"
    fi
    banner "Stage: test-e2e  (cargo test --workspace e2e --features $_e2e_features --locked -- --ignored, wiremock-based)"

    # Discovery guard: cargo exits 0 when a filter matches zero tests. All
    # three contractual barge-in tests must never silently drop out of QA.
    verify_barge_in_discovery "test-e2e" "$_e2e_features" || return 1

    local log cargo_ok=0 matched=0
    log="$(mktemp "${TMPDIR:-/tmp}/seneschal-test-e2e.XXXXXX")"
    if (cd "$PROJECT_ROOT" && $CARGO test --workspace --features "$_e2e_features" --locked --quiet e2e -- --ignored) >"$log" 2>&1; then
        cargo_ok=1
        matched=$(grep -cE 'test result: ok\. [1-9][0-9]* passed' "$log")
    fi
    tail -n 80 "$log"
    rm -f "$log"
    if [[ "$cargo_ok" -eq 1 && "$matched" -gt 0 ]]; then
        stage_ok "test-e2e"
    elif [[ "$cargo_ok" -eq 1 ]]; then
        stage_fail "test-e2e" "cargo reported ok but zero tests matched '-- --ignored e2e' (stale build fingerprints? rerun)"
        return 1
    else
        stage_fail "test-e2e" "e2e tests failed"
        return 1
    fi
}

stage_test_installers() {
    banner "Stage: test-installers  (bash scripts/test-installers.sh, offline strict fakes)"
    local log
    log="$(mktemp "${TMPDIR:-/tmp}/seneschal-test-installers.XXXXXX")"
    if (cd "$PROJECT_ROOT" && bash scripts/test-installers.sh) >"$log" 2>&1; then
        tail -n 5 "$log"
        rm -f "$log"
        stage_ok "test-installers"
    else
        tail -n 80 "$log"
        rm -f "$log"
        stage_fail "test-installers" "installer offline tests failed"
        return 1
    fi
}

stage_test_barge_in() {
    _e2e_features="full"
    if [ "$(uname -s)" = "Darwin" ]; then
        _e2e_features="$_e2e_features,avspeech"
    fi
    banner "Stage: test-barge-in  (three contractual barge-in tests, features $_e2e_features)"
    verify_barge_in_discovery "test-barge-in" "$_e2e_features" || return 1

    local required log
    for required in "${REQUIRED_BARGE_IN_TESTS[@]}"; do
        log="$(mktemp "${TMPDIR:-/tmp}/seneschal-test-barge-in.XXXXXX")"
        if ! (cd "$PROJECT_ROOT" && $CARGO test --workspace --features "$_e2e_features" --locked --quiet "$required" -- --ignored) >"$log" 2>&1; then
            tail -n 40 "$log"
            rm -f "$log"
            stage_fail "test-barge-in" "barge-in regression test failed: $required"
            return 1
        fi
        if ! grep -qE 'test result: ok\. [1-9][0-9]* passed' "$log"; then
            tail -n 40 "$log"
            rm -f "$log"
            stage_fail "test-barge-in" "required barge-in test did not run: $required"
            return 1
        fi
        rm -f "$log"
    done
    stage_ok "test-barge-in"
}

stage_test_stt() {
    banner "Stage: test-stt  (real Whisper model + audio fixtures)"
    if [[ ! -f "${WHISPER_MODEL:-models/ggml-large-v3-turbo.bin}" ]]; then
        stage_skip "test-stt" "WHISPER_MODEL not set and models/ggml-large-v3-turbo.bin not found"
        return 0
    fi
    # --workspace: STT tests live in crates/seneschal-core/tests/ (audit
    # harness) plus the root-package e2e STT tests; plain `cargo test` at the
    # root only tests the root package and would silently skip the crates.
    # --test-threads=1: the audits assert wall-clock RTF/commit budgets from
    # real decode work; parallel test threads oversubscribe the CPU on
    # CPU-only hosts and trip those budgets (stt_audit_latency_baseline).
    local log cargo_ok=0 matched=0
    log="$(mktemp "${TMPDIR:-/tmp}/seneschal-test-stt.XXXXXX")"
    if (cd "$PROJECT_ROOT" && $CARGO test --workspace --locked --quiet -- --ignored stt --test-threads=1) >"$log" 2>&1; then
        cargo_ok=1
        matched=$(grep -cE 'test result: ok\. [1-9][0-9]* passed' "$log")
    fi
    tail -n 80 "$log"
    rm -f "$log"
    if [[ "$cargo_ok" -eq 1 && "$matched" -gt 0 ]]; then
        stage_ok "test-stt"
    elif [[ "$cargo_ok" -eq 1 ]]; then
        stage_fail "test-stt" "cargo reported ok but zero tests matched '-- --ignored stt' (stale build fingerprints? rerun)"
        return 1
    else
        stage_fail "test-stt" "STT integration tests failed"
        return 1
    fi
}

stage_test_llm() {
    banner "Stage: test-llm  (real LLM server, e.g. mlx-lm)"
    local url="${LLM_URL:-http://127.0.0.1:8000}"
    url="${url%/}"
    if ! require_tool curl; then
        stage_fail "test-llm" "required tool 'curl' not found"
        return 1
    fi
    if ! curl -fs --max-time 2 "${url}/v1/models" >/dev/null 2>&1; then
        stage_skip "test-llm" "no LLM server reachable on $url"
        return 0
    fi
    if (cd "$PROJECT_ROOT" && $CARGO test --workspace --locked --quiet -- --ignored llm 2>&1 | tail -n 50); then
        stage_ok "test-llm"
    else
        stage_fail "test-llm" "real-LLM tests failed"
        return 1
    fi
}

stage_test_openai() {
    banner "Stage: test-openai  (real OpenAI-compatible TTS service, issue #16)"
    local url="${OPENAI_TTS_TEST_URL:-http://localhost:8025}"
    if ! require_tool curl; then
        stage_fail "test-openai" "required tool 'curl' not found"
        return 1
    fi
    if ! curl -fs --max-time 2 "$url/v1/audio/voices" >/dev/null 2>&1; then
        stage_skip "test-openai" "no OpenAI-compatible TTS service reachable on $url"
        return 0
    fi
    if (cd "$PROJECT_ROOT" && OPENAI_TTS_TEST_URL="$url" \
        OPENAI_TTS_TEST_VOICE="${OPENAI_TTS_TEST_VOICE:-jorge}" \
        $CARGO test -p seneschal-core --features openai-tts --locked --quiet -- --ignored openai_live 2>&1 | tail -n 50); then
        stage_ok "test-openai"
    else
        stage_fail "test-openai" "real OpenAI-compatible TTS tests failed"
        return 1
    fi
}

stage_test_stt_openai() {
    banner "Stage: test-stt-openai  (real OpenAI-compatible STT service, issue #17)"
    local url="${STT_TEST_URL:-http://localhost:8024}"
    if ! require_tool curl; then
        stage_fail "test-stt-openai" "required tool 'curl' not found"
        return 1
    fi
    if ! curl -fs --max-time 2 "$url/v1/models" >/dev/null 2>&1; then
        stage_skip "test-stt-openai" "no OpenAI-compatible STT service reachable on $url"
        return 0
    fi
    # Live HTTP contract tests plus the #217 code-switching audit running against
    # the remote provider. Other audits assert Whisper-specific accuracy/timing.
    if (cd "$PROJECT_ROOT" && \
        STT_TEST_URL="$url" \
        $CARGO test -p seneschal-core --features openai-stt --locked --quiet --test openai_stt -- --ignored stt_openai_live 2>&1 | tail -n 30 && \
        STT_AUDIT_PROVIDER=openai STT_URL="$url" \
        $CARGO test -p seneschal-core --features openai-stt --locked --quiet --test stt_audit_codeswitching -- --ignored 2>&1 | tail -n 30); then
        stage_ok "test-stt-openai"
    else
        stage_fail "test-stt-openai" "remote OpenAI-compatible STT tests failed"
        return 1
    fi
}

stage_build() {
    _build_features="full"
    if [ "$(uname -s)" = "Darwin" ]; then
        _build_features="$_build_features,speech,avspeech"
    fi
    banner "Stage: build  (cargo build --features $_build_features --locked)"
    if (cd "$PROJECT_ROOT" && $CARGO build --features "$_build_features" --locked --quiet 2>&1 \
            | tail -n 20); then
        stage_ok "build"
    else
        stage_fail "build" "build failed"
        return 1
    fi
}

stage_audit() {
    banner "Stage: audit  (cargo audit)"
    if ! command -v cargo-audit >/dev/null 2>&1; then
        stage_skip "audit" "cargo-audit not installed (cargo install cargo-audit)"
        return 0
    fi
    if (cd "$PROJECT_ROOT" && cargo audit 2>&1 | tail -n 30); then
        stage_ok "audit"
    else
        stage_fail "audit" "cargo audit found vulnerabilities"
        return 1
    fi
}

stage_coverage() {
    banner "Stage: coverage  (cargo llvm-cov)"
    if ! command -v cargo-llvm-cov >/dev/null 2>&1; then
        stage_skip "coverage" "cargo-llvm-cov not installed (cargo install cargo-llvm-cov)"
        return 0
    fi
    if (cd "$PROJECT_ROOT" && cargo llvm-cov --quiet --workspace --summary-only 2>&1 \
            | tail -n 20); then
        stage_ok "coverage"
    else
        stage_fail "coverage" "coverage run failed"
        return 1
    fi
}

# Run one stage, honoring QA_SKIP and QA_KEEP_GOING. Returns nonzero on failure
# unless QA_KEEP_GOING=1, in which case the failure is recorded and the caller
# keeps going to the next stage.
run_one() {
    local name="$1"
    if should_skip "$name"; then
        stage_skip "$name" "skipped via QA_SKIP"
        return 0
    fi
    # MODE names use hyphens (test-stt); stage functions use underscores.
    local fn="stage_$(printf '%s' "$name" | tr '-' '_')"
    if "$fn"; then
        return 0
    fi
    if [[ "${QA_KEEP_GOING:-}" == "1" ]]; then
        return 0
    fi
    return 1
}

run_stage() {
    run_one "$1" || true
}

run_fast() {
    run_one fmt      || return 1
    run_one lint     || return 1
    run_one test             || return 1
    run_one test-ci          || return 1
    run_one test-e2e         || return 1
    run_one test-installers  || return 1
    run_one build            || return 1
}

run_full() {
    run_fast || return 1
    local optional
    for optional in test-stt test-llm test-openai test-stt-openai audit coverage; do
        run_one "$optional" || true
    done
}

print_summary() {
    banner "Summary"
    local i
    for i in "${!STAGE_NAMES[@]}"; do
        local name="${STAGE_NAMES[$i]}"
        local res="${STAGE_RESULTS[$i]}"
        case "$res" in
            ok)   printf '  %s✓%s %s\n' "$C_GREEN"  "$C_RESET" "$name" ;;
            fail) printf '  %s✗%s %s\n' "$C_RED"    "$C_RESET" "$name" ;;
            skip) printf '  %s~%s %s\n' "$C_YELLOW" "$C_RESET" "$name" ;;
        esac
    done
    printf '\n  %s%d passed%s · %s%d failed%s · %s%d skipped%s\n' \
        "$C_GREEN"  "$pass" "$C_RESET" \
        "$C_RED"    "$fail" "$C_RESET" \
        "$C_YELLOW" "$skip" "$C_RESET"
}

main() {
    if ! require_tool "$CARGO"; then
        printf 'Install Rust (https://rustup.rs) or set CARGO to the cargo binary.\n' >&2
        exit 1
    fi
    if ! require_tool rustc; then
        printf 'Install the Rust toolchain (https://rustup.rs) before running QA.\n' >&2
        exit 1
    fi

    banner "Seneschal QA harness — mode: $MODE"
    printf '  project : %s\n' "$PROJECT_ROOT"
    printf '  cargo   : %s (%s)\n' "$CARGO" "$($CARGO --version 2>/dev/null || echo 'not found')"
    printf '  rustc   : %s\n' "$(rustc --version 2>/dev/null || echo 'not found')"

    case "$MODE" in
        fast)    run_fast    ;;
        full)    run_full    ;;
        fmt|\
        lint|\
        test|\
        test-ci|\
        test-e2e|\
        test-installers|\
        test-barge-in|\
        test-stt|\
        test-llm|\
        test-openai|\
        test-stt-openai|\
        build|\
        audit|\
        coverage) run_stage "$MODE" ;;
        all)     run_full    ;;
        *)
            printf '%sUnknown mode/stage: %s%s\n' "$C_RED" "$MODE" "$C_RESET" >&2
            printf 'Valid modes: fast, full, all\n' >&2
            printf 'Valid stages: fmt, lint, test, test-ci, test-e2e, test-installers, test-barge-in, test-stt, test-llm, test-openai, test-stt-openai, build, audit, coverage\n' >&2
            exit 2
            ;;
    esac

    print_summary

    if [[ "$fail" -gt 0 ]]; then
        printf '\n%sQA FAILED%s — %d stage(s) failed\n' "$C_RED" "$C_RESET" "$fail"
        exit 1
    fi

    printf '\n%sQA PASSED%s\n' "$C_GREEN" "$C_RESET"
    exit 0
}

main
