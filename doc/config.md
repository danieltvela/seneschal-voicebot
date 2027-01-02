# Config File

Neutral default configuration values live in `seneschal.default.toml`, which is embedded into the binary. `seneschal.pro.toml` and `seneschal.dev.toml` in the repository are neutral copies used as `SENECHAL_ENV` selects pro or dev; a missing local file falls back to the compiled neutral defaults. Generated installation/onboarding configuration only selects providers compiled into the running binary.

The base LLM system prompt is different: it is loaded from `SENESCHAL.md`,
searched first in the process working directory and then in the directory that
contains the resolved config file. The first existing file wins over both
`LLM_SYSTEM_PROMPT` and the TOML `llm_system_prompt` value. The same two
locations, with the working directory taking priority, are used for
`USER_PROFILE.md`, `INMUTABLE_RULES.md` and `MEMORIES.md` (see
[context-files.md](context-files.md)). Keep the files next to the binary's
launch directory (the repository root for `cargo run`, or `$SENESCHAL_HOME` for
the generated launcher), or ship them with the config file.

Precedence (highest first):
1. `SENESCHAL.md` in the current directory, then in the directory containing the resolved config file (only for the base system prompt)
2. Environment variables (existing names unchanged)
3. Explicit config file path (`SENECHAL_CONFIG_FILE`)
4. Environment-specific config file (`seneschal.{env}.toml` in the current directory)
5. Embedded default config

Use `SENECHAL_CONFIG_FILE=/path/to/custom.toml` to load an alternate file. Partial files are merged with embedded defaults, so only changed values need to be specified.

The desktop Settings UI writes the same active file (the one selected by
`SENESCHAL_CONFIG_FILE`, or `seneschal.{env}.toml` when no explicit path is set).
Writes are atomic and preserve unrelated TOML keys and comments. Values with an
environment override remain read-only in Settings because env vars win over TOML.

Agent-assisted changes use the same `SettingsService` through
`seneschal_manage`. Pending changes, TOML backups and the audit log live under
`management/` next to the active file. A prepared change is not applied until a
trusted surface approves it with `seneschal --approve-management <id>` or
`POST /control/management/{id}/approve`. Credentials are not accepted through
this path. Restart-tier changes require the shell or supervisor to restart the
sidecar.

Desktop first-run onboarding (#36) resolves the same path before launching the
sidecar and creates a minimal runnable TOML when it is absent. In a packaged
app that path lives in the per-user app-data workdir; in development the
repository workdir is preserved. The wizard completion marker is separate and
lives in Tauri's app-config directory.

## Presentation Board (issue #47)

The Presentation Board is a dedicated read-only browser surface compiled by
the `control` feature but disabled unless `presentation_port` is set. It binds
to `presentation_host` (loopback by default) and requires
`presentation_access_token` (at least 32 characters; env or TOML, secret,
restart-only, excluded from Settings/management and capability output).

- `presentation_port` and `presentation_host` are restart-tier fields in the
  Settings allow-list: both are validated by `SettingsService`, can be prepared
  through `seneschal_manage`, require external approval and roll back with the
  active TOML.
- The board listens on its own port and never mounts the Control router.
- Successful deep-worker results publish full text automatically unless the
  task already published rich content with the concierge-only
  `present_content` tool. Content is bounded and in memory (not persisted
  across restarts).
- See [`design/47-presentation-board.md`](design/47-presentation-board.md) for
  the HTTP surface, security model and content contract.

## Durable scheduler (issue #58)

`seneschal.pro.toml` / `seneschal.dev.toml` carry four restart-tier,
non-secret scheduler fields overridden by environment variables:

- `scheduler_enabled` (`SCHEDULER_ENABLED`, default `true`)
- `scheduler_poll_ms` (`SCHEDULER_POLL_MS`, default `500`, validated 50–60000)
- `scheduler_timezone` (`SCHEDULER_TIMEZONE`, default `UTC`, validated IANA)
- `scheduler_quiet_hours` (`SCHEDULER_QUIET_HOURS`, default empty; `HH:MM-HH:MM`)

They are validated by `Config::validate_scheduler_config()` at startup and are
not part of the mutable Settings allow-list yet; change them in the active TOML
or environment and restart. See [`design/58-durable-scheduler.md`](design/58-durable-scheduler.md)
and [`user/scheduling.md`](user/scheduling.md).

## Migration from single-seneschal.toml

If you have an existing `data/seneschal.db`, manually move it to `data/pro/seneschal.db`:

```bash
mkdir -p data/pro
mv data/seneschal.db data/pro/seneschal.db
mv data/archives data/pro/archives  # if exists
mv data/speaker.emb data/pro/speaker.emb  # if exists
```

Rename your `seneschal.toml` to `seneschal.pro.toml` and update data paths to `data/pro/`.