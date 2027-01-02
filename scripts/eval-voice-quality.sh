#!/usr/bin/env bash
# scripts/eval-voice-quality.sh — deterministic quality/latency budget gate.
#
# Fast synthetic stage (always runs; no models, microphones or network):
#   - seneschal-eot tests and golden manifest validation
#   - WER/CER + barge-in + EOT golden report against scripts/voice-quality-budgets.json
#   - barrier-based voice latency p50/p95 e2e regression test
#
# Optional public open corpus stage (runs when PUBLIC_GOLDEN_DIR is set; no
# network access, no fabricated hypotheses):
#   - validates a materialized FLEURS CC BY 4.0 golden corpus and writes an
#     honest coverage/report with any missing hypotheses/coverage called out
#
# Real/pinned-corpus stage (runs when GOLDEN_CORPUS_DIR or EOT_CORPUS_DIR points
# at a consented private corpus; no private audio is ever committed):
#   - validates the real golden/EOT corpus with --require-complete
#   - writes per-model/release reports under target/voice-quality/
#   - applies the same versioned regression budgets and requires real evidence
#
# Exit codes: 0 pass (or real stage skipped), 1 failure.

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
OUT_DIR="${VOICE_QUALITY_OUT_DIR:-$PROJECT_ROOT/target/voice-quality}"
BUDGETS="${VOICE_QUALITY_BUDGETS:-$PROJECT_ROOT/scripts/voice-quality-budgets.json}"
GOLDEN_FIXTURE="$PROJECT_ROOT/crates/seneschal-eot/fixtures/golden"
CARGO="${CARGO:-cargo}"

mkdir -p "$OUT_DIR"
cd "$PROJECT_ROOT" || exit 1

fail() {
    echo "[FAIL] $1" >&2
    exit 1
}

echo "=== Voice quality: deterministic synthetic budgets ==="
"$CARGO" test -p seneschal-eot --quiet || fail "seneschal-eot tests failed"
"$CARGO" run -p seneschal-eot --bin eot --quiet -- validate-golden \
    --golden "$GOLDEN_FIXTURE" --require-complete || fail "synthetic golden fixture validation failed"
"$CARGO" run -p seneschal-eot --bin eot --quiet -- golden-report \
    --golden "$GOLDEN_FIXTURE" \
    --budgets "$BUDGETS" \
    --out "$OUT_DIR/voice-quality-synthetic.md" \
    --json-out "$OUT_DIR/voice-quality-synthetic.json" \
    || fail "synthetic golden report/budget gate failed"

if [[ -n "${PUBLIC_GOLDEN_DIR:-}" ]]; then
    echo "=== Voice quality: public open ES/EN golden corpus ==="
    [[ -f "$PUBLIC_GOLDEN_DIR/golden.json" ]] || fail "PUBLIC_GOLDEN_DIR has no golden.json"
    "$CARGO" run -p seneschal-eot --bin eot --quiet -- validate-golden \
        --golden "$PUBLIC_GOLDEN_DIR" \
        || fail "public golden corpus validation failed"
    "$CARGO" run -p seneschal-eot --bin eot --quiet -- golden-report \
        --golden "$PUBLIC_GOLDEN_DIR" \
        --budgets "$BUDGETS" \
        --out "$OUT_DIR/voice-quality-public.md" \
        --json-out "$OUT_DIR/voice-quality-public.json" \
        || fail "public golden report/budget gate failed"
fi

echo "=== Voice quality: barrier latency budgets (p50/p95) ==="
"$CARGO" test --features full --quiet latency_voice_turn_p50_p95_budgets -- --ignored --nocapture \
    || fail "barrier latency budget test failed"

real_stage=0
for var in GOLDEN_CORPUS_DIR EOT_CORPUS_DIR; do
    if [[ -n "${!var:-}" ]]; then
        real_stage=1
    fi
done

if [[ "$real_stage" -eq 0 ]]; then
    echo "[SKIP] Real consented ES/EN corpus not supplied."
    echo "       Set GOLDEN_CORPUS_DIR (and/or EOT_CORPUS_DIR) to a private immutable store;"
    echo "       never commit real recordings. Set REQUIRE_REAL_EVAL=1 to make this a hard failure."
    if [[ "${REQUIRE_REAL_EVAL:-0}" == "1" ]]; then
        fail "REQUIRE_REAL_EVAL=1 but no real golden/EOT corpus was supplied"
    fi
    exit 0
fi

echo "=== Voice quality: real/private corpus budget gate ==="
if [[ -n "${GOLDEN_CORPUS_DIR:-}" ]]; then
    [[ -f "$GOLDEN_CORPUS_DIR/golden.json" ]] || fail "GOLDEN_CORPUS_DIR has no golden.json"
    # Real corpus directory may reference private audio paths outside git. Validate
    # the manifest inside its store, then publish only the report under target/.
    "$CARGO" run -p seneschal-eot --bin eot --quiet -- validate-golden \
        --golden "$GOLDEN_CORPUS_DIR" --require-complete \
        || fail "real golden corpus validation/coverage failed"
    "$CARGO" run -p seneschal-eot --bin eot --quiet -- golden-report \
        --golden "$GOLDEN_CORPUS_DIR" \
        --budgets "$BUDGETS" \
        --require-real \
        --out "$OUT_DIR/voice-quality-real.md" \
        --json-out "$OUT_DIR/voice-quality-real.json" \
        || fail "real golden report/budget gate failed"
fi
if [[ -n "${EOT_CORPUS_DIR:-}" ]]; then
    "$CARGO" run -p seneschal-eot --bin eot --quiet -- validate-corpus \
        --corpus "$EOT_CORPUS_DIR" --require-complete \
        || fail "real EOT corpus validation/coverage failed"
    "$CARGO" run -p seneschal-eot --bin eot --quiet -- report \
        --corpus "$EOT_CORPUS_DIR" --out "$OUT_DIR/eot-real.md" \
        || fail "real EOT report failed"
fi
if [[ -n "${EOT_MODEL_PATH:-}" && -n "${EOT_MODEL_SHA256:-}" ]]; then
    echo "=== Voice quality: pinned Smart Turn model parity ==="
    "$CARGO" test -p seneschal-eot --features smart-turn --quiet -- \
        --ignored eot_smart_turn --test-threads=1 \
        || fail "pinned Smart Turn model parity test failed"
else
    echo "[SKIP] Pinned Smart Turn model not supplied (EOT_MODEL_PATH/EOT_MODEL_SHA256)."
fi
echo "[PASS] Voice quality evaluation completed; reports in $OUT_DIR"
