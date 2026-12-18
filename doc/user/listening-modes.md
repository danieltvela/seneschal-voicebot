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

`TURN_POLICY` controla cuánto se espera antes de enviar un turno al LLM:

| Perfil | Uso |
|---|---|
| `legacy` | Un segmento acústico equivale a un turno. |
| `command` | Órdenes cortas, con espera mínima. |
| `conversation` | Conversación con pausas para pensar. Es el valor por defecto. |
| `dictation` | Monólogos y dictado, con espera larga. |

En `conversation`, las peticiones directas («dime la hora», «busca en
internet») usan los límites de `command` y nunca disparan la repregunta de
continuación. Las aperturas conversacionales («quiero contarte...») mantienen
la espera larga.

`TURN_OVERLAP_ASR_GRACE=1` permite que una transcripción lenta se solape con la
gracia corta cuando Smart Turn considera el turno claramente completo. Las
pausas dudosas, las colas incompletas y los turnos de espera larga conservan el
comportamiento anterior.

## Barge-in

Puedes interrumpir a Seneschal mientras habla. En el modo `adaptive`, una
interrupción breve o un «sí» se trata como confirmación y no cancela la
respuesta; una frase real o «no» sí la cancela. En `vad`, cualquier inicio de
voz cancela.

Una tarea del concierge ya despachada no se cancela por barge-in. Para
detenerla se usa `deep_task_control` con `status` o `cancel`.

## Señales de espera

Mientras un turno sigue abierto por una espera larga real (EOT bajo, cola
incompleta o petición explícita de tiempo), Seneschal puede emitir una señal
breve (`Mmm.`) o, al agotarse la espera máxima, una frase de reenganche
(`¿Quieres continuar?`). Los turnos completos con confianza alta se despachan
tras la gracia corta y no emiten esas señales por el mero hecho de superar
`TURN_BACKCHANNEL_MS`.

La gracia adaptativa aprende sólo pausas naturales: no cuenta el tiempo en el
que el usuario responde después de una señal del sistema. Si la frase de
reenganche no llega a reproducirse, Seneschal no concede los 5 s extra y
despacha el turno al agotarse la espera máxima. Se configura con
`BACKCHANNEL_*` y `TURN_REENGAGE_*`.
