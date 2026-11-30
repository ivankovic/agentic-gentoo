//! `sync` (the timer's, every 5 min): what's queued goes out, deck's archives, deletes and spam
//! reports go to Gmail, mbsync fetches, notmuch indexes, bogofilter learns (daily), the family
//! archive gets its PDFs. `send`, the outgoing command, and `unlock`.
//!
//! The sync never asks for the passphrase itself: logging in (greetd) and unlocking the screen
//! (swaylock) hand the password to gpg-agent through pam_gnupg, which unlocks the keys `config`
//! lists in ~/.pam-gnupg. When gpg-agent still doesn't have it, `sync` notifies once and waits for
//! `deck-mail unlock` (or a `sync` in a terminal).

use crate::setup::{self, Account};
use crate::{archive, filter, notmuch, paths, push};
use anyhow::Result;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const MSMTPQ: &str = "/usr/share/msmtp/msmtpq";
const NOTIFY_EVERY: u64 = 3600;

/// msmtpq: the queue and its log in the state folder; no connection test (debian.org ping): when
/// msmtp fails, the mail is queued and the next sync sends it.
fn queue_env() -> [(&'static str, String); 3] {
    let s = paths::state();
    [
        ("MSMTPQ_Q", s.join("queue").display().to_string()),
        ("MSMTPQ_LOG", s.join("msmtpq.log").display().to_string()),
        ("EMAIL_CONN_TEST", "x".into()),
    ]
}

pub fn tell(summary: &str, body: &str) {
    let _ = Command::new("notify-send")
        .args(["--app-name=deck-mail", summary, body])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Tells once an hour at most.
fn notify(summary: &str, body: &str) {
    let stamp = paths::state().join("notified");
    let recent = std::fs::metadata(&stamp)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok());
    if recent.is_some_and(|age| age.as_secs() < NOTIFY_EVERY) {
        return;
    }
    tell(summary, body);
    let _ = std::fs::write(&stamp, "");
}

fn connect(a: &Account) -> Result<push::Connection> {
    let mut imap = setup::login(a)?.ok_or_else(|| anyhow::anyhow!("no password"))?;
    let names = setup::special(&mut imap)?;
    Ok((Box::new(imap), names))
}

fn push_account(a: &Account) -> bool {
    let pending = |q: &str| notmuch::messages(q).unwrap_or_default();
    let files = |m: &str| notmuch::files(m).unwrap_or_default();
    let mut conn = || connect(a);
    let mut tell_ = |s: &str, b: &str| tell(s, b);
    let mut say = |s: String| println!("{s}");
    let mut w = push::World {
        pending: &pending,
        files: &files,
        connect: &mut conn,
        tell: &mut tell_,
        mail: setup::mail_root(),
        say: &mut say,
    };
    push::push(&a.name, &mut w)
}

pub fn sync(interactive: bool) -> Result<i32> {
    let accts = setup::accounts()?;
    let state = paths::state();
    std::fs::create_dir_all(&state)?;
    let lock = std::fs::File::create(state.join("lock"))?;
    if lock.try_lock().is_err() {
        println!("deck-mail: a sync is already running");
        return Ok(0);
    }
    let accts: Vec<Account> = accts
        .into_iter()
        .filter(|a| setup::passwords_has(&a.name))
        .collect();
    if accts.is_empty() {
        println!("deck-mail: no app passwords in pass yet (pass insert mail/<name>)");
        return Ok(0);
    }
    if !setup::unlocked(&accts, interactive) {
        notify(
            "Mail sync is waiting",
            "The GPG passphrase isn't cached: run deck-mail unlock.",
        );
        println!("deck-mail: passwords locked; run deck-mail unlock");
        return Ok(75);
    }
    let _ = std::fs::remove_file(state.join("notified"));
    // What's queued goes out first, whatever fails below.
    let queued = std::fs::read_dir(state.join("queue")).is_ok_and(|d| {
        d.flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".mail"))
    });
    if queued {
        let _ = Command::new(format!("{MSMTPQ}/msmtpq"))
            .args(["--q-mgmt", "-r"])
            .env("PASSWORD_STORE_GPG_OPTS", "--pinentry-mode=error")
            .envs(queue_env())
            .status();
    }
    // Archives and deletes go before fetching. An account they can't reach (offline) isn't
    // fetched this time: notmuch new's hook sets `inbox` and `deleted` from the folders of what
    // changed, and would undo them. The other accounts go on.
    let held: Vec<String> = accts
        .iter()
        .filter(|a| !push_account(a))
        .map(|a| a.name.clone())
        .collect();
    let mut failed = vec![];
    let isyncrc: PathBuf = setup::config_root().join("isyncrc");
    for a in accts.iter().filter(|a| !held.contains(&a.name)) {
        let mut cmd = Command::new("mbsync");
        cmd.arg("-c").arg(&isyncrc);
        if !interactive {
            cmd.arg("-q"); // in a terminal: progress
        }
        let ok = cmd
            .arg(&a.name)
            .env("PASSWORD_STORE_GPG_OPTS", "--pinentry-mode=error")
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            failed.push(a.name.clone());
        }
    }
    let mut new = Command::new("notmuch");
    new.arg("new");
    if !interactive {
        new.arg("--quiet");
    }
    if !new.status()?.success() {
        anyhow::bail!("notmuch new failed");
    }
    if archive::which("bogofilter")
        && let Err(e) = filter::train(false)
    {
        println!("deck-mail: filter: teaching bogofilter failed: {e:#}");
    }
    // Only once the archive config is filled in: the example's placeholders would fail every sync.
    let conf = std::fs::read_to_string(paths::archive_config()).unwrap_or_default();
    let archived = if !conf.is_empty() && !conf.contains("example") {
        match archive::run(false, !interactive, None) {
            Ok(code) => code == 0,
            Err(e) => {
                // Whatever it is, the sync's own work above is done.
                println!("deck-mail: archive: {e:#}");
                false
            }
        }
    } else {
        true
    };
    if !held.is_empty() {
        println!(
            "deck-mail: not fetched, Gmail hasn't taken deck's changes: {}",
            held.join(", ")
        );
    }
    if !failed.is_empty() {
        println!("deck-mail: mbsync failed for {}", failed.join(", "));
    }
    if !held.is_empty() || !failed.is_empty() || !archived {
        return Ok(1);
    }
    std::fs::write(state.join("synced"), "")?;
    Ok(0)
}

/// An address the queue can take: not an option to msmtp, no whitespace (msmtpq's queue splits
/// on it when it sends later).
pub fn bad_address(a: &str) -> bool {
    a.starts_with('-') || a.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// `send [--] ADDRESS…`: the mail on stdin to msmtpq, which queues what can't go out now.
pub fn send(args: &[String]) -> Result<i32> {
    let to = if args.first().map(String::as_str) == Some("--") {
        &args[1..]
    } else {
        args
    };
    if let Some(bad) = to.iter().find(|a| bad_address(a)) {
        anyhow::bail!("send: not an address: {bad:?}");
    }
    let err = Command::new(format!("{MSMTPQ}/msmtpq"))
        .arg0("msmtpq")
        .args(["--read-envelope-from", "--"])
        .args(to)
        .envs(queue_env())
        .exec();
    anyhow::bail!("msmtpq: {err}")
}

pub fn unlock() -> Result<i32> {
    Ok(if setup::unlocked(&setup::accounts()?, true) {
        0
    } else {
        1
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_for_the_queue() {
        assert!(!bad_address("ann@x.example"));
        assert!(bad_address("--passwordeval=x"));
        assert!(bad_address("a b@x.example"));
        assert!(bad_address("a\n@x.example"));
    }
}
