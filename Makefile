# Makefile — Seneschal Quality Assurance targets.
#
# Public surface (discoverable via `make help`):
#   make qa         — full fast suite (default goal)
#   make qa-fast    — alias for `qa`
#   make qa-full    — fast + audit + coverage
#   make fmt        — cargo fmt --check
#   make lint       — cargo clippy --all-targets -- -D warnings
#   make test       — cargo test --workspace (default features)
#   make test-ci    — cargo test --features full
#   make test-e2e   — cargo test e2e -- --ignored (wiremock e2e)
#   make eval       — voice-quality WER/CER/barge-in/EOT + latency budget gate
#   make test-installers — offline installer strict-fake suite
#   make test-barge-in — contractual barge-in e2e (fast feedback)
#   make test-stt   — ignored STT tests (needs WHISPER_MODEL)
#   make test-stt-nemotron — live Nemotron REST + real VAD fixtures
#   make test-llm   — ignored LLM tests (needs running LLM server)
#   make test-openai  — ignored OpenAI-compatible TTS tests (needs service on :8025)
#   make test-phonon  — ignored Phonon live tests (needs models/phonon-40m-es)
#   make test-stt-openai — ignored OpenAI-compatible STT tests + #217 audit (needs service on :8024)
#   make build      — cargo build --features full (+ speech,avspeech on macOS)
#   make brand-check — check public surfaces for residual third-party/legacy names
#   make license-check — audit third-party license compatibility
#   make audit      — cargo audit (needs cargo-audit)
#   make coverage   — cargo llvm-cov summary (needs cargo-llvm-cov)
#   make help       — print this list
#
# Everything is a thin wrapper around scripts/qa.sh so behavior stays in
# one place. Pass-through args: e.g. `make qa QA_SKIP=audit`.

SHELL := /usr/bin/env bash
QA    := bash scripts/qa.sh

.PHONY: help qa qa-fast qa-full fmt lint test test-ci test-e2e test-eval fetch-public-golden test-public-golden test-installers test-barge-in test-stt test-stt-nemotron test-llm test-openai test-phonon test-stt-openai build brand-check license-check audit coverage

help:
	@printf 'Seneschal QA targets:\n'
	@printf '  make qa         full fast suite (default goal)\n'
	@printf '  make qa-fast    alias for qa\n'
	@printf '  make qa-full    fast + audit + coverage\n'
	@printf '  make fmt        cargo fmt --check\n'
	@printf '  make lint       cargo clippy --all-targets -- -D warnings\n'
	@printf '  make test       cargo test (default features)\n'
	@printf '  make test-ci    cargo test --features full\n'
	@printf '  make test-e2e   cargo test e2e -- --ignored (wiremock e2e)\n'
	@printf '  make test-eval  voice-quality WER/CER/barge-in/EOT + latency budgets\n'
	@printf '  make fetch-public-golden  download/verify pinned FLEURS CC BY 4.0 ES/EN corpus\n'
	@printf '  make test-public-golden   fetch + validate public golden corpus/report (network)\n'
	@printf '  make test-installers  offline installer strict-fake suite\n'

	@printf '  make test-barge-in  contractual barge-in e2e (fast feedback)\n'
	@printf '  make test-stt   ignored STT tests (needs WHISPER_MODEL)\n'
	@printf '  make test-stt-nemotron  live Nemotron REST + real VAD fixtures\n'
	@printf '  make test-llm   ignored LLM tests (needs running LLM server)\n'
	@printf '  make test-openai  ignored OpenAI-compatible TTS tests (needs service on :8025)\n'
	@printf '  make test-phonon  ignored Phonon live tests (needs local Phonon checkpoints)\n'
	@printf '  make test-stt-openai  ignored OpenAI-compatible STT tests + #217 audit (needs :8024)\n'
	@printf '  make build      cargo build --features full (+ speech,avspeech on macOS)\n'
	@printf '  make brand-check  check public surfaces for residual third-party/legacy names\n'
	@printf '  make license-check  audit third-party license compatibility\n'
	@printf '  make audit      cargo audit (needs cargo-audit)\n'
	@printf '  make coverage   cargo llvm-cov summary (needs cargo-llvm-cov)\n'
	@printf '  make help       this list\n'
	@printf '\nPass-through: make qa QA_SKIP=audit,coverage\n'

qa qa-fast:
	@$(QA) fast

qa-full:
	@$(QA) full

fmt:        ; @$(QA) fmt
lint:       ; @$(QA) lint
test:       ; @$(QA) test
test-ci:    ; @$(QA) test-ci
test-e2e:   ; @$(QA) test-e2e
test-eval:
	@bash scripts/eval-voice-quality.sh
fetch-public-golden:
	@python3 scripts/fetch-public-golden.py --out target/public-golden/fleurs
test-public-golden:
	@python3 scripts/fetch-public-golden.py --out target/public-golden/fleurs
	@mkdir -p target/voice-quality
	@cargo run -p seneschal-eot --bin eot --quiet -- validate-golden \
		--golden target/public-golden/fleurs
	@cargo run -p seneschal-eot --bin eot --quiet -- golden-report \
		--golden target/public-golden/fleurs \
		--budgets scripts/voice-quality-budgets.json \
		--out target/voice-quality/voice-quality-public.md \
		--json-out target/voice-quality/voice-quality-public.json
	@cargo test -p seneschal-eot --quiet --test golden public
test-installers: ; @$(QA) test-installers
test-barge-in: ; @$(QA) test-barge-in
test-stt:   ; @$(QA) test-stt
test-stt-nemotron:
	@cargo test -p asr --test service -- --ignored --nocapture --test-threads=1
test-llm:   ; @$(QA) test-llm
test-openai:  ; @$(QA) test-openai
test-phonon:
	@cargo test -p seneschal-core --features phonon --test phonon_live -- --ignored --nocapture
test-stt-openai: ; @$(QA) test-stt-openai
build:      ; @$(QA) build
brand-check: ; @bash scripts/check-branding.sh
license-check: ; @python3 scripts/check-licenses.py
audit:      ; @$(QA) audit
coverage:   ; @$(QA) coverage
