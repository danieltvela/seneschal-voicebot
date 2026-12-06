# Personal context files

Seneschal keeps the personal context that feeds the system prompt in three
human-editable Markdown files in the process working directory:

- `USER_PROFILE.md` — user facts with confidence.
- `INMUTABLE_RULES.md` — corrections the assistant must always follow.
- `MEMORIES.md` — long-lived memories extracted from conversation.

They are read at startup and rewritten atomically when consolidation or
S-DREAM extracts new data. They are **personal data** and are ignored by git.

The legacy SQLite tables (`user_profile`, `profile_history`, `memories`) are
kept only as a migration source and for `db-inspect`. They are no longer
written by the runtime.

## One-time migration

If all three files are missing, the daemon exports the legacy SQLite rows:

- Normal `user_profile` rows go to `USER_PROFILE.md`.
- `correction:%` rows go to `INMUTABLE_RULES.md` (the prefix is removed).
- Active `memories` rows go to `MEMORIES.md`.

If at least one file exists, the missing files are created empty and no
migration is performed, so manual edits are never overwritten.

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
- Only the first 50 entries are injected into the prompt.

## Failure handling

- Missing files are treated as empty and created with a header.
- Empty entries are skipped.
- Duplicate profile keys or memory IDs and invalid confidence values abort
  startup with a clear error including the file name.
