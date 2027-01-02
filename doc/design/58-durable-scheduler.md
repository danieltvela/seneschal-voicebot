# ADR — Durable scheduled jobs (issue #58)

**Status:** Implemented
**Date:** 2027-01-02
**Related:** [`doc/user/scheduling.md`](../user/scheduling.md), [`doc/env-vars.md`](../env-vars.md), [`crates/seneschal-scheduler`](../../crates/seneschal-scheduler)

## Context

Timers, reminders, alarms and quick notes were not first-class features:
reminders existed only through opt-in macOS AppleScript via `apple_events`.
Basic daily requests must work cross-platform and survive a daemon restart
without duplicating or losing deliveries.

## Decisions

1. **SQLite is the source of truth.** The shared `seneschal.db` gains
   `scheduled_jobs` (id, kind, payload JSON, due_at UTC millis, timezone,
   recurrence JSON, status, unique idempotency_key, last_fired_at,
   delivery_count, created_at, updated_at) and `quick_notes` (id, content,
   done timestamps). Timestamps are integer epoch milliseconds for exact
   ordering and timezone-independent tests.
2. **Clock and notifier are injectable.** `seneschal_scheduler::Clock` exposes
   `now()`; production uses `SystemClock`, tests use `ManualClock`. Delivery
   goes through `Notifier`; production uses `ChannelNotifier` to emit
   `ProactiveEvent::ScheduledJob` into the existing pipeline, which speaks via
   the normal TTS/SystemNotification path and publishes the existing Control
   `SystemNotification` SSE event (desktop/TUI clients already consume it).
3. **Atomic claim, retry on failure, restart recovery.** A tick reads due ids
   and transitions each with `UPDATE ... SET status='firing' WHERE
   status='pending' AND due_at <= now`. Only one consumer can claim a job. On
   success `finish_scheduled_job` increments delivery_count, records
   last_fired_at and either marks `fired` or re-arms the next recurrence. On
   failure the claim returns to `pending`. The first tick of a process (and
   `run` startup) recovers any leftover `firing` rows from a crash so a due
   reminder fires once after restart.
4. **Recurrence and DST.** Rules are `once`, `every_minutes(N)`, `hourly`,
   `daily`, `weekdays`, `weekly`, `monthly`. Calendar rules use
   `chrono-tz` and preserve the original wall-clock local time; DST gaps
   advance to the first valid minute and overlaps choose the earliest instant.
   Interval rules jump to the next future slot, skipping missed slots during
   downtime instead of bursting.
5. **Quiet hours / DND.** `scheduler_quiet_hours` (`HH:MM-HH:MM`) is evaluated
   in `scheduler_timezone`. Reminders/tasks are rescheduled to the window end;
   timers/alarms bypass DND because they are urgent; `payload.force=true`
   overrides.
6. **Natural-language parsing lives in the tool layer.** `set_timer` accepts
   durations in Spanish/English (`5 minutos`, `1h30m`, `media hora`, `half an
   hour`). `set_reminder` accepts RFC3339, ISO local datetimes, relative
   durations and common date/time phrases (`mañana a las 9`, `tomorrow at
   9:30`, weekday names) with a configured IANA timezone default.
7. **Same tools for voice and concierge.** `seneschal_scheduler::register_tools`
   registers `set_timer`, `set_reminder`, `set_alarm`,
   `list_scheduled_jobs`, `snooze_job`, `cancel_job` and `quick_notes` in both
   registries through `ToolRegistry`.

## Configuration contract (issue #58 fields)

| Field | Env | Schema / validation | Origin | Tier | Secret | Approval risk | Persistence / rollback |
|---|---|---|---|---|---|---|---|
| `scheduler_enabled` | `SCHEDULER_ENABLED` | bool | env/TOML/default | restart | no | low | TOML; rollback via config file backup |
| `scheduler_poll_ms` | `SCHEDULER_POLL_MS` | integer 50–60000 | env/TOML/default | restart | no | low | TOML; rollback via config file backup |
| `scheduler_timezone` | `SCHEDULER_TIMEZONE` | IANA timezone validated with `chrono_tz` | env/TOML/default | restart | no | low | TOML; rollback via config file backup |
| `scheduler_quiet_hours` | `SCHEDULER_QUIET_HOURS` | empty or `HH:MM-HH:MM` | env/TOML/default | restart | no | low | TOML; rollback via config file backup |

They are not in the mutable Settings allow-list in this phase; changing them
requires editing the active TOML or environment and restarting Seneschal.
`seneschal_help action=capabilities` reports the effective values.

## Verification

`crates/seneschal-scheduler/tests/scheduler_tests.rs` covers virtual-time
firing, restart recovery and in-flight crash recovery, ±2 s after restart,
timezone/DST recurrence, duplicate idempotency keys and repeated/concurrent
claims, cancellation, snooze, notifier retry, quiet hours/DND, 100 hourly
recurring jobs over 72 compressed simulated hours (7200 deliveries with no
duplicates or losses), 50 Spanish/English natural phrases (≥95%), and the
voice tools including quick notes. Unit tests in
`crates/seneschal-common/src/db/scheduled.rs` cover DST/calendar recurrence.
