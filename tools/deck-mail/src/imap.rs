//! Gmail over IMAP, as far as deck-mail talks to it: log in, list the folders, select one, find
//! messages by UID search, and STORE or MOVE them by UID. A small client over TLS (rustls), for
//! the few commands push and config use; `Gmail` is what push sees, so the tests can be Gmail.

use anyhow::{Context, Result, bail};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

/// What push asks of Gmail. `Err` is the connection (nothing more can be done on it);
/// `Ok(Err(why))` is Gmail refusing this one thing (NO, BAD).
pub trait Gmail {
    /// Selects a folder (its name as Gmail gives it); its UIDVALIDITY, when Gmail says.
    fn select(&mut self, folder: &str) -> Result<Result<Option<u32>, String>>;
    /// UID SEARCH with these criteria (as IMAP words, already quoted).
    fn search(&mut self, criteria: &str) -> Result<Result<Vec<u32>, String>>;
    /// A UID command (STORE, MOVE) on these UIDs, with its arguments.
    fn uid(&mut self, command: &str, uids: &str, args: &str) -> Result<Result<(), String>>;
    fn close(&mut self) -> Result<()>;
    fn logout(&mut self) -> Result<()>;
}

/// An IMAP quoted string (backslash and quote escaped).
pub fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

pub struct Imap {
    tls: rustls::StreamOwned<rustls::ClientConnection, TcpStream>,
    buf: Vec<u8>,
    tag: u32,
}

impl Imap {
    pub fn connect(host: &str) -> Result<Imap> {
        let tcp = TcpStream::connect((host, 993)).with_context(|| format!("connecting to {host}"))?;
        tcp.set_read_timeout(Some(Duration::from_secs(60)))?;
        tcp.set_write_timeout(Some(Duration::from_secs(60)))?;
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config =
            rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()?
                .with_root_certificates(roots)
                .with_no_client_auth();
        let name = rustls::pki_types::ServerName::try_from(host.to_string())?;
        let conn = rustls::ClientConnection::new(Arc::new(config), name)?;
        let mut imap = Imap {
            tls: rustls::StreamOwned::new(conn, tcp),
            buf: vec![],
            tag: 0,
        };
        let greeting = imap.line()?;
        if !greeting.starts_with("* OK") {
            bail!("{host} didn't greet: {greeting}");
        }
        Ok(imap)
    }

    /// One response line, a literal's bytes ({n}) taken in with it.
    fn line(&mut self) -> Result<String> {
        let mut out = vec![];
        loop {
            let at = loop {
                if let Some(i) = self.buf.windows(2).position(|w| w == b"\r\n") {
                    break i;
                }
                let mut chunk = [0u8; 8192];
                let n = self.tls.read(&mut chunk).context("reading from Gmail")?;
                if n == 0 {
                    bail!("Gmail closed the connection");
                }
                self.buf.extend_from_slice(&chunk[..n]);
            };
            let line: Vec<u8> = self.buf.drain(..at + 2).take(at).collect();
            out.extend_from_slice(&line);
            // A literal: {n} at the end, then n bytes, then the line goes on.
            let literal = std::str::from_utf8(&line)
                .ok()
                .and_then(|l| l.strip_suffix('}'))
                .and_then(|l| l.rsplit_once('{'))
                .and_then(|(_, n)| n.parse::<usize>().ok());
            let Some(n) = literal else { break };
            while self.buf.len() < n {
                let mut chunk = [0u8; 8192];
                let got = self.tls.read(&mut chunk).context("reading from Gmail")?;
                if got == 0 {
                    bail!("Gmail closed the connection");
                }
                self.buf.extend_from_slice(&chunk[..got]);
            }
            out.extend(self.buf.drain(..n));
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// A command: its untagged lines, and Ok(text) for OK, Err(text) for NO and BAD.
    fn command(&mut self, text: &str) -> Result<(Vec<String>, Result<String, String>)> {
        self.tag += 1;
        let tag = format!("a{}", self.tag);
        self.tls
            .write_all(format!("{tag} {text}\r\n").as_bytes())
            .context("writing to Gmail")?;
        self.tls.flush()?;
        let mut untagged = vec![];
        loop {
            let line = self.line()?;
            if let Some(rest) = line.strip_prefix(&format!("{tag} ")) {
                let (status, text) = rest.split_once(' ').unwrap_or((rest, ""));
                return Ok((
                    untagged,
                    if status == "OK" {
                        Ok(text.into())
                    } else {
                        Err(format!("{status} {text}"))
                    },
                ));
            }
            if line.starts_with("* BYE") && !text.starts_with("LOGOUT") {
                bail!("Gmail ended the connection: {line}");
            }
            untagged.push(line);
        }
    }

    /// Logs in, both quoted: plain ASCII only, as Python's imaplib had it (app passwords are).
    pub fn login(&mut self, user: &str, password: &str) -> Result<()> {
        let plain = |s: &str| s.bytes().all(|b| (0x20..0x7f).contains(&b));
        if !plain(password) || !plain(user) {
            bail!("an account or password that isn't plain ASCII isn't supported");
        }
        let (_, status) = self.command(&format!("LOGIN {} {}", quote(user), quote(password)))?;
        status
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("Gmail refused the login: {e}"))
    }

    /// Gmail's folder names by special-use flag (\All, \Trash, \Junk…), in the account's language.
    pub fn special(&mut self) -> Result<Vec<(String, String)>> {
        let (lines, status) = self.command("LIST \"\" \"*\"")?;
        status.map_err(|e| anyhow::anyhow!("LIST: {e}"))?;
        Ok(lines.iter().filter_map(|l| parse_list(l)).collect())
    }
}

/// A LIST line's flags and name: `* LIST (\HasNoChildren \All) "/" "[Gmail]/All Mail"`. One
/// (flag, name) pair for each flag.
pub fn parse_list(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("* LIST ")?;
    let flags = &rest[rest.find('(')? + 1..rest.find(')')?];
    let name = rest
        .rsplit_once(" \"/\" ")?
        .1
        .trim_matches('"')
        .replace("\\\"", "\"")
        .replace("\\\\", "\\");
    let flag = flags
        .split_whitespace()
        .find(|f| matches!(*f, "\\All" | "\\Trash" | "\\Junk" | "\\Sent" | "\\Drafts"))?;
    Some((flag.to_string(), name))
}

impl Gmail for Imap {
    fn select(&mut self, folder: &str) -> Result<Result<Option<u32>, String>> {
        let (lines, status) = self.command(&format!("SELECT {}", quote(folder)))?;
        Ok(status.map(|_| {
            lines.iter().find_map(|l| {
                let at = l.find("[UIDVALIDITY ")?;
                l[at + 13..].split(']').next()?.trim().parse().ok()
            })
        }))
    }

    fn search(&mut self, criteria: &str) -> Result<Result<Vec<u32>, String>> {
        let (lines, status) = self.command(&format!("UID SEARCH {criteria}"))?;
        Ok(status.map(|_| {
            lines
                .iter()
                .filter_map(|l| l.strip_prefix("* SEARCH"))
                .flat_map(|l| {
                    l.split_whitespace()
                        .filter_map(|n| n.parse().ok())
                        .collect::<Vec<u32>>()
                })
                .collect()
        }))
    }

    fn uid(&mut self, command: &str, uids: &str, args: &str) -> Result<Result<(), String>> {
        let (_, status) = self.command(&format!("UID {command} {uids} {args}"))?;
        Ok(status.map(|_| ()))
    }

    fn close(&mut self) -> Result<()> {
        self.command("CLOSE").map(|_| ())
    }

    fn logout(&mut self) -> Result<()> {
        self.command("LOGOUT").map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_lines() {
        assert_eq!(
            parse_list(r#"* LIST (\HasNoChildren \All) "/" "[Gmail]/All Mail""#),
            Some(("\\All".into(), "[Gmail]/All Mail".into()))
        );
        assert_eq!(
            parse_list(r#"* LIST (\HasNoChildren \Trash) "/" "[Gmail]/Bin""#),
            Some(("\\Trash".into(), "[Gmail]/Bin".into()))
        );
        assert_eq!(parse_list(r#"* LIST (\HasNoChildren) "/" "INBOX""#), None);
        assert_eq!(quote(r#"a "b" \c"#), r#""a \"b\" \\c""#);
    }
}
