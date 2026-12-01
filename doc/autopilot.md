# Autopilot: Ready issues → one commit each

This project uses OpenCode headless runs to implement the GitHub project
[`danieltvela/projects/5`](https://github.com/users/danieltvela/projects/5)
**Ready** column. The workflow is project-local: it lives in
`.opencode/` and `scripts/ready-issues.sh`; it does not modify the global
OpenCode configuration.

## Model routing

| Role | Agent | Model | Why |
|---|---|---|---|
| Implementation | `autopilot` / `build` | `opencode-go/deepseek-v4.1-flash#high` | Fast and cheap for code edits and QA loops |
| Planning | `plan` | `opencode-go/kimi-k3.1-pro#max` | Deep analysis, acceptance mapping, risks |
| Review | `reviewer` | `opencode-go/kimi-k3.1-pro#max` | Read-only correctness/regression review |
| Escalation | `oracle` | `opencode-go/kimi-k3.1-pro#max` | One focused consultation when the build is stuck |
| Exploration | `explore` | `opencode-go/deepseek-v4.1-flash#low` | Cheap code search |
| Vision | `vision` | `litellm-tesla/tesla-model` | Image-capable; unchanged |

The `.opencode/opencode.json` file sets `model`, `default_agent: build`, and the
agent models. The agents themselves are Markdown files under
`.opencode/agents/`:

- `autopilot.md` — primary, edit/shell allowed, push/merge/rebase/reset denied,
  cannot ask questions, may call only `oracle` and `reviewer`.
- `reviewer.md` — mode `all`, read-only (`edit` denied), only `git diff/show/log/status`
  shell commands allowed.

Verify the effective configuration after editing it:

```sh
opencode debug agents | jq -r '.[] | [.id, .mode, .model.providerID, .model.id, .model.variant] | @tsv'
```

## Usage

```sh
# List the queue without invoking any model
scripts/ready-issues.sh --dry-run

# Implement one issue (pilot recommended)
scripts/ready-issues.sh --only 40

# Resume an In progress card after a BLOCKED/failure
scripts/ready-issues.sh --only 40 --resume

# Redo an issue that already has a commit
scripts/ready-issues.sh --only 40 --force

# Skip the review phase (cheaper, not recommended for research issues)
scripts/ready-issues.sh --only 40 --skip-review
```

The script requires:

- the current branch to be `EXPECTED_BRANCH` (default
  `feat/prosody-conversation`; override with the env var);
- a clean working tree for real runs (the setup must be committed first);
- `gh` authenticated with the `project` scope (`gh auth status`);
- `jq`, `opencode` and `make` on `PATH`.

## Per-issue flow

1. Read the project item and skip it when a commit with `Implements #N.` already
   exists on the branch (unless `--force`).
2. Move the card to **In progress** with `gh project item-edit`.
3. **Plan** with Kimi: the `plan` agent writes
   `~/.opencode/plan/issue-N.md` with steps, tests, risks and human blockers.
4. **Implement** with Flash: the `autopilot` agent reads the plan, edits code,
   adds deterministic tests, runs `make qa`, and makes one commit.
5. **One-commit enforcement:** the script records the base SHA. Zero commits is
   a failure; multiple commits are squashed with `git reset --soft <base>`; the
   final message is always `type(#N): summary` with `Implements #N.` in the
   body. The tree must be clean afterwards.
6. **Review** with Kimi: the `reviewer` agent inspects
   `git diff <base>..HEAD` and answers `VERDICT: PASS` or `VERDICT: FAIL`.
   On FAIL, one fix pass runs with Flash and amends the existing commit; a
   second FAIL stops the loop.
7. **Authoritative QA:** the script runs `make qa` again. If the diff touches
   `desktop/`, it also runs `cd desktop && npm run check && npm test`. A
   failure stops the loop and leaves the card In progress with a comment.
8. **Report:** comment on the issue with the commit SHA, models, review verdict
   and QA result; move the card to `FINAL_STATUS` (default **In Review**, not
   Done, because the branch is local and not merged).

The script never pushes, merges, rebases or runs `git reset --hard`. The branch
stays local for human review.

## Issue order and blockers

`ISSUE_ORDER` defaults to:

```text
40 5 8 28 42 43 44 45
```

- `#40` → `#5`: the modes explanation depends on the first-run overlay.
- `#42` → `#43` → `#44`: the EOT chain; `#43` and `#44` depend on the detector
  evidence and logical-turn assembly.
- `#45`: independent research, but needs real microphone/echo corpora.

When an agent cannot finish without human input it must print
`BLOCKED: <reason>` and make no commit. The script comments the reason, leaves
the card **In progress**, and stops. Resolve the blocker (recordings, hardware,
credentials, product decision) and rerun with `--resume`.

Expected human blockers:

- `#42` needs consented ES/EN conversation recordings and microphone/echo
  conditions; the harness and shadow detector can be built without them, but
  the acceptance evidence cannot be invented.
- `#45` needs real loudspeaker echo and microphone conditions for the classifier
  validation.

## Logs and plans

- Plans: `~/.opencode/plan/issue-N.md` (outside the repo, not committed).
- Logs: `.opencode/logs/ready-issues/` (git-ignored):
  `plan-N.log`, `implement-N.log`, `review-N.log`, `fix-N.log`, `qa-N.log`.

## Cost and latency

Flash is cheap; the plan and review phases with Kimi dominate the cost. Start
with `--only 40` to validate the loop, then run the full queue in `tmux` or
another persistent terminal. Each issue can take tens of minutes because
`make qa` runs the full workspace suite and the e2e suite.

## Troubleshooting

- **Agent model is wrong:** run `opencode debug agents`; the project config
  must be `.opencode/opencode.json` and the agent files under
  `.opencode/agents/`.
- **Plan file missing:** check that `~/.opencode/plan` is writable and that the
  plan agent's edit rule allows it (`opencode debug agents` → `plan`).
- **No commit / multiple commits:** the script normalizes this; inspect the logs
  if it reports "no single commit produced".
- **QA fails:** the commit is left in place; fix and rerun with `--force`, or
  amend manually before rerunning.
- **Card stuck In progress:** use `--resume` after fixing the cause.
