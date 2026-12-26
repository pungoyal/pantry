FROM rust:1.100.1-slim-trixie@sha256:ad7ede69a91f2774ba938f9beeb7971568f056854f269b7be7b27cfb4d72062e AS builder

WORKDIR /build
COPY Cargo.toml Cargo.lock ./
# Build dependencies first so code-only changes reuse compiled crates.
RUN mkdir src && printf 'fn main() {}\n' > src/main.rs && : > src/lib.rs \
 && cargo build --release --locked \
 && rm -rf src target/release/pantry* target/release/libpantry* target/release/deps/*pantry* target/release/build/pantry target/release/.fingerprint/pantry-*

COPY src ./src
RUN touch src/lib.rs src/main.rs \
 && cargo build --release --locked

FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979

# uid 1001 owns the existing /data volume
RUN apt-get update && apt-get install -y --no-install-recommends \
    tini ca-certificates tzdata \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --uid 1001 --create-home bot \
 && mkdir -p /data && chown bot:bot /data

ENV DATA_DIR=/data

COPY --from=builder --link /build/target/release/pantry /usr/local/bin/pantry

ARG REVISION=dev
LABEL org.opencontainers.image.source=https://github.com/pungoyal/pantry org.opencontainers.image.revision=$REVISION

USER bot
VOLUME /data
HEALTHCHECK --interval=1m --timeout=5s --start-period=30s \
  CMD find /tmp/heartbeat -mmin -3 | grep -q . || exit 1
ENTRYPOINT ["tini", "--"]
CMD ["pantry"]
