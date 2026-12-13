# Arranque

## Requisitos

- Rust y las dependencias del sistema del proyecto.
- Un servidor LLM compatible con `/v1/chat/completions`.
- Un backend STT: por defecto el servicio Nemotron configurado en `STT_URL`.
- Un backend TTS: Phonon o Kokoro local, AVSpeech en macOS o un servicio
  OpenAI-compatible.
- Micrófono y altavoz accesibles por CPAL.

Los modelos locales (Silero VAD, Smart Turn, Kokoro, Phonon, Whisper o
Parakeet) se pueden descargar con el instalador o con el gestor de modelos del
escritorio. La raíz administrada es `SENESCHAL_MODELS_DIR` o el directorio de
datos de la aplicación.

En Linux, el instalador usa Phonon 40m en CPU por defecto e instala sus dos
checkpoints y 25 voces españolas. Los pesos son CC BY-NC 4.0 y el repositorio
está gated: hay que aceptar los términos y exportar `HF_TOKEN` si aún no están
descargados. Ver [`doc/tts-phonon.md`](../tts-phonon.md).

## Arranque en desarrollo

```bash
cargo run
cargo run --features tui
cargo run --features control
cargo run --features full
```

Comandos útiles:

```bash
cargo run -- --list-devices
cargo run -- --list-voices
```

`--list-devices` muestra los nombres de entrada y salida que puedes usar en
`AUDIO_INPUT_DEVICE` y `AUDIO_OUTPUT_DEVICE`. `--list-voices` consulta las
voces disponibles del backend TTS activo.

## Escritorio

```bash
cd desktop
npm install
npm run sidecar:build
npm run dev
```

El escritorio arranca el binario como sidecar, ofrece Settings, onboarding,
diagnóstico de audio y gestor de modelos, y reinicia el sidecar cuando un
cambio lo requiere.

## Configuración

La configuración se resuelve por capas:

1. `SENESCHAL.md` y los archivos personales del directorio de trabajo.
2. Variables de entorno.
3. `SENECHAL_CONFIG_FILE` si está definida.
4. `seneschal.pro.toml` o `seneschal.dev.toml` del directorio de trabajo.
5. Valores embebidos en el binario.

El escritorio escribe el mismo archivo activo y conserva comentarios y claves
no relacionadas.

## Primeras comprobaciones

1. Confirma que el LLM responde en `LLM_URL`.
2. Confirma que el STT responde en `STT_URL`.
3. Comprueba que el altavoz reproduce el saludo inicial.
4. Habla sin palabra de activación si estás en modo activo.
5. Si no responde, revisa `troubleshooting` y pide a Seneschal el estado de
   capacidades.
