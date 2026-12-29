//! Налаштування, що зберігаються в самих навушниках.
//!
//! Викликати можна лише те, що є в [`allowed`]: у тих самих можливостей протоколу поруч лежать
//! скидання до заводських налаштувань і оновлення прошивки (docs/protocol.md).

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::path::PathBuf;

use clap::ValueEnum;
use serde_json::json;

use crate::centurion::{self, Link};
use crate::{hci, store};

type Feature = u16;
const ROOT: Feature = 0x0000;
const BATTERY: Feature = 0x0104;
const SLEEP: Feature = 0x0108;
const EQUALIZER: Feature = 0x0201;
const AUDIO: Feature = 0x0500;
const HOSTS: Feature = 0x0501;
const MISC: Feature = 0x0502;

/// Хвилини, 0 — ніколи; як у Logi Tune.
pub const SLEEP_CHOICES: [u8; 9] = [5, 10, 15, 30, 60, 120, 180, 240, 0];
pub const SIDETONE_MAX: u8 = 10;
pub const BANDS: usize = 5;
const PING: u8 = 0x5A;

#[derive(Debug)]
pub enum Error {
    /// Триває дзвінок, навушники чіпати не можна.
    Busy,
    /// Людина задала неможливе значення.
    Invalid(String),
    Link(centurion::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Busy => f.write_str("триває дзвінок, налаштування навушників доступні після нього"),
            Self::Invalid(text) => f.write_str(text),
            Self::Link(e) => e.fmt(f),
        }
    }
}

impl From<centurion::Error> for Error {
    fn from(e: centurion::Error) -> Self {
        Self::Link(e)
    }
}

fn protocol(text: impl Into<String>) -> Error {
    Error::Link(centurion::Error::Protocol(text.into()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum Setting {
    Sleep,
    Sidetone,
    Voice,
    RotateMute,
    Equalizer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value {
    Number(u8),
    Flag(bool),
    /// Смуги еквалайзера від -100 до 100.
    Bands([i8; BANDS]),
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Number(n) => n.fmt(f),
            Self::Flag(on) => f.write_str(if *on { "увімкнено" } else { "вимкнено" }),
            Self::Bands(bands) => f.write_str(&bands.map(|b| b.to_string()).join(" ")),
        }
    }
}

struct Call {
    feature: Feature,
    get: u8,
    set: u8,
    /// Довжина відповіді; інша означає невідомий формат, тоді не пишемо.
    size: usize,
}

impl Setting {
    pub const ALL: [Self; 5] = [Self::Sleep, Self::Sidetone, Self::Voice, Self::RotateMute, Self::Equalizer];

    pub fn title(self) -> &'static str {
        match self {
            Self::Sleep => "Вимикатися без звуку через",
            Self::Sidetone => "Свій голос у навушниках",
            Self::Voice => "Голосові підказки",
            Self::RotateMute => "Вимикати мікрофон поворотом",
            Self::Equalizer => "Еквалайзер",
        }
    }

    pub fn key(self) -> String {
        self.to_possible_value().map(|v| v.get_name().to_owned()).unwrap_or_default()
    }

    const fn call(self) -> Call {
        let (feature, get, set, size) = match self {
            Self::Sleep => (SLEEP, 0, 1, 1),
            Self::Sidetone => (AUDIO, 2, 3, 1),
            Self::Voice => (MISC, 2, 3, 1),
            Self::RotateMute => (MISC, 5, 6, 1),
            Self::Equalizer => (EQUALIZER, 0, 1, 1 + BANDS),
        };
        Call { feature, get, set, size }
    }

    fn decode(self, raw: &[u8]) -> Value {
        match self {
            Self::Sleep => Value::Number(raw[0]),
            Self::Sidetone => Value::Number(raw[0] & 0x0F),
            Self::Voice | Self::RotateMute => Value::Flag(raw[0] != 0),
            Self::Equalizer => Value::Bands(std::array::from_fn(|i| {
                (f32::from(raw[i + 1].cast_signed()) * 100.0 / 127.0).round() as i8
            })),
        }
    }

    /// `before` — байти, які зараз лежать у навушниках.
    fn encode(self, value: Value, before: &[u8]) -> Result<Vec<u8>, Error> {
        match (self, value) {
            (Self::Sleep, Value::Number(n)) if SLEEP_CHOICES.contains(&n) => Ok(vec![n]),
            (Self::Sleep, _) => Err(Error::Invalid(format!("таймер сну: одне з {SLEEP_CHOICES:?}, хвилин"))),
            (Self::Sidetone, Value::Number(n)) if n <= SIDETONE_MAX => Ok(vec![n]),
            (Self::Sidetone, _) => Err(Error::Invalid(format!("власний голос: від 0 до {SIDETONE_MAX}"))),
            (Self::Voice | Self::RotateMute, Value::Flag(on)) => Ok(vec![u8::from(on)]),
            (Self::Voice | Self::RotateMute, _) => Err(Error::Invalid("очікую on або off".into())),
            // Перший байт — номер пресета у навушниках; Logi Tune передає його разом зі смугами.
            (Self::Equalizer, Value::Bands(bands)) if bands.iter().all(|b| (-100..=100).contains(b)) => {
                let bands = bands.map(|b| ((f32::from(b) * 127.0 / 100.0).round() as i8).cast_unsigned());
                Ok([&before[..1], &bands].concat())
            }
            (Self::Equalizer, _) => Err(Error::Invalid(format!("еквалайзер: {BANDS} чисел від -100 до 100"))),
        }
    }

    /// Значення з командного рядка.
    pub fn parse(self, words: &[String]) -> Result<Value, Error> {
        let wrong = || Error::Invalid(format!("{}: не розумію «{}»", self.title(), words.join(" ")));
        match (self, words) {
            (Self::Voice | Self::RotateMute, [word]) => match word.as_str() {
                "on" => Ok(Value::Flag(true)),
                "off" => Ok(Value::Flag(false)),
                _ => Err(Error::Invalid("очікую on або off".into())),
            },
            (Self::Sleep | Self::Sidetone, [word]) => word.parse().map(Value::Number).map_err(|_| wrong()),
            (Self::Equalizer, words) => {
                let bands: Vec<i8> = words.iter().map_while(|w| w.parse().ok()).collect();
                bands
                    .try_into()
                    .map(Value::Bands)
                    .map_err(|_| Error::Invalid(format!("еквалайзер: {BANDS} чисел від -100 до 100")))
            }
            _ => Err(wrong()),
        }
    }
}

fn is_write(feature: Feature, function: u8) -> bool {
    Setting::ALL.iter().map(|s| s.call()).any(|c| (c.feature, c.set) == (feature, function))
}

fn allowed(feature: Feature, function: u8) -> bool {
    matches!((feature, function), (ROOT, 0 | 1) | (BATTERY | HOSTS, 0))
        || Setting::ALL
            .iter()
            .map(|s| s.call())
            .any(|c| c.feature == feature && [c.get, c.set].contains(&function))
}

/// Усе, що вдалося прочитати. Непідтримуване просто відсутнє.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Values {
    pub settings: BTreeMap<Setting, Value>,
    pub battery: Option<u8>,
    /// Скільки пристроїв підключено до навушників одночасно.
    pub hosts: Option<u8>,
}

pub fn in_call(address: &str) -> bool {
    hci::links(0).is_ok_and(|links| links.iter().any(|l| l.address == address && l.is_voice()))
}

/// Коротке з'єднання з навушниками: відкрити, прочитати чи записати, закрити.
pub struct Headset {
    link: Link,
    indexes: HashMap<Feature, u8>,
    backup: PathBuf,
}

impl Headset {
    pub fn open(address: &str, backup: PathBuf) -> Result<Self, Error> {
        if in_call(address) {
            return Err(Error::Busy);
        }
        Self::with_link(Link::open(address)?, backup)
    }

    fn with_link(link: Link, backup: PathBuf) -> Result<Self, Error> {
        let mut headset = Self { link, indexes: HashMap::from([(ROOT, 0)]), backup };
        // Перевірка зв'язку: версія протоколу з двох байтів і той самий байт, що ми надіслали.
        if headset.call(ROOT, 1, &[PING])?.get(2) != Some(&PING) {
            return Err(protocol("навушники відповіли не за протоколом"));
        }
        Ok(headset)
    }

    fn call(&mut self, feature: Feature, function: u8, params: &[u8]) -> Result<Vec<u8>, Error> {
        assert!(allowed(feature, function), "виклик {feature:#06x}/{function} заборонено");
        assert!(
            !params.is_empty() || !is_write(feature, function),
            "запис без параметрів псує налаштування навушників"
        );
        let index = self.index(feature)?;
        Ok(self.link.call(index, function, params)?)
    }

    /// Індекс можливості у кожної моделі свій, тому питаємо його в навушників.
    fn index(&mut self, feature: Feature) -> Result<u8, Error> {
        if let Some(index) = self.indexes.get(&feature) {
            return Ok(*index);
        }
        let reply = self.link.call(0, 0, &feature.to_be_bytes())?;
        match reply.first() {
            None | Some(0) => Err(protocol("навушники цього не підтримують")),
            Some(index) => {
                self.indexes.insert(feature, *index);
                Ok(*index)
            }
        }
    }

    fn raw(&mut self, setting: Setting) -> Result<Vec<u8>, Error> {
        let call = setting.call();
        let raw = self.call(call.feature, call.get, &[])?;
        if raw.len() == call.size {
            Ok(raw)
        } else {
            Err(protocol(format!("{}: невідомий формат {raw:02x?}", setting.title())))
        }
    }

    pub fn read(&mut self) -> Values {
        let raws: Vec<_> = Setting::ALL.into_iter().filter_map(|s| Some((s, self.raw(s).ok()?))).collect();
        self.save_backup(&raws);
        let mut first = |feature| self.call(feature, 0, &[]).ok()?.first().copied();
        Values {
            battery: first(BATTERY),
            hosts: first(HOSTS),
            settings: raws.iter().map(|(s, raw)| (*s, s.decode(raw))).collect(),
        }
    }

    /// Перші прочитані значення лишаються назавжди — до них можна повернутися.
    fn save_backup(&self, raws: &[(Setting, Vec<u8>)]) {
        if self.backup.exists() || raws.is_empty() {
            return;
        }
        let mut saved = json!({ "t": store::unix_time() });
        for (setting, raw) in raws {
            saved[setting.key()] = raw.iter().map(|b| format!("{b:02x}")).collect::<String>().into();
        }
        let dir = self.backup.parent().map_or(Ok(()), fs::create_dir_all);
        if let Err(e) = dir.and_then(|()| fs::write(&self.backup, format!("{saved}\n"))) {
            eprintln!("не вдалося зберегти початкові налаштування: {e}");
        }
    }

    /// Записує й перечитує. Повертає значення, яке справді лежить у навушниках.
    pub fn write(&mut self, setting: Setting, value: Value) -> Result<Value, Error> {
        if !self.backup.exists() {
            self.read();
        }
        let before = self.raw(setting)?;
        let wanted = setting.encode(value, &before)?;
        if wanted == before {
            return Ok(setting.decode(&before));
        }
        let call = setting.call();
        self.call(call.feature, call.set, &wanted)?;
        let after = setting.decode(&self.raw(setting)?);
        if after == setting.decode(&wanted) {
            Ok(after)
        } else {
            Err(protocol(format!("{}: навушники не прийняли значення", setting.title())))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read, Write};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;
    use crate::centurion::{Channel, pack, unpack};

    const INDEXES: [(Feature, u8); 6] =
        [(BATTERY, 4), (SLEEP, 5), (EQUALIZER, 7), (AUDIO, 9), (HOSTS, 10), (MISC, 11)];

    #[derive(Default)]
    struct Memory {
        values: HashMap<(Feature, u8), Vec<u8>>,
        writes: Vec<(Feature, u8, Vec<u8>)>,
        ignore_writes: bool,
        out: Vec<u8>,
    }

    /// Відповідає на кадри так, як описано в docs/protocol.md; ріже відповіді на шматки
    /// й вставляє перед кожною події.
    #[derive(Clone)]
    struct Fake(Arc<Mutex<Memory>>);

    impl Fake {
        fn new() -> Self {
            let values = HashMap::from([
                ((SLEEP, 0), vec![30]),
                ((EQUALIZER, 0), vec![3, 0, 0, 127, 0, 0x81]),
                ((AUDIO, 2), vec![5]),
                ((MISC, 2), vec![1]),
                ((BATTERY, 0), vec![80, 80, 0]),
                ((HOSTS, 0), vec![2]),
            ]);
            Self(Arc::new(Mutex::new(Memory { values, ..Memory::default() })))
        }

        fn open(&self) -> (Headset, tempfile::TempDir) {
            let dir = tempfile::tempdir().unwrap();
            let link = Link::new(Box::new(self.clone()));
            (Headset::with_link(link, dir.path().join("backup.json")).unwrap(), dir)
        }

        fn writes(&self) -> Vec<(Feature, u8, Vec<u8>)> {
            self.0.lock().unwrap().writes.clone()
        }
    }

    impl Write for Fake {
        fn write(&mut self, frame: &[u8]) -> io::Result<usize> {
            let mut memory = self.0.lock().unwrap();
            let message = unpack(&mut frame.to_vec()).remove(0);
            let (index, call, params) = (message[1], message[2], &message[3..]);
            let function = call >> 4;
            let feature = INDEXES.iter().find(|(_, i)| *i == index).map(|(f, _)| *f);
            let reply = match feature {
                None if function == 1 => Some(vec![1, 32, params[0]]),
                None => {
                    let wanted = u16::from_be_bytes([params[0], params[1]]);
                    let found = INDEXES.iter().find(|(f, _)| *f == wanted).map_or(0, |(_, i)| *i);
                    Some(vec![found, 0, 1])
                }
                Some(f) if is_write(f, function) => {
                    memory.writes.push((f, function, params.to_vec()));
                    if !memory.ignore_writes {
                        memory.values.insert((f, function - 1), params.to_vec());
                    }
                    Some(vec![])
                }
                Some(f) => memory.values.get(&(f, function)).cloned(),
            };
            let answer = match reply {
                Some(reply) => [&[0, index, call][..], &reply].concat(),
                None => vec![0, 0xFF, index, call, 2],
            };
            memory.out.extend(pack(&[0, 5, 0, 60]));
            memory.out.extend(pack(&answer));
            Ok(frame.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Read for Fake {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let mut memory = self.0.lock().unwrap();
            let n = memory.out.len().min(3);
            if n == 0 {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            buffer[..n].copy_from_slice(&memory.out[..n]);
            memory.out.drain(..n);
            Ok(n)
        }
    }

    impl Channel for Fake {
        fn set_read_timeout(&mut self, _timeout: Duration) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn reads_everything_supported() {
        let fake = Fake::new();
        let (mut headset, _dir) = fake.open();
        let expected = Values {
            settings: BTreeMap::from([
                (Setting::Sleep, Value::Number(30)),
                (Setting::Sidetone, Value::Number(5)),
                (Setting::Voice, Value::Flag(true)),
                (Setting::Equalizer, Value::Bands([0, 0, 100, 0, -100])),
            ]),
            battery: Some(80),
            hosts: Some(2),
        };
        assert_eq!(headset.read(), expected);
        assert_eq!(fake.writes(), []);
    }

    #[test]
    fn write_sends_all_params_and_keeps_preset() {
        let fake = Fake::new();
        let (mut headset, _dir) = fake.open();
        let bands = Value::Bands([100, 0, 0, 0, -50]);
        for _ in 0..2 {
            // те саме значення вдруге не пишемо
            assert_eq!(headset.write(Setting::Sleep, Value::Number(60)).unwrap(), Value::Number(60));
            assert_eq!(headset.write(Setting::Equalizer, bands).unwrap(), bands);
        }
        let expected = [(SLEEP, 1, vec![60]), (EQUALIZER, 1, vec![3, 127, 0, 0, 0, 0xC0])];
        assert_eq!(fake.writes(), expected);
    }

    #[test]
    fn unaccepted_value_is_an_error() {
        let fake = Fake::new();
        fake.0.lock().unwrap().ignore_writes = true;
        let (mut headset, _dir) = fake.open();
        assert!(matches!(headset.write(Setting::Sleep, Value::Number(60)), Err(Error::Link(_))));
    }

    #[test]
    fn unknown_format_or_feature_is_not_written() {
        let fake = Fake::new();
        fake.0.lock().unwrap().values.insert((SLEEP, 0), vec![0; 6]);
        let (mut headset, _dir) = fake.open();
        assert!(headset.write(Setting::Sleep, Value::Number(60)).is_err());
        assert!(headset.write(Setting::RotateMute, Value::Flag(true)).is_err());
        assert_eq!(fake.writes(), []);
    }

    #[test]
    fn wrong_values() {
        let fake = Fake::new();
        let (mut headset, _dir) = fake.open();
        for (setting, value) in [
            (Setting::Sleep, Value::Number(7)),
            (Setting::Sidetone, Value::Number(11)),
            (Setting::Voice, Value::Number(1)),
            (Setting::Equalizer, Value::Bands([101, 0, 0, 0, 0])),
        ] {
            assert!(matches!(headset.write(setting, value), Err(Error::Invalid(_))), "{setting:?}");
        }
        assert_eq!(fake.writes(), []);
    }

    #[test]
    fn dangerous_calls_are_not_allowed() {
        // скидання до заводських, перейменування, видалення пристроїв зі списку, оновлення прошивки
        let dangerous = [
            (0x0100, 4),
            (MISC, 4),
            (MISC, 12),
            (0x0101, 1),
            (HOSTS, 11),
            (HOSTS, 8),
            (0x010A, 0),
            (0x00D1, 1),
        ];
        for (feature, function) in dangerous {
            assert!(!allowed(feature, function), "{feature:#06x}/{function}");
        }
        let writes: usize = (0..=0x0FFF)
            .flat_map(|feature| (0..16).map(move |function| (feature, function)))
            .filter(|(feature, function)| is_write(*feature, *function))
            .count();
        assert_eq!(writes, Setting::ALL.len());
    }

    #[test]
    #[should_panic(expected = "без параметрів")]
    fn empty_write_is_refused() {
        let (mut headset, _dir) = Fake::new().open();
        let _ = headset.call(EQUALIZER, 1, &[]);
    }

    #[test]
    fn backup_keeps_first_values() {
        let (mut headset, dir) = Fake::new().open();
        headset.write(Setting::Sleep, Value::Number(60)).unwrap();
        headset.read();
        let saved = fs::read_to_string(dir.path().join("backup.json")).unwrap();
        assert!(saved.contains(r#""sleep":"1e""#), "{saved}");
    }

    #[test]
    fn command_line_values() {
        let parse = |s: Setting, text: &str| s.parse(&text.split(' ').map(String::from).collect::<Vec<_>>());
        assert_eq!(parse(Setting::Voice, "off").unwrap(), Value::Flag(false));
        assert_eq!(parse(Setting::Equalizer, "10 0 0 0 -5").unwrap(), Value::Bands([10, 0, 0, 0, -5]));
        for (setting, text) in [
            (Setting::Sleep, "довго"),
            (Setting::Voice, "1"),
            (Setting::Equalizer, "1 2 3"),
            (Setting::Sleep, "5 5"),
        ] {
            assert!(parse(setting, text).is_err(), "{text}");
        }
    }
}
