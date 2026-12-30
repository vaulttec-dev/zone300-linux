//! Доступ до `PipeWire`, `WirePlumber` і журналу ядра через їхні програми. Усе працює без root.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use tokio::process::Command;
use tokio::time::timeout;

use crate::config::Config;
use crate::mic;

const LOG_NORMAL: &str = "2";
const LOG_LOSSES: &str = "2,spa.bluez5.source.media:4";

/// Вивід програми; `None`, якщо її немає, вона зависла або завершилася з помилкою.
async fn run(program: &str, args: &[&str]) -> Option<String> {
    let mut command = Command::new(program);
    command.args(args).env("LC_ALL", "C").kill_on_drop(true);
    let output = timeout(Duration::from_secs(3), command.output()).await.ok()?.ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Сповіщення на робочому столі.
pub async fn notify(title: &str, text: &str) {
    let send = async {
        let bus = zbus::Connection::session().await?;
        let hints: HashMap<&str, zbus::zvariant::Value> = HashMap::new();
        let body = ("Zone 300", 0u32, "audio-headset", title, text, &[] as &[&str], hints, -1i32);
        let (name, path) = ("org.freedesktop.Notifications", "/org/freedesktop/Notifications");
        bus.call_method(Some(name), path, Some(name), "Notify", &body).await.map(|_| ())
    };
    if let Ok(Err(e)) = timeout(Duration::from_secs(3), send).await {
        eprintln!("не вдалося показати сповіщення: {e}");
    }
}

/// Чи ядро щойно саме закрило завислий канал. `BlueZ` показує це як від'єднання з комп'ютера.
pub async fn link_stalled() -> bool {
    let args = ["-k", "-q", "-o", "cat", "--since=-15s", "--grep=stalled connection"];
    run("journalctl", &args).await.is_some_and(|out| !out.is_empty())
}

pub async fn rssi(address: &str) -> Option<i32> {
    let out = run("hcitool", &["rssi", address]).await?;
    out.split_once("value: ")?.1.trim().parse().ok()
}

/// Ім'я вузла навушників у виводі `pactl list ... short`.
pub fn pick_node(listing: &str, prefix: &str, address: &str) -> Option<String> {
    let address = address.to_uppercase();
    let underscored = address.replace(':', "_");
    let mut names = listing.lines().filter_map(|line| line.split('\t').nth(1));
    let found = names.find(|name| {
        let upper = name.to_uppercase();
        name.starts_with(prefix)
            && !name.ends_with(".monitor")
            && (upper.contains(&address) || upper.contains(&underscored))
    });
    found.map(str::to_owned)
}

/// Мікрофон, з якого пишуть програми: наш після шумоподавлення, а якщо його немає — самі навушники.
pub async fn mic_source(address: &str) -> Option<String> {
    let sources = run("pactl", &["list", "sources", "short"]).await?;
    let ours = sources.lines().any(|line| line.split('\t').nth(1) == Some(mic::SOURCE));
    if ours { Some(mic::SOURCE.into()) } else { pick_node(&sources, "bluez_input", address) }
}

/// Переводить програми з мікрофона самих навушників на наш: у режимі якісного звуку той мовчить.
pub async fn move_listeners(address: &str) {
    let sources = run("pactl", &["list", "sources", "short"]).await.unwrap_or_default();
    let outputs = run("pactl", &["list", "source-outputs", "short"]).await.unwrap_or_default();
    for listener in listeners(&sources, &outputs, address) {
        run("pactl", &["move-source-output", listener, mic::SOURCE]).await;
    }
}

/// Чи пише щось із самих навушників: програма або наше шумоподавлення для неї.
pub async fn headset_mic_in_use(address: &str) -> bool {
    let sources = run("pactl", &["list", "sources", "short"]).await.unwrap_or_default();
    let outputs = run("pactl", &["list", "source-outputs", "short"]).await.unwrap_or_default();
    !listeners(&sources, &outputs, address).is_empty()
}

/// Номери записів, які йдуть із мікрофона самих навушників.
fn listeners<'a>(sources: &str, outputs: &'a str, address: &str) -> Vec<&'a str> {
    let headset = pick_node(sources, "bluez_input", address);
    let row = sources.lines().find(|line| line.split('\t').nth(1) == headset.as_deref());
    let Some(source) = row.filter(|_| headset.is_some()).and_then(|line| line.split('\t').next()) else {
        return vec![];
    };
    let columns = |line: &'a str| line.split_once('\t').map(|(id, rest)| (id, rest.split('\t').next()));
    outputs.lines().filter_map(columns).filter(|(_, from)| *from == Some(source)).map(|(id, _)| id).collect()
}

/// Мікрофон самих навушників.
pub async fn headset_mic(address: &str) -> Option<String> {
    pick_node(&run("pactl", &["list", "sources", "short"]).await?, "bluez_input", address)
}

pub async fn speaker_sink(address: &str) -> Option<String> {
    pick_node(&run("pactl", &["list", "sinks", "short"]).await?, "bluez_output", address)
}

/// Типові вихід і мікрофон.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Defaults {
    pub sink: Option<String>,
    pub source: Option<String>,
}

pub async fn defaults() -> Defaults {
    let clean = |out: Option<String>| out.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    Defaults {
        sink: clean(run("pactl", &["get-default-sink"]).await),
        source: clean(run("pactl", &["get-default-source"]).await),
    }
}

pub async fn set_default_source(source: &str) -> bool {
    run("pactl", &["set-default-source", source]).await.is_some()
}

pub async fn set_defaults(sink: &str, source: &str) -> bool {
    let sink_ok = run("pactl", &["set-default-sink", sink]).await.is_some();
    set_default_source(source).await && sink_ok
}

/// «Volume: front-left: 65536 / 100% / 0.00 dB» → 100
fn first_percent(out: &str) -> Option<u8> {
    let before = out.split_once('%')?.0;
    before.rsplit([' ', '/']).next()?.parse().ok()
}

pub async fn mic_level(source: &str) -> Option<u8> {
    first_percent(&run("pactl", &["get-source-volume", source]).await?)
}

pub async fn set_mic_level(source: &str, percent: u8) {
    run("pactl", &["set-source-volume", source, &format!("{percent}%")]).await;
}

/// Чи пише `WirePlumber` про кожен втрачений голосовий пакет.
pub async fn log_losses(on: bool) {
    run("wpctl", &["set-log-level", if on { LOG_LOSSES } else { LOG_NORMAL }]).await;
}

/// Чи `WirePlumber` сам перемикає навушники в режим дзвінка, коли програма вмикає їхній мікрофон.
const AUTOSWITCH: &str = "bluetooth.autoswitch-to-headset-profile";
/// Файл-позначка: автоперемикання вимкнули ми, а не людина.
const AUTOSWITCH_OFF: &str = "autoswitch-off";

async fn autoswitch() -> bool {
    run("wpctl", &["settings", AUTOSWITCH]).await.is_some_and(|out| out.contains("true"))
}

/// Чи встигла служба застосувати налаштування мікрофона.
pub async fn mic_matches(address: &str, cfg: &Config) -> bool {
    let ours = mic_source(address).await.as_deref() == Some(mic::SOURCE);
    ours == cfg.own_mic() && autoswitch().await != cfg.music_with_mic
}

/// Чи є в навушників постійний мікрофон, через який `WirePlumber` вмикає і вимикає режим дзвінка.
/// Без нього програми не бачать мікрофона або навушники після розмови лишаються в режимі дзвінка.
///
/// `WirePlumber` створює його один раз, щойно навушники підключилися, і лише з увімкненим автоперемиканням.
pub async fn mic_is_healthy(address: &str) -> bool {
    let Some(sources) = run("pactl", &["list", "sources", "short"]).await else { return true };
    has_permanent_mic(&sources, address) || !autoswitch().await
}

/// Мікрофон самого режиму дзвінка називається інакше: з підкресленнями й номером.
fn has_permanent_mic(sources: &str, address: &str) -> bool {
    sources
        .lines()
        .any(|l| l.split('\t').nth(1).and_then(|n| n.strip_prefix("bluez_input.")) == Some(address))
}

/// Виводить навушники з режиму дзвінка, якщо вони в ньому застрягли.
pub async fn leave_call_mode(address: &str) {
    let card = format!("bluez_card.{}", address.replace(':', "_"));
    let cards = run("pactl", &["list", "cards"]).await.unwrap_or_default();
    if active_profile(&cards, &card).is_some_and(|p| p.starts_with("headset")) {
        run("pactl", &["set-card-profile", &card, "a2dp-sink"]).await;
    }
}

/// Лишає навушники в режимі якісного звуку, хай би що робили програми. Діє до [`allow_call_mode`].
pub async fn forbid_call_mode(state: &Path, address: &str) {
    if autoswitch().await && fs::write(state.join(AUTOSWITCH_OFF), "").is_ok() {
        run("wpctl", &["settings", AUTOSWITCH, "false"]).await;
    }
    leave_call_mode(address).await;
}

pub async fn allow_call_mode(state: &Path) {
    let marker = state.join(AUTOSWITCH_OFF);
    if marker.exists() && run("wpctl", &["settings", AUTOSWITCH, "true"]).await.is_some() {
        let _ = fs::remove_file(marker); // лишиться — спробуємо ще раз наступного разу
    }
}

/// Активний профіль картки у виводі `pactl list cards`.
fn active_profile<'a>(cards: &'a str, card: &str) -> Option<&'a str> {
    let ours =
        cards.split("\n\n").find(|c| c.lines().any(|l| l.trim().strip_prefix("Name: ") == Some(card)))?;
    ours.lines().find_map(|line| line.trim().strip_prefix("Active Profile: "))
}

pub async fn service_active() -> bool {
    run("systemctl", &["--user", "is-active", "--quiet", "zone300"]).await.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_headset_node() {
        let listing = "1\talsa_input.usb\tPipeWire\n\
            2\tbluez_output.A1:02:03:04:05:06.monitor\tPipeWire\n\
            3\tbluez_input.FF:02:03:04:05:06\tPipeWire\n\
            4\tbluez_input.A1_02_03_04_05_06.0\tPipeWire\n";
        let address = "a1:02:03:04:05:06";
        assert_eq!(pick_node(listing, "bluez_input", address).unwrap(), "bluez_input.A1_02_03_04_05_06.0");
        assert_eq!(pick_node(listing, "bluez_output", address), None);
    }

    #[test]
    fn reads_volume() {
        assert_eq!(first_percent("Volume: mono: 57672 /  88% / -3.33 dB"), Some(88));
        assert_eq!(
            first_percent("Volume: front-left: 65536 / 100% / 0.00 dB,   front-right: 0 / 0%"),
            Some(100)
        );
        assert_eq!(first_percent("No such entity"), None);
    }

    #[test]
    fn listeners_of_headset_mic() {
        let sources = "7\talsa_input\tPipeWire\n82\tbluez_input.A1:02\tPipeWire\n83\tzone300_mic\tPipeWire\n";
        let outputs = "9\t82\t5\tPipeWire\n10\t83\t5\tPipeWire\n11\t7\t-\tPipeWire\n12\t82\t-\tPipeWire\n";
        assert_eq!(listeners(sources, outputs, "A1:02"), ["9", "12"]);
        assert!(listeners("7\talsa_input\tPipeWire\n", outputs, "A1:02").is_empty());
    }

    #[test]
    fn permanent_mic_differs_from_call_mic() {
        let call_only = "7\talsa_input\tx\n8\tbluez_input.A1_02.0\tx\n";
        assert!(!has_permanent_mic(call_only, "A1:02"));
        assert!(has_permanent_mic("8\tbluez_input.A1:02\tx\n", "A1:02"));
    }

    #[test]
    fn profile_of_our_card() {
        let cards = "Card #1\n\tName: alsa\n\tActive Profile: off\n\n\
                     Card #2\n\tName: bluez_card.A1\n\tActive Profile: headset-head-unit\n\tPorts:\n";
        assert_eq!(active_profile(cards, "bluez_card.A1"), Some("headset-head-unit"));
        assert_eq!(active_profile(cards, "bluez_card.B2"), None);
    }
}
