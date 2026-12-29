//! Звіт із журналу подій.

use std::fmt::Write;

use chrono::{DateTime, Local};

use crate::losses::{self, Loss};
use crate::store::{CallEnd, Event, Record};

/// Орієнтовні межі, підібрані за замірами в docs/research.md, а не за стандартом.
const NOTICEABLE: f64 = 0.5;
const BAD: f64 = 1.0;

/// Частина дзвінка з однаковою позначкою (`zone300 mark`).
#[derive(Debug, Default)]
struct Segment {
    label: Option<String>,
    seconds: f64,
    losses: Vec<Loss>,
}

#[derive(Debug)]
struct Call {
    start: f64,
    stereo: bool,
    segments: Vec<Segment>,
    end: Option<CallEnd>,
}

fn calls(records: &[Record]) -> Vec<Call> {
    let mut result: Vec<Call> = vec![];
    let mut label = None;
    let mut open = false;
    for record in records {
        match &record.event {
            Event::Mark { text } => label = Some(text.clone()).filter(|t| !t.is_empty()),
            Event::CallStart { stereo, .. } => {
                result.push(Call { start: record.t, stereo: *stereo, segments: vec![], end: None });
                open = true;
            }
            Event::CallSample { since, losses, .. } if open => {
                let Some(call) = result.last_mut() else { continue };
                if call.segments.last().is_none_or(|s| s.label != label) {
                    call.segments.push(Segment { label: label.clone(), ..Segment::default() });
                }
                if let Some(segment) = call.segments.last_mut() {
                    segment.seconds += record.t - since;
                    segment.losses.extend(losses);
                }
            }
            Event::CallEnd(end) if open => {
                if let Some(call) = result.last_mut() {
                    call.end = Some(end.clone());
                }
                open = false;
            }
            _ => {}
        }
    }
    result
}

fn hints(end: &CallEnd, mic_level: u8) -> Vec<String> {
    let mut out = vec![];
    if let Some(ms) = end.rhythm_ms {
        out.push(format!(
            "пакети губляться з рівним кроком {ms:.0} мс: канал регулярно забирає щось інше, \
             наприклад другий підключений пристрій"
        ));
    }
    if end.scanning {
        out.push(
            "під час дзвінка йшов пошук Bluetooth-пристроїв: закрийте вікно налаштувань Bluetooth".into(),
        );
    }
    if let Some(mic) = end.mic_min
        && mic + 10 < mic_level
    {
        out.push(format!("програма знижувала рівень мікрофона до {mic}%"));
    }
    if end.why == "disconnected" {
        out.push("дзвінок обірвався разом зі зв'язком".into());
    }
    out
}

pub fn clock(t: f64, format: &str) -> String {
    let time = DateTime::from_timestamp_millis((t * 1000.0) as i64).unwrap_or_default();
    time.with_timezone(&Local).format(format).to_string()
}

fn quality(percent: f64) -> &'static str {
    if percent < NOTICEABLE {
        "добре"
    } else if percent < BAD {
        "може бути чутно"
    } else {
        "погано"
    }
}

fn reason(code: &str) -> &str {
    match code {
        "timeout" => "зв'язок обірвався",
        "remote" => "від'єдналися самі навушники",
        "local" => "від'єднано з комп'ютера",
        "stalled" => "канал завис",
        "suspend" => "комп'ютер заснув",
        "authentication" => "помилка автентифікації",
        "unknown" => "причина невідома",
        other => other,
    }
}

fn last<T>(items: &[T], limit: usize) -> &[T] {
    &items[items.len().saturating_sub(limit)..]
}

fn or_dash<T: ToString>(value: Option<T>) -> String {
    value.map_or_else(|| "—".into(), |v| v.to_string())
}

const STAMP: &str = "%d.%m %H:%M:%S";

fn render_call(out: &mut String, call: &Call, mic_level: u8) -> std::fmt::Result {
    let start = clock(call.start, STAMP);
    if let Some(end) = &call.end {
        writeln!(
            out,
            "{start}  {:.1} хв  втрати {:.2}% ({})  мікрофон від {}%  сигнал від {}{}",
            end.seconds / 60.0,
            end.loss_percent,
            quality(end.loss_percent),
            or_dash(end.mic_min),
            or_dash(end.rssi_min),
            if call.stereo { "  якісний звук" } else { "" },
        )?;
        for hint in hints(end, mic_level) {
            writeln!(out, "    • {hint}")?;
        }
    } else {
        writeln!(out, "{start}  дзвінок без завершення (триває або службу вбито)")?;
    }
    if call.segments.iter().all(|s| s.label.is_none()) {
        return Ok(());
    }
    for segment in &call.segments {
        let lost = losses::lost(&segment.losses);
        write!(
            out,
            "    [{}] {:.0} с: втрачено {lost}, {:.2}%",
            segment.label.as_deref().unwrap_or("без позначки"),
            segment.seconds,
            losses::loss_percent(lost, segment.seconds),
        )?;
        if let Some((ms, _)) = losses::rhythm(&segment.losses) {
            write!(out, ", рівний крок {ms:.0} мс")?;
        }
        writeln!(out)?;
    }
    Ok(())
}

fn render_drops(out: &mut String, records: &[Record], limit: usize) -> std::fmt::Result {
    let drops: Vec<_> = records
        .iter()
        .filter_map(|r| match &r.event {
            Event::Disconnected { reason, in_call, idle_seconds } => {
                Some((r.t, reason, *in_call, *idle_seconds))
            }
            _ => None,
        })
        .collect();
    if !drops.is_empty() {
        writeln!(out, "\nВід'єднання:")?;
    }
    for (t, code, in_call, idle) in last(&drops, limit) {
        let place = match idle {
            _ if *in_call => "  посеред дзвінка".into(),
            Some(idle) => format!("  через {:.1} хв без звуку", *idle as f64 / 60.0),
            None => String::new(),
        };
        writeln!(out, "{}  {}{place}", clock(*t, STAMP), reason(code))?;
    }
    Ok(())
}

pub fn render(records: &[Record], limit: usize, mic_level: u8) -> String {
    let mut out = String::new();
    let found = calls(records);
    if found.is_empty() {
        out.push_str("Дзвінків у журналі ще немає.\n");
    }
    for call in last(&found, limit) {
        render_call(&mut out, call, mic_level).expect("запис у рядок не дає помилок");
    }
    render_drops(&mut out, records, limit).expect("запис у рядок не дає помилок");
    out
}

/// Дзвінки, досить довгі, щоб судити про якість: (час завершення, підсумок).
#[cfg(feature = "window")]
pub fn recent(records: &[Record], limit: usize) -> Vec<(f64, CallEnd)> {
    const MIN_SECONDS: f64 = 20.0;
    let ends = records.iter().rev().filter_map(|r| match &r.event {
        Event::CallEnd(end) if end.seconds >= MIN_SECONDS => Some((r.t, end.clone())),
        _ => None,
    });
    ends.take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::losses::tests::load;

    fn at(t: f64, event: Event) -> Record {
        Record { t, event }
    }

    fn mark(t: f64, text: &str) -> Record {
        at(t, Event::Mark { text: text.into() })
    }

    fn sample(since: f64, fixture: &str) -> Record {
        let window = load(fixture);
        let event = Event::CallSample {
            since,
            lost: window.lost(),
            losses: window.losses,
            plc: 0,
            decode_errors: 0,
            underruns: 0,
            rssi: None,
            mic: None,
            scanning: false,
        };
        at(since + 45.0, event)
    }

    fn start(t: f64) -> Record {
        at(
            t,
            Event::CallStart {
                mic_before: Some(53),
                battery: None,
                default_is_headset: true,
                stereo: false,
                noise_suppression: 0,
            },
        )
    }

    #[test]
    fn marks_split_call() {
        let end = CallEnd {
            why: "ended".into(),
            seconds: 91.0,
            loss_percent: 0.99,
            rhythm_ms: Some(498.7),
            mic_min: Some(59),
            rssi_min: Some(-32),
            scanning: true,
            ..CallEnd::default()
        };
        let drop = Event::Disconnected { reason: "remote".into(), in_call: false, idle_seconds: Some(600) };
        let records = [
            mark(0.0, "телефон увімкнено"),
            start(5.0),
            sample(5.0, "call-phone-on.log"),
            mark(51.0, "телефон вимкнено"),
            sample(52.0, "call-phone-off.log"),
            at(100.0, Event::CallEnd(end)),
            at(700.0, drop),
        ];
        let text = render(&records, 10, 100);
        for part in [
            "499 мс",
            "до 59%",
            "пошук Bluetooth",
            "10.0 хв без звуку",
            "[телефон увімкнено] 45 с: втрачено 103",
            "[телефон вимкнено] 45 с: втрачено 16",
        ] {
            assert!(text.contains(part), "немає «{part}» у\n{text}");
        }
    }

    #[test]
    fn unfinished_and_empty() {
        assert!(render(&[], 5, 100).contains("ще немає"));
        assert!(render(&[start(0.0)], 5, 100).contains("без завершення"));
    }
}
