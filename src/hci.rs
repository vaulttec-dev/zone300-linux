//! З'єднання Bluetooth, які бачить ядро. Працює без root.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

const HCIGETCONNLIST: libc::Ioctl = 0x8004_48D4;
const BTPROTO_HCI: libc::c_int = 1;
const MAX_LINKS: usize = 20;
const LINK_SIZE: usize = 16;

#[derive(Debug, PartialEq, Eq)]
pub struct HciLink {
    pub address: String,
    kind: u8,
    /// Чи з'єднання ініціював комп'ютер.
    pub outgoing: bool,
}

impl HciLink {
    /// Голосовий канал (SCO, eSCO) існує лише під час дзвінка.
    pub fn is_voice(&self) -> bool {
        matches!(self.kind, 0 | 2)
    }

    pub fn is_acl(&self) -> bool {
        self.kind == 1
    }
}

/// `struct hci_conn_list_req`: номер адаптера, кількість і масив `struct hci_conn_info`
/// (номер каналу u16, адреса [u8; 6], тип u8, напрям u8, стан u16, режим u32).
fn parse(buffer: &[u8]) -> Vec<HciLink> {
    let count = usize::from(u16::from_ne_bytes([buffer[2], buffer[3]]));
    let link = |info: &[u8; LINK_SIZE]| HciLink {
        address: info[2..8].iter().rev().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":"),
        kind: info[8],
        outgoing: info[9] != 0,
    };
    buffer[4..].as_chunks::<LINK_SIZE>().0.iter().take(count).map(link).collect()
}

pub fn links(adapter: u16) -> io::Result<Vec<HciLink>> {
    let mut buffer = [0u8; 4 + LINK_SIZE * MAX_LINKS];
    buffer[..2].copy_from_slice(&adapter.to_ne_bytes());
    buffer[2..4].copy_from_slice(&(MAX_LINKS as u16).to_ne_bytes());
    // SAFETY: аргументи — сталі; отриманий дескриптор одразу переходить у власність OwnedFd.
    let socket = unsafe {
        let fd = libc::socket(libc::AF_BLUETOOTH, libc::SOCK_RAW | libc::SOCK_CLOEXEC, BTPROTO_HCI);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        OwnedFd::from_raw_fd(fd)
    };
    // SAFETY: у буфері місце саме на MAX_LINKS записів, і цю кількість передано ядру.
    if unsafe { libc::ioctl(socket.as_raw_fd(), HCIGETCONNLIST, buffer.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(parse(&buffer))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kernel_list() {
        let mut buffer = [0u8; 4 + 2 * LINK_SIZE];
        buffer[2..4].copy_from_slice(&1u16.to_ne_bytes());
        buffer[4..14].copy_from_slice(&[4, 0, 6, 5, 4, 3, 2, 0xA1, 2, 0]);
        let expected = HciLink { address: "A1:02:03:04:05:06".into(), kind: 2, outgoing: false };
        assert_eq!(parse(&buffer), [expected]);
    }
}
