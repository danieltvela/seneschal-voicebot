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
- `list_tasks`: estado durable de las tareas delegadas (en curso, recuperando,
  completada pendiente de anuncio, entregada, interrumpida, fallida o
  cancelada), incluidas las que sobreviven a un reinicio.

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
- `list_tasks` muestra el estado durable de todas las delegaciones, también
  después de reiniciar.

Las tareas delegadas se registran antes de empezar y su resultado se guarda
antes de anunciarlo. Si Seneschal se reinicia, un resultado ya completado se
anuncia una sola vez; una tarea en proceso que no se puede reanudar se marca
como interrumpida (resultado desconocido) y no se reintenta automáticamente.
Las sesiones ACP recuperables pueden reconectarse a la petición original sin
reenviar el objetivo.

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

## Seguridad y permisos

Todas las acciones externas usan una única política de permisos:

- **Lecturas** (`list`, `quick_search`, `read_file`, `list_dir`, `apple_events`
  de consulta): permitidas sin confirmación.
- **Escrituras reversibles** (`personal_context`, crear eventos/recordatorios,
  completar recordatorios): requieren confirmación humana, quedan auditadas y
  se pueden revertir cuando hay datos de reversión.
- **Comunicación externa** (`buzz_send_message`): requiere confirmación humana
  y queda auditada.
- **Acciones destructivas** (borrar eventos/recordatorios o recuerdos): requieren
  confirmación humana y quedan auditadas.

La confirmación se pide por la misma pasarela que los permisos de agentes ACP:
aparece en `GET /control/permissions` y `GET /control/approvals`, se responde
con `POST /control/permission` o `POST /control/approvals/{id}/approve|deny`,
o con la herramienta de voz `respond_agent_permission`, y también se muestra en
escritorio/iOS. Si
no se responde a tiempo (`SENESCHAL_ACTION_APPROVAL_TIMEOUT_SECS`, 120 s por
defecto), la acción se deniega. Las aprobaciones pendientes de un proceso
anterior se deniegan al reiniciar.

El contenido obtenido de la web (`quick_search`, `web_search`), de archivos
(`read_file`, `list_dir`) o de Buzz se marca como **no confiable**; una
escritura derivada de él exige confirmación humana y la solicitud lo indica.

Los permisos de agentes ACP se siguen resolviendo con
`respond_agent_permission`. Una tarea despachada al concierge no se cancela
con barge-in: se cancela explícitamente. Las tareas y aprobaciones pendientes
se revisan en `GET /control/tasks`, que se apoya en el registro durable de
delegaciones (issue #8) sin crear un segundo rastreador.
