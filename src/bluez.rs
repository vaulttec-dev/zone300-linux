//! Навушники й адаптер у `BlueZ`.

use std::collections::HashMap;

use zbus::Connection;
use zbus::fdo::ObjectManagerProxy;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use crate::config::Config;

pub const BLUEZ: &str = "org.bluez";
pub const DEVICE: &str = "org.bluez.Device1";
pub const ADAPTER: &str = "org.bluez.Adapter1";
pub const BATTERY: &str = "org.bluez.Battery1";
pub const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub path: String,
    pub address: String,
    pub connected: bool,
}

impl Device {
    pub fn adapter(&self) -> &str {
        self.path.rsplit_once('/').map_or("", |(adapter, _)| adapter)
    }

    /// Номер адаптера в ядрі: `/org/bluez/hci0/dev_…` → 0.
    pub fn adapter_index(&self) -> u16 {
        self.adapter().rsplit_once("hci").and_then(|(_, n)| n.parse().ok()).unwrap_or(0)
    }
}

fn text(props: &HashMap<String, OwnedValue>, name: &str) -> String {
    props.get(name).and_then(|v| v.downcast_ref::<String>().ok()).unwrap_or_default()
}

fn flag(props: &HashMap<String, OwnedValue>, name: &str) -> bool {
    props.get(name).and_then(|v| v.downcast_ref::<bool>().ok()).unwrap_or_default()
}

/// Чи це ті навушники, які просить конфігурація.
fn matches(cfg: &Config, props: &HashMap<String, OwnedValue>) -> bool {
    let wanted = if cfg.address.is_empty() {
        text(props, "Name").contains(&cfg.name_match)
    } else {
        text(props, "Address").eq_ignore_ascii_case(&cfg.address)
    };
    wanted && flag(props, "Paired")
}

pub async fn find(bus: &Connection, cfg: &Config) -> zbus::Result<Option<Device>> {
    let manager = ObjectManagerProxy::new(bus, BLUEZ, "/").await?;
    let objects = manager.get_managed_objects().await?;
    let device = |(path, mut interfaces): (OwnedObjectPath, HashMap<_, _>)| {
        let props = interfaces.remove(DEVICE)?;
        matches(cfg, &props).then(|| Device {
            path: path.to_string(),
            address: text(&props, "Address"),
            connected: flag(&props, "Connected"),
        })
    };
    Ok(objects.into_iter().find_map(device))
}

/// Перепідключає лише голосову частину навушників; музика при цьому не переривається.
pub async fn reconnect_handsfree(bus: &Connection, path: &str) -> zbus::Result<()> {
    const HANDSFREE: &str = "0000111e-0000-1000-8000-00805f9b34fb";
    bus.call_method(Some(BLUEZ), path, Some(DEVICE), "DisconnectProfile", &HANDSFREE).await?;
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    bus.call_method(Some(BLUEZ), path, Some(DEVICE), "ConnectProfile", &HANDSFREE).await?;
    Ok(())
}

pub async fn get<T>(bus: &Connection, path: &str, interface: &str, property: &str) -> Option<T>
where
    T: TryFrom<OwnedValue>,
{
    let reply = bus.call_method(Some(BLUEZ), path, Some(PROPERTIES), "Get", &(interface, property)).await;
    reply.ok()?.body().deserialize::<OwnedValue>().ok()?.try_into().ok()
}

#[cfg(test)]
mod tests {
    use zbus::zvariant::Value;

    use super::*;

    fn props(items: &[(&str, Value)]) -> HashMap<String, OwnedValue> {
        items.iter().map(|(k, v)| ((*k).to_owned(), v.try_to_owned().unwrap())).collect()
    }

    #[test]
    fn picks_paired_headset() {
        let named = |name: &str, paired: bool| {
            props(&[
                ("Name", name.into()),
                ("Address", "A1:02:03:04:05:06".into()),
                ("Paired", paired.into()),
            ])
        };
        let cfg = Config::default();
        assert!(matches(&cfg, &named("Zone 300", true)));
        assert!(!matches(&cfg, &named("Zone 300", false)));
        assert!(!matches(&cfg, &named("Колонка", true)));
        let by_address = Config { address: "a1:02:03:04:05:06".into(), ..cfg };
        assert!(matches(&by_address, &named("Перейменовані", true)));
    }

    #[test]
    fn adapter_from_path() {
        let path = "/org/bluez/hci1/dev_A1_02_03_04_05_06".into();
        let device = Device { path, address: String::new(), connected: false };
        assert_eq!((device.adapter(), device.adapter_index()), ("/org/bluez/hci1", 1));
    }
}
