"""Налаштування з ~/.config/zone300/config.toml; усе має робочі значення за замовчуванням."""

import os
import tomllib
from dataclasses import dataclass, fields
from pathlib import Path


def _xdg(var, fallback):
    return Path(os.environ.get(var) or Path.home() / fallback)


def config_path():
    return _xdg("XDG_CONFIG_HOME", ".config") / "zone300" / "config.toml"


def state_dir():
    return _xdg("XDG_STATE_HOME", ".local/state") / "zone300"


@dataclass
class Config:
    name_match: str = "Zone 300"  # за чим шукати навушники серед спарених пристроїв
    address: str = ""  # MAC, якщо таких навушників кілька; порожньо — знайти за назвою
    autoconnect: bool = True
    make_default: bool = True  # після підключення робити навушники типовим звуком і мікрофоном
    max_interval: int = 300  # найбільша пауза між спробами підключення, с
    mic_level: int = 100  # рівень мікрофона на початку дзвінка, %; 0 — не чіпати
    sample_seconds: int = 15  # як часто писати замір під час дзвінка
    keep_mb: int = 5  # розмір одного файла журналу; зберігаються чотири


def load(path=None):
    path = path or config_path()
    try:
        raw = tomllib.loads(path.read_text())
    except FileNotFoundError:
        return Config()
    known = {f.name: f.type for f in fields(Config)}
    unknown = set(raw) - set(known)
    if unknown:
        raise ValueError(f"{path}: невідомі параметри: {', '.join(sorted(unknown))}")
    cfg = Config(**raw)
    for f in fields(Config):
        if type(getattr(cfg, f.name)) is not type(f.default):
            raise ValueError(f"{path}: {f.name} має бути типу {type(f.default).__name__}")
    if not 0 <= cfg.mic_level <= 100:
        raise ValueError(f"{path}: mic_level має бути від 0 до 100")
    if cfg.sample_seconds < 3 or cfg.max_interval < 30 or cfg.keep_mb < 1:
        raise ValueError(f"{path}: sample_seconds ≥ 3, max_interval ≥ 30, keep_mb ≥ 1")
    return cfg
