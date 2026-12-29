//! Сокети Bluetooth: у стандартній бібліотеці їх немає.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

/// "A1:02:…" → байти у зворотному порядку, як їх зберігає ядро.
pub fn parse_address(text: &str) -> io::Result<[u8; 6]> {
    let bytes: Option<Vec<u8>> = text.split(':').rev().map(|b| u8::from_str_radix(b, 16).ok()).collect();
    bytes
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("неправильна адреса {text}")))
}

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 { Err(io::Error::last_os_error()) } else { Ok(result) }
}

pub struct Socket(File);

impl Socket {
    pub fn new(kind: libc::c_int, protocol: libc::c_int) -> io::Result<Self> {
        // SAFETY: аргументи — числа; отриманий дескриптор одразу переходить у власність OwnedFd.
        let fd = unsafe {
            OwnedFd::from_raw_fd(check(libc::socket(
                libc::AF_BLUETOOTH,
                kind | libc::SOCK_CLOEXEC,
                protocol,
            ))?)
        };
        Ok(Self(File::from(fd)))
    }

    /// `address` — структура `sockaddr_*` саме цього протоколу.
    pub fn connect<T: Copy>(&self, address: &T, timeout: Duration) -> io::Result<()> {
        // Для Bluetooth цей час обмежує і саме підключення.
        self.set_timeout(libc::SO_SNDTIMEO, timeout)?;
        let size = size_of::<T>() as libc::socklen_t;
        // SAFETY: address живе до кінця виклику, а розмір — саме цієї структури.
        check(unsafe { libc::connect(self.0.as_raw_fd(), std::ptr::from_ref(address).cast(), size) })?;
        Ok(())
    }

    pub fn set_option<T: Copy>(&self, level: libc::c_int, name: libc::c_int, value: &T) -> io::Result<()> {
        let size = size_of::<T>() as libc::socklen_t;
        let value = std::ptr::from_ref(value).cast();
        // SAFETY: value живе до кінця виклику, а розмір — саме цієї структури.
        check(unsafe { libc::setsockopt(self.0.as_raw_fd(), level, name, value, size) })?;
        Ok(())
    }

    fn set_timeout(&self, option: libc::c_int, timeout: Duration) -> io::Result<()> {
        let value = libc::timeval {
            tv_sec: timeout.as_secs().cast_signed(),
            // нуль означав би «чекати вічно»
            tv_usec: i64::from(timeout.subsec_micros().max(1)),
        };
        self.set_option(libc::SOL_SOCKET, option, &value)
    }

    pub fn set_read_timeout(&self, timeout: Duration) -> io::Result<()> {
        self.set_timeout(libc::SO_RCVTIMEO, timeout)
    }
}

impl Read for Socket {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.read(buffer)
    }
}

impl Write for Socket {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_is_reversed() {
        assert_eq!(parse_address("A1:02:03:04:05:06").unwrap(), [6, 5, 4, 3, 2, 0xA1]);
        for bad in ["", "A1:02", "A1:02:03:04:05:06:07", "мак"] {
            assert!(parse_address(bad).is_err(), "{bad}");
        }
    }
}
