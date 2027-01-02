# Phonon 40m (TTS local en CPU)

Seneschal incluye un backend TTS nativo para **Phonon 40m** de Gradium a través
del crate Rust [`ptts`](https://crates.io/crates/ptts). El modelo corre en CPU,
produce PCM mono `f32` a 24 kHz y se integra en el mismo pipeline de streaming
que el resto de backends.

El runtime de Seneschal se compila **sin** la feature `hub` de `ptts`: una vez
instalados los archivos, la síntesis es completamente offline y nunca contacta
con Hugging Face.

## Versiones y artefactos

- `ptts = 0.8.5`, `Quant::Q8`, `DeviceKind::Cpu`.
- El binario Linux se compila con baseline `x86-64-v3` (AVX2/FMA). Una compilación
  local con `linux-seneschal.sh` usa `target-cpu=native`; las CPU antiguas pueden
  compilar sin esas extensiones, a costa de mucha latencia.
- Checkpoints:
  - `gradium/phonon-40m-es`
  - `gradium/phonon-40m-multilingual`
- Voces: catálogo `gradium/phonon-voices`, 25 voces españolas (13 `es-ES` y
  12 `es-MX`).
- El instalador fija revisiones concretas de Hugging Face y verifica tamaño y
  SHA-256 de los archivos LFS.

Cada checkpoint local contiene:

```text
models/phonon-40m-es/
├── config.json
├── tokenizer.json
├── model.q8.gguf
└── default-voice.safetensors

models/phonon-voices-es/          # paquete compartido por ambos checkpoints
├── voices.jsonl
└── voices/
    └── <voice-id>.safetensors     # 25 voces españolas
```

Rutas equivalentes para `phonon-40m-multilingual`.

## Licencia

Los pesos de Phonon 40m están bajo **CC BY-NC 4.0**: son gratuitos para uso no
comercial. Los repositorios de 40m están *gated* en Hugging Face: hay que
aceptar sus términos antes de descargarlos. El código de `ptts` es
MIT/Apache-2.0; los pesos tienen su propia licencia.

Para descargar desde el instalador:

```bash
export HF_TOKEN=...
./install.sh
```

También vale un token guardado con `hf auth login` (el instalador lee ruta
estándar `HF_TOKEN_PATH` o `$HF_HOME/token`). El token no se guarda en la
configuración ni se muestra en logs o instantáneas.

Los repositorios de voces son públicos y no requieren token.

## Instalación

En Linux, la feature `phonon` es opcional y **no forma parte del release público ni de los valores por defecto del instalador** porque sus pesos son CC BY-NC 4.0 (no comercial). Para compilarla explícitamente: `cargo build --features phonon`; el instalador instala **ambos checkpoints y las 25 voces españolas** cuando se selecciona `TTS_PROVIDER=phonon` y
configura `TTS_PROVIDER=phonon` por defecto. Kokoro sigue disponible:

```bash
TTS_PROVIDER=kokoro ./install.sh
```

El instalador:

- Descarga a `.part`, verifica y renombra solo si el artefacto es correcto.
- Verifica tamaño en los dos JSON pequeños del checkpoint (la API de Hugging
  Face no expone su SHA-256 por estar en un repo gated) y SHA-256 en el GGUF,
  la voz por defecto y todas las voces.
- Es idempotente: una segunda ejecución omite lo ya verificado.
- Elige `phonon-40m-es`, idioma `es` y voz `Iker` como configuración inicial.

## Configuración

| Campo | Variable | Default | Tier |
|---|---|---|---|
| `tts_provider` | `TTS_PROVIDER` | plataforma: `avspeech` en macOS; instalador Linux: `phonon` | restart |
| `phonon_model_dir` | `PHONON_MODEL_DIR` | `models/phonon-40m-es` | restart |
| `phonon_voice_catalog` | `PHONON_VOICE_CATALOG` | vacío | restart |
| `phonon_language` | `PHONON_LANGUAGE` | `es` | restart |
| `phonon_voice` | `PHONON_VOICE` | `default` | hot |

`phonon_language` es el idioma de **normalización** del texto (números, fechas,
símbolos), no el idioma hablado. Debe ser uno de los idiomas del checkpoint:

- `phonon-40m-es`: `es`.
- `phonon-40m-multilingual`: `en`, `fr`, `de`, `es`, `pt`.

Una combinación no soportada falla al arrancar con un mensaje explícito.

`phonon_voice_catalog` es opcional. Si está vacío se usan solo las voces del
checkpoint. Si apunta a un `voices.jsonl`, se registran únicamente las filas
cuyo archivo existe; las entradas de idiomas no instalados se ignoran.
La voz elegida se cambia en caliente para la siguiente frase. No hay ajuste de
velocidad: Phonon no expone un multiplicador equivalente a `KOKORO_SPEED`.

Rutas relativas se resuelven desde el directorio de trabajo. El instalador
escribe rutas absolutas dentro de `$SENESCHAL_HOME/models`.

## Uso

### Lanzador Linux

`linux-seneschal.sh` usa Phonon por defecto y la voz `Nuno` si
`PHONON_VOICE` no está definida:

```bash
./linux-seneschal.sh
PHONON_MODEL_VARIANT=multilingual ./linux-seneschal.sh
PHONON_VOICE=Noa ./linux-seneschal.sh
PHONON_VOICE=Guillermo PHONON_MODEL_VARIANT=multilingual ./linux-seneschal.sh
```

`SENECHAL_TTS_PROVIDER=kokoro ./linux-seneschal.sh` usa el fallback Kokoro.
Los pesos siguen en CPU y `TTS_GPU=cpu` solo afecta a Kokoro. Si el lanzador no
encuentra `models/phonon-*` en el repo, usa automáticamente
`$SENECHAL_HOME/models/phonon-*` (la ruta que instala `install.sh`).

### Cambiar checkpoint

Requiere reinicio:

```bash
PHONON_MODEL_DIR="$PWD/models/phonon-40m-multilingual" \
PHONON_LANGUAGE=es \
./target/release/seneschal
```

En el escritorio, el gestor de modelos permite descargar ambos checkpoints y el
paquete de voces, y activar uno desde Settings (tier restart).

### Listar voces

```bash
TTS_PROVIDER=phonon \
PHONON_MODEL_DIR=models/phonon-40m-es \
PHONON_VOICE_CATALOG=models/phonon-voices-es/voices.jsonl \
PHONON_LANGUAGE=es \
cargo run --release --features phonon -- --list-voices
```

La tabla muestra nombre, locale, género y descripción.

### Audicionar todas las voces

```bash
cargo run --release --features phonon --example phonon_audition -- \
  --model-dir models/phonon-40m-es \
  --voice-catalog models/phonon-voices-es/voices.jsonl \
  --all \
  --text "Hola, señor. Esta es una prueba de voz." \
  --out-dir /tmp/phonon-es

cargo run --release --features phonon --example phonon_audition -- \
  --model-dir models/phonon-40m-multilingual \
  --voice-catalog models/phonon-voices-es/voices.jsonl \
  --all \
  --text "Hello sir. This is a voice test." \
  --lang en \
  --out-dir /tmp/phonon-multilingual
```

Cada combinación produce un WAV a 24 kHz e informa duración, tiempo de pared y
RTF.

## Diagnóstico

`seneschal_doctor` comprueba:

- Que `phonon_model_dir` exista.
- Que el catálogo exista cuando está configurado.
- Que el proveedor esté compilado (`--features phonon`).

Errores típicos:

- **`checkpoint is incomplete`**: falta `config.json`, `tokenizer.json` o
  `model.q8.gguf`; ejecuta `./install.sh`.
- **HTTP 401/403 al instalar**: acepta los términos del checkpoint y exporta
  `HF_TOKEN`.
- **`unknown Phonon voice`**: usa el nombre exacto de `--list-voices`.
- **Idioma no soportado**: usa `es` con el checkpoint español o uno de los
  cinco idiomas del multilingual.
- **Sin audio**: comprueba el dispositivo de salida y que TTS no esté silenciado;
  Phonon no necesita GPU ni servicios externos.

## Limitaciones

- Los checkpoints publicados no incluyen *speaker encoder*, así que no se puede
  clonar una voz desde audio crudo en local; se usan las voces del catálogo.
- El multilanguaje comparte un modelo para cinco idiomas y su calidad en
  español es ligeramente inferior al checkpoint español dedicado.
- Los pesos no son comerciales (CC BY-NC 4.0).
