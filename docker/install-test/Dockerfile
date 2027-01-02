# Clean-container installation smoke test (issue #53).
#
# Builds the real CLI binary inside the target Ubuntu release so the installed
# smoke test checks the same glibc/runtime baseline as clean user machines.
ARG UBUNTU_VERSION=24.04
FROM ubuntu:${UBUNTU_VERSION}

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update -qq && apt-get install -y --no-install-recommends \
        ca-certificates curl git build-essential pkg-config cmake \
        libasound2-dev espeak-ng libssl-dev libclang-dev libgomp1 python3 \
    && rm -rf /var/lib/apt/lists/*

ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:$PATH \
    CARGO_TARGET_DIR=/tmp/seneschal-target
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --profile minimal --default-toolchain stable \
    && rustup --version

WORKDIR /src
COPY . .

# control exercises the health/history/input path; openai-tts lets the mock
# turn synthesize into the null audio output without downloading ONNX models.
RUN cargo build --release --locked --bin seneschal \
        --features control,openai-tts,eot-smart-turn

RUN SENESCHAL_BIN=/tmp/seneschal-target/release/seneschal \
        bash scripts/install-smoke.sh
