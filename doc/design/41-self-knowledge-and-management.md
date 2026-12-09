# ADR — Self-knowledge and self-management

**Status:** Phases 1–6 implemented
**Date:** 2026-12-09
**Related:** [`doc/user/`](../user/index.md), [`doc/deep-worker.md`](../deep-worker.md), [`doc/context-files.md`](../context-files.md)

## Context

Seneschal has accumulated many user-facing capabilities — STT/TTS providers,
LLM endpoints, listening modes, personal context files, the concierge, external
specialists, MCP servers, plugins, Control API and desktop workflows. The
documentation is written for developers and sometimes describes planned or
disabled features as available. Neither the voice model nor the concierge can
answer questions about the running installation, and there is no safe path for
the assistant to modify its own configuration.

Pi and Hermes solve a related problem with progressive disclosure: a small
index is always available, full instructions are loaded only when relevant.
Seneschal needs the same property, plus an effective runtime snapshot, because
a documented feature may not be compiled, configured or operational.

## Decisions

1. **Separate self-knowledge from self-management.**
   Phase 1 is read-only. The assistant can explain, inspect and diagnose.
   Mutations arrive later behind a transactional service, explicit approval and
   rollback. The self-help surface must never imply a write capability that is
   not implemented.

2. **Curate a user guide, do not index all developer docs.**
   `doc/user/` contains user-facing pages with a stable identifier, title,
   summary, keywords and Markdown body. The pages are embedded into the binary
   at compile time, so the runtime does not depend on the repository layout.
   ADRs, module maps and internal references stay outside the model-facing
   index.

3. **Use progressive disclosure.**
   `seneschal_help` exposes three actions: `search`, `read` and `capabilities`.
   The system prompt carries only a short rule. The full guide is loaded on
   demand and each read is bounded.

4. **Report effective availability, not intentions.**
   The runtime snapshot is built from initialized registries: effective
   providers, registered tools, specialists, plugins, MCP servers, Control and
   remote feature state. It never reads MCP commands, prompt text or
   credentials. Endpoints are reduced to scheme and authority.

5. **One snapshot shared by voice and concierge.**
   The binary registers the same tool implementation in both pools. Plugin
   activation/deactivation and hot language/wake-word changes refresh the
   snapshot, so both models answer from the same state.

6. **Guide updates are part of the definition of done.**
   `AGENTS.md` makes the user guide, help index and capability snapshot
   mandatory for every future user-facing change. New configurable fields must
   declare validation, origin, hot/restart tier, secret handling, approval risk
   and rollback behaviour.

## Phase 1 implementation

- `crates/seneschal-extras/src/self_help.rs`:
  - `HELP_TOPICS` with embedded `doc/user/*.md` pages.
  - Deterministic search by identifier, keywords, title, summary and content.
  - `RuntimeCapabilities` projection and Spanish renderer.
  - `SelfHelpTool` (`search`, `read`, `capabilities`).
- `src/main.rs`:
  - Builds the snapshot after MCP/plugin startup and registers the tool in the
    voice and concierge registries.
  - Refreshes it after plugin switches, hot settings and archive-tool wiring.
- `crates/seneschal-common/src/tools/mod.rs`:
  - Adds the voice prompt rule when `seneschal_help` is registered.
- `crates/seneschal-worker/src/engine.rs` callers:
  - The binary appends `SELF_HELP_WORKER_GUIDANCE` to the concierge prompt.

## Security and privacy

- No filesystem path is accepted by the tool; topics are fixed identifiers.
- Reads are capped at 12,000 characters.
- Credentials appear only as `configurada`/`no configurada`.
- URLs are reduced to scheme + authority, dropping userinfo, paths and query
  strings.
- MCP commands and plugin manifests are not rendered.
- Personal context files are not copied into the help snapshot.

## Phase 2 implementation

- `inspect_settings` and `config_value` moved to `seneschal-common` so Control
  and the agent read the same allow-list and effective values.
- `RuntimeCapabilities` carries `config_file` and the redacted settings view.
- `seneschal_help` gains `action=config`: origin (`default`/`file`/`environment`),
  tier (`hot`/`restart`) and editability per field.
- `seneschal_doctor` (`crates/seneschal-extras/src/doctor.rs`) performs
  read-only checks:
  - active config file and environment overrides;
  - LLM/STT/TTS/concierge required fields and optional `/v1/models` probes;
  - VAD, Whisper, Parakeet, Kokoro and OpenAI TTS paths;
  - `SENESCHAL.md` presence;
  - audio input/output selectors against the live CPAL inventory;
  - specialist availability (for example Herdr) and MCP tool registration.
- Probes run in parallel with a 1.5 s timeout each and can be disabled with
  `probe_endpoints=false`.
- Diagnostics are `ok`, `warning`, `error` or `skipped`; hints never contain
  credentials.

## Phase 3 implementation

- `SettingsService` moved to `crates/seneschal-settings` and is now created once
  by the daemon; Control, desktop (through Control) and the agent use the same
  validator/writer/hot-apply path.
- `ManagementService`:
  - `prepare` rejects credentials, validates, computes a per-field diff and
    stores a pending record with a 15-minute TTL and the current revision.
  - `apply` requires an external approval, re-checks the revision, backs up the
    active TOML, applies through `SettingsService` and records the result.
  - `rollback` restores the backup, reloads the active config and re-applies
    hot values (`SettingsService::reload_from_config`).
  - Audit entries and pending/backup files live under `management/` next to the
    active TOML and never contain credentials.
- Approval surfaces:
  - `seneschal --approve-management <id>`;
  - `GET /control/management`, `POST /control/management/{id}/approve`,
    `POST /control/management/{id}/apply`,
    `POST /control/management/{id}/rollback`.
- The model tool `seneschal_manage` deliberately has no `approve` action.
- Restart-tier changes write the TOML and report `restart_required`; the shell
  or supervisor owns the restart.

## Phase 4 implementation

- Native skills under `SENESCHAL_SKILLS_DIR` or the app data directory.
- Agent Skills `SKILL.md` frontmatter (`name`, `description`) with bounded
  content, description and file sizes.
- Progressive disclosure: `skill_list` returns only the index; `skill_view`
  loads `SKILL.md` or a referenced file under `references/`, `templates/`,
  `scripts/`, `assets/` or `examples/`.
- `skill_manage` stages `create`, `update`, `delete` and `write_file`; approval
  is external (`seneschal --approve-skill <id>`), then `apply` or `rollback`.
- Staged records, audit and backups live under `.management/` inside the skills
  root; path traversal and absolute paths are rejected.
- Skills are concierge-only tools. The voice model delegates through
  `run_deep_task`, keeping the speech registry lean.
- `personal_context` provides bounded `profile`, `remember`, `rule`, `forget`
  and `list` operations through `ContextFiles`; successful writes request a
  prompt rebuild for the next turn.
- `RuntimeCapabilities.skills` is refreshed after skill changes.

## Phase 5 implementation

- `seneschal_mcp` (`crates/seneschal-extras/src/mcp_manage.rs`) provides
  inventory and staged `upsert`/`remove` changes for `[[mcp_servers]]`.
- `list` reports configured servers, transport, timeout, effective scope
  (`voice` or `workshop`), registered tools and environment override state.
- `prepare_*` validates exactly one transport and blocks changes when `MCPS` or
  `MCP_COMMAND` would keep winning.
- `apply` requires external approval (`seneschal --approve-mcp <id>`), performs
  a real MCP handshake and tool discovery, then persists the TOML. The process
  still loads MCP at startup, so the result reports `restart_required`.
- Backups, pending records and audit live under `management/mcp/`.
- Arbitrary plugin MCP servers remain outside the native concierge pool; this
  tool manages only the base `[[mcp_servers]]` table.

## Phase 6 implementation

- Plugin stabilization:
  - `requires_permissions` is enforced against
    `SENECHAL_PLUGIN_PERMISSIONS`;
  - `prompt.mode = "replace"` requires `SENECHAL_ALLOW_PROMPT_REPLACE=1`;
  - `PluginManager::reload` discovers new paths without disturbing loaded ones;
  - config overrides are applied at startup and on activation, and the previous
    plugin's overrides are reverted on switch/deactivate;
  - `active_plugin` is persisted in the active TOML;
  - `switch_plugin` is enabled in voice and concierge; `off`/`none`/`deactivate`
    requests deactivation.
- `plugin_manage` stages local feature-pack creation (`plugin.toml` plus
  optional sibling `config.toml`), requires `seneschal --approve-plugin <id>`,
  writes the directory, appends it to the `plugins` array and reloads the
  catalogue. Activation is a separate `switch_plugin`.
- Examples and docs now use `plugin.toml` and sibling `config.toml`.
- Specialists continue to be registered from TOML/allowed config; this phase
  does not add remote plugin/specialist installation or binary self-update.

Every future phase must extend `doc/user/`, the help index and the snapshot in
the same change.

## Tests

- Topic metadata, unique identifiers and embedded Markdown.
- Search routing for voice, settings and specialist questions.
- Unknown topic and path-traversal rejection.
- Credential redaction in the capability renderer.
- MCP/agent/plugin rendering.
- Read truncation and tool actions (`search`, `read`, `capabilities`, `config`,
  plain text fallback).
- Config inspection origin/tier/editability and credential redaction.
- Doctor static checks, endpoint URL construction, unavailable specialists and
  MCP without tools.
- Management prepare diff, credential rejection, approval gate, revision
  check, TOML backup, apply, hot reload and rollback.
- Path traversal rejection for change ids.
- Skill frontmatter validation, staged approval/apply/rollback, reference files,
  absolute/parent path rejection and capability refresh.
- Personal context profile/memory/rule persistence, deletion by id and invalid
  category rejection.
- MCP draft validation, TOML upsert/remove preserving comments, pending/approval
  behavior and change-id path rejection.
- Plugin permission/prompt-replace gates, active-plugin persistence, config
  override apply/revert, reload and staged creation/apply/rollback.
- `make qa` covers formatting, clippy, workspace tests, feature tests, e2e and
  build.
