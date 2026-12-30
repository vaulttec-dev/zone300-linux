//! Журнал подій: один JSON на рядок, з обертанням файлів. Звуку в ньому немає.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::losses::{self, Loss};

/// Скільки старих файлів тримати.
const KEEP: usize = 3;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    pub t: f64,
    #[serde(flatten)]
    pub event: Event,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    ServiceStart {
        version: String,
    },
    ServiceStop,
    Suspend,
    Resume,
    Connected {
        battery: Option<u8>,
        /// "pc" або "headset" — хто ініціював з'єднання.
        by: Option<String>,
    },
    Disconnected {
        reason: String,
        in_call: bool,
        idle_seconds: Option<u64>,
    },
    ConnectAttempt {
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    MadeDefault {
        ok: bool,
        sink_before: Option<String>,
        source_before: Option<String>,
    },
    /// Умови досліду, задані людиною; порожній текст — без позначки.
    Mark {
        text: String,
    },
    /// Мікрофон навушників зник із системи; служба повертає його.
    MicRepair,
    /// Голос надто губився, тож якісний звук разом із мікрофоном вимкнено.
    #[serde(alias = "stereo_paused")]
    StereoOff {
        loss_percent: f64,
    },
    CallStart {
        mic_before: Option<u8>,
        battery: Option<u8>,
        #[serde(default)]
        default_is_headset: bool,
        /// Якісний звук разом із мікрофоном, без режиму дзвінка.
        #[serde(default)]
        stereo: bool,
        #[serde(default)]
        noise_suppression: u8,
    },
    CallSample {
        since: f64,
        losses: Vec<Loss>,
        lost: u32,
        plc: u32,
        decode_errors: u32,
        underruns: u32,
        rssi: Option<i32>,
        mic: Option<u8>,
        scanning: bool,
    },
    CallEnd(CallEnd),
    /// Події з інших версій програми.
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CallEnd {
    /// "ended", "disconnected", "suspend" або "`service_stop`"
    pub why: String,
    pub seconds: f64,
    pub lost: u32,
    pub loss_percent: f64,
    pub rhythm_ms: Option<f64>,
    pub rhythm_share: Option<f64>,
    pub plc: u32,
    pub decode_errors: u32,
    pub underruns: u32,
    pub kernel_corrupted: u32,
    pub mic_min: Option<u8>,
    pub rssi_min: Option<i32>,
    pub scanning: bool,
}

pub fn unix_time() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

pub struct Store {
    pub dir: PathBuf,
    max_bytes: u64,
}

impl Store {
    pub fn new(dir: PathBuf, max_bytes: u64) -> io::Result<Self> {
        DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        Ok(Self { dir, max_bytes })
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join("events.jsonl")
    }

    fn old(&self, i: usize) -> PathBuf {
        self.dir.join(format!("events.{i}.jsonl"))
    }

    fn rotate(&self) -> io::Result<()> {
        for i in (1..KEEP).rev() {
            if self.old(i).exists() {
                fs::rename(self.old(i), self.old(i + 1))?;
            }
        }
        fs::rename(self.path(), self.old(1))
    }

    pub fn write(&self, event: Event) -> io::Result<()> {
        let record = Record { t: losses::round(unix_time(), 3), event };
        let line = serde_json::to_string(&record)? + "\n";
        let size = fs::metadata(self.path()).map_or(0, |m| m.len());
        if size > 0 && size + line.len() as u64 > self.max_bytes {
            self.rotate()?;
        }
        // append: служба й команда mark можуть писати одночасно.
        let mut file = OpenOptions::new().append(true).create(true).mode(0o600).open(self.path())?;
        file.write_all(line.as_bytes())
    }

    /// Рядки від найстарішого.
    pub fn lines(&self) -> Vec<String> {
        let files = (1..=KEEP).rev().map(|i| self.old(i)).chain([self.path()]);
        files
            .filter_map(|path| fs::read(path).ok())
            .flat_map(|bytes| String::from_utf8_lossy(&bytes).lines().map(str::to_owned).collect::<Vec<_>>())
            .collect()
    }

    /// Обірвані рядки після збою живлення пропускаються.
    pub fn read(&self) -> Vec<Record> {
        self.lines().iter().filter_map(|line| serde_json::from_str(line).ok()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(text: impl ToString) -> Event {
        Event::Mark { text: text.to_string() }
    }

    fn marks(store: &Store) -> Vec<String> {
        let texts = store.read().into_iter().map(|r| match r.event {
            Event::Mark { text } => text,
            other => panic!("{other:?}"),
        });
        texts.collect()
    }

    #[test]
    fn rotation_keeps_order_and_limit() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("s"), 400).unwrap();
        for i in 0..200 {
            store.write(mark(i)).unwrap();
        }
        let seen: Vec<u32> = marks(&store).iter().map(|t| t.parse().unwrap()).collect();
        assert_eq!(seen, (seen[0]..200).collect::<Vec<_>>());
        assert_eq!(fs::read_dir(&store.dir).unwrap().count(), 4);
    }

    #[test]
    fn broken_line_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into(), 5 << 20).unwrap();
        store.write(mark("a")).unwrap();
        let mut file = OpenOptions::new().append(true).open(store.path()).unwrap();
        file.write_all(b"{\"t\":1,\"eve\n").unwrap();
        store.write(mark("b")).unwrap();
        assert_eq!(marks(&store), ["a", "b"]);
    }

    #[test]
    fn reads_records_of_the_python_version() {
        let lines = [
            r#"{"t":1.5,"event":"call_sample","since":1.0,"losses":[[1.2,4644,1]],"lost":1,"plc":1,"decode_errors":2,"underruns":0,"rssi":-19,"mic":100,"scanning":false}"#,
            r#"{"t":2,"event":"call_end","why":"ended","seconds":579.0,"lost":229,"loss_percent":0.3,"rhythm_ms":null,"rhythm_share":null,"plc":237,"decode_errors":222,"underruns":18,"kernel_corrupted":2,"mic_min":100,"rssi_min":-35,"scanning":false}"#,
            r#"{"t":3,"event":"connect_attempt","ok":true}"#,
            r#"{"t":4,"event":"service_stop"}"#,
        ];
        for line in lines {
            let record: Record = serde_json::from_str(line).unwrap();
            assert!(!matches!(record.event, Event::Unknown), "{line}");
        }
        let future: Record = serde_json::from_str(r#"{"t":5,"event":"new_thing","x":1}"#).unwrap();
        assert!(matches!(future.event, Event::Unknown));
    }
}
