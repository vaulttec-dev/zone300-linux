//! Власний мікрофон «Zone 300» у системі: голос навушників після шумоподавлення.
//!
//! Програми записують із нього, як зі звичайного мікрофона. Навушники вмикаємо, лише поки хтось слухає.

mod clean;
mod ring;
mod voice;

use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use pw::stream::StreamFlags;
use tokio::sync::mpsc::UnboundedSender;

pub use self::clean::LEVELS;
use self::clean::{BLOCK, Cleaner, Upsampler};
use self::ring::Ring;
use self::voice::{Concealer, Decoder, Frames};
use crate::losses::Loss;
use crate::store::unix_time;
use crate::system;

/// Ім'я мікрофона в `PipeWire`.
pub const SOURCE: &str = "zone300_mic";
const RATE: u32 = 48_000;
/// Скільки тримати навушники ввімкненими, коли всі пішли. У режимі дзвінка звук зіпсовано, тож недовго.
const LINGER: Duration = Duration::from_secs(2);
/// Якісному звуку голосовий канал не заважає, а гра може вмикати мікрофон на кожну фразу:
/// що довше чекаємо, то рідше губиться її початок.
const STEREO_LINGER: Duration = Duration::from_secs(30);
/// Після власної перевірки мікрофона навушники мають якнайшвидше стати звичайними й відтворити запис.
const TEST_LINGER: Duration = Duration::from_millis(100);
/// Як часто перевіряти, чи не лишився самий індикатор гучності.
const RECHECK: Duration = Duration::from_secs(5);
/// Так називаються наші власні з'єднання з `PipeWire`.
pub const CLIENT: &str = "Zone 300";
const RETRY: Duration = Duration::from_millis(400);

/// Звідки брати голос.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Input {
    pub address: String,
    /// Голосовий канал напряму, якісний звук у навушниках лишається. Інакше — звичайний режим дзвінка.
    pub stereo: bool,
}

/// Хто слухає мікрофон.
#[derive(Default)]
struct Demand {
    /// Номер нашого мікрофона в `PipeWire`.
    node: Option<u32>,
    /// З'єднання мікрофона з програмами.
    links: HashSet<u32>,
    left: Option<Instant>,
    linger: Duration,
    quit: bool,
}

struct Shared {
    demand: Mutex<Demand>,
    changed: Condvar,
    input: Mutex<Input>,
    /// Відколи голос іде каналом якісного режиму.
    stereo_since: Mutex<Option<f64>>,
    ring: Mutex<Ring>,
    noise: AtomicU8,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn update(&self, change: impl FnOnce(&mut Demand)) {
        change(&mut lock(&self.demand));
        self.changed.notify_all();
    }

    fn quit(&self) {
        self.update(|demand| demand.quit = true);
    }

    fn is_wanted(&self) -> bool {
        lock(&self.demand).is_wanted()
    }

    fn is_linked(&self) -> bool {
        !lock(&self.demand).links.is_empty()
    }

    /// Чекає, поки мікрофон комусь знадобиться. `false` — час завершуватися.
    fn wait(&self) -> bool {
        let idle = |demand: &mut Demand| !demand.quit && !demand.is_wanted();
        let demand = self.changed.wait_while(lock(&self.demand), idle);
        !demand.unwrap_or_else(PoisonError::into_inner).quit
    }
}

impl Demand {
    fn is_wanted(&self) -> bool {
        !self.quit && (!self.links.is_empty() || self.left.is_some_and(|at| at.elapsed() < self.linger))
    }

    fn linked(&mut self, link: u32, from: Option<&str>) {
        if self.node.is_some() && from.and_then(|id| id.parse().ok()) == self.node {
            self.links.insert(link);
        }
    }

    fn unlinked(&mut self, link: u32) {
        if self.links.remove(&link) && self.links.is_empty() {
            self.left = Some(Instant::now());
        }
    }
}

/// Працює, доки не знищено.
pub struct Mic {
    shared: Arc<Shared>,
    quit: pw::channel::Sender<()>,
    threads: Vec<JoinHandle<()>>,
}

impl Mic {
    /// `losses` отримує кожен утрачений голосовий кадр; у звичайному режимі про них пише `PipeWire`.
    pub fn start(input: Input, noise: u8, losses: UnboundedSender<Loss>) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            demand: Mutex::default(),
            changed: Condvar::new(),
            input: Mutex::new(input),
            stereo_since: Mutex::default(),
            ring: Mutex::default(),
            noise: AtomicU8::new(noise),
        });
        let (quit, quit_signal) = pw::channel::channel();
        let (for_node, for_worker) = (shared.clone(), shared.clone());
        let node = move || {
            if let Err(e) = publish(&for_node, quit_signal) {
                eprintln!("мікрофон не з'явився в системі: {e}");
            }
            for_node.quit();
        };
        let threads = vec![
            thread::Builder::new().name("mic-node".into()).spawn(node)?,
            thread::Builder::new().name("mic".into()).spawn(move || work(&for_worker, &losses))?,
        ];
        Ok(Self { shared, quit, threads })
    }

    /// Можна міняти посеред розмови.
    pub fn set_noise(&self, level: u8) {
        self.shared.noise.store(level, Ordering::Relaxed);
    }

    pub fn input(&self) -> Input {
        lock(&self.shared.input).clone()
    }

    pub fn is_stereo(&self) -> bool {
        lock(&self.shared.input).stereo
    }

    /// Міняє режим посеред розмови. Мікрофон лишається в системі, тож програми його не гублять.
    pub fn set_input(&self, input: Input) {
        *lock(&self.shared.input) = input;
    }

    /// Чи слухає якісний режим справжня програма, а не наша перевірка мікрофона.
    pub fn is_in_stereo_use(&self) -> bool {
        let demand = lock(&self.shared.demand);
        self.is_stereo() && !demand.links.is_empty() && demand.linger == STEREO_LINGER
    }

    pub fn stereo_since(&self) -> Option<f64> {
        *lock(&self.shared.stereo_since)
    }

    /// Скільки разів від попереднього виклику комп'ютер не встиг підготувати звук.
    pub fn take_underruns(&self) -> u32 {
        std::mem::take(&mut lock(&self.shared.ring).underruns)
    }

    pub fn is_running(&self) -> bool {
        self.threads.iter().all(|t| !t.is_finished())
    }
}

impl Drop for Mic {
    fn drop(&mut self) {
        self.shared.quit();
        let _ = self.quit.send(()); // потік міг уже завершитися сам
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// Тримає мікрофон у `PipeWire` і віддає йому готовий звук.
fn publish(shared: &Arc<Shared>, quit: pw::channel::Receiver<()>) -> Result<(), pw::Error> {
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main_loop, None)?;
    let core = context.connect_rc(None)?;
    let _quit = quit.attach(main_loop.loop_(), {
        let main_loop = main_loop.clone();
        move |()| main_loop.quit()
    });
    let _errors = core
        .add_listener_local()
        .error({
            let main_loop = main_loop.clone();
            move |id, _, _, message| {
                if id == pw::core::PW_ID_CORE {
                    eprintln!("PipeWire від'єднався: {message}");
                    main_loop.quit();
                }
            }
        })
        .register();

    let stream = pw::stream::StreamBox::new(
        &core,
        SOURCE,
        properties! {
            *pw::keys::MEDIA_CLASS => "Audio/Source",
            *pw::keys::NODE_NAME => SOURCE,
            *pw::keys::NODE_DESCRIPTION => "Zone 300, мікрофон",
            *pw::keys::NODE_VIRTUAL => "true",
            *pw::keys::NODE_LATENCY => "480/48000",
            *pw::keys::DEVICE_ICON_NAME => "audio-headset",
        },
    )?;
    let _listener = stream
        .add_local_listener_with_user_data(shared.clone())
        .state_changed(|stream, shared, _, _| shared.update(|demand| demand.node = Some(stream.node_id())))
        .process(|stream, shared| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let wanted = usize::try_from(buffer.requested()).unwrap_or(0);
            let [data, ..] = buffer.datas_mut() else { return };
            let Some(bytes) = data.data() else { return };
            let frames = bytes.as_chunks_mut::<4>().0;
            let count = if wanted == 0 { frames.len() } else { wanted.min(frames.len()) };
            lock(&shared.ring).pull(count, |i, sample| frames[i] = sample.to_le_bytes());
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = 4;
            *chunk.size_mut() = u32::try_from(count * 4).unwrap_or(0);
        })
        .register()?;

    // Сам мікрофон не дізнається, що його перестали слухати, тож стежимо за з'єднаннями.
    let registry = core.get_registry()?;
    let (added, removed) = (shared.clone(), shared.clone());
    let _links = registry
        .add_listener_local()
        .global(move |object| {
            if object.type_ == pw::types::ObjectType::Link {
                let from = object.props.and_then(|p| p.get("link.output.node"));
                added.update(|demand| demand.linked(object.id, from));
            }
        })
        .global_remove(move |id| removed.update(|demand| demand.unlinked(id)))
        .register();

    let mut format = spa::param::audio::AudioInfoRaw::new();
    format.set_format(spa::param::audio::AudioFormat::F32LE);
    format.set_rate(RATE);
    format.set_channels(1);
    let object = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: format.into(),
    };
    let object = spa::pod::Value::Object(object);
    let bytes = spa::pod::serialize::PodSerializer::serialize(io::Cursor::new(vec![]), &object);
    let bytes = bytes.map_err(|_| pw::Error::CreationFailed)?.0.into_inner();
    let mut params = [spa::pod::Pod::from_bytes(&bytes).ok_or(pw::Error::CreationFailed)?];
    stream.connect(spa::utils::Direction::Output, None, StreamFlags::MAP_BUFFERS, &mut params)?;
    main_loop.run();
    Ok(())
}

/// Чи слухає мікрофон хтось, крім індикаторів гучності в налаштуваннях звуку.
/// Якщо так — скільки чекати на повернення, коли він піде.
fn listener(stereo: bool) -> Option<Duration> {
    let list = |kind| {
        let output = Command::new("pactl").args(["-f", "json", "list", kind]).env("LC_ALL", "C").output();
        output.ok().and_then(|o| serde_json::from_slice::<Vec<serde_json::Value>>(&o.stdout).ok())
    };
    let (Some(sources), Some(outputs)) = (list("sources"), list("source-outputs")) else {
        return Some(LINGER); // краще зайвий раз увімкнути, ніж мовчати в дзвінку
    };
    let ours = sources.iter().find(|s| s["name"] == SOURCE).map(|s| &s["index"]);
    let is_real = |o: &&serde_json::Value| o["properties"]["stream.monitor"] != "true";
    let mut real = outputs.iter().filter(is_real).filter(|o| Some(&o["source"]) == ours).peekable();
    real.peek()?;
    let is_test = real.all(|o| o["properties"]["application.name"] == CLIENT);
    Some(match (stereo, is_test) {
        (true, true) => TEST_LINGER,
        (true, false) => STEREO_LINGER,
        (false, _) => LINGER,
    })
}

/// Поки мікрофон комусь потрібен, забирає голос із навушників, чистить і складає в чергу.
fn work(shared: &Shared, losses: &UnboundedSender<Loss>) {
    let mut complained = false;
    let mut misses = 0;
    while shared.wait() {
        let input = lock(&shared.input).clone();
        let Some(linger) = listener(input.stereo) else {
            // Щойно під'єднаної програми може ще не бути в списку, а індикатор висить довго.
            misses += 1;
            thread::sleep(Duration::from_millis(if misses < 10 { 50 } else { 1000 }));
            continue;
        };
        misses = 0;
        shared.update(|demand| demand.linger = linger);
        let result = listen(shared, &input, losses);
        *lock(&shared.stereo_since) = None;
        match result {
            Ok(()) => complained = false,
            Err(e) => {
                if !std::mem::replace(&mut complained, true) {
                    eprintln!("мікрофон: {e}; пробую далі");
                }
                thread::sleep(RETRY);
            }
        }
        lock(&shared.ring).clear();
    }
}

fn listen(shared: &Shared, input: &Input, losses: &UnboundedSender<Loss>) -> Result<(), String> {
    let mut cleaner = Cleaner::default();
    let mut feed: Box<dyn Feed> = if input.stereo {
        Box::new(StereoFeed::open(&input.address, losses.clone()).map_err(|e| e.to_string())?)
    } else {
        Box::new(CallFeed::open(&input.address).map_err(|e| e.to_string())?)
    };
    *lock(&shared.stereo_since) = input.stereo.then(unix_time);
    let mut block = [0.0; BLOCK];
    let mut checked = Instant::now();
    let mut check: Option<JoinHandle<Option<Duration>>> = None;
    while shared.is_wanted() && *lock(&shared.input) == *input {
        feed.next(&mut block).map_err(|e| e.to_string())?;
        cleaner.process(&mut block, shared.noise.load(Ordering::Relaxed))?;
        lock(&shared.ring).push(&block);

        // Перевірка довша за запас звуку, тому йде окремо.
        if shared.is_linked() && checked.elapsed() > RECHECK {
            checked = Instant::now();
            let stereo = input.stereo;
            check = Some(thread::spawn(move || listener(stereo)));
        }
        match check.take_if(|c| c.is_finished()).map(JoinHandle::join) {
            Some(Ok(Some(linger))) => shared.update(|demand| demand.linger = linger),
            Some(Ok(None)) if shared.is_linked() => return Ok(()),
            _ => {}
        }
    }
    Ok(())
}

/// Джерело голосу, 48 кГц.
trait Feed {
    fn next(&mut self, block: &mut [f32; BLOCK]) -> io::Result<()>;
}

/// Програма, яка закінчується разом із нами.
struct Helper(Child);

struct CallFeed {
    voice: Helper,
    /// Коли в навушниках нічого не грає, вони щошість секунд замовкають на 0,7 с. Тиша — теж звук.
    _silence: Option<Helper>,
}

impl CallFeed {
    fn open(address: &str) -> io::Result<Self> {
        let find = |kind: &str, prefix: &str| -> io::Result<Option<String>> {
            let nodes = Command::new("pactl").args(["list", kind, "short"]).output()?;
            Ok(system::pick_node(&String::from_utf8_lossy(&nodes.stdout), prefix, address))
        };
        let source = find("sources", "bluez_input")?;
        let source = source.ok_or_else(|| io::Error::other("навушників немає серед мікрофонів"))?;
        let silence = find("sinks", "bluez_output")?.and_then(|sink| {
            let mut command = Command::new("pacat");
            command
                .args(["--playback", "--raw", "--format=s16le", "--rate=16000", "--channels=1"])
                .args([format!("--client-name={CLIENT}"), format!("--device={sink}")])
                .args(["--latency-msec=200", "--stream-name=Тиша для мікрофона"]);
            let zero = File::open("/dev/zero").ok()?;
            command.stdin(zero).stdout(Stdio::null()).stderr(Stdio::null()).spawn().ok()
        });
        let mut command = Command::new("parec");
        command
            .args(["--raw", "--format=float32le", "--rate=48000", "--channels=1", "--latency-msec=20"])
            .args([format!("--client-name={CLIENT}"), format!("--device={source}")])
            .arg("--stream-name=Шумоподавлення");
        let _silence = silence.map(Helper);
        let voice = Helper(command.stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?);
        Ok(Self { voice, _silence })
    }
}

impl Feed for CallFeed {
    fn next(&mut self, block: &mut [f32; BLOCK]) -> io::Result<()> {
        let mut bytes = [0; BLOCK * 4];
        let output = self.voice.0.stdout.as_mut().ok_or(io::ErrorKind::BrokenPipe)?;
        let mut ready = libc::pollfd { fd: output.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: один pollfd, який живе до кінця виклику.
        if unsafe { libc::poll(&raw mut ready, 1, 3000) } == 0 {
            return Err(io::Error::other("навушники не віддають голос"));
        }
        output.read_exact(&mut bytes)?;
        block.iter_mut().zip(bytes.as_chunks().0).for_each(|(to, from)| *to = f32::from_le_bytes(*from));
        Ok(())
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill(); // міг уже завершитися
        let _ = self.0.wait();
    }
}

struct StereoFeed {
    channel: crate::bluetooth::Socket,
    frames: Frames,
    decoder: Decoder,
    concealer: Concealer,
    upsampler: Upsampler,
    ready: VecDeque<f32>,
    number: u16,
    losses: UnboundedSender<Loss>,
}

impl StereoFeed {
    fn open(address: &str, losses: UnboundedSender<Loss>) -> io::Result<Self> {
        Ok(Self {
            decoder: Decoder::new()?,
            channel: voice::connect(address)?,
            frames: Frames::default(),
            concealer: Concealer::new(),
            upsampler: Upsampler::new(),
            ready: VecDeque::new(),
            number: 0,
            losses,
        })
    }
}

impl Feed for StereoFeed {
    fn next(&mut self, block: &mut [f32; BLOCK]) -> io::Result<()> {
        while self.ready.len() < BLOCK {
            let mut packet = [0; 1024];
            let size = self.channel.read(&mut packet)?;
            if size == 0 {
                return Err(io::Error::other("навушники закрили голосовий канал"));
            }
            self.frames.feed(&packet[..size], |frame| {
                let sound = frame.and_then(|f| self.decoder.decode(f));
                self.number = self.number.wrapping_add(1);
                if sound.is_none() {
                    let _ = self.losses.send((unix_time(), self.number, 1)); // служба вже могла закінчити
                }
                self.upsampler.feed(&self.concealer.next(sound), &mut self.ready);
            });
        }
        block.iter_mut().zip(self.ready.drain(..BLOCK)).for_each(|(to, from)| *to = from);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wanted_while_linked() {
        let mut demand = Demand { node: Some(68), linger: LINGER, ..Demand::default() };
        demand.linked(1, Some("52"));
        demand.linked(2, None);
        assert!(!demand.is_wanted());
        demand.linked(3, Some("68"));
        demand.linked(4, Some("68"));
        demand.unlinked(3);
        assert!(demand.is_wanted() && demand.left.is_none());
        demand.unlinked(4);
        assert!(demand.is_wanted(), "коротка пауза не вимикає навушники");
        demand.left = Instant::now().checked_sub(LINGER);
        assert!(!demand.is_wanted());
        demand.linked(5, Some("68"));
        demand.quit = true;
        assert!(!demand.is_wanted());
    }
}
