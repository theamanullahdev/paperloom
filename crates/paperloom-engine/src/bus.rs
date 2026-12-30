//! A small D-Bus client (Linux): just what the engine needs of it, which is
//! to publish the panel icon (`tray.rs`), to hear about the lock screen
//! (`lock_state.rs`), and to notice a change of desktop theme.
//!
//! Written out here because the engine is always running. A full D-Bus
//! library brings an async runtime, extra threads and megabytes of code; this
//! is one socket that sleeps in the main loop's `poll` with the others.
//!
//! Messages are built with `Writer` and taken apart with `Reader`, which
//! follow the D-Bus specification's marshalling: every value aligned to its
//! own size, counted from the start of the message body.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// Nothing the engine talks about comes near this; a larger message means
/// the stream is broken.
const MAX_MESSAGE: usize = 16 * 1024 * 1024;
/// How long one answer may take before the bus counts as gone.
const PATIENCE: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Call,
    Return,
    Error,
    Signal,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Message {
    kind: u8,
    no_reply: bool,
    pub serial: u32,
    pub reply_to: u32,
    pub path: String,
    pub interface: String,
    pub member: String,
    pub error: String,
    pub sender: String,
    pub signature: String,
    pub body: Vec<u8>,
    big_endian: bool,
}

impl Message {
    pub fn kind(&self) -> Kind {
        match self.kind {
            1 => Kind::Call,
            2 => Kind::Return,
            3 => Kind::Error,
            _ => Kind::Signal,
        }
    }

    pub fn wants_reply(&self) -> bool {
        self.kind() == Kind::Call && !self.no_reply
    }

    pub fn read(&self) -> Reader<'_> {
        Reader { bytes: &self.body, at: 0, big_endian: self.big_endian }
    }
}

// --- Marshalling ------------------------------------------------------------

#[derive(Default)]
pub struct Writer {
    bytes: Vec<u8>,
}

impl Writer {
    fn align(&mut self, to: usize) {
        while !self.bytes.len().is_multiple_of(to) {
            self.bytes.push(0);
        }
    }

    pub fn byte(&mut self, value: u8) -> &mut Self {
        self.bytes.push(value);
        self
    }

    pub fn u32(&mut self, value: u32) -> &mut Self {
        self.align(4);
        self.bytes.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub fn i32(&mut self, value: i32) -> &mut Self {
        self.u32(value as u32)
    }

    pub fn bool(&mut self, value: bool) -> &mut Self {
        self.u32(u32::from(value))
    }

    /// A string or an object path.
    pub fn text(&mut self, value: &str) -> &mut Self {
        self.u32(value.len() as u32);
        self.bytes.extend_from_slice(value.as_bytes());
        self.byte(0)
    }

    pub fn signature(&mut self, value: &str) -> &mut Self {
        self.byte(value.len() as u8);
        self.bytes.extend_from_slice(value.as_bytes());
        self.byte(0)
    }

    /// An array whose elements align to `element` bytes.
    pub fn array(&mut self, element: usize, fill: impl FnOnce(&mut Self)) -> &mut Self {
        self.u32(0);
        let length_at = self.bytes.len() - 4;
        // This padding doesn't count towards the length.
        self.align(element);
        let start = self.bytes.len();
        fill(self);
        let length = (self.bytes.len() - start) as u32;
        self.bytes[length_at..length_at + 4].copy_from_slice(&length.to_le_bytes());
        self
    }

    /// An array of bytes.
    pub fn blob(&mut self, value: &[u8]) -> &mut Self {
        self.u32(value.len() as u32);
        self.bytes.extend_from_slice(value);
        self
    }

    /// The start of a struct or a dictionary entry.
    pub fn group(&mut self) -> &mut Self {
        self.align(8);
        self
    }

    /// One `name: variant` entry of an `a{sv}`; `fill` writes a value of type `signature`.
    pub fn entry(&mut self, name: &str, signature: &str, fill: impl FnOnce(&mut Self)) -> &mut Self {
        self.group().text(name).signature(signature);
        fill(self);
        self
    }
}

/// Reads values in order; `None` when the message is shorter than it says.
pub struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
    big_endian: bool,
}

impl<'a> Reader<'a> {
    fn align(&mut self, to: usize) {
        self.at = self.at.next_multiple_of(to);
    }

    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let taken = self.bytes.get(self.at..self.at.checked_add(count)?)?;
        self.at += count;
        Some(taken)
    }

    pub fn u32(&mut self) -> Option<u32> {
        self.align(4);
        let bytes: [u8; 4] = self.take(4)?.try_into().ok()?;
        Some(if self.big_endian { u32::from_be_bytes(bytes) } else { u32::from_le_bytes(bytes) })
    }

    pub fn i32(&mut self) -> Option<i32> {
        self.u32().map(|value| value as i32)
    }

    pub fn bool(&mut self) -> Option<bool> {
        self.u32().map(|value| value != 0)
    }

    pub fn text(&mut self) -> Option<&'a str> {
        let length = self.u32()? as usize;
        let text = std::str::from_utf8(self.take(length)?).ok()?;
        self.take(1)?;
        Some(text)
    }

    pub fn signature(&mut self) -> Option<&'a str> {
        let length = usize::from(*self.take(1)?.first()?);
        let text = std::str::from_utf8(self.take(length)?).ok()?;
        self.take(1)?;
        Some(text)
    }
}

const FIELD_PATH: u8 = 1;
const FIELD_INTERFACE: u8 = 2;
const FIELD_MEMBER: u8 = 3;
const FIELD_ERROR: u8 = 4;
const FIELD_REPLY_TO: u8 = 5;
const FIELD_DESTINATION: u8 = 6;
const FIELD_SENDER: u8 = 7;
const FIELD_SIGNATURE: u8 = 8;

/// The bytes of one message. `fields` are the text header fields.
fn encode(kind: u8, flags: u8, serial: u32, reply_to: u32, fields: &[(u8, &str)], signature: &str, body: &[u8]) -> Vec<u8> {
    let mut out = Writer::default();
    // Little-endian, the kind, the flags, protocol version 1.
    out.byte(b'l').byte(kind).byte(flags).byte(1).u32(body.len() as u32).u32(serial);
    out.array(8, |out| {
        for (code, value) in fields.iter().filter(|(_, value)| !value.is_empty()) {
            out.group().byte(*code).signature(if *code == FIELD_PATH { "o" } else { "s" }).text(value);
        }
        if reply_to != 0 {
            out.group().byte(FIELD_REPLY_TO).signature("u").u32(reply_to);
        }
        if !signature.is_empty() {
            out.group().byte(FIELD_SIGNATURE).signature("g").signature(signature);
        }
    });
    out.align(8);
    out.bytes.extend_from_slice(body);
    out.bytes
}

/// The first whole message in `bytes` and its length; `Ok(None)` if more has
/// to arrive first.
fn decode(bytes: &[u8]) -> io::Result<Option<(Message, usize)>> {
    let broken = || io::Error::new(io::ErrorKind::InvalidData, "not a D-Bus message");
    if bytes.len() < 16 {
        return Ok(None);
    }
    let big_endian = match bytes[0] {
        b'l' => false,
        b'B' => true,
        _ => return Err(broken()),
    };
    let mut head = Reader { bytes, at: 4, big_endian };
    let (body_length, serial, fields_length) = (head.u32().ok_or_else(broken)? as usize, head.u32().ok_or_else(broken)?, head.u32().ok_or_else(broken)? as usize);
    let body_at = 16usize.saturating_add(fields_length).next_multiple_of(8);
    let total = body_at.saturating_add(body_length);
    if total > MAX_MESSAGE {
        return Err(broken());
    }
    if bytes.len() < total {
        return Ok(None);
    }
    let mut message = Message { kind: bytes[1], no_reply: bytes[2] & 1 != 0, serial, big_endian, body: bytes[body_at..total].to_vec(), ..Message::default() };
    let mut fields = Reader { bytes: &bytes[..16 + fields_length], at: 16, big_endian };
    loop {
        fields.align(8);
        let Some(code) = fields.take(1) else { break };
        match fields.signature().ok_or_else(broken)? {
            "u" => {
                let value = fields.u32().ok_or_else(broken)?;
                if code[0] == FIELD_REPLY_TO {
                    message.reply_to = value;
                }
            }
            "g" => message.signature = fields.signature().ok_or_else(broken)?.to_string(),
            "s" | "o" => {
                let value = fields.text().ok_or_else(broken)?.to_string();
                match code[0] {
                    FIELD_PATH => message.path = value,
                    FIELD_INTERFACE => message.interface = value,
                    FIELD_MEMBER => message.member = value,
                    FIELD_ERROR => message.error = value,
                    FIELD_SENDER => message.sender = value,
                    _ => {}
                }
            }
            _ => return Err(broken()),
        }
    }
    Ok(Some((message, total)))
}

// --- The connection ---------------------------------------------------------

pub struct Bus {
    stream: UnixStream,
    serial: u32,
    /// What arrived and isn't a whole message yet.
    incoming: Vec<u8>,
    /// Messages that came in while waiting for an answer.
    waiting: VecDeque<Message>,
    /// The name the bus gave this connection (":1.42").
    pub name: String,
}

const BUS: (&str, &str, &str) = ("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus");

impl Bus {
    /// The user's session bus.
    pub fn session() -> io::Result<Self> {
        let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok().filter(|address| !address.is_empty()).or_else(|| std::env::var("XDG_RUNTIME_DIR").ok().map(|dir| format!("unix:path={dir}/bus")));
        let address = address.ok_or_else(|| io::Error::other("no D-Bus session"))?;
        let mut last = io::Error::other(format!("no usable address in {address}"));
        for address in address.split(';') {
            match connect(address).and_then(Self::start) {
                Ok(bus) => return Ok(bus),
                Err(err) => last = err,
            }
        }
        Err(last)
    }

    fn start(mut stream: UnixStream) -> io::Result<Self> {
        stream.set_read_timeout(Some(PATIENCE))?;
        stream.set_write_timeout(Some(PATIENCE))?;
        // SAFETY: plain system call.
        let user = unsafe { libc::getuid() }.to_string();
        let user: String = user.bytes().map(|digit| format!("{digit:02x}")).collect();
        stream.write_all(format!("\0AUTH EXTERNAL {user}\r\n").as_bytes())?;
        let mut answer = Vec::new();
        while !answer.ends_with(b"\r\n") {
            let mut byte = [0];
            if stream.read(&mut byte)? == 0 || answer.len() > 512 {
                return Err(io::Error::other("the D-Bus session hung up"));
            }
            answer.push(byte[0]);
        }
        if !answer.starts_with(b"OK") {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the D-Bus session refused us"));
        }
        stream.write_all(b"BEGIN\r\n")?;
        let mut bus = Self { stream, serial: 0, incoming: Vec::new(), waiting: VecDeque::new(), name: String::new() };
        let hello = bus.ask(BUS, "Hello", "", |_| {})?;
        bus.name = hello.read().text().unwrap_or_default().to_string();
        Ok(bus)
    }

    pub fn fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    fn send(&mut self, kind: u8, flags: u8, reply_to: u32, fields: &[(u8, &str)], signature: &str, fill: impl FnOnce(&mut Writer)) -> io::Result<u32> {
        let mut body = Writer::default();
        fill(&mut body);
        self.serial = self.serial.checked_add(1).unwrap_or(1);
        self.stream.write_all(&encode(kind, flags, self.serial, reply_to, fields, signature, &body.bytes))?;
        Ok(self.serial)
    }

    /// Calls a method and doesn't wait; the answer arrives through `next`
    /// with this serial in `reply_to`.
    pub fn call(&mut self, (to, path, interface): (&str, &str, &str), member: &str, signature: &str, fill: impl FnOnce(&mut Writer)) -> io::Result<u32> {
        self.send(1, 0, 0, &[(FIELD_PATH, path), (FIELD_INTERFACE, interface), (FIELD_MEMBER, member), (FIELD_DESTINATION, to)], signature, fill)
    }

    /// Calls a method without arguments of a program that may not be running,
    /// and doesn't have it started.
    pub fn call_if_running(&mut self, (to, path, interface): (&str, &str, &str), member: &str) -> io::Result<u32> {
        const DONT_START: u8 = 2;
        self.send(1, DONT_START, 0, &[(FIELD_PATH, path), (FIELD_INTERFACE, interface), (FIELD_MEMBER, member), (FIELD_DESTINATION, to)], "", |_| {})
    }

    /// Calls a method and waits for its answer; an error answer is an `Err`.
    pub fn ask(&mut self, target: (&str, &str, &str), member: &str, signature: &str, fill: impl FnOnce(&mut Writer)) -> io::Result<Message> {
        let serial = self.call(target, member, signature, fill)?;
        let started = Instant::now();
        while started.elapsed() < PATIENCE {
            let Some(message) = self.receive(true)? else { continue };
            if message.reply_to != serial {
                self.waiting.push_back(message);
            } else if message.kind() == Kind::Error {
                return Err(io::Error::other(message.error));
            } else {
                return Ok(message);
            }
        }
        Err(io::ErrorKind::TimedOut.into())
    }

    pub fn reply(&mut self, to: &Message, signature: &str, fill: impl FnOnce(&mut Writer)) -> io::Result<()> {
        if to.wants_reply() {
            self.send(2, 0, to.serial, &[(FIELD_DESTINATION, &to.sender)], signature, fill)?;
        }
        Ok(())
    }

    pub fn refuse(&mut self, to: &Message, error: &str) -> io::Result<()> {
        if to.wants_reply() {
            self.send(3, 0, to.serial, &[(FIELD_ERROR, error), (FIELD_DESTINATION, &to.sender)], "s", |out| {
                out.text("not supported");
            })?;
        }
        Ok(())
    }

    pub fn signal(&mut self, path: &str, interface: &str, member: &str) -> io::Result<()> {
        self.send(4, 0, 0, &[(FIELD_PATH, path), (FIELD_INTERFACE, interface), (FIELD_MEMBER, member)], "", |_| {})?;
        Ok(())
    }

    /// Asks for the signals `rule` describes.
    pub fn listen(&mut self, rule: &str) -> io::Result<()> {
        self.call(BUS, "AddMatch", "s", |out| {
            out.text(rule);
        })?;
        Ok(())
    }

    pub fn own(&mut self, name: &str) -> io::Result<()> {
        self.ask(BUS, "RequestName", "su", |out| {
            out.text(name).u32(4); // Fail rather than queue up behind another owner.
        })?;
        Ok(())
    }

    /// The next message, if one is there. An error means the bus is gone.
    pub fn next(&mut self) -> io::Result<Option<Message>> {
        match self.waiting.pop_front() {
            Some(message) => Ok(Some(message)),
            None => self.receive(false),
        }
    }

    fn receive(&mut self, wait: bool) -> io::Result<Option<Message>> {
        loop {
            if let Some((message, length)) = decode(&self.incoming)? {
                self.incoming.drain(..length);
                if self.incoming.is_empty() {
                    self.incoming = Vec::new();
                }
                return Ok(Some(message));
            }
            let mut chunk = [0u8; 4096];
            let flags = if wait { 0 } else { libc::MSG_DONTWAIT };
            // SAFETY: fills at most the length of a live local buffer.
            let count = unsafe { libc::recv(self.stream.as_raw_fd(), chunk.as_mut_ptr().cast(), chunk.len(), flags) };
            match count {
                0 => return Err(io::ErrorKind::UnexpectedEof.into()),
                count if count > 0 => self.incoming.extend_from_slice(&chunk[..count as usize]),
                _ => {
                    let err = io::Error::last_os_error();
                    return match err.kind() {
                        io::ErrorKind::WouldBlock => Ok(None),
                        io::ErrorKind::Interrupted => continue,
                        _ => Err(err),
                    };
                }
            }
        }
    }
}

/// Connects to one address of a D-Bus address list.
fn connect(address: &str) -> io::Result<UnixStream> {
    use std::os::linux::net::SocketAddrExt;
    let options = address.strip_prefix("unix:").ok_or_else(|| io::Error::other("only local D-Bus sessions are supported"))?;
    for option in options.split(',') {
        if let Some(path) = option.strip_prefix("path=") {
            return UnixStream::connect(unescape(path));
        }
        if let Some(name) = option.strip_prefix("abstract=") {
            return UnixStream::connect_addr(&std::os::unix::net::SocketAddr::from_abstract_name(unescape(name))?);
        }
    }
    Err(io::Error::other("a D-Bus address without a path"))
}

/// Addresses write unusual characters as %XX.
fn unescape(text: &str) -> String {
    let mut parts = text.split('%');
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        match part.get(..2).and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
            Some(byte) => {
                out.push(char::from(byte));
                out.push_str(&part[2..]);
            }
            None => out.push_str(part),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_written_reads_back() {
        let mut body = Writer::default();
        body.text("paperloom").bool(true).i32(-7).array(8, |out| {
            out.entry("Id", "s", |out| {
                out.text("x");
            });
        });
        let bytes = encode(4, 0, 9, 3, &[(FIELD_PATH, "/a/b"), (FIELD_MEMBER, "Hi"), (FIELD_SENDER, "")], "sbia{sv}", &body.bytes);
        let (message, length) = decode(&bytes).unwrap().unwrap();
        assert_eq!(length, bytes.len());
        assert_eq!((message.kind(), message.serial, message.reply_to), (Kind::Signal, 9, 3));
        assert_eq!((message.path.as_str(), message.member.as_str(), message.signature.as_str()), ("/a/b", "Hi", "sbia{sv}"));
        let mut read = message.read();
        assert_eq!((read.text(), read.bool(), read.i32()), (Some("paperloom"), Some(true), Some(-7)));
        assert!(read.u32().unwrap() > 0);
        read.align(8);
        assert_eq!((read.text(), read.signature(), read.text()), (Some("Id"), Some("s"), Some("x")));
        assert_eq!(read.u32(), None);
    }

    #[test]
    fn half_a_message_waits_and_nonsense_is_an_error() {
        let bytes = encode(1, 0, 1, 0, &[(FIELD_PATH, "/")], "", &[]);
        for cut in [0, 5, 16, bytes.len() - 1] {
            assert!(decode(&bytes[..cut]).unwrap().is_none(), "cut at {cut}");
        }
        assert!(decode(&[0u8; 32]).is_err());
        let mut huge = bytes.clone();
        huge[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode(&huge).is_err());
    }

    #[test]
    fn addresses_are_unescaped() {
        assert_eq!(unescape("/run/a%20b%2dc"), "/run/a b-c");
        assert_eq!(unescape("/run/user/1000/bus"), "/run/user/1000/bus");
    }
}
