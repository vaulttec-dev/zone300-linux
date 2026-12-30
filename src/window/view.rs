//! Розмітка вікна.

use cosmic::iced::{Alignment, Length};
use cosmic::widget::settings::{self, item, section};
use cosmic::widget::{self, button, column, dropdown, icon, row, slider, spin_button, text, vertical_slider};
use cosmic::{Element, theme};

use super::model::Link;
use super::{App, ConfigValue, Message};
use crate::headset::{BANDS, SIDETONE_MAX, SLEEP_CHOICES, Setting, Value};
use crate::mic;
use crate::mictest::{self, Step};
use crate::report;

const BAND_NAMES: [&str; BANDS] = ["Низькі", "Нижні середні", "Середні", "Верхні середні", "Високі"];
const NOISE_LEVELS: [&str; mic::LEVELS as usize] = ["вимкнено", "легке", "середнє", "сильне"];
const PAGE_WIDTH: f32 = 640.0;

pub fn refresh_button(app: &App) -> Element<'_, Message> {
    let ready = app.model.link == Link::Ready && !app.model.busy && app.test.is_none();
    button::icon(icon::from_name("view-refresh-symbolic"))
        .tooltip("Прочитати налаштування знову")
        .on_press_maybe(ready.then_some(Message::Refresh))
        .into()
}

pub fn page(app: &App) -> Element<'_, Message> {
    let mut sections: Vec<Element<Message>> = vec![];
    if let Some(error) = &app.error {
        sections.push(widget::warning(error.as_str()).on_close(Message::CloseError).into());
    }
    sections.push(status(app));
    sections.push(microphone(app));
    if app.model.is_loaded() && app.model.link == Link::Ready {
        sections.push(headset(app));
        if let Some(Value::Bands(bands)) = app.model.get(Setting::Equalizer) {
            sections.push(equalizer(bands));
        }
    }
    sections.push(computer(app));
    sections.push(calls(app));

    let content = widget::container(settings::view_column(sections))
        .max_width(PAGE_WIDTH)
        .padding(theme::spacing().space_m);
    widget::scrollable(widget::container(content).center_x(Length::Fill)).height(Length::Fill).into()
}

fn status(app: &App) -> Element<'_, Message> {
    let model = &app.model;
    let (title, description) = match model.link {
        _ if app.test.is_some() => ("Підключено", "Перевіряю мікрофон".into()),
        Link::Unknown => ("Шукаю навушники…", String::new()),
        Link::Away => ("Не підключено", "Увімкніть навушники поруч із комп'ютером".into()),
        Link::Call => ("Триває дзвінок", "Налаштування навушників відкриються після нього".into()),
        Link::Ready => {
            let description = match model.hosts() {
                None if model.busy => "Читаю налаштування…".into(),
                None => "Налаштування не прочитано".into(),
                Some(1) => "Лише до цього комп'ютера".into(),
                Some(n) => format!("Одночасно до пристроїв: {n}"),
            };
            ("Підключено", description)
        }
    };
    let battery = model.battery().map(|b| format!("заряд {b}%")).unwrap_or_default();
    section().add(item::builder(title).description(description).control(text(battery))).into()
}

fn microphone(app: &App) -> Element<'_, Message> {
    let description = match (app.test, app.loudness) {
        (Some(Step::Preparing), _) => "Вмикаю мікрофон…".into(),
        (Some(Step::Recording(left)), _) => format!("Говоріть, ще {left} с"),
        (Some(Step::Playing), _) => "Слухайте, так вас чують інші".into(),
        (None, Some(loudness)) => format!("Готово: {}", loudness.text()),
        (None, None) => {
            format!("Говоріть {} секунд, і запис одразу прозвучить у навушниках", mictest::SECONDS)
        }
    };
    let free = app.test.is_none() && app.model.link == Link::Ready && !app.model.busy;
    let start = button::suggested("Тест").on_press_maybe(free.then_some(Message::Test));
    let noise = dropdown(&NOISE_LEVELS[..], Some(app.cfg.noise_suppression.into()), |i| {
        Message::SetConfig("noise_suppression", ConfigValue::Number(i as u8)) // рівнів лише кілька
    });
    section()
        .title("Мікрофон")
        .add(item::builder("Перевірка").description(description).control(start))
        .add(
            item::builder("Шумоподавлення")
                .description("Прибирає клавіатуру, вентилятор, вулицю")
                .control(noise),
        )
        .add(
            item::builder("Якісний звук разом із мікрофоном")
                .description("Для ігор. Якщо голос рветься, програма сама вмикає звичайний режим")
                .toggler(app.cfg.music_with_mic, |on| {
                    Message::SetConfig("music_with_mic", ConfigValue::Flag(on))
                }),
        )
        .into()
}

pub fn sleep_label(minutes: u8) -> String {
    match (minutes / 60, minutes % 60) {
        (0, 0) => "ніколи".into(),
        (0, m) => format!("{m} хв"),
        (h, 0) => format!("{h} год"),
        (h, m) => format!("{h} год {m} хв"),
    }
}

/// Варіанти Logi Tune і поточне значення, якщо воно інше.
fn sleep_choices(current: u8) -> Vec<u8> {
    let mut choices = SLEEP_CHOICES.to_vec();
    if !choices.contains(&current) {
        let at = choices.iter().position(|c| *c == 0 || *c > current).unwrap_or(choices.len());
        choices.insert(at, current);
    }
    choices
}

fn headset(app: &App) -> Element<'_, Message> {
    let mut list = section().title("Навушники");
    if let Some(Value::Number(current)) = app.model.get(Setting::Sleep) {
        let choices = sleep_choices(current);
        let labels: Vec<String> = choices.iter().map(|c| sleep_label(*c)).collect();
        let selected = choices.iter().position(|c| *c == current);
        let menu =
            dropdown(labels, selected, move |i| Message::Changed(Setting::Sleep, Value::Number(choices[i])));
        list = list.add(item::builder(Setting::Sleep.title()).control(menu));
    }
    if let Some(Value::Number(level)) = app.model.get(Setting::Sidetone) {
        let control = row::with_children(vec![
            slider(0..=SIDETONE_MAX, level, |v| Message::Changed(Setting::Sidetone, Value::Number(v)))
                .width(Length::Fixed(180.0))
                .into(),
            text(level.to_string()).width(Length::Fixed(24.0)).into(),
        ])
        .spacing(theme::spacing().space_xs)
        .align_y(Alignment::Center);
        let builder = item::builder(Setting::Sidetone.title())
            .description("Щоб у розмові не говорити заголосно. Інші цього не чують");
        list = list.add(builder.control(control));
    }
    for (setting, description) in [
        (Setting::Voice, "«Підключено», «Мікрофон вимкнено» тощо"),
        (Setting::RotateMute, "Піднятий мікрофон не чує"),
    ] {
        if let Some(Value::Flag(on)) = app.model.get(setting) {
            let toggled = move |on| Message::Changed(setting, Value::Flag(on));
            list = list.add(item::builder(setting.title()).description(description).toggler(on, toggled));
        }
    }
    list.into()
}

fn equalizer<'a>(bands: [i8; BANDS]) -> Element<'a, Message> {
    let set = |bands| Message::Changed(Setting::Equalizer, Value::Bands(bands));
    let slot = |i: usize| -> Element<'a, Message> {
        let control = vertical_slider(-100..=100i16, i16::from(bands[i]), move |v| {
            let mut changed = bands;
            changed[i] = v as i8; // межі повзунка вміщаються в i8
            set(changed)
        });
        column::with_children(vec![
            control.step(5i16).height(Length::Fixed(140.0)).into(),
            text(bands[i].to_string()).into(),
            text::caption(BAND_NAMES[i]).align_x(Alignment::Center).into(),
        ])
        .spacing(theme::spacing().space_xxs)
        .align_x(Alignment::Center)
        .width(Length::Fill)
        .into()
    };
    let flat = [0; BANDS];
    let reset = button::standard("Вирівняти").on_press_maybe((bands != flat).then(|| set(flat)));
    section()
        .title("Еквалайзер")
        .add(row::with_children((0..BANDS).map(slot)).width(Length::Fill))
        .add(item::builder("Скинути еквалайзер").description("Усі смуги на нулі").control(reset))
        .into()
}

fn computer(app: &App) -> Element<'_, Message> {
    let flag = |key| move |on| Message::SetConfig(key, ConfigValue::Flag(on));
    let level = app.cfg.mic_level;
    let mic = spin_button(format!("{level}%"), level, 5, 0, 100, |v| {
        Message::SetConfig("mic_level", ConfigValue::Number(v))
    });
    section()
        .title("Цей комп'ютер")
        .add(
            item::builder("Підключати автоматично")
                .description("Коли навушники ввімкнено поруч")
                .toggler(app.cfg.autoconnect, flag("autoconnect")),
        )
        .add(
            item::builder("Перемикати звук на навушники")
                .description("Щойно вони підключаться")
                .toggler(app.cfg.make_default, flag("make_default")),
        )
        .add(
            item::builder("Гучність мікрофона на початку дзвінка")
                .description("0% — не змінювати")
                .control(mic),
        )
        .into()
}

fn calls(app: &App) -> Element<'_, Message> {
    let list = section().title("Останні дзвінки");
    if app.calls.is_empty() {
        return list.add(text("Записів ще немає")).into();
    }
    let rows = app.calls.iter().map(|(t, end)| {
        let minutes = (end.seconds / 60.0).round().max(1.0);
        let title = format!("{}, {minutes} хв", report::clock(*t, "%d.%m %H:%M"));
        let lost = format!("втрачено {}% голосу", end.loss_percent).replace('.', ",");
        settings::item(title, text(lost))
    });
    list.extend(rows).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_labels() {
        let labels = [0, 5, 60, 90, 240].map(sleep_label);
        assert_eq!(labels, ["ніколи", "5 хв", "1 год", "1 год 30 хв", "4 год"]);
    }

    #[test]
    fn unusual_sleep_value_is_kept_in_order() {
        assert_eq!(sleep_choices(30), SLEEP_CHOICES);
        assert_eq!(sleep_choices(45), [5, 10, 15, 30, 45, 60, 120, 180, 240, 0]);
        assert_eq!(sleep_choices(250), [5, 10, 15, 30, 60, 120, 180, 240, 250, 0]);
    }
}
