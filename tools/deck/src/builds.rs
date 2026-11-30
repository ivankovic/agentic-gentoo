//! Build output under the home: folders that say they are a cache (a CACHEDIR.TAG, as cargo
//! writes in every target/), how old what is in them is, and what of them running programs use.
//! deck-clean empties and sweeps them; deck-attention counts them.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEPTH: usize = 5;
const SKIP: [&str; 3] = [".git", "node_modules", ".cache"];

/// /proc/self/mounts' escapes (\040 for a space) undone.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (vec![], 0);
    while i < b.len() {
        let oct = b
            .get(i + 1..i + 4)
            .and_then(|o| std::str::from_utf8(o).ok())
            .and_then(|o| u8::from_str_radix(o, 8).ok());
        match (b[i], oct) {
            (b'\\', Some(v)) => {
                out.push(v);
                i += 4;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Mount points, to stay out of (a subvolume has a device of its own, so st_dev can't tell).
pub fn mount_points(mounts: &str) -> HashSet<String> {
    mounts
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1))
        .map(unescape)
        .collect()
}

pub fn mounts() -> HashSet<String> {
    mount_points(&std::fs::read_to_string("/proc/self/mounts").unwrap_or_default())
}

/// Every folder under `home` with a CACHEDIR.TAG, up to `depth` levels down; not in ~/.cache,
/// .git or node_modules, not a dot-folder's own small cache (.pytest_cache, .venv), not inside
/// another mounted filesystem. Symlinks aren't followed; subvolumes are gone into.
pub fn build_dirs(home: &Path, depth: usize, mounts: &HashSet<String>) -> Vec<PathBuf> {
    fn walk(d: &Path, level: usize, depth: usize, mounts: &HashSet<String>, found: &mut Vec<PathBuf>) {
        if level > 0 && mounts.contains(&d.to_string_lossy().into_owned()) {
            return;
        }
        let Ok(rd) = std::fs::read_dir(d) else { return };
        let entries: Vec<std::fs::DirEntry> = rd.flatten().collect();
        let tagged = entries
            .iter()
            .any(|e| e.file_name() == "CACHEDIR.TAG" && e.file_type().is_ok_and(|t| t.is_file()));
        if tagged {
            let name = d.file_name().unwrap_or_default().to_string_lossy();
            if !name.starts_with('.') && !format!("{}/", d.display()).contains("/.local/share/uv/") {
                found.push(d.to_path_buf());
            }
            return;
        }
        if level == depth {
            return;
        }
        for e in entries {
            let name = e.file_name().to_string_lossy().into_owned();
            if e.file_type().is_ok_and(|t| t.is_dir()) && !SKIP.contains(&name.as_str()) {
                walk(&e.path(), level + 1, depth, mounts, found);
            }
        }
    }
    let mut found = vec![];
    walk(home, 0, depth, mounts, &mut found);
    found.sort();
    found
}

pub fn mtime(m: &std::fs::Metadata) -> f64 {
    m.mtime() as f64 + m.mtime_nsec() as f64 / 1e9
}

pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Whether anything under `path` (the folder itself, files, folders) changed after `cutoff`.
/// When it can't tell: yes, so it's kept.
pub fn newest_after(path: &Path, cutoff: f64) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(m) if mtime(&m) > cutoff => return true,
        Err(_) => return true,
        _ => {}
    }
    let mut stack = vec![path.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            return true;
        };
        for e in rd {
            let Ok(e) = e else { return true };
            let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                return true;
            };
            if mtime(&m) > cutoff {
                return true;
            }
            if m.is_dir() {
                stack.push(e.path());
            }
        }
    }
    false
}

/// The executables of running programs (those we may read).
pub fn running_from(proc: &Path) -> HashSet<String> {
    let Ok(rd) = std::fs::read_dir(proc) else {
        return HashSet::new();
    };
    rd.flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .bytes()
                .all(|b| b.is_ascii_digit())
        })
        .filter_map(|e| std::fs::read_link(e.path().join("exe")).ok())
        .map(|p| p.to_string_lossy().trim_end_matches(" (deleted)").to_string())
        .collect()
}

/// The space the files under `path` take (their blocks), symlinks not followed.
pub fn size(path: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                continue;
            };
            if m.is_dir() {
                stack.push(e.path());
            } else {
                total += m.blocks() * 512;
            }
        }
    }
    total
}
