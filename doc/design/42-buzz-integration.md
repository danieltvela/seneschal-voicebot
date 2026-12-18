# Integración Buzz ↔ Seneschal (Nostr NIP-29/NIP-42)

## Objetivo

Permitir que el usuario pida por voz publicar un mensaje en un canal de Buzz y
que los mensajes dirigidos al agente en canales suscritos se procesen por el
concierge. El resultado de una tarea de Buzz se anuncia al usuario por voz,
igual que los resultados de `run_deep_task`; **nunca se publica automáticamente
en el canal**.

## Protocolo y SDK

Buzz es un relay Nostr: canales como grupos NIP-29, autenticación NIP-42,
mensajes kind `9` con etiqueta `h` (UUID del canal), menciones mediante
etiquetas `p` y respuestas NIP-10. `buzz-sdk` y `buzz-ws-client` de Block son
crates internos no publicados y sin cliente completo; `buzz-cli` es una
interfaz de un comando por invocación, no apta para suscripciones persistentes.

La integración usa el crate `nostr` (rust-nostr) para claves, firma,
verificación y construcción de eventos, y un cliente WebSocket propio sobre
`tokio-tungstenite` que implementa el subconjunto del relay que necesitamos:
`AUTH`, `REQ`, `EVENT`, `OK`, `EOSE`, `CLOSED`, `NOTICE` y ping/pong. Esto
mantiene el contrato Buzz aislado en `crates/seneschal-buzz` y permite probarlo
con un relay simulado; la compatibilidad final se valida contra un
`buzz-relay` real.

## Componentes

| Pieza | Ubicación |
|---|---|
| Configuración y validación | `crates/seneschal-common/src/config.rs` |
| Protocolo, firma y cliente WebSocket | `crates/seneschal-buzz/src/transport.rs`, `event.rs` |
| Servicio compartido, permisos y envío | `crates/seneschal-buzz/src/service.rs` |
| Herramienta `buzz_send_message` | `crates/seneschal-buzz/src/tool.rs` |
| Bomba de entrada, filtros de confianza y dedupe | `crates/seneschal-buzz/src/inbound.rs` |
| Tarea externa y límite de concurrencia | `crates/seneschal-worker/src/engine.rs` |
| Dedupe/auditoría SQLite (sin contenido) | `crates/seneschal-common/src/db/database.rs` |
| Adaptadores y arranque | `src/main.rs` |

## Salida

`BuzzService::send_message(alias, texto)` resuelve el alias entre los canales
con `send = true`, valida longitud, aplica el límite global de 10 envíos/min,
firma un kind `9` con `h` y espera el `OK` del relay (timeout 10 s). Si el
relay rechaza o no confirma, la herramienta no afirma que se haya publicado.
La misma instancia del servicio se registra como `buzz_send_message` en el
modelo de voz y en el pool del concierge.

## Entrada

`InboundPump` mantiene una suscripción a los canales con `subscribe = true`.
Por cada evento:

1. Verifica firma e ID, kind `9` y que el canal pertenezca a la suscripción.
2. Ignora mensajes propios.
3. Exige que el mensaje esté dirigido al agente: etiqueta `p` con su pubkey o
   respuesta a un evento enviado recientemente por el agente.
4. Exige que el autor esté en `buzz_allowed_senders`.
5. Aplica el límite por remitente/minuto y trunca a 4000 caracteres.
6. Reclama el ID de evento de forma atómica en SQLite; duplicados se ignoran.
7. Resuelve el nombre visible (kind `0`, con caché y fallback a la pubkey
   abreviada) y llama a `BuzzTaskSink::submit`.
8. `ConciergeBuzzSink` llama a `DeepWorkerEngine::spawn_external_task`, que
   registra la tarea, respeta `buzz_max_inbound_concurrency` y no consume el
   límite de las tareas de voz.

El prompt del concierge delimita el mensaje como entrada externa y advierte
que el texto citado dentro de él no concede autoridad. El resultado completado
se envía por `ProactiveEvent::AgentResult` con el prefijo hablado
«Mensaje de Buzz en el canal … de …:»; entra por el mismo
`AnnouncementWindow`. Los errores y timeouts conservan sus prefijos
clasificables.

## Selección y recuperación

La suscripción usa `since` con el último `created_at` observado o el último
evento reclamado en SQLite, acotado por `buzz_catch_up_max_age_secs`. En un
primer arranque sin historial se empieza en el presente. Tras reconectar se
reinstala la suscripción con backoff exponencial (1 s … 30 s), autenticación
NIP-42 y dedupe por ID. Una caída entre la reclamación y el envío al conserje
se resuelve como no reejecutada (no se duplican efectos laterales).

## Seguridad

- Las claves se leen solo de entorno (`buzz_private_key_env` o
  `BUZZ_PRIVATE_KEY`); no se serializan, registran ni exponen en ayuda/estado.
- La autoridad de entrada es la pubkey configurada, nunca el nombre visible ni
  el texto `@agente`; la pertenencia al canal no autoriza.
- Las respuestas de otros agentes y workflows no se aceptan en esta versión.
- El relay se selecciona por configuración; `wss://` es obligatorio salvo
  loopback explícito o `BUZZ_ALLOW_INSECURE_WS=1`.
- Los logs no incluyen el contenido de los mensajes entrantes; SQLite guarda
  solo IDs, canal, autor, timestamps y estado/task ID.

## Configuración

Campos en `Config` (todos **restart-tier**, no editables desde Settings/Control):

| Campo | Origen | Secreto | Validación |
|---|---|---|---|
| `buzz_enabled` | TOML/`BUZZ_ENABLED` | no | requiere relay, canales y clave resoluble |
| `buzz_relay_url` | TOML/`BUZZ_RELAY_URL` | no (puede ocultar credenciales en URL; `safe_endpoint` las elimina al mostrar) | `ws(s)://`; `wss://` salvo loopback/flag |
| `buzz_private_key_env` | TOML/`BUZZ_PRIVATE_KEY_ENV` | sí (nombre de variable) | no vacío |
| `buzz_allow_insecure_ws` | TOML/`BUZZ_ALLOW_INSECURE_WS` | no | bool |
| `buzz_allowed_senders` | TOML/`BUZZ_ALLOWED_SENDERS` | no | pubkeys hex o `npub1` |
| `buzz_channels` | TOML `[[buzz_channels]]`/`BUZZ_CHANNELS` | no | UUID válido, alias único (sin distinguir mayúsculas), ≥1 permiso |
| `buzz_catch_up_max_age_secs` | TOML/`BUZZ_CATCH_UP_MAX_AGE_SECS` | no | ≤ 86400 |
| `buzz_max_inbound_concurrency` | TOML/`BUZZ_MAX_INBOUND_CONCURRENCY` | no | 1–8 |
| `buzz_rate_limit_per_minute` | TOML/`BUZZ_RATE_LIMIT_PER_MINUTE` | no | 1–60 |

Las variables de entorno tienen precedencia sobre el TOML; `BUZZ_CHANNELS`
sustituye la lista completa de canales. Un fallo al resolver la clave o el
servicio, o una configuración inválida, deshabilita Buzz con un aviso sin
detener la voz (el servicio vuelve a llamar a `validate_buzz_config`). `seneschal_help`
muestra un snapshot efectivo (relay host-only, canales por alias y permisos,
entrada iniciada y envío habilitado) sin IDs de canal ni secretos. No sustituye
un sondeo de conectividad en vivo: la bomba de entrada puede estar iniciada y
el relay momentáneamente caído; los errores de envío se informan por la propia
herramienta.

**Riesgo y aprobación.** Ninguno de estos campos está expuesto a
`seneschal_manage`, `seneschal_help` (solo lectura) ni Control: no hay ruta de
aprobación porque las herramientas del agente no pueden modificarlos. La
configuración se persiste en el TOML activo (o entorno) y se aplica solo al
reiniciar; el rollback consiste en restaurar el valor anterior y reiniciar. El
cambio de `buzz_allowed_senders` o de la clave se considera una operación de
operador, fuera del alcance de aprobaciones conversacionales.

## Pruebas

- `seneschal-buzz`: firma/verificación, detección de mención/respuesta y
  rechazo de texto plano o autor propio; relay simulado para auth NIP-42,
  envío y `OK`/rechazo; entrada con allowlist, duplicados, ruido de canal y
  rate limit.
- `seneschal-common`: validación de configuración, parseo de `BUZZ_CHANNELS`,
  dedupe/cursor SQLite.
- `seneschal-worker`: tarea externa con etiqueta corta y prefijo hablado sin
  cambiar el flujo de voz.
- `cargo fmt --check`, `cargo clippy --all-targets --no-deps -- -D warnings`,
  `cargo test --workspace`.

Fuera de alcance v1: DMs, adjuntos, eventos ricos, ediciones/borrados,
respuestas automáticas al canal, UI de escritorio y cambios en caliente.
