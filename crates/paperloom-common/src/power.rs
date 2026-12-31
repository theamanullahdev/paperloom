//! Hears from the kernel when the computer is plugged in or unplugged, or
//! its battery's charge changes (Linux).

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

pub struct Power(Option<OwnedFd>);

impl Power {
    /// Not possible everywhere (inside Flatpak, say): then nothing is ever
    /// heard, and the battery is only looked at on the regular check.
    pub fn listen() -> Self {
        const FROM_KERNEL: u32 = 1;
        // SAFETY: a new descriptor, ours alone, bound to a live address of the size given.
        unsafe {
            let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, libc::NETLINK_KOBJECT_UEVENT);
            if fd < 0 {
                return Self(None);
            }
            let fd = OwnedFd::from_raw_fd(fd);
            let mut address: libc::sockaddr_nl = std::mem::zeroed();
            address.nl_family = libc::AF_NETLINK as u16;
            address.nl_groups = FROM_KERNEL;
            let bound = libc::bind(fd.as_raw_fd(), std::ptr::from_ref(&address).cast(), size_of_val(&address) as u32) == 0;
            Self(bound.then_some(fd))
        }
    }

    pub fn fd(&self) -> Option<RawFd> {
        self.0.as_ref().map(AsRawFd::as_raw_fd)
    }

    /// Whether anything about the power supply changed since the last call.
    pub fn changed(&self) -> bool {
        let Some(fd) = self.fd() else { return false };
        let mut changed = false;
        let mut message = [0u8; 4096];
        loop {
            // SAFETY: fills at most the length of a live buffer.
            let length = unsafe { libc::recv(fd, message.as_mut_ptr().cast(), message.len(), 0) };
            if length <= 0 {
                return changed;
            }
            changed |= message[..length as usize].split(|byte| *byte == 0).any(|line| line == b"SUBSYSTEM=power_supply");
        }
    }
}
