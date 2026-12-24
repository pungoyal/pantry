FROM rust:1.100-slim-trixie AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    cmake clang libclang-dev g++ make curl ca-certificates \
 && rm -rf /var/lib/apt/lists/*

ARG WHISPER_MODEL=small
ARG WHISPER_VAD_MODEL=ggml-silero-v6.2.0.bin
RUN mkdir -p /opt/whisper \
 && curl -fsSL -o "/opt/whisper/ggml-${WHISPER_MODEL}-q8_0.bin" \
      "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-${WHISPER_MODEL}-q8_0.bin" \
 && curl -fsSL -o "/opt/whisper/${WHISPER_VAD_MODEL}" \
      "https://huggingface.co/ggml-org/whisper-vad/resolve/main/${WHISPER_VAD_MODEL}" \
 && chmod -R a+rX /opt/whisper

WORKDIR /build
COPY Cargo.toml Cargo.lock ./
# Build portable ggml codegen: GitHub ARM64 runners expose newer ISA extensions than Oracle Cloud hosts.
ENV GGML_NATIVE=OFF
# Build dependencies first so code-only changes reuse compiled crates (including whisper.cpp).
RUN mkdir src && printf 'fn main() {}\n' > src/main.rs && : > src/lib.rs \
 && cargo build --release --locked --features whisper \
 && rm -rf src target/release/pantry* target/release/libpantry* target/release/deps/*pantry* target/release/build/pantry target/release/.fingerprint/pantry-*

COPY src ./src
RUN touch src/lib.rs src/main.rs \
 && cargo build --release --locked --features whisper

FROM debian:trixie-slim

# uid 1001 owns the existing /data volume
RUN apt-get update && apt-get install -y --no-install-recommends \
    tini ca-certificates tzdata ffmpeg \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --uid 1001 --create-home bot \
 && mkdir -p /data && chown bot:bot /data

ARG WHISPER_MODEL=small
ENV DATA_DIR=/data WHISPER_MODEL=${WHISPER_MODEL} WHISPER_DIR=/opt/whisper

COPY --from=builder --link /opt/whisper /opt/whisper
COPY --from=builder --link /build/target/release/pantry /usr/local/bin/pantry

# Verify ffmpeg + Whisper + Silero VAD work end-to-end in the runtime image.
RUN ffmpeg -nostdin -hide_banner -loglevel error -f lavfi -i anullsrc=r=16000:cl=mono -t 1 -c:a pcm_s16le /tmp/silence.wav \
 && out="$(pantry transcribe /tmp/silence.wav)" \
 && test -z "$out" \
 && rm -f /tmp/silence.wav

ARG REVISION=dev
LABEL org.opencontainers.image.source=https://github.com/pungoyal/pantry org.opencontainers.image.revision=$REVISION

USER bot
VOLUME /data
HEALTHCHECK --interval=1m --timeout=5s --start-period=2m \
  CMD find /tmp/heartbeat -mmin -3 | grep -q . || exit 1
ENTRYPOINT ["tini", "--"]
CMD ["pantry"]
