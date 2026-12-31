//! The readings on Linux: straight from the kernel's own small text files,
//! which stay open. Reading one again takes a few millionths of a second.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::time::{Duration, Instant};

/// How often the processors are counted.
const COUNT_AGAIN: Duration = Duration::from_secs(60);

/// Which counter says how busy the processor was.
enum Busy {
    /// One line of a control group's statistics, for the whole computer.
    Group(File),
    /// The list of everything each processor did: longer, but always there.
    List(File),
}

pub struct System {
    busy: Option<Busy>,
    /// How long all processors together had worked, in seconds, and when that was read.
    worked: Option<(f64, Instant)>,
    /// How many processors there are, and when they were counted.
    processors: Option<(f64, Instant)>,
    memory: Option<File>,
    network: Option<File>,
    /// Bytes received and sent since the computer started.
    moved: Option<(u64, u64)>,
}

impl System {
    pub fn new() -> Self {
        Self { busy: None, worked: None, processors: None, memory: None, network: None, moved: None }
    }

    /// Percent of the whole processor used since the last call.
    pub fn processor(&mut self) -> Option<f32> {
        if self.busy.is_none() {
            self.busy = Some(open_busy()?);
        }
        let now = Instant::now();
        let worked = match self.busy.as_ref()? {
            Busy::Group(file) => start(file, group_worked),
            Busy::List(file) => start(file, list_worked),
        }?;
        let (before, then) = self.worked.replace((worked, now))?;
        // Some can be switched off and on while the computer runs, but that is rare.
        let counted = self.processors.filter(|(_, when)| now - *when < COUNT_AGAIN);
        let (processors, _) = *self.processors.insert(counted.unwrap_or_else(|| (f64::from(count(libc::_SC_NPROCESSORS_ONLN).max(1)), now)));
        Some(((worked - before) / (now - then).as_secs_f64() / processors * 100.0).clamp(0.0, 100.0) as f32)
    }

    /// Bytes in use, and in all.
    pub fn memory(&mut self) -> Option<(u64, u64)> {
        start(open(&mut self.memory, "/proc/meminfo")?, memory)
    }

    /// Bytes received and sent since the last call.
    pub fn network(&mut self) -> Option<(u64, u64)> {
        let now = whole(open(&mut self.network, "/proc/net/dev")?, |text| Some(network(text)))?;
        let before = self.moved.replace(now)?;
        // A connection that went away took its count along.
        Some((now.0.saturating_sub(before.0), now.1.saturating_sub(before.1)))
    }

    /// Bytes in use and in all on the largest disk, which stands for "the disk".
    pub fn disk(&mut self) -> Option<(u64, u64)> {
        let mounts = std::fs::read_to_string("/proc/self/mounts").ok()?;
        disks(&mounts).filter_map(space).max_by_key(|(_, all)| *all)
    }
}

/// Seconds since the computer started, the time it slept included.
pub fn uptime() -> u64 {
    // SAFETY: fills one plain struct we own.
    unsafe {
        let mut time: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time);
        time.tv_sec as u64
    }
}

fn count(what: i32) -> i32 {
    // SAFETY: a plain question to the C library.
    unsafe { libc::sysconf(what) as i32 }
}

fn open<'a>(file: &'a mut Option<File>, path: &str) -> Option<&'a File> {
    if file.is_none() {
        *file = File::open(path).ok();
    }
    file.as_ref()
}

/// Reads the first few lines of a file; the last one may be cut short.
fn start<T>(file: &File, take: impl FnOnce(&str) -> Option<T>) -> Option<T> {
    let mut buffer = [0; 256];
    let length = file.read_at(&mut buffer, 0).ok()?;
    take(text(&buffer[..length]))
}

/// Reads all of a small file.
fn whole<T>(file: &File, take: impl FnOnce(&str) -> Option<T>) -> Option<T> {
    let mut buffer = [0; 16 * 1024];
    let mut length = 0;
    // The kernel hands these out in pieces.
    while length < buffer.len() {
        match file.read_at(&mut buffer[length..], length as u64).ok()? {
            0 => break,
            more => length += more,
        }
    }
    take(text(&buffer[..length]))
}

/// What of it is text: where it was cut, the last letter may be half a one.
fn text(bytes: &[u8]) -> &str {
    let valid = std::str::from_utf8(bytes).map_or_else(|err| err.valid_up_to(), str::len);
    std::str::from_utf8(&bytes[..valid]).unwrap_or_default()
}

fn open_busy() -> Option<Busy> {
    let root = Path::new("/sys/fs/cgroup");
    // Only the group of the whole computer has no events (inside a container it is another one).
    if !root.join("cgroup.events").exists() {
        if let Some(file) = File::open(root.join("cpu.stat")).ok().filter(|file| start(file, group_worked).is_some()) {
            return Some(Busy::Group(file));
        }
    }
    File::open("/proc/stat").ok().map(Busy::List)
}

/// Seconds of work in a group's `cpu.stat`.
fn group_worked(text: &str) -> Option<f64> {
    text.lines().find_map(|line| line.strip_prefix("usage_usec ")).and_then(|value| value.trim().parse::<f64>().ok()).map(|micros| micros / 1e6)
}

/// Seconds of work in `/proc/stat`: everything but being idle and waiting for a disk.
fn list_worked(text: &str) -> Option<f64> {
    let mut times = text.lines().next()?.strip_prefix("cpu ")?.split_whitespace().map(|time| time.parse::<u64>().unwrap_or(0));
    let mut next = || times.next().unwrap_or(0);
    let (user, nice, system, _idle, _waiting, interrupts, soft, stolen) = (next(), next(), next(), next(), next(), next(), next(), next());
    Some((user + nice + system + interrupts + soft + stolen) as f64 / f64::from(count(libc::_SC_CLK_TCK).max(1)))
}

fn memory(text: &str) -> Option<(u64, u64)> {
    let find = |name: &str| text.lines().find_map(|line| line.strip_prefix(name)?.trim().strip_suffix(" kB")?.trim().parse::<u64>().ok()).map(|kilobytes| kilobytes * 1024);
    let all = find("MemTotal:")?;
    let free = find("MemAvailable:").or_else(|| find("MemFree:"))?;
    Some((all.saturating_sub(free), all))
}

/// Bytes received and sent by every connection but the computer's own to itself.
fn network(text: &str) -> (u64, u64) {
    let lines = text.lines().skip(2).filter_map(|line| line.trim().split_once(':')).filter(|(name, _)| !name.starts_with("lo"));
    lines.fold((0, 0), |(received, sent), (_, counts)| {
        let count = |at: usize| counts.split_whitespace().nth(at).and_then(|count| count.parse::<u64>().ok()).unwrap_or(0);
        (received + count(0), sent + count(8))
    })
}

/// Where the real disks are, among everything that is mounted.
fn disks(mounts: &str) -> impl Iterator<Item = String> + '_ {
    const NOT_DISKS: [&str; 20] = [
        "rootfs", "sysfs", "proc", "devtmpfs", "cgroup", "cgroup2", "pstore", "squashfs", "rpc_pipefs", "iso9660", "devpts", "hugetlbfs", "mqueue", "tmpfs", "cifs", "nfs", "nfs4", "autofs",
        "securityfs", "bpf",
    ];
    mounts.lines().filter_map(|line| {
        let mut fields = line.split(' ');
        let (_, place, kind) = (fields.next()?, fields.next()?, fields.next()?);
        let under = |folder: &str| place.strip_prefix(folder).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
        let hidden = under("/sys") || under("/proc") || (under("/run") && !under("/run/media"));
        (!hidden && !NOT_DISKS.contains(&kind)).then(|| plain(place))
    })
}

/// Spaces and the like are written as `\040` in the list of mounts.
fn plain(place: &str) -> String {
    let mut parts = place.split('\\');
    let mut out = parts.next().unwrap_or_default().as_bytes().to_vec();
    for part in parts {
        match part.get(..3).and_then(|code| u8::from_str_radix(code, 8).ok()) {
            Some(byte) => {
                out.push(byte);
                out.extend_from_slice(&part.as_bytes()[3..]);
            }
            None => {
                out.push(b'\\');
                out.extend_from_slice(part.as_bytes());
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Bytes in use and in all.
fn space(place: String) -> Option<(u64, u64)> {
    let place = std::ffi::CString::new(place).ok()?;
    // SAFETY: a zero-terminated path and one plain struct we own.
    let found = unsafe {
        let mut found: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(place.as_ptr(), &mut found) == 0).then_some(found)
    }?;
    #[allow(clippy::unnecessary_cast)] // Not 64 bits everywhere.
    let (block, all, free) = (found.f_frsize as u64, found.f_blocks as u64, found.f_bavail as u64);
    Some((block * all.saturating_sub(free), block * all)).filter(|(_, all)| *all > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kernels_files_are_understood() {
        assert_eq!(group_worked("usage_usec 1500000\nuser_usec 1000000\nsystem_usec 500000\n"), Some(1.5));
        assert_eq!(group_worked("nr_periods 0\n"), None);
        let tick = f64::from(count(libc::_SC_CLK_TCK));
        assert_eq!(list_worked("cpu  100 20 30 9999 500 6 7 8 9 10\ncpu0 1 2 3\n"), Some(171.0 / tick));
        assert_eq!(memory("MemTotal:  8000 kB\nMemFree:  1000 kB\nMemAvailable:  6000 kB\n"), Some((2000 * 1024, 8000 * 1024)));
        let dev = "Inter-|   Receive  |  Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes\n    lo: 99 1 0 0 0 0 0 0 99 1 0 0 0 0 0 0\n  wlo1: 1000 9 0 0 0 0 0 0 200 3 0 0 0 0 0 0\neth0:5 1 0 0 0 0 0 0 7 3 0 0 0 0 0 0\n";
        assert_eq!(network(dev), (1005, 207));
        let mounts = "/dev/sda2 / ext4 rw 0 0\ntmpfs /tmp tmpfs rw 0 0\n/dev/sdb1 /run/media/me/My\\040Disk ntfs3 rw 0 0\n/dev/loop1 /snap/x squashfs ro 0 0\nportal /run/user/1000/doc fuse.portal rw 0 0\n/dev/sdc /system ext4 rw 0 0\nproc /proc proc rw 0 0\nx /proc/sys/fs ext4 rw 0 0\n";
        assert_eq!(disks(mounts).collect::<Vec<_>>(), ["/", "/run/media/me/My Disk", "/system"]);
    }

    #[test]
    fn this_computer_can_be_read() {
        let mut system = System::new();
        assert_eq!(system.processor(), None, "the first reading is only a start");
        let started = Instant::now();
        while started.elapsed().as_millis() < 60 {}
        // At least this test kept a processor busy.
        assert!(system.processor().unwrap() > 0.0);
        let (used, all) = system.memory().unwrap();
        assert!(used > 0 && used < all);
        assert!(system.network().is_none() && system.network().is_some());
        assert!(system.disk().is_some_and(|(used, all)| used <= all));
        assert!(uptime() > 0);
    }
}
