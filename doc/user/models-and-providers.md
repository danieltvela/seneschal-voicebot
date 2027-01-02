# Modelos y proveedores

Seneschal separa tres proveedores y varios modelos locales.

## Presets y proveedores compilados

El onboarding solo ofrece combinaciones disponibles en el binario. El preset
BYO prueba el endpoint con `GET /v1/models` y una petición real de
`/v1/chat/completions` con la herramienta `ping`; si el modelo no lista la
herramienta o no devuelve `tool_calls`, muestra la pista concreta. El preset
Linux NeMo comprueba Nemotron ASR y TTS antes de permitir continuar. El preset
Linux local instala y verifica los modelos elegidos.

## LLM

El proveedor de voz habla con cualquier servidor compatible con
`/v1/chat/completions`.

- `LLM_URL`: endpoint base.
- `LLM_MODEL`: nombre enviado al servidor.
- `LLM_API_KEY`: credencial opcional; nunca se muestra en las instantáneas.
- `LLM_MAX_TOKENS`, `LLM_TEMPERATURE`, `LLM_TOP_P`, `LLM_TOP_K`.
- `LLM_THINKING` y `LLM_THINKING_STYLE`: modo de razonamiento.

El LLM de voz prioriza baja latencia. El trabajo pesado se delega al
concierge o a especialistas externos.

## STT

- `STT_PROVIDER`: `nemotron` por defecto en el runtime; el instalador usa
  `whisper` en Linux y `speech`/`parakeet` en macOS según la compilación.
  También `openai` cuando la compilación lo incluye. El instalador rechaza
  proveedores no compilados y nunca descarga Parakeet en Linux por defecto.
- `STT_URL`, `STT_MODEL`, `STT_TIMEOUT_MS`, `STT_API_KEY`.
- `STT_REALTIME_PARTIALS` (por defecto activo): parciales WebSocket de
  `nemotron-asr`; el final REST sigue siendo autoritativo.
- `SPECULATION_ENABLED`, `SPECULATION_MIN_WORDS`, `SPECULATION_STALL_MS`,
  `SPECULATION_TIMEOUT_MS`, `SPECULATION_PRE_SYNTH`: preparación privada de
  la respuesta y de la primera cláusula TTS para bajar la latencia sin
  reproducir nada antes del final confirmado.
- `STT_UPLOAD_MAX_TAIL_MS` limita opcionalmente el silencio final del WAV de
  Nemotron sin recortar el PCM interno.
- `WHISPER_MODEL`, `PARAKEET_MODEL_DIR` para proveedores legacy.
- `VAD_MODEL` para el modelo Silero.

`STT_DUMP_DIR` guarda los WAV enviados al servicio; es útil para reproducir
una transcripción incorrecta.

## TTS

- `TTS_PROVIDER`: `phonon`, `kokoro`, `avspeech` u `openai`.
- `PHONON_MODEL_DIR`, `PHONON_VOICE_CATALOG`, `PHONON_LANGUAGE`,
  `PHONON_VOICE`.
- `KOKORO_MODEL`, `KOKORO_VOICES`, `KOKORO_VOICE`, `KOKORO_SPEED`.
- `AVSPEECH_VOICE`, `AVSPEECH_RATE`.
- `OPENAI_TTS_*`.

Phonon 40m corre en CPU con `ptts` y no consume VRAM. El instalador instala el
checkpoint español, el multilingual y 25 voces españolas. Los pesos 40m son
CC BY-NC 4.0 y requieren aceptar los términos en Hugging Face. Consulta
[`doc/tts-phonon.md`](../tts-phonon.md) para rutas, licencia y audición.

## Modelos locales

El gestor de modelos descarga y verifica modelos con reanudación y checksum.
La raíz administrada es `SENESCHAL_MODELS_DIR`; también detecta instalaciones
legacy en `models/` y `~/.seneschal/models`.

Modelos habituales:

- Silero VAD.
- Smart Turn v3.2 para fin de turno.
- Kokoro TTS.
- Whisper o Parakeet para STT legacy.
- Pesos de Nemotron ASR y Magpie TTS para los servicios NeMo.

El escritorio puede descargar modelos, activarlos y gestionar servicios NeMo
con Docker Compose. Un cambio de proveedor o de ruta de modelo requiere
reiniciar el sidecar.

## Concierge

Con `DEEP_WORKER_ENABLED=1`, el concierge usa su propio endpoint:

- `DEEP_WORKER_URL`
- `DEEP_WORKER_MODEL`
- `DEEP_WORKER_API_KEY`
- `DEEP_WORKER_THINKING_MODE`: `external` o `inline`.
- `DEEP_WORKER_MAX_ITERATIONS`, `DEEP_WORKER_TIMEOUT_MS`.

El concierge no es el modelo de voz. No habla directamente: devuelve un
resumen que el modelo de voz convierte en respuesta.
