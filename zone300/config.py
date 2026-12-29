"""Налаштування з ~/.config/zone300/config.toml; усе має робочі значення за замовчуванням."""

import os
import re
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


def modified(path=None):
    """Час зміни файла; None, якщо його немає."""
    try:
        return (path or config_path()).stat().st_mtime_ns
    except FileNotFoundError:
        return None


def save(path=None, **values):
    """Змінює лише названі параметри; коментарі й решта файла лишаються."""
    path = path or config_path()
    try:
        text = path.read_text()
    except FileNotFoundError:
        text = ""
    for key, value in values.items():
        shown = str(value).lower() if isinstance(value, bool) else str(value)
        if isinstance(value, str):
            shown = '"' + value.replace("\\", "\\\\").replace('"', '\\"') + '"'
        line = re.compile(rf"^{re.escape(key)}[ \t]*=[^#\n]*?([ \t]*#.*)?$", re.MULTILINE)
        if line.search(text):
            text = line.sub(lambda m, new=f"{key} = {shown}": new + (m[1] or ""), text, count=1)
        else:
            text += ("\n" if text and not text.endswith("\n") else "") + f"{key} = {shown}\n"
    path.parent.mkdir(parents=True, exist_ok=True)
    draft = path.with_suffix(".new")
    try:
        draft.write_text(text)
        load(draft)  # зіпсований файл не має замінити робочий
        draft.replace(path)
    finally:
        draft.unlink(missing_ok=True)
