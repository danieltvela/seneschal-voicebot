# ADR — Unified external-action permissions and review surfaces (issue #60)

**Status:** implemented
**Date:** 2027-01-02
**Related:** [`41-self-knowledge-and-management.md`](41-self-knowledge-and-management.md),
[`52-secure-control-and-remote.md`](52-secure-control-and-remote.md),
[`doc/user/memory-and-personalization.md`](../user/memory-and-personalization.md),
[`doc/user/control-and-desktop.md`](../user/control-and-desktop.md),
[`crates/seneschal-common/src/action_policy.rs`](../../crates/seneschal-common/src/action_policy.rs)

## Context

ACP and management workflows already had permission gates, but
`personal_context` and Apple Calendar/Reminders writes could execute directly
from the concierge. Memory was only editable as Markdown files with no
provenance, audit or undo, and delegated-task state lived only in the durable
delegation ledger (#8) with no review surface for pending approvals.

## Decisions

1. **One shared policy for every external action.**
   `seneschal_common::action_policy::PermissionPolicy` classifies an action as
   `read`, `reversible_write`, `external_communication` or `destructive`.
   Reads are allowed. Every other class requires explicit human confirmation.
   The same evaluator is used by `personal_context`, `apple_events` writes and
   `buzz_send_message`; unknown tools fail closed when they use the service.

2. **Reuse the existing PermissionGate, no second approval tracker.**
   `ActionPolicyService::authorize` enqueues a `PermissionGate` slot whose
   `task_id` is the action audit id (`act_<uuid>`), so it appears in
   `GET /control/permissions`, `GET /control/approvals`, desktop/iOS approval
   UI and the voice `respond_agent_permission` tool. The approval challenge is
   also broadcast as `AgentPermissionRequested`/`AgentPermissionResolved`.
   Pending gate entries cannot survive a process restart, so startup
   reconciliation (`recover_after_restart`) denies every row still
   `pending`/`approved` and cancels its slot (fail-closed).

3. **Timeouts deny by default.**
   Confirmation waits for `SENESCHAL_ACTION_APPROVAL_TIMEOUT_SECS` (default
   120 s, clamped 5–600). On timeout the slot is cancelled, the audit row is
   marked `denied` with `denial_reason = approval_timeout`, and the tool
   returns a permission error without mutating state.

4. **Untrusted provenance.**
   Web (`quick_search`, `web_search`), file (`read_file`, `list_dir`) and Buzz
   inbound tasks are tracked as untrusted in a task-local provenance scope
   shared with the deep-worker task id. Any write derived from them is stored
   with `origin` and `untrusted = true`; the approval description includes
   `[untrusted content: <origin>]`. Reads remain allowed but are flagged.

5. **Durable audit and undo.**
   SQLite `action_audit` records tool, action, class, summary, origin,
   untrusted flag, task/delegation id, status, decision, authorization ids,
   denial reason, result summary and optional undo JSON. Reversible
   `personal_context` mutations store `ContextUndo` data (previous profile/rule
   value or the full removed memory); `POST /control/actions/{id}/revert`
   restores the prior state and marks the row `reverted`. Calendar/reminders
   writes store undo metadata for inspection; memory changes are revertible.

6. **Memory provenance in Markdown.**
   `USER_PROFILE.md`, `IMMUTABLE_RULES.md` and `MEMORIES.md` gain optional
   `<!-- origin: ... -->` and `<!-- confidence: ... -->` comment lines parsed
   and rendered by `ContextFiles`. Files without them default to
   `origin = unknown` and `confidence = 1.0`, so existing files keep working.
   Existing tuple APIs remain unchanged; detailed record APIs expose origin
   and confidence to review surfaces.

7. **Delegation ledger integration (#8), no second task tracker.**
   `GET /control/tasks` reads `Database::list_delegations` and joins pending
   `action_audit` rows by `delegation_id`/`task_id`. The deep-worker task scope
   propagates its durable delegation id into the action policy, so approvals
   raised inside a delegated task are attached to the real ledger row.

8. **Authenticated Control review routes.**
   `GET /control/memory`, `GET /control/actions`,
   `POST /control/actions/{id}/revert`, `GET /control/approvals`,
   `POST /control/approvals/{id}/approve|deny` and `GET /control/tasks` use the
   same token/auth middleware as every other Control route. Desktop adds a
   Review view; the iOS companion gains matching models/client helpers.

## Configuration contract

| Setting / env | Schema and validation | Origin and tier | Secret / approval / rollback |
|---|---|---|---|
| `SENESCHAL_ACTION_APPROVAL_TIMEOUT_SECS` | Optional integer seconds; default 120; clamped 5–600; non-numeric falls back to 120. | Environment only; `restart`. Not in `SETTING_SPECS`/Settings patch. | Not secret. No mutation; change requires restart. Reported by `seneschal_help action=capabilities`. |

Policy classes and untrusted origins are fixed code constants, not editable
settings.

## Tests

- `seneschal-common`: policy matrix for all classes/origins, untrusted
  web/file/Buzz provenance, timeout denial, explicit approval, restart
  recovery; context-file metadata round-trip, undo and existing persistence.
- `seneschal-tools-core`: `apple_events` classification, timeout denial without
  running osascript, explicit approval + audit, untrusted origin prompt, reads
  ungated.
- `seneschal-extras`: `personal_context` waits for approval, denies on timeout
  and explicit deny, records origin/confidence, marks web-derived writes
  untrusted, reverts after restart and denies pending approvals on restart;
  capability snapshot renders the policy; personal context tests still pass.
- `seneschal-buzz`: existing send-tool tests still pass with the gated main
  wiring.
- `seneschal-control`: authenticated routes for memory review, approvals,
  durable task ledger join, revert and 401 protection.
- Desktop: review helpers and `npm run check && npm test`.
- `make qa` covers formatting, clippy, workspace/feature tests, e2e and build.
