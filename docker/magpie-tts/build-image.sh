#!/usr/bin/env bash
# Build a local image of NVIDIA/NeMo-Speech.cpp (Apache-2.0) that serves
# Magpie TTS Multilingual over the OpenAI-compatible HTTP API (/v1/audio/speech).
#
# Sin NGC: la imagen base CUDA se toma de Docker Hub (nvidia/cuda) y los pesos
# de Hugging Face. El Dockerfile oficial del proyecto se usa tal cual; solo se
# reescribe la base nvcr.io/nvidia/cuda -> nvidia/cuda.
#
# Uso:
#   magpie-tts/build-image.sh              # construye y etiqueta en local
#   PUSH=1 magpie-tts/build-image.sh       # ademas publica en el registro local
#
# Variables:
#   REF             rama/tag de NeMo-Speech.cpp (def. main)
#   BUILD_DIR       directorio donde clonar el proyecto (def. ${XDG_CACHE_HOME:-$HOME/.cache}/nemo-speech-cpp)
#   IMAGE           nombre:tag de la imagen runtime (def. magpie-tts:latest)
#   BUILDER_IMAGE   imagen builder para binarios/pesos (def. magpie-tts-builder:latest)
#   PATCH_DIR       parches locales aplicados tras clonar (def. docker/nemotron-asr/patches)
#   CONVERTER_IMAGE imagen con dependencias de conversion de modelos
#   PYTHON_IMAGE    base de la imagen converter     (def. python:3.12-slim)
#   REGISTRY        registro local si PUSH=1     (def. localhost:5000)
set -euo pipefail

REPO_URL="${REPO_URL:-https://github.com/NVIDIA/NeMo-Speech.cpp.git}"
REF="${REF:-main}"
BUILD_DIR="${BUILD_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/nemo-speech-cpp}"
IMAGE="${IMAGE:-magpie-tts:latest}"
BUILDER_IMAGE="${BUILDER_IMAGE:-magpie-tts-builder:latest}"
CONVERTER_IMAGE="${CONVERTER_IMAGE:-magpie-tts-converter:latest}"
PYTHON_IMAGE="${PYTHON_IMAGE:-python:3.12-slim}"
CUDA_VERSION="${CUDA_VERSION:-13.0.3}"
UBUNTU_VERSION="${UBUNTU_VERSION:-24.04}"
CUDA_ARCH="${CUDA_ARCH:-120}"       # RTX PRO 6000 Blackwell => sm_120 (SASS nativo)
REGISTRY="${REGISTRY:-localhost:5000}"
PATCH_DIR="${PATCH_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../nemotron-asr/patches" 2>/dev/null && pwd)}"

echo ">> Clonando/cargando ${REPO_URL} (${REF}) en ${BUILD_DIR}"
mkdir -p "$(dirname "$BUILD_DIR")"
if [ ! -d "$BUILD_DIR/.git" ]; then
  git clone --branch "$REF" --depth 1 "$REPO_URL" "$BUILD_DIR"
else
  git -C "$BUILD_DIR" fetch --depth 1 origin "$REF"
  git -C "$BUILD_DIR" checkout -q FETCH_HEAD
fi
git -C "$BUILD_DIR" submodule update --init --depth 1 llama.cpp third_party/cpp-httplib
# El Dockerfile upstream instala las licencias de flashlight-text y kenlm de
# forma incondicional (aunque ENABLE_FLASHLIGHT=OFF): inicializa los submodulos
# para que existan esos LICENSE/COPYING.
git -C "$BUILD_DIR" submodule update --init --depth 1 third_party/flashlight-text third_party/kenlm

# Snapshot de parciales (issue #28): anade `transcript` a cada delta no final
# sin tocar `delta`, endpointing ni inferencia. Sin este campo un delta que no
# extiende la hipotesis anterior es indistinguible de un sufijo y el texto
# acumulado se corrompe en las reescrituras.
PARTIAL_PATCH="${PATCH_DIR}/realtime-delta-transcript.patch"
if git -C "$BUILD_DIR" apply --check "$PARTIAL_PATCH" 2>/dev/null; then
  git -C "$BUILD_DIR" apply "$PARTIAL_PATCH"
  echo ">> Aplicado ${PARTIAL_PATCH}"
elif git -C "$BUILD_DIR" apply --reverse --check "$PARTIAL_PATCH" 2>/dev/null; then
  echo ">> ${PARTIAL_PATCH} ya estaba aplicado"
else
  echo "ERROR: ${PARTIAL_PATCH} no aplica a ${REF}." >&2
  echo "El protocolo upstream cambio: actualiza el parche o fija REF." >&2
  exit 1
fi

echo ">> Base CUDA desde Docker Hub (sin nvcr.io)"
sed -i 's#nvcr.io/nvidia/cuda#nvidia/cuda#g' "$BUILD_DIR/docker/Dockerfile"

# Solo TTS + HTTP: sin gRPC/normalizacion/Flashlight/NMT/VoiceChat (menos tiempo
# de build). TTS se compila por defecto (NEMO_SPEECH_BUILD_TTS=ON).
BUILD_ARGS=(
  --build-arg "CUDA_VERSION=${CUDA_VERSION}"
  --build-arg "UBUNTU_VERSION=${UBUNTU_VERSION}"
  --build-arg "CUDA_ARCH=${CUDA_ARCH}"
  --build-arg "JOBS=$(nproc)"
  --build-arg "ENABLE_GRPC=OFF"
  --build-arg "ENABLE_NORM=OFF"
  --build-arg "ENABLE_FLASHLIGHT=OFF"
  --build-arg "ENABLE_NMT=OFF"
  --build-arg "ENABLE_S2S=OFF"
)

echo ">> Construyendo imagen runtime ${IMAGE} (puede tardar varios minutos)"
docker build -f "$BUILD_DIR/docker/Dockerfile" --target runtime \
  "${BUILD_ARGS[@]}" -t "$IMAGE" "$BUILD_DIR"

echo ">> Construyendo imagen builder ${BUILDER_IMAGE} (para descargar pesos)"
docker build -f "$BUILD_DIR/docker/Dockerfile" --target builder \
  "${BUILD_ARGS[@]}" -t "$BUILDER_IMAGE" "$BUILD_DIR"

# Imagen converter: los converters son Python puro (convert_model.py +
# conversion/), no necesitan el binario C++. Se construyen sobre una base
# Python slim para no depender del builder: un builder antiguo (sin
# convert_model.py en /work) ya no bloquea la conversion del VAD.
echo ">> Construyendo imagen converter ${CONVERTER_IMAGE} (para el VAD GGUF)"
cat > "$BUILD_DIR/docker/converter.Dockerfile" <<EOF
FROM ${PYTHON_IMAGE}
WORKDIR /work
COPY requirements.txt /work/requirements.txt
RUN python3 -m pip install --no-cache-dir -r /work/requirements.txt
COPY convert_model.py /work/convert_model.py
COPY conversion /work/conversion
EOF
docker build -f "$BUILD_DIR/docker/converter.Dockerfile" \
  -t "$CONVERTER_IMAGE" "$BUILD_DIR"

if [ "${PUSH:-0}" = "1" ]; then
  echo ">> Publicando en ${REGISTRY}/$(basename "${IMAGE%%:*}")"
  docker tag "$IMAGE" "${REGISTRY}/$(basename "${IMAGE%%:*}"):${IMAGE##*:}"
  docker push "${REGISTRY}/$(basename "${IMAGE%%:*}"):${IMAGE##*:}"
fi

echo ">> Listo: $IMAGE"
