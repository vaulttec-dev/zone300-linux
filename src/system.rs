//! Доступ до `PipeWire`, `WirePlumber` і журналу ядра через їхні програми. Усе працює без root.

use std::time::Duration;

use tokio::process::Command;
use tokio::time::timeout;

const LOG_NORMAL: &str = "2";
const LOG_LOSSES: &str = "2,spa.bluez5.source.media:4";

/// Вивід програми; `None`, якщо її немає, вона зависла або завершилася з помилкою.
async fn run(program: &str, args: &[&str]) -> Option<String> {
    let mut command = Command::new(program);
    command.args(args).env("LC_ALL", "C").kill_on_drop(true);
    let output = timeout(Duration::from_secs(3), command.output()).await.ok()?.ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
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
fn pick_node(listing: &str, prefix: &str, address: &str) -> Option<String> {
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

pub async fn mic_source(address: &str) -> Option<String> {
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

pub async fn set_defaults(sink: &str, source: &str) -> bool {
    let sink_ok = run("pactl", &["set-default-sink", sink]).await.is_some();
    run("pactl", &["set-default-source", source]).await.is_some() && sink_ok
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
}
