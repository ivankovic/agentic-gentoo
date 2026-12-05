//! deck-mail: the mail setup on deck (layers/email; the host's email.md), one program. Gmail accounts kept
//! offline in ~/Mail with mbsync, indexed by notmuch, read in `deck-mail view` (it was mmm), sent
//! through msmtp(q). Tags carry archive, delete and spam both ways: Gmail's changes come in with
//! the fetch, deck's go out (push) before it, over IMAP. Mail's PDFs, and mail itself as a PDF, go
//! to the family archive (WebDAV). The account list stays out of the repo, which is public:
//! addresses only on deck, in ~/.config/deck-mail/accounts (`name address Your Name`, a line each,
//! the first the default sender); each account's app password is in `pass` as mail/<name>.
//!
//! Only here, never in Gmail: `screener` and `suspect` (deck-mail filter; the view's Screener tab).
//! mbsync itself never deletes or uploads on Gmail: it pulls messages and their disappearance, and
//! pushes only flags.

mod archive;
mod dav;
mod filter;
mod imap;
mod mail;
mod names;
mod notmuch;
mod paths;
mod push;
mod render;
mod review;
mod setup;
mod sync;
mod view;

use anyhow::Result;

const USAGE: &str = "\
  deck-mail view [notmuch query]
                     read and write mail (`deck mail view`; it was mmm): ? in it explains what is
                     selected, ? twice lists every key
  deck-mail archive [--dry-run] [--limit N] [--quiet]
                     copy mail's PDFs into the family archive (WebDAV): where it is in
                     ~/.config/deck-mail/archive. Each PDF goes only once it's been chosen, in
                     deck mail view (t, x, P) or review: its category and name, or that it's left out, in
                     ~/.config/deck-mail/archive-names. Until then its mail is tagged pdf-waiting.
                     Sender and file name lines there only suggest. --dry-run lists every PDF
                     and its name. `sync` runs it.
  deck-mail review   a TUI over those PDFs: which go to the archive, in which folder, as what;
                     which are left out; and which mail to delete. It writes archive-names.
                     Its categories: ~/.config/deck-mail/categories, one a line (at most 12).
                     m there files the mail itself too, as a PDF (as `mail` does).
  deck-mail mail ID [--forget]
                     the mail itself goes to the archive too, as a PDF (WeasyPrint): made now,
                     kept in ~/.local/state/deck-mail/mail, tagged mail-pdf; it then waits to be
                     chosen like any PDF. Prints what `pdfs ID` does. the view's P. --forget: not
                     after all.
  deck-mail naming   how the archive names a file, as JSON: its categories, layout and style
                     (deck-documents files scans by it)
  deck-mail pdfs ID…  the view's view of these messages' PDFs, as JSON
  deck-mail file SHA256 CATEGORY NAME | SHA256 - | SHA256 --forget
                     the view's choice for one PDF: to the archive as this, left out, or undecided
  deck-mail config   write each account's config from ~/.config/deck-mail/accounts: mbsync's,
                     msmtp's, notmuch's, aerc's; gpg-agent's cache times, pam_gnupg's keys
  deck-mail sync     push deck's archives, deletes and spam reports to Gmail, fetch (mbsync),
                     index (notmuch new), send what's queued, then the archive. The timer's.
  deck-mail unlock   ask for the GPG passphrase now, so the timer's syncs can read the passwords
  deck-mail send [--] ADDRESS…
                     the outgoing command: the mail on stdin to msmtpq, which queues what can't
                     go out now
  deck-mail top [N] [query]
                     the N (50) most frequent senders, sender domains and subjects, with the
                     newest message's month: what to clean up. The query defaults to
                     `not tag:sent`; deleted and spam are always left out.
  deck-mail filter [--query Q | --train]
                     screen new mail in the inbox (notmuch's post-new hook runs it): tags
                     screener (a sender you don't know), suspect (looks like spam: DMARC, a
                     lookalike domain, bogofilter, an optional language model in
                     ~/.config/deck-mail/filter) or deleted (a blocked sender). --train teaches
                     bogofilter again now; `sync` does once a day.
  deck-mail screener allow|block|forget ADDRESS|@DOMAIN
                     a line in ~/.config/deck-mail/senders, and that sender's mail tagged to
                     match (the view's A and B); prints what it tagged, as JSON
  deck-mail why ID…  why these messages were screened or are suspect, as JSON
  deck-mail unsubscribe [--check] ID
                     how the mail's List-Unsubscribe lets you leave the list (the view's U);
                     without --check, the one-click request (RFC 8058) is sent
";

/// The flags among the arguments, and the rest. Only before `--`: after it, nothing is a flag
/// (message ids, addresses and names come from mail, and may start with a dash).
pub fn operands(args: &[String], flags: &[&str]) -> (Vec<String>, Vec<String>) {
    let cut = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let (before, after) = (&args[..cut], args.get(cut + 1..).unwrap_or(&[]));
    let found = before
        .iter()
        .filter(|a| flags.contains(&a.as_str()))
        .cloned()
        .collect();
    let mut rest: Vec<String> = before
        .iter()
        .filter(|a| !flags.contains(&a.as_str()))
        .cloned()
        .collect();
    rest.extend(after.iter().cloned());
    (found, rest)
}

fn run(args: &[String]) -> Result<i32> {
    let cmd: Vec<&str> = args.iter().map(String::as_str).collect();
    match cmd.as_slice() {
        ["archive", rest @ ..] => {
            let path = paths::archive_config();
            if !path.exists() {
                paths::write(&path, archive::EXAMPLE.as_bytes(), 0o644)?;
                println!(
                    "deck-mail: wrote an example {}: fill it in, then deck-mail archive --dry-run",
                    path.display()
                );
                return Ok(1);
            }
            let limit = match rest.iter().position(|a| *a == "--limit") {
                Some(i) => match rest.get(i + 1).and_then(|n| n.parse().ok()) {
                    Some(n) => Some(n),
                    None => {
                        eprintln!("deck-mail archive --limit N");
                        return Ok(2);
                    }
                },
                None => None,
            };
            archive::run(rest.contains(&"--dry-run"), rest.contains(&"--quiet"), limit)
        }
        ["review"] => {
            let r = review::run()?;
            archive::refresh_waiting()?;
            Ok(r)
        }
        ["pdfs", ..] => {
            println!("{}", archive::pdfs(&operands(&args[1..], &[]).1)?);
            Ok(0)
        }
        ["file", ..] => archive::file(&args[1..]),
        ["mail", ..] => archive::mail_cmd(&args[1..]),
        ["view", rest @ ..] => {
            let rest: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
            view::run(&rest)?;
            Ok(0)
        }
        ["naming"] => {
            println!("{}", archive::naming());
            Ok(0)
        }
        ["config"] => setup::config(),
        ["sync"] => {
            use std::io::IsTerminal;
            sync::sync(std::io::stdin().is_terminal())
        }
        ["unlock"] => sync::unlock(),
        ["send", ..] => sync::send(&args[1..]),
        ["top", ..] => filter::top(&args[1..]),
        ["filter"] => filter::filter_new(None),
        ["filter", "--query", q] => filter::filter_new(Some(q)),
        ["filter", "--train"] => filter::train(true),
        ["screener", ..] => filter::screener(&args[1..]),
        ["why", ..] => filter::why(&args[1..]),
        ["unsubscribe", ..] => filter::unsubscribe(&args[1..]),
        [] | ["help" | "--help" | "-h"] => {
            eprintln!("deck-mail:\n{USAGE}");
            Ok(2)
        }
        _ => {
            eprintln!("deck-mail:\n{USAGE}");
            Ok(2)
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match run(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("deck-mail: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn operands_stop_at_the_separator() {
        assert_eq!(
            operands(&s(&["--forget", "abc"]), &["--forget"]),
            (s(&["--forget"]), s(&["abc"]))
        );
        assert_eq!(
            operands(&s(&["--", "--forget"]), &["--forget"]),
            (s(&[]), s(&["--forget"]))
        );
        assert_eq!(operands(&s(&["a", "--", "-b"]), &[]), (s(&[]), s(&["a", "-b"])));
    }
}
