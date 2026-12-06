//! The family archive: mail's PDFs copied to a WebDAV folder, once each, where their category
//! and name say. Nothing goes unasked: a PDF waits (its mail tagged `pdf-waiting`) until it's
//! chosen, in deck mail view (`deck-mail file`) or review. A message done is tagged `archived`; a PDF sent
//! is remembered by its sha256 (~/.local/state/deck-mail/archive.json), so the same PDF in two
//! messages goes once. Nothing on the server is overwritten.

use crate::dav::Dav;
use crate::names::{self, Choice, hyphenated, safe};
use crate::{mail, notmuch, paths, render};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// The tag that asks for the mail itself in the archive, as a PDF.
pub const MAIL_PDF: &str = "mail-pdf";
/// Mail with a PDF no one has decided on yet: the view's Waiting tab.
pub const WAITING: &str = "pdf-waiting";

pub fn query() -> String {
    format!(
        "(mimetype:application/pdf or attachment:pdf or tag:{MAIL_PDF}) \
         and not tag:spam and not tag:noarchive and not tag:archived and not tag:new"
    )
}

pub const EXAMPLE: &str = "\
# deck-mail archive: where mail's PDFs go, a WebDAV folder. On deck only, not in the repo.
url     https://files.example.org          # the WebDAV root
user    you                                # its login
pass    files/deck                         # the `pass` entry holding its password
folder  Family Archive                     # where under the root; / for the root itself
# Where in the folder, from: {category} {name} (from archive-names), {year} {month} {day}
# {date} (YYYY-MM-DD) {sender} {subject} {file}.
layout  {year}/{month}/{day}-{category} - {name}
# cert: a PEM file with a client certificate and its key, for a server that asks for one.
#cert   ~/.local/share/certs/client.pem
# File names as they are, or \"hyphens\": ASCII, words joined by hyphens (17-Kuca-racun-12.pdf)
style   spaces
local   ~/Documents/Archive                # a copy on deck, same layout
# A mail filed as a PDF itself shows only the pictures sent with it; \"remote\" fetches those on
# the web too (logos), which also tells the sender it was opened.
#images remote
";

const KEYS: [&str; 10] = [
    "url", "user", "pass", "folder", "layout", "local", "style", "server", "cert", "images",
];

/// The archive config's lines, as {key: value}, the layout's default filled in.
pub fn config_text(text: &str) -> HashMap<String, String> {
    let mut conf = lines(text);
    conf.entry("layout".into())
        .or_insert_with(|| "{year}/{month}/{day}-{category} - {name}".into());
    conf
}

fn lines(text: &str) -> HashMap<String, String> {
    let mut conf = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        if KEYS.contains(&key) {
            conf.insert(
                key.to_string(),
                value.split(" #").next().unwrap_or("").trim().to_string(),
            );
        }
    }
    conf
}

/// One line of the archive config, without requiring the rest.
pub fn option(key: &str) -> Option<String> {
    lines(&std::fs::read_to_string(paths::archive_config()).ok()?).remove(key)
}

/// The archive config, its upload keys required unless only listing (`upload` false).
pub fn config(upload: bool) -> Result<HashMap<String, String>> {
    let path = paths::archive_config();
    let conf =
        config_text(&std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?);
    let need: &[&str] = if upload {
        &["url", "user", "pass", "folder"]
    } else {
        &["folder"]
    };
    let missing: Vec<&str> = need
        .iter()
        .copied()
        .filter(|k| conf.get(*k).is_none_or(|v| v.is_empty() || v.contains("example")))
        .collect();
    if !missing.is_empty() {
        bail!("{}: missing {}", path.display(), missing.join(", "));
    }
    if upload && conf.get("server").is_some_and(|s| s != "webdav") {
        bail!(
            "{}: only a plain WebDAV server now (`server webdav`); Nextcloud's tags were dropped",
            path.display()
        );
    }
    Ok(conf)
}

pub fn which(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(program).is_file()))
}

/// What has gone: {sha256: where in the archive, or "-" for left out}.
pub type Seen = BTreeMap<String, String>;

pub fn seen() -> Seen {
    std::fs::read(paths::seen())
        .ok()
        .and_then(|d| serde_json::from_slice::<BTreeMap<String, Value>>(&d).ok())
        .map(|m| {
            m.into_iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

fn save_seen(seen: &Seen) -> Result<()> {
    paths::write(
        &paths::seen(),
        serde_json::to_string_pretty(seen)?.as_bytes(),
        0o600,
    )
}

/// Tags `pdf-waiting` exactly the messages in `waiting`: only what changes is tagged.
pub fn mark_waiting(waiting: &HashSet<String>) -> Result<()> {
    let have: HashSet<String> = notmuch::messages(&format!("tag:{WAITING}"))?
        .into_iter()
        .collect();
    let mut add: Vec<&String> = waiting.difference(&have).collect();
    let mut drop: Vec<&String> = have.difference(waiting).collect();
    add.sort();
    drop.sort();
    let mut batch: Vec<String> = add
        .iter()
        .map(|m| format!("+{WAITING} -- {}", notmuch::id_term(m)))
        .collect();
    batch.extend(
        drop.iter()
            .map(|m| format!("-{WAITING} -- {}", notmuch::id_term(m))),
    );
    notmuch::tag_batch(&batch)
}

/// Where a PDF goes in the archive's folder: the layout filled in, each part made safe, in the
/// archive's style.
pub fn place(
    conf: &HashMap<String, String>,
    date: &DateTime<Local>,
    sender: &str,
    subject: &str,
    file: &str,
    choice: &Choice,
) -> String {
    let rel = conf["layout"]
        .replace("{year}", &date.format("%Y").to_string())
        .replace("{month}", &date.format("%m").to_string())
        .replace("{day}", &date.format("%d").to_string())
        .replace("{date}", &date.format("%Y-%m-%d").to_string())
        .replace("{sender}", sender)
        .replace("{subject}", subject)
        .replace("{file}", file)
        .replace("{category}", &choice.0)
        .replace("{name}", &choice.1);
    let rel = rel.split('/').map(|p| safe(p, 120)).collect::<Vec<_>>().join("/");
    let rel = rel
        .strip_suffix(".pdf")
        .or(rel.strip_suffix(".PDF"))
        .unwrap_or(&rel);
    let rel = if conf.get("style").map(String::as_str) == Some("hyphens") {
        rel.split('/').map(hyphenated).collect::<Vec<_>>().join("/")
    } else {
        rel.to_string()
    };
    rel + ".pdf"
}

fn password(entry: &str) -> Option<String> {
    let out = Command::new("pass")
        .args(["show", entry])
        .env("PASSWORD_STORE_GPG_OPTS", "--pinentry-mode=error")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let pw = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    (out.status.success() && !pw.trim().is_empty()).then_some(pw)
}

/// `archive`: copies mail's PDFs to the archive once each, as chosen for each one.
/// A message with a PDF no one has decided on waits, tagged `pdf-waiting`. Mail deleted from the
/// mailbox still goes: Gmail empties the Bin after 30 days.
pub fn run(dry_run: bool, quiet: bool, limit: Option<usize>) -> Result<i32> {
    let conf = config(!dry_run)?;
    let rules = names::rules()?;
    let ids = notmuch::messages(&query())?;
    if ids.is_empty() {
        if !dry_run {
            mark_waiting(&HashSet::new())?;
        }
        return Ok(0);
    }
    let mut seen = seen();
    let mut dav = None;
    if !dry_run {
        let Some(pw) = password(&conf["pass"]) else {
            println!(
                "deck-mail: archive: no password from `pass show {}`",
                conf["pass"]
            );
            return Ok(1);
        };
        let d = Dav::new(
            &conf["url"],
            &conf["user"],
            &pw,
            conf.get("cert").map(String::as_str),
            conf.get("style").map(String::as_str) == Some("hyphens"),
        )?;
        if !d.has_folder(conf["folder"].trim_matches('/'))? {
            println!(
                "deck-mail: archive: no folder {:?} on {} for {}",
                conf["folder"], conf["url"], conf["user"]
            );
            return Ok(1);
        }
        dav = Some(d);
    }
    let local = conf
        .get("local")
        .filter(|l| !l.is_empty())
        .map(|l| paths::expand(l));
    // The folder, or "/" for the root (an account that sees only the archive).
    let root = conf["folder"].trim_matches('/').to_string();
    let inside = |rel: &str| {
        if root.is_empty() {
            rel.to_string()
        } else {
            format!("{root}/{rel}")
        }
    };
    let wholes: HashSet<String> = notmuch::messages(&format!("tag:{MAIL_PDF}"))?
        .into_iter()
        .collect();
    let (mut sent, mut left_out, mut unknown, mut waiting) = (0usize, vec![], vec![], HashSet::new());
    // In a dry run, what this run would have done, so the same PDF twice is listed once.
    let mut listed: HashSet<String> = HashSet::new();
    for mid in &ids {
        let files = notmuch::files(mid)?;
        let Some(file) = files.first() else { continue };
        let whole = wholes.contains(mid).then_some(mid.as_str());
        let m = mail::read(file, whole)?;
        let named: Vec<(&mail::Pdf, String, Option<Choice>)> = m
            .pdfs
            .iter()
            .map(|p| {
                let digest = sha256(&p.data);
                let choice = names::confirmed(&rules, &digest);
                (p, digest, choice)
            })
            .collect();
        let row = |f: &str, d: &str| {
            format!(
                "{}\t{}\t{f}\t{}\tsha256:{}",
                m.date.format("%Y-%m-%d"),
                m.from,
                m.subject,
                &d[..16]
            )
        };
        let done =
            |d: &str, seen: &Seen, listed: &HashSet<String>| seen.contains_key(d) || listed.contains(d);
        let missing: Vec<String> = named
            .iter()
            .filter(|(_, d, c)| c.is_none() && !done(d, &seen, &listed))
            .map(|(p, d, _)| row(&p.file, d))
            .collect();
        if !missing.is_empty() {
            unknown.extend(missing);
            waiting.insert(mid.clone());
            continue;
        }
        if limit.is_some_and(|l| sent >= l) {
            break;
        }
        for (p, digest, choice) in &named {
            if done(digest, &seen, &listed) {
                continue;
            }
            if limit.is_some_and(|l| sent >= l) {
                break;
            }
            let choice = choice.clone().expect("only chosen PDFs get here");
            if choice == names::left_out() {
                left_out.push(row(&p.file, digest));
                if dry_run {
                    listed.insert(digest.clone());
                } else {
                    seen.insert(digest.clone(), "-".into());
                }
                continue;
            }
            let rel = place(&conf, &m.date, &m.sender, &m.subject, &p.file, &choice);
            if dry_run {
                println!("{}\t{}", inside(&rel), m.subject);
                listed.insert(digest.clone());
                sent += 1;
                continue;
            }
            let dav = dav.as_mut().expect("not a dry run");
            let put = dav.put(&inside(&rel), &p.data)?;
            let rel = if root.is_empty() {
                put
            } else {
                put.strip_prefix(&format!("{root}/")).unwrap_or(&put).to_string()
            };
            if let Some(local) = &local {
                let out = local.join(&rel);
                if let Some(dir) = out.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                std::fs::write(&out, &p.data).with_context(|| format!("writing {}", out.display()))?;
            }
            seen.insert(digest.clone(), rel);
            save_seen(&seen)?;
            sent += 1;
        }
        if !dry_run && named.iter().all(|(_, d, _)| seen.contains_key(d)) {
            save_seen(&seen)?;
            notmuch::tag(&["+archived"], std::slice::from_ref(mid))?;
        }
    }
    if !dry_run && limit.is_none() {
        mark_waiting(&waiting)?;
    }
    if dry_run {
        for (title, rows) in [("left out", &left_out), ("not decided yet: waiting", &unknown)] {
            if !rows.is_empty() {
                println!("\n# {title} ({})", rows.len());
                println!("{}", rows.join("\n"));
            }
        }
    }
    if !quiet || sent > 0 || !unknown.is_empty() {
        println!(
            "deck-mail: archive: {} messages, {sent} PDFs {}, {} left out{}",
            ids.len(),
            if dry_run {
                "would go to the archive"
            } else {
                "copied to the archive"
            },
            left_out.len(),
            if unknown.is_empty() {
                String::new()
            } else {
                format!(
                    ", {} waiting for a decision (the view's Waiting tab)",
                    unknown.len()
                )
            }
        );
    }
    Ok(0)
}

pub fn sha256(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// One PDF archive would look at, once each, with every message it's in.
#[derive(Clone)]
pub struct Row {
    pub digest: String,
    pub date: DateTime<Local>,
    pub from: String,
    pub sender: String,
    pub subject: String,
    pub file: String,
    pub mids: Vec<String>,
    pub path: PathBuf,
    /// The mail itself, as a PDF.
    pub mail: bool,
    pub choice: Option<Choice>,
    pub suggestion: Option<Choice>,
}

/// Every PDF archive would look at, newest first, and the messages tagged deleted among them.
pub fn rows() -> Result<(Vec<Row>, HashSet<String>)> {
    let rules = names::rules()?;
    let (mut rows, mut by_digest, mut deleted): (Vec<Row>, HashMap<String, usize>, HashSet<String>) =
        (vec![], HashMap::new(), HashSet::new());
    for m in notmuch::show(&query())? {
        if m.has("deleted") {
            deleted.insert(m.id.clone());
        }
        let Some(file) = m.files.first() else { continue };
        let whole = m.has(MAIL_PDF).then_some(m.id.as_str());
        let read = match mail::read(file, whole) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("deck-mail: {e:#}");
                continue;
            }
        };
        for p in read.pdfs {
            let digest = sha256(&p.data);
            if let Some(&i) = by_digest.get(&digest) {
                rows[i].mids.push(m.id.clone());
                continue;
            }
            by_digest.insert(digest.clone(), rows.len());
            rows.push(row(
                &rules,
                digest,
                &read.date,
                &read.from,
                &read.sender,
                &read.subject,
                &p.file,
                &m.id,
                file,
                p.itself,
            ));
        }
    }
    rows.sort_by_key(|a| std::cmp::Reverse(a.date));
    Ok((rows, deleted))
}

#[allow(clippy::too_many_arguments)]
pub fn row(
    rules: &[names::Rule],
    digest: String,
    date: &DateTime<Local>,
    from: &str,
    sender: &str,
    subject: &str,
    file: &str,
    mid: &str,
    path: &std::path::Path,
    itself: bool,
) -> Row {
    Row {
        choice: names::confirmed(rules, &digest),
        suggestion: names::suggested(rules, from, file.strip_suffix(".pdf").unwrap_or(file)),
        digest,
        date: *date,
        from: from.into(),
        sender: sender.into(),
        subject: subject.into(),
        file: file.into(),
        mids: vec![mid.into()],
        path: path.into(),
        mail: itself,
    }
}

/// `pdf-waiting` on the mail whose PDFs still wait, after a choice in review or deck mail view.
pub fn refresh_waiting() -> Result<()> {
    let (rows, _) = rows()?;
    let seen = seen();
    let waiting = rows
        .iter()
        .filter(|r| r.choice.is_none() && !seen.contains_key(&r.digest))
        .flat_map(|r| r.mids.iter().cloned())
        .collect();
    mark_waiting(&waiting)
}

/// `pdfs ID…`, for deck mail view: each PDF of these messages, its state (`sent` with `where`, `chosen`,
/// `left out`, `waiting`), the category and name chosen, or the ones suggested.
pub fn pdfs(mids: &[String]) -> Result<Value> {
    let (rules, seen) = (names::rules()?, seen());
    let shown = if mids.is_empty() {
        vec![]
    } else {
        notmuch::show(
            &mids
                .iter()
                .map(|m| notmuch::id_term(m))
                .collect::<Vec<_>>()
                .join(" or "),
        )?
    };
    let mut out = vec![];
    for m in shown {
        let Some(file) = m.files.first() else { continue };
        let read = mail::read(file, m.has(MAIL_PDF).then_some(m.id.as_str()))?;
        for p in read.pdfs {
            let digest = sha256(&p.data);
            let choice = names::confirmed(&rules, &digest);
            let suggested =
                names::suggested(&rules, &read.from, p.file.strip_suffix(".pdf").unwrap_or(&p.file));
            let mut pdf = json!({"message": m.id, "file": p.file, "sha256": digest, "mail": p.itself,
                                 "suggested": suggested.map(|(c, n)| vec![c, n])});
            let state = match seen.get(&digest).map(String::as_str) {
                Some(w) if w != "-" => {
                    pdf["where"] = json!(w);
                    "sent"
                }
                Some(_) => "left out",
                None if choice == Some(names::left_out()) || m.has("noarchive") => "left out",
                None if choice.is_some() => "chosen",
                None => "waiting",
            };
            pdf["state"] = json!(state);
            if let Some((c, n)) = choice.filter(|c| *c != names::left_out()) {
                pdf["category"] = json!(c);
                pdf["name"] = json!(n);
            }
            out.push(pdf);
        }
    }
    Ok(json!({"categories": names::categories(), "pdfs": out}))
}

/// `file SHA256 CATEGORY NAME`, `file SHA256 -` (leave out), `file SHA256 --forget`: the choice
/// for one PDF, as review makes it. The next sync sends it.
pub fn file(args: &[String]) -> Result<i32> {
    let (flags, args) = crate::operands(args, &["--forget"]);
    let forget = !flags.is_empty();
    let ok = if forget {
        args.len() == 1
    } else {
        args.len() == 3 || args.len() == 2 && args[1] == "-"
    };
    if !ok {
        eprintln!("deck-mail file SHA256 CATEGORY NAME | SHA256 - | SHA256 --forget");
        return Ok(2);
    }
    let digest = args[0].strip_prefix("sha256:").unwrap_or(&args[0]).to_lowercase();
    if !(16..=64).contains(&digest.len()) || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        eprintln!("deck-mail: file: not a sha256: {}", args[0]);
        return Ok(2);
    }
    if let Some((_, done)) = seen().into_iter().find(|(d, _)| d.starts_with(&digest)) {
        eprintln!(
            "deck-mail: file: already {}",
            if done == "-" {
                "left out".into()
            } else {
                format!("in the archive: {done}")
            }
        );
        return Ok(1);
    }
    let choice = if forget {
        None
    } else if args.len() == 2 {
        Some(names::left_out())
    } else {
        Some((safe(&args[1], 40), safe(&args[2], 90)))
    };
    names::update(&BTreeMap::from([(digest[..16].to_string(), choice)]))?;
    refresh_waiting()?;
    Ok(0)
}

/// The mail itself to the archive too, as a PDF: made now and tagged `mail-pdf`; then it waits
/// like any PDF until it's chosen. `forget`: not after all, unless it has gone already.
pub fn file_mail(mid: &str, forget: bool) -> Result<()> {
    let m = notmuch::show(&notmuch::id_term(mid))?
        .into_iter()
        .find(|m| m.id == mid);
    let Some(m) = m else { bail!("no message {mid}") };
    if forget {
        let out = render::rendered_path(mid);
        if out.exists() {
            let digest = sha256(&std::fs::read(&out)?);
            if let Some(done) = seen().get(&digest).filter(|d| *d != "-") {
                bail!("the mail is in the archive already: {done}");
            }
            names::update(&BTreeMap::from([(digest[..16].to_string(), None)]))?;
            std::fs::remove_file(&out)?;
        }
        if m.has(MAIL_PDF) {
            notmuch::tag(&[&format!("-{MAIL_PDF}")], &[mid.to_string()])?;
        }
        return Ok(());
    }
    if m.has("noarchive") {
        bail!("the message is tagged noarchive: nothing of it goes to the archive");
    }
    let file = m.files.first().context("the message has no file")?;
    render::rendering(mid, file)?;
    // -archived: its attachments are done, but archive looks at it again for this one.
    notmuch::tag(&[&format!("+{MAIL_PDF}"), "-archived"], &[mid.to_string()])
}

/// `mail ID [--forget]`: prints what `pdfs ID` does.
pub fn mail_cmd(args: &[String]) -> Result<i32> {
    let (flags, args) = crate::operands(args, &["--forget"]);
    if args.len() != 1 {
        eprintln!("deck-mail mail ID [--forget]");
        return Ok(2);
    }
    let mid = args[0].strip_prefix("id:").unwrap_or(&args[0]).to_string();
    if let Err(e) = file_mail(&mid, !flags.is_empty()) {
        eprintln!("deck-mail: mail: {e:#}");
        return Ok(1);
    }
    if !flags.is_empty() {
        refresh_waiting()?;
        return Ok(0);
    }
    println!("{}", pdfs(&[mid])?);
    Ok(0)
}

/// `naming`: how the archive names a file, for deck-documents.
pub fn naming() -> Value {
    json!({
        "categories": names::categories(),
        "layout": option("layout").unwrap_or_else(|| "{year}/{month}/{day}-{category} - {name}".into()),
        "style": option("style").unwrap_or_else(|| "spaces".into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn the_query_leaves_new_mail_alone_and_takes_mail_asked_for() {
        let q = query();
        for part in [
            "not tag:new",
            "not tag:noarchive",
            "not tag:spam",
            "not tag:archived",
            "tag:mail-pdf",
        ] {
            assert!(q.contains(part), "{part}");
        }
    }

    #[test]
    fn config_lines() {
        let c = config_text("url  https://x  # root\nfolder  /\nstyle   hyphens\nnope x\n");
        assert_eq!(c["url"], "https://x");
        assert_eq!(c["folder"], "/");
        assert_eq!(c["layout"], "{year}/{month}/{day}-{category} - {name}");
        assert!(!c.contains_key("nope"));
    }

    #[test]
    fn places() {
        let date = Local.with_ymd_and_hms(2026, 11, 17, 10, 0, 0).unwrap();
        let mut conf = config_text("folder /\n");
        let choice = ("Računi".to_string(), "Anthropic - račun 11.2026".to_string());
        assert_eq!(
            place(&conf, &date, "A", "S", "f.pdf", &choice),
            "2026/11/17-Računi - Anthropic - račun 11.2026.pdf"
        );
        conf.insert("style".into(), "hyphens".into());
        assert_eq!(
            place(&conf, &date, "A", "S", "f.pdf", &choice),
            "2026/11/17-Racuni-Anthropic-racun-11-2026.pdf"
        );
    }
}
