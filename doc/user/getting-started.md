# Arranque

## Requisitos

- Rust y las dependencias del sistema del proyecto.
- Un servidor LLM compatible con `/v1/chat/completions`.
- Un backend STT compilado en el binario: por defecto `whisper` local; también
  `parakeet`, `nemotron` o `speech` en macOS según la compilación.
- Un backend TTS compilado: se elige por plataforma y features (`avspeech` en
  macOS, `kokoro`/`phonon` en Linux u `openai` para un servicio compatible).
- Micrófono y altavoz accesibles por CPAL.

## Instalación pública

El instalador requiere **bash** (no `sh`/`dash`). Verifica el SHA-256 del
tarball de release antes de extraerlo y solo escribe proveedores compilados en
el binario instalado (`seneschal --print-providers`).

```bash
# Última release estable
curl -fsSL https://github.com/danieltvela/seneschal-voicebot/releases/latest/download/install.sh | bash

# Tag concreto o prerelease (URL inmutable del tag)
curl -fsSL https://github.com/danieltvela/seneschal-voicebot/releases/download/<tag>/install.sh | SENESCHAL_VERSION=<tag> bash
```

`SENESCHAL_VERSION=<tag>` debe ir después de la tubería para que llegue a
`bash`. La release Linux incluye Whisper (STT por defecto) y Phonon/Kokoro;
Parakeet solo se usa donde el binario lo compila (release macOS o builds de
fuente con `--features parakeet`). Un `STT_PROVIDER`/`TTS_PROVIDER` explícito
no compilado falla con un error claro y no descarga modelos inutilizables.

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

## Presets de instalación y onboarding

La configuración embebida es neutra: no contiene URLs privadas, nombres de
autor ni personas de terceros. El instalador y el escritorio ofrecen presets
que solo seleccionan proveedores compilados:

- **Mac local (zero-config)**: reconocimiento en el dispositivo (`speech`),
  `avspeech` y un servidor LLM local supervisado (`mlx_lm.server`).
- **BYO endpoint**: URL y API key de un endpoint OpenAI-compatible; antes de
  guardar se prueba la conexión real y una llamada de herramienta (`ping`).
- **Linux local**: instala y verifica los motores locales seleccionados
  (Parakeet/Whisper + Phonon/Kokoro) y sus modelos.
- **Linux NeMo**: selecciona Nemotron ASR y TTS compatible con OpenAI y exige
  que ambos servicios estén arrancados y respondan en `/v1/models` antes de
  continuar; no asume `localhost:8025` sin comprobarlo.

## Primeras comprobaciones

1. Ejecuta `seneschal --doctor` para un diagnóstico de solo lectura con
   correcciones guiadas (usa `--doctor-no-probe` para omitir la red).
2. Confirma que el LLM responde en `LLM_URL` o pasa la prueba BYO.
3. Comprueba que el altavoz reproduce el saludo inicial.
4. Habla sin palabra de activación si estás en modo activo.
5. Si no responde, revisa `troubleshooting` y pide a Seneschal el estado de
   capacidades.
