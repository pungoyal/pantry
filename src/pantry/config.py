"""The bot's settings, from the environment (see .env.example). Accounts keep their own in households.json."""

import os
from dataclasses import dataclass
from pathlib import Path


def _required(*names: str) -> str:
    for name in names:
        if value := os.environ.get(name, "").strip():
            return value
    raise SystemExit(f"{names[0]} is not set (see .env.example)")


@dataclass(frozen=True)
class Config:
    telegram_token: str
    admin_id: int
    whisper_model: str
    data_dir: Path
    health_hour: int
    gemini_api_key: str


def load() -> Config:
    return Config(
        telegram_token=_required("TELEGRAM_BOT_TOKEN"),
        admin_id=int(_required("TELEGRAM_ADMIN_ID")),
        whisper_model=os.environ.get("WHISPER_MODEL", "small"),
        data_dir=Path(os.environ.get("DATA_DIR", "/data")),
        health_hour=int(os.environ.get("HEALTH_CHECK_HOUR", "9")),
        gemini_api_key=_required("GEMINI_API_KEY", "GOOGLE_API_KEY"),
    )
