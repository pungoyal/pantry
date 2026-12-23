FROM python:3.13-slim-trixie

# uid 1001 owns the existing /data volume
RUN apt-get update && apt-get install -y --no-install-recommends tini && rm -rf /var/lib/apt/lists/* \
 && useradd --uid 1001 --create-home bot

WORKDIR /app
COPY pyproject.toml uv.lock ./
ENV UV_COMPILE_BYTECODE=1 UV_NO_CACHE=1 UV_PYTHON_DOWNLOADS=never PATH=/app/.venv/bin:$PATH
RUN --mount=from=ghcr.io/astral-sh/uv:0.14.0@sha256:63f073253f2826c7776cfd6072c08003422c4ada0ed87c7edc734ad2358f2c7f,source=/uv,target=/bin/uv \
    uv sync --locked --no-dev --extra runtime

ARG WHISPER_MODEL=small
ENV HF_HOME=/opt/hf PYTHONUNBUFFERED=1 DATA_DIR=/data
RUN python -c "import os, tempfile, wave; from faster_whisper import WhisperModel; m = WhisperModel('${WHISPER_MODEL}', device='cpu', compute_type='int8'); d = tempfile.TemporaryDirectory(); wav = os.path.join(d.name, 's.wav'); w = wave.open(wav, 'wb'); w.setnchannels(1); w.setsampwidth(2); w.setframerate(16000); w.writeframes(b'\x00' * 32000); w.close(); list(m.transcribe(wav, language='en', beam_size=5, vad_filter=True)[0]); d.cleanup()" \
 && chmod -R a+rX /opt/hf
ENV HF_HUB_OFFLINE=1
RUN mkdir -p /data && chown bot:bot /data

# Code last: a code change rebuilds without refetching dependencies or the model.
COPY --link src ./src
ENV PYTHONPATH=/app/src
ARG REVISION=dev
LABEL org.opencontainers.image.source=https://github.com/pungoyal/pantry org.opencontainers.image.revision=$REVISION

USER bot
VOLUME /data
HEALTHCHECK --interval=1m --timeout=5s --start-period=2m \
  CMD find /tmp/heartbeat -mmin -3 | grep -q . || exit 1
ENTRYPOINT ["tini", "--"]
CMD ["python", "-m", "pantry"]
