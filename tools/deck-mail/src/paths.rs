//! Where deck-mail keeps things: its config (~/.config/deck-mail, on deck only) and its state
//! (~/.local/state/deck-mail). XDG_CONFIG_HOME and XDG_STATE_HOME move them, as for the tests.

use anyhow::{Context, Result};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

fn xdg(var: &str, default: &str) -> PathBuf {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map_or_else(|| home().join(default), PathBuf::from)
}

pub fn config() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("deck-mail")
}

pub fn state() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state").join("deck-mail")
}

pub fn archive_config() -> PathBuf {
    config().join("archive")
}

pub fn archive_names() -> PathBuf {
    config().join("archive-names")
}

pub fn categories() -> PathBuf {
    config().join("categories")
}

/// What has gone to the archive: {sha256: where, or "-" for left out}.
pub fn seen() -> PathBuf {
    state().join("archive.json")
}

/// `~/x` as a path in the home folder.
pub fn expand(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None => PathBuf::from(p),
    }
}

/// Writes the file whole or not at all: beside it, then renamed over it.
pub fn write(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let tmp = path.with_file_name(format!(
        "{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(&tmp)
        .with_context(|| format!("writing {}", tmp.display()))?;
    f.write_all(data)?;
    f.set_permissions(std::fs::Permissions::from_mode(mode))?;
    drop(f);
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_whole_and_leaves_no_temporary() {
        let dir = std::env::temp_dir().join(format!("deck-mail-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let target = dir.join("state/archive.json");
        write(&target, b"{}", 0o600).unwrap();
        write(&target, b"{\"a\": 1}", 0o600).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"a\": 1}");
        let names: Vec<_> = std::fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["archive.json"]);
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
