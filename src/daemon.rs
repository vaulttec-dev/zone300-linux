//! Служба: підключає навушники, стежить за дзвінками й пише подробиці в журнал.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};
use std::{fs, io};

use futures_util::StreamExt;
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};
use zbus::zvariant::OwnedValue;
use zbus::{Connection, MatchRule, Message, MessageStream};

use crate::bluez::{self, ADAPTER, BATTERY, BLUEZ, DEVICE, Device, PROPERTIES};
use crate::config::{self, Config};
use crate::losses::{self, Loss, STARTUP_S};
use crate::mic::{Input, Mic};
use crate::policy::ReconnectPolicy;
use crate::store::{CallEnd, Event, Store, unix_time};
use crate::{hci, mic, system};

const TRANSPORT: &str = "org.bluez.MediaTransport1";
/// З'являється на адаптері, коли `PipeWire` готовий приймати звук.
const AUDIO_SOURCE_UUID: &str = "0000110a";
const TICK: Duration = Duration::from_secs(3);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(40);
/// Причину від'єднання `BlueZ` надсилає окремим сигналом поруч із ним; чекаємо на неї.
const REASON_DELAY: Duration = Duration::from_millis(700);
/// Скільки після підключення чекати на появу навушників у `PipeWire`.
const ROUTE_TIMEOUT: Duration = Duration::from_secs(30);

/// Скільки перевірок поспіль мікрофона має не бути, щоб узятися за ремонт, і скільки разів пробувати.
const MIC_MISSES: u32 = 3;
const MIC_REPAIRS: u32 = 3;
/// За більших утрат домальований голос уже чутно рветься.
const BAD_STEREO_PERCENT: f64 = 8.0;
/// За скільки останніх секунд рахувати ці втрати.
const STEREO_WINDOW_S: f64 = 6.0;
/// Перші секунди після ввімкнення не показові: навушники ще перебудовують з'єднання.
const STEREO_SETTLE_S: f64 = 3.0;

/// Те, що повертається в головний цикл із фонових задач.
enum Wake {
    Disconnected { by_sleep: bool },
    ConnectDone(Result<(), String>),
}

enum Line {
    /// Діагностика `PipeWire`: час і текст.
    Audio(f64, String),
    /// Кадр, утрачений у каналі, який ми відкрили самі.
    Lost(Loss),
    Kernel(String),
}

/// `journalctl -f`, рядки якого приходять у канал. Зупиняється разом зі знищенням.
fn follow(args: &[&str], lines: UnboundedSender<Line>, wrap: fn(f64, String) -> Line) -> io::Result<Child> {
    #[derive(Deserialize)]
    struct Entry {
        #[serde(rename = "MESSAGE")]
        message: String,
        #[serde(rename = "__REALTIME_TIMESTAMP")]
        micros: String,
    }
    let mut child = Command::new("journalctl")
        .args(["-f", "-n0", "-o", "json", "--output-fields=MESSAGE"])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    if let Some(stdout) = child.stdout.take() {
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let Ok(entry) = serde_json::from_str::<Entry>(&line) else { continue };
                let Ok(micros) = entry.micros.parse::<f64>() else { continue };
                if lines.send(wrap(micros / 1e6, entry.message)).is_err() {
                    break;
                }
            }
        });
    }
    Ok(child)
}

/// Один дзвінок: від появи голосового каналу до його зникнення.
struct Call {
    started: f64,
    window_started: f64,
    window: losses::Window,
    all: losses::Window,
    kernel_corrupted: u32,
    mic_min: Option<u8>,
    rssi_min: Option<i32>,
    scanning: bool,
    lines: UnboundedReceiver<Line>,
    _followers: Vec<Child>,
}

impl Call {
    fn new(now: f64) -> Self {
        let (tx, lines) = mpsc::unbounded_channel();
        let audio = follow(&["--user", "-u", "wireplumber"], tx.clone(), Line::Audio);
        let kernel = follow(&["-k", "--grep=SCO"], tx, |_, text| Line::Kernel(text));
        Self {
            started: now,
            window_started: now,
            window: losses::Window::default(),
            all: losses::Window::default(),
            kernel_corrupted: 0,
            mic_min: None,
            rssi_min: None,
            scanning: false,
            lines,
            _followers: [audio, kernel].into_iter().filter_map(Result::ok).collect(),
        }
    }

    fn feed(&mut self, line: &Line) {
        match line {
            Line::Audio(ts, text) if *ts >= self.started + STARTUP_S => {
                self.window.feed(*ts, text);
                self.all.feed(*ts, text);
            }
            Line::Lost(loss) if loss.0 >= self.started + STARTUP_S => {
                self.window.losses.push(*loss);
                self.all.losses.push(*loss);
            }
            Line::Kernel(text) if text.contains("corrupted SCO packet") => self.kernel_corrupted += 1,
            _ => {}
        }
    }

    /// Втрати за останні секунди, %. `None`, поки якісний режим працює надто мало.
    fn recent_loss(&self, stereo_since: f64, now: f64) -> Option<f64> {
        let since = now - STEREO_WINDOW_S;
        let recent = self.all.losses.iter().rev().take_while(|(t, ..)| *t >= since);
        let lost = recent.map(|(.., n)| n).sum();
        (since >= stereo_since.max(self.started) + STEREO_SETTLE_S)
            .then(|| losses::round(losses::loss_percent(lost, STEREO_WINDOW_S), 1))
    }

    fn summary(&self, why: &str, now: f64) -> CallEnd {
        let seconds = now - self.started;
        let rhythm = losses::rhythm(&self.all.losses);
        let percent = losses::loss_percent(self.all.lost(), (seconds - STARTUP_S).max(0.0));
        CallEnd {
            why: why.into(),
            seconds: losses::round(seconds, 1),
            lost: self.all.lost(),
            loss_percent: losses::round(percent, 2),
            rhythm_ms: rhythm.map(|(ms, _)| ms),
            rhythm_share: rhythm.map(|(_, share)| share),
            plc: self.all.plc,
            decode_errors: self.all.decode_errors,
            underruns: self.all.underruns,
            kernel_corrupted: self.kernel_corrupted,
            mic_min: self.mic_min,
            rssi_min: self.rssi_min,
            scanning: self.scanning,
        }
    }
}

/// Найменше з відомих значень.
fn lower<T: Ord>(old: Option<T>, new: Option<T>) -> Option<T> {
    old.into_iter().chain(new).min()
}

async fn next_line(call: &mut Option<Call>) -> Line {
    if let Some(call) = call
        && let Some(line) = call.lines.recv().await
    {
        return line;
    }
    std::future::pending().await
}

pub struct Daemon {
    cfg: Config,
    cfg_path: PathBuf,
    cfg_changed: Option<SystemTime>,
    store: Store,
    policy: ReconnectPolicy,
    bus: Connection,
    wake: UnboundedSender<Wake>,
    device: Option<Device>,
    reason: Option<String>,
    connecting: bool,
    sleeping: bool,
    last_audio: Option<f64>,
    call: Option<Call>,
    route_until: Option<Instant>,
    mic: Option<Mic>,
    mic_losses: UnboundedSender<Loss>,
    /// Типовим був мікрофон навушників, і після зміни режиму ним має стати новий.
    adopt_mic: bool,
    mic_misses: u32,
    mic_repairs: u32,
}

impl Daemon {
    pub async fn run(cfg: Config, store: Store) -> zbus::Result<()> {
        let bus = Connection::system().await?;
        let (wake, mut woken) = mpsc::unbounded_channel();
        let (mic_losses, mut missing) = mpsc::unbounded_channel();
        let cfg_path = config::path();
        let mut daemon = Self {
            policy: ReconnectPolicy::new(Duration::from_secs(cfg.max_interval.into())),
            cfg_changed: config::modified(&cfg_path),
            cfg_path,
            cfg,
            store,
            bus: bus.clone(),
            wake,
            device: None,
            reason: None,
            connecting: false,
            sleeping: false,
            last_audio: None,
            call: None,
            route_until: None,
            mic: None,
            mic_losses,
            adopt_mic: false,
            mic_misses: 0,
            mic_repairs: 0,
        };

        let rule = |interface: &'static str, member: &'static str| {
            MatchRule::builder().msg_type(zbus::message::Type::Signal).interface(interface)?.member(member)
        };
        let properties = rule(PROPERTIES, "PropertiesChanged")?.sender(BLUEZ)?.build();
        let reasons = rule(DEVICE, "Disconnected")?.sender(BLUEZ)?.build();
        let sleep = rule("org.freedesktop.login1.Manager", "PrepareForSleep")?
            .sender("org.freedesktop.login1")?
            .build();
        let mut properties = MessageStream::for_match_rule(properties, &bus, Some(256)).await?;
        let mut reasons = MessageStream::for_match_rule(reasons, &bus, None).await?;
        let mut sleep = MessageStream::for_match_rule(sleep, &bus, None).await?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut ticks = interval(TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);

        daemon.start().await;
        loop {
            tokio::select! {
                // Причина від'єднання має бути відома раніше за саме від'єднання.
                biased;
                _ = terminate.recv() => break,
                _ = interrupt.recv() => break,
                Some(Ok(message)) = reasons.next() => daemon.on_reason(&message),
                Some(Ok(message)) = sleep.next() => daemon.on_sleep(&message).await,
                Some(Ok(message)) = properties.next() => daemon.on_properties(&message).await,
                Some(event) = woken.recv() => match event {
                    Wake::Disconnected { by_sleep } => daemon.disconnected(by_sleep).await,
                    Wake::ConnectDone(result) => daemon.connect_done(result),
                },
                Some(loss) = missing.recv() => {
                    if let Some(call) = &mut daemon.call {
                        call.feed(&Line::Lost(loss));
                    }
                }
                line = next_line(&mut daemon.call) => {
                    if let Some(call) = &mut daemon.call {
                        call.feed(&line);
                    }
                }
                _ = ticks.tick() => daemon.tick().await,
            }
        }
        daemon.end_call("service_stop").await;
        daemon.stop_mic().await;
        system::allow_call_mode(&daemon.store.dir).await;
        daemon.log(Event::ServiceStop);
        Ok(())
    }

    fn log(&self, event: Event) {
        if let Err(e) = self.store.write(event) {
            eprintln!("не вдалося записати в журнал: {e}");
        }
    }

    async fn start(&mut self) {
        self.log(Event::ServiceStart { version: env!("CARGO_PKG_VERSION").into() });
        self.find_device().await;
        match &self.device {
            None => eprintln!("спарених навушників «{}» не знайдено, чекаю", self.cfg.name_match),
            Some(device) if device.connected => self.last_audio = Some(unix_time()),
            Some(_) if self.cfg.autoconnect => self.policy.started(Instant::now()),
            Some(_) => {}
        }
    }

    async fn find_device(&mut self) {
        match bluez::find(&self.bus, &self.cfg).await {
            Ok(device) => self.device = device,
            Err(e) => eprintln!("BlueZ не відповідає: {e}"),
        }
    }

    fn is_connected(&self) -> bool {
        self.device.as_ref().is_some_and(|d| d.connected)
    }

    async fn battery(&self) -> Option<u8> {
        bluez::get(&self.bus, &self.device.as_ref()?.path, BATTERY, "Percentage").await
    }

    // --- сигнали ---

    async fn on_properties(&mut self, message: &Message) {
        type Changed = std::collections::HashMap<String, OwnedValue>;
        let Some(device) = self.device.clone() else { return };
        let header = message.header();
        let path = header.path().map_or("", |p| p.as_str());
        let body = message.body();
        let Ok((interface, changed, _)) = body.deserialize::<(String, Changed, Vec<String>)>() else {
            return;
        };
        let flag = |name: &str| changed.get(name).and_then(|v| v.downcast_ref::<bool>().ok());

        let powered_on = path == device.adapter() && interface == ADAPTER && flag("Powered") == Some(true);
        if powered_on && !device.connected && !self.sleeping && self.cfg.autoconnect {
            self.policy.started(Instant::now());
        }
        if !path.starts_with(&device.path) {
            return;
        }
        match (interface.as_str(), flag("Connected")) {
            (DEVICE, Some(true)) => self.connected().await,
            (DEVICE, Some(false)) => {
                // Навушники можуть повернутися за мить, і WirePlumber має створити їм мікрофон.
                system::allow_call_mode(&self.store.dir).await;
                let (wake, by_sleep) = (self.wake.clone(), self.sleeping);
                tokio::spawn(async move {
                    sleep(REASON_DELAY).await;
                    let _ = wake.send(Wake::Disconnected { by_sleep });
                });
            }
            (TRANSPORT, _) if changed.contains_key("State") => self.last_audio = Some(unix_time()),
            _ => {}
        }
    }

    fn on_reason(&mut self, message: &Message) {
        let header = message.header();
        let ours = self.device.as_ref().map(|d| d.path.as_str())
            == header.path().map(zbus::zvariant::ObjectPath::as_str);
        if let Ok((reason, _)) = message.body().deserialize::<(String, String)>()
            && ours
        {
            self.reason = reason.rsplit('.').next().map(str::to_lowercase);
        }
    }

    async fn on_sleep(&mut self, message: &Message) {
        let Ok(sleeping) = message.body().deserialize::<bool>() else { return };
        self.sleeping = sleeping;
        self.log(if sleeping { Event::Suspend } else { Event::Resume });
        if sleeping {
            self.end_call("suspend").await;
            self.policy.stop();
        } else if !self.is_connected() && self.cfg.autoconnect {
            self.policy.started(Instant::now());
        }
    }

    // --- з'єднання ---

    async fn connected(&mut self) {
        let Some(device) = self.device.as_mut().filter(|d| !d.connected) else { return };
        device.connected = true;
        let link = hci::links(device.adapter_index()).unwrap_or_default();
        let link = link.into_iter().find(|l| l.address == device.address && l.is_acl());
        let by = link.map(|l| if l.outgoing { "pc" } else { "headset" }.to_owned());
        self.reason = None;
        (self.mic_misses, self.mic_repairs) = (0, 0);
        self.last_audio = Some(unix_time());
        self.policy.stop();
        self.route_until = Some(Instant::now() + ROUTE_TIMEOUT);
        self.log(Event::Connected { battery: self.battery().await, by });
        eprintln!("навушники підключено");
    }

    /// Після підключення система часом лишає звук на іншому пристрої. Виправляємо один раз.
    async fn route(&mut self, address: &str) {
        let (Some(sink), Some(source)) =
            (system::speaker_sink(address).await, self.microphone(address).await)
        else {
            return;
        };
        self.route_until = None;
        let before = system::defaults().await;
        if before.sink.as_ref() == Some(&sink) && before.source.as_ref() == Some(&source) {
            return;
        }
        let ok = system::set_defaults(&sink, &source).await;
        self.log(Event::MadeDefault { ok, sink_before: before.sink, source_before: before.source });
        eprintln!(
            "{}",
            if ok {
                "навушники стали типовим пристроєм"
            } else {
                "не вдалося зробити навушники типовими"
            }
        );
    }

    async fn disconnected(&mut self, by_sleep: bool) {
        let Some(device) = self.device.clone().filter(|d| d.connected) else { return };
        if bluez::get::<bool>(&self.bus, &device.path, DEVICE, "Connected").await == Some(true) {
            return; // встигли підключитися знову
        }
        if let Some(device) = &mut self.device {
            device.connected = false;
        }
        let mut reason = self.reason.take().unwrap_or_else(|| "unknown".into());
        if reason == "local" && system::link_stalled().await {
            reason = "stalled".into();
        }
        let in_call = self.call.is_some();
        let idle = self.last_audio.filter(|_| !in_call).map(|t| (unix_time() - t).round().max(0.0) as u64);
        self.end_call("disconnected").await;
        eprintln!("навушники від'єднано: {reason}");
        if self.cfg.autoconnect && !self.sleeping {
            if by_sleep {
                self.policy.started(Instant::now()); // обробляємо вже після пробудження
            } else {
                self.policy.disconnected(&reason, Instant::now());
            }
        }
        self.log(Event::Disconnected { reason, in_call, idle_seconds: idle });
        self.sync_mic().await;
    }

    /// `zone300 pause` кладе у файл час, до якого не підключати; порожній файл — до `resume`.
    fn paused(&self) -> bool {
        let path = self.store.dir.join("paused");
        let Ok(text) = fs::read_to_string(&path) else { return false };
        match text.trim().parse::<f64>() {
            Ok(until) if unix_time() > until => {
                let _ = fs::remove_file(path);
                false
            }
            _ => true,
        }
    }

    async fn try_connect(&mut self, device: &Device) {
        let powered = bluez::get::<bool>(&self.bus, device.adapter(), ADAPTER, "Powered").await;
        let uuids = bluez::get::<Vec<String>>(&self.bus, device.adapter(), ADAPTER, "UUIDs").await;
        let audio_ready = uuids.is_some_and(|u| u.iter().any(|u| u.starts_with(AUDIO_SOURCE_UUID)));
        if powered != Some(true) || !audio_ready {
            self.policy.postpone(Instant::now()); // інакше буде помилка BlueZ
            return;
        }
        self.connecting = true;
        let (bus, wake, path) = (self.bus.clone(), self.wake.clone(), device.path.clone());
        tokio::spawn(async move {
            let call = bus.call_method(Some(BLUEZ), path.as_str(), Some(DEVICE), "Connect", &());
            let result = match timeout(CONNECT_TIMEOUT, call).await {
                Ok(result) => result.map(drop).map_err(|e| e.to_string()),
                Err(_) => Err("BlueZ не відповів".into()),
            };
            let _ = wake.send(Wake::ConnectDone(result));
        });
    }

    fn connect_done(&mut self, result: Result<(), String>) {
        const BUSY: [&str; 4] = ["InProgress", "busy", "in progress", "AlreadyConnected"];
        self.connecting = false;
        let error = result.err();
        if let Some(text) = error.as_ref().filter(|_| !self.is_connected()) {
            if BUSY.iter().any(|b| text.contains(b)) {
                self.policy.postpone(Instant::now());
            } else {
                self.policy.failed(Instant::now());
            }
        }
        self.log(Event::ConnectAttempt { ok: error.is_none(), error });
    }

    // --- мікрофон ---

    /// Приводить власний мікрофон у відповідність до налаштувань і з'єднання.
    async fn sync_mic(&mut self) {
        let (noise, stereo) = (self.cfg.noise_suppression, self.cfg.music_with_mic);
        let device = self.device.as_ref().filter(|d| d.connected && !self.sleeping && self.cfg.own_mic());
        let input = device.map(|d| Input { address: d.address.clone(), stereo });
        match (&self.mic, &input) {
            (None, None) => return,
            (Some(mic), Some(input)) if mic.input() == *input && mic.is_running() => {
                return mic.set_noise(noise);
            }
            _ => {}
        }
        if let Some(Input { address, stereo: true }) = &input
            && !system::mic_is_healthy(address).await
        {
            return; // спробуємо за кілька секунд
        }
        let device = |input: &Input| input.address.clone();
        let running = self.mic.as_ref().filter(|m| m.is_running()).map(|m| device(&m.input()));
        let keep = running.is_some() && running == input.as_ref().map(device);
        if !keep {
            if self.is_connected() {
                let current = system::defaults().await.source.unwrap_or_default();
                self.adopt_mic |= current == mic::SOURCE || current.starts_with("bluez_input");
            }
            self.stop_mic().await;
        }
        match &input {
            Some(Input { address, stereo: true }) => system::forbid_call_mode(&self.store.dir, address).await,
            _ => system::allow_call_mode(&self.store.dir).await,
        }
        let Some(input) = input else { return };
        if let Some(mic) = &self.mic {
            mic.set_input(input);
            return mic.set_noise(noise);
        }
        match Mic::start(input, noise, self.mic_losses.clone()) {
            Ok(mic) => self.mic = Some(mic),
            Err(e) => eprintln!("не вдалося ввімкнути власний мікрофон: {e}"),
        }
    }

    /// Якісний звук не вартий розмови, яку неможливо слухати. Вимикаємо його зовсім: інакше кожна
    /// наступна розмова починалася б із рваного голосу.
    async fn check_stereo(&mut self, now: f64) {
        let since = self.mic.as_ref().filter(|m| m.is_in_stereo_use()).and_then(Mic::stereo_since);
        if let (Some(call), Some(since)) = (&self.call, since)
            && let Some(loss_percent) = call.recent_loss(since, now)
            && loss_percent > BAD_STEREO_PERCENT
        {
            eprintln!("губиться {loss_percent}% голосу, вимикаю якісний звук разом із мікрофоном");
            self.log(Event::StereoOff { loss_percent });
            self.cfg.music_with_mic = false;
            if let Err(e) = config::save(&self.cfg_path, "music_with_mic", false) {
                eprintln!("не вдалося зберегти налаштування: {e}");
            }
            self.sync_mic().await;
            system::notify(
                "Якісний звук разом із мікрофоном вимкнено",
                &format!(
                    "Губилося {loss_percent:.0}% вашого голосу. Звук тепер як у дзвінку, зате вас добре чути."
                ),
            )
            .await;
        }
    }

    /// Повертає мікрофон, якщо `WirePlumber` його не створив або втратив.
    async fn check_mic(&mut self, device: &Device) {
        if system::mic_is_healthy(&device.address).await {
            (self.mic_misses, self.mic_repairs) = (0, 0);
            return;
        }
        // Канал дзвінка про розмову не свідчить: у застряглому режимі дзвінка його тримає й сама музика.
        if system::headset_mic_in_use(&device.address).await {
            self.mic_misses = 0;
            return;
        }
        self.mic_misses += 1;
        if self.mic_misses < MIC_MISSES || self.mic_repairs >= MIC_REPAIRS {
            return;
        }
        self.mic_misses = 0;
        self.mic_repairs += 1;
        if self.route_until.is_some() {
            self.route_until = Some(Instant::now() + ROUTE_TIMEOUT);
        }
        self.adopt_mic |= self.cfg.make_default; // поки мікрофона не було, система взяла інший
        eprintln!("мікрофон навушників зник із системи, повертаю");
        self.log(Event::MicRepair);
        system::leave_call_mode(&device.address).await;
        let (bus, path) = (self.bus.clone(), device.path.clone());
        tokio::spawn(async move {
            if let Err(e) = bluez::reconnect_handsfree(&bus, &path).await {
                eprintln!("не вдалося повернути мікрофон: {e}");
            }
        });
    }

    /// Зупинка чекає на потоки мікрофона, тому йде окремо від головного циклу.
    async fn stop_mic(&mut self) {
        if let Some(mic) = self.mic.take() {
            let _ = tokio::task::spawn_blocking(move || drop(mic)).await;
        }
    }

    /// Мікрофон, яким мають користуватися програми; `None`, поки його немає в системі.
    async fn microphone(&self, address: &str) -> Option<String> {
        let source = system::mic_source(address).await?;
        (self.mic.is_none() || source == mic::SOURCE).then_some(source)
    }

    // --- дзвінок ---

    async fn start_call(&mut self, address: &str) {
        self.call = Some(Call::new(unix_time()));
        let stereo = self.mic.as_ref().is_some_and(|m| m.is_stereo());
        if !stereo {
            system::log_losses(true).await; // інакше втрати рахуємо самі
        }
        let source = system::mic_source(address).await;
        let mut mic_before = None;
        if let Some(source) = &source {
            mic_before = system::mic_level(source).await;
            if self.cfg.mic_level > 0 && mic_before != Some(self.cfg.mic_level) {
                system::set_mic_level(source, self.cfg.mic_level).await;
            }
        }
        let defaults = system::defaults().await;
        let ours = system::Defaults { sink: system::speaker_sink(address).await, source };
        let battery = self.battery().await;
        if self.mic.is_some()
            && self.cfg.mic_level > 0
            && let Some(raw) = system::headset_mic(address).await
        {
            system::set_mic_level(&raw, self.cfg.mic_level).await;
        }
        self.log(Event::CallStart {
            mic_before,
            battery,
            default_is_headset: defaults == ours,
            stereo,
            noise_suppression: self.mic.as_ref().map_or(0, |_| self.cfg.noise_suppression),
        });
        eprintln!("дзвінок почався");
    }

    async fn sample(&mut self, device: &Device, now: f64) {
        let mic = match system::mic_source(&device.address).await {
            Some(source) => system::mic_level(&source).await,
            None => None,
        };
        let rssi = system::rssi(&device.address).await;
        let scanning = bluez::get(&self.bus, device.adapter(), ADAPTER, "Discovering").await.unwrap_or(false);
        let underruns = self.mic.as_ref().map_or(0, Mic::take_underruns);
        let Some(call) = &mut self.call else { return };
        call.window.underruns += underruns;
        call.all.underruns += underruns;
        call.mic_min = lower(call.mic_min, mic);
        call.rssi_min = lower(call.rssi_min, rssi);
        call.scanning |= scanning;
        let window = std::mem::take(&mut call.window);
        let since = std::mem::replace(&mut call.window_started, now);
        self.log(Event::CallSample {
            since: losses::round(since, 3),
            lost: window.lost(),
            losses: window.losses,
            plc: window.plc,
            decode_errors: window.decode_errors,
            underruns: window.underruns,
            rssi,
            mic,
            scanning,
        });
    }

    async fn end_call(&mut self, why: &str) {
        let Some(window_started) = self.call.as_ref().map(|c| c.window_started) else { return };
        let now = unix_time();
        if now - window_started >= 1.0
            && let Some(device) = self.device.clone()
        {
            self.sample(&device, now).await;
        }
        let Some(call) = self.call.take() else { return };
        system::log_losses(false).await;
        self.last_audio = Some(now);
        let summary = call.summary(why, now);
        eprintln!("дзвінок завершено: {:.0} с, втрати {}%", summary.seconds, summary.loss_percent);
        self.log(Event::CallEnd(summary));
    }

    // --- цикл ---

    /// Підхоплює зміни з вікна налаштувань без перезапуску, щоб не обірвати запис дзвінка.
    fn reload_config(&mut self) {
        let changed = config::modified(&self.cfg_path);
        if changed == self.cfg_changed {
            return;
        }
        self.cfg_changed = changed;
        let fresh = match Config::load(&self.cfg_path) {
            Ok(fresh) => fresh,
            Err(e) => return eprintln!("{e}; лишаю попередні налаштування"),
        };
        let old = std::mem::replace(&mut self.cfg, fresh);
        self.policy.max_interval = Duration::from_secs(self.cfg.max_interval.into());
        if !self.cfg.autoconnect {
            self.policy.stop();
        } else if !old.autoconnect && !self.is_connected() {
            self.policy.started(Instant::now());
        }
        if (&old.address, &old.name_match) != (&self.cfg.address, &self.cfg.name_match) && self.call.is_none()
        {
            self.device = None;
        }
        eprintln!("налаштування оновлено");
    }

    async fn tick(&mut self) {
        self.reload_config();
        if self.device.is_none() {
            self.find_device().await;
        }
        self.sync_mic().await;
        let Some(device) = self.device.clone() else { return };
        if device.connected && !self.sleeping {
            self.tick_connected(&device).await;
        } else if self.policy.is_due(Instant::now()) && !self.connecting {
            if self.paused() {
                self.policy.postpone(Instant::now());
            } else {
                self.try_connect(&device).await;
            }
        }
    }

    async fn tick_connected(&mut self, device: &Device) {
        if self.adopt_mic
            && let Some(source) = self.microphone(&device.address).await
        {
            self.adopt_mic = !system::set_default_source(&source).await;
        }
        if self.mic.as_ref().is_some_and(|m| m.is_stereo()) {
            if system::mic_is_healthy(&device.address).await {
                // міг перезапуститися WirePlumber або миттєво перепідключитися навушники
                system::forbid_call_mode(&self.store.dir, &device.address).await;
            }
            system::move_listeners(&device.address).await;
        }
        if self.cfg.make_default && self.route_until.is_some_and(|until| Instant::now() < until) {
            self.route(&device.address).await;
        }
        let voice = hci::links(device.adapter_index())
            .is_ok_and(|links| links.iter().any(|l| l.address == device.address && l.is_voice()));
        let now = unix_time();
        self.check_mic(device).await;
        self.check_stereo(now).await;
        match &self.call {
            None if voice => self.start_call(&device.address).await,
            Some(_) if !voice => self.end_call("ended").await,
            Some(call) if now - call.window_started >= f64::from(self.cfg.sample_seconds) => {
                self.sample(device, now).await;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn call_counts_only_after_startup() {
        let mut call = Call::new(100.0);
        let lost = |seq| format!("spa.bluez5.source.media [x]: lost packets:2 ({seq} -> {})", seq + 2);
        call.feed(&Line::Audio(100.5, lost(1)));
        call.feed(&Line::Audio(105.0, lost(700)));
        call.feed(&Line::Kernel("Bluetooth: hci0: corrupted SCO packet".into()));
        let end = call.summary("ended", 116.0);
        assert_eq!((end.lost, end.seconds, end.loss_percent, end.kernel_corrupted), (2, 16.0, 0.1, 1));
    }

    #[tokio::test]
    async fn recent_loss_ignores_old_and_startup() {
        let mut call = Call::new(100.0);
        for i in 0..100 {
            call.feed(&Line::Lost((103.0 + f64::from(i) * 0.01, 1, 1)));
        }
        assert_eq!(call.recent_loss(100.0, 108.5), None, "ще замало даних");
        assert_eq!(call.recent_loss(100.0, 109.0), Some(12.5));
        assert_eq!(call.recent_loss(100.0, 115.0), Some(0.0));
        assert_eq!(call.recent_loss(101.0, 109.0), None, "режим увімкнено посеред розмови");
    }

    #[test]
    fn lowest_known_value() {
        assert_eq!(lower(None, Some(3)), Some(3));
        assert_eq!(lower(Some(2), None), Some(2));
        assert_eq!(lower(Some(2), Some(-3)), Some(-3));
        assert_eq!(lower::<u8>(None, None), None);
    }
}
