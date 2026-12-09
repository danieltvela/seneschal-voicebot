# Modelos y proveedores

Seneschal separa tres proveedores y varios modelos locales.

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

- `STT_PROVIDER`: `nemotron` por defecto; también `whisper`, `parakeet`,
  `speech` y `openai` cuando la compilación los incluye.
- `STT_URL`, `STT_MODEL`, `STT_TIMEOUT_MS`, `STT_API_KEY`.
- `WHISPER_MODEL`, `PARAKEET_MODEL_DIR` para proveedores legacy.
- `VAD_MODEL` para el modelo Silero.

`STT_DUMP_DIR` guarda los WAV enviados al servicio; es útil para reproducir
una transcripción incorrecta.

## TTS

- `TTS_PROVIDER`: `kokoro`, `avspeech` u `openai`.
- `KOKORO_MODEL`, `KOKORO_VOICES`, `KOKORO_VOICE`, `KOKORO_SPEED`.
- `AVSPEECH_VOICE`, `AVSPEECH_RATE`.
- `OPENAI_TTS_*`.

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
