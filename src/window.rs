//! Вікно налаштувань: самі навушники, перевірка мікрофона, поведінка на цьому комп'ютері, останні дзвінки.

mod model;
mod view;

use std::os::unix::process::CommandExt;
use std::sync::LazyLock;
use std::time::Duration;

use cosmic::app::{Core, Settings, Task};
use cosmic::iced::{Size, Subscription, time};
use cosmic::{Application, ApplicationExt, Element, executor};
use futures_util::stream;
use tokio::sync::{OnceCell, mpsc};
use zbus::Connection;

use self::model::{Link, Model};
use crate::config::{self, Config};
use crate::headset::{self, Headset, Setting, Value, Values};
use crate::mictest::{self, Loudness, Step};
use crate::store::{CallEnd, Event, Record, Store};
use crate::{bluez, report, system};

const POLL: Duration = Duration::from_secs(3);
/// Скільки чекати після останнього руху повзунка, перш ніж записати.
const SETTLE: Duration = Duration::from_millis(600);
const SHOWN_CALLS: usize = 3;

/// Те з журналу служби, що видно у вікні.
#[derive(Clone, Debug, Default)]
pub struct Journal {
    calls: Vec<(f64, CallEnd)>,
    /// Коли служба востаннє вимкнула якісний звук із мікрофоном і скільки відсотків голосу губилося.
    stereo_off: Option<(f64, f64)>,
}

impl Journal {
    fn of(records: &[Record]) -> Self {
        let stereo_off = records.iter().rev().find_map(|r| match r.event {
            Event::StereoOff { loss_percent } => Some((r.t, loss_percent)),
            _ => None,
        });
        Self { calls: report::recent(records, SHOWN_CALLS), stereo_off }
    }
}

#[derive(Clone, Debug)]
pub enum Message {
    Poll,
    Polled { address: Option<String>, link: Link },
    CallsLoaded(Journal),
    ServiceChecked(bool),
    Refresh,
    Read(Result<Values, String>),
    Changed(Setting, Value),
    Settled(u64),
    Written { done: Vec<(Setting, Value)>, error: Option<String> },
    SetConfig(&'static str, ConfigValue),
    Test,
    TestStep(Step),
    TestDone(Result<Loudness, String>),
    CloseError,
}

#[derive(Clone, Copy, Debug)]
pub enum ConfigValue {
    Flag(bool),
    Number(u8),
}

pub struct App {
    core: Core,
    cfg: Config,
    model: Model,
    error: Option<String>,
    test: Option<Step>,
    loudness: Option<Loudness>,
    journal: Journal,
}

pub fn run() -> cosmic::iced::Result {
    let settings = Settings::default().size(Size::new(620.0, 860.0));
    cosmic::app::run::<App>(settings, ())
}

impl Application for App {
    type Executor = executor::Default;
    type Flags = ();
    type Message = Message;
    const APP_ID: &'static str = "dev.vaulttec.zone300";

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn init(core: Core, (): ()) -> (Self, Task<Message>) {
        let (cfg, error) = match Config::load(&config::path()) {
            Ok(cfg) => (cfg, None),
            Err(e) => (Config::default(), Some(e)),
        };
        let mut app = Self {
            core,
            cfg,
            model: Model::default(),
            error,
            test: None,
            loudness: None,
            journal: Journal::default(),
        };
        app.set_header_title("Zone 300".into());
        let title = match app.core.main_window_id() {
            Some(id) => app.set_window_title("Zone 300".into(), id),
            None => Task::none(),
        };
        let service = cosmic::task::future(async { Message::ServiceChecked(system::service_active().await) });
        let start = Task::batch([title, service, app.poll(), app.load_calls()]);
        (app, start)
    }

    fn subscription(&self) -> Subscription<Message> {
        time::every(POLL).map(|_| Message::Poll)
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Poll => return self.poll(),
            // Під час перевірки мікрофона навушники самі в режимі дзвінка.
            Message::Polled { link: Link::Call, .. } if self.test.is_some() => {}
            Message::Polled { address, link } => {
                if self.test.is_none() && self.model.is_idle() {
                    restart_if_updated();
                    // Службі теж можна змінювати налаштування.
                    self.cfg = Config::load(&config::path()).unwrap_or(self.cfg.clone());
                }
                let before = self.model.link;
                self.model.polled(address, link);
                let ended = before == Link::Call && link != Link::Call;
                let calls = if ended { self.load_calls() } else { Task::none() };
                return Task::batch([calls, self.exchange()]);
            }
            Message::CallsLoaded(journal) => self.journal = journal,
            Message::ServiceChecked(true) => {}
            Message::CloseError => self.error = None,
            Message::ServiceChecked(false) => {
                self.error = Some("Служба zone300 не працює: навушники не підключатимуться самі.".into());
            }
            Message::Refresh => {
                self.error = None;
                self.model.stale = true;
                return self.exchange();
            }
            Message::Read(result) => {
                // Вдале читання помилку не стирає: після невдалого запису ми самі перечитуємо навушники.
                self.model.read(result.map_err(|e| self.error = Some(e)).ok());
                return self.exchange();
            }
            Message::Changed(setting, value) => {
                self.error = None;
                let generation = self.model.changed(setting, value);
                return cosmic::task::future(async move {
                    tokio::time::sleep(SETTLE).await;
                    Message::Settled(generation)
                });
            }
            Message::Settled(generation) => {
                self.model.settled(generation);
                return self.exchange();
            }
            Message::Written { done, error } => {
                self.model.written(&done, error.is_some());
                self.error = error.or(self.error.take());
                return self.exchange();
            }
            Message::SetConfig(key, value) => self.set_config(key, value),
            Message::Test => return self.start_test(),
            Message::TestStep(step) => self.test = Some(step),
            Message::TestDone(result) => {
                self.test = None;
                match result {
                    Ok(loudness) => self.loudness = Some(loudness),
                    Err(e) => self.error = Some(e),
                }
                return self.exchange(); // те, що змінили під час перевірки
            }
        }
        Task::none()
    }

    fn header_end(&self) -> Vec<Element<'_, Message>> {
        vec![view::refresh_button(self)]
    }

    fn view(&self) -> Element<'_, Message> {
        view::page(self)
    }
}

/// Після оновлення програми відкрите вікно працювало б зі старим кодом, тому відкриваємо його заново.
fn restart_if_updated() {
    let Ok(program) = std::fs::read_link("/proc/self/exe") else { return };
    // Так ядро позначає файл, який замінили на новий.
    if let Some(program) = program.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
        let error = std::process::Command::new(program).arg("window").exec();
        eprintln!("вікно не відкрилося заново: {error}");
    }
}

static BUS: LazyLock<OnceCell<Connection>> = LazyLock::new(OnceCell::new);

async fn look(cfg: Config) -> (Option<String>, Link) {
    let Ok(bus) = BUS.get_or_try_init(Connection::system).await else { return (None, Link::Away) };
    match bluez::find(bus, &cfg).await {
        Ok(Some(device)) if device.connected => {
            let link = if headset::in_call(&device.address) { Link::Call } else { Link::Ready };
            (Some(device.address), link)
        }
        _ => (None, Link::Away),
    }
}

/// Обмін із навушниками блокує потік на секунди, тому йде окремо від вікна.
async fn with_headset<T: Send + 'static>(
    address: String,
    work: impl FnOnce(&mut Headset) -> T + Send + 'static,
) -> Result<T, String> {
    let task = tokio::task::spawn_blocking(move || {
        Headset::open(&address, config::headset_backup()).map(|mut headset| work(&mut headset))
    });
    match task.await {
        Ok(result) => result.map_err(|e| e.to_string()),
        Err(e) => Err(format!("обмін із навушниками обірвався: {e}")),
    }
}

impl App {
    fn poll(&self) -> Task<Message> {
        let cfg = self.cfg.clone();
        cosmic::task::future(async move {
            let (address, link) = look(cfg).await;
            Message::Polled { address, link }
        })
    }

    fn load_calls(&self) -> Task<Message> {
        let limit = u64::from(self.cfg.keep_mb) << 20;
        cosmic::task::future(async move {
            let load = move || {
                let store = Store::new(config::state_dir(), limit);
                store.map(|s| Journal::of(&s.read())).unwrap_or_default()
            };
            Message::CallsLoaded(tokio::task::spawn_blocking(load).await.unwrap_or_default())
        })
    }

    /// Записує зміни або перечитує навушники, якщо це потрібно й можливо саме зараз.
    fn exchange(&mut self) -> Task<Message> {
        if self.test.is_some() {
            return Task::none();
        }
        let Some((address, writes)) = self.model.next_exchange() else { return Task::none() };
        if writes.is_empty() {
            return cosmic::task::future(
                async move { Message::Read(with_headset(address, Headset::read).await) },
            );
        }
        cosmic::task::future(async move {
            let work = move |headset: &mut Headset| {
                let mut done = vec![];
                for (setting, value) in writes {
                    match headset.write(setting, value) {
                        Ok(value) => done.push((setting, value)),
                        Err(e) => return (done, Some(e.to_string())),
                    }
                }
                (done, None)
            };
            let (done, error) = with_headset(address, work).await.unwrap_or_else(|e| (vec![], Some(e)));
            Message::Written { done, error }
        })
    }

    fn set_config(&mut self, key: &'static str, value: ConfigValue) {
        let value: toml_edit::Value = match value {
            ConfigValue::Flag(on) => on.into(),
            ConfigValue::Number(n) => i64::from(n).into(),
        };
        let path = config::path();
        let saved = config::save(&path, key, value).and_then(|()| Config::load(&path));
        match saved {
            Ok(cfg) => self.cfg = cfg,
            Err(e) => self.error = Some(e),
        }
    }

    fn start_test(&mut self) -> Task<Message> {
        let Some(address) = self.model.address.clone().filter(|_| self.test.is_none()) else {
            return Task::none();
        };
        self.test = Some(Step::Preparing);
        (self.loudness, self.error) = (None, None);
        let (tx, rx) = mpsc::unbounded_channel();
        let steps = stream::unfold(rx, |mut rx| async { rx.recv().await.map(|message| (message, rx)) });
        let cfg = self.cfg.clone();
        let run = cosmic::task::future(async move {
            let result = mictest::run_on(&address, &cfg, |step| {
                let _ = tx.send(Message::TestStep(step));
            });
            Message::TestDone(result.await)
        });
        Task::batch([cosmic::task::stream(steps), run])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_stays_until_next_action() {
        let mut app = App {
            core: Core::default(),
            cfg: Config::default(),
            model: Model::default(),
            error: None,
            test: None,
            loudness: None,
            journal: Journal::default(),
        };
        let failed = || Message::Written { done: vec![], error: Some("не вийшло".into()) };
        let _ = app.update(failed());
        let _ = app.update(Message::Read(Ok(Values::default())));
        let _ = app.update(Message::ServiceChecked(true));
        assert_eq!(app.error.as_deref(), Some("не вийшло"));
        let _ = app.update(Message::Changed(Setting::Sleep, Value::Number(30)));
        assert_eq!(app.error, None);
        let _ = app.update(failed());
        let _ = app.update(Message::CloseError);
        assert_eq!(app.error, None);
    }
}
