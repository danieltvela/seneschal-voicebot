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

## VAD y transcripción

El runtime usa VAD Silero local y el proveedor STT configurado. El valor por
defecto es `nemotron`, que segmenta localmente y hace una petición REST
independiente por utterance.

Ajustes relevantes:

- `VAD_START_THRESHOLD` y `VAD_END_THRESHOLD`: histéresis de voz.
- `VAD_SILENCE_MS`: cierre acústico del segmento.
- `VAD_PREROLL_MS` y `VAD_POST_ROLL_MS`: contexto alrededor de la voz.
- `STT_URL`, `STT_MODEL`, `STT_TIMEOUT_MS`.
- `STT_UPLOAD_MAX_TAIL_MS`: tope opcional del silencio final en el WAV de
  Nemotron. Sin valor se envía el segmento completo; el PCM interno no cambia.

El cierre acústico no es el cierre del turno. El presupuesto de commit se mide
desde el final real del habla, contabilizando el cierre del VAD y el ASR. Con
Parakeet (`STT_PROVIDER=parakeet` y `STT_LIVE_ENABLED=1`) se emiten parciales
en vivo que el controlador usa para clasificar interrupciones; nunca se envían
al LLM ni se guardan como turno. El resto de proveedores locales conservan la
misma ruta de segmentos.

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

## Diagnóstico de audio

El escritorio incluye permisos de micrófono, prueba de altavoz, prueba de
micrófono, loopback y vista previa de TTS. En CLI, `--list-devices` y
`--list-voices` comprueban la enumeración básica.

Problemas típicos:

- **No hay dispositivo**: revisa el nombre exacto y los permisos del sistema.
- **No se oye nada**: comprueba `AUDIO_OUTPUT_VOLUME`, el mute y el backend TTS.
- **Corta palabras**: aumenta `VAD_PREROLL_MS` y revisa `VAD_SILENCE_MS`.
- **Latencia alta**: revisa el perfil de turno y la salud del LLM/STT.
