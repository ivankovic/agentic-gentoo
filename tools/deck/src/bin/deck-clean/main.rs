//! deck-clean [--days N] [--sweep-days M] [--under DIR] [--dry-run]: empty build output nobody has
//! built into for N days (7), and sweep what is M days old (7) out of the folders still in use.
//!
//! Build output is a folder under the home that says it is a cache with a CACHEDIR.TAG, as cargo
//! writes in every target/. Each folder directly inside one (debug/, release/, a --target triple, a
//! CARGO_TARGET_DIR of its own) is emptied when nothing in it has been written for N days; the
//! folder itself stays, so one that deck-nosnap made a subvolume stays out of the snapshots, and
//! the next build fills it again. Files lying in target/ itself (logs) are left alone, as is any
//! folder a running program was started from (its /proc/<pid>/exe is in there).
//!
//! A folder still in use is swept instead, as cargo-sweep does: in its deps/, build/, incremental/,
//! .fingerprint/ and examples/ (and those of a --target triple's folder inside it), each entry whose
//! newest file is M days old goes. Cargo never removes the builds of old dependency versions or old
//! incremental sessions, so a target/ in daily use only grows. The disk is mounted noatime, so age
//! is the last write: a dependency that hasn't changed in M days is built again once. A build
//! running at that moment may fail once. --under limits both to build output inside DIR.
//!
//! Run daily by deck-clean.timer (a user unit). --dry-run only prints what would go. Prints each
//! emptied folder with its size and the total, for the journal.

use deck::builds::{self, mtime, newest_after, size};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

const SWEPT: [&str; 5] = ["deps", "build", "incremental", ".fingerprint", "examples"];

fn sorted_dirs(d: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(d)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// Each folder directly inside build output, under `under` if given.
fn profiles(home: &Path, mounts: &HashSet<String>, under: Option<&Path>) -> Vec<PathBuf> {
    builds::build_dirs(home, builds::DEPTH, mounts)
        .into_iter()
        .filter(|b| {
            under.is_none_or(|u| {
                format!("{}/", b.display())
                    .starts_with(&format!("{}/", u.display().to_string().trim_end_matches('/')))
            })
        })
        .flat_map(|b| sorted_dirs(&b))
        .collect()
}

fn used(exes: &HashSet<String>, p: &Path) -> bool {
    let p = p.display().to_string();
    exes.iter().any(|x| *x == p || x.starts_with(&format!("{p}/")))
}

/// (folder, bytes) for each folder inside build output that is due to be emptied.
fn stale(
    home: &Path,
    days: f64,
    now: f64,
    exes: &HashSet<String>,
    mounts: &HashSet<String>,
    under: Option<&Path>,
) -> Vec<(PathBuf, u64)> {
    let cutoff = now - days * 86400.0;
    profiles(home, mounts, under)
        .into_iter()
        .filter(|p| !used(exes, p) && !newest_after(p, cutoff))
        .map(|p| {
            let n = size(&p);
            (p, n)
        })
        .filter(|(_, n)| *n > 0)
        .collect()
}

/// (entry, bytes) for each entry of a profile's deps/, build/, ... whose newest file is `days`
/// old, in the profiles still in use (not those in `skip`, which are emptied whole).
fn sweepable(
    home: &Path,
    days: f64,
    now: f64,
    exes: &HashSet<String>,
    mounts: &HashSet<String>,
    under: Option<&Path>,
    skip: &[PathBuf],
) -> Vec<(PathBuf, u64)> {
    let cutoff = now - days * 86400.0;
    let mut due = vec![];
    for p in profiles(home, mounts, under) {
        if skip.contains(&p) {
            continue;
        }
        // A --target triple's folder (target/<triple>/debug/deps) has the same layout one deeper.
        let mut places = vec![p.clone()];
        places.extend(sorted_dirs(&p).into_iter().filter(|d| {
            let name = d.file_name().unwrap_or_default().to_string_lossy().into_owned();
            !SWEPT.contains(&name.as_str()) && !name.starts_with('.')
        }));
        for place in places {
            for sub in SWEPT {
                let d = place.join(sub);
                let real_dir = std::fs::symlink_metadata(&d).is_ok_and(|m| m.is_dir());
                if !real_dir {
                    continue;
                }
                let mut entries: Vec<PathBuf> = std::fs::read_dir(&d)
                    .map(|rd| rd.flatten().map(|e| e.path()).collect())
                    .unwrap_or_default();
                entries.sort();
                for e in entries {
                    if used(exes, &e) {
                        continue;
                    }
                    let Ok(m) = std::fs::symlink_metadata(&e) else {
                        continue;
                    };
                    let n = if m.is_dir() {
                        if newest_after(&e, cutoff) {
                            continue;
                        }
                        size(&e)
                    } else {
                        if mtime(&m) > cutoff {
                            continue;
                        }
                        std::os::unix::fs::MetadataExt::blocks(&m) * 512
                    };
                    due.push((e, n));
                }
            }
        }
    }
    due
}

/// Removes what is in `path`; `path` itself stays.
fn empty(path: &Path) {
    let Ok(rd) = std::fs::read_dir(path) else { return };
    for e in rd.flatten() {
        remove(&e.path());
    }
}

fn remove(path: &Path) {
    let dir = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
    let _ = if dir {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
}

/// A number as Python's %g wrote it here: 7, 1.5.
fn g(x: f64) -> String {
    if x.fract() == 0.0 {
        format!("{}", x as i64)
    } else {
        format!("{x}")
    }
}

fn gib(n: u64) -> String {
    format!("{:.1}", n as f64 / (1u64 << 30) as f64)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let (mut days, mut sweep_days, mut under, mut dry) = (7.0, 7.0, None::<PathBuf>, false);
    while let Some(a) = args.next() {
        let mut value = |name: &str| {
            args.next().unwrap_or_else(|| {
                eprintln!("deck-clean: {name} needs a value");
                std::process::exit(2)
            })
        };
        let number = |v: String| {
            v.parse::<f64>().unwrap_or_else(|_| {
                eprintln!("deck-clean: not a number: {v}");
                std::process::exit(2)
            })
        };
        match a.as_str() {
            "--days" => days = number(value("--days")),
            "--sweep-days" => sweep_days = number(value("--sweep-days")),
            "--under" => under = Some(PathBuf::from(value("--under"))),
            "--dry-run" => dry = true,
            "-h" | "--help" => {
                println!(
                    "deck-clean [--days N] [--sweep-days M] [--under DIR] [--dry-run]: empty build output nobody has built into for N days (7), and sweep what is M days old (7) out of the folders still in use."
                );
                return;
            }
            _ => {
                eprintln!("deck-clean [--days N] [--sweep-days M] [--under DIR] [--dry-run]");
                std::process::exit(2);
            }
        }
    }
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let under = under.map(|u| {
        let u = match u.to_str().and_then(|s| s.strip_prefix("~/")) {
            Some(rest) => home.join(rest),
            None => u,
        };
        std::fs::canonicalize(&u).unwrap_or(u)
    });
    let (exes, mounts, now) = (
        builds::running_from(Path::new("/proc")),
        builds::mounts(),
        builds::now(),
    );
    let rel = |p: &Path| format!("~/{}", p.strip_prefix(&home).unwrap_or(p).display());
    let mut total = 0;
    let emptied = stale(&home, days, now, &exes, &mounts, under.as_deref());
    for (path, n) in &emptied {
        total += n;
        println!(
            "{} {} ({} GiB)",
            if dry { "would empty" } else { "emptied" },
            rel(path),
            gib(*n)
        );
        if !dry {
            empty(path);
        }
    }
    let skip: Vec<PathBuf> = emptied.iter().map(|(p, _)| p.clone()).collect();
    let mut swept: BTreeMap<PathBuf, (usize, u64)> = BTreeMap::new();
    for (path, n) in sweepable(&home, sweep_days, now, &exes, &mounts, under.as_deref(), &skip) {
        total += n;
        // Reported per profile: target/debug, target/<triple>/release ...
        let key = path
            .parent()
            .and_then(Path::parent)
            .unwrap_or(&path)
            .to_path_buf();
        let e = swept.entry(key).or_default();
        e.0 += 1;
        e.1 += n;
        if !dry {
            remove(&path);
        }
    }
    for (key, (count, n)) in &swept {
        println!(
            "{} {}: {count} old artifacts ({} GiB)",
            if dry { "would sweep" } else { "swept" },
            rel(key),
            gib(*n)
        );
    }
    println!(
        "{} {} GiB (untouched for {} days; swept: older than {} days)",
        if dry { "would free" } else { "freed" },
        gib(total),
        g(days),
        g(sweep_days)
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    const DAY: f64 = 86400.0;

    struct Home {
        dir: PathBuf,
        now: f64,
    }

    impl Home {
        fn new(name: &str) -> Home {
            let dir = std::env::temp_dir().join(format!("deck-clean-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Home {
                dir,
                now: builds::now(),
            }
        }
        fn at(&self, age_days: f64) -> SystemTime {
            SystemTime::UNIX_EPOCH + Duration::from_secs_f64(self.now - age_days * DAY)
        }
        fn file(&self, rel: &str, age_days: f64) -> PathBuf {
            let p = self.dir.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, vec![b'x'; 4096]).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(self.at(age_days))
                .unwrap();
            p
        }
        /// A folder's own time (creating a file in it changed it to now).
        fn age(&self, rel: &str, age_days: f64) {
            std::fs::File::open(self.dir.join(rel))
                .unwrap()
                .set_modified(self.at(age_days))
                .unwrap();
        }
        fn target(&self, rel: &str) {
            self.file(&format!("{rel}/CACHEDIR.TAG"), 30.0);
        }
        fn rels(&self, v: Vec<(PathBuf, u64)>) -> Vec<String> {
            v.into_iter()
                .map(|(p, _)| p.strip_prefix(&self.dir).unwrap().display().to_string())
                .collect()
        }
        fn stale(&self, exes: &[&Path]) -> Vec<String> {
            let exes: HashSet<String> = exes.iter().map(|p| p.display().to_string()).collect();
            self.rels(stale(&self.dir, 7.0, self.now, &exes, &HashSet::new(), None))
        }
        fn swept(&self, exes: &[&Path], skip: &[PathBuf]) -> Vec<String> {
            let exes: HashSet<String> = exes.iter().map(|p| p.display().to_string()).collect();
            self.rels(sweepable(
                &self.dir,
                7.0,
                self.now,
                &exes,
                &HashSet::new(),
                None,
                skip,
            ))
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn old_profile_is_due_and_a_fresh_one_is_not() {
        let h = Home::new("old");
        h.target("src/a/target");
        h.file("src/a/target/release/deps/a", 20.0);
        h.age("src/a/target/release/deps", 20.0);
        h.age("src/a/target/release", 20.0);
        h.file("src/a/target/debug/deps/a", 1.0);
        assert_eq!(h.stale(&[]), ["src/a/target/release"]);
    }

    #[test]
    fn one_new_file_deep_inside_keeps_the_folder() {
        let h = Home::new("deep");
        h.target("src/a/target");
        h.file("src/a/target/ci/deps/old", 30.0);
        h.file("src/a/target/ci/deps/x/y/new", 2.0);
        for d in ["ci/deps/x/y", "ci/deps/x", "ci/deps", "ci"] {
            h.age(&format!("src/a/target/{d}"), 30.0);
        }
        assert!(h.stale(&[]).is_empty());
    }

    #[test]
    fn a_running_program_keeps_its_folder() {
        let h = Home::new("running");
        h.target("src/a/target");
        let exe = h.file("src/a/target/release/tool", 30.0);
        h.age("src/a/target/release", 30.0);
        assert!(h.stale(&[&exe]).is_empty());
    }

    #[test]
    fn files_in_target_itself_and_folders_without_a_tag_stay() {
        let h = Home::new("untagged");
        h.target("src/a/target");
        h.file("src/a/target/old.log", 30.0);
        h.file("src/b/build/out/old", 30.0);
        h.age("src/b/build/out", 30.0);
        assert!(h.stale(&[]).is_empty());
    }

    #[test]
    fn cache_git_dot_caches_and_mounts_are_not_gone_into() {
        let h = Home::new("skipped");
        for rel in [
            ".cache/x/target",
            "src/a/.git/target",
            "src/a/.pytest_cache",
            "mnt/target",
        ] {
            h.target(rel);
            h.file(&format!("{rel}/debug/f"), 30.0);
            h.age(&format!("{rel}/debug"), 30.0);
        }
        let mounts: HashSet<String> = [h.dir.join("mnt").display().to_string()].into();
        assert!(builds::build_dirs(&h.dir, builds::DEPTH, &mounts).is_empty());
    }

    #[test]
    fn sweep_takes_old_entries_of_a_folder_in_use() {
        let h = Home::new("sweep");
        h.target("src/a/target");
        h.file("src/a/target/debug/deps/libold-1.rlib", 20.0);
        h.file("src/a/target/debug/deps/libnew-2.rlib", 1.0);
        h.file("src/a/target/debug/incremental/a-old/s/f", 20.0);
        for d in ["incremental/a-old/s", "incremental/a-old"] {
            h.age(&format!("src/a/target/debug/{d}"), 20.0);
        }
        h.file("src/a/target/debug/incremental/a-new/s/f", 1.0);
        h.file("src/a/target/debug/a", 20.0); // the binary itself, outside deps/: stays
        assert_eq!(
            h.swept(&[], &[]),
            [
                "src/a/target/debug/deps/libold-1.rlib",
                "src/a/target/debug/incremental/a-old"
            ]
        );
    }

    #[test]
    fn sweep_goes_into_a_target_triple_and_spares_running_programs() {
        let h = Home::new("triple");
        h.target("src/a/target");
        let exe = h.file("src/a/target/x86_64-unknown-linux-musl/release/deps/tool-1", 20.0);
        h.file("src/a/target/x86_64-unknown-linux-musl/release/deps/old-2", 20.0);
        h.file("src/a/target/x86_64-unknown-linux-musl/release/new", 1.0);
        assert_eq!(
            h.swept(&[&exe], &[]),
            ["src/a/target/x86_64-unknown-linux-musl/release/deps/old-2"]
        );
    }

    #[test]
    fn sweep_leaves_what_is_emptied_whole() {
        let h = Home::new("skip");
        h.target("src/a/target");
        h.file("src/a/target/release/deps/old", 20.0);
        assert!(h.swept(&[], &[h.dir.join("src/a/target/release")]).is_empty());
    }

    #[test]
    fn empty_keeps_the_folder() {
        let h = Home::new("empty");
        h.target("src/a/target");
        h.file("src/a/target/release/deps/a", 30.0);
        h.file("src/a/target/release/b", 30.0);
        let path = h.dir.join("src/a/target/release");
        empty(&path);
        assert!(path.is_dir());
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0);
        assert!(h.dir.join("src/a/target/CACHEDIR.TAG").exists());
    }

    #[test]
    fn mount_escapes_and_numbers() {
        assert!(builds::mount_points("/dev/x /mnt/a\\040b btrfs rw 0 0\n").contains("/mnt/a b"));
        assert_eq!((g(7.0), g(1.5)), ("7".to_string(), "1.5".to_string()));
    }
}
