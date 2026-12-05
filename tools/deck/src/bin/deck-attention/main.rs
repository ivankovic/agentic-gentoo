//! deck-attention: things on deck that want a look, as one line each.
//! `deck-attention --details` explains each line, for the maintenance details terminal, and marks
//! the events (crashes, an unclean shutdown) as seen: they're dropped until a newer one happens.
//! `--seen` only marks them. `--json` is for the status bar (deck-status): each item with how soon
//! it wants a look, "now", "soon" or "backlog" (in the bar's popup only), its line and its detail.
//!
//!   repos     work that exists only on deck: a repository in ~/src with changes not committed, or
//!             commits on no remote, for more than a day; a week or more: soon, else backlog
//!   drift     config files that differ between deck and the agentic-gentoo repo (`./deploy.sh`),
//!             in content or in being executable. The files are those of `./deploy.sh <host>
//!             list`, for the host directory ~/.config/deck/host-dir names (else the repo's hosts/<hostname>);
//!             the repo is ~/src/agentic-gentoo unless ~/.config/deck/repo names another
//!   crashes   programs that crashed (dumped core) in the last 3 days, from coredumpctl; not
//!             programs in Portage's build directory (package tests during an emerge)
//!   unclean   the previous boot ended in a crash, reset or power loss, in the last 7 days
//!             (/var/lib/deck-health/unclean, written by etc/deck-health/check.py)
//!   portage   no @world update for 14 days, unread Gentoo news, preserved libraries waiting for
//!             `emerge @preserved-rebuild`, depclean blocked (/var/lib/deck-health/portage.json)
//!   snapshots build output inside the hourly snapshots of @home: ~/.cache, or any folder in the
//!             home marked as a cache (CACHEDIR.TAG), that isn't its own subvolume (deck-nosnap DIR)
//!   reviews   findings of AI reviews (deck patches review) nobody has decided about yet, and the
//!             daily automatic reviews that failed
//!   scans     updates the scan for malicious code (deck patches scan) flagged or couldn't scan in
//!             the last 14 days: the emerge wrapper refuses them until allowed
//!   disk      / or /efi more than 85% full
//!
//! Runs as the desktop user and takes well under a second. The only thing it writes is when the
//! events were last seen, in ~/.local/state/deck-attention/seen. A check that fails (a state file
//! it can't make sense of) becomes one line, "check failed: <name>", and the others still show.

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Local, TimeZone};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const SCAN_DAYS: f64 = 14.0;
const DAY: f64 = 86400.0;
const REPO_GRACE: f64 = DAY;
const REPO_SOON: f64 = 7.0 * DAY;
const CRASH_DAYS: u32 = 3;
const UNCLEAN_DAYS: f64 = 7.0;
const WORLD_DAYS: i64 = 14;
const FULL: u64 = 85;
/// How deep under the home to look for build output: ~/.claude/jobs/<id>/tmp/target is 5.
const SNAP_DEPTH: usize = 5;

/// A repository's work only on deck: (name, summary, detail lines, age in seconds).
type RepoWork = (String, String, Vec<String>, f64);

/// (level, line, detail lines). An empty line: seen, only in the details.
type Item = (String, String, Vec<String>);
type Check<T> = Box<dyn Fn(&Ctx) -> Result<T> + Sync>;

/// Where everything is, and the checks that ask the system; the tests replace them.
struct Ctx {
    home: PathBuf,
    repo: PathBuf,
    host: String,
    portage: PathBuf,
    unclean: PathBuf,
    seen: PathBuf,
    news: PathBuf,
    reviews: PathBuf,
    scans: PathBuf,
    /// For deploy.sh, beside the environment.
    env: Vec<(String, String)>,
    repos: Check<Vec<RepoWork>>,
    /// [(program, times)], in the order they first crashed.
    crashes: Check<Vec<(String, Vec<f64>)>>,
    snapshotted: Check<Vec<PathBuf>>,
    disks: Check<Vec<(String, String)>>,
}

fn now() -> f64 {
    deck::builds::now()
}

fn plural(n: usize, word: &str, words: Option<&str>) -> String {
    if n == 1 {
        format!("{n} {word}")
    } else {
        format!("{n} {}", words.map_or_else(|| format!("{word}s"), String::from))
    }
}

/// An ISO 8601 time as Python's datetime.fromisoformat reads them here (with an offset, or
/// without: local time).
fn iso(s: &str) -> Result<DateTime<Local>> {
    let s = s.trim();
    if let Ok(t) =
        DateTime::parse_from_rfc3339(s).or_else(|_| DateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%:z"))
    {
        return Ok(t.with_timezone(&Local));
    }
    for f in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(n) = chrono::NaiveDateTime::parse_from_str(s, f) {
            return Local
                .from_local_datetime(&n)
                .single()
                .context("a time that isn't");
        }
    }
    bail!("not an ISO time: {s:?}")
}

impl Ctx {
    fn real() -> Ctx {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let named = |name: &str| {
            std::fs::read_to_string(home.join(".config/deck").join(name))
                .ok()
                .map(|t| home.join(t.trim()))
        };
        let state =
            std::env::var_os("XDG_STATE_HOME").map_or_else(|| home.join(".local/state"), PathBuf::from);
        Ctx {
            repo: named("repo").unwrap_or_else(|| home.join("src/agentic-gentoo")),
            host: hostname(),
            portage: "/var/lib/deck-health/portage.json".into(),
            unclean: "/var/lib/deck-health/unclean".into(),
            seen: state.join("deck-attention/seen"),
            news: "/var/lib/gentoo/news".into(),
            reviews: state.join("deck/reviews/runs"),
            scans: state.join("deck/scan"),
            env: vec![],
            repos: Box::new(repos),
            crashes: Box::new(|_| crashes()),
            snapshotted: Box::new(|c| Ok(snapshotted(&c.home))),
            disks: Box::new(|_| Ok(disks())),
            home,
        }
    }

    fn named(&self, name: &str) -> Option<PathBuf> {
        std::fs::read_to_string(self.home.join(".config/deck").join(name))
            .ok()
            .map(|t| self.home.join(t.trim()))
    }
}

fn hostname() -> String {
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    // SAFETY: uname fills the struct we own.
    unsafe { libc::uname(&mut u) };
    // SAFETY: nodename is NUL-terminated by uname.
    unsafe { std::ffi::CStr::from_ptr(u.nodename.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

fn git(repo: &Path, args: &[&str]) -> String {
    Command::new("git")
        .args(args)
        .current_dir(repo)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

/// (name, summary, detail lines, age in seconds) for repositories in ~/src with work older than a
/// day: changes not committed, commits on no remote.
fn repos(c: &Ctx) -> Result<Vec<RepoWork>> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(c.home.join("src"))
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| p.join(".git").exists())
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    Ok(std::thread::scope(|s| {
        found
            .iter()
            .map(|r| s.spawn(move || repo_state(r)))
            .collect::<Vec<_>>()
            .into_iter()
            .filter_map(|t| t.join().ok().flatten())
            .collect()
    }))
}

fn repo_state(repo: &Path) -> Option<(String, String, Vec<String>, f64)> {
    let t = now();
    // --no-optional-locks: don't refresh the index, so this never collides with git you run.
    let status = git(repo, &["--no-optional-locks", "status", "--porcelain=v1", "-z"]);
    let (mut changed, mut entries) = (vec![], status.split('\0'));
    while let Some(e) = entries.next() {
        if e.len() > 3 {
            changed.push(e[3..].to_string());
            if e.starts_with(['R', 'C']) {
                entries.next(); // a rename or copy is followed by its old path
            }
        }
    }
    // How long uncommitted: the oldest change still on disk (deleted files don't count).
    let ages: Vec<f64> = changed
        .iter()
        .filter_map(|f| std::fs::symlink_metadata(repo.join(f)).ok())
        .map(|m| t - deck::builds::mtime(&m))
        .collect();
    let old_changes =
        !changed.is_empty() && (ages.iter().cloned().fold(0.0, f64::max) > REPO_GRACE || ages.is_empty());
    // Commits on local branches that no remote has, with their commit times.
    let log = git(
        repo,
        &["log", "--branches", "--not", "--remotes", "--format=%ct %h %s"],
    );
    let unpushed: Vec<(f64, String)> = log
        .lines()
        .filter(|l| !l.is_empty())
        .filter_map(|l| {
            l.split_once(' ')
                .and_then(|(t, s)| Some((t.parse().ok()?, s.to_string())))
        })
        .collect();
    let old_unpushed = unpushed.iter().any(|(c, _)| t - c > REPO_GRACE);
    if !(old_changes || old_unpushed) {
        return None;
    }
    let mut parts = vec![];
    if !changed.is_empty() {
        parts.push(plural(changed.len(), "change", None));
    }
    if !unpushed.is_empty() {
        parts.push(plural(unpushed.len(), "unpushed commit", None));
    }
    let mut detail: Vec<String> = unpushed.iter().take(5).map(|(_, s)| format!("  {s}")).collect();
    detail.extend(changed.iter().take(10).map(|f| format!("  changed: {f}")));
    if changed.len() > 10 {
        detail.push(format!("  ... and {} more", changed.len() - 10));
    }
    let age = ages
        .iter()
        .cloned()
        .chain(unpushed.iter().map(|(c, _)| t - c))
        .fold(0.0, f64::max);
    Some((
        repo.file_name()?.to_string_lossy().into_owned(),
        parts.join(", "),
        detail,
        age,
    ))
}

/// [(repo file, system path)] for this host, from `./deploy.sh <host> list`, with how to run it;
/// None when the repo or the host's directory isn't there.
#[allow(clippy::type_complexity)]
fn deployed(c: &Ctx) -> Result<Option<(Vec<(PathBuf, PathBuf)>, String)>> {
    let from_env = std::env::var_os("DECK_HOST_DIR").map(PathBuf::from).or_else(|| {
        c.env
            .iter()
            .find(|(k, _)| k == "DECK_HOST_DIR")
            .map(|(_, v)| v.into())
    });
    let (host_dir, pass) = match from_env {
        Some(d) => (Some(d), false),
        None => (c.named("host-dir"), true),
    };
    let dir_ok = host_dir
        .as_ref()
        .map_or_else(|| c.repo.join("hosts").join(&c.host).is_dir(), |d| d.is_dir());
    if !c.repo.join("deploy.sh").exists() || !dir_ok {
        return Ok(None);
    }
    let mut cmd = Command::new(c.repo.join("deploy.sh"));
    cmd.args([&c.host, "list"])
        .envs(c.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null());
    if pass && let Some(d) = &host_dir {
        cmd.env("DECK_HOST_DIR", d);
    }
    let out = cmd.output()?;
    if !out.status.success() {
        let err: Vec<String> = String::from_utf8_lossy(&out.stderr)
            .lines()
            .take(2)
            .map(|l| l.trim().to_string())
            .collect();
        bail!(
            "{}",
            if err.is_empty() {
                "deploy.sh list failed".into()
            } else {
                err.join(" ")
            }
        );
    }
    let pairs = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(src, rest)| {
            (
                c.repo.join(src),
                PathBuf::from(rest.split('\t').next().unwrap_or(rest)),
            )
        })
        .collect();
    let how = format!(
        "{}./deploy.sh {}",
        host_dir.map_or(String::new(), |d| format!("DECK_HOST_DIR={} ", d.display())),
        c.host
    );
    Ok(Some((pairs, how)))
}

fn executable(p: &Path) -> bool {
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: a NUL-terminated path.
    unsafe { libc::access(c.as_ptr(), libc::X_OK) == 0 }
}

/// ([(status, path)], how to run deploy.sh) where deck and the repo disagree, as `./deploy.sh
/// <host>` would list them; None when the repo isn't there.
#[allow(clippy::type_complexity)]
fn drift(c: &Ctx) -> Result<Option<(Vec<(String, String)>, String)>> {
    let Some((listed, how)) = deployed(c)? else {
        return Ok(None);
    };
    let mut found = vec![];
    for (src, dst) in listed {
        let Ok(wanted) = std::fs::read(&src) else { continue }; // deleted in the working tree
        match std::fs::read(&dst) {
            Ok(have) if have != wanted => found.push(("changed:".into(), dst.display().to_string())),
            Ok(_) if executable(&src) != executable(&dst) => {
                found.push(("mode:".into(), dst.display().to_string()))
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !dst.exists() => {
                found.push(("new:".into(), dst.display().to_string()))
            }
            Err(_) => {} // unreadable without root
        }
    }
    Ok(Some((found, how)))
}

/// {program: [times]} for core dumps in the last few days; not those in Portage's build directory.
fn crashes() -> Result<Vec<(String, Vec<f64>)>> {
    let out = Command::new("coredumpctl")
        .args([
            "--json=short",
            "--no-pager",
            &format!("--since=-{CRASH_DAYS}d"),
            "list",
        ])
        .stderr(Stdio::null())
        .output()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let entries: Vec<Value> = if text.trim().is_empty() {
        vec![]
    } else {
        serde_json::from_str(&text).unwrap_or_default()
    };
    let mut found: Vec<(String, Vec<f64>)> = vec![];
    for e in entries {
        let exe = e["exe"].as_str().unwrap_or("");
        if exe.starts_with("/var/tmp/portage/") {
            continue; // a package's own tests during a build
        }
        let name = if exe.is_empty() {
            "?".to_string()
        } else {
            exe.rsplit('/').next().unwrap_or(exe).to_string()
        };
        let t = e["time"].as_f64().unwrap_or(0.0) / 1e6;
        match found.iter_mut().find(|(n, _)| *n == name) {
            Some((_, times)) => times.push(t),
            None => found.push((name, vec![t])),
        }
    }
    Ok(found)
}

fn seen(c: &Ctx) -> f64 {
    std::fs::read_to_string(&c.seen)
        .ok()
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or(0.0)
}

fn mark_seen(c: &Ctx) -> Result<()> {
    std::fs::create_dir_all(c.seen.parent().context("a folder")?)?;
    let tmp = c.seen.with_file_name("seen.new");
    std::fs::write(&tmp, format!("{:.0}\n", now()))?;
    std::fs::rename(tmp, &c.seen)?;
    Ok(())
}

fn unclean(c: &Ctx) -> Option<f64> {
    let t = iso(&std::fs::read_to_string(&c.unclean).ok()?).ok()?.timestamp() as f64;
    (now() - t < UNCLEAN_DAYS * DAY).then_some(t)
}

fn portage(c: &Ctx) -> Result<Vec<(String, String)>> {
    let mut found = vec![];
    let Some(status) = std::fs::read_to_string(&c.portage)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    else {
        return Ok(vec![(
            "Portage status not checked yet".into(),
            "  sudo systemctl start deck-portage.service".into(),
        )]);
    };
    match &status["world_updated"] {
        Value::Null => found.push((
            "No @world update on record".into(),
            "  emerge --ask --update --deep --newuse @world".into(),
        )),
        Value::String(w) => {
            let age = (Local::now() - iso(w)?).num_seconds().div_euclid(86400);
            if age > WORLD_DAYS {
                found.push((
                    format!("@world last updated {age} days ago"),
                    format!("  last update {w}\n  emerge --ask --update --deep --newuse @world"),
                ));
            }
        }
        other => bail!("world_updated isn't a time: {other}"),
    }
    let preserved = status["preserved"].as_u64().unwrap_or(0);
    if preserved > 0 {
        found.push((
            plural(
                preserved as usize,
                "preserved library",
                Some("preserved libraries"),
            ),
            "  emerge @preserved-rebuild".into(),
        ));
    }
    if status["depclean_blocked"].as_bool().unwrap_or(false) {
        let why = status["depclean_reason"]
            .as_str()
            .filter(|r| !r.is_empty())
            .unwrap_or("see emerge -p --depclean");
        found.push((
            "Depclean is blocked".into(),
            format!("  {why}\n  usually fixed by an @world update"),
        ));
    }
    let unread: usize = std::fs::read_dir(&c.news)
        .map(|d| {
            d.flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".unread"))
                .map(|e| std::fs::read_to_string(e.path()).map_or(0, |t| t.split_whitespace().count()))
                .sum()
        })
        .unwrap_or(0);
    if unread > 0 {
        found.push((
            plural(unread, "unread Gentoo news item", None),
            "  eselect news read".into(),
        ));
    }
    Ok(found)
}

fn json_files(dir: &Path, depth: usize) -> Vec<PathBuf> {
    let mut out = vec![];
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in rd.flatten() {
        let p = e.path();
        if depth > 0 && p.is_dir() {
            out.extend(json_files(&p, depth - 1));
        } else if depth == 0 && p.extension().is_some_and(|x| x == "json") {
            out.push(p);
        }
    }
    // In the folder's own order, as Python's glob had them: the order of the subjects in a line.
    out
}

/// Subjects with findings not decided yet, and failed automatic runs.
fn reviews(c: &Ctx) -> Result<Vec<(String, String)>> {
    let mut open_by: Vec<(String, Vec<Value>)> = vec![];
    let mut failed = vec![];
    for f in json_files(&c.reviews, 0) {
        let Some(r) = std::fs::read_to_string(&f)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        else {
            continue;
        };
        match r["status"].as_str() {
            Some("done") => {
                let subject = r["subject"]
                    .as_str()
                    .ok_or_else(|| anyhow!("KeyError: 'subject'"))?
                    .to_string();
                let open: Vec<Value> = r["findings"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|x| matches!(x["status"].as_str().unwrap_or("open"), "" | "open"))
                    .cloned()
                    .collect();
                match open_by.iter_mut().find(|(s, _)| *s == subject) {
                    Some((_, xs)) => xs.extend(open),
                    None => open_by.push((subject, open)),
                }
            }
            Some("failed")
                if r["auto"].as_bool().unwrap_or(false)
                    && now() - r["started"].as_f64().unwrap_or(0.0) < 3.0 * DAY =>
            {
                failed.push(r)
            }
            _ => {}
        }
    }
    open_by.retain(|(_, xs)| !xs.is_empty());
    let mut found = vec![];
    if !open_by.is_empty() {
        let counts = |xs: &[Value]| {
            let high = xs
                .iter()
                .filter(|x| {
                    matches!(
                        x["severity"].as_str().unwrap_or("").to_lowercase().as_str(),
                        "high" | "critical"
                    )
                })
                .count();
            if high > 0 {
                format!("{high} high of {}", xs.len())
            } else {
                plural(xs.len(), "finding", None)
            }
        };
        let names: Vec<&str> = open_by.iter().map(|(s, _)| s.as_str()).collect();
        let mut sorted = open_by.clone();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        let mut detail: Vec<String> = sorted
            .iter()
            .map(|(s, xs)| format!("  {s}: {} open", counts(xs)))
            .collect();
        detail.push(
            "  deck patches, tab 4 Review: f lists them; x fixed, n doesn't apply here, w won't fix".into(),
        );
        found.push((
            format!("Review findings to decide: {}", names.join(", ")),
            detail.join("\n"),
        ));
    }
    if !failed.is_empty() {
        let detail: Vec<String> = failed
            .iter()
            .map(|r| {
                format!(
                    "  {} ({}): {}",
                    r["subject"].as_str().unwrap_or(""),
                    r["kind"].as_str().unwrap_or(""),
                    r["error"].as_str().unwrap_or("")
                )
            })
            .collect();
        found.push((
            format!("{} failed", plural(failed.len(), "automatic review", None)),
            detail.join("\n"),
        ));
    }
    Ok(found)
}

/// Updates the scan blocks, recent and not installed anyway.
fn scans(c: &Ctx) -> Result<Vec<(String, String)>> {
    let mut blocked = vec![];
    for f in json_files(&c.scans, 1) {
        let Some(v) = std::fs::read_to_string(&f)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        else {
            continue;
        };
        if matches!(v["status"].as_str(), Some("flagged" | "failed"))
            && now() - v["when"].as_f64().unwrap_or(0.0) < SCAN_DAYS * DAY
        {
            let cpv = v["cpv"].as_str().ok_or_else(|| anyhow!("KeyError: 'cpv'"))?;
            if !Path::new("/var/db/pkg").join(cpv).exists() {
                blocked.push(v);
            }
        }
    }
    if blocked.is_empty() {
        return Ok(vec![]);
    }
    let names: Vec<&str> = blocked.iter().filter_map(|v| v["cpv"].as_str()).collect();
    let mut detail: Vec<String> = blocked
        .iter()
        .map(|v| {
            let report = v["report"]
                .as_str()
                .filter(|r| !r.is_empty())
                .map_or(String::new(), |r| format!("\n    report: {r}"));
            format!(
                "  {} ({}): {}{report}",
                v["cpv"].as_str().unwrap_or(""),
                v["status"].as_str().unwrap_or(""),
                v["why"].as_str().unwrap_or("")
            )
        })
        .collect();
    detail.push("  After a look: deck patches scan allow <cpv> --note '...'".into());
    Ok(vec![(
        format!("Updates blocked by the scan: {}", names.join(", ")),
        detail.join("\n"),
    )])
}

/// A subvolume's root is inode 256 (for stat; readdir reports another number).
fn subvolume(p: &Path) -> bool {
    std::fs::symlink_metadata(p).map_or(true, |m| std::os::unix::fs::MetadataExt::ino(&m) == 256)
}

/// Rebuildable folders the hourly @home snapshots still include: ~/.cache, and any folder under
/// the home marked as a cache (CACHEDIR.TAG) that isn't its own subvolume.
fn snapshotted(home: &Path) -> Vec<PathBuf> {
    fn walk(d: &Path, depth: usize, found: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        let entries: Vec<std::fs::DirEntry> = rd.flatten().collect();
        if entries
            .iter()
            .any(|e| e.file_name() == "CACHEDIR.TAG" && e.file_type().is_ok_and(|t| t.is_file()))
        {
            // Not the small caches tools keep in a project (.pytest_cache, .venv), nor uv's tool
            // environments: what churns is build output.
            let name = d.file_name().unwrap_or_default().to_string_lossy();
            if !name.starts_with('.') && !format!("{}/", d.display()).contains("/.local/share/uv/") {
                found.push(d.to_path_buf());
            }
            return;
        }
        if depth == SNAP_DEPTH {
            return;
        }
        for e in entries {
            let n = e.file_name();
            if e.file_type().is_ok_and(|t| t.is_dir())
                && n != ".git"
                && n != "node_modules"
                && !subvolume(&e.path())
            {
                walk(&e.path(), depth + 1, found);
            }
        }
    }
    let mut found = vec![];
    let cache = home.join(".cache");
    if std::fs::symlink_metadata(&cache).is_ok_and(|m| m.is_dir()) && !subvolume(&cache) {
        found.push(cache);
    }
    for e in std::fs::read_dir(home).into_iter().flatten().flatten() {
        if e.file_type().is_ok_and(|t| t.is_dir()) && e.file_name() != ".cache" && !subvolume(&e.path()) {
            walk(&e.path(), 1, &mut found);
        }
    }
    found.sort();
    found
}

fn disks() -> Vec<(String, String)> {
    let mut found = vec![];
    for mount in ["/", "/efi"] {
        let c = std::ffi::CString::new(mount).expect("no NUL");
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: statvfs fills the struct we own.
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 || st.f_blocks == 0 {
            continue;
        }
        let used = 100 - st.f_bavail * 100 / st.f_blocks;
        if used > FULL {
            found.push((
                format!("{mount} is {used}% full"),
                format!("  ncdu -x {mount}; podman system prune; old snapshots in /.snapshots"),
            ));
        }
    }
    found
}

/// The check's items, or, when it fails, one item saying which check failed: a state file it
/// can't make sense of doesn't take the other lines with it.
fn guarded(name: &str, r: Result<Vec<Item>>) -> Vec<Item> {
    r.unwrap_or_else(|e| {
        let exe =
            std::env::current_exe().map_or_else(|_| "deck-attention".into(), |p| p.display().to_string());
        vec![(
            "soon".into(),
            format!("check failed: {name}"),
            vec![format!("check failed: {name} ({e:#}); deck-attention is {exe}")],
        )]
    })
}

fn tilde(c: &Ctx, p: &Path) -> String {
    p.strip_prefix(&c.home)
        .map_or_else(|_| p.display().to_string(), |r| format!("~/{}", r.display()))
}

fn repo_items(c: &Ctx) -> Result<Vec<Item>> {
    Ok((c.repos)(c)?
        .into_iter()
        .map(|(name, summary, detail, age)| {
            let mut d = vec![format!("~/src/{name}: {summary}")];
            d.extend(detail);
            (
                (if age > REPO_SOON { "soon" } else { "backlog" }).to_string(),
                format!("Only on deck: {name} ({summary})"),
                d,
            )
        })
        .collect())
}

fn drift_items(c: &Ctx) -> Result<Vec<Item>> {
    let Some((d, how)) = drift(c)? else {
        return Ok(vec![]);
    };
    if d.is_empty() {
        return Ok(vec![]);
    }
    let mut detail = vec![format!(
        "Config differs from the agentic-gentoo repo (cd {}; {how}):",
        tilde(c, &c.repo)
    )];
    detail.extend(d.iter().map(|(s, p)| format!("  {s:9} {p}")));
    Ok(vec![(
        "soon".into(),
        format!("Config differs from repo: {}", plural(d.len(), "file", None)),
        detail,
    )])
}

fn when(t: f64, f: &str) -> String {
    Local
        .timestamp_opt(t as i64, 0)
        .single()
        .map_or_else(String::new, |d| d.format(f).to_string())
}

fn crash_items(c: &Ctx, last_seen: f64) -> Result<Vec<Item>> {
    let found = (c.crashes)(c)?;
    if found.is_empty() {
        return Ok(vec![]);
    }
    let new: Vec<(&String, usize)> = found
        .iter()
        .map(|(p, t)| (p, t.iter().filter(|x| **x > last_seen).count()))
        .filter(|(_, n)| *n > 0)
        .collect();
    let mut detail = vec![format!(
        "Crashes in the last {CRASH_DAYS} days (coredumpctl info <program> for the stack):"
    )];
    for (p, times) in &found {
        let shown: Vec<String> = times[times.len().saturating_sub(5)..]
            .iter()
            .map(|t| {
                format!(
                    "{}{}",
                    when(*t, "%a %d %b %H:%M"),
                    if *t > last_seen { " (new)" } else { "" }
                )
            })
            .collect();
        detail.push(format!("  {p}: {}", shown.join(", ")));
    }
    let line = format!(
        "Crashed: {}",
        new.iter()
            .map(|(p, n)| if *n > 1 {
                format!("{p} {n}×")
            } else {
                p.to_string()
            })
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(vec![if new.is_empty() {
        ("seen".into(), String::new(), detail)
    } else {
        ("soon".into(), line, detail)
    }])
}

fn unclean_items(c: &Ctx, last_seen: f64) -> Vec<Item> {
    let Some(u) = unclean(c) else { return vec![] };
    let stamp = when(u, "%a %d %b, %H:%M");
    let detail = vec![format!("Unclean shutdown before {stamp} (see Disk health below)")];
    if u > last_seen {
        vec![("now".into(), format!("Unclean shutdown before {stamp}"), detail)]
    } else {
        vec![("seen".into(), String::new(), detail)]
    }
}

fn snapshot_items(c: &Ctx) -> Result<Vec<Item>> {
    let snap = (c.snapshotted)(c)?;
    if snap.is_empty() {
        return Ok(vec![]);
    }
    let src = c.home.join("src");
    let names: Vec<String> = snap
        .iter()
        .map(|d| {
            d.strip_prefix(&src)
                .map_or_else(|_| tilde(c, d), |r| r.display().to_string())
        })
        .collect();
    let paths: Vec<String> = snap
        .iter()
        .map(|d| {
            d.display()
                .to_string()
                .replacen(&c.home.display().to_string(), "~", 1)
        })
        .collect();
    Ok(vec![(
        "soon".into(),
        format!("Build output in snapshots: {}", names.join(", ")),
        vec![
            "Build output in the hourly snapshots of @home (stop builds, then):".into(),
            format!("  deck-nosnap {}", paths.join(" ")),
        ],
    )])
}

/// A check that gives [(line, detail)], as items at one level.
fn lines_of(level: &str, r: Result<Vec<(String, String)>>) -> Result<Vec<Item>> {
    Ok(r?
        .into_iter()
        .map(|(line, detail)| (level.to_string(), line.clone(), vec![format!("{line}:"), detail]))
        .collect())
}

/// (items, whether there are events): every check's items, each check on its own; events are the
/// crashes' and the unclean shutdown's, which --details marks as seen.
fn gather(c: &Ctx) -> (Vec<Item>, bool) {
    let last_seen = seen(c);
    // The slow checks (git in every repo, the drift compare, coredumpctl) run side by side.
    let (repo, d, cr) = std::thread::scope(|s| {
        let a = s.spawn(|| guarded("repos", repo_items(c)));
        let b = s.spawn(|| guarded("drift", drift_items(c)));
        let k = s.spawn(|| guarded("crashes", crash_items(c, last_seen)));
        (
            a.join().unwrap_or_default(),
            b.join().unwrap_or_default(),
            k.join().unwrap_or_default(),
        )
    });
    let u = unclean_items(c, last_seen);
    let events = !cr.is_empty() || !u.is_empty();
    let mut items: Vec<Item> = [repo, d, cr, u].concat();
    items.extend(guarded("snapshots", snapshot_items(c)));
    items.extend(guarded("portage", lines_of("soon", portage(c))));
    items.extend(guarded("scans", lines_of("soon", scans(c))));
    items.extend(guarded("reviews", lines_of("backlog", reviews(c))));
    items.extend(guarded("disk", lines_of("now", (c.disks)(c))));
    (items, events)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let c = Ctx::real();
    if args == ["--seen"] {
        if let Err(e) = mark_seen(&c) {
            eprintln!("deck-attention: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    let (details, as_json) = (
        args.iter().any(|a| a == "--details"),
        args.iter().any(|a| a == "--json"),
    );
    let (items, events) = gather(&c);
    if as_json {
        let out: Vec<Value> = items
            .iter()
            .map(|(l, line, d)| json!({"level": l, "line": line, "detail": d.join("\n")}))
            .collect();
        println!("{}", Value::Array(out));
        return;
    }
    let mut text: Vec<String> = items.iter().flat_map(|(_, _, d)| d.clone()).collect();
    if details {
        if events {
            text.push("(Crashes and the unclean shutdown above are now marked as seen.)".into());
        }
        let _ = mark_seen(&c);
    }
    let lines: Vec<String> = items
        .iter()
        .filter(|(_, l, _)| !l.is_empty())
        .map(|(_, l, _)| l.clone())
        .collect();
    let shown = if details { text } else { lines };
    println!(
        "{}",
        if shown.is_empty() {
            if details {
                "nothing".to_string()
            } else {
                String::new()
            }
        } else {
            shown.join("\n")
        }
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("deck-attention-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A context whose system checks find nothing, its state files in `d`.
    fn quiet(d: &Path) -> Ctx {
        std::fs::write(
            d.join("portage.json"),
            json!({"world_updated": "2020-01-01T00:00:00+00:00"}).to_string(),
        )
        .unwrap();
        Ctx {
            home: d.into(),
            repo: d.join("no-repo"),
            host: "t".into(),
            portage: d.join("portage.json"),
            unclean: d.join("unclean"),
            seen: d.join("seen"),
            news: d.join("news"),
            reviews: d.join("reviews"),
            scans: d.join("scan"),
            env: vec![],
            repos: Box::new(|_| Ok(vec![])),
            crashes: Box::new(|_| Ok(vec![])),
            snapshotted: Box::new(|_| Ok(vec![])),
            disks: Box::new(|_| Ok(vec![])),
        }
    }

    fn lines(c: &Ctx) -> Vec<String> {
        gather(c).0.into_iter().map(|(_, l, _)| l).collect()
    }

    #[test]
    fn healthy_state() {
        let d = tmp("healthy");
        let l = lines(&quiet(&d));
        assert_eq!(l.len(), 1);
        assert!(
            l[0].starts_with("@world last updated ") && l[0].ends_with(" days ago"),
            "{l:?}"
        );
    }

    #[test]
    fn broken_files_fail_only_their_check() {
        let d = tmp("broken");
        let mut c = quiet(&d);
        std::fs::write(&c.portage, json!({"world_updated": "last tuesday"}).to_string()).unwrap();
        std::fs::create_dir_all(&c.reviews).unwrap();
        std::fs::write(
            c.reviews.join("a.json"),
            json!({"status": "done", "findings": [{}]}).to_string(),
        )
        .unwrap(); // no subject
        std::fs::create_dir_all(c.scans.join("x")).unwrap();
        std::fs::write(
            c.scans.join("x/a.json"),
            json!({"status": "flagged", "when": now()}).to_string(),
        )
        .unwrap(); // no cpv
        c.disks = Box::new(|_| Ok(vec![("/ is 99% full".into(), "  ncdu".into())]));
        c.repos = Box::new(|_| bail!("division by zero"));
        let items = gather(&c).0;
        let l: Vec<&str> = items.iter().map(|(_, l, _)| l.as_str()).collect();
        assert_eq!(
            l,
            [
                "check failed: repos",
                "check failed: portage",
                "check failed: scans",
                "check failed: reviews",
                "/ is 99% full"
            ]
        );
        assert!(
            items
                .iter()
                .filter(|(_, l, _)| l.starts_with("check failed"))
                .all(|(lv, _, _)| lv == "soon")
        );
    }

    #[test]
    fn good_files_beside_a_broken_check() {
        let d = tmp("good");
        let c = quiet(&d);
        std::fs::write(&c.portage, "{}").unwrap();
        std::fs::write(&c.unclean, "not a time\n").unwrap();
        std::fs::create_dir_all(&c.reviews).unwrap();
        std::fs::write(
            c.reviews.join("a.json"),
            json!({"status": "done", "subject": "ours/x", "findings": [{}]}).to_string(),
        )
        .unwrap();
        std::fs::write(c.reviews.join("b.json"), "{ not json").unwrap();
        assert_eq!(
            lines(&c),
            ["No @world update on record", "Review findings to decide: ours/x"]
        );
    }

    #[test]
    fn a_number_for_a_time_fails_its_check() {
        let d = tmp("number");
        let c = quiet(&d);
        std::fs::write(&c.portage, json!({"world_updated": 5}).to_string()).unwrap();
        assert_eq!(lines(&c), ["check failed: portage"]);
    }

    /// The drift check against a made-up repository and root, through the real deploy.sh.
    struct Drift {
        d: PathBuf,
        repo: PathBuf,
        root: PathBuf,
        home: PathBuf,
    }

    impl Drift {
        fn new(name: &str) -> Drift {
            let d = tmp(name);
            let (repo, root, home) = (d.join("repo"), d.join("root"), d.join("home"));
            for (rel, text) in [
                ("hosts/base/etc/shared.conf", "shared\n"),
                ("hosts/t/etc/a.conf", "a\n"),
                ("hosts/t/usr-local/bin/tool", "#!/bin/sh\n"),
                ("hosts/t/recovery/README.md", "r\n"),
                ("hosts/t/home/.config/h.conf", "h\n"),
                ("hosts/t/inherit", "hosts/base/etc/shared.conf\n"),
            ] {
                std::fs::create_dir_all(repo.join(rel).parent().unwrap()).unwrap();
                std::fs::write(repo.join(rel), text).unwrap();
            }
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                repo.join("hosts/t/usr-local/bin/tool"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            std::fs::copy(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy.sh"),
                repo.join("deploy.sh"),
            )
            .unwrap();
            for args in [
                &["init", "-q", "."][..],
                &["add", "-A"],
                &["commit", "-q", "-m", "test"],
            ] {
                git_in(&repo, args);
            }
            std::fs::create_dir_all(&home).unwrap();
            Drift { d, repo, root, home }
        }
        fn ctx(&self) -> Ctx {
            let mut c = quiet(&self.d);
            c.home = self.home.clone();
            c.repo = self.repo.clone();
            c.env = vec![
                ("HOME".into(), self.home.display().to_string()),
                ("DEPLOY_ROOT".into(), self.root.display().to_string()),
            ];
            c
        }
        fn put(&self, rel: &str, text: &str) {
            let f = self.root.join(rel);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, text).unwrap();
        }
    }

    fn git_in(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .args(["-c", "user.name=test", "-c", "user.email=test@example.invalid"])
            .args(args)
            .current_dir(dir)
            .env_remove("DECK_HOST_DIR")
            .output()
            .unwrap();
        assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
    }

    #[test]
    fn drift_in_content_mode_inherit_and_recovery() {
        if std::env::var_os("DECK_HOST_DIR").is_some() {
            return;
        }
        let t = Drift::new("drift");
        t.put("etc/a.conf", "a\n");
        t.put("etc/shared.conf", "edited\n");
        t.put("usr/local/bin/tool", "#!/bin/sh\n"); // not executable
        std::fs::create_dir_all(t.home.join(".config")).unwrap();
        std::fs::write(t.home.join(".config/h.conf"), "h\n").unwrap();
        let c = t.ctx();
        let (mut found, how) = drift(&c).unwrap().unwrap();
        found.sort();
        let r = t.root.display();
        assert_eq!(
            found,
            [
                ("changed:".to_string(), format!("{r}/etc/shared.conf")),
                ("mode:".to_string(), format!("{r}/usr/local/bin/tool")),
                ("new:".to_string(), format!("{r}/etc/deck-recovery/RECOVERY.md")),
            ]
        );
        assert_eq!(how, "./deploy.sh t");
        assert!(
            drift_items(&c).unwrap()[0]
                .1
                .contains("Config differs from repo: 3 files")
        );
        let _ = std::fs::remove_dir_all(&t.d);
    }

    #[test]
    fn drift_of_a_host_dir_file() {
        if std::env::var_os("DECK_HOST_DIR").is_some() {
            return;
        }
        let t = Drift::new("hostdir");
        let ext = t.home.join("elsewhere");
        std::fs::create_dir_all(ext.join("etc")).unwrap();
        std::fs::write(ext.join("etc/ext.conf"), "x\n").unwrap();
        for args in [
            &["init", "-q", "."][..],
            &["add", "-A"],
            &["commit", "-q", "-m", "test"],
        ] {
            git_in(&ext, args);
        }
        std::fs::create_dir_all(t.home.join(".config/deck")).unwrap();
        std::fs::write(t.home.join(".config/deck/host-dir"), "elsewhere\n").unwrap();
        let (found, how) = drift(&t.ctx()).unwrap().unwrap();
        assert_eq!(
            found,
            [("new:".to_string(), format!("{}/etc/ext.conf", t.root.display()))]
        );
        assert_eq!(how, format!("DECK_HOST_DIR={} ./deploy.sh t", ext.display()));
        let _ = std::fs::remove_dir_all(&t.d);
    }

    #[test]
    fn no_host_directory_is_no_item_and_a_failing_list_one_failed_check() {
        if std::env::var_os("DECK_HOST_DIR").is_some() {
            return;
        }
        let t = Drift::new("nohost");
        let mut c = t.ctx();
        c.host = "nowhere".into();
        assert!(drift(&c).unwrap().is_none());
        assert!(drift_items(&c).unwrap().is_empty());
        std::fs::write(t.repo.join("hosts/t/inherit"), "hosts/base/nonsense\n").unwrap();
        let l: Vec<String> = guarded("drift", drift_items(&t.ctx()))
            .into_iter()
            .map(|(_, l, _)| l)
            .collect();
        assert_eq!(l, ["check failed: drift"]);
        let _ = std::fs::remove_dir_all(&t.d);
    }

    #[test]
    fn iso_times() {
        assert!(iso("2026-11-24T17:54:28+01:00").is_ok());
        assert!(iso("2026-11-24T17:54:28").is_ok());
        assert!(iso("last tuesday").is_err());
    }
}
