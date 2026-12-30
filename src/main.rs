//! Навушники Logitech Zone 300 під Linux: налаштування, автопідключення й журнал якості дзвінків.

mod bluetooth;
mod bluez;
mod centurion;
mod config;
mod daemon;
mod hci;
mod headset;
mod losses;
mod mic;
mod mictest;
mod policy;
mod report;
mod store;
mod system;
#[cfg(feature = "window")]
mod window;

use std::fs;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::config::Config;
use crate::headset::{Headset, Setting};
use crate::store::{Event, Store, unix_time};

/// Навушники Logitech Zone 300 під Linux
#[derive(Parser)]
#[command(version, disable_help_subcommand = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Вікно налаштувань
    #[cfg(feature = "window")]
    Window,
    /// Стан служби й навушників
    Status,
    /// Налаштування, що лежать у навушниках
    Settings,
    /// Змінити налаштування навушників: zone300 set sleep 30
    Set {
        name: Setting,
        /// Число, on/off або 5 чисел від -100 до 100 для equalizer
        #[arg(required = true, allow_negative_numbers = true)]
        value: Vec<String>,
    },
    /// Записати 5 секунд голосу й відразу відтворити
    Test,
    /// Якість дзвінків і від'єднання
    Report {
        /// Скільки останніх показати
        #[arg(short, default_value_t = 10)]
        n: usize,
    },
    /// Сирі події журналу, JSON
    Events {
        #[arg(short, default_value_t = 30)]
        n: usize,
    },
    /// Позначити умови досліду: zone300 mark телефон вимкнено; без тексту — прибрати позначку
    Mark { text: Vec<String> },
    /// Не підключати навушники автоматично
    Pause {
        /// На скільки хвилин; без числа — до resume
        #[arg(value_parser = minutes)]
        minutes: Option<f64>,
    },
    /// Знову підключати автоматично
    Resume,
    /// Запустити службу (це робить systemd)
    Daemon,
    /// Повернути системі звичайні налаштування, якщо службу вбито
    #[command(hide = true)]
    Cleanup,
}

fn minutes(text: &str) -> Result<f64, String> {
    match text.parse::<f64>() {
        Ok(n) if n > 0.0 && n.is_finite() => Ok(n),
        _ => Err("потрібне додатне число хвилин".into()),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("zone300: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(command: Command) -> Result<(), String> {
    #[cfg(feature = "window")]
    if matches!(command, Command::Window) {
        return window::run().map_err(|e| e.to_string());
    }
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
    runtime.map_err(|e| e.to_string())?.block_on(run_async(command))
}

async fn run_async(command: Command) -> Result<(), String> {
    let cfg = Config::load(&config::path())?;
    let store = Store::new(config::state_dir(), u64::from(cfg.keep_mb) << 20).map_err(|e| e.to_string())?;
    let paused = store.dir.join("paused");
    match command {
        #[cfg(feature = "window")]
        Command::Window => unreachable!("вікно запускається окремо"),
        Command::Daemon => daemon::Daemon::run(cfg, store).await.map_err(|e| e.to_string())?,
        Command::Cleanup => {
            system::log_losses(false).await;
            system::allow_call_mode(&store.dir).await;
        }
        Command::Status => status(&cfg, &store).await,
        Command::Settings => {
            let values = open(&cfg).await?.read();
            for setting in Setting::ALL {
                let value =
                    values.settings.get(&setting).map_or("не підтримується".into(), ToString::to_string);
                println!("{} ({}): {value}", setting.title(), setting.key());
            }
            for (title, value) in [("Заряд, %", values.battery), ("Підключених пристроїв", values.hosts)]
            {
                println!("{title}: {}", value.map_or("невідомо".into(), |v| v.to_string()));
            }
        }
        Command::Set { name, value } => {
            let value = name.parse(&value).map_err(|e| e.to_string())?;
            let done = open(&cfg).await?.write(name, value).map_err(|e| e.to_string())?;
            println!("{}: {done}", name.title());
        }
        Command::Test => test(&cfg).await?,
        Command::Report { n } => print!("{}", report::render(&store.read(), n.max(1), cfg.mic_level)),
        Command::Events { n } => {
            let lines = store.lines();
            for line in &lines[lines.len().saturating_sub(n.max(1))..] {
                println!("{line}");
            }
        }
        Command::Mark { text } => {
            let text = text.join(" ");
            println!(
                "{}",
                if text.is_empty() {
                    "Позначку прибрано."
                } else {
                    "Позначку записано."
                }
            );
            store.write(Event::Mark { text }).map_err(|e| e.to_string())?;
        }
        Command::Pause { minutes } => {
            let until = minutes.map(|m| (unix_time() + m * 60.0).to_string()).unwrap_or_default();
            fs::write(&paused, until).map_err(|e| e.to_string())?;
            println!(
                "Автопідключення вимкнено{}.",
                minutes.map(|m| format!(" на {m} хв")).unwrap_or_default()
            );
        }
        Command::Resume => {
            let _ = fs::remove_file(&paused); // могло й не бути паузи
            println!("Автопідключення ввімкнено.");
        }
    }
    Ok(())
}

/// Адреса підключених навушників.
async fn connected(cfg: &Config) -> Result<String, String> {
    let bus = zbus::Connection::system().await.map_err(|e| e.to_string())?;
    match bluez::find(&bus, cfg).await.map_err(|e| e.to_string())? {
        Some(device) if device.connected => Ok(device.address),
        _ => Err("навушники не підключено".into()),
    }
}

async fn open(cfg: &Config) -> Result<Headset, String> {
    let address = connected(cfg).await?;
    Headset::open(&address, config::headset_backup()).map_err(|e| e.to_string())
}

async fn test(cfg: &Config) -> Result<(), String> {
    let address = connected(cfg).await?;
    if headset::in_call(&address) {
        return Err("триває дзвінок, перевірте мікрофон після нього".into());
    }
    let loudness = mictest::run_on(&address, cfg, |step| match step {
        mictest::Step::Preparing => println!("Вмикаю мікрофон…"),
        mictest::Step::Recording(left) => println!("Говоріть: {left}"),
        mictest::Step::Playing => println!("Слухайте запис."),
    });
    println!("Результат: {}.", loudness.await?.text());
    Ok(())
}

async fn status(cfg: &Config, store: &Store) {
    println!("Служба: {}", if system::service_active().await { "працює" } else { "не працює" });
    let on = cfg.autoconnect && !store.dir.join("paused").exists();
    println!("Автопідключення: {}", if on { "ввімкнено" } else { "вимкнено" });
    let last = store.read().into_iter().rev().find_map(|r| {
        let what = match r.event {
            Event::Connected { .. } => "навушники підключено",
            Event::Disconnected { .. } => "навушники від'єднано",
            Event::CallStart { .. } => "дзвінок почався",
            Event::CallEnd(_) => "дзвінок завершився",
            _ => return None,
        };
        Some((r.t, what))
    });
    if let Some((t, what)) = last {
        println!("Остання подія: {} {what}", report::clock(t, "%d.%m %H:%M:%S"));
    }
    println!("Журнал: {}", store.path().display());
}
