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

## Estado real

La guía describe la configuración. Para saber qué está compilado, configurado
y operativo ahora mismo, pide a Seneschal la acción `capabilities` de
`seneschal_help`.
