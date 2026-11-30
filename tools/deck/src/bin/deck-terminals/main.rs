//! deck-terminals: after a crash or a flat battery, reopen the foot terminals where they were.
//!
//! `deck-terminals --watch` runs as a user service (home/.config/systemd/user/deck-terminals.service)
//! for the whole niri session. Every 10 s it records each foot window: its workspace, column and
//! place in the column, width, the shell's directory and what is running in it (the terminal's
//! foreground program). It writes ~/.local/state/deck-terminals/session.json only when that
//! changes, and syncs it to disk, so a reset loses at most the last 10 s. Stopping the service
//! (logout, shutdown, reboot) marks the file clean, except when the battery is nearly empty and
//! discharging: that shutdown is upower's (CriticalPowerAction; the deck can't hibernate, so it
//! powers off), not yours. `deck-terminals --relogin` logs out so that they come back: it saves
//! them now, leaves a marker that keeps the stop from marking the file clean, and quits niri; log
//! in again and they reopen. `deck-terminals --reboot` does the same and reboots.
//!
//! At the start of a session, a file that isn't marked clean means the previous one ended in a
//! crash, reset, power loss or flat battery. If no foot window is open yet, each terminal is
//! opened again in its directory, in the same order and widths on the same workspaces, and the
//! focused one is focused. What was running comes back through ~/.bashrc (DECK_RESTORE_CMD):
//!
//!   ssh, nvim, vim   run again as they were (nvim offers its swap file for recovery)
//!   deck, deck-mail  run again (`deck mail view`; a draft it was editing: e on it, and nvim
//!                    offers the swap file)
//!   ghr              run again (it keeps its own tab, selection and scroll in ~/.ghr)
//!   claude           resumed: `claude --resume <session>`, the session found by the window title
//!                    (Claude Code's title for it) in ~/.claude/projects/<directory>/; when no title
//!                    matches, `claude --continue`
//!   vibe             resumed the same way, its sessions in ~/.vibe/logs/session/unified/
//!   jail ...         back in the jail (/usr/local/bin/jail), by the same rules for what it ran;
//!                    a jailed claude's sessions are in the jail's home. Only the jail command as
//!                    you typed it: what runs inside a jail (an editor started from its shell) is
//!                    never what comes back, in the jail or out of it
//!   anything else    not run, but on ↑ in that shell's history
//!
//! Not restored: scrollback, shell variables, programs mid-run, windows other than foot, and foot
//! windows that run a command instead of an interactive shell (foot -e, bash -c).

use serde_json::{Map, Value, json};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const INTERVAL: u64 = 10;
const RERUN: [&str; 7] = ["ssh", "nvim", "vim", "mmm", "deck-mail", "deck-patches", "ghr"];
/// Discharging at this or less when the service stops: upower is powering off (its
/// PercentageAction is 2%), so the session should come back.
const LOW_BATTERY: i64 = 5;
const SHELLS: [&str; 4] = ["bash", "sh", "zsh", "fish"];

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

fn state() -> PathBuf {
    home().join(".local/state/deck-terminals/session.json")
}

/// Left by --relogin and --reboot: the coming logout is to be undone, like a crash. It holds why.
fn relogin() -> PathBuf {
    state().with_file_name("relogin")
}

fn projects() -> PathBuf {
    home().join(".claude/projects")
}

fn vibe_sessions() -> PathBuf {
    home().join(".vibe/logs/session/unified")
}

/// What /usr/local/bin/jail gives jailed programs as their home.
fn jail_home() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map_or_else(|| home().join(".local/share"), PathBuf::from)
        .join("jail/home")
}

fn name_of(p: &str) -> String {
    Path::new(p)
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

/// The processes as deck-terminals sees them: /proc, or a made-up table in the tests.
trait Procs {
    fn parent(&self, pid: i32) -> i32;
    fn argv(&self, pid: i32) -> Vec<String>;
    /// In jail.slice, where /usr/local/bin/jail puts all it starts (the jail script itself stays
    /// outside). One that can't be looked at counts as jailed.
    fn in_jail(&self, pid: i32) -> bool;
    fn children(&self, pid: i32) -> Vec<i32>;
    fn cwd(&self, pid: i32) -> Option<String>;
    /// The pid of the shell terminal's foreground process group, or None at the prompt.
    fn foreground(&self, shell: i32) -> Option<i32>;
    fn claude_session(&self, cwd: &str, title: &str, projects: &Path) -> Option<String>;
    fn vibe_session(&self, cwd: &str, title: &str, sessions: &Path) -> Option<String>;
}

struct Proc;

impl Procs for Proc {
    fn parent(&self, pid: i32) -> i32 {
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("PPid:").and_then(|v| v.trim().parse().ok()))
            })
            .unwrap_or(0)
    }
    fn argv(&self, pid: i32) -> Vec<String> {
        std::fs::read(format!("/proc/{pid}/cmdline"))
            .map(|b| {
                String::from_utf8_lossy(&b)
                    .split('\0')
                    .filter(|a| !a.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    }
    fn in_jail(&self, pid: i32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/cgroup")).map_or(true, |c| c.contains("/jail.slice/"))
    }
    fn children(&self, pid: i32) -> Vec<i32> {
        let mut out = vec![];
        let mut tasks: Vec<PathBuf> = std::fs::read_dir(format!("/proc/{pid}/task"))
            .map(|d| d.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        tasks.sort();
        for t in tasks {
            if let Ok(c) = std::fs::read_to_string(t.join("children")) {
                out.extend(c.split_whitespace().filter_map(|p| p.parse::<i32>().ok()));
            }
        }
        out
    }
    fn cwd(&self, pid: i32) -> Option<String> {
        std::fs::read_link(format!("/proc/{pid}/cwd"))
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
    }
    fn foreground(&self, shell: i32) -> Option<i32> {
        let stat = std::fs::read_to_string(format!("/proc/{shell}/stat")).ok()?;
        let tpgid: i32 = stat.rsplit_once(')')?.1.split_whitespace().nth(5)?.parse().ok()?;
        (tpgid > 0 && tpgid != shell).then_some(tpgid)
    }
    fn claude_session(&self, cwd: &str, title: &str, projects: &Path) -> Option<String> {
        claude_session(cwd, title, projects)
    }
    fn vibe_session(&self, cwd: &str, title: &str, sessions: &Path) -> Option<String> {
        vibe_session(cwd, title, sessions)
    }
}

/// The title without what a program puts before it (a spinner, an icon): from its first word
/// character, ( or [.
fn bare_title(title: &str) -> String {
    let start = title
        .char_indices()
        .find(|(_, c)| c.is_alphanumeric() || *c == '_' || *c == '(' || *c == '[')
        .map_or(title.len(), |(i, _)| i);
    title[start..].trim().to_string()
}

thread_local! {
    static SESSIONS: RefCell<HashMap<(String, String, PathBuf), Option<String>>> = RefCell::new(HashMap::new());
}

/// The Claude Code session whose title the window shows, newest first; None if none does.
fn claude_session(cwd: &str, title: &str, projects: &Path) -> Option<String> {
    let title = bare_title(title);
    let key = (cwd.to_string(), title.clone(), projects.to_path_buf());
    if let Some(found) = SESSIONS.with(|s| s.borrow().get(&key).cloned()) {
        return found;
    }
    let needle = format!(
        "\"aiTitle\":{}",
        serde_json::to_string(&title).unwrap_or_default()
    );
    let dir: String = cwd
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(projects.join(dir))
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
                .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
                .collect()
        })
        .unwrap_or_default();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    let found = if title.is_empty() {
        None
    } else {
        files.into_iter().find_map(|(_, f)| {
            let data = std::fs::read(&f).ok()?;
            data.windows(needle.len())
                .any(|w| w == needle.as_bytes())
                .then(|| f.file_stem().unwrap_or_default().to_string_lossy().into_owned())
        })
    };
    SESSIONS.with(|s| s.borrow_mut().insert(key, found.clone()));
    found
}

/// The Vibe session whose title the window shows and that ran in the cwd, newest first; None if
/// none does. Subagents and archived sessions don't come back.
fn vibe_session(cwd: &str, title: &str, sessions: &Path) -> Option<String> {
    let title = bare_title(title);
    if title.is_empty() {
        return None;
    }
    let mut best: Option<(std::time::SystemTime, String)> = None;
    for e in std::fs::read_dir(sessions).ok()?.flatten() {
        let meta = e.path().join("meta.json");
        let Ok(text) = std::fs::read_to_string(&meta) else {
            continue;
        };
        let Ok(d) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let set = |v: &Value| !(v.is_null() || v == &json!("") || v == &json!(false));
        if set(&d["parent_session_id"])
            || set(&d["archived_at"])
            || d["title"].as_str() != Some(title.as_str())
        {
            continue;
        }
        if d["environment"]["working_directory"].as_str() != Some(cwd) {
            continue;
        }
        let Ok(age) = std::fs::metadata(&meta).and_then(|m| m.modified()) else {
            continue;
        };
        if best.as_ref().is_none_or(|(t, _)| age > *t) {
            best = Some((age, d["session_id"].as_str().unwrap_or("").to_string()));
        }
    }
    best.map(|(_, id)| id)
}

/// Whether an argv is the jail script's: "bash /usr/local/bin/jail ...".
fn is_jail(cmd: &[String]) -> bool {
    cmd.len() > 1 && SHELLS.contains(&name_of(&cmd[0]).as_str()) && name_of(&cmd[1]) == "jail"
}

/// The process whose command line stands for the terminal's foreground program, and that command
/// line. For a host program, itself. A jailed program shares the terminal and can be its
/// foreground (the jail's shell hands it over to what it starts), with a command line of its own
/// choosing: for one, the jail script that holds it, the outermost on the way up to the shell and
/// outside the jail itself, is what counts; when there is none, nothing.
fn host_command(p: &dyn Procs, fg: i32, shell: i32) -> (i32, Vec<String>) {
    if !p.in_jail(fg) {
        return (fg, p.argv(fg));
    }
    let (mut outer, mut pid) = (None, fg);
    for _ in 0..64 {
        pid = p.parent(pid);
        if pid == shell {
            return outer.map_or((fg, vec![]), |o| (o, p.argv(o)));
        }
        if pid <= 1 {
            break;
        }
        if !p.in_jail(pid) && is_jail(&p.argv(pid)) {
            outer = Some(pid);
        }
    }
    (fg, vec![])
}

/// A command line as a shell reads it, as Python's shlex.join.
fn shell_join(cmd: &[String]) -> String {
    cmd.iter()
        .map(|a| {
            if a.is_empty() {
                "''".to_string()
            } else if a
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b))
            {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', "'\"'\"'"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// What to restore for one foot window, or None if it doesn't run an interactive shell.
fn terminal(p: &dyn Procs, window: &Value) -> Option<Map<String, Value>> {
    let pid = window["pid"].as_i64()? as i32;
    let shells: Vec<(i32, Vec<String>)> = p
        .children(pid)
        .into_iter()
        .map(|c| (c, p.argv(c)))
        .filter(|(_, a)| !a.is_empty() && SHELLS.contains(&name_of(&a[0]).trim_start_matches('-')))
        .collect();
    let (shell, shell_argv) = shells.first()?;
    if shell_argv.iter().any(|a| a == "-c") {
        return None;
    }
    let cwd = p.cwd(*shell)?;
    let (mut cmd, mut run): (Option<String>, bool) = (None, false);
    if let Some(fg) = p.foreground(*shell) {
        let (fg, mut c) = host_command(p, fg, *shell);
        // jail is a script: its process is "bash /usr/local/bin/jail ...".
        if is_jail(&c) {
            c.remove(0);
        }
        let jailed = c.first().is_some_and(|x| name_of(x) == "jail");
        if jailed {
            c.remove(0);
        }
        let name = c.first().map(|x| name_of(x)).unwrap_or_default();
        if name == "claude" || name == "vibe" {
            let where_ = p.cwd(fg).unwrap_or_else(|| cwd.clone());
            let title = window["title"].as_str().unwrap_or("");
            let sid = if name == "claude" {
                p.claude_session(
                    &where_,
                    title,
                    &if jailed {
                        jail_home().join(".claude/projects")
                    } else {
                        projects()
                    },
                )
            } else {
                p.vibe_session(
                    &where_,
                    title,
                    &if jailed {
                        jail_home().join(".vibe/logs/session/unified")
                    } else {
                        vibe_sessions()
                    },
                )
            };
            c = match sid {
                Some(s) => vec![name.clone(), "--resume".into(), s],
                None => vec![name.clone(), "--continue".into()],
            };
            run = true;
        } else if RERUN.contains(&name.as_str()) || (jailed && c.is_empty()) {
            run = true; // a jail's own shell comes back too
        }
        if jailed {
            c.insert(0, "jail".into());
        }
        cmd = (!c.is_empty()).then(|| shell_join(&c));
    }
    let layout = &window["layout"];
    let pos = layout["pos_in_scrolling_layout"].as_array();
    let (col, row) = pos.map_or((json!(999), json!(1)), |p| {
        (
            p.first().cloned().unwrap_or(json!(999)),
            p.get(1).cloned().unwrap_or(json!(1)),
        )
    });
    let width = layout["window_size"]
        .as_array()
        .and_then(|w| w.first().cloned())
        .unwrap_or(json!(0));
    let mut t = Map::new();
    t.insert("cwd".into(), json!(cwd));
    t.insert("cmd".into(), json!(cmd));
    t.insert("run".into(), json!(run));
    t.insert("col".into(), col);
    t.insert("row".into(), row);
    t.insert("width".into(), width);
    t.insert("focused".into(), window["is_focused"].clone());
    Some(t)
}

fn niri(what: &str) -> Result<Value, String> {
    let mut child = Command::new("niri")
        .args(["msg", "--json", what])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(s)) if s.success() => break,
            Ok(Some(_)) => return Err("niri msg failed".into()),
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                return Err("niri msg timed out".into());
            }
        }
    }
    let mut out = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take().expect("piped"), &mut out)
        .map_err(|e| e.to_string())?;
    if out.trim().is_empty() {
        Ok(Value::Null)
    } else {
        serde_json::from_str(&out).map_err(|e| e.to_string())
    }
}

fn action(args: &[&str]) -> Result<(), String> {
    let ok = Command::new("niri")
        .args(["msg", "action"])
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| e.to_string())?;
    if ok.success() {
        Ok(())
    } else {
        Err(format!("niri msg action {} failed", args.join(" ")))
    }
}

fn snapshot() -> Result<Vec<Value>, String> {
    let idx: HashMap<i64, Value> = niri("workspaces")?
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| Some((w["id"].as_i64()?, w["idx"].clone())))
        .collect();
    let mut out: Vec<Map<String, Value>> = vec![];
    for w in niri("windows")?.as_array().into_iter().flatten() {
        if w["app_id"].as_str() != Some("foot") {
            continue;
        }
        let Some(ws) = w["workspace_id"].as_i64().and_then(|i| idx.get(&i)) else {
            continue;
        };
        if let Some(mut t) = terminal(&Proc, w) {
            t.insert("workspace".into(), ws.clone());
            out.push(t);
        }
    }
    let key = |t: &Map<String, Value>| {
        (
            t["workspace"].as_i64().unwrap_or(0),
            t["col"].as_i64().unwrap_or(0),
            t["row"].as_i64().unwrap_or(0),
        )
    };
    out.sort_by_key(key);
    Ok(out.into_iter().map(Value::Object).collect())
}

/// Written whole, and synced to disk with its folder: a reset loses at most the last write.
fn write(state_: &Value) -> std::io::Result<()> {
    let path = state();
    let dir = path.parent().expect("a folder").to_path_buf();
    std::fs::create_dir_all(&dir)?;
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(
        serde_json::to_string_pretty(state_)
            .unwrap_or_default()
            .as_bytes(),
    )?;
    f.sync_all()?;
    std::fs::rename(&tmp, &path)?;
    std::fs::File::open(&dir)?.sync_all()
}

fn descends(p: &dyn Procs, mut pid: i32, ancestor: i32) -> bool {
    while pid > 1 {
        if pid == ancestor {
            return true;
        }
        pid = p.parent(pid);
    }
    false
}

/// The window of the foot started as pid or below it (systemd-run may run it as a child).
fn wait_for_window(pid: i32) -> Option<i64> {
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        for w in niri("windows").ok()?.as_array().into_iter().flatten() {
            if let Some(wp) = w["pid"].as_i64()
                && descends(&Proc, wp as i32, pid)
            {
                return w["id"].as_i64();
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

fn restore(terminals: &[Value], why: &str) {
    let mut focus = None;
    for (n, t) in terminals.iter().enumerate() {
        let ws = t["workspace"].to_string();
        if n == 0 || t["workspace"] != terminals[n - 1]["workspace"] {
            let _ = action(&["focus-workspace", &ws]);
        }
        let cwd = t["cwd"]
            .as_str()
            .filter(|c| Path::new(c).is_dir())
            .map_or_else(|| home().display().to_string(), String::from);
        // As Mod+T opens foot: in its own scope.
        let mut cmd = Command::new("systemd-run");
        cmd.args(["--user", "--scope", "--slice=app.slice", "--collect", "--quiet"])
            .arg(format!(
                "--unit=app-foot-restore-{}-{n}.scope",
                std::process::id()
            ))
            .args(["--", "foot", &format!("--working-directory={cwd}")])
            .env_remove("DECK_RESTORE_CMD")
            .env_remove("DECK_RESTORE_RUN")
            .env("DECK_RESTORE_WHY", why)
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        if let Some(c) = t["cmd"].as_str() {
            cmd.env("DECK_RESTORE_CMD", c);
            if t["run"].as_bool().unwrap_or(false) {
                cmd.env("DECK_RESTORE_RUN", "1");
            }
        }
        let Ok(child) = cmd.spawn() else { continue };
        let Some(wid) = wait_for_window(child.id() as i32) else {
            continue;
        };
        let wid = wid.to_string();
        let _ = action(&["focus-window", "--id", &wid]);
        let row = t["row"].as_i64().unwrap_or(1);
        if row > 1 && n > 0 && terminals[n - 1]["workspace"] == t["workspace"] {
            let _ = action(&["consume-or-expel-window-left"]);
        } else if t["width"].as_i64().is_some_and(|w| w != 0) {
            let _ = action(&["set-column-width", &t["width"].to_string()]);
        }
        if t["focused"].as_bool().unwrap_or(false) {
            focus = Some(wid);
        }
    }
    if let Some(f) = focus {
        let _ = action(&["focus-window", "--id", &f]);
    }
}

fn battery_flat() -> bool {
    std::fs::read_dir("/sys/class/power_supply")
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let status = std::fs::read_to_string(e.path().join("status")).map(|s| s.trim().to_string());
            let capacity = std::fs::read_to_string(e.path().join("capacity"))
                .ok()
                .and_then(|c| c.trim().parse::<i64>().ok());
            name.starts_with("BAT")
                && matches!((status, capacity), (Ok(s), Some(c)) if s == "Discharging" && c <= LOW_BATTERY)
        })
}

fn notify(body: &str) {
    let _ = Command::new("notify-send")
        .args(["--app-name=deck-terminals", "Terminals restored", body])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn stamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

static STOPPING: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_: i32) {
    STOPPING.store(true, Ordering::SeqCst);
}

fn watch() -> i32 {
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGTERM, on_stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_stop as *const () as libc::sighandler_t);
    }
    for _ in 0..60 {
        // niri may still be starting
        if niri("windows").is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let _ = std::fs::remove_file(relogin()); // one left by a --relogin whose quit didn't happen
    let previous: Value = std::fs::read_to_string(state())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(json!({"clean": true, "terminals": []}));
    let terminals = previous["terminals"].as_array().cloned().unwrap_or_default();
    if !previous["clean"].as_bool().unwrap_or(false) && !terminals.is_empty() {
        let foot_open = niri("windows").ok().is_some_and(|w| {
            w.as_array()
                .into_iter()
                .flatten()
                .any(|w| w["app_id"].as_str() == Some("foot"))
        });
        if !foot_open {
            let why = previous["why"]
                .as_str()
                .filter(|w| !w.is_empty())
                .unwrap_or("a crash")
                .to_string();
            restore(&terminals, &why);
            let n = terminals.len();
            notify(&format!(
                "{n} terminal{} reopened after {why}, as they were at {}.",
                if n != 1 { "s" } else { "" },
                previous["saved"].as_str().unwrap_or("?")
            ));
        }
    }
    let mut last: Option<Vec<Value>> = None;
    while !STOPPING.load(Ordering::SeqCst) {
        if let Ok(terminals) = snapshot()
            && last.as_ref() != Some(&terminals)
        {
            let _ = write(&json!({"clean": false, "saved": stamp(), "terminals": terminals}));
            last = Some(terminals);
        }
        for _ in 0..INTERVAL * 10 {
            if STOPPING.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    if let Some(mut s) = std::fs::read_to_string(state())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    {
        if relogin().exists() {
            let why = std::fs::read_to_string(relogin())
                .map(|w| w.trim().to_string())
                .unwrap_or_default();
            s["why"] = json!(if why.is_empty() {
                "logging in again".to_string()
            } else {
                why
            });
            let _ = std::fs::remove_file(relogin());
        } else if battery_flat() {
            s["why"] = json!("the battery ran out");
        } else {
            s["clean"] = json!(true);
        }
        let _ = write(&s);
    }
    0
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["--show"] => match snapshot() {
            Ok(t) => {
                println!("{}", serde_json::to_string_pretty(&t).unwrap_or_default());
                0
            }
            Err(e) => {
                eprintln!("deck-terminals: {e}");
                1
            }
        },
        [flag @ ("--relogin" | "--reboot")] => {
            let why = if flag == "--relogin" {
                "logging in again"
            } else {
                "a reboot"
            };
            let terminals = snapshot().unwrap_or_default();
            let saved = write(&json!({"clean": false, "why": why, "saved": stamp(), "terminals": terminals}))
                .and_then(|()| std::fs::write(relogin(), why));
            let done = saved.map_err(|e| e.to_string()).and_then(|()| {
                if flag == "--relogin" {
                    action(&["quit", "--skip-confirmation"])
                } else {
                    let ok = Command::new("systemctl")
                        .arg("reboot")
                        .status()
                        .map_err(|e| e.to_string())?;
                    if ok.success() {
                        Ok(())
                    } else {
                        Err("systemctl reboot failed".into())
                    }
                }
            });
            match done {
                Ok(()) => 0,
                Err(e) => {
                    let _ = std::fs::remove_file(relogin());
                    eprintln!("deck-terminals: {e}");
                    1
                }
            }
        }
        ["--watch"] => watch(),
        _ => {
            eprintln!("deck terminals --reboot | --relogin | --show  (--watch: what the service runs)");
            2
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHELL: i32 = 100;

    /// A made-up process table: pid → (parent, argv, jailed); claude and vibe find these sessions.
    #[derive(Default)]
    struct Table {
        procs: HashMap<i32, (i32, Vec<String>, bool)>,
        fg: Option<i32>,
        vibe: Option<String>,
    }

    impl Procs for Table {
        fn parent(&self, pid: i32) -> i32 {
            self.procs.get(&pid).map_or(0, |p| p.0)
        }
        fn argv(&self, pid: i32) -> Vec<String> {
            self.procs.get(&pid).map_or(vec![], |p| p.1.clone())
        }
        fn in_jail(&self, pid: i32) -> bool {
            self.procs.get(&pid).is_none_or(|p| p.2)
        }
        fn children(&self, pid: i32) -> Vec<i32> {
            if pid == 1 { vec![SHELL] } else { vec![] }
        }
        fn cwd(&self, _: i32) -> Option<String> {
            Some("/home/user/src/project".into())
        }
        fn foreground(&self, _: i32) -> Option<i32> {
            self.fg
        }
        fn claude_session(&self, _: &str, _: &str, _: &Path) -> Option<String> {
            None
        }
        fn vibe_session(&self, _: &str, _: &str, _: &Path) -> Option<String> {
            self.vibe.clone()
        }
    }

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    impl Table {
        fn new() -> Table {
            let mut t = Table::default();
            t.procs.insert(SHELL, (10, v(&["bash"]), false));
            t
        }
        fn add(&mut self, pid: i32, parent: i32, argv: &[&str], jailed: bool) {
            self.procs.insert(pid, (parent, v(argv), jailed));
        }
        /// A jail started from the shell: the script outside, pasta and bwrap inside; returns the
        /// pid jailed programs hang under.
        fn jail(&mut self, args: &[&str]) -> i32 {
            let mut argv = vec!["/bin/bash", "/usr/local/bin/jail"];
            argv.extend(args);
            self.add(200, SHELL, &argv, false);
            self.add(201, 200, &["/usr/bin/pasta", "--quiet"], true);
            self.add(202, 201, &["bwrap", "--unshare-user"], true);
            self.add(203, 202, &["bwrap", "--unshare-user"], true);
            203
        }
        fn recorded(&mut self, fg: i32) -> (Option<String>, bool) {
            self.fg = Some(fg);
            let t = terminal(self, &json!({"pid": 1, "title": "", "is_focused": false})).unwrap();
            (t["cmd"].as_str().map(String::from), t["run"].as_bool().unwrap())
        }
    }

    fn r(cmd: Option<&str>, run: bool) -> (Option<String>, bool) {
        (cmd.map(String::from), run)
    }

    #[test]
    fn host_editor_runs_again() {
        let mut t = Table::new();
        t.add(300, SHELL, &["nvim", "notes.md"], false);
        assert_eq!(t.recorded(300), r(Some("nvim notes.md"), true));
    }

    #[test]
    fn the_mail_view_runs_again() {
        let mut t = Table::new();
        t.add(300, SHELL, &["deck-mail", "view"], false);
        assert_eq!(t.recorded(300), r(Some("deck-mail view"), true));
    }

    #[test]
    fn jail_in_the_foreground_comes_back_as_the_jail() {
        let mut t = Table::new();
        t.jail(&["nvim", "notes.md"]);
        assert_eq!(t.recorded(200), r(Some("jail nvim notes.md"), true));
    }

    #[test]
    fn editor_from_a_jail_shell_comes_back_as_the_jail_shell() {
        let mut t = Table::new();
        let top = t.jail(&[]);
        t.add(300, top, &["/bin/bash", "-i"], true);
        t.add(301, 300, &["nvim", "notes.md"], true);
        assert_eq!(t.recorded(301), r(Some("jail"), true));
        assert_eq!(t.recorded(300), r(Some("jail"), true));
    }

    #[test]
    fn jailed_foreground_program_is_recorded_as_the_jail_command() {
        let mut t = Table::new();
        let top = t.jail(&["claude"]);
        t.add(300, top, &["claude"], true);
        t.add(301, 300, &["ssh", "host.example"], true);
        assert_eq!(t.recorded(301), r(Some("jail claude --continue"), true));
    }

    #[test]
    fn jailed_program_calling_itself_jail_is_not_taken_for_one() {
        let mut t = Table::new();
        let top = t.jail(&["make"]);
        t.add(300, top, &["/bin/bash", "/tmp/jail", "ssh", "host.example"], true);
        t.add(301, 300, &["ssh", "host.example"], true);
        assert_eq!(t.recorded(301), r(Some("jail make"), false));
        assert_eq!(t.recorded(300), r(Some("jail make"), false));
    }

    #[test]
    fn jailed_program_with_no_jail_above_it_is_not_recorded() {
        let mut t = Table::new();
        t.add(300, 1, &["nvim", "notes.md"], true); // its jail is gone
        assert_eq!(t.recorded(300), r(None, false));
        t.add(301, SHELL, &["nvim", "notes.md"], true); // no jail script between
        assert_eq!(t.recorded(301), r(None, false));
    }

    #[test]
    fn process_that_cannot_be_looked_at_is_not_recorded() {
        assert_eq!(Table::new().recorded(999), r(None, false));
    }

    #[test]
    fn jail_options_are_kept() {
        let mut t = Table::new();
        t.add(
            150,
            SHELL,
            &["/bin/bash", "/usr/local/bin/jail", "--rw", "/data", "nvim"],
            false,
        );
        t.add(151, 150, &["/usr/bin/pasta"], true);
        t.add(152, 151, &["nvim"], true);
        assert_eq!(t.recorded(152), r(Some("jail --rw /data nvim"), false));
    }

    #[test]
    fn vibe_is_resumed_or_continued() {
        let mut t = Table::new();
        t.add(300, SHELL, &["vibe"], false);
        assert_eq!(t.recorded(300), r(Some("vibe --continue"), true));
        t.vibe = Some("4e9cc417-3b88".into());
        assert_eq!(t.recorded(300), r(Some("vibe --resume 4e9cc417-3b88"), true));
        let mut t = Table::new();
        let top = t.jail(&["vibe"]);
        t.vibe = Some("4e9cc417-3b88".into());
        t.add(300, top, &["vibe"], true);
        assert_eq!(t.recorded(300), r(Some("jail vibe --resume 4e9cc417-3b88"), true));
    }

    #[test]
    fn quoting_as_a_shell_reads_it() {
        assert_eq!(
            shell_join(&v(&["ssh", "host", "it's", "", "a b"])),
            "ssh host 'it'\"'\"'s' '' 'a b'"
        );
        assert_eq!(bare_title("⠂ Fix the build"), "Fix the build");
        assert_eq!(bare_title("✳ (draft) x"), "(draft) x");
    }

    /// Vibe's sessions, one folder each with a meta.json, as under ~/.vibe/logs/session/unified/.
    struct Vibe(PathBuf);

    impl Vibe {
        const CWD: &str = "/home/user/src/project";
        fn new(name: &str) -> Vibe {
            let d = std::env::temp_dir().join(format!("deck-terminals-vibe-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Vibe(d)
        }
        fn session(&self, sid: &str, title: &str, cwd: &str, parent: Value, archived: Value, ago: u64) {
            let d = self.0.join(sid);
            std::fs::create_dir_all(&d).unwrap();
            let meta = d.join("meta.json");
            std::fs::write(&meta, json!({"session_id": sid, "title": title, "parent_session_id": parent, "archived_at": archived,
                                         "environment": {"working_directory": cwd}}).to_string()).unwrap();
            let when = std::time::SystemTime::now() - Duration::from_secs(ago);
            std::fs::File::options()
                .write(true)
                .open(&meta)
                .unwrap()
                .set_modified(when)
                .unwrap();
        }
        fn found(&self, title: &str) -> Option<String> {
            vibe_session(Self::CWD, title, &self.0)
        }
    }

    impl Drop for Vibe {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn vibe_sessions_by_title_and_cwd() {
        let s = Vibe::new("match");
        s.session("1", "Vibe session", Vibe::CWD, Value::Null, Value::Null, 0);
        assert_eq!(s.found("Vibe session").as_deref(), Some("1"));
        assert_eq!(s.found(""), None);
        let s = Vibe::new("newest");
        s.session("older", "Vibe session", Vibe::CWD, Value::Null, Value::Null, 600);
        s.session("new", "Vibe session", Vibe::CWD, Value::Null, Value::Null, 60);
        assert_eq!(s.found("Vibe session").as_deref(), Some("new"));
        let s = Vibe::new("others");
        s.session("1", "Vibe session", "/elsewhere", Value::Null, Value::Null, 0);
        s.session(
            "2",
            "Vibe session",
            "/home/user/src/project2",
            Value::Null,
            Value::Null,
            0,
        );
        s.session(
            "3",
            "Vibe session",
            Vibe::CWD,
            json!("3b3b0090-4618"),
            Value::Null,
            0,
        );
        s.session(
            "4",
            "Vibe session",
            Vibe::CWD,
            Value::Null,
            json!("2026-11-24T10:00:00+00:00"),
            0,
        );
        std::fs::create_dir_all(s.0.join("5")).unwrap();
        std::fs::write(s.0.join("5/meta.json"), "{ not json").unwrap();
        assert_eq!(s.found("Vibe session"), None);
        s.session("6", "Vibe session", Vibe::CWD, Value::Null, Value::Null, 0);
        assert_eq!(
            s.found("Vibe session").as_deref(),
            Some("6"),
            "a broken meta.json doesn't stop the next one"
        );
    }
}
