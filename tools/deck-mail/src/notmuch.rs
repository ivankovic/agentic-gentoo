//! notmuch, through its command: the messages a search finds, their files, their tags.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn run(args: &[&str]) -> Result<Vec<u8>> {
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

/// A message id as a notmuch query term: quoted unless it's plain. A bare Message-ID is a query
/// of its own, which the sender picks (`<*>` would be every mail).
pub fn id_term(mid: &str) -> String {
    let plain = !mid.is_empty() && !mid.chars().any(|c| c.is_whitespace() || "\"()".contains(c));
    if plain {
        format!("id:{mid}")
    } else {
        format!("id:\"{}\"", mid.replace('"', "\"\""))
    }
}

/// The ids of the messages a query finds (deleted and spam too: --exclude=false).
pub fn messages(query: &str) -> Result<Vec<String>> {
    let out = run(&["search", "--exclude=false", "--output=messages", query])?;
    Ok(String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|l| l.strip_prefix("id:"))
        .map(String::from)
        .collect())
}

/// A message's files (the same mail in two folders is two).
pub fn files(mid: &str) -> Result<Vec<PathBuf>> {
    let out = run(&["search", "--exclude=false", "--output=files", &id_term(mid)])?;
    Ok(String::from_utf8_lossy(&out)
        .lines()
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect())
}

/// One message as `notmuch show` sees it, without its body.
#[derive(Clone, Debug)]
pub struct Shown {
    pub id: String,
    pub files: Vec<PathBuf>,
    pub tags: Vec<String>,
    /// Its headers as notmuch gives them (From, Subject…).
    pub headers: serde_json::Map<String, Value>,
}

impl Shown {
    pub fn has(&self, tag: &str) -> bool {
        self.tags.iter().any(|t| t == tag)
    }
}

/// The messages a query matches, with their files and tags.
pub fn show(query: &str) -> Result<Vec<Shown>> {
    let out = run(&[
        "show",
        "--format=json",
        "--body=false",
        "--entire-thread=false",
        "--exclude=false",
        query,
    ])?;
    let v: Value = serde_json::from_slice(&out).context("reading notmuch show")?;
    let mut found = vec![];
    fn walk(v: &Value, out: &mut Vec<Shown>) {
        match v {
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            Value::Object(o) if o.contains_key("id") && o.get("match") != Some(&Value::Bool(false)) => {
                let files = match &o["filename"] {
                    Value::Array(a) => a.iter().filter_map(Value::as_str).map(PathBuf::from).collect(),
                    Value::String(s) => vec![PathBuf::from(s)],
                    _ => vec![],
                };
                let tags = o["tags"].as_array().map_or(vec![], |a| {
                    a.iter().filter_map(Value::as_str).map(String::from).collect()
                });
                let headers = o
                    .get("headers")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                out.push(Shown {
                    id: o["id"].as_str().unwrap_or("").into(),
                    files,
                    tags,
                    headers,
                });
            }
            _ => {}
        }
    }
    walk(&v, &mut found);
    Ok(found)
}

/// `notmuch tag --batch`: lines of `+tag -tag -- query`.
pub fn tag_batch(lines: &[String]) -> Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    let mut child = Command::new("notmuch")
        .args(["tag", "--batch"])
        .stdin(Stdio::piped())
        .spawn()
        .context("running notmuch tag")?;
    child
        .stdin
        .take()
        .context("notmuch's input")?
        .write_all((lines.join("\n") + "\n").as_bytes())?;
    if !child.wait()?.success() {
        bail!("notmuch tag failed");
    }
    Ok(())
}

pub fn tag(changes: &[&str], mids: &[String]) -> Result<()> {
    let mut args = vec!["tag"];
    args.extend(changes);
    args.push("--");
    let terms: Vec<String> = mids.iter().map(|m| id_term(m)).collect();
    args.extend(terms.iter().map(String::as_str));
    run(&args).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_terms() {
        assert_eq!(id_term("abc@example.org"), "id:abc@example.org");
        assert_eq!(id_term("a b\"c"), "id:\"a b\"\"c\"");
        assert_eq!(id_term("-x@y"), "id:-x@y");
    }
}
