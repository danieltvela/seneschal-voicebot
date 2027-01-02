# Personal context files

Seneschal keeps the base system prompt and the personal context that feeds it
in four human-editable Markdown files:

- `SENESCHAL.md` — base LLM system prompt.
- `USER_PROFILE.md` — user facts with confidence.
- `INMUTABLE_RULES.md` — corrections the assistant must always follow.
- `MEMORIES.md` — long-lived memories extracted from conversation.

They are read from disk at startup and re-read completely every time the live
prompt is rebuilt (hot settings reload, plugin switch, consolidation and
session restore). They are rewritten atomically when consolidation or S-DREAM
extracts new data. They are **personal data** and are ignored by git.

## Prompt freshness

All four files are the only source of truth for the live system prompt. The
prompt is assembled in memory for the active `LlmSession` and sent as the
system message on each LLM request; it is never persisted in `messages` and the
legacy `system_prompts` table is not read at runtime. On every launch (or
session restore) the history is loaded from SQLite while the base prompt and
personal context are read fresh from these files. `SENESCHAL.md` is re-read on
each prompt rebuild too, so manual edits do not wait for a restart.

## Location and precedence

The four files are resolved independently, in this order:

1. The process working directory (the local override).
2. The directory containing the resolved config file — `SENECHAL_CONFIG_FILE`
   when set, otherwise the `seneschal.{env}.toml` found in the working
   directory.

The first existing file wins. When both copies exist, the local one takes
priority. Writes always go to the working directory, so bundled defaults in the
installation directory are never modified; the first mutation that changes a
file creates the local copy.

The legacy SQLite tables (`user_profile`, `profile_history`, `memories`) are
kept only as a migration source and for `db-inspect`. They are no longer
written by the runtime.

## One-time migration

If none of the three context files exists in either location, the daemon
exports the legacy SQLite rows:

- Normal `user_profile` rows go to `USER_PROFILE.md`.
- `correction:%` rows go to `INMUTABLE_RULES.md` (the prefix is removed).
- Active `memories` rows go to `MEMORIES.md`.

If at least one file exists, no migration is performed, so manual edits are
never overwritten. Files missing from both locations get an empty local header;
files present only in the installation directory are not shadowed, and a local
copy is created on the first write.

## `USER_PROFILE.md`

```markdown
# User Profile

<!-- Managed by Seneschal. Edit values; keep the "## key" heading format. -->

## name
<!-- confidence: 1.00 -->
Daniel

## city
<!-- confidence: 0.80 -->
Madrid
```

- Each entry starts with `## <key>`.
- The optional `<!-- confidence: 0.95 -->` line sets the confidence used by
  the `confidence >= 0.5` prompt filter. Missing confidence means `1.0`.
- The rest of the body is the value. Values are stored on one line; embedded
  newlines are flattened when the file is rewritten.
- Keys prefixed with `correction:` are not used here; they belong to
  `INMUTABLE_RULES.md`.

## `INMUTABLE_RULES.md`

```markdown
# Immutable Rules

<!-- Managed by Seneschal. The heading is the topic; the body is the rule. -->

## name
Llámame Daniel.

## units
Usa siempre el sistema métrico.
```

Every rule has implicit confidence `1.0` and is injected as
`[IMMUTABLE RULES]`.

## `MEMORIES.md`

```markdown
# Memories

<!-- Managed by Seneschal. Keep the "## Memory <id> — <category>" heading. -->

## Memory 1 — project
Trabajando en el asistente de voz Seneschal.

## Memory 2 — preference
Prefiere respuestas concisas.
```

- The heading format is `## Memory <id> — <category>`.
- IDs are stable and must be unique and positive. New memories use
  `max(id) + 1`.
- Archiving a memory removes its section from the file.
- Categories: `general`, `project`, `preference`, `decision`, `relationship`.
- Every active entry in the file is injected into the prompt; the L1 saturation
  check warns when `[USER PROFILE] + [MEMORIES]` exceed the configured budget.

## Provenance metadata (issue #60)

Writes record optional `<!-- origin: ... -->` and `<!-- confidence: ... -->`
comment lines per entry (the same comment syntax as confidence above). The
parser accepts older files without them (`origin = unknown`, confidence `1.0`)
and `ContextFiles` exposes detailed record APIs for the Control/desktop review
surfaces. Writes requested by `personal_context` also persist audit/undo data
in `action_audit`, so applied memory changes can be reverted.

## Failure handling

- Missing files are treated as empty and created with a header.
- Empty entries are skipped.
- Duplicate profile keys or memory IDs and invalid confidence values abort
  startup with a clear error including the file name.
