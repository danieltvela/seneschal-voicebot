# Modos de escucha y turnos

## Modo activo

El usuario principal puede hablar sin palabra de activación. Es el modo
normal de conversación.

## Modo ambiente

Seneschal deja de responder a todo y exige la palabra de activación. Puede
entrar de dos formas:

- **Ambiente automático**: por inactividad o al detectar una voz secundaria.
  El paso por inactividad se controla con `AMBIENT_CLEAR_SECS`; ponlo a `0`
  para desactivarlo sin afectar al disparo por voz secundaria
  (`SPEAKER_AMBIENT_TRIGGER`).
- **Ambiente bloqueado**: cuando el usuario lo pide explícitamente («modo
  ambiente», «duerme»).

Para volver al modo activo, di la palabra de activación configurada. Si hay
varios alias, basta con uno. También puedes pedirlo explícitamente.

Herramientas relacionadas:

- `set_conversation_mode` cambia entre `active` y `ambient`.
- `get_conversation_mode` informa del modo real y de los alias efectivos.

## Palabra de activación

`WAKE_WORD` admite una lista separada por comas. El nombre del asistente usa
el primer alias; la puerta de activación acepta cualquiera de ellos. Cambiarlo
desde Settings es un cambio en caliente: se reconstruye el prompt sin perder
la conversación.

## Turnos conversacionales

`TURN_POLICY` controla cuánto se espera antes de enviar un turno al LLM. El
presupuesto de commit se mide desde el **final real del habla**, así que el
cierre del VAD y la latencia del ASR ya consumen parte de ese presupuesto; no
se añade una segunda espera fija después del resultado del ASR.

| Perfil | Uso |
|---|---|
| `legacy` | Un segmento acústico equivale a un turno. Es el valor conservador por defecto. |
| `command` | Órdenes cortas, con espera mínima. |
| `conversation` | Conversación con pausas para pensar (requiere evidencia de corpus para activarse; no es el valor por defecto). |
| `dictation` | Monólogos y dictado, con espera larga. |

La instalación por defecto usa `legacy` y `INTERRUPTION_MODE=vad`, y no activa
Smart Turn, hasta que un informe de corpus real (ES/EN) apruebe los cambios.
Si se activa `conversation` con Smart Turn (`EOT_ACTIVATION_ENABLED=1` tras
aprobar la evidencia), un final de alta confianza usa `TURN_COMMIT_GRACE_MS`
(2000 ms por defecto), uno intermedio espera hasta el punto medio entre la
gracia y `TURN_MAX_HOLD_MS`, y uno de baja confianza agota
`TURN_MAX_HOLD_MS` (3500 ms por defecto). Un score alto **no** provoca una respuesta instantánea: el
presupuesto se mide desde el final real del habla y el cierre del VAD y el ASR
ya lo consumen (~0,9 s), así que con 2000 ms queda cerca de un segundo real de
pausa. Un parcial que coincide con el final autoritativo no acorta el turno:
los parciales solo alimentan la especulación privada y la clasificación de
interrupciones. No se clasifican comandos por palabras clave ni se recorta una
frase por terminar en una preposición o conjunción.

Si el usuario pide explícitamente tiempo para pensar («déjame pensar», «espera
un momento»), el fragmento queda retenido **en silencio** sin temporizador y sin
respuesta provisional. Al reanudar con una frase nueva, se envía el turno
completo cuando esté listo.

## Barge-in

Puedes interrumpir a Seneschal mientras habla. La instalación conservadora usa
`INTERRUPTION_MODE=vad`: cualquier inicio de voz cancela. Si se activa
`adaptive`, al detectarse voz el asistente baja el volumen inmediatamente
(*ducking*) y espera a los parciales en vivo (Parakeet o Nemotron con
streaming) para decidir:

- un relleno neutro («mmm», «mhm», «ajá») mantiene al asistente hablando y, al
  terminar, se descarta sin crear turno;
- una orden explícita («para», «cállate», «stop») o un parcial de tres o más
  palabras cancela la respuesta;
- una o dos palabras ambiguas («sí», «no», «vale», «yeah», «It is») solo
  atenúan el volumen hasta que el parcial siguiente o la transcripción final
  las confirma; un final vacío o ruidoso devuelve el volumen sin perder la
  respuesta;
- «sí» y «no» confirmados en el final son respuestas reales a una pregunta y
  forman un turno normal.

Con Nemotron, los parciales en vivo llegan por WebSocket cuando el servicio
soporta `STT_REALTIME_PARTIALS` (activo por defecto); si el servidor no soporta
streaming o no está disponible, el *ducking* ocurre al inicio y la decisión se
toma con la transcripción final. En `vad`, cualquier inicio de voz cancela de
inmediato.

Una tarea del concierge ya despachada no se cancela por barge-in. Para
detenerla se usa `deep_task_control` con `status` o `cancel`.

## Sin señales de espera

Las señales `Mmm.`, «¿Quieres continuar?» y el tono periódico de procesamiento
están desactivados: añadían latencia, podían competir con el TTS y el micrófono
podía captarlos como eco. Las variables `BACKCHANNEL_*` y `TURN_REENGAGE_*` se
conservan solo por compatibilidad de configuración.

El uso con altavoz abierto puede requerir auriculares o cancelación de eco
física: el pipeline no incorpora todavía un cancelador de eco acústico. Las
pruebas automáticas cubren la cancelación lógica y la salida sin dispositivo,
pero no el eco acústico real; esa verificación sigue pendiente de hardware o
loopback controlado (ver `voice-and-audio.md`).
