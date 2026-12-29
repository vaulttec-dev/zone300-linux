//! Протокол Centurion через послідовний порт Bluetooth (RFCOMM).
//!
//! Кадр: 13 | A0 + старші 4 біти довжини | молодші 8 біт | повідомлення | CRC-16 (молодший байт перший)
//! Повідомлення: 00 | індекс функції | номер виклику << 4 | мітка програми | параметри
//! Помилка: 00 | FF | індекс | виклик і мітка | код
//! Звідки це відомо — docs/protocol.md.

use std::fmt;
use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use crate::bluetooth::{Socket, parse_address};

const HEADER: u8 = 0x13;
const FLAGS: u8 = 0xA0;
const SOFTWARE_ID: u8 = 0x0D;
const SERIAL_CHANNEL: u8 = 6;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const BUSY_TIMEOUT: Duration = Duration::from_secs(4);
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// Навушники відповіли помилкою, не відповіли або відповіли незнайомим форматом.
    Protocol(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "навушники не відкрили канал налаштувань: {e}"),
            Self::Protocol(text) => f.write_str(text),
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

pub fn crc16(data: &[u8]) -> u16 {
    data.iter().fold(0xFFFF, |crc, byte| {
        (0..8).fold(
            crc ^ u16::from(*byte),
            |crc, _| {
                if crc & 1 == 1 { (crc >> 1) ^ 0x8408 } else { crc >> 1 }
            },
        )
    })
}

pub fn pack(message: &[u8]) -> Vec<u8> {
    let [high, low] = u16::try_from(message.len()).expect("повідомлення короткі").to_be_bytes();
    assert!(high <= 0x0F, "повідомлення короткі");
    let mut frame = vec![HEADER, FLAGS | high, low];
    frame.extend(message);
    frame.extend(crc16(&frame).to_le_bytes());
    frame
}

/// Вибирає цілі кадри з потоку; недочитане й далі лежить у `buffer`.
pub fn unpack(buffer: &mut Vec<u8>) -> Vec<Vec<u8>> {
    let mut messages = vec![];
    let mut at = 0;
    while let [header, flags, low, ..] = buffer[at..] {
        if header != HEADER || flags & 0xF0 != FLAGS {
            at += 1;
            continue;
        }
        let end = at + 3 + (usize::from(flags & 0x0F) << 8 | usize::from(low));
        if buffer.len() < end + 2 {
            break;
        }
        if crc16(&buffer[at..end]).to_le_bytes() == buffer[end..end + 2] {
            messages.push(buffer[at + 3..end].to_vec());
            at = end + 2;
        } else {
            at += 1;
        }
    }
    buffer.drain(..at);
    messages
}

/// Канал, у якому читання повертає помилку, коли минув час очікування.
pub trait Channel: Read + Write + Send {
    fn set_read_timeout(&mut self, timeout: Duration) -> io::Result<()>;
}

pub struct Link {
    channel: Box<dyn Channel>,
    buffer: Vec<u8>,
}

impl Link {
    pub fn open(address: &str) -> Result<Self, Error> {
        // Ядро ще мить після закриття вважає канал зайнятим; так само, коли його тримає інша програма.
        let deadline = Instant::now() + BUSY_TIMEOUT;
        loop {
            match connect(address, SERIAL_CHANNEL) {
                Err(e) if e.kind() == io::ErrorKind::ResourceBusy && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                result => return Ok(Self::new(Box::new(result?))),
            }
        }
    }

    pub fn new(channel: Box<dyn Channel>) -> Self {
        Self { channel, buffer: vec![] }
    }

    /// Викликає функцію за індексом і повертає параметри відповіді.
    pub fn call(&mut self, index: u8, function: u8, params: &[u8]) -> Result<Vec<u8>, Error> {
        let call = function << 4 | SOFTWARE_ID;
        self.channel.write_all(&pack(&[&[0, index, call], params].concat()))?;
        let deadline = Instant::now() + REPLY_TIMEOUT;
        loop {
            for message in unpack(&mut self.buffer) {
                match message[..] {
                    [_, 0xFF, i, c, code, ..] if (i, c) == (index, call) => {
                        return Err(Error::Protocol(format!("навушники відповіли помилкою {code:#04x}")));
                    }
                    [_, i, c, ref reply @ ..] if (i, c) == (index, call) => return Ok(reply.to_vec()),
                    _ => {} // події та відповіді на старі запити
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::Protocol("навушники не відповіли".into()));
            }
            self.channel.set_read_timeout(left)?;
            let mut chunk = [0; 1024];
            match self.channel.read(&mut chunk) {
                Ok(0) => return Err(Error::Protocol("навушники закрили канал".into())),
                Ok(n) => self.buffer.extend(&chunk[..n]),
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// `struct sockaddr_rc` з ядра.
#[derive(Clone, Copy)]
#[repr(C)]
struct SockaddrRc {
    family: libc::sa_family_t,
    address: [u8; 6],
    channel: u8,
}

const BTPROTO_RFCOMM: libc::c_int = 3;

fn connect(address: &str, channel: u8) -> io::Result<Socket> {
    let family = libc::AF_BLUETOOTH as libc::sa_family_t;
    let target = SockaddrRc { family, address: parse_address(address)?, channel };
    let socket = Socket::new(libc::SOCK_STREAM, BTPROTO_RFCOMM)?;
    socket.connect(&target, CONNECT_TIMEOUT)?;
    Ok(socket)
}

impl Channel for Socket {
    fn set_read_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        Socket::set_read_timeout(self, timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_known_value() {
        // CRC-16/MCRF4XX: 0x8408, початок 0xFFFF, без інверсії наприкінці
        assert_eq!(crc16(b"123456789"), 0x6F91);
    }

    #[test]
    fn frames_survive_splitting() {
        let long = [7; 300];
        let mut stream = pack(b"\0\x01\x02abc");
        let second = pack(&long);
        stream.extend(&second[..10]);
        assert_eq!(unpack(&mut stream), [b"\0\x01\x02abc"]);
        assert_eq!(stream, second[..10]);
        stream.extend(&second[10..]);
        assert_eq!(unpack(&mut stream), [long.to_vec()]);
        assert!(stream.is_empty());
    }

    #[test]
    fn damaged_frame_is_skipped() {
        let mut bad = pack(b"\0\x01\x02abc");
        bad[4] ^= 1;
        let mut stream = [&b"\x13\x99"[..], &bad, &pack(b"\0\x01\x02ok")].concat();
        assert_eq!(unpack(&mut stream), [b"\0\x01\x02ok"]);
    }
}
