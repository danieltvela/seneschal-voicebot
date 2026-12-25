# ADR — Presentation Board for deep-worker results (issue #47)

**Status:** implemented
**Date:** 2026-12-25
**Related:** [`deep-worker.md`](../deep-worker.md),
[`control-and-desktop.md`](../user/control-and-desktop.md)

## Context

Voice is excellent for a short answer, but deep-worker deliverables often need
to be read, scanned or downloaded: lists, reports, tables, Markdown, static
HTML, screenshots, audio or a link. The desktop shell is Tauri-only and the
Control API is a privileged, unauthenticated control plane, so neither is a
safe general browser surface for a phone or iPad on the LAN.

The board is intentionally narrower than the administrative web dashboard in
`ROADMAP.md`: it is a read-only presentation surface for one local user.

## Decisions

1. **Shared core crate, thin HTTP adapter.**
   - `crates/seneschal-presentation` owns the typed document envelope,
     validation, bounded in-memory store, ownership checks, revisions and event
     broadcast. It has no Axum dependency so the worker can use it without
     linking the HTTP server.
   - `seneschal-control/src/control/presentation.rs` is the read-only Axum
     adapter. It is compiled by the existing `control` feature and runs only
     when `presentation_port` is set.
   - `seneschal-worker` publishes at the typed task outcome. The automatic
     fallback therefore sees the full result before `main.rs` truncates
     `AgentTaskCompleted` to 32 KiB for Control.

2. **Dedicated listener, never the Control router.**
   The board has its own port and exposes `/presentation/*` only. Exposing the
   board on a LAN or private tunnel never exposes `/control/config`,
   permissions, model management, input injection or other mutating routes.

3. **SSE with snapshot recovery, no WebSocket.**
   All live data is server-to-client. `GET /presentation/api/events` emits
   revisioned `document_published`, `document_evicted` and `resync` events;
   `GET /presentation/api/snapshot` returns metadata only. Events never carry
   full bodies. Clients subscribe first, fetch a snapshot, ignore revisions
   already included and resync after a gap, reconnect or eviction. A browser
   opening later receives the current snapshot without needing past events.

4. **Typed publication and secure ownership.**
   Content variants are plain text, Markdown, static HTML, an HTTP(S) URL and a
   managed binary blob with declared MIME type. Exactly one content source is
   accepted. The concierge-only `present_content` tool publishes through a
   Tokio task-local `TaskScope` installed by the worker; an LLM-supplied
   `task_id` is ignored. Automatic result fallbacks stay owned by the task that
   produced them; explicit concierge documents (`origin=concierge`) are
   user-facing artifacts that a later follow-up task may list/read and update
   by `document_id`, incrementing version/revision. A document can carry a
   bounded textual `source` (Mermaid code, original HTML, attribution/recipe)
   saved with its metadata: `present_content action="list"` returns ids/titles/
   source availability, `action="read"` returns content metadata plus source,
   and `publish` with `document_id` updates it (omitting `source` preserves the
   old one; empty string clears it). This makes edits independent of staging
   files, which are task-ephemeral.
   Successful task outcomes publish a full-text fallback unless the task
   already published rich content. Tool calls emitted as plain text (XML or
   DeepSeek DSML, including multiple calls in one leaked block) with tools
   stripped for the forced final iteration are never executed, published or
   forwarded as a result; the worker retries with a corrective prompt and
   otherwise fails cleanly. Failed, cancelled and timed-out tasks do not publish
   automatic documents. The spoken result and voice history are unchanged.

5. **Untrusted content never executes in the board origin.**
   - Plain text is HTML-escaped.
   - Markdown is rendered by `pulldown-cmark` and sanitized by `ammonia`.
   - Static HTML is sanitized by `ammonia` with only `http`, `https` and
     `mailto` URL schemes.
   - Markdown/HTML previews are served from `/presentation/api/embed/{id}` with
     CSP `sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:`
     and loaded in an iframe with `sandbox=""`. Scripts, forms, popups and
     network connections are disabled.
   - External URLs are validated HTTP(S) links without credentials. The server
     never fetches them; the browser offers an explicit open action and an
     optional sandboxed preview.
   - Managed blobs have a bounded size. Only allowlisted image/audio/video/PDF
     MIME types are served inline with `nosniff`; everything else is served as
     an attachment. Single-range requests are supported for media playback.
   - Local media can also be published from a per-task staging directory
     (`data/{env}/presentation-staging/<task_id>` next to the SQLite DB) via
     `present_content type="file"`. The worker receives the task directory in
     its task message and tells its specialist to save the downloaded file
     there (copying the path exactly); Rust reads the bytes directly, derives
     MIME from the extension and never sends binary/base64 data through the LLM
     context. Only relative paths that canonicalize inside the task directory
     are accepted (absolute paths, `..` and symlink escapes are rejected). The
     file is removed after successful publication and the task directory is
     cleaned on any terminal state; startup clears stale staging entries left
     by a previous process.
   - Direct remote media uses `present_content type="remote_file"` with a
     public HTTP(S) `url`: Rust downloads it natively without OpenCode/Hermes
     or base64 through the prompt. The downloader allows only HTTP(S), rejects
     URL credentials and loopback/private/link-local/CGNAT/documentation/multicast
     resolved addresses, revalidates redirect targets (max 5), pins the first
     validated IPv4-preferred address, caps the body at `max_blob_bytes` (16
     MiB), and uses the server's Content-Type (falling back to the URL
     extension). The existing `type="url"` remains an external link card and
     is never fetched.
   - Native Mermaid publication uses `present_content type="mermaid"` with
     `source` (Mermaid code): Rust base64url-encodes it, downloads the PNG
     from mermaid.ink using the same bounded/Ssrf-safe downloader, publishes
     the blob and stores the Mermaid source in the document for later edits.
     No OpenCode or manual base64 is needed; a follow-up task can `read` the
     source, change it and republish with the same `document_id`. This removes the old image compression chain
     (`read_file` 16 KiB cap + 33 % base64 expansion + model output budget).

6. **Ephemeral bounded storage.**
   Defaults: 64 documents, 2 MiB text/Markdown/HTML per document, 16 MiB blob
   per document and 32 MiB total. Oldest documents are evicted to stay within
   the count/byte caps and evictions are broadcast as revisions. Documents
   survive browser reloads, not daemon restart (see issue #8 for general task
   recovery).

## Security model

- All API, content, preview and SSE routes require a session created by
  `POST /presentation/session` with the configured access token. The token is
  compared in constant time and establishes an HttpOnly, SameSite=Strict cookie
  scoped to `/presentation`; it is never accepted in URLs or query strings.
  Sessions expire after 12 hours; login failures are rate limited globally per
  process.
- Default bind is `127.0.0.1`. `0.0.0.0` is an explicit configuration choice.
  Outside a trusted LAN, use HTTPS through a private tunnel (Tailscale Serve)
  or SSH forwarding. The daemon still speaks plain HTTP on its listener.
- Responses carry `Cache-Control: no-store`, `Referrer-Policy: no-referrer`,
  `X-Content-Type-Options: nosniff`, `X-Robots-Tag: noindex` and a strict CSP.
  CORS is not enabled; the surface is same-origin only.
- Logs and capability snapshots expose only enabled/host/port/auth state and
  aggregate document counts/revision. They never expose the access token,
  document bodies or secret-bearing URLs.

## Configuration contract

| Setting / env | Schema and validation | Origin and tier | Secret / approval / rollback |
|---|---|---|---|
| `presentation_port` / `PRESENTATION_PORT` | Unset = disabled; otherwise TCP port 1–65535 and distinct from Control/WS ports. Requires the `control` build feature. | Default/file/environment; `restart`. | Not secret. Editable through Settings and `seneschal_manage` using the shared validation/approval path; rollback restores TOML and reports restart required. |
| `presentation_host` / `PRESENTATION_HOST` | Default `127.0.0.1`; parsed as an IP address. Non-loopback is an explicit exposure choice. | Default/file/environment; `restart`. | Not secret. Same settings validation, external approval and TOML rollback as port. |
| `presentation_access_token` / `PRESENTATION_ACCESS_TOKEN` | Required non-empty when the port is set; at least 32 characters, no surrounding whitespace or control characters. | File/environment only; startup/restart. Excluded from `SETTING_SPECS`, `SettingsPatch`, Control Settings and `seneschal_help`. | Secret, never serialized or logged. Not settable by an agent or through the Settings API; rotate by editing the TOML/env and restarting. Capability state reports only that authentication is enabled. |

Board documents are runtime memory, not configuration: they are not persisted
and are not part of settings rollback. If `PRESENTATION_PORT` is configured in
a binary without the `control` feature, startup fails with a clear error.

## HTTP surface

- `GET /presentation/` — embedded responsive board (login + viewer)
- `POST /presentation/session` — `{token}` login cookie
- `POST /presentation/logout` — revoke session cookie
- `GET /presentation/api/snapshot` — `{revision, documents[]}`
- `GET /presentation/api/documents/{id}` — metadata + safe payload/source
- `GET /presentation/api/documents/{id}/content` — managed blob + byte ranges
- `GET /presentation/api/embed/{id}` — sanitized isolated text/Markdown/HTML
- `GET /presentation/api/events` — authenticated SSE revision stream

## Tests

- Presentation crate: correlation, ownership, revisions, automatic fallback,
  rich-content precedence, size/count eviction, URL/content validation.
- Worker: task-local ownership, `present_content` tool, full-text publication
  above 32 KiB, explicit-content precedence, failed/timeout no auto document.
- Control: unauthenticated REST/SSE/content rejection, login rate limit,
  cookie logout, no Control routes, CSP/static assets, XSS sanitization for
  HTML and Markdown, MIME download fallback and byte ranges.
- Settings/config: validation, env overrides, restart tier persistence and
  token exclusion from snapshots and persisted Settings writes.

Manual browser QA (Chrome/Firefox, plus iPad-sized Safari viewport) covers
login, live update without reload, reconnect/resync, follow-latest behavior,
sandboxed preview and download.
