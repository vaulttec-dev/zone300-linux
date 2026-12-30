//! Налаштування з `~/.config/zone300/config.toml`; усе має робочі значення за замовчуванням.

use std::path::{Path, PathBuf};
use std::time::SystemTime;
use std::{env, fs, io};

use serde::Deserialize;
use toml_edit::{DocumentMut, Value, value};

use crate::mic;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// За чим шукати навушники серед спарених пристроїв.
    pub name_match: String,
    /// MAC, якщо таких навушників кілька; порожньо — знайти за назвою.
    pub address: String,
    pub autoconnect: bool,
    /// Після підключення робити навушники типовим звуком і мікрофоном.
    pub make_default: bool,
    /// Найбільша пауза між спробами підключення, с.
    pub max_interval: u32,
    /// Рівень мікрофона на початку дзвінка, %; 0 — не чіпати.
    pub mic_level: u8,
    /// Шумоподавлення мікрофона: 0 — вимкнено, 1 — легке, 2 — середнє, 3 — сильне.
    pub noise_suppression: u8,
    /// Якісний звук у навушниках, навіть коли програма ввімкнула мікрофон.
    pub music_with_mic: bool,
    /// Як часто писати замір під час дзвінка.
    pub sample_seconds: u32,
    /// Розмір одного файла журналу; зберігаються чотири.
    pub keep_mb: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            name_match: "Zone 300".into(),
            address: String::new(),
            autoconnect: true,
            make_default: true,
            max_interval: 300,
            mic_level: 100,
            noise_suppression: 0,
            music_with_mic: false,
            sample_seconds: 15,
            keep_mb: 5,
        }
    }
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    match env::var_os(var).filter(|v| !v.is_empty()) {
        Some(dir) => dir.into(),
        None => env::home_dir().unwrap_or_default().join(fallback),
    }
}

pub fn path() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("zone300/config.toml")
}

pub fn state_dir() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state").join("zone300")
}

/// Налаштування навушників до першої зміни з цієї програми.
pub fn headset_backup() -> PathBuf {
    state_dir().join("headset-backup.json")
}

impl Config {
    /// Чи потрібен у системі власний мікрофон.
    pub fn own_mic(&self) -> bool {
        self.music_with_mic || self.noise_suppression > 0
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    fn parse(text: &str) -> Result<Self, String> {
        let cfg: Self = toml_edit::de::from_str(text).map_err(|e| e.message().to_string())?;
        if cfg.mic_level > 100 {
            return Err("mic_level має бути від 0 до 100".into());
        }
        if cfg.noise_suppression >= mic::LEVELS {
            return Err(format!("noise_suppression має бути від 0 до {}", mic::LEVELS - 1));
        }
        if cfg.sample_seconds < 3 || cfg.max_interval < 30 || cfg.keep_mb < 1 {
            return Err("sample_seconds ≥ 3, max_interval ≥ 30, keep_mb ≥ 1".into());
        }
        Ok(cfg)
    }
}

pub fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Змінює один параметр; коментарі й решта файла лишаються.
pub fn save(path: &Path, key: &str, new: impl Into<Value>) -> Result<(), String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut doc: DocumentMut = text.parse().map_err(|e| format!("{}: {e}", path.display()))?;
    let mut new = new.into();
    if let Some(old) = doc.get(key).and_then(|item| item.as_value()) {
        *new.decor_mut() = old.decor().clone();
    }
    doc[key] = value(new);
    let text = doc.to_string();
    Config::parse(&text)?; // зіпсований файл не має замінити робочий

    let write = || {
        fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
        let draft = path.with_extension("new");
        fs::write(&draft, &text)?;
        fs::rename(&draft, path)
    };
    write().map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_matches_defaults() {
        let example = include_str!("../config/config.toml.example");
        assert_eq!(Config::parse(example), Ok(Config::default()));
    }

    #[test]
    fn errors() {
        for bad in ["typo = 1", "mic_level = 150", "autoconnect = \"yes\"", "sample_seconds = 1"] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn save_changes_only_named_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "# моє\nautoconnect = true  # вдома\nmic_level = 90\n").unwrap();
        save(&path, "autoconnect", false).unwrap();
        save(&path, "make_default", false).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# моє\nautoconnect = false  # вдома\nmic_level = 90\nmake_default = false\n"
        );
    }

    #[test]
    fn save_creates_file_and_refuses_bad_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zone300/config.toml");
        save(&path, "mic_level", 80).unwrap();
        assert!(save(&path, "mic_level", 180).is_err());
        assert_eq!(Config::load(&path).unwrap().mic_level, 80);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }
}
