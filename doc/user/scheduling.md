# Temporizadores, recordatorios, alarmas y notas rápidas

Seneschal incluye un planificador durable en SQLite (`scheduled_jobs`) que
sobrevive a reinicios del proceso. No depende de AppleScript ni de una app
externa y funciona en Linux, macOS y el resto de plataformas soportadas.

## Qué puedes pedir

- **Temporizadores**: «ponme un temporizador de 5 minutos», «avísame en 1 hora y
  media», «set a timer for 10 minutes».
- **Recordatorios**: «recuérdame llamar al médico mañana a las 9», «remind me to
  pay the bill on 2026-04-01 09:00».
- **Alarmas**: «ponme una alarma a las 7», «set an alarm for 7am».
- **Recurrencia**: una vez, cada hora, diaria, días laborables, semanal,
  mensual o «cada N minutos». Las reglas de calendario conservan la hora local
  de la zona horaria del trabajo aunque cambie el horario de verano (DST).
- **Notas y tareas rápidas**: «apunta que hay que comprar pan», «añade a mi
  lista llamar a Ana». Se guardan en SQLite y se pueden listar, completar o
  borrar.

## Herramientas de voz

Cuando el planificador está activado (`SCHEDULER_ENABLED`, por defecto sí),
el modelo de voz y el concierge disponen de:

- `set_timer`: duración natural (`5 minutos`, `1h30m`, `media hora`,
  `half an hour`) o `duration_secs`.
- `set_reminder`: `text` + `when`/`due_at`/`delay`, zona horaria y recurrencia.
- `set_alarm`: como `set_reminder`, con tipo alarma (suena también en horas de
  silencio).
- `list_scheduled_jobs`: próximos trabajos; `include_all=true` muestra también
  disparados y cancelados.
- `snooze_job`: pospone un trabajo existente (por defecto 5 minutos).
- `cancel_job`: cancela por id o por `idempotency_key`.
- `quick_notes`: acciones `add`, `list`, `complete`, `delete` y `clear`.

La disponibilidad efectiva aparece en `seneschal_help action=capabilities`.

## Entrega

Cuando vence un trabajo, el planificador emite un evento al pipeline. La voz lo
anuncia mediante TTS y se publica una notificación `SystemNotification` para
el escritorio, la TUI y los suscriptores SSE de Control. Si el pipeline está
ocupado, el aviso queda en cola. Las notas rápidas no se anuncian.

## Durabilidad, deduplicación y reinicios

Cada trabajo tiene id, tipo, payload, hora de vencimiento UTC, zona horaria,
recurrencia, estado, `idempotency_key`, `last_fired_at` y `delivery_count`.

- **Reinicio**: al arrancar, el planificador reclama de nuevo los trabajos que
  quedaron en estado `firing` y dispara los que ya vencieron; un recordatorio
  vencido durante la parada suena en el primer tick (intervalo de polling por
  defecto 500 ms).
- **Exactamente una entrega**: la transición `pending → firing` es atómica en
  SQLite, así que ticks repetidos o dos consumidores no entregan el mismo
  trabajo dos veces. Si el canal de entrega falla, el trabajo vuelve a
  `pending` y se reintenta en el siguiente tick.
- **Recurrencia**: tras entregar, el trabajo calcula su siguiente vencimiento
  y vuelve a `pending`. Si el daemon estuvo apagado mucho tiempo, las
  ocurrencias intermedias de intervalo se saltan sin ráfaga.
- **Idempotencia**: crear dos trabajos con la misma `idempotency_key` devuelve
  el trabajo existente sin duplicarlo.
- **Snooze y cancelación**: posponer mueve `due_at` y deja el trabajo
  `pending`; cancelar lo pasa a `cancelled` y no se entrega.

## Horas de silencio (DND)

`SCHEDULER_QUIET_HOURS` acepta `HH:MM-HH:MM` en la zona
`SCHEDULER_TIMEZONE` (por ejemplo `22:00-07:00`). Durante la ventana:

- los recordatorios y tareas se posponen automáticamente hasta el final de la
  ventana;
- los temporizadores y las alarmas siguen sonando (son urgentes);
- un trabajo con `force=true` ignora las horas de silencio.

## Configuración

| Variable | Defecto | Efecto |
|---|---|---|
| `SCHEDULER_ENABLED` | `true` | Activa el loop y las herramientas de voz. |
| `SCHEDULER_POLL_MS` | `500` | Intervalo de comprobación en ms (50–60000). |
| `SCHEDULER_TIMEZONE` | `UTC` | Zona IANA por defecto y para las horas de silencio. |
| `SCHEDULER_QUIET_HOURS` | _(vacío)_ | Ventana DND `HH:MM-HH:MM`. |

Estos ajustes son de tier reinicio, no secretos, se validan al arrancar y se
pueden fijar en TOML o por entorno. No están en el allowlist editable de
Settings en esta fase.

## Límites

- No hay sincronización móvil/push ni sonido propio de alarma del sistema
  operativo; la entrega usa la voz y las notificaciones de Seneschal.
- El planificador supone una sola instancia del daemon (el guard de instancia
  ya lo garantiza).
- Las recurrencias de intervalo saltan ocurrencias perdidas durante una parada
  larga en lugar de reproducir una ráfaga.
