#!/usr/bin/env bash
# Apply/verify GitHub branch protection for main.
#
# Branch-protection settings cannot be stored in repository files. This script
# is the checked-in source of truth for the required CI checks and uses the
# GitHub REST API through `gh` so the repository owner can reproduce or audit
# the setting:
#
#   bash scripts/protect-main.sh           # apply the protection
#   bash scripts/protect-main.sh --check   # verify configured checks match
#
# Requirements: gh authenticated with admin rights on the repository.
# Env overrides: REPO (owner/name), BRANCH (default main).
set -euo pipefail

REPO="${REPO:-danieltvela/seneschal-voicebot}"
BRANCH="${BRANCH:-main}"
MODE="${1:---apply}"

# Keep in sync with the job `name:` values in .github/workflows/ci.yml.
REQUIRED_CHECKS=(
    "Format"
    "Clippy"
    "Tests · workspace"
    "Tests · feature-gated"
    "Tests · E2E"
    "QA harness self-checks"
    "Desktop · Check + Bundle"
    "Release build · CLI macOS"
    "Release build · CLI Linux"
    "Release build · Sidecar macOS (aarch64-apple-darwin)"
    "Release build · Sidecar macOS (x86_64-apple-darwin)"
    "Release build · Sidecar Linux"
)

if ! command -v gh >/dev/null 2>&1; then
    echo "gh CLI not found; install it from https://cli.github.com/" >&2
    exit 1
fi
if ! command -v python3 >/dev/null 2>&1; then
    echo "python3 is required to build the protection payload" >&2
    exit 1
fi

check_protection() {
    local current
    if ! current="$(gh api "repos/${REPO}/branches/${BRANCH}/protection" \
        --jq '.required_status_checks.contexts[]?' 2>/dev/null)"; then
        echo "Main branch ${BRANCH} in ${REPO} is not protected." >&2
        return 1
    fi

    local missing=()
    local check
    for check in "${REQUIRED_CHECKS[@]}"; do
        if ! grep -Fxq -- "$check" <<<"$current"; then
            missing+=("$check")
        fi
    done
    if [[ ${#missing[@]} -gt 0 ]]; then
        echo "Missing required status checks:" >&2
        printf '  - %s\n' "${missing[@]}" >&2
        return 1
    fi
    echo "Branch protection on ${REPO}:${BRANCH} requires all ${#REQUIRED_CHECKS[@]} QA checks."
}

apply_protection() {
    python3 - "${REQUIRED_CHECKS[@]}" <<'PY' |
import json
import sys

print(json.dumps({
    "required_status_checks": {
        "strict": True,
        "contexts": sys.argv[1:],
    },
    "enforce_admins": False,
    "required_pull_request_reviews": None,
    "restrictions": None,
    "required_linear_history": False,
    "allow_force_pushes": False,
    "allow_deletions": False,
    "required_conversation_resolution": True,
}))
PY
    gh api --method PUT "repos/${REPO}/branches/${BRANCH}/protection" \
        --input - >/dev/null
    echo "Applied branch protection to ${REPO}:${BRANCH}."
    check_protection
}

case "$MODE" in
    --apply|apply)
        apply_protection
        ;;
    --check|check)
        check_protection
        ;;
    -h|--help|help)
        sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'
        ;;
    *)
        echo "Usage: bash scripts/protect-main.sh [--apply|--check]" >&2
        exit 2
        ;;
esac
