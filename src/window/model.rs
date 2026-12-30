//! Що показує вікно й коли звертатися до навушників. Без вікна та Bluetooth, щоб це можна було тестувати.

use std::collections::BTreeMap;

use crate::headset::{Setting, Value, Values};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Link {
    #[default]
    Unknown,
    Away,
    Ready,
    Call,
}

#[derive(Debug, Default)]
pub struct Model {
    pub link: Link,
    pub address: Option<String>,
    values: Values,
    /// Зміни, яких ще немає в навушниках.
    drafts: BTreeMap<Setting, Value>,
    /// Те, що зараз записується.
    writing: BTreeMap<Setting, Value>,
    generation: u64,
    /// Людина перестала рухати повзунок, можна писати.
    settled: bool,
    /// Потрібно перечитати навушники.
    pub stale: bool,
    pub busy: bool,
}

impl Model {
    pub fn polled(&mut self, address: Option<String>, link: Link) {
        if link == Link::Ready && self.link != Link::Ready {
            self.stale = true;
        }
        if link == Link::Away {
            // Навушники могли змінити деінде; недописане вже не актуальне.
            self.values = Values::default();
            self.drafts.clear();
        }
        (self.address, self.link) = (address, link);
    }

    pub fn get(&self, setting: Setting) -> Option<Value> {
        let known = self.values.settings.get(&setting)?;
        Some(*self.drafts.get(&setting).or(self.writing.get(&setting)).unwrap_or(known))
    }

    pub fn is_loaded(&self) -> bool {
        !self.values.settings.is_empty()
    }

    pub fn battery(&self) -> Option<u8> {
        self.values.battery
    }

    pub fn hosts(&self) -> Option<u8> {
        self.values.hosts
    }

    /// Повертає номер зміни, з яким слід викликати [`Self::settled`] після паузи.
    pub fn changed(&mut self, setting: Setting, value: Value) -> u64 {
        self.drafts.insert(setting, value);
        self.generation += 1;
        self.settled = false;
        self.generation
    }

    /// Нічого не записуємо й не чекаємо на запис.
    pub fn is_idle(&self) -> bool {
        !self.busy && self.drafts.is_empty()
    }

    pub fn settled(&mut self, generation: u64) {
        self.settled |= generation == self.generation;
    }

    /// Адреса й що записати; порожній список — перечитати.
    pub fn next_exchange(&mut self) -> Option<(String, Vec<(Setting, Value)>)> {
        if self.busy || self.link != Link::Ready {
            return None;
        }
        let address = self.address.clone()?;
        if self.settled && !self.drafts.is_empty() {
            self.writing = std::mem::take(&mut self.drafts);
        } else if !self.stale {
            return None;
        }
        self.busy = true;
        self.stale &= !self.writing.is_empty();
        Some((address, self.writing.iter().map(|(s, v)| (*s, *v)).collect()))
    }

    pub fn read(&mut self, values: Option<Values>) {
        self.busy = false;
        if let Some(values) = values.filter(|_| self.link != Link::Away) {
            self.values = values;
        }
    }

    /// Після помилки показуємо те, що справді лежить у навушниках, тому перечитуємо.
    pub fn written(&mut self, done: &[(Setting, Value)], failed: bool) {
        self.busy = false;
        self.writing.clear();
        self.values.settings.extend(done.iter().copied());
        self.stale |= failed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLEEP: Setting = Setting::Sleep;

    fn number(n: u8) -> Value {
        Value::Number(n)
    }

    fn values(sleep: u8) -> Option<Values> {
        Some(Values { settings: BTreeMap::from([(SLEEP, number(sleep))]), ..Values::default() })
    }

    /// Підключені навушники, з яких уже прочитано таймер 30.
    fn ready() -> Model {
        let mut model = Model::default();
        model.polled(Some("A".into()), Link::Ready);
        assert_eq!(model.next_exchange(), Some(("A".into(), vec![])));
        model.read(values(30));
        assert_eq!(model.next_exchange(), None);
        model
    }

    #[test]
    fn writes_only_after_pause_and_only_last_value() {
        let mut model = ready();
        let first = model.changed(SLEEP, number(10));
        let second = model.changed(SLEEP, number(60));
        model.settled(first);
        assert_eq!(model.next_exchange(), None);
        assert_eq!(model.get(SLEEP), Some(number(60)));
        model.settled(second);
        assert_eq!(model.next_exchange(), Some(("A".into(), vec![(SLEEP, number(60))])));
        assert_eq!(model.get(SLEEP), Some(number(60)));
        model.written(&[(SLEEP, number(60))], false);
        assert_eq!((model.get(SLEEP), model.next_exchange()), (Some(number(60)), None));
    }

    #[test]
    fn change_during_write_is_written_next() {
        let mut model = ready();
        let generation = model.changed(SLEEP, number(60));
        model.settled(generation);
        assert!(model.next_exchange().is_some());
        let generation = model.changed(SLEEP, number(5));
        model.settled(generation);
        assert_eq!(model.next_exchange(), None);
        model.written(&[(SLEEP, number(60))], false);
        assert_eq!(model.get(SLEEP), Some(number(5)));
        assert_eq!(model.next_exchange(), Some(("A".into(), vec![(SLEEP, number(5))])));
    }

    #[test]
    fn failed_write_shows_real_value_and_reads_again() {
        let mut model = ready();
        let generation = model.changed(SLEEP, number(60));
        model.settled(generation);
        model.next_exchange();
        model.written(&[], true);
        assert_eq!(model.get(SLEEP), Some(number(30)));
        assert_eq!(model.next_exchange(), Some(("A".into(), vec![])));
        model.read(None);
        assert_eq!(model.next_exchange(), None, "без нескінченних повторів");
    }

    #[test]
    fn call_postpones_writing() {
        let mut model = ready();
        let generation = model.changed(SLEEP, number(60));
        model.polled(Some("A".into()), Link::Call);
        model.settled(generation);
        assert_eq!(model.next_exchange(), None);
        model.polled(Some("A".into()), Link::Ready);
        assert_eq!(model.next_exchange(), Some(("A".into(), vec![(SLEEP, number(60))])));
    }

    #[test]
    fn disconnect_forgets_everything() {
        let mut model = ready();
        model.changed(SLEEP, number(60));
        model.polled(None, Link::Away);
        assert!(!model.is_loaded());
        assert_eq!((model.get(SLEEP), model.next_exchange()), (None, None));
    }
}
