# ADR — Secure Control API and remote WebSocket access (issue #52)

**Status:** implemented
**Date:** 2027-01-02
**Related:** [`47-presentation-board.md`](47-presentation-board.md),
[`control-and-desktop.md`](../user/control-and-desktop.md),
[`IOS_COMPANION.md`](../IOS_COMPANION.md)

## Context

The Control API bound `0.0.0.0` by default and exposed history, text input,
permission resolution, management approve/apply, configuration, models and NeMo
service actions without authentication. The remote WebSocket also bound
`0.0.0.0`, accepted audio without a token and allowed only one unauthenticated
client. A browser or LAN host could read conversation history or mutate the
host configuration.

## Decisions

1. **Loopback by default, token mandatory for every enabled listener.**
   `CONTROL_HOST` and `WS_HOST` default to `127.0.0.1`. Enabling
   `CONTROL_PORT` requires `CONTROL_ACCESS_TOKEN`; enabling `WS_PORT` requires
   `WS_ACCESS_TOKEN`. Tokens follow the Presentation Board rules: at least 32
   characters, no surrounding whitespace or control characters, file/env only,
   never serialized through Settings or `seneschal_help`, never logged.

2. **Header/handshake credentials only; never query strings.**
   Control accepts `Authorization: Bearer` (and dedicated token headers).
   Remote WS accepts `Authorization: Bearer` on the upgrade or a first
   `{"type":"auth","token":"..."}` message before `session.start`. Any
   credential-like query parameter is rejected at both listeners without
   logging its value. Comparisons are constant time (`subtle`).

3. **Shared security module and Presentation Board patterns.**
   `seneschal-control/src/control/security.rs` owns token validation, the
   Host/Origin policy, failed-auth and request rate limits, pairing codes and
   bounded session tokens. The Presentation Board's 12 h cookie-session model
   is the reference for one-time token comparison and login throttling; Control
   uses bearer tokens because it is consumed by native desktop/mobile clients.

4. **Host/Origin allowlist and CSRF protection.**
   Loopback hostnames (`localhost`, `127.0.0.1`, `[::1]`) and IP-literal hosts
   on explicit LAN binds are accepted; arbitrary hostnames need
   `*_ALLOWED_HOSTS`. Origin must be loopback for loopback binds or match
   `*_ALLOWED_ORIGINS`; `Origin: null` and `Sec-Fetch-Site: cross-site` are
   rejected. No CORS headers are emitted. Control bodies are capped at 1 MiB.
   Failed auth attempts are limited to 10 per minute per router and total
   requests to 120 per minute; both answer 429 with `Retry-After`.

5. **Pairing code/QR for mobile clients.**
   An authenticated caller reads `GET /control/pairing` to obtain a one-time
   8-character code and a `seneschal://pair?host=...&port=...&code=...` URI for
   QR rendering. `POST /control/pair` exchanges the code (without a prior
   token, under the auth rate limiter) for a 24 h session bearer token and
   rotates the code. The permanent token never appears in the QR payload.

6. **Remote WebSocket hardening.**
   - Pre-auth timeout (`WS_PREAUTH_TIMEOUT_SECS`, default 5 s) closes clients
     that do not authenticate. Binary frames, `session.start` or `barge_in`
     before auth are rejected immediately; TTS routing and the connected slot
     are installed only after auth.
   - Frame (`WS_MAX_FRAME_BYTES`) and message (`WS_MAX_MESSAGE_BYTES`) limits
     default to 64 KiB and are applied at upgrade plus enforced in the reader.
   - Explicit single-client policy: the second authenticated client receives
     HTTP 409 (and a simultaneous auth race receives an error + close).
   - Reconnect is supported; the slot and TTS routing are released when the
     reader ends.

7. **Desktop and Cargo clients.**
   The Tauri shell generates a CSPRNG token from `/dev/urandom` per run, passes
   it to the sidecar via `CONTROL_ACCESS_TOKEN`, and attaches it to every
   REST/SSE request. `ControlClient` supports an explicit `.token(...)` or
   reads `CONTROL_ACCESS_TOKEN` from the environment.

8. **TLS/WAN guidance.**
   Listeners still speak plain HTTP/WS locally. LAN use requires explicit
   non-loopback bind + token; WAN use must tunnel over HTTPS (Tailscale Serve)
   or SSH forwarding rather than publishing the port.

## Configuration contract

| Setting / env | Schema and validation | Origin and tier | Secret / approval / rollback |
|---|---|---|---|
| `control_host` / `CONTROL_HOST` | Default `127.0.0.1`; valid IP address. | Default/file/environment; `restart`. | Not secret; editable via Settings with shared validation/approval/rollback. |
| `control_access_token` / `CONTROL_ACCESS_TOKEN` | Required ≥32 clean chars when `control_port` is set; environment aliases `CONTROL_API_TOKEN`, `CONTROL_TOKEN`. | File/environment only; restart. Excluded from `SETTING_SPECS`, `SettingsPatch`, Control Settings and `seneschal_help`. | Secret, never serialized or logged. Rotate by editing TOML/env and restarting. |
| `ws_host` / `WS_HOST` | Default `127.0.0.1`; valid IP address. | Default/file/environment; `restart`. | Not secret; editable via Settings. |
| `ws_access_token` / `WS_ACCESS_TOKEN` | Required ≥32 clean chars when `ws_port` is set; aliases `REMOTE_ACCESS_TOKEN`, `REMOTE_WS_TOKEN`, `WS_TOKEN`. | File/environment only; restart. Excluded from Settings and capability snapshots. | Secret, never serialized or logged. |
| `ws_max_frame_bytes` / `WS_MAX_FRAME_BYTES` | Default 65536; 1..=4194304. | Default/file/environment; `restart`. | Not secret; editable via Settings. |
| `ws_max_message_bytes` / `WS_MAX_MESSAGE_BYTES` | Default 65536; 1..=4194304. | Default/file/environment; `restart`. | Not secret; editable via Settings. |
| `ws_preauth_timeout_secs` / `WS_PREAUTH_TIMEOUT_SECS` | Default 5; 1..=300. | Default/file/environment; `restart`. | Not secret; editable via Settings. |
| `control_allowed_hosts`, `control_allowed_origins`, `ws_allowed_hosts`, `ws_allowed_origins` | Comma-separated env or TOML array; optional extra allowlist entries. | File/environment only; restart. | Not secret; not exposed through Settings patch. |

Ports must remain distinct across `control_port`, `ws_port` and
`presentation_port`. Enabling a listener without its token fails validation
before binding.

## HTTP/WS surface changes

- Control: all existing `/control/*` routes now require authentication;
  `GET /control/health` is protected too. Added `GET /control/pairing` and
  `POST /control/pair`.
- Remote WS `/ws`: added `auth` client message and `auth.ok` server message;
  existing `session.start`, `barge_in`, transcript/response/audio events are
  unchanged after authentication.

## Tests

- Control: missing token returns 401 across history/input/permission/
  management/config/models/NeMo/health/events; query-string tokens rejected even
  with a valid header; foreign Host/Origin and cross-site fetch return 403;
  failed-auth rate limit returns 429; oversized JSON body returns 413; pairing
  code is one-time and exchanges for a session token; bind defaults to loopback.
- Remote WS: missing auth rejected before audio; query-string token rejected
  at upgrade; invalid token 401; handshake auth + reconnect; second client 409;
  foreign Origin/Host 403; pre-auth timeout closes the socket; oversized frames
  close the connection; failed-auth rate limit 429.
- Config/settings: token requirement and validation, loopback defaults, secret
  exclusion from Settings/capability snapshots, restart-tier persistence.
