---
description: Implement one Ready issue with the autopilot protocol
agent: autopilot
model: opencode-go/deepseek-v4.1-flash#high
---

Implement GitHub issue #$1 of `danieltvela/seneschal-voicebot` on the current
branch.

Read the issue with
`gh issue view $1 --repo danieltvela/seneschal-voicebot --json title,body,labels,comments`,
follow `AGENTS.md`, and inspect the relevant code first. If
`~/.opencode/plan/issue-$1.md` exists, follow it.

Add deterministic tests, run `make qa`, fix every failure, and make exactly one
commit `type(#$1): summary` with `Implements #$1.` in the body.

Never push, merge, rebase or `reset --hard`. If the issue cannot be completed
without human input, print exactly `BLOCKED: <reason>` as the final line and
make no commit.
