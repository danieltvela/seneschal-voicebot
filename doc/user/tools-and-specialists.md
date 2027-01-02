# Herramientas y especialistas

Seneschal separa dos superficies para mantener la voz rápida.

## Herramientas de voz

El modelo de voz solo ve herramientas ligeras y de respuesta rápida:

- `current_time`: hora y fecha actuales.
- `set_timer`, `set_reminder`, `set_alarm`, `list_scheduled_jobs`,
  `snooze_job`, `cancel_job` y `quick_notes`: planificador durable de
  temporizadores, recordatorios, alarmas y notas rápidas (consulta la guía
  `scheduling`).
- `set_conversation_mode` y `get_conversation_mode`: modos de escucha.
- `respond_agent_permission`: responder a permisos de agentes externos.
- `quick_search`: búsqueda rápida cuando hay proveedor configurado.
- `seneschal_help`: guía de usuario y estado real de capacidades.
- `run_deep_task` y `deep_task_control`: puerta y control del concierge,
  cuando `DEEP_WORKER_ENABLED=1`.

La disponibilidad real depende de la compilación y la configuración; la acción
`capabilities` de `seneschal_help` la muestra.

## Concierge

Con `DEEP_WORKER_ENABLED=1`, el concierge es un segundo LLM dentro del proceso
con su propio endpoint y su propio pool de herramientas de solo lectura:

- `quick_search`
- `read_file` y `list_dir`
- `apple_events` si está habilitado
- las herramientas del planificador durable (`set_timer`, `set_reminder`,
  `set_alarm`, `list_scheduled_jobs`, `snooze_job`, `cancel_job`,
  `quick_notes`)
- `recover_historical_context`
- `seneschal_help`
- `run_agent`, cuando hay especialistas registrados
- `present_content`, cuando el Tablero de presentación está activado
  (`PRESENTATION_PORT`); publica texto, Markdown, HTML estático, enlaces o medios
  pequeños en `/presentation/` sin exponer tareas ajenas.

El modelo de voz llama a `run_deep_task` y sigue conversando. El resultado
llega después como un anuncio único. Los detalles internos del worker no se
guardan en el historial de voz.

Para consultar o cancelar:

- `deep_task_control` con `action=status`.
- `deep_task_control` con `action=cancel` y un `task_id` concreto.
- `task_id="all"` cancela todo de forma explícita.

## Especialistas externos

Los especialistas son harnesses externos con sus propias skills, plugins y
MCP. Ejemplos habituales: OpenCode, Hermes y pi. El concierge les entrega una
tarea autocontenida mediante `run_agent` y espera el resultado.

Modos soportados:

- `cli`: subproceso de una sola ejecución.
- `acp`: sesión JSON-RPC persistente por stdio.
- `remote`: HTTP compatible con OpenCode o Hermes.
- `visible`: PTY visible en Terminal.
- `herdr`: panel gestionado por Herdr; requiere `HERDR_ENV=1`.

Los especialistas no hablan directamente al usuario. Su resultado vuelve al
concierge, que lo resume.

## Skills nativas

El concierge tiene un sistema nativo de skills: documentos de procedimiento que
se cargan solo cuando son relevantes. `skill_list` muestra el índice,
`skill_view` carga una skill y `skill_manage` prepara cambios con aprobación
externa. Consulta `skills` para el formato y el flujo de aprobación.

Las skills que usan OpenCode, Hermes o pi pertenecen a esos especialistas y no
se copian al pool del concierge.

## Seguridad

Antes de acciones destructivas, Seneschal pide confirmación. Los permisos de
agentes ACP se resuelven con `respond_agent_permission`. Una tarea despachada
al concierge no se cancela con barge-in: se cancela explícitamente.
