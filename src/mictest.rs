//! Перевірка мікрофона: записати кілька секунд і відразу відтворити в навушниках.
//!
//! Запис живе лише в пам'яті цієї програми. У звичайному режимі мікрофон лишається відкритим до кінця
//! відтворення: інакше навушники посеред нього перемкнулися б із режиму дзвінка в режим музики.
//! У режимі якісного звуку перемикатися нема куди, тож мікрофон закриваємо і граємо запис як музику.

use std::fs::File;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdout, Command};
use tokio::time::{sleep, timeout};

use crate::config::Config;
use crate::mic::CLIENT;
use crate::{headset, system};

pub const SECONDS: usize = 5;
const RATE: usize = 16_000; // частота голосового каналу mSBC
const BYTES_PER_SECOND: usize = RATE * 2; // один канал, 16 біт
/// Скільки навушники можуть переходити в режим дзвінка.
const START_TIMEOUT: Duration = Duration::from_secs(8);
/// Перша секунда голосового каналу завжди з помилками.
const SKIPPED: usize = BYTES_PER_SECOND;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Навушники переходять у режим дзвінка.
    Preparing,
    /// Говоріть; скільки секунд лишилося.
    Recording(usize),
    Playing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loudness {
    Silent,
    Quiet,
    Good,
    Clipped,
}

/// Гучність найгучнішої десятої частини секунди: паузи між словами не мають значення.
fn loudest(samples: &[i16]) -> f64 {
    let rms = |chunk: &[i16]| {
        let energy: f64 = chunk.iter().map(|s| f64::from(*s).powi(2)).sum();
        (energy / chunk.len() as f64).sqrt()
    };
    samples.chunks(RATE / 10).map(rms).fold(0.0, f64::max)
}

/// Підсилює тихий запис, щоб його було чути за будь-якої гучності навушників: для музики й розмов
/// вона в них окрема. Про справжню гучність голосу каже [`Loudness`].
fn audible(samples: &[i16]) -> Vec<u8> {
    const TARGET: f64 = 8000.0; // близько -12 дБ, як у музики
    const MAX_GAIN: f64 = 16.0; // більше — чути буде вже самий шум
    let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    let limit = 32_000.0 / f64::from(peak.max(1));
    let gain = (TARGET / loudest(samples).max(1.0)).min(limit).clamp(1.0, MAX_GAIN);
    samples.iter().flat_map(|s| ((f64::from(*s) * gain) as i16).to_le_bytes()).collect()
}

impl Loudness {
    fn of(samples: &[i16]) -> Self {
        let loudest = loudest(samples);
        let clipped = samples.iter().filter(|s| s.unsigned_abs() >= 32_700).count();
        match loudest {
            _ if clipped > samples.len() / 1000 => Self::Clipped,
            x if x < 60.0 => Self::Silent,  // близько -55 дБ
            x if x < 1000.0 => Self::Quiet, // близько -30 дБ
            _ => Self::Good,
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Self::Silent => "мікрофон мовчить: опустіть його й перевірте, чи не вимкнено звук",
            Self::Quiet => "вас чути, але тихо",
            Self::Good => "гучність добра",
            Self::Clipped => "надто гучно, звук спотворюється",
        }
    }
}

fn sound(program: &str, device: &str) -> Command {
    let mut command = Command::new(program);
    command
        .args(["--raw", "--format=s16le", "--rate=16000", "--channels=1", "--latency-msec=60"])
        .args([format!("--client-name={CLIENT}"), format!("--device={device}")])
        .arg("--stream-name=Перевірка мікрофона")
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}

async fn record(mic: &mut ChildStdout, progress: &impl Fn(Step)) -> Result<Vec<u8>, String> {
    let ended = |e: std::io::Error| format!("запис обірвався: {e}");
    let mut skipped = vec![0; SKIPPED];
    timeout(START_TIMEOUT, mic.read_exact(&mut skipped))
        .await
        .map_err(|_| "мікрофон не відповідає".to_string())?
        .map_err(ended)?;
    let mut voice = vec![0; BYTES_PER_SECOND * SECONDS];
    for (i, second) in voice.chunks_mut(BYTES_PER_SECOND).enumerate() {
        progress(Step::Recording(SECONDS - i));
        timeout(Duration::from_secs(3), mic.read_exact(second))
            .await
            .map_err(|_| "мікрофон замовк посеред запису".to_string())?
            .map_err(ended)?;
    }
    Ok(voice)
}

async fn play(sink: &str, voice: &[u8]) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("не вдалося відтворити запис: {e}");
    let mut player = sound("pacat", sink).arg("--playback").stdin(Stdio::piped()).spawn().map_err(failed)?;
    let mut input = player.stdin.take().ok_or("не вдалося відтворити запис")?;
    let playing = async {
        input.write_all(voice).await?;
        input.shutdown().await?;
        drop(input);
        player.wait().await
    };
    let limit = Duration::from_secs(SECONDS as u64 + 5);
    let status = timeout(limit, playing).await.map_err(|_| "відтворення зависло")?.map_err(failed)?;
    if status.success() { Ok(()) } else { Err("не вдалося відтворити запис".into()) }
}

/// Перевірка на навушниках із цією адресою.
pub async fn run_on(address: &str, cfg: &Config, progress: impl Fn(Step)) -> Result<Loudness, String> {
    progress(Step::Preparing);
    // Щойно змінені налаштування мікрофона служба застосовує за кілька секунд.
    for _ in 0..60 {
        if system::mic_matches(address, cfg).await {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    let missing = "навушників немає серед звукових пристроїв";
    let source = system::mic_source(address).await.ok_or(missing)?;
    let sink = system::speaker_sink(address).await.ok_or(missing)?;
    // Голос губиться саме тоді, коли в навушниках щось грає. Тиша — теж звук, а запису не заважає.
    let silence =
        cfg.music_with_mic.then(|| File::open("/dev/zero")).transpose().map_err(|e| e.to_string())?;
    let silence = silence.map(|zero| sound("pacat", &sink).arg("--playback").stdin(zero).spawn());
    let loudness = run(&source, &sink, cfg.music_with_mic.then_some(address), progress).await?;
    drop(silence);
    call_ended(address).await; // до того часу це виглядало б як справжній дзвінок
    Ok(loudness)
}

/// Навушники закривають голосовий канал не відразу.
async fn call_ended(address: &str) {
    for _ in 0..80 {
        if !headset::in_call(address) {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
}

/// `release` — адреса навушників, які мають закрити мікрофон перед відтворенням.
async fn run(
    source: &str,
    sink: &str,
    release: Option<&str>,
    progress: impl Fn(Step),
) -> Result<Loudness, String> {
    let mut recorder = sound("parec", source)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("не вдалося відкрити мікрофон: {e}"))?;
    let mut mic = recorder.stdout.take().ok_or("не вдалося відкрити мікрофон")?;
    let voice = record(&mut mic, &progress).await?;
    let samples: Vec<i16> = voice.as_chunks().0.iter().map(|b| i16::from_le_bytes(*b)).collect();
    let voice = audible(&samples);
    progress(Step::Playing);
    if let Some(address) = release {
        drop((mic, recorder));
        call_ended(address).await;
        sleep(Duration::from_millis(500)).await; // навушники ще повертаються до музики
        play(sink, &voice).await?;
        return Ok(Loudness::of(&samples));
    }
    let mut unused = [0; 4096];
    tokio::select! {
        result = async { sleep(Duration::from_millis(300)).await; play(sink, &voice).await } => result?,
        // Те, що чути під час відтворення, відкидаємо.
        () = async { while mic.read(&mut unused).await.is_ok_and(|n| n > 0) {} } => {
            return Err("мікрофон від'єднався під час відтворення".into());
        }
    }
    Ok(Loudness::of(&samples))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Синусоїда заданої гучності в другій половині запису, у першій — тиша.
    fn tone(peak: f64) -> Vec<i16> {
        let wave = (0..RATE).map(|i| (peak * (i as f64 * 0.17).sin()).clamp(-32_768.0, 32_767.0) as i16);
        vec![0; RATE].into_iter().chain(wave).collect()
    }

    #[test]
    fn judges_loudness() {
        for (peak, expected) in [
            (0.0, Loudness::Silent),
            (30.0, Loudness::Silent),
            (500.0, Loudness::Quiet),
            (8000.0, Loudness::Good),
            (60_000.0, Loudness::Clipped),
        ] {
            assert_eq!(Loudness::of(&tone(peak)), expected, "{peak}");
        }
    }

    #[test]
    fn quiet_recording_is_amplified() {
        let peak = |peak: f64| {
            let bytes = audible(&tone(peak));
            bytes.as_chunks().0.iter().map(|b| i16::from_le_bytes(*b).unsigned_abs()).max().unwrap()
        };
        assert!((11_000..11_600).contains(&peak(1000.0)), "тихий голос стає нормальним");
        assert!((1500..=1600).contains(&peak(100.0)), "шум не роздуваємо без меж");
        assert!((19_990..=20_000).contains(&peak(20_000.0)), "гучне не чіпаємо");
    }

    /// Замість навушників — тимчасовий віртуальний пристрій, у якому весь час звучить тон.
    #[tokio::test]
    #[ignore = "потрібен запущений PipeWire: cargo test -- --ignored"]
    async fn records_and_plays_back() {
        const SINK: &str = "zone300_test";
        let pactl = async |args: &[&str]| {
            let output = Command::new("pactl").args(args).output().await.unwrap();
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        let module = pactl(&["load-module", "module-null-sink", &format!("sink_name={SINK}")]).await;
        let mut player = sound("pacat", SINK).arg("--playback").stdin(Stdio::piped()).spawn().unwrap();
        let mut input = player.stdin.take().unwrap();
        tokio::spawn(async move {
            let bytes: Vec<u8> = tone(8000.0)[RATE..].iter().flat_map(|s| s.to_le_bytes()).collect();
            while input.write_all(&bytes).await.is_ok() {}
        });
        let steps = std::sync::Mutex::new(vec![]);
        let result =
            run(&format!("{SINK}.monitor"), SINK, None, |step| steps.lock().unwrap().push(step)).await;
        pactl(&["unload-module", &module]).await;
        assert_eq!(result, Ok(Loudness::Good));
        let expected: Vec<_> = (1..=SECONDS).rev().map(Step::Recording).chain([Step::Playing]).collect();
        assert_eq!(*steps.lock().unwrap(), expected);
    }
}
