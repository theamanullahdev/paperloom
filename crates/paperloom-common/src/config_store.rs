use std::fs;
use std::io::Write;
use std::path::Path;

use crate::{paths, Settings};

/// Loads settings from disk, falling back to defaults if the file is
/// missing or unreadable — a missing config file is the normal first-run
/// state, not an error.
pub fn load() -> Settings {
    fs::read_to_string(paths::config_file())
        .ok()
        .and_then(|contents| toml::from_str::<Settings>(&contents).ok())
        .unwrap_or_default()
        .with_builtin_sources()
}

pub fn save(settings: &Settings) -> std::io::Result<()> {
    replace(&paths::config_file(), &toml::to_string_pretty(settings).expect("Settings always serializes"))
}

/// Writes a settings file in one step. The engine and the widgets read these
/// files the moment they change, and must never find one half written.
pub(crate) fn replace(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // A link (settings kept somewhere else) stays one.
    let path = &fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut new = path.clone().into_os_string();
    new.push(format!(".{}", std::process::id()));
    let new = Path::new(&new);
    let written = private(new).and_then(|mut file| file.write_all(contents.as_bytes())).and_then(|()| fs::rename(new, path));
    if written.is_err() {
        let _ = fs::remove_file(new);
        // Somewhere that only this file can be written to.
        return private(path)?.write_all(contents.as_bytes());
    }
    Ok(())
}

/// Opens a file to write it anew. It can hold API keys: owner read/write only.
/// On Windows the per-user AppData folder it lives in is already private.
fn private(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_replaced_in_one_step() {
        let folder = std::env::temp_dir().join(format!("paperloom-store-{}", std::process::id()));
        let file = folder.join("deep").join("config.toml");
        replace(&file, "one").unwrap();
        replace(&file, "two").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "two");
        assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1, "nothing is left behind");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            // Settings kept elsewhere are still written there.
            let link = folder.join("link.toml");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            replace(&link, "three").unwrap();
            assert!(link.is_symlink());
            assert_eq!(fs::read_to_string(&file).unwrap(), "three");
        }
        fs::remove_dir_all(folder).unwrap();
    }
}
