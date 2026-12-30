//! Hears about changes to the settings files (Linux), so that nothing has to
//! read them over and over to find out.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

pub struct Files {
    fd: OwnedFd,
    names: Vec<Vec<u8>>,
}

impl Files {
    /// Watches these files, which all live in one folder. `None` if the
    /// system can't watch it; settings are then read on every check.
    pub fn watch(files: &[PathBuf]) -> Option<Self> {
        let folder = files.first()?.parent()?;
        std::fs::create_dir_all(folder).ok()?;
        let folder = std::ffi::CString::new(folder.as_os_str().as_bytes()).ok()?;
        // SAFETY: a new descriptor, ours alone, and a zero-terminated path.
        let fd = unsafe {
            let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
            if fd < 0 {
                return None;
            }
            let fd = OwnedFd::from_raw_fd(fd);
            if libc::inotify_add_watch(fd.as_raw_fd(), folder.as_ptr(), libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_MOVED_FROM | libc::IN_DELETE) < 0 {
                return None;
            }
            fd
        };
        Some(Self { fd, names: files.iter().filter_map(|file| file.file_name().map(|name| name.as_bytes().to_vec())).collect() })
    }

    pub fn fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Whether any of the files changed since the last call.
    pub fn changed(&self) -> bool {
        const HEADER: usize = size_of::<libc::inotify_event>();
        let mut changed = false;
        let mut buffer = [0u64; 512];
        loop {
            // SAFETY: fills at most the size of a live buffer, aligned well enough for the events.
            let length = unsafe { libc::read(self.fd(), buffer.as_mut_ptr().cast(), size_of_val(&buffer)) };
            if length <= 0 {
                return changed;
            }
            // SAFETY: the bytes just written.
            let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), length as usize) };
            let mut at = 0;
            while at + HEADER <= bytes.len() {
                // SAFETY: a whole event header lies here; read without assuming alignment.
                let event = unsafe { bytes.as_ptr().add(at).cast::<libc::inotify_event>().read_unaligned() };
                let end = (at + HEADER + event.len as usize).min(bytes.len());
                let name = bytes[at + HEADER..end].split(|byte| *byte == 0).next().unwrap_or_default();
                changed |= event.mask & libc::IN_Q_OVERFLOW != 0 || self.names.iter().any(|known| known == name);
                at = end;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_named_files_count() {
        let folder = std::env::temp_dir().join(format!("paperloom-files-{}", std::process::id()));
        let files = Files::watch(&[folder.join("config.toml"), folder.join("dev.toml")]).unwrap();
        assert!(!files.changed());
        std::fs::write(folder.join("widgets.toml"), "x").unwrap();
        assert!(!files.changed());
        std::fs::write(folder.join("dev.toml"), "x").unwrap();
        assert!(files.changed());
        assert!(!files.changed());
        std::fs::remove_file(folder.join("dev.toml")).unwrap();
        assert!(files.changed());
        std::fs::remove_dir_all(folder).unwrap();
    }
}
