# Voz y audio

## Entrada de audio

Seneschal captura con CPAL en el dispositivo configurado. Si no se especifica
uno, elige el dispositivo por defecto. Siempre que el dispositivo lo soporte,
pide directamente una configuración de **16 kHz mono** (por ejemplo, aunque el
plugin `pulse` de ALSA anuncie 44,1 kHz estéreo por defecto, puede abrir la
fuente de PipeWire a 16 kHz mono). Si el dispositivo no lo permite, usa su
configuración por defecto, avisa en el log y remuestrea de forma continua con
rubato.

`AUDIO_INPUT_DEVICE` acepta coincidencia parcial sin distinguir mayúsculas.
Añade `#N` para elegir la N-ésima coincidencia. En Linux/ALSA usa el nombre de
CPAL, que puede diferir del nombre comercial del sistema.

## Botones del dispositivo de audio

En Linux, Seneschal puede escuchar los botones estándar de un headset o
speakerphone (silenciar micrófono, reproducir/pausar, siguiente/anterior,
avance/retroceso y volumen) a través de `evdev`:

- **Dispositivos USB HID** (por ejemplo el Poly BT700 o el Poly Sync 20 cuando
  su firmware/kernel expone usages estándar): el kernel traduce el HID a
  códigos Linux estándar (`KEY_MICMUTE`, `KEY_PLAYPAUSE`, `KEY_NEXTSONG`, …).
  No hay código específico por modelo en Seneschal.
- **Headsets Bluetooth nativos**: BlueZ expone los controles AVRCP como un
  dispositivo de entrada virtual `(AVRCP)`, que Seneschal escucha por la misma
  vía.
- **Auriculares con jack analógico**: los cambios de inserción (`EV_SW`) se
  reconocen en el monitor como base para integraciones futuras.

El monitor es de **solo lectura y no exclusivo**: no bloquea las teclas al
escritorio. Por defecto solo abre dispositivos relacionados con audio
(HID de un dispositivo USB con interfaz de audio, HID Bluetooth o AVRCP) y solo
atiende una lista blanca de botones; no lee el teclado ni registra texto.
`DEVICE_CONTROLS_DEVICE_FILTER` permite sustituir la autodetección con
subcadenas separadas por comas sobre el nombre, `phys` o `vendor:product` del
dispositivo.

### Ver dispositivos y permisos

```bash
seneschal --list-device-controls
```

El comando muestra los dispositivos con botones estándar, sus botones, si son
elegibles y el filtro activo. No necesita permisos porque solo lee `sysfs`.

Para **recibir** las pulsaciones, el usuario que ejecuta Seneschal necesita
leer `/dev/input/event*`. Opciones:

- instalar la regla udev de ejemplo:

  ```bash
  sudo cp packaging/udev/99-seneschal-device-controls.rules /etc/udev/rules.d/
  sudo udevadm control --reload-rules
  sudo udevadm trigger --subsystem-match=input
  sudo udevadm trigger --subsystem-match=hidraw
  ```

  La regla también da acceso al `hidraw` de los dongles Poly BT600/BT700 para
  el sondeo de conexión del headset (necesario para el saludo al reconectar).

  En sesiones remotas o headless sin *seat* de `logind` (SSH, tmux), la ACL
  `uaccess` no se aplica; la regla incluye acceso `0660` al grupo `audio` para
  los nodos de audio Poly y AVRCP. El usuario que ejecuta Seneschal debe
  pertenecer a `audio` (comprueba con `id`).
- o añadir el usuario al grupo `input` y volver a iniciar sesión
  (`sudo usermod -aG input "$USER"`). Esta opción da acceso a todos los
  dispositivos de entrada, también sin sesión gráfica.

Si falta el permiso, Seneschal sigue arrancando: registra un aviso,
`seneschal_help` (`action=capabilities`) muestra `monitor=desactivada` con el
motivo y `seneschal_doctor` añade una pista. Los cambios de configuración de
esta sección requieren reiniciar Seneschal.

La barra de estado de la TUI muestra el estado del mute de entrada como
`MIC MUTE ON` en **rojo** cuando el micrófono está silenciado y `MIC MUTE OFF`
en **gris** cuando está activo. Al arrancar Seneschal el mute está
desactivado; se alterna con el botón enlazado a `toggle_input_mute` (por
ejemplo `mic_mute`) y el indicador se actualiza en el siguiente repintado.

## Saludo al conectar el dispositivo

Cuando el dispositivo de audio configurado aparece o se reconecta, Seneschal
envía al agente la notificación de sistema del saludo de arranque (la misma
plantilla que el saludo inicial, con hora y fecha) para que salude al usuario.
Esto cubre reconexiones de un headset Bluetooth y conexiones de dispositivos
USB de audio. En Linux el monitor (`DEVICE_MONITOR_ENABLED`, sondeo cada
`DEVICE_MONITOR_POLL_SECS`) combina:

- tarjetas/nodos de PipeWire/PulseAudio (`pactl`), que aparecen al conectar un
  dispositivo Bluetooth nativo o un USB de audio;
- `bluetoothctl` como alternativa si PipeWire/PulseAudio no está disponible;
- el atributo estándar `wireless_status` del kernel para dongles USB que lo
  exportan;
- para los dongles Poly BT600/BT700, que mantienen la tarjeta USB enumerada
  aunque el headset esté apagado y no exportan `wireless_status`, una sonda
  HID aislada que comprueba si el headset responde al protocolo del dongle.
  Requiere acceso a su nodo `/dev/hidraw*`, cubierto por la regla udev de
  ejemplo (`ATTRS{idVendor}=="047f"` para `02e6` y `02ee`).

El monitor no envía saludos duplicados por el dispositivo presente en el
arranque (ya cubierto por el saludo inicial) ni repite ticks de error; cada
transición de ausencia a conexión vuelve a enviar el saludo. El onboarding de
escritorio (`SENESCHAL_DEFER_STARTUP_GREETING`) sigue suprimiendo el saludo
inicial y los de reconexión.

### Asociar botones a acciones

Los bindings se definen en el TOML activo (o por entorno) y mapean un botón a
una acción cerrada de Seneschal:

```toml
device_controls_enabled = true
device_controls_device_filter = ""

[device_controls_bindings]
mic_mute = "toggle_input_mute"
play_pause = "interrupt"
next = "notify_agent: El usuario ha pedido avanzar"
```

Por entorno, las entradas se separan con `;` (los mensajes pueden contener
comas y dos puntos):

```dotenv
DEVICE_CONTROLS_BINDINGS="mic_mute=toggle_input_mute; play_pause=interrupt"
```

Botones: `mic_mute`, `mute`, `volume_up`, `volume_down`, `play_pause`, `play`,
`pause`, `stop`, `next`, `previous`, `fast_forward`, `rewind`.

Acciones:

- `none`: sin acción.
- `toggle_input_mute`: silencia/activa la entrada de Seneschal. Mientras está
  silenciada, el audio no llega a VAD/STT, EOT ni a la captura local, pero la
  captura del sistema sigue consumiendo chunks para no bloquearse.
- `toggle_tts_mute`: silencia/activa la voz de salida, igual que la TUI o
  Control.
- `interrupt`: interrumpe el turno en curso y las anuncios pendientes.
- `set_mode_active`, `set_mode_ambient`: cambian el modo de escucha;
  `toggle_mode` alterna entre activo y ambiente automático (`Active` ↔
  `Ambient`).
- `notify_agent` o `notify_agent: <texto>`: envía al agente una notificación
  acotada para que reaccione o hable; el texto personalizado tiene un máximo
  de 200 caracteres.

Un botón HID/AVRCP es una pulsación/toggle, no un estado absoluto de mute: el
estado lo mantiene Seneschal y **no se sincroniza el LED del dispositivo**. Los
botones propietarios que el kernel no traduce a códigos estándar no producen
eventos. Tampoco se cubren todavía HFP/HSP ni controles LE Audio MCP/MICS; el
diseño futuro está en [`doc/design/49-device-controls.md`](../design/49-device-controls.md).

Si un botón también lo usa el escritorio (por ejemplo volumen o play/pause del
reproductor), el escritorio seguirá recibiéndolo: el monitor no consume las
teclas en exclusiva. `seneschal_help` (`action=capabilities`) muestra el estado
efectivo del monitor, los dispositivos detectados y los bindings activos.

## VAD y transcripción

El runtime usa VAD Silero local y el proveedor STT configurado. El valor por
defecto es `nemotron`, que segmenta localmente y hace una petición REST
independiente por utterance.

Los probes de Silero por debajo de un pico de 0,1 se normalizan individualmente
para el detector (hasta ×500). Esa ganancia cambia de un probe a otro y no mide
el nivel real del micrófono: un aviso de segmento con ganancia alta no indica
por sí solo que haya que subir la ganancia física. El PCM del segmento y el
reconocedor conservan la captura original (salvo `STT_NORMALIZE_INPUT`, que es
una normalización independiente de la subida al servicio).

Ajustes relevantes:

- `VAD_START_THRESHOLD` y `VAD_END_THRESHOLD`: histéresis de voz.
- `VAD_SILENCE_MS` (600 ms por defecto): cierre acústico del segmento; un
  valor mayor evita trocear frases en pausas cortas y decodificar fragmentos
  sin contexto.
- `VAD_PREROLL_MS` y `VAD_POST_ROLL_MS`: contexto alrededor de la voz.
- `STT_URL`, `STT_MODEL`, `STT_TIMEOUT_MS`.
- `STT_UPLOAD_MAX_TAIL_MS`: tope opcional del silencio final en el WAV de
  Nemotron. Sin valor se envía el segmento completo; el PCM interno no cambia.

El cierre acústico no es el cierre del turno. El presupuesto de commit se mide
desde el final real del habla, contabilizando el cierre del VAD y el ASR. Con
Parakeet (`STT_PROVIDER=parakeet` y `STT_LIVE_ENABLED=1`) se emiten parciales
en vivo para clasificar interrupciones y alimentar el seguimiento de prefijo
estable; nunca se guardan como turno. Si el decodificado final devuelve texto
vacío pero había un parcial en vivo con contenido, se usa ese parcial como
texto final para no perder el cierre de la frase.

### Cascada en streaming

El pipeline combina streaming continuo con commit autoritativo del turno:

- **Parciales en vivo**: con `STT_PROVIDER=nemotron`, el runtime abre una
  conexión WebSocket de solo lectura contra
  `{STT_URL}/v1/audio/transcriptions/realtime` (`STT_REALTIME_PARTIALS=1`)
  para recibir hipótesis parciales. Si el servicio no soporta streaming
  (por ejemplo un modelo SALM) o no está disponible, la conexión se desactiva
  o se reintenta y el resultado REST final sigue siendo la única fuente
  autoritativa. Los proveedores locales legacy (Parakeet/Whisper) siguen
  usando sus decodificaciones parciales con `STT_LIVE_INTERVAL_MS=300`.
- **Parciales y commit**: los parciales en vivo alimentan la especulación
  privada y la clasificación de interrupciones, pero no acortan el turno. La
  instalación usa por defecto el perfil conservador `TURN_POLICY=legacy` y
  `INTERRUPTION_MODE=vad` hasta que exista evidencia de corpus que apruebe
  cambios. Si se activan `conversation`/`command`, el presupuesto se mide
  desde el fin real del habla (`TURN_COMMIT_GRACE_MS=2000`,
  `TURN_MAX_HOLD_MS=3500`); como el VAD y el ASR ya consumen ~0,9 s, quedan
  cerca de un segundo real de pausa antes de responder. Un EOT de audio con
  confianza baja manda esperar hasta el máximo.
- **Especulación privada**: con `SPECULATION_ENABLED=1`, al estabilizarse unos
  parciales (pausa de `SPECULATION_STALL_MS`) o en el cierre acústico, un
  worker privado puede preparar la respuesta del LLM y la primera cláusula
  del TTS. Ese trabajo no se muestra, no se reproduce, no ejecuta herramientas
  y no entra en la historia; solo se promueve si el final tiene exactamente
  las mismas palabras (ignorando puntuación, mayúsculas y espacios). Una
  llamada a herramienta, un timeout o cualquier cambio léxico lo descartan.
- **TTS por cláusulas**: el texto del LLM se trocea en una primera cláusula
  corta (separador de coma o fin de frase) y después en frases completas, sin
  partir números ni horas. Si la primera cláusula de una respuesta
  especulativa promovida ya se sintetizó en privado, se reproduce sin volver a
  sintetizarla.
- **Sin AEC**: este modo está pensado para hardware con cancelación de eco o
  auriculares. El proyecto no implementa AEC por software; con altavoces
  abiertos el eco puede entrar por el micrófono y confundir al VAD/STT y
  disparar barge-ins acústicos falsos. Las pruebas automáticas cubren la
  cancelación lógica (VAD → barge-in → parar LLM/TTS) y la salida sin
  dispositivo, pero no demuestran el comportamiento con altavoz y micrófono
  reales; esa evidencia acústica sigue pendiente de una sesión humana de
  loopback o hardware real.

La instantánea de `seneschal_help` (`action=capabilities`) muestra si los
parciales, la especulación, el TTS por cláusulas y la activación del EOT de
audio están activos. Los ajustes `SPECULATION_*` son de reinicio, no secretos
y se pueden desactivar con `SPECULATION_ENABLED=0` para volver al
comportamiento sin especulación.

## Evaluación de calidad, EOT y barge-in acústico

El modelo Smart Turn y el comportamiento conversacional/adaptativo **no se
activan por defecto**: la evaluación de fin de turno sigue en estado «sin
evidencia suficiente». El instalador deja `turn_policy = "legacy"`,
`interruption_mode = "vad"` y `eot_activation_enabled = false`, y solo descarga
el modelo Smart Turn si se pide explícitamente con `SENESCHAL_ENABLE_EOT=1`.
Aunque exista un modelo configurado, el scorer de audio solo se carga con
`EOT_ACTIVATION_ENABLED=1` y tras aprobar un informe de corpus real.

El corpus dorado versionado (`golden.json`) contiene hashes, transcripciones de
referencia e hipótesis por modelo/release, además de casos de barge-in y
etiquetas EOT. Las grabaciones reales consentidas (ES/EN) **nunca se suben al
repositorio**: viven en un almacén privado inmutable fuera de git
(`GOLDEN_CORPUS_DIR` / `EOT_CORPUS_DIR`). Los ficheros incluidos en el repo son
tonos sintéticos marcados como tales y solo validan el formato y las métricas.

También se integra una instantánea pública de 8 grabaciones ES/EN de Google
FLEURS (licencia CC BY 4.0, revisión fijada): solo se versionan transcripciones,
atribución y hashes SHA-256; el audio canónico PCM16 de 16 kHz mono se descarga
fuera de git con `make fetch-public-golden`. No se fabrican hipótesis ASR: sin
un modelo fijado el informe muestra «sin evidencia suficiente» y ausencia de
WER/CER. Consulta [`doc/third-party-corpus-attribution.md`](../third-party-corpus-attribution.md).

`make test-eval` (y los jobs nocturnos y de release) generan informes con
WER/CER, falsos cortes, posibles falsas respuestas, barge-in/backchannel y
latencia EOT con intervalos de Wilson, y aplican presupuestos de regresión
(`scripts/voice-quality-budgets.json`). Los informes se guardan en
`target/voice-quality/`. Para una sesión acústica manual con altavoz y
micrófono pueden usarse las pruebas de altavoz/micrófono/loopback del
escritorio y `VOICE_CAPTURE_DIR`; sus resultados deben revisarse a mano porque
no son evidencia automatizada.

## Salida y TTS

Proveedores disponibles según la compilación:

- `phonon`: Phonon 40m local en CPU (`ptts`), PCM a 24 kHz; no usa GPU.
  Requiere `--features phonon` y checkpoints locales.
- `kokoro`: ONNX local, multiplataforma.
- `avspeech`: AVSpeechSynthesizer en macOS.
- `openai`: cualquier servicio compatible con `/v1/audio/speech`.

La voz del backend activo se puede cambiar en caliente. Phonon no tiene ajuste
de velocidad; Kokoro, OpenAI y AVSpeech sí. El volumen maestro
(`AUDIO_OUTPUT_VOLUME`) también se aplica en caliente.

`PHONON_MODEL_DIR`, `PHONON_VOICE_CATALOG`, `PHONON_LANGUAGE` y
`PHONON_VOICE` configuran Phonon. Cambiar de checkpoint o de idioma requiere
reiniciar; cambiar de voz no. El instalador Linux deja Phonon con el
checkpoint español, el catálogo de 25 voces y la voz `Iker`; el lanzador
`./linux-seneschal.sh` usa `Nuno` si no defines `PHONON_VOICE`. Detalle
completo en [`doc/tts-phonon.md`](../tts-phonon.md).

`OPENAI_TTS_URL`, `OPENAI_TTS_VOICE`, `OPENAI_TTS_SPEED` y
`OPENAI_TTS_SAMPLE_RATE` configuran el proveedor OpenAI. MagpieTTS requiere
un código de idioma real, no `auto`, y una velocidad de `1.0`.

## Estado y texto en la TUI

La barra inferior muestra el estado real del pipeline: `IDLE`, `LISTENING`,
`TRANSCRIBING`, `THINKING` o `SPEAKING`. Durante una interrupción adaptativa la
barra puede mostrar `LISTENING` mientras el asistente sigue hablando con el
volumen atenuado; si el onset resulta ser ruido o un relleno neutro («mmm»), el
volumen vuelve y la barra muestra `THINKING` o `SPEAKING` automáticamente.

La respuesta del asistente aparece en la pantalla según se genera, con un
cursor `▌` mientras sigue recibiendo tokens. Al terminar el turno el cursor
desaparece; una tarea en segundo plano cierra su narración como un mensaje
propio y el resultado llega después como un turno nuevo.

El historial conversacional que se envía al modelo es más estricto: solo
incluye frases cuya reproducción local ha terminado. Si interrumpes con
barge-in, la frase que estaba sonando se omite completa, junto con las frases
pendientes; el asistente no cree que hayas oído texto que nunca llegó a sonar.
La pantalla puede seguir mostrando la respuesta completa generada. La salida
de voz remota y el modo sin altavoz no pueden confirmar reproducción acústica
y conservan la semántica de audio entregado.

## Captura local de sesión para diagnóstico

Para analizar una conversación (por ejemplo, comparar lo que dijiste con la
transcripción final y con el momento exacto en que empezó a hablar el
asistente), activa una captura local opt-in:

```bash
VOICE_CAPTURE_DIR=/tmp/opencode/voice-captures ./linux-seneschal.sh
```

Cada arranque crea una carpeta `session-YYYYMMDD-HHMMSS/` con:

- `mic.wav`: el PCM exacto que consume el STT (16 kHz mono, PCM16).
- `agent.wav`: el audio que realmente se reprodujo por el altavoz local,
  capturado en el callback de salida (incluye volumen y ducking), remuestreado
  a 16 kHz mono y alineado con el mismo reloj que `mic.wav`.
- `events.jsonl`: línea por evento con `t_ms` desde el inicio de la captura
  (`stt_start`, `stt_partial`, `stt_final`, `stt_aborted`, `user_message`,
  `assistant_response`, `state`, `tool_call`…).
- `manifest.json`: duración, validez de cada WAV, eventos y mensajes perdidos.

La captura está desactivada si `VOICE_CAPTURE_DIR` no está definida o está
vacía. `VOICE_CAPTURE_MAX_MINUTES` limita la duración (10 minutos por defecto,
máximo 60). El hilo escritor es independiente y nunca bloquea la captura de
audio; si la cola se llena se marca en el manifiesto en lugar de parar el
pipeline. Los archivos contienen voz y texto sin cifrar y **solo se guardan en
local**; no se suben a ningún servicio. Borra la carpeta cuando termines el
diagnóstico.

Si cierras la TUI o pulsas Ctrl+C, la captura finaliza correctamente los WAV.
En `seneschal_help` (`action=capabilities`) se muestra si la captura está
activada. Las respuestas del agente se capturan en texto cuando la TUI está
activa; `agent.wav` está disponible siempre que la salida sea el altavoz local.

## Diagnóstico de audio

El escritorio incluye permisos de micrófono, prueba de altavoz, prueba de
micrófono, loopback y vista previa de TTS. En CLI, `--list-devices` y
`--list-voices` comprueban la enumeración básica.

Problemas típicos:

- **No hay dispositivo**: revisa el nombre exacto y los permisos del sistema.
- **No se oye nada**: comprueba `AUDIO_OUTPUT_VOLUME`, el mute y el backend TTS.
- **Corta palabras**: aumenta `VAD_PREROLL_MS` y revisa `VAD_SILENCE_MS`.
- **Latencia alta**: revisa el perfil de turno y la salud del LLM/STT.
- **Responde en mitad de una pausa**: si usas un perfil conversacional, sube
  `TURN_COMMIT_GRACE_MS` (2000 ms por defecto) y `TURN_MAX_HOLD_MS` (3500 ms);
  un EOT alto ya no salta la gracia y un parcial que coincide con el final
  tampoco la acorta. La instalación conservadora usa `legacy`; activa
  `command` solo para órdenes cortas.
- **Cancelaciones por ruido o «Yeah»**: si activas `INTERRUPTION_MODE=adaptive`,
  el ducking es inmediato y solo una orden explícita o tres o más palabras
  cancelan antes del final. La instalación conservadora usa `vad`; revisa la
  prueba de micrófono del escritorio antes de tocar la ganancia física.
- **Eco del altavoz o falsos barge-ins**: no hay AEC por software; usa
  auriculares o cancelación de eco física y consulta la sección de barge-in
  acústico. La activación del EOT de audio requiere evidencia de corpus.
