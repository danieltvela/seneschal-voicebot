#!/usr/bin/env bash
# ready-issues.sh — implement the "Ready" issues of a GitHub project, one
# commit per issue, using OpenCode headless runs.
#
# The heavy lifting is split by model:
#   - plan/review: Kimi K3.1 Pro#max (opencode-go)
#   - implementation: DeepSeek V4.1 Flash#high (opencode-go)
#
# Safety:
#   - Refuses to run outside EXPECTED_BRANCH or with a dirty tree.
#   - Never pushes, merges, rebases or resets --hard.
#   - One issue = one commit. Multiple agent commits are squashed with a soft
#     reset to the recorded base; zero commits is a failure.
#   - Stops on the first BLOCKED/failed issue and leaves its card In progress.
#
# Usage:
#   scripts/ready-issues.sh [--dry-run] [--only N] [--resume] [--force]
#                           [--skip-review]
#
# Env overrides:
#   REPO, OWNER, PROJECT_NUMBER, EXPECTED_BRANCH, FINAL_STATUS,
#   BASE_MODEL, HEAVY_MODEL, ISSUE_ORDER, PLAN_DIR, LOG_DIR
set -euo pipefail

REPO="${REPO:-danieltvela/seneschal-voicebot}"
OWNER="${OWNER:-danieltvela}"
PROJECT_NUMBER="${PROJECT_NUMBER:-5}"
EXPECTED_BRANCH="${EXPECTED_BRANCH:-feat/prosody-conversation}"
FINAL_STATUS="${FINAL_STATUS:-In Review}"
BASE_MODEL="${BASE_MODEL:-opencode-go/deepseek-v4.1-flash#high}"
HEAVY_MODEL="${HEAVY_MODEL:-opencode-go/kimi-k3.1-pro#max}"
ISSUE_ORDER="${ISSUE_ORDER:-40 5 8 28 42 43 44 45}"
PLAN_DIR="${PLAN_DIR:-$HOME/.opencode/plan}"
LOG_DIR="${LOG_DIR:-.opencode/logs/ready-issues}"

DRY_RUN=0
ONLY=""
RESUME=0
FORCE=0
SKIP_REVIEW="${SKIP_REVIEW:-0}"

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

log() {
    printf '[ready-issues] %s\n' "$*"
}

usage() {
    sed -n '2,30p' "$0" | sed 's/^# \{0,1\}//'
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --dry-run) DRY_RUN=1; shift ;;
        --only) ONLY="${2:-}"; shift 2 ;;
        --resume) RESUME=1; shift ;;
        --force) FORCE=1; shift ;;
        --skip-review) SKIP_REVIEW=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) die "unknown argument: $1 (use --help)" ;;
    esac
done

if [[ -n "$ONLY" && ! "$ONLY" =~ ^[0-9]+$ ]]; then
    die "--only expects an issue number"
fi

command -v gh >/dev/null 2>&1 || die "gh not found"
command -v jq >/dev/null 2>&1 || die "jq not found"
command -v opencode >/dev/null 2>&1 || die "opencode not found"
git rev-parse --is-inside-work-tree >/dev/null 2>&1 || die "not inside a git repository"
gh auth status >/dev/null 2>&1 || die "gh is not authenticated"

BRANCH="$(git branch --show-current)"
[[ "$BRANCH" == "$EXPECTED_BRANCH" ]] ||
    die "expected branch '$EXPECTED_BRANCH', currently on '$BRANCH'"
if (( ! DRY_RUN )) && [[ -n "$(git status --porcelain)" ]]; then
    die "working tree is not clean; commit or stash the setup changes first"
fi

mkdir -p "$LOG_DIR" "$PLAN_DIR"

ITEMS_JSON="$(mktemp)"
trap 'rm -f "$ITEMS_JSON"' EXIT
gh project item-list "$PROJECT_NUMBER" --owner "$OWNER" --format json --limit 200 \
    >"$ITEMS_JSON"

if (( RESUME )); then
    mapfile -t AVAILABLE < <(
        jq -r '.items[]
            | select(.content.type == "Issue")
            | select(.status == "Ready" or .status == "In progress")
            | .content.number' "$ITEMS_JSON" | sort -n | uniq
    )
else
    mapfile -t AVAILABLE < <(
        jq -r '.items[]
            | select(.content.type == "Issue")
            | select(.status == "Ready")
            | .content.number' "$ITEMS_JSON" | sort -n | uniq
    )
fi

read -r -a ORDER <<<"$ISSUE_ORDER" || true
QUEUE=()
for n in "${ORDER[@]}"; do
    for available in "${AVAILABLE[@]}"; do
        if [[ "$available" == "$n" ]]; then
            QUEUE+=("$n")
            break
        fi
    done
done
for available in "${AVAILABLE[@]}"; do
    found=0
    for n in "${QUEUE[@]}"; do
        if [[ "$n" == "$available" ]]; then
            found=1
            break
        fi
    done
    if (( found == 0 )); then
        QUEUE+=("$available")
    fi
done

if [[ -n "$ONLY" ]]; then
    found=0
    for n in "${QUEUE[@]}"; do
        [[ "$n" == "$ONLY" ]] && found=1 && break
    done
    (( found == 1 )) || die "issue #$ONLY is not Ready/In progress in the project"
    QUEUE=("$ONLY")
fi

if (( ${#QUEUE[@]} == 0 )); then
    log "no Ready issues found"
    exit 0
fi

item_json() {
    jq -c --argjson n "$1" '.items[]
        | select(.content.type == "Issue" and .content.number == $n)' "$ITEMS_JSON" \
        | head -n 1
}

item_title() {
    jq -r '.content.title' <<<"$1"
}

item_status() {
    jq -r '.status' <<<"$1"
}

set_status() {
    local n="$1" value="$2"
    gh project item-edit "$PROJECT_NUMBER" --owner "$OWNER" \
        --url "https://github.com/$REPO/issues/$n" \
        --field Status --value "$value" >/dev/null
}

comment_issue() {
    local n="$1" body="$2"
    printf '%s\n' "$body" | gh issue comment "$n" --repo "$REPO" --body-file - >/dev/null
}

normalize_commit() {
    local n="$1" base="$2" title="$3"
    local count
    count="$(git rev-list --count "$base"..HEAD)"
    if (( count == 0 )); then
        [[ -n "$(git status --porcelain)" ]] || return 1
        git add -A
        git commit -m "feat(#$n): $title" -m "Implements #$n." >/dev/null
    elif (( count == 1 )); then
        git add -A
        git commit --amend -m "feat(#$n): $title" -m "Implements #$n." >/dev/null
    else
        git reset --soft "$base"
        git add -A
        git commit -m "feat(#$n): $title" -m "Implements #$n." >/dev/null
    fi
    [[ -z "$(git status --porcelain)" ]]
}

# Build the review prompt from the *current* HEAD. Rebuilding it after a fix
# pass is mandatory: a cached prompt would keep pointing at the pre-amend
# commit and the reviewer would inspect stale code.
build_review_prompt() {
    local n="$1" base="$2" title="$3"
    cat <<EOF
Review the changes for GitHub issue #$n of $REPO: "$title".
Base commit: $base. Current HEAD: $(git rev-parse HEAD).

Read the issue with:
  gh issue view $n --repo $REPO --json title,body,labels,comments
Run \`git diff $base..HEAD\`, then read the changed files and tests.
If the diff touches \`desktop/\`, verify the desktop checks
(\`cd desktop && npm run check && npm test\`) were run or flag them as missing.

Start with \`VERDICT: PASS\` or \`VERDICT: FAIL\`. If FAIL, list findings by
severity with file:line and a concrete fix for each.
EOF
}

if (( DRY_RUN )); then
    printf 'Queue (%d):\n' "${#QUEUE[@]}"
    for n in "${QUEUE[@]}"; do
        item="$(item_json "$n")"
        printf '  #%-3s [%-11s] %s\n' "$n" "$(item_status "$item")" "$(item_title "$item")"
    done
    exit 0
fi

process_issue() {
    local n="$1" item title base plan_file
    item="$(item_json "$n")"
    title="$(item_title "$item")"
    local status
    status="$(item_status "$item")"

    if (( ! FORCE )) && [[ -n "$(git log --fixed-strings --grep="Implements #$n." --format=%H HEAD -n 1)" ]]; then
        log "#$n already has a commit (use --force to redo); skipping"
        return 0
    fi

    log "==> #$n ($status): $title"
    set_status "$n" "In progress"
    base="$(git rev-parse HEAD)"
    plan_file="$PLAN_DIR/issue-$n.md"

    local plan_prompt
    plan_prompt="$(cat <<EOF
You are planning GitHub issue #$n of $REPO: "$title".

Read the issue with:
  gh issue view $n --repo $REPO --json title,body,labels,comments
Read AGENTS.md, the relevant doc/ pages and the current code.

Write a concrete implementation plan to $plan_file (overwrite it). Include:
- Goal and acceptance-criteria mapping.
- Files/modules to touch and why.
- Ordered implementation steps.
- Deterministic tests to add or adjust; make qa must not need models, external
  services, audio hardware or credentials.
- Risks, out-of-scope items, and anything that needs human input.

Do not modify repository files. Do not commit. If the issue cannot be
completed without human input, state that explicitly in the plan.
EOF
)"
    log "planning with $HEAVY_MODEL"
    opencode run --agent plan --model "$HEAVY_MODEL" --archived --auto \
        "$plan_prompt" 2>&1 | tee "$LOG_DIR/plan-$n.log"
    [[ -s "$plan_file" ]] || {
        comment_issue "$n" "## Autopilot stopped

The plan agent did not write \`$plan_file\`. See \`$LOG_DIR/plan-$n.log\`."

        die "#$n: plan file was not written"
    }

    local impl_prompt
    impl_prompt="$(cat <<EOF
Implement GitHub issue #$n of $REPO on the current branch: "$title".

The implementation plan is at $plan_file. Read the issue, AGENTS.md and the
plan, then inspect the code before editing.

Requirements:
- Smallest complete change that satisfies the issue. Keep unrelated code alone.
- Add deterministic tests for every behavior you change. make qa must not need
  models, external services, audio hardware or credentials.
- Run \`make qa\` and fix every failure. Never delete or skip a failing test.
  If you touched \`desktop/\`, also run \`cd desktop && npm run check && npm test\`.
- Make exactly ONE commit at the end: \`feat(#$n): ...\` with body
  \`Implements #$n.\` and a short verification list. No intermediate commits.
- Do not push, merge, rebase, reset --hard, or touch unrelated files/secrets.
- If a decision is truly ambiguous or two attempts fail on the same error,
  consult the oracle subagent once. Do not ask the user questions.
- If the issue cannot be completed without human input, make no commit and
  print exactly \`BLOCKED: <reason>\` as the final line.
EOF
)"
    log "implementing with $BASE_MODEL"
    set +e
    opencode run --agent autopilot --model "$BASE_MODEL" --archived --auto \
        "$impl_prompt" 2>&1 | tee "$LOG_DIR/implement-$n.log"
    local impl_rc="${PIPESTATUS[0]}"
    set -e

    if grep -q 'BLOCKED:' "$LOG_DIR/implement-$n.log"; then
        local reason
        reason="$(grep 'BLOCKED:' "$LOG_DIR/implement-$n.log" | tail -n 1)"
        comment_issue "$n" "## Autopilot blocked

$reason

The card is left In progress. Resolve the blocker and rerun:

\`\`\`sh
scripts/ready-issues.sh --only $n --resume
\`\`\`"
        die "#$n is BLOCKED: $reason"
    fi
    if (( impl_rc != 0 )); then
        comment_issue "$n" "## Autopilot failed

The implementation run exited with code $impl_rc. See
\`$LOG_DIR/implement-$n.log\`."
        die "#$n: implementation run failed"
    fi

    if ! normalize_commit "$n" "$base" "$title"; then
        comment_issue "$n" "## Autopilot failed

The implementation produced no commit (or left a dirty tree). See
\`$LOG_DIR/implement-$n.log\`."
        die "#$n: no single commit produced"
    fi
    log "#$n committed as $(git rev-parse --short HEAD)"

    if [[ "$SKIP_REVIEW" != "1" ]]; then
        local review_prompt
        review_prompt="$(build_review_prompt "$n" "$base" "$title")"
        log "reviewing with $HEAVY_MODEL"
        opencode run --agent reviewer --model "$HEAVY_MODEL" --archived --auto \
            "$review_prompt" 2>&1 | tee "$LOG_DIR/review-$n.log"

        if ! grep -qE 'VERDICT:[[:space:]]*PASS' "$LOG_DIR/review-$n.log"; then
            log "#$n review failed; one fix pass with $BASE_MODEL"
            local fix_prompt
            fix_prompt="$(cat <<EOF
The reviewer found problems in your commit for issue #$n.

Read the findings in $LOG_DIR/review-$n.log, fix them, and amend the existing
commit (\`git commit --amend --no-edit\`). Do not create a new commit. Do not
push/merge/rebase/reset --hard. Run \`make qa\` and fix every failure.
EOF
)"
            opencode run --agent autopilot --model "$BASE_MODEL" --archived --auto \
                "$fix_prompt" 2>&1 | tee "$LOG_DIR/fix-$n.log"
            if ! normalize_commit "$n" "$base" "$title"; then
                comment_issue "$n" "## Autopilot stopped

The review fix produced no single clean commit. See \`$LOG_DIR/fix-$n.log\`."
                die "#$n: could not normalize the commit after review"
            fi

            # Rebuild against the amended HEAD; reusing the pre-fix prompt was
            # the reason a second review inspected the stale commit.
            review_prompt="$(build_review_prompt "$n" "$base" "$title")"
            opencode run --agent reviewer --model "$HEAVY_MODEL" --archived --auto \
                "$review_prompt" 2>&1 | tee "$LOG_DIR/review-$n-2.log"
            if ! grep -qE 'VERDICT:[[:space:]]*PASS' "$LOG_DIR/review-$n-2.log"; then
                comment_issue "$n" "## Autopilot stopped

The second review did not pass. See \`$LOG_DIR/review-$n-2.log\`. The commit
was left in place for inspection."
                die "#$n: review did not pass after one fix round"
            fi
        fi
    fi

    log "running make qa"
    set +e
    make qa 2>&1 | tee "$LOG_DIR/qa-$n.log"
    local qa_rc="${PIPESTATUS[0]}"
    set -e
    if (( qa_rc != 0 )); then
        comment_issue "$n" "## Autopilot stopped: QA failed

Commit: \`$(git rev-parse --short HEAD)\` on \`$BRANCH\`
See \`$LOG_DIR/qa-$n.log\`.

\`\`\`
$(tail -n 20 "$LOG_DIR/qa-$n.log")
\`\`\`"
        die "#$n: make qa failed"
    fi
    [[ -z "$(git status --porcelain)" ]] || {
        comment_issue "$n" "## Autopilot stopped

The working tree is dirty after make qa."
        die "#$n: working tree dirty after QA"
    }

    local desktop_line="not applicable"
    local changed_files
    changed_files="$(git diff --name-only "$base"..HEAD)"
    if grep -q '^desktop/' <<<"$changed_files"; then
        log "running desktop checks"
        set +e
        (cd desktop && npm run check && npm test) 2>&1 | tee "$LOG_DIR/desktop-$n.log"
        local desktop_rc="${PIPESTATUS[0]}"
        set -e
        if (( desktop_rc != 0 )); then
            comment_issue "$n" "## Autopilot stopped: desktop checks failed

Commit: \`$(git rev-parse --short HEAD)\` on \`$BRANCH\`
See \`$LOG_DIR/desktop-$n.log\`."
            die "#$n: desktop checks failed"
        fi
        [[ -z "$(git status --porcelain)" ]] || {
            comment_issue "$n" "## Autopilot stopped

The working tree is dirty after the desktop checks."
            die "#$n: working tree dirty after desktop checks"
        }
        desktop_line="PASS"
    fi

    local sha
    sha="$(git rev-parse --short HEAD)"
    local review_line="PASS"
    [[ "$SKIP_REVIEW" == "1" ]] && review_line="skipped"
    comment_issue "$n" "## Autopilot result

- Issue: #$n
- Commit: \`$sha\` on \`$BRANCH\`
- Implementation model: \`$BASE_MODEL\`
- Plan/review model: \`$HEAVY_MODEL\`
- Review: $review_line
- Desktop checks: $desktop_line
- Verification: \`make qa\` green

Not pushed. Review the branch before merging."
    set_status "$n" "$FINAL_STATUS"
    log "#$n done -> $sha ($FINAL_STATUS)"
}

for n in "${QUEUE[@]}"; do
    process_issue "$n"
done

log "all queued issues processed"
