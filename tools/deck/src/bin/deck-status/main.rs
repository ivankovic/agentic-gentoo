//! deck-status: what the status bar shows (home/.config/quickshell/Bar.qml), gathered in the
//! background into one file, so the bar and its popups never wait.
//!
//!   deck-status          gather once and print it
//!   deck-status --daemon the user service (deck-status.service): gathers into
//!                        ~/.local/state/deck/status.json, and again when the network changes
//!                        (ip monitor) or on SIGUSR1 (the bar sends it when a popup opens, to the
//!                        main process only: systemctl kill --kill-whom=main)
//!
//! Network:  offline (no default route), no-internet or portal (NetworkManager's connectivity
//!           check), home (the home probe answers), away. Every minute and on each change.
//! Hosts:    each server in ~/.config/deck/hosts.toml, every 5 minutes while online: its
//!           hoststatus over ssh with a key that can only run that, and its sites over HTTPS. A
//!           Gentoo host also reports its last world update and open advisories: over 14 days, or
//!           any, counts as a problem; so do its deck-health problems (or a report over 2 days
//!           old, or none) and a recovery last updated over 6 weeks ago (or never). A host marked home_only is checked only at home; away,
//!           `via` tells from another host's listening ports whether its tunnel is up; `unlock`
//!           tells a host that booted and waits for its disk's passphrase (its initramfs answers
//!           on that port) from one that is down. Offline, nothing is checked: hosts show as
//!           unchecked, not down.
//! Local:    failed units, security advisories (the daily sync's list), firmware (hourly), the
//!           recovery's age, and deck-attention --json; every 5 minutes.
//!
//! Each item has a level: now (named in the bar, red), soon (counted, amber) or backlog (the popup
//! only). The host list stays out of the repository, which is public (~/.config/deck/hosts.toml:
//! [home] probe; [[host]] name, ssh, key, sites, cert, home_only, via, unlock).

use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const RECOVERY_DAYS: i64 = 42;
const WORLD_DAYS: i64 = 14;
const HEALTH_DAYS: i64 = 2;
const FULL: i64 = 85;
const NET_EVERY: u64 = 60;
const SLOW_EVERY: u64 = 300;
const FIRMWARE_EVERY: u64 = 3600;

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

fn xdg(var: &str, default: &str) -> PathBuf {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map_or_else(|| home().join(default), PathBuf::from)
}

fn out_path() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state").join("deck/status.json")
}

fn config_path() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("deck/hosts.toml")
}

fn expand(p: &str) -> String {
    match p.strip_prefix("~/") {
        Some(rest) => home().join(rest).display().to_string(),
        None => p.to_string(),
    }
}

/// A command's exit code and output: (None, "") when it couldn't run or took longer than `timeout`.
fn run(cmd: &[&str], timeout: u64) -> (Option<i32>, String) {
    let Ok(mut child) = Command::new(cmd[0])
        .args(&cmd[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return (None, String::new());
    };
    let mut out = child.stdout.take().expect("piped");
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut out, &mut s);
        s
    });
    let end = Instant::now() + Duration::from_secs(timeout);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return (status.code(), reader.join().unwrap_or_default()),
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return (None, String::new());
            }
        }
    }
}

fn item(level: &str, line: &str, detail: &str) -> Value {
    json!({"level": level, "line": line, "detail": detail})
}

fn reachable(addr: &str, timeout: f64) -> bool {
    let Some((host, port)) = addr.rsplit_once(':') else {
        return false;
    };
    let Ok(port) = port.parse::<u16>() else {
        return false;
    };
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    addrs
        .into_iter()
        .any(|a| TcpStream::connect_timeout(&a, Duration::from_secs_f64(timeout)).is_ok())
}

// Network

fn network(config: &Value) -> Value {
    let (rc, out) = run(&["ip", "-j", "route", "show", "default"], 15);
    let routes: Vec<Value> = if rc == Some(0) {
        serde_json::from_str(out.trim()).unwrap_or_default()
    } else {
        vec![]
    };
    let (_, out) = run(
        &["nmcli", "-t", "-f", "NAME,TYPE", "connection", "show", "--active"],
        15,
    );
    let name = out
        .lines()
        .find(|l| !l.is_empty() && !l.ends_with(":loopback"))
        .map(|l| l.rsplit_once(':').map_or(l, |(n, _)| n).replace("\\:", ":"))
        .unwrap_or_default();
    if routes.is_empty() {
        let line = if name.is_empty() {
            "Offline".to_string()
        } else {
            format!("Offline ({name}: no route)")
        };
        return json!({"state": "offline", "name": name, "line": line});
    }
    let (_, conn) = run(&["nmcli", "networking", "connectivity", "check"], 20);
    match conn.trim() {
        "portal" => return json!({"state": "portal", "name": name, "line": format!("Sign-in page · {name}")}),
        "none" | "limited" => {
            return json!({"state": "no-internet", "name": name, "line": format!("No internet · {name}")});
        }
        _ => {}
    }
    let probe = config["home"]["probe"].as_str().unwrap_or("");
    if !probe.is_empty() && reachable(probe, 1.5) {
        return json!({"state": "home", "name": name, "line": format!("Home · {name}")});
    }
    let line = if name.is_empty() {
        "Away".to_string()
    } else {
        format!("Away · {name}")
    };
    json!({"state": "away", "name": name, "line": line})
}

// Hosts

/// The hoststatus JSON, or why there is none.
fn host_report(h: &Value) -> Result<Value, String> {
    let key = expand(h["key"].as_str().unwrap_or(""));
    let mut args: Vec<String> = [
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=6",
        "-o",
        "ServerAliveInterval=5",
        "-o",
        "ServerAliveCountMax=2",
    ]
    .map(String::from)
    .to_vec();
    if !key.is_empty() {
        args.extend([
            "-i".into(),
            key,
            "-o".into(),
            "IdentitiesOnly=yes".into(),
            "-o".into(),
            "IdentityAgent=none".into(),
        ]);
    }
    args.extend(
        h["ssh"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(String::from),
    );
    let mut cmd = vec!["ssh"];
    cmd.extend(args.iter().map(String::as_str));
    match run(&cmd, 25) {
        (Some(0), out) => serde_json::from_str(&out).map_err(|_| "no status from it".to_string()),
        (Some(_), _) => Err("ssh failed".into()),
        (None, _) => Err("ssh timed out".into()),
    }
}

/// A site's HTTP status, and whether it counts as up (anything below 500 answered).
fn site(url: &str, cert: Option<&str>) -> (u16, bool) {
    let cert = cert.map(expand);
    let mut cmd = vec![
        "curl",
        "-sS",
        "-o",
        "/dev/null",
        "-w",
        "%{http_code}",
        "--max-time",
        "8",
    ];
    // stop-bots turns away requests without the Accept-Language a browser sends.
    cmd.extend(["-A", "deck-status", "-H", "Accept-Language: en"]);
    if let Some(c) = &cert {
        cmd.extend(["--cert", c]);
    }
    cmd.push(url);
    let code: u16 = run(&cmd, 12).1.trim().parse().unwrap_or(0);
    (code, code > 0 && code < 500)
}

/// (problems, detail lines) from a Gentoo host's "gentoo" part of its report.
fn gentoo(g: &Value) -> (Vec<String>, Vec<String>) {
    let (mut problems, mut detail) = (vec![], vec![]);
    let Some(g) = g.as_object() else {
        return (problems, detail);
    };
    if let Some(age) = g.get("world_age_days") {
        match age.as_i64() {
            None => problems.push("no world update on record".into()),
            Some(a) => {
                if a > WORLD_DAYS {
                    problems.push(format!("world update {a} days old"));
                }
                detail.push(format!("world updated {a} days ago"));
            }
        }
    }
    if let Some(n) = g.get("advisories").and_then(Value::as_i64) {
        if n > 0 {
            problems.push(format!("{n} advisor{}", if n == 1 { "y" } else { "ies" }));
        }
        detail.push(format!("advisories: {n}"));
    }
    match g.get("health") {
        None => {}
        Some(Value::Null) => problems.push("health check never ran".into()),
        Some(h) => {
            let age = h["age_days"].as_i64().unwrap_or(0);
            if age > HEALTH_DAYS {
                problems.push(format!("health check {age} days old"));
            }
            let found: Vec<&str> = h["problems"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            problems.extend(found.iter().map(|p| format!("health: {p}")));
            detail.push(format!(
                "health: {} problem(s), checked {age} days ago",
                found.len()
            ));
        }
    }
    match g.get("recovery_age_days") {
        None => {}
        Some(Value::Null) => problems.push("recovery updates not set up".into()),
        Some(a) => {
            let a = a.as_i64().unwrap_or(0);
            if a > RECOVERY_DAYS {
                problems.push(format!("recovery {a} days old"));
            }
            detail.push(format!("recovery updated {a} days ago"));
        }
    }
    for s in g.get("scrubs").and_then(Value::as_array).into_iter().flatten() {
        let ago = s["age_days"]
            .as_i64()
            .map_or(String::new(), |d| format!(", {d} days ago"));
        detail.push(format!(
            "scrub {}: {}{ago}",
            s["mount"].as_str().unwrap_or("?"),
            s["result"].as_str().unwrap_or("?")
        ));
    }
    detail.extend(
        g.get("hints")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|h| format!("hint: {h}")),
    );
    (problems, detail)
}

fn num(v: &Value) -> String {
    match v {
        Value::Number(n) => n.to_string(),
        Value::Null => "?".into(),
        other => other.to_string(),
    }
}

/// (state, line, items, detail lines) for one host.
fn judge(
    h: &Value,
    report: &Result<Value, String>,
    sites: &[(String, (u16, bool))],
) -> (String, String, Vec<Value>, Vec<String>) {
    let name = h["name"].as_str().unwrap_or("").to_string();
    let (mut problems, mut detail): (Vec<String>, Vec<String>) = (vec![], vec![]);
    match report {
        Err(e) => problems.push(e.clone()),
        Ok(r) if r.as_object().is_some_and(|o| !o.is_empty()) => {
            let up = r["uptime"].as_f64().unwrap_or(0.0) as i64 / 86400;
            detail.push(format!(
                "up {up} days, load {} on {} CPUs",
                if r["load"].is_null() {
                    "0".into()
                } else {
                    num(&r["load"])
                },
                num(&r["cpus"])
            ));
            if r["reboot"].as_bool().unwrap_or(false) {
                problems.push("reboot pending".into());
                let pkgs: Vec<&str> = r["reboot_pkgs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                detail.push(format!(
                    "reboot pending for: {}",
                    if pkgs.is_empty() {
                        "updates".into()
                    } else {
                        pkgs.join(", ")
                    }
                ));
            }
            for u in r["failed"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                problems.push(format!("failed {u}"));
            }
            let disks: Vec<(String, i64)> = r["disks"]
                .as_object()
                .map(|d| {
                    d.iter()
                        .map(|(m, u)| (m.clone(), u.as_i64().unwrap_or(0)))
                        .collect()
                })
                .unwrap_or_default();
            for (mount, used) in &disks {
                if *used > FULL {
                    problems.push(format!("{mount} {used}% full"));
                }
            }
            match r["containers"].as_array() {
                None => detail.push("containers: not visible to its status key".into()),
                Some(cs) => {
                    let down: Vec<&str> = cs
                        .iter()
                        .filter(|c| c["state"].as_str() != Some("running"))
                        .filter_map(|c| c["name"].as_str())
                        .collect();
                    let unhealthy: Vec<&str> = cs
                        .iter()
                        .filter(|c| c["status"].as_str().unwrap_or("").contains("unhealthy"))
                        .filter_map(|c| c["name"].as_str())
                        .collect();
                    detail.push(format!(
                        "containers: {} of {} running",
                        cs.len() - down.len(),
                        cs.len()
                    ));
                    problems.extend(down.iter().map(|c| format!("{c} stopped")));
                    problems.extend(unhealthy.iter().map(|c| format!("{c} unhealthy")));
                }
            }
            detail.push(format!(
                "disks: {}",
                disks
                    .iter()
                    .map(|(m, u)| format!("{m} {u}%"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            let (more, lines) = gentoo(&r["gentoo"]);
            problems.extend(more);
            detail.extend(lines);
        }
        Ok(_) => {}
    }
    for (url, (code, ok)) in sites {
        detail.push(format!(
            "{} {} {url}",
            if *ok { "ok  " } else { "DOWN" },
            if *code > 0 { code.to_string() } else { "---".into() }
        ));
        if !ok {
            let host = url
                .rsplit("//")
                .next()
                .unwrap_or(url)
                .split('/')
                .next()
                .unwrap_or("");
            problems.push(format!("{host} down"));
        }
    }
    let failed = report.is_err();
    let unlock = &h["unlock"];
    if let Some(probe) = unlock["probe"].as_str().filter(|p| failed && !p.is_empty())
        && reachable(probe, 1.5)
    {
        let hint = unlock["hint"]
            .as_str()
            .map_or(String::new(), |h| format!(" ({h})"));
        let line = format!("{name}: waiting for unlock{hint}");
        detail.insert(
            0,
            format!("its initramfs answers on {probe}: booted, the disk still locked"),
        );
        return (
            "down".into(),
            line.clone(),
            vec![item("now", &line, &detail.join("\n"))],
            detail,
        );
    }
    let state = if failed && !sites.is_empty() && sites.iter().all(|(_, (_, ok))| *ok) {
        "partial"
    } else if failed && !sites.iter().any(|(_, (_, ok))| *ok) {
        "down"
    } else if problems.is_empty() {
        "ok"
    } else {
        "partial"
    };
    let line = if problems.is_empty() {
        name.clone()
    } else {
        let more = if problems.len() > 3 {
            format!(" +{}", problems.len() - 3)
        } else {
            String::new()
        };
        format!("{name}: {}{more}", problems[..problems.len().min(3)].join(", "))
    };
    let level = if state == "down" {
        Some("now")
    } else if !problems.is_empty() {
        Some("soon")
    } else {
        None
    };
    let items = level
        .map(|l| vec![item(l, &line, &detail.join("\n"))])
        .unwrap_or_default();
    (state.into(), line, items, detail)
}

/// Each host's report, by name; each site's answer, by (host, URL).
type Reports = HashMap<String, Result<Value, String>>;
type Sites = HashMap<(String, String), (u16, bool)>;

fn hosts(config: &Value, net: &Value) -> Vec<Value> {
    let hs: Vec<Value> = config["host"].as_array().cloned().unwrap_or_default();
    let state = net["state"].as_str().unwrap_or("");
    if matches!(state, "offline" | "no-internet" | "portal") {
        return hs
            .iter()
            .map(|h| json!({"name": h["name"], "state": "unchecked", "line": h["name"], "detail": [format!("not checked: {state}")], "items": []}))
            .collect();
    }
    let at_home = state == "home";
    let checked = |h: &Value| at_home || !h["home_only"].as_bool().unwrap_or(false);
    let (reports, site_results): (Reports, Sites) = std::thread::scope(|s| {
        let reports: Vec<_> = hs
            .iter()
            .filter(|h| checked(h))
            .map(|h| {
                let name = h["name"].as_str().unwrap_or("").to_string();
                (name, s.spawn(move || host_report(h)))
            })
            .collect();
        let sites: Vec<_> = hs
            .iter()
            .filter(|h| checked(h))
            .flat_map(|h| {
                let name = h["name"].as_str().unwrap_or("").to_string();
                let cert = h["cert"].as_str();
                h["sites"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(move |u| {
                        let (name, u) = (name.clone(), u.to_string());
                        let url = u.clone();
                        ((name, u), s.spawn(move || site(&url, cert)))
                    })
            })
            .collect();
        (
            reports
                .into_iter()
                .map(|(n, t)| (n, t.join().unwrap_or_else(|_| Err("check failed".into()))))
                .collect(),
            sites
                .into_iter()
                .map(|(k, t)| (k, t.join().unwrap_or((0, false))))
                .collect(),
        )
    });
    let mut found = vec![];
    for h in &hs {
        let name = h["name"].as_str().unwrap_or("").to_string();
        let (state, line, items, detail) = if let Some(report) = reports.get(&name) {
            let sites: Vec<(String, (u16, bool))> = h["sites"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|u| {
                    (
                        u.to_string(),
                        site_results
                            .get(&(name.clone(), u.to_string()))
                            .copied()
                            .unwrap_or((0, false)),
                    )
                })
                .collect();
            judge(h, report, &sites)
        } else {
            let via = &h["via"];
            let other = via["host"].as_str().and_then(|v| reports.get(v));
            let ports: Vec<String> = via["ports"].as_array().into_iter().flatten().map(num).collect();
            match other {
                Some(Ok(o)) if o.is_object() && !ports.is_empty() => {
                    let listening: std::collections::HashSet<String> = o["listening"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(|a| a.rsplit(':').next().unwrap_or(a).to_string())
                        .collect();
                    let up = ports.iter().all(|p| listening.contains(p));
                    let line = format!("{name}: tunnel {}", if up { "only" } else { "down" });
                    let detail = vec![
                        format!(
                            "away: checked through {}, which {} on {} for it",
                            via["host"].as_str().unwrap_or(""),
                            if up { "listens" } else { "doesn't listen" },
                            ports.join(", ")
                        ),
                        "at home it's checked directly".to_string(),
                    ];
                    let items = if up {
                        vec![]
                    } else {
                        vec![item("soon", &line, &detail.join("\n"))]
                    };
                    (
                        (if up { "partial" } else { "down" }).to_string(),
                        line,
                        items,
                        detail,
                    )
                }
                _ => (
                    "unchecked".into(),
                    name.clone(),
                    vec![],
                    vec!["not checked: away from home".to_string()],
                ),
            }
        };
        found.push(json!({"name": name, "state": state, "line": line, "detail": detail, "items": items}));
    }
    found
}

// Local maintenance

fn local(firmware: &[String]) -> Vec<Value> {
    let mut items = vec![];
    let (_, sysf) = run(&["systemctl", "--failed", "--no-legend", "--plain"], 15);
    let (_, userf) = run(&["systemctl", "--user", "--failed", "--no-legend", "--plain"], 15);
    let failed: Vec<&str> = sysf
        .lines()
        .chain(userf.lines())
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    if !failed.is_empty() {
        items.push(item(
            "now",
            &format!("Failed: {}", failed.join(", ")),
            &format!(
                "systemctl status {}; journalctl -u <unit> -n 30",
                failed.join(" ")
            ),
        ));
    }
    let glsa: Vec<String> = std::fs::read_to_string("/var/lib/gentoo-security/affected")
        .unwrap_or_default()
        .lines()
        .filter(|l| l.len() >= 6 && l.as_bytes()[..6].iter().all(u8::is_ascii_digit))
        .map(String::from)
        .collect();
    if !glsa.is_empty() {
        items.push(item(
            "now",
            &format!(
                "{} security advisor{}",
                glsa.len(),
                if glsa.len() == 1 { "y" } else { "ies" }
            ),
            &glsa.join("\n"),
        ));
    }
    if !firmware.is_empty() {
        items.push(item(
            "soon",
            &format!("Firmware update: {}", firmware.join(", ")),
            "fwupdmgr update",
        ));
    }
    let recovery = std::fs::read_to_string("/var/lib/deck-recovery/updated")
        .ok()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(&t.trim().replace('Z', "+00:00")).ok());
    match recovery {
        Some(updated) => {
            let age = (chrono::Utc::now() - updated.with_timezone(&chrono::Utc)).num_days();
            if age > RECOVERY_DAYS {
                items.push(item(
                    "soon",
                    &format!("Recovery system {age} days old"),
                    "sudo systemctl start deck-recovery-update.service",
                ));
            }
        }
        None => items.push(item(
            "soon",
            "Recovery updates not set up",
            "sudo bash /etc/deck-recovery/refresh.sh --enroll",
        )),
    }
    let (_, out) = run(&["deck-attention", "--json"], 60);
    match serde_json::from_str::<Vec<Value>>(&out) {
        Ok(found) => items.extend(
            found
                .into_iter()
                .filter(|i| i["line"].as_str().is_some_and(|l| !l.is_empty())),
        ),
        Err(_) => items.push(item(
            "soon",
            "deck-attention failed",
            "run deck-attention --details",
        )),
    }
    items
}

fn firmware_updates() -> Vec<String> {
    let (_, out) = run(&["fwupdmgr", "get-updates", "--json"], 60);
    serde_json::from_str::<Value>(&out)
        .ok()
        .and_then(|v| {
            v["Devices"].as_array().map(|d| {
                d.iter()
                    .filter_map(|x| x["Name"].as_str().map(String::from))
                    .collect()
            })
        })
        .unwrap_or_default()
}

fn load_config() -> Value {
    match std::fs::read_to_string(config_path()) {
        Ok(text) => toml::from_str::<Value>(&text).unwrap_or_else(|e| {
            eprintln!("deck-status: {}: {e}", config_path().display());
            json!({})
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => {
            eprintln!("deck-status: {}: {e}", config_path().display());
            json!({})
        }
    }
}

fn write(status: &Map<String, Value>) {
    let out = out_path();
    if let Some(dir) = out.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = out.with_extension("tmp");
    if std::fs::write(&tmp, serde_json::to_string_pretty(status).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, &out);
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Updates `status` in place: `what` among "net", "hosts", "local".
fn gather(status: &mut Map<String, Value>, config: &Value, what: &[&str], firmware: &[String]) {
    let t = now();
    if what.contains(&"net") {
        let mut n = network(config);
        n["checked"] = json!(t);
        status.insert("network".into(), n);
    }
    if what.contains(&"hosts") {
        let net = status.get("network").cloned().unwrap_or(json!({}));
        status.insert("hosts".into(), Value::Array(hosts(config, &net)));
        status.insert("hosts_checked".into(), json!(t));
    }
    if what.contains(&"local") {
        status.insert("local".into(), Value::Array(local(firmware)));
        status.insert("local_checked".into(), json!(t));
    }
    let mut items: Vec<Value> = status
        .get("local")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for h in status
        .get("hosts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        items.extend(h["items"].as_array().cloned().unwrap_or_default());
    }
    let now_lines: Vec<Value> = items
        .iter()
        .filter(|i| i["level"] == "now")
        .map(|i| i["line"].clone())
        .collect();
    let soon = items.iter().filter(|i| i["level"] == "soon").count();
    status.insert("now".into(), Value::Array(now_lines));
    status.insert("soon".into(), json!(soon));
    status.insert("items".into(), Value::Array(items));
    status.insert("updated".into(), json!(t));
}

static WAKE: AtomicBool = AtomicBool::new(true);
static mut PIPE: i32 = -1;

extern "C" fn on_usr1(_: i32) {
    WAKE.store(true, Ordering::SeqCst);
    // SAFETY: write(2) is async-signal-safe; PIPE is set before the handler is installed.
    unsafe {
        let _ = libc::write(PIPE, b"x".as_ptr().cast(), 1);
    }
}

fn monitor() -> Option<std::process::Child> {
    Command::new("ip")
        .args(["monitor", "route", "address"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

fn daemon() {
    let (mut status, mut firmware, mut firmware_at) = (Map::new(), vec![], None::<Instant>);
    let mut last: HashMap<&str, Option<Instant>> = [("net", None), ("hosts", None), ("local", None)].into();
    // A signal wakes the poll below at once: it writes a byte to this pipe.
    let mut fds = [0i32; 2];
    // SAFETY: plain libc calls on fds this process owns.
    unsafe {
        libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC);
        PIPE = fds[1];
        libc::signal(libc::SIGUSR1, on_usr1 as *const () as libc::sighandler_t);
    }
    // Network changes: ip monitor prints a line for each route or address change.
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let watch = move |tx: std::sync::mpsc::Sender<()>| {
        std::thread::spawn(move || {
            loop {
                if let Some(mut child) = monitor() {
                    let out = child.stdout.take().expect("piped");
                    for _ in BufReader::new(out).lines() {
                        if tx.send(()).is_err() {
                            return;
                        }
                    }
                    let _ = child.wait();
                }
                // It ended: start another, and look now.
                if tx.send(()).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
    };
    watch(tx);
    let mut net_changed: Option<Instant> = None;
    let due = |last: &HashMap<&str, Option<Instant>>, k: &str, every: u64| {
        last[k].is_none_or(|t| t.elapsed().as_secs() >= every)
    };
    loop {
        let woken = WAKE.swap(false, Ordering::SeqCst);
        let what: Vec<&str> = if woken || net_changed.is_some_and(|t| t.elapsed().as_secs() > 3) {
            net_changed = None;
            if woken {
                vec!["net", "hosts", "local"]
            } else {
                vec!["net", "hosts"]
            }
        } else {
            [("net", NET_EVERY), ("hosts", SLOW_EVERY), ("local", SLOW_EVERY)]
                .into_iter()
                .filter(|(k, e)| due(&last, k, *e))
                .map(|(k, _)| k)
                .collect()
        };
        if !what.is_empty() {
            let config = load_config();
            if what.contains(&"local") && firmware_at.is_none_or(|t| t.elapsed().as_secs() >= FIRMWARE_EVERY)
            {
                firmware = firmware_updates();
                firmware_at = Some(Instant::now());
            }
            let before = status.get("network").map(|n| n["state"].clone());
            gather(&mut status, &config, &what, &firmware);
            if what.contains(&"net")
                && !what.contains(&"hosts")
                && status.get("network").map(|n| n["state"].clone()) != before
            {
                gather(&mut status, &config, &["hosts"], &firmware); // moved: hosts mean something else now
                last.insert("hosts", Some(Instant::now()));
            }
            for k in &what {
                last.insert(k, Some(Instant::now()));
            }
            write(&status);
        }
        let mut pfd = [libc::pollfd {
            fd: fds[0],
            events: libc::POLLIN,
            revents: 0,
        }];
        // SAFETY: one pollfd, owned here.
        unsafe { libc::poll(pfd.as_mut_ptr(), 1, 5000) };
        let mut buf = [0u8; 512];
        // SAFETY: a non-blocking read of our own pipe.
        while unsafe { libc::read(fds[0], buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
        if rx.try_iter().count() > 0 && net_changed.is_none() {
            net_changed = Some(Instant::now());
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args == ["--daemon"] {
        // SIGTERM: the default, exit.
        daemon();
        return;
    }
    let mut status = Map::new();
    gather(
        &mut status,
        &load_config(),
        &["net", "hosts", "local"],
        &firmware_updates(),
    );
    println!("{}", serde_json::to_string_pretty(&status).unwrap_or_default());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_report_is_unchanged() {
        assert_eq!(gentoo(&Value::Null), (vec![], vec![]));
        let report = json!({"uptime": 86400, "load": 0.1, "cpus": 2, "failed": [], "disks": {"/": 10}, "containers": []});
        let (state, line, items, detail) = judge(&json!({"name": "server"}), &Ok(report), &[]);
        assert_eq!((state.as_str(), line.as_str(), items.len()), ("ok", "server", 0));
        assert_eq!(detail.len(), 3);
        assert_eq!(detail[0], "up 1 days, load 0.1 on 2 CPUs");
    }

    #[test]
    fn world_age_and_advisories_are_problems() {
        let g = json!({"world_age_days": 20, "advisories": 2, "scrubs": [{"mount": "/", "result": "ok", "age_days": 3}], "hints": ["no sync timer"]});
        let (problems, detail) = gentoo(&g);
        assert_eq!(problems, ["world update 20 days old", "2 advisories"]);
        assert!(detail.contains(&"scrub /: ok, 3 days ago".to_string()));
        assert!(detail.contains(&"hint: no sync timer".to_string()));
        let report = json!({"uptime": 0, "disks": {}, "containers": [], "gentoo": g});
        let (state, line, items, _) = judge(&json!({"name": "server"}), &Ok(report), &[]);
        assert_eq!(
            (state.as_str(), line.as_str(), items[0]["level"].as_str()),
            (
                "partial",
                "server: world update 20 days old, 2 advisories",
                Some("soon")
            )
        );
    }

    #[test]
    fn fresh_host_is_ok() {
        assert!(
            gentoo(&json!({"world_age_days": 14, "advisories": 0, "scrubs": [], "hints": []}))
                .0
                .is_empty()
        );
        assert_eq!(
            gentoo(&json!({"world_age_days": null})).0,
            ["no world update on record"]
        );
        assert_eq!(gentoo(&json!({"advisories": 1})).0, ["1 advisory"]);
    }

    #[test]
    fn health_and_recovery_are_problems() {
        let fresh = json!({"health": {"age_days": 0, "problems": []}, "recovery_age_days": 30});
        assert!(gentoo(&fresh).0.is_empty());
        let g =
            json!({"health": {"age_days": 5, "problems": ["boot: disk x missing"]}, "recovery_age_days": 50});
        assert_eq!(
            gentoo(&g).0,
            [
                "health check 5 days old",
                "health: boot: disk x missing",
                "recovery 50 days old"
            ]
        );
        assert_eq!(
            gentoo(&json!({"health": null, "recovery_age_days": null})).0,
            ["health check never ran", "recovery updates not set up"]
        );
    }

    #[test]
    fn down_and_partial() {
        let h = json!({"name": "server"});
        let (state, line, items, _) = judge(
            &h,
            &Err("ssh failed".into()),
            &[("https://a.example/x".into(), (0, false))],
        );
        assert_eq!(
            (state.as_str(), line.as_str(), items[0]["level"].as_str()),
            ("down", "server: ssh failed, a.example down", Some("now"))
        );
        let (state, ..) = judge(
            &h,
            &Err("ssh failed".into()),
            &[("https://a.example/x".into(), (200, true))],
        );
        assert_eq!(state, "partial");
        let r = json!({"uptime": 0, "disks": {"/": 90}, "containers": [{"name": "db", "state": "exited"}], "failed": ["a", "b"]});
        let (_, line, ..) = judge(&h, &Ok(r), &[]);
        assert_eq!(line, "server: failed a, failed b, / 90% full +1");
    }
}
