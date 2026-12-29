//! Голосовий канал навушників напряму, повз `PipeWire`.
//!
//! `PipeWire` на час розмови перемикає навушники в режим дзвінка, і звук у них стає вузьким і моно.
//! Самі ж навушники вміють тримати голосовий канал поруч із музикою, тому відкриваємо його тут.

use std::ffi::{c_int, c_ulong, c_void};
use std::io;
use std::time::Duration;

use crate::bluetooth::{Socket, parse_address};

const BTPROTO_SCO: c_int = 2;
const SOL_BLUETOOTH: c_int = 274;
const BT_VOICE: c_int = 11;
/// Дані йдуть як є: кодує й розкодовує mSBC не адаптер, а програма.
const VOICE_TRANSPARENT: u16 = 0x0003;

/// Кадр mSBC у каналі: заголовок H2 (2 байти), 57 байтів звуку, порожній байт.
const PACKET: usize = 60;
const SOUND: std::ops::Range<usize> = 2..59;
/// Чотири номери кадру по колу.
const NUMBERS: [u8; 4] = [0x08, 0x38, 0xC8, 0xF8];
/// Після стількох зіпсованих кадрів поспіль шукаємо межі заново.
const RESYNC: u32 = 12;

/// `struct sockaddr_sco` з ядра.
#[derive(Clone, Copy)]
#[repr(C)]
struct SockaddrSco {
    family: libc::sa_family_t,
    address: [u8; 6],
}

/// Відкриває голосовий канал. Навушники мають бути підключені.
pub fn connect(address: &str) -> io::Result<Socket> {
    let family = libc::AF_BLUETOOTH as libc::sa_family_t;
    let target = SockaddrSco { family, address: parse_address(address)? };
    let socket = Socket::new(libc::SOCK_SEQPACKET, BTPROTO_SCO)?;
    socket.set_option(SOL_BLUETOOTH, BT_VOICE, &VOICE_TRANSPARENT)?;
    socket.connect(&target, Duration::from_secs(5))?;
    socket.set_read_timeout(Duration::from_secs(1))?;
    Ok(socket)
}

/// Ріже потік каналу на кадри. Загублений кадр адаптер заповнює нулями, тож межі не зсуваються.
#[derive(Default)]
pub struct Frames {
    buffer: Vec<u8>,
    synced: bool,
    bad: u32,
}

fn is_frame(packet: &[u8]) -> bool {
    packet[0] == 1 && NUMBERS.contains(&packet[1]) && packet[2] == 0xAD
}

impl Frames {
    /// Кадри, які зібралися з нових даних; `None` — кадр загублено.
    pub fn feed(&mut self, data: &[u8], mut take: impl FnMut(Option<&[u8]>)) {
        self.buffer.extend_from_slice(data);
        let mut at = 0;
        while self.buffer.len() - at >= PACKET {
            let packet = &self.buffer[at..at + PACKET];
            if is_frame(packet) {
                (self.synced, self.bad) = (true, 0);
                take(Some(&packet[SOUND]));
                at += PACKET;
            } else if self.synced {
                self.bad += 1;
                self.synced = self.bad < RESYNC;
                take(None);
                at += PACKET;
            } else {
                at += 1;
            }
        }
        self.buffer.drain(..at);
    }
}

type Init = unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int;
type Decode =
    unsafe extern "C" fn(*mut c_void, *const c_void, usize, *mut c_void, usize, *mut usize) -> isize;
type Finish = unsafe extern "C" fn(*mut c_void);

pub const FRAME: usize = 120; // 7,5 мс на 16 кГц

/// Декодер mSBC із системної `libsbc`: її вже має кожен, у кого `PipeWire` працює з Bluetooth.
pub struct Decoder {
    /// `sbc_t` займає 32 байти; тримаємо в купі, щоб адреса не змінювалася.
    state: Box<[u64; 32]>,
    decode: Decode,
    finish: Finish,
}

impl Decoder {
    pub fn new() -> io::Result<Self> {
        let missing = || io::Error::other("немає бібліотеки libsbc.so.1");
        let mut state = Box::new([0u64; 32]);
        // SAFETY: сигнатури відповідають sbc.h; бібліотеку ніколи не вивантажуємо.
        unsafe {
            let library = libc::dlopen(c"libsbc.so.1".as_ptr(), libc::RTLD_NOW);
            if library.is_null() {
                return Err(missing());
            }
            let [init, decode, finish] = [c"sbc_init_msbc", c"sbc_decode", c"sbc_finish"]
                .map(|name| libc::dlsym(library, name.as_ptr()));
            if init.is_null() || decode.is_null() || finish.is_null() {
                return Err(missing());
            }
            let init = std::mem::transmute::<*mut c_void, Init>(init);
            if init(state.as_mut_ptr().cast(), 0) != 0 {
                return Err(io::Error::other("libsbc не запустилася"));
            }
            Ok(Self {
                state,
                decode: std::mem::transmute::<*mut c_void, Decode>(decode),
                finish: std::mem::transmute::<*mut c_void, Finish>(finish),
            })
        }
    }

    /// `None`, якщо кадр пошкоджено (не зійшлася контрольна сума).
    pub fn decode(&mut self, frame: &[u8]) -> Option<[f32; FRAME]> {
        let mut pcm = [0i16; FRAME];
        let mut written = 0;
        // SAFETY: усі довжини — справжні розміри переданих буферів.
        let used = unsafe {
            (self.decode)(
                self.state.as_mut_ptr().cast(),
                frame.as_ptr().cast(),
                frame.len(),
                pcm.as_mut_ptr().cast(),
                size_of_val(&pcm),
                &raw mut written,
            )
        };
        (usize::try_from(used) == Ok(frame.len()) && written == size_of_val(&pcm))
            .then(|| pcm.map(|s| f32::from(s) / 32768.0))
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: стан створено sbc_init_msbc і більше не використовується.
        unsafe { (self.finish)(self.state.as_mut_ptr().cast()) }
    }
}

const HISTORY: usize = 512;
const PATTERN: usize = 96; // 6 мс: за таким відрізком шукаємо схоже місце в минулому
/// Після пропуску декодеру бракує хвоста попереднього кадру, і перші відліки спотворені.
const RECOVERY: usize = 36;
const BLEND: usize = 32;
/// Після стількох утрачених кадрів поспіль голос стихає повністю.
const FADE_FRAMES: f32 = 6.0;

/// Домальовує втрачені кадри: знаходить у щойно сказаному схожий період голосу й продовжує його.
pub struct Concealer {
    history: [f32; HISTORY],
    /// На якій відстані в минулому шматок, що повторюємо.
    period: usize,
    lost: u32,
}

impl Concealer {
    pub fn new() -> Self {
        Self { history: [0.0; HISTORY], period: 0, lost: 0 }
    }

    fn best_period(&self) -> usize {
        let recent = &self.history[HISTORY - PATTERN..];
        let similarity = |period: &usize| {
            let past = &self.history[HISTORY - PATTERN - period..HISTORY - period];
            let product: f32 = recent.iter().zip(past).map(|(a, b)| a * b).sum();
            let energy: f32 = past.iter().map(|x| x * x).sum();
            product / (energy + 1e-6).sqrt()
        };
        // 40…400 Гц: від низького чоловічого голосу до дитячого
        (40..=400).max_by(|a, b| similarity(a).total_cmp(&similarity(b))).unwrap_or(FRAME)
    }

    /// Продовження голосу на `count` відліків.
    fn extend(&self, count: usize) -> Vec<f32> {
        let cycle = &self.history[HISTORY - self.period..];
        cycle.iter().copied().cycle().take(count).collect()
    }

    fn remember(&mut self, frame: &[f32; FRAME]) {
        self.history.copy_within(FRAME.., 0);
        self.history[HISTORY - FRAME..].copy_from_slice(frame);
    }

    pub fn next(&mut self, frame: Option<[f32; FRAME]>) -> [f32; FRAME] {
        let mut out = [0.0; FRAME];
        if let Some(good) = frame {
            out = good;
            if self.lost > 0 {
                // плавно повертаємося від домальованого до справжнього
                for (i, old) in self.extend(RECOVERY + BLEND).into_iter().enumerate() {
                    let new = (i + 1).saturating_sub(RECOVERY) as f32 / (BLEND + 1) as f32;
                    out[i] = good[i] * new + old * (1.0 - new);
                }
                self.lost = 0;
            }
        } else {
            if self.lost == 0 {
                self.period = self.best_period();
            }
            let from = self.gain();
            self.lost += 1;
            let to = self.gain();
            if from > 0.0 {
                // Історія вже містить попередні домальовані кадри зі стиханням, тож множимо лише на приріст.
                let step = to / from;
                for (i, old) in self.extend(FRAME).into_iter().enumerate() {
                    out[i] = old * (1.0 + (step - 1.0) * i as f32 / FRAME as f32);
                }
            }
        }
        self.remember(&out);
        out
    }

    fn gain(&self) -> f32 {
        (1.0 - self.lost.saturating_sub(1) as f32 / FADE_FRAMES).max(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(number: usize, fill: u8) -> Vec<u8> {
        let mut packet = vec![fill; PACKET];
        packet[..3].copy_from_slice(&[1, NUMBERS[number % 4], 0xAD]);
        packet
    }

    #[test]
    fn finds_frames_and_losses() {
        let mut stream = vec![0; 131]; // початок каналу: нулі, межі невідомі
        for n in 0..6 {
            stream.extend(if n == 3 { vec![0; PACKET] } else { packet(n, 7) });
        }
        let (mut frames, mut got) = (Frames::default(), vec![]);
        for chunk in stream.chunks(72) {
            frames.feed(chunk, |f| got.push(f.map(<[u8]>::len)));
        }
        assert_eq!(got, [Some(57), Some(57), Some(57), None, Some(57), Some(57)]);
    }

    #[test]
    fn finds_frames_again_after_shift() {
        let (mut frames, mut good) = (Frames::default(), 0);
        let mut stream: Vec<u8> = (0..5).flat_map(|n| packet(n, 7)).collect();
        stream.extend([0; 17]);
        stream.extend((0..40).flat_map(|n| packet(n, 7)));
        frames.feed(&stream, |f| good += u32::from(f.is_some()));
        assert!(good >= 5 + 40 - RESYNC - 1, "{good}");
    }

    fn voice(i: usize) -> f32 {
        let t = i as f32 / 16_000.0 * std::f32::consts::TAU;
        0.3 * (150.0 * t).sin() + 0.15 * (300.0 * t).sin() + 0.1 * (1200.0 * t).sin()
    }

    #[test]
    fn conceals_single_loss() {
        let mut concealer = Concealer::new();
        let mut worst = 0f32;
        for n in 0..40 {
            let frame: [f32; FRAME] = std::array::from_fn(|i| voice(n * FRAME + i));
            let out = concealer.next((n % 10 != 9).then_some(frame));
            if n > 8 {
                worst = out.iter().zip(frame).map(|(a, b)| (a - b).abs()).fold(worst, f32::max);
            }
        }
        assert!(worst < 0.08, "похибка {worst}"); // сам голос має розмах 0,5
    }

    #[test]
    fn long_loss_fades_to_silence() {
        let mut concealer = Concealer::new();
        for n in 0..10 {
            concealer.next(Some(std::array::from_fn(|i| voice(n * FRAME + i))));
        }
        let last = (0..12).map(|_| concealer.next(None)).last().unwrap();
        assert!(last.iter().all(|x| x.abs() < 1e-3));
    }

    /// Кадр тиші, закодований libsbc.
    const SILENCE: &str = concat!(
        "ad0000c500000000776db6dddb6db776db6dddb6db776db6dddb6db776",
        "db6dddb6db776db6dddb6db776db6dddb6db776db6dddb6db776db6c"
    );

    #[test]
    fn decodes_and_rejects_damaged() {
        let bytes = |i| u8::from_str_radix(&SILENCE[i..i + 2], 16).unwrap();
        let mut frame: Vec<u8> = (0..SILENCE.len()).step_by(2).map(bytes).collect();
        let mut decoder = Decoder::new().unwrap();
        let pcm = decoder.decode(&frame).unwrap();
        assert!(pcm.iter().all(|x| x.abs() < 1e-3));
        frame[4] ^= 0xFF;
        assert!(decoder.decode(&frame).is_none());
    }
}
