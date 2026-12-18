# Integraciones: MCP, plugins y agentes

## MCP

Seneschal puede arrancar servidores MCP por stdio o conectar con servidores
HTTP. Las herramientas descubiertas se registran como
`{servidor}_mcp__{herramienta}`.

Configuración preferente en TOML:

```toml
[[mcp_servers]]
name = "apple"
command = "bunx apple-mcp@latest"
tool_timeout_secs = 30

[[mcp_servers]]
name = "vscode"
url = "http://127.0.0.1:3000"
```

También se aceptan variables:

```bash
MCPS=apple,remote
MCP_APPLE_COMMAND="bunx apple-mcp@latest"
MCP_REMOTE_URL="http://remote:8080/mcp"
MCP_REMOTE_TIMEOUT_SECS=60
```

Prioridad: `MCPS` y sus variables, luego `MCP_COMMAND` legacy, luego
`[[mcp_servers]]` del TOML.

En modo concierge, los MCP base no se copian al pool nativo: pertenecen al
taller y a los especialistas. En modo legacy se registran en el modelo de voz.

Los MCP se cargan al arrancar. Desde el concierge puedes preparar altas y
bajas con `seneschal_mcp`:

1. `list` muestra los servidores configurados, su transporte, timeout, scope y
   las herramientas registradas.
2. `prepare_upsert` o `prepare_remove` valida el cambio y crea un `change_id`.
3. El usuario lo aprueba con `seneschal --approve-mcp <id>`.
4. `apply` hace un handshake real, descubre herramientas y solo entonces
   persiste `[[mcp_servers]]`.
5. `rollback` restaura la copia anterior.

El modelo no puede aprobar sus propios cambios. Si `MCPS` o `MCP_COMMAND` están
definidos en el entorno, el TOML no tendría efecto y la preparación se rechaza.
El proceso sigue cargando MCP al arrancar: tras `apply` hay que reiniciar
Seneschal para que el servidor esté operativo.

En modo concierge, los MCP base pertenecen al taller y no se copian al pool
nativo del modelo de voz. El scope mostrado por `list` lo refleja.

Un servidor MCP ejecuta código con los permisos de Seneschal. No instales
servidores de fuentes no confiables.

## Plugins

Un plugin es un feature pack declarativo con uno de estos elementos:

- Instrucciones de prompt (`replace`, `append` o `both`).
- Servidores MCP.
- Agentes.
- Overrides de configuración.

Formato actual:

```text
mi-plugin/
├── plugin.toml
└── config.toml   # opcional, overrides
```

`plugin.toml`:

```toml
name = "mi-plugin"
assistant_name = "MiAsistente"
description = "Un feature pack"
version = "1.0.0"
requires_permissions = ["network"]

[prompt]
mode = "append"
content = "Responde de forma especialmente breve."
```

Los plugins disponibles se declaran en `plugins = ["ruta/al/plugin"]`. Solo
puede haber uno activo a la vez (`active_plugin`). La activación se aplica
entre turnos y se persiste en el TOML.

`requires_permissions = ["network"]` no es decorativo: cada permiso debe estar
en `SENECHAL_PLUGIN_PERMISSIONS` (lista separada por comas). Un plugin con
`prompt.mode = "replace"` requiere además `SENECHAL_ALLOW_PROMPT_REPLACE=1`.
Los overrides del `config.toml` hermano se aplican al activar y se revierten al
desactivar.

La herramienta `switch_plugin` activa plugins ya instalados y valida esos
permisos; `switch_plugin off` desactiva el plugin activo. Los cambios de código
o manifiesto de un plugin deben revisarse antes de activarlo.

Desde el concierge puedes crear un feature pack local con `plugin_manage`:

1. `prepare_create` recibe el `plugin.toml` y, opcionalmente, un `config.toml`.
2. El usuario aprueba con `seneschal --approve-plugin <id>`.
3. `apply` escribe el directorio, añade su ruta a `plugins` y recarga el
   catálogo.
4. `switch_plugin` lo activa; `rollback` elimina el plugin y restaura el TOML.

El modelo no puede aprobar la creación. Los plugins con permisos o con
`prompt.mode = "replace"` requieren autorización explícita del proceso. Trata
cualquier plugin como código de confianza.

## Agentes

Los especialistas se configuran en `[[agents]]`:

```toml
[[agents]]
name = "opencode"
mode = "acp"
acp_command = "opencode acp"
when_to_use = "Implementación autónoma de código."
description = "Delega ingeniería de software a OpenCode."
task_description = "Objetivo autocontenido y resultado esperado."
```

En modo concierge se alcanzan mediante `run_agent`. Sin concierge, el modelo
de voz puede usar herramientas `run_{nombre}`.

Un agente Herdr requiere que Seneschal se ejecute dentro de Herdr y que
`herdr` esté en `PATH`.

## Buzz

Seneschal puede usar Buzz, el espacio de trabajo de Block construido sobre un
relay Nostr (NIP-29/NIP-42). La integración tiene dos direcciones:

- **Enviar:** si pides explícitamente «manda a #releases que...», el modelo de
  voz usa `buzz_send_message`. Solo aparecen los canales configurados con
  permiso de envío.
- **Recibir:** Seneschal mantiene una suscripción a los canales configurados.
  Cuando una persona autorizada menciona al agente con una etiqueta `p` (o
  responde a un mensaje reciente suyo), el mensaje se entrega al concierge.
  El resultado se anuncia por voz indicando canal y autor. **No se responde
  automáticamente en Buzz**; para publicar una respuesta hay que pedirlo.

Configuración recomendada en TOML (`seneschal.{pro,dev}.toml`):

```toml
buzz_enabled = true
buzz_relay_url = "wss://buzz.example.com"
buzz_private_key_env = "SENESCHAL_BUZZ_PRIVATE_KEY"
buzz_allowed_senders = ["npub1..."]
buzz_catch_up_max_age_secs = 900
buzz_max_inbound_concurrency = 1
buzz_rate_limit_per_minute = 6

[[buzz_channels]]
id = "00000000-0000-0000-0000-000000000000"
alias = "releases"
subscribe = true
send = true
```

- `id` es el UUID del canal en Buzz y `alias` el nombre que se usa en voz.
- `subscribe` concede lectura y recepción; `send` concede publicación. Un
  canal puede tener uno o ambos.
- Para recibir mensajes hace falta al menos un remitente en
  `buzz_allowed_senders` (pubkey hex o `npub1...`) y el concierge activado
  (`DEEP_WORKER_ENABLED=1`). Pertenecer al canal no da permiso para ordenar al
  agente.
- El mismo ajuste admite entorno: `BUZZ_ENABLED`, `BUZZ_RELAY_URL`,
  `BUZZ_ALLOWED_SENDERS`, `BUZZ_CATCH_UP_MAX_AGE_SECS`,
  `BUZZ_MAX_INBOUND_CONCURRENCY`, `BUZZ_RATE_LIMIT_PER_MINUTE` y
  `BUZZ_CHANNELS="releases=<uuid>:rw,general=<uuid>:r"`. Si `BUZZ_CHANNELS`
  existe, sustituye a la lista TOML.

La clave privada Nostr del agente nunca se guarda en TOML. Se lee de la
variable indicada por `buzz_private_key_env` o, como atajo, de
`BUZZ_PRIVATE_KEY`. Usa una identidad distinta de tu cuenta personal:

1. Crea la identidad del agente en Buzz y añádela a los canales.
2. Para canales de solo lectura y envío usa el rol de miembro; para publicar
   sin leer puedes usar el rol `writer`.
3. Copia el UUID de cada canal, tu pubkey personal y la clave privada del
   agente en la configuración y el entorno.
4. Reinicia Seneschal. La integración se carga al arrancar; no se cambia en
   caliente desde Control.

Si la configuración de Buzz es inválida, falta la clave o el relay no
responde, la voz sigue funcionando y Buzz se marca como no disponible en
`seneschal_help` (`capabilities`). La configuración inválida desactiva la
integración con un aviso en el log (por ejemplo, un canal sin UUID válido, un
remitente mal formado o suscripción sin `allowed_senders`). Requiere una
conexión `wss://`; `ws://` solo se acepta en loopback o con
`BUZZ_ALLOW_INSECURE_WS=1` para desarrollo.

Alcance actual: mensajes de texto kind `9` en canales NIP-29. No se procesan
DMs, adjuntos, reacciones, ediciones, borrados ni mensajes ricos; los mensajes
más largos de 4000 caracteres se truncan para la tarea. El dedupe de eventos se
guarda en SQLite sin almacenar el contenido de los mensajes.

## Estado real

La guía describe la configuración. Para saber qué está compilado, configurado
y operativo ahora mismo, pide a Seneschal la acción `capabilities` de
`seneschal_help`.
