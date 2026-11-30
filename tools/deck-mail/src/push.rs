//! What was done on deck, done in Gmail before each fetch: archive (the Inbox label off), delete
//! (to the Bin), report spam (to Spam, which teaches Gmail), and out of Spam what deck says isn't.
//! A message is found by mbsync's record of its file (its UID in Gmail), else by its Message-ID.
//! One that fails or isn't found PUSH_TRIES times is given up on, with one notification; the
//! counts are in ~/.local/state/deck-mail/push.json.

use crate::imap::{Gmail, quote};
use crate::paths;
use anyhow::Result;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// A logged-in Gmail, and its folders' names by special-use flag.
pub type Connection = (Box<dyn Gmail>, HashMap<String, String>);

pub const PUSH_TRIES: u64 = 5;
pub const KINDS: [&str; 4] = ["archive", "delete", "spam", "unspam"];

fn done_as(kind: &str) -> &'static str {
    match kind {
        "archive" => "archived",
        "delete" => "moved to the Bin",
        "spam" => "reported as spam",
        _ => "back from Spam",
    }
}

/// What was done on deck that Gmail hasn't heard of, as notmuch searches. Never mail that notmuch
/// new has only just added (`new`): its tags come from its folders, in the post-new hook, and
/// until then the ones it lacks say nothing.
pub fn queries(n: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "archive",
            format!("folder:\"{n}/INBOX\" and not tag:inbox and not tag:new"),
        ),
        // Spam wins over delete: both move the message, and Spam is what trains Gmail.
        (
            "delete",
            format!(
                "tag:deleted and not tag:spam and not tag:new and path:\"{n}/**\" and not folder:\"{n}/Trash\""
            ),
        ),
        (
            "spam",
            format!(
                "tag:spam and not tag:new and path:\"{n}/**\" and not folder:\"{n}/Spam\" and not folder:\"{n}/Trash\""
            ),
        ),
        (
            "unspam",
            format!("folder:\"{n}/Spam\" and not tag:spam and not tag:new"),
        ),
    ]
}

/// mbsync's record of one maildir folder (its .mbsyncstate): Gmail's UIDVALIDITY there and
/// {the file's number: Gmail's UID}. (None, {}) when there's none to trust: unreadable, or mbsync
/// stopped halfway through it (its journal is still there).
pub fn far_uids(folder: &Path) -> (Option<u32>, HashMap<u32, u32>) {
    if ["journal", "new"]
        .iter()
        .any(|x| folder.join(format!(".mbsyncstate.{x}")).exists())
    {
        return (None, HashMap::new());
    }
    let Ok(text) = std::fs::read_to_string(folder.join(".mbsyncstate")) else {
        return (None, HashMap::new());
    };
    let (mut validity, mut uids, mut head) = (None, HashMap::new(), true);
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if head {
            if parts.is_empty() {
                head = false;
            } else if matches!(parts[0], "FarUidValidity" | "MasterUidValidity")
                && let Some(Ok(v)) = parts.get(1).map(|p| p.parse())
            {
                validity = Some(v);
            }
        } else if parts.len() >= 2
            && let (Ok(far), Ok(near)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>())
            && far != 0
            && near != 0
        {
            uids.insert(near, far);
        }
    }
    (validity, uids)
}

/// Gmail's UIDs of the files among `paths` that are in this maildir folder.
pub fn file_uids(paths: &[PathBuf], folder: &Path, uids: &HashMap<u32, u32>) -> Vec<u32> {
    let mut out: Vec<u32> = paths
        .iter()
        .filter(|p| p.parent().and_then(Path::parent) == Some(folder))
        .filter_map(|p| {
            let name = p.file_name()?.to_str()?;
            let n: String = name
                .split(",U=")
                .nth(1)?
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            uids.get(&n.parse().ok()?).copied()
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

fn tries_path() -> PathBuf {
    paths::state().join("push.json")
}

fn tries() -> Map<String, Value> {
    std::fs::read(tries_path())
        .ok()
        .and_then(|d| serde_json::from_slice(&d).ok())
        .unwrap_or_default()
}

/// What push needs from around it: replaced in the tests.
pub struct World<'a> {
    pub pending: &'a dyn Fn(&str) -> Vec<String>,
    pub files: &'a dyn Fn(&str) -> Vec<PathBuf>,
    /// Logs in: Gmail, and its folders' names by special-use flag.
    pub connect: &'a mut dyn FnMut() -> Result<Connection>,
    pub tell: &'a mut dyn FnMut(&str, &str),
    pub mail: PathBuf,
    pub say: &'a mut dyn FnMut(String),
}

/// Pushes the account's changes; false if Gmail couldn't be reached or refused one: then the
/// account isn't fetched this time (the hook would undo the tags), and it's tried again.
pub fn push(n: &str, w: &mut World) -> bool {
    let todo: Vec<(&str, Vec<String>)> = queries(n)
        .into_iter()
        .map(|(k, q)| (k, (w.pending)(&q)))
        .collect();
    let mut all = tries();
    let was: BTreeMap<String, u64> = all
        .get(n)
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_u64()?)))
                .collect()
        })
        .unwrap_or_default();
    let waiting: std::collections::HashSet<String> = todo
        .iter()
        .flat_map(|(k, ids)| ids.iter().map(move |m| format!("{k} {m}")))
        .collect();
    // The rest is done, or undone on deck.
    let mut count: BTreeMap<String, u64> = was
        .iter()
        .filter(|(k, _)| waiting.contains(*k))
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    let todo: Vec<(&str, Vec<String>)> = todo
        .into_iter()
        .map(|(k, ids)| {
            (
                k,
                ids.into_iter()
                    .filter(|m| count.get(&format!("{k} {m}")).copied().unwrap_or(0) < PUSH_TRIES)
                    .collect(),
            )
        })
        .collect();
    let mut done: BTreeMap<&str, usize> = BTreeMap::new();
    let (mut held, mut gave_up) = (false, vec![]);
    let get = |kind: &str| {
        todo.iter()
            .find(|(k, _)| *k == kind)
            .map(|(_, ids)| ids.clone())
            .unwrap_or_default()
    };

    let run = |w: &mut World,
               count: &mut BTreeMap<String, u64>,
               done: &mut BTreeMap<&str, usize>,
               held: &mut bool,
               gave_up: &mut Vec<String>|
     -> Result<()> {
        if todo.iter().all(|(_, ids)| ids.is_empty()) {
            return Ok(());
        }
        let (mut imap, names) = (w.connect)()?;
        let name = |flag: &str| names.get(flag).cloned().unwrap_or_default();
        let mut each = |imap: &mut Box<dyn Gmail>,
                        kind: &'static str,
                        box_: &str,
                        validity: Option<u32>,
                        by_id: &dyn Fn(&str) -> String,
                        command: &str,
                        args: &str|
         -> Result<()> {
            let ids = get(kind);
            if ids.is_empty() {
                return Ok(());
            }
            let (recorded, record) = far_uids(&w.mail.join(n).join(box_));
            let record = if validity.is_some() && recorded == validity {
                record
            } else {
                HashMap::new()
            };
            for mid in ids {
                let key = format!("{kind} {mid}");
                let mut uids = file_uids(&(w.files)(&mid), &w.mail.join(n).join(box_), &record);
                let mut refused = None;
                if uids.is_empty() {
                    match imap.search(&by_id(&mid))? {
                        Ok(found) => uids = found,
                        Err(e) => refused = Some(format!("SEARCH: {e}")),
                    }
                }
                if !uids.is_empty() && refused.is_none() {
                    let list = uids.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
                    if let Err(e) = imap.uid(command, &list, args)? {
                        refused = Some(format!("{command}: {e}"));
                    }
                }
                if !uids.is_empty() && refused.is_none() {
                    *done.entry(kind).or_default() += 1;
                    count.remove(&key);
                    continue;
                }
                let c = count.entry(key).or_default();
                *c += 1;
                (w.say)(format!(
                    "deck-mail: {n}: {kind} {mid}: {}, try {c} of {PUSH_TRIES}",
                    refused
                        .as_ref()
                        .map_or("not found in Gmail".to_string(), |r| format!(
                            "Gmail refused ({r})"
                        ))
                ));
                if *c >= PUSH_TRIES {
                    gave_up.push(mid);
                } else if refused.is_some() {
                    *held = true;
                }
            }
            Ok(())
        };
        // From All Mail: with INBOX selected, Gmail answers that the label is gone, and keeps it.
        let all = name("\\All");
        let validity = imap
            .select(&all)?
            .map_err(|e| anyhow::anyhow!("can't open {all}: {e}"))?;
        let by_id = |mid: &str| format!("X-GM-RAW {}", quote(&format!("rfc822msgid:{mid}")));
        each(
            &mut imap,
            "archive",
            "All",
            validity,
            &by_id,
            "STORE",
            "-X-GM-LABELS (\\Inbox)",
        )?;
        each(
            &mut imap,
            "delete",
            "All",
            validity,
            &by_id,
            "MOVE",
            &quote(&name("\\Trash")),
        )?;
        // Moving to Spam is Gmail's "Report spam": it learns from it.
        each(
            &mut imap,
            "spam",
            "All",
            validity,
            &by_id,
            "MOVE",
            &quote(&name("\\Junk")),
        )?;
        imap.close()?;
        if !get("unspam").is_empty() {
            // Out of Spam: found by its header there (Gmail's own search leaves Spam out).
            let spam = name("\\Junk");
            let validity = imap
                .select(&spam)?
                .map_err(|e| anyhow::anyhow!("can't open {spam}: {e}"))?;
            let by_header = |mid: &str| format!("HEADER Message-ID {}", quote(&format!("<{mid}>")));
            each(&mut imap, "unspam", "Spam", validity, &by_header, "MOVE", "INBOX")?;
            imap.close()?;
        }
        imap.logout()
    };
    if let Err(e) = run(w, &mut count, &mut done, &mut held, &mut gave_up) {
        (w.say)(format!(
            "deck-mail: {n}: archiving, deleting and reporting spam in Gmail failed: {e:#}"
        ));
        held = true;
    }
    if count != was {
        all.remove(n);
        if !count.is_empty() {
            all.insert(n.into(), serde_json::to_value(&count).unwrap_or_default());
        }
        let _ = paths::write(
            &tries_path(),
            serde_json::to_string_pretty(&all).unwrap_or_default().as_bytes(),
            0o600,
        );
    }
    let said: Vec<String> = KINDS
        .iter()
        .filter_map(|k| done.get(k).map(|c| format!("{c} {}", done_as(k))))
        .collect();
    if !said.is_empty() {
        (w.say)(format!("deck-mail: {n}: {} in Gmail", said.join(", ")));
    }
    if !gave_up.is_empty() {
        (w.tell)(
            "Mail: not done in Gmail",
            &format!(
                "{n}: {} message(s) couldn't be archived, deleted or moved in Gmail after {PUSH_TRIES} tries; \
                 they stay as they are there. The journal names them: journalctl --user -u deck-mail",
                gave_up.len()
            ),
        );
    }
    !held
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// Gmail as push talks to it: `found` {Message-ID: UIDs}, `refuse` the UIDs whose command
    /// gets NO; it logs the commands (with the folder selected) and the searches.
    #[derive(Default)]
    struct Fake {
        found: HashMap<String, Vec<u32>>,
        refuse: Vec<String>,
        down: bool,
        log: Rc<RefCell<Log>>,
        selected: String,
    }

    #[derive(Default)]
    struct Log {
        commands: Vec<(String, String, String, String)>,
        searches: Vec<String>,
    }

    impl Gmail for Fake {
        fn select(&mut self, folder: &str) -> Result<Result<Option<u32>, String>> {
            if self.down {
                anyhow::bail!("gone");
            }
            self.selected = quote(folder);
            Ok(Ok(Some(7)))
        }
        fn search(&mut self, criteria: &str) -> Result<Result<Vec<u32>, String>> {
            let last = criteria.rsplit(' ').next().unwrap_or("").to_string();
            self.log.borrow_mut().searches.push(last.clone());
            Ok(Ok(self
                .found
                .iter()
                .filter(|(m, _)| last.contains(m.as_str()))
                .flat_map(|(_, u)| u.clone())
                .collect()))
        }
        fn uid(&mut self, command: &str, uids: &str, args: &str) -> Result<Result<(), String>> {
            self.log.borrow_mut().commands.push((
                self.selected.clone(),
                command.into(),
                uids.into(),
                args.into(),
            ));
            if uids.split(',').any(|u| self.refuse.iter().any(|r| r == u)) {
                return Ok(Err("NO refused".into()));
            }
            Ok(Ok(()))
        }
        fn close(&mut self) -> Result<()> {
            Ok(())
        }
        fn logout(&mut self) -> Result<()> {
            Ok(())
        }
    }

    struct Run {
        ok: bool,
        out: String,
        told: usize,
        log: Rc<RefCell<Log>>,
    }

    fn names() -> HashMap<String, String> {
        [
            ("\\All", "[Gmail]/All Mail"),
            ("\\Trash", "[Gmail]/Bin"),
            ("\\Junk", "[Gmail]/Spam"),
        ]
        .into_iter()
        .map(|(a, b)| (a.into(), b.into()))
        .collect()
    }

    fn push_with(fake: Fake, todo: &[(&str, &[&str])], files: &[(&str, PathBuf)], mail: &Path) -> Run {
        let log = fake.log.clone();
        let todo: HashMap<String, Vec<String>> = queries("acct")
            .into_iter()
            .map(|(k, q)| {
                (
                    q,
                    todo.iter()
                        .find(|(t, _)| *t == k)
                        .map_or(vec![], |(_, ids)| ids.iter().map(|s| s.to_string()).collect()),
                )
            })
            .collect();
        let files: Vec<(String, PathBuf)> = files.iter().map(|(m, p)| (m.to_string(), p.clone())).collect();
        let mut fake = Some(fake);
        let (mut out, mut told) = (vec![], 0);
        let ok = {
            let mut connect = || -> Result<Connection> {
                Ok((
                    Box::new(fake.take().expect("one login")) as Box<dyn Gmail>,
                    names(),
                ))
            };
            let mut tell = |_: &str, _: &str| told += 1;
            let mut say = |s: String| out.push(s);
            let pending = |q: &str| todo.get(q).cloned().unwrap_or_default();
            let files_of = |m: &str| {
                files
                    .iter()
                    .filter(|(x, _)| x == m)
                    .map(|(_, p)| p.clone())
                    .collect()
            };
            let mut w = World {
                pending: &pending,
                files: &files_of,
                connect: &mut connect,
                tell: &mut tell,
                mail: mail.into(),
                say: &mut say,
            };
            push("acct", &mut w)
        };
        Run {
            ok,
            out: out.join("\n"),
            told,
            log,
        }
    }

    fn state() -> Map<String, Value> {
        tries()
    }

    fn fake(found: &[(&str, &[u32])], refuse: &[&str]) -> Fake {
        Fake {
            found: found.iter().map(|(m, u)| (m.to_string(), u.to_vec())).collect(),
            refuse: refuse.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    /// Each test its own state folder (push.json) and maildir.
    fn setup(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("deck-mail-push-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // SAFETY: the tests that read XDG_STATE_HOME run one at a time (see `serial`).
        unsafe { std::env::set_var("XDG_STATE_HOME", d.join("state")) };
        d
    }

    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn queries_leave_new_mail_alone() {
        let q: HashMap<&str, String> = queries("acct").into_iter().collect();
        for (k, query) in &q {
            assert!(query.contains("and not tag:new"), "{k}");
        }
        assert_eq!(
            q["archive"],
            "folder:\"acct/INBOX\" and not tag:inbox and not tag:new"
        );
        assert_eq!(
            q["unspam"],
            "folder:\"acct/Spam\" and not tag:spam and not tag:new"
        );
        assert!(q["delete"].starts_with("tag:deleted and not tag:spam and not tag:new and "));
        assert!(q["delete"].contains("not folder:\"acct/Trash\""));
        assert!(q["spam"].starts_with("tag:spam and not tag:new and "));
        assert!(q["spam"].contains("not folder:\"acct/Spam\""));
    }

    #[test]
    fn nothing_to_do_makes_no_connection() {
        let _g = SERIAL.lock().unwrap();
        let d = setup("nothing");
        let pending = |_: &str| vec![];
        let files = |_: &str| vec![];
        let mut connect = || -> Result<Connection> { panic!("no login") };
        let (mut tell, mut say) = (|_: &str, _: &str| {}, |_: String| {});
        let mut w = World {
            pending: &pending,
            files: &files,
            connect: &mut connect,
            tell: &mut tell,
            mail: d.clone(),
            say: &mut say,
        };
        assert!(push("acct", &mut w));
        assert!(!tries_path().exists());
    }

    #[test]
    fn counts_only_what_was_found() {
        let _g = SERIAL.lock().unwrap();
        let d = setup("counts");
        let r = push_with(
            fake(&[("a@example.org", &[11]), ("d@example.org", &[12, 13])], &[]),
            &[
                ("archive", &["a@example.org", "gone@example.org"]),
                ("delete", &["d@example.org"]),
            ],
            &[],
            &d,
        );
        assert!(r.ok, "one not found doesn't hold the account up");
        assert!(
            r.out.contains("1 archived, 1 moved to the Bin in Gmail"),
            "{}",
            r.out
        );
        assert!(
            r.out
                .contains("archive gone@example.org: not found in Gmail, try 1 of")
        );
        assert_eq!(
            r.log.borrow().commands,
            [
                (
                    "\"[Gmail]/All Mail\"".into(),
                    "STORE".into(),
                    "11".into(),
                    "-X-GM-LABELS (\\Inbox)".into()
                ),
                (
                    "\"[Gmail]/All Mail\"".into(),
                    "MOVE".into(),
                    "12,13".into(),
                    "\"[Gmail]/Bin\"".into()
                )
            ]
        );
        assert_eq!(state()["acct"]["archive gone@example.org"], 1);
    }

    #[test]
    fn unspam_is_looked_for_in_spam() {
        let _g = SERIAL.lock().unwrap();
        let d = setup("unspam");
        let r = push_with(
            fake(&[("u@example.org", &[3])], &[]),
            &[("unspam", &["u@example.org"])],
            &[],
            &d,
        );
        assert!(r.ok);
        assert_eq!(
            r.log.borrow().commands,
            [(
                "\"[Gmail]/Spam\"".into(),
                "MOVE".into(),
                "3".into(),
                "INBOX".into()
            )]
        );
        assert_eq!(r.log.borrow().searches, ["\"<u@example.org>\""]);
        assert!(r.out.contains("1 back from Spam in Gmail"));
    }

    #[test]
    fn gives_up_and_says_so_once() {
        let _g = SERIAL.lock().unwrap();
        let d = setup("givesup");
        let mut told = 0;
        for _ in 0..PUSH_TRIES {
            let r = push_with(fake(&[], &[]), &[("archive", &["gone@example.org"])], &[], &d);
            assert!(r.ok);
            told += r.told;
        }
        assert_eq!(told, 1);
        let r = push_with(fake(&[], &[]), &[("archive", &["gone@example.org"])], &[], &d);
        assert!(r.ok);
        assert!(r.log.borrow().searches.is_empty() && r.log.borrow().commands.is_empty());
        assert_eq!((r.told, r.out.as_str()), (0, ""));
        assert_eq!(state()["acct"]["archive gone@example.org"], PUSH_TRIES);
        push_with(fake(&[], &[]), &[], &[], &d);
        assert!(state().is_empty(), "no longer waiting: forgotten");
    }

    #[test]
    fn refusal_holds_the_account_until_given_up() {
        let _g = SERIAL.lock().unwrap();
        let d = setup("refusal");
        let mut told = 0;
        for i in 0..PUSH_TRIES {
            let r = push_with(
                fake(&[("s@example.org", &[5]), ("a@example.org", &[6])], &["5"]),
                &[("spam", &["s@example.org"]), ("archive", &["a@example.org"])],
                &[],
                &d,
            );
            assert_eq!(r.ok, i == PUSH_TRIES - 1);
            assert!(r.out.contains("1 archived in Gmail"), "{}", r.out);
            assert!(!r.out.contains("reported as spam"));
            told += r.told;
        }
        assert_eq!(told, 1);
    }

    #[test]
    fn connection_failure_holds_the_account() {
        let _g = SERIAL.lock().unwrap();
        let d = setup("down");
        let mut f = fake(&[("a@example.org", &[1])], &[]);
        f.down = true;
        let r = push_with(f, &[("archive", &["a@example.org"])], &[], &d);
        assert!(!r.ok);
        assert!(r.out.contains("failed"));
        assert!(state().is_empty(), "not counted against the message");
    }

    fn folder(mail: &Path, box_: &str, lines: &str, validity: u32) -> PathBuf {
        let d = mail.join("acct").join(box_);
        std::fs::create_dir_all(d.join("cur")).unwrap();
        std::fs::write(
            d.join(".mbsyncstate"),
            format!("FarUidValidity {validity}\nNearUidValidity 99\nMaxPulledUid 500\n\n{lines}"),
        )
        .unwrap();
        d
    }

    #[test]
    fn uid_from_mbsync_record() {
        let _g = SERIAL.lock().unwrap();
        let mail = setup("record");
        let d = folder(&mail, "All", "401 3 S\n402 4 FS\n0 5 \n", 7);
        let files = [
            ("notmuch-sha1-abc", d.join("cur/1.2_3.host,U=3:2,S")),
            ("notmuch-sha1-abc", mail.join("acct/INBOX/cur/9.9_9.host,U=4:2,S")),
        ];
        let r = push_with(
            fake(&[], &[]),
            &[("archive", &["notmuch-sha1-abc"])],
            &files,
            &mail,
        );
        assert!(r.ok);
        assert!(r.out.contains("1 archived"));
        assert!(r.log.borrow().searches.is_empty(), "no Message-ID needed");
        assert_eq!(r.log.borrow().commands[0].1, "STORE");
        assert_eq!(r.log.borrow().commands[0].2, "401");
    }

    #[test]
    fn record_of_another_uidvalidity_is_not_used() {
        let _g = SERIAL.lock().unwrap();
        let mail = setup("validity");
        let d = folder(&mail, "All", "401 3 S\n", 6);
        let files = [("a@example.org", d.join("cur/1.2_3.host,U=3:2,S"))];
        let r = push_with(
            fake(&[("a@example.org", &[77])], &[]),
            &[("archive", &["a@example.org"])],
            &files,
            &mail,
        );
        assert_eq!(r.log.borrow().commands[0].2, "77");
    }

    #[test]
    fn records() {
        let mail = std::env::temp_dir().join(format!("deck-mail-far-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&mail);
        let d = folder(&mail, "Spam", "10 1 S\n11 2 \n0 3 \n12 0 \nbad line\n", 7);
        let (v, uids) = far_uids(&d);
        assert_eq!(v, Some(7));
        assert_eq!(uids, HashMap::from([(1, 10), (2, 11)]));
        let paths = [
            d.join("cur/a,U=1:2,"),
            d.join("new/b,U=2"),
            d.join("cur/c,U=3:2,S"),
            d.join("cur/no-uid"),
            mail.join("acct/All/cur/x,U=1:2,S"),
        ];
        assert_eq!(file_uids(&paths, &d, &uids), [10, 11]);
        std::fs::write(d.join(".mbsyncstate.journal"), "").unwrap();
        assert_eq!(far_uids(&d).0, None);
        assert_eq!(far_uids(&mail.join("acct/None")).0, None);
    }
}
