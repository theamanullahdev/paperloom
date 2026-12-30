//! The line between the engine and the player it starts (Linux): a pair of
//! connected sockets that keep messages whole and can carry an open file
//! along, which is how a picture is handed over without copying it.
//!
//! A message is one line of text: a word, and the rest.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

pub struct Link(OwnedFd);

/// Longer than any path Linux accepts.
const LONGEST: usize = 8192;

impl Link {
    /// Both ends.
    pub fn pair() -> io::Result<(Self, Self)> {
        let mut fds = [0; 2];
        // SAFETY: fills the two descriptors of a live array, which are then ours.
        unsafe {
            if libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok((Self(OwnedFd::from_raw_fd(fds[0])), Self(OwnedFd::from_raw_fd(fds[1]))))
        }
    }

    /// The end this process was started with as its standard input.
    pub fn from_stdin() -> io::Result<Self> {
        // SAFETY: a copy of a descriptor, which is then ours.
        let fd = unsafe { libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 3) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: just made, and nobody else's.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    pub fn into_stdio(self) -> std::process::Stdio {
        self.0.into()
    }

    pub fn fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }

    pub fn send(&self, word: &str, rest: &str) -> io::Result<()> {
        self.send_with(word, rest, None)
    }

    pub fn send_with(&self, word: &str, rest: &str, file: Option<RawFd>) -> io::Result<()> {
        let text = format!("{word} {rest}");
        let mut part = libc::iovec { iov_base: text.as_ptr().cast_mut().cast(), iov_len: text.len() };
        let mut control = [0u64; 4];
        // SAFETY: an all-zero header is a valid empty one; what is pointed to outlives the call,
        // and `control` is large enough (and aligned) for one descriptor.
        let sent = unsafe {
            let mut header: libc::msghdr = std::mem::zeroed();
            header.msg_iov = &mut part;
            header.msg_iovlen = 1;
            if let Some(file) = file {
                header.msg_control = control.as_mut_ptr().cast();
                header.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as _;
                let message = libc::CMSG_FIRSTHDR(&header);
                (*message).cmsg_level = libc::SOL_SOCKET;
                (*message).cmsg_type = libc::SCM_RIGHTS;
                (*message).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
                libc::CMSG_DATA(message).cast::<RawFd>().write_unaligned(file);
            }
            libc::sendmsg(self.fd(), &header, libc::MSG_NOSIGNAL)
        };
        if sent < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// The next message, if one is there; an error if the other end is gone.
    pub fn receive(&self) -> io::Result<Option<(String, String, Option<OwnedFd>)>> {
        match self.receive_once() {
            // Said once if the other end closed without reading everything.
            // What it wrote before that still waits behind it.
            Err(err) if err.kind() == io::ErrorKind::ConnectionReset => self.receive_once(),
            result => result,
        }
    }

    fn receive_once(&self) -> io::Result<Option<(String, String, Option<OwnedFd>)>> {
        let mut text = [0u8; LONGEST];
        let mut part = libc::iovec { iov_base: text.as_mut_ptr().cast(), iov_len: text.len() };
        let mut control = [0u64; 4];
        // SAFETY: as in `send_with`; a descriptor that arrives is ours alone.
        let (length, file) = unsafe {
            let mut header: libc::msghdr = std::mem::zeroed();
            header.msg_iov = &mut part;
            header.msg_iovlen = 1;
            header.msg_control = control.as_mut_ptr().cast();
            header.msg_controllen = size_of_val(&control) as _;
            let length = libc::recvmsg(self.fd(), &mut header, libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC);
            let message = if length > 0 { libc::CMSG_FIRSTHDR(&header) } else { std::ptr::null_mut() };
            let file = (!message.is_null() && (*message).cmsg_type == libc::SCM_RIGHTS).then(|| OwnedFd::from_raw_fd(libc::CMSG_DATA(message).cast::<RawFd>().read_unaligned()));
            (length, file)
        };
        match length {
            0 => Err(io::ErrorKind::UnexpectedEof.into()),
            length if length > 0 => {
                let text = String::from_utf8_lossy(&text[..length as usize]);
                let (word, rest) = text.split_once(' ').unwrap_or((&text, ""));
                Ok(Some((word.to_string(), rest.to_string(), file)))
            }
            _ => {
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Ok(None),
                    _ => Err(err),
                }
            }
        }
    }
}

/// Sleeps until one of `fds` has something to read or `until` is reached
/// (`None`: for as long as it takes). True for each that has.
pub fn wait<const N: usize>(fds: [Option<RawFd>; N], until: Option<std::time::Instant>) -> [bool; N] {
    let mut list = fds.map(|fd| libc::pollfd { fd: fd.unwrap_or(-1), events: libc::POLLIN, revents: 0 });
    let timeout = until.map_or(-1, |until| until.saturating_duration_since(std::time::Instant::now()).as_micros().div_ceil(1000).min(i32::MAX as u128) as i32);
    // SAFETY: a live array of the length given; negative descriptors are skipped.
    let ready = unsafe { libc::poll(list.as_mut_ptr(), N as libc::nfds_t, timeout) };
    list.map(|entry| ready > 0 && entry.revents != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether the other end is gone. It can take a moment to look so: a
    /// program that another test starts holds a copy of it until it runs.
    fn closed(link: &Link) -> bool {
        wait([Some(link.fd())], Some(std::time::Instant::now() + std::time::Duration::from_secs(5)));
        link.receive().is_err()
    }

    #[test]
    fn messages_stay_whole_and_carry_a_file() {
        let (here, there) = Link::pair().unwrap();
        assert!(there.receive().unwrap().is_none());
        here.send("load", "/a b/c.mp4").unwrap();
        here.send("quit", "").unwrap();
        let (_, pipe_end) = Link::pair().unwrap();
        here.send_with("still", "4 5", Some(pipe_end.fd())).unwrap();
        assert_eq!(wait([Some(there.fd()), None], None), [true, false]);
        let next = || there.receive().unwrap().unwrap();
        let (word, rest, file) = next();
        assert_eq!((word.as_str(), rest.as_str(), file.is_none()), ("load", "/a b/c.mp4", true));
        assert_eq!(next().0, "quit");
        let (word, rest, file) = next();
        assert_eq!((word.as_str(), rest.as_str(), file.is_some()), ("still", "4 5", true));
        drop(here);
        assert!(closed(&there));
    }

    /// A player that can't set itself up ends without reading its orders; why
    /// must still arrive.
    #[test]
    fn last_words_arrive_even_if_ours_went_unread() {
        let (here, there) = Link::pair().unwrap();
        here.send("load", "clip.mp4").unwrap();
        there.send("failed", "no display").unwrap();
        drop(there);
        assert_eq!(here.receive().unwrap().map(|(word, rest, _)| (word, rest)), Some(("failed".into(), "no display".into())));
        assert!(closed(&here));
    }
}
