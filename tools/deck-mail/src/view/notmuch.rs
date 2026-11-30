//! notmuch, through its command line and JSON output: searching threads, reading one, changing
//! tags, and fetching an attachment's bytes. the view never writes mail files itself.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::SystemTime;

fn notmuch(args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("notmuch")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("running notmuch")?;
    if !out.status.success() {
        bail!(
            "notmuch {}: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// A thread as `notmuch search` lists it.
#[derive(Deserialize, Clone, Debug)]
pub struct Thread {
    pub thread: String,
    pub timestamp: i64,
    pub matched: u32,
    pub total: u32,
    pub authors: String,
    #[serde(default)]
    pub subject: String,
    pub tags: Vec<String>,
}

impl Thread {
    pub fn has(&self, tag: &str) -> bool {
        self.tags.iter().any(|t| t == tag)
    }
}

/// Threads matching `query`, newest first, `limit` of them from `offset`.
pub fn search(query: &str, offset: usize, limit: usize) -> Result<Vec<Thread>> {
    let out = notmuch(&[
        "search",
        "--format=json",
        "--output=summary",
        "--sort=newest-first",
        &format!("--offset={offset}"),
        &format!("--limit={limit}"),
        query,
    ])?;
    serde_json::from_slice(&out).context("reading notmuch search")
}

pub fn count(query: &str) -> Result<u64> {
    let out = notmuch(&["count", query])?;
    String::from_utf8_lossy(&out)
        .trim()
        .parse()
        .context("reading notmuch count")
}

/// The database's revision: it changes whenever mail or tags change.
pub fn lastmod() -> Result<String> {
    let out = notmuch(&["count", "--lastmod", "*"])?;
    Ok(String::from_utf8_lossy(&out)
        .split_whitespace()
        .skip(1)
        .collect::<Vec<_>>()
        .join(" "))
}

/// What changes whenever the database does: Xapian replaces its version file (`iamglass`) on
/// every commit. One stat instead of a notmuch run, for polling; None when it can't be found.
pub fn db_stamp() -> Option<(u64, SystemTime)> {
    use std::os::unix::fs::MetadataExt;
    static FILE: OnceLock<Option<PathBuf>> = OnceLock::new();
    let file = FILE.get_or_init(|| {
        let db = notmuch(&["config", "get", "database.path"]).ok()?;
        let db = PathBuf::from(String::from_utf8_lossy(&db).trim());
        let data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|h| h.join(".local/share")))?;
        let profile = std::env::var("NOTMUCH_PROFILE").unwrap_or_else(|_| "default".into());
        // The old layout, inside the mail, and the XDG one.
        [
            db.join(".notmuch/xapian"),
            data.join("notmuch").join(profile).join("xapian"),
        ]
        .into_iter()
        .map(|d| d.join("iamglass"))
        .find(|f| f.exists())
    });
    let m = std::fs::metadata(file.as_ref()?).ok()?;
    Some((m.ino(), m.modified().ok()?))
}

/// The ids of the messages matching `query`, deleted and spam ones included.
pub fn message_ids(query: &str) -> Result<Vec<String>> {
    let out = notmuch(&["search", "--exclude=false", "--output=messages", query])?;
    Ok(String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|l| l.strip_prefix("id:"))
        .map(str::to_string)
        .collect())
}

/// Adds (`+tag`) or removes (`-tag`) one tag on these messages.
pub fn tag(ids: &[String], change: &str) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let query: Vec<String> = ids.iter().map(|id| format!("id:{}", quote(id))).collect();
    let mut args = vec!["tag", change, "--"];
    let joined = query.join(" or ");
    args.push(&joined);
    notmuch(&args).map(|_| ())
}

/// A message id quoted for a notmuch query, should it hold spaces or quotes.
pub fn quote(id: &str) -> String {
    if id
        .chars()
        .any(|c| c.is_whitespace() || c == '"' || c == '(' || c == ')')
    {
        format!("\"{}\"", id.replace('"', "\"\""))
    } else {
        id.to_string()
    }
}

/// One message of a thread, with its body parts as notmuch decoded them.
#[derive(Clone, Debug)]
pub struct Message {
    pub id: String,
    pub timestamp: i64,
    pub tags: Vec<String>,
    pub from: String,
    pub to: String,
    pub cc: String,
    pub subject: String,
    pub body: Vec<Value>,
}

impl Message {
    pub fn has(&self, tag: &str) -> bool {
        self.tags.iter().any(|t| t == tag)
    }
}

/// Makes notmuch forget mail whose files are gone (a draft sent or discarded): until it does,
/// `notmuch show` fails on the whole thread. No hooks: deck-mail's sync runs them.
pub fn forget_gone() -> Result<()> {
    notmuch(&["new", "--quiet", "--no-hooks"]).map(|_| ())
}

/// Every message of a thread, oldest first. Not in thread order: where two replies answer one
/// message, the whole of the first branch would come before the second's older mail.
pub fn show_thread(thread: &str) -> Result<Vec<Message>> {
    let args = [
        "show",
        "--format=json",
        "--include-html",
        "--exclude=false",
        "--entire-thread=true",
        &format!("thread:{thread}"),
    ];
    let out = match notmuch(&args) {
        Err(e) if e.to_string().contains("Error opening") => {
            forget_gone()?;
            notmuch(&args)?
        }
        r => r?,
    };
    parse_show(&out)
}

/// How deep `notmuch show`'s JSON may nest: a chain of 500 replies, each to the one before, or
/// as many MIME parts inside one another.
const MAX_DEPTH: usize = 1024;

/// How deep the arrays and objects of a JSON text nest, brackets inside strings not counted.
fn depth(json: &[u8]) -> usize {
    let (mut now, mut max) = (0usize, 0);
    let (mut string, mut escaped) = (false, false);
    for &b in json {
        if string {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => string = false,
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => string = true,
            b'[' | b'{' => {
                now += 1;
                max = max.max(now);
            }
            b']' | b'}' => now = now.saturating_sub(1),
            _ => {}
        }
    }
    max
}

fn parse_show(out: &[u8]) -> Result<Vec<Message>> {
    // Each reply nests two levels deeper: a long back-and-forth (70 messages) goes past
    // serde_json's limit of 128. Reading still takes stack for every level, so there is a
    // limit, a far one: past it the thread isn't shown, with a message saying so.
    if depth(out) > MAX_DEPTH {
        bail!("this conversation nests deeper than deck mail view reads ({MAX_DEPTH} levels)");
    }
    let mut de = serde_json::Deserializer::from_slice(out);
    de.disable_recursion_limit();
    let v = Value::deserialize(&mut de).context("reading notmuch show")?;
    let mut msgs = vec![];
    // [thread] → thread: [node] → node: [message, [node]]
    for t in v.as_array().into_iter().flatten() {
        for node in t.as_array().into_iter().flatten() {
            walk(node, &mut msgs);
        }
    }
    msgs.sort_by_key(|m| m.timestamp);
    Ok(msgs)
}

fn walk(node: &Value, out: &mut Vec<Message>) {
    let Some(pair) = node.as_array() else { return };
    if let Some(m) = pair.first().filter(|m| m.is_object()) {
        let h = &m["headers"];
        let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
        out.push(Message {
            id: m["id"].as_str().unwrap_or_default().to_string(),
            timestamp: m["timestamp"].as_i64().unwrap_or_default(),
            tags: m["tags"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t.as_str().map(str::to_string))
                .collect(),
            from: s("From"),
            to: s("To"),
            cc: s("Cc"),
            subject: s("Subject"),
            body: m["body"].as_array().cloned().unwrap_or_default(),
        });
    }
    for child in pair.get(1).and_then(Value::as_array).into_iter().flatten() {
        walk(child, out);
    }
}

/// The decoded bytes of one part of a message, an attachment.
pub fn part(id: &str, part: u64) -> Result<Vec<u8>> {
    notmuch(&[
        "show",
        "--format=raw",
        &format!("--part={part}"),
        &format!("id:{}", quote(id)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_reply_chain() {
        // 100 messages, each a reply to the one before: [[[msg, [[msg, [...]]]]]]
        let msg = |n: usize| {
            format!(r#"{{"id":"m{n}","timestamp":{n},"tags":[],"headers":{{"Subject":"Top"}},"body":[]}}"#)
        };
        let mut node = format!("[{}, []]", msg(99));
        for n in (0..99).rev() {
            node = format!("[{}, [{node}]]", msg(n));
        }
        let msgs = parse_show(format!("[[{node}]]").as_bytes()).unwrap();
        assert_eq!(msgs.len(), 100);
        assert_eq!(msgs[99].id, "m99");
    }

    #[test]
    fn nesting_has_a_limit() {
        assert_eq!(depth(br#"[{"a": "[[[\"[", "b": [1, {}]}]"#), 4);
        // Parts inside parts, as deep as is read: on a test's small stack, with room to spare.
        let body = |n: usize| format!("{}{}", r#"{"content":["#.repeat(n), "]}".repeat(n));
        let show = |n: usize| {
            format!(
                r#"[[[{{"id":"m","timestamp":1,"tags":[],"headers":{{}},"body":[{}]}}, []]]]"#,
                body(n)
            )
        };
        let at = (MAX_DEPTH - 5) / 2;
        assert_eq!(depth(show(at).as_bytes()), MAX_DEPTH - 1);
        assert_eq!(parse_show(show(at).as_bytes()).unwrap().len(), 1);
        // Deeper, it is refused and not read.
        let err = parse_show(show(200_000).as_bytes()).unwrap_err();
        assert!(err.to_string().contains("nests deeper"), "{err}");
    }
}
