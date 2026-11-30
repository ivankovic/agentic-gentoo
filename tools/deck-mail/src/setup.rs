//! The accounts and what is made from them: `deck-mail config` writes mbsync's, msmtp's,
//! notmuch's and aerc's config from ~/.config/deck-mail/accounts (on deck only: addresses stay out
//! of the repository), gpg-agent's cache times and pam_gnupg's keys.

use crate::imap::Imap;
use crate::{filter, paths};
use anyhow::{Result, bail};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(Clone, Debug)]
pub struct Account {
    pub name: String,
    pub address: String,
    pub realname: String,
}

pub fn accounts_path() -> PathBuf {
    paths::config().join("accounts")
}

/// ~/.config: the other programs' configs live beside deck-mail's.
pub fn config_root() -> PathBuf {
    paths::config()
        .parent()
        .map_or_else(|| paths::home().join(".config"), PathBuf::from)
}

pub fn mail_root() -> PathBuf {
    paths::home().join("Mail")
}

pub fn parse_accounts(text: &str, path: &str) -> Result<Vec<Account>> {
    let mut out = vec![];
    for line in text.lines() {
        let words: Vec<&str> = line.split('#').next().unwrap_or("").split_whitespace().collect();
        if words.is_empty() {
            continue;
        }
        if words.len() < 3 || !words[1].contains('@') {
            bail!("{path}: expected 'name address Your Name': {}", words.join(" "));
        }
        out.push(Account {
            name: words[0].into(),
            address: words[1].into(),
            realname: words[2..].join(" "),
        });
    }
    if out.is_empty() {
        bail!("no accounts in {path}");
    }
    Ok(out)
}

pub fn accounts() -> Result<Vec<Account>> {
    let path = accounts_path();
    let text = std::fs::read_to_string(&path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    parse_accounts(&text, &path.display().to_string())
}

/// Gmail's folders: local name, the special-use flag that finds it, its English name. Gmail names
/// them in the account's language (British English: "[Gmail]/Bin"), so `config` asks the server;
/// these names are the fallback. Spam is synced too: Gmail's verdicts are the `spam` tag here, and
/// the filter learns from them. The inbox tabs aren't synced.
pub const FOLDERS: [(&str, Option<&str>, &str); 6] = [
    ("INBOX", None, "INBOX"),
    ("All", Some("\\All"), "[Gmail]/All Mail"),
    ("Sent", Some("\\Sent"), "[Gmail]/Sent Mail"),
    ("Drafts", Some("\\Drafts"), "[Gmail]/Drafts"),
    ("Trash", Some("\\Trash"), "[Gmail]/Trash"),
    ("Spam", Some("\\Junk"), "[Gmail]/Spam"),
];

pub fn english() -> HashMap<String, String> {
    FOLDERS
        .iter()
        .filter_map(|(_, f, n)| f.map(|f| (f.to_string(), n.to_string())))
        .collect()
}

/// The account's password from `pass`, never asking for the passphrase.
pub fn password(a: &Account) -> Option<String> {
    let out = Command::new("pass")
        .args(["show", &format!("mail/{}", a.name)])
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

/// An IMAP connection to the account, logged in, or None without its password.
pub fn login(a: &Account) -> Result<Option<Imap>> {
    let Some(pw) = password(a) else { return Ok(None) };
    let mut imap = Imap::connect("imap.gmail.com")?;
    imap.login(&a.address, &pw)?;
    Ok(Some(imap))
}

/// Gmail's folder names by special-use flag, in the account's language; English where it says none.
pub fn special(imap: &mut Imap) -> Result<HashMap<String, String>> {
    let mut names = english();
    for (flag, name) in imap.special()? {
        names.insert(flag, name);
    }
    Ok(names)
}

/// The account's Gmail folders: (local name, Gmail's).
fn folders(a: &Account) -> Vec<(String, String)> {
    let names = match login(a) {
        Ok(None) => {
            println!(
                "deck-mail: {}: no password to list Gmail's folders; English names",
                a.name
            );
            english()
        }
        Ok(Some(mut imap)) => match special(&mut imap) {
            Ok(n) => {
                let _ = crate::imap::Gmail::logout(&mut imap);
                n
            }
            Err(e) => {
                println!(
                    "deck-mail: {}: couldn't list Gmail's folders ({e:#}); English names",
                    a.name
                );
                english()
            }
        },
        Err(e) => {
            println!(
                "deck-mail: {}: couldn't list Gmail's folders ({e:#}); English names",
                a.name
            );
            english()
        }
    };
    FOLDERS
        .iter()
        .map(|(local, flag, name)| {
            (
                local.to_string(),
                flag.and_then(|f| names.get(f).cloned())
                    .unwrap_or_else(|| name.to_string()),
            )
        })
        .collect()
}

fn header() -> String {
    format!(
        "# Written by `deck-mail config` from {} (addresses stay off the repo). Edit that instead.\n",
        accounts_path().display()
    )
}

pub fn isyncrc(accts: &[(Account, Vec<(String, String)>)]) -> String {
    let mail = mail_root();
    let mut out = header();
    for (a, folders) in accts {
        let n = &a.name;
        out += &format!(
            "\nIMAPAccount {n}\nHost imap.gmail.com\nUser {}\nPassCmd \"pass show mail/{n}\"\nTLSType IMAPS\nAuthMechs LOGIN\n\n\
             IMAPStore {n}-far\nAccount {n}\n\nMaildirStore {n}-near\nPath {m}/{n}/\nInbox {m}/{n}/INBOX\nSubFolders Verbatim\n",
            a.address,
            m = mail.display()
        );
        for (local, remote) in folders {
            out += &format!(
                "\nChannel {n}-{l}\nFar :{n}-far:\"{remote}\"\nNear :{n}-near:{local}\nSync PullNew PullGone Flags\n\
                 Create Near\nExpunge Near\nSyncState *\nCopyArrivalDate yes\n",
                l = local.to_lowercase()
            );
        }
        out += &format!("\nGroup {n}\n");
        for (local, _) in folders {
            out += &format!("Channel {n}-{}\n", local.to_lowercase());
        }
    }
    out
}

pub fn msmtprc(accts: &[Account]) -> String {
    let mut out = header()
        + &format!(
            "\ndefaults\nauth on\ntls on\ntls_trust_file system\nlogfile {}/msmtp.log\n",
            paths::state().display()
        );
    for a in accts {
        out += &format!(
            "\naccount {n}\nhost smtp.gmail.com\nport 465\ntls_starttls off\nuser {ad}\nfrom {ad}\npasswordeval pass show mail/{n}\n",
            n = a.name,
            ad = a.address
        );
    }
    out + &format!("\naccount default : {}\n", accts[0].name)
}

pub fn notmuch_config(accts: &[Account]) -> String {
    let others: Vec<&str> = accts[1..].iter().map(|a| a.address.as_str()).collect();
    header()
        + &format!(
            "\n[database]\npath={}\nhook_dir={}/notmuch/default/hooks\n\n[user]\nname={}\nprimary_email={}\nother_email={}\n\n\
             [new]\ntags=new\nignore=.mbsyncstate;.mbsyncstate.journal;.mbsyncstate.new;.mbsyncstate.lock;.uidvalidity;.isyncuidmap.db\n\n\
             [search]\nexclude_tags=deleted;spam\n\n[maildir]\nsynchronize_flags=true\n",
            mail_root().display(),
            config_root().display(),
            accts[0].realname,
            accts[0].address,
            others.join(";")
        )
}

pub fn aerc(accts: &[Account]) -> String {
    let (mail, send, first) = (mail_root(), "/usr/bin/deck-mail send", &accts[0]);
    let aliases: Vec<&str> = accts[1..].iter().map(|a| a.address.as_str()).collect();
    let mut out = header()
        + &format!(
            "\n# Everything, every account: notmuch searches (aerc/all.map).\n[All]\nsource = notmuch://{m}\n\
             query-map = {c}/aerc/all.map\nfolders-sort = Inbox,Unread,Flagged,Sent,Drafts,Everything,Bin\ndefault = Inbox\n\
             from = {} <{}>\naliases = {}\noutgoing = {send}\n",
            first.realname,
            first.address,
            aliases.join(", "),
            m = mail.display(),
            c = config_root().display()
        );
    for a in accts {
        out += &format!(
            "\n[{n}]\nsource = notmuch://{m}\nmaildir-store = {m}\nmaildir-account-path = {n}\nfolders-sort = INBOX,All,Sent,Drafts,Trash\n\
             default = INBOX\nfrom = {} <{}>\noutgoing = {send}\n",
            a.realname,
            a.address,
            n = a.name,
            m = mail.display()
        );
    }
    out
}

fn write(path: &std::path::Path, text: &str, mode: u32) -> Result<()> {
    paths::write(path, text.as_bytes(), mode)?;
    println!("deck-mail: wrote {}", path.display());
    Ok(())
}

/// gpg-agent keeps the passphrase while it's used (a sync every 5 min), at most 12 h, when typed
/// at its prompt. One pam_gnupg presets at login and screen unlock stays until gpg-agent restarts.
/// Written here: the repo's hooks keep anything under .gnupg out of it.
const GPG_AGENT: [(&str, &str); 3] = [
    ("default-cache-ttl", "900"),
    ("max-cache-ttl", "43200"),
    ("allow-preset-passphrase", ""),
];

fn gnupg() -> PathBuf {
    std::env::var_os("GNUPGHOME").map_or_else(|| paths::home().join(".gnupg"), PathBuf::from)
}

fn store() -> PathBuf {
    std::env::var_os("PASSWORD_STORE_DIR")
        .map_or_else(|| paths::home().join(".password-store"), PathBuf::from)
}

fn gpg_agent() -> Result<()> {
    let conf = gnupg().join("gpg-agent.conf");
    let lines: Vec<String> = std::fs::read_to_string(&conf)
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect();
    let mut new: Vec<String> = lines
        .iter()
        .filter(|l| {
            !GPG_AGENT
                .iter()
                .any(|(k, _)| l.split_whitespace().next() == Some(k))
        })
        .cloned()
        .collect();
    new.extend(
        GPG_AGENT
            .iter()
            .map(|(k, v)| format!("{k} {v}").trim_end().to_string()),
    );
    if new != lines {
        std::fs::create_dir_all(gnupg())?;
        write(&conf, &(new.join("\n") + "\n"), 0o600)?;
        let _ = Command::new("gpgconf").args(["--reload", "gpg-agent"]).status();
    }
    Ok(())
}

/// ~/.pam-gnupg: the keygrips of the key `pass` encrypts to, for pam_gnupg to unlock.
fn pam_gnupg() -> Result<()> {
    let Ok(ids) = std::fs::read_to_string(store().join(".gpg-id")) else {
        return Ok(());
    };
    let out = Command::new("gpg")
        .args(["--list-secret-keys", "--with-colons", "--with-keygrip", "--"])
        .args(ids.split_whitespace())
        .stderr(Stdio::null())
        .output()?;
    let grips: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.starts_with("grp:"))
        .filter_map(|l| l.split(':').nth(9).map(String::from))
        .collect();
    if !out.status.success() || grips.is_empty() {
        println!("deck-mail: no secret key for ~/.password-store/.gpg-id; ~/.pam-gnupg left as it is");
        return Ok(());
    }
    let conf = paths::home().join(".pam-gnupg");
    let text = format!(
        "# deck-mail config: the keys pam_gnupg unlocks with the login password\n{}",
        grips.iter().map(|g| format!("{g}\n")).collect::<String>()
    );
    if std::fs::read_to_string(&conf).ok().as_deref() != Some(text.as_str()) {
        write(&conf, &text, 0o600)?;
    }
    Ok(())
}

pub fn passwords_has(name: &str) -> bool {
    store().join(format!("mail/{name}.gpg")).exists()
}

/// Whether gpg-agent can decrypt the passwords; asks for the passphrase only if interactive.
pub fn unlocked(accts: &[Account], interactive: bool) -> bool {
    let mut cmd = Command::new("pass");
    cmd.args(["show", &format!("mail/{}", accts[0].name)])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if !interactive {
        cmd.env("PASSWORD_STORE_GPG_OPTS", "--pinentry-mode=error");
    }
    cmd.status().is_ok_and(|s| s.success())
}

/// `config`.
pub fn config() -> Result<i32> {
    let accts = accounts()?;
    let with: Vec<(Account, Vec<(String, String)>)> = accts.iter().map(|a| (a.clone(), folders(a))).collect();
    let root = config_root();
    write(&root.join("isyncrc"), &isyncrc(&with), 0o600)?;
    write(&root.join("msmtp/config"), &msmtprc(&accts), 0o600)?;
    write(
        &root.join("notmuch/default/config"),
        &notmuch_config(&accts),
        0o600,
    )?;
    write(&root.join("aerc/accounts.conf"), &aerc(&accts), 0o600)?;
    gpg_agent()?;
    pam_gnupg()?;
    std::fs::create_dir_all(paths::state())?;
    for a in &accts {
        std::fs::create_dir_all(mail_root().join(&a.name))?;
    }
    for (path, example) in [
        (filter::senders_path(), filter::SENDERS_EXAMPLE),
        (filter::filter_path(), filter::FILTER_EXAMPLE),
    ] {
        if !path.exists() {
            write(&path, example, 0o644)?;
        }
    }
    // The index is rebuilt from the mail by `notmuch new`: out of the hourly snapshots.
    if !mail_root().join(".notmuch").exists() {
        let _ = Command::new("deck-nosnap")
            .arg(mail_root().join(".notmuch"))
            .status();
    }
    let missing: Vec<&str> = accts
        .iter()
        .filter(|a| !passwords_has(&a.name))
        .map(|a| a.name.as_str())
        .collect();
    if !missing.is_empty() {
        println!(
            "deck-mail: no app password yet for {}: {}",
            missing.join(", "),
            missing
                .iter()
                .map(|m| format!("pass insert mail/{m}"))
                .collect::<Vec<_>>()
                .join("; ")
        );
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_file() {
        let a = parse_accounts("# name address Your Name\nmine  me@example.org  Ann Example  # first\n\nwork w@example.org Ann\n", "t").unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!(
            (a[0].name.as_str(), a[0].address.as_str(), a[0].realname.as_str()),
            ("mine", "me@example.org", "Ann Example")
        );
        assert!(parse_accounts("bad line\n", "t").is_err());
        assert!(parse_accounts("# none\n", "t").is_err());
    }

    #[test]
    fn configs() {
        let a = parse_accounts("mine me@example.org Ann\nwork w@example.org Ann W\n", "t").unwrap();
        let folders = vec![
            ("INBOX".to_string(), "INBOX".to_string()),
            ("All".to_string(), "[Gmail]/Alle Nachrichten".to_string()),
        ];
        let isync = isyncrc(&[(a[0].clone(), folders)]);
        assert!(
            isync.contains(
                "Channel mine-all\nFar :mine-far:\"[Gmail]/Alle Nachrichten\"\nNear :mine-near:All\n"
            )
        );
        assert!(isync.contains("Group mine\nChannel mine-inbox\nChannel mine-all\n"));
        let msmtp = msmtprc(&a);
        assert!(
            msmtp.contains("account work\nhost smtp.gmail.com")
                && msmtp.ends_with("account default : mine\n")
        );
        let nm = notmuch_config(&a);
        assert!(nm.contains("primary_email=me@example.org\nother_email=w@example.org\n"));
        assert!(aerc(&a).contains("aliases = w@example.org\n"));
    }
}
