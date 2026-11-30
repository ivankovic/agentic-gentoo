//! The family archive, through deck-mail: what became of each PDF in mail, and the
//! choice of where one goes. the view only chooses; deck-mail's sync does the sending.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::process::{Command, Stdio};

/// The tag that asks deck-mail for the mail itself in the archive, as a PDF.
pub const MAIL_PDF: &str = "mail-pdf";

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    /// In the archive already.
    Sent,
    /// Chosen; the next sync sends it.
    Chosen,
    #[serde(rename = "left out")]
    LeftOut,
    /// No one has decided on it yet.
    Waiting,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Pdf {
    pub message: String,
    #[serde(default)]
    pub file: String,
    /// The mail itself, as a PDF (`deck-mail mail`), not one of its attachments.
    #[serde(default)]
    pub mail: bool,
    pub sha256: String,
    pub state: State,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    /// Where it is in the archive, once sent.
    #[serde(default)]
    pub r#where: Option<String>,
    /// What the sender and file name rules make of it: a guess to confirm. ("-", "-") is "leave
    /// it out".
    pub suggested: Option<(String, String)>,
}

impl Pdf {
    /// The choice it has now, to put back on undo.
    pub fn choice(&self) -> Choice {
        match (&self.state, &self.category, &self.name) {
            (State::Chosen, Some(c), Some(n)) => Choice::To(c.clone(), n.clone()),
            (State::LeftOut, ..) => Choice::Out,
            _ => Choice::Forget,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Choice {
    To(String, String),
    Out,
    /// Undecided again: it waits.
    Forget,
}

#[derive(Deserialize)]
struct Pdfs {
    categories: Vec<String>,
    pdfs: Vec<Pdf>,
}

pub fn deck_mail(args: &[&str]) -> Result<Vec<u8>> {
    // This very program: the view and the archive are one deck-mail.
    let me = std::env::current_exe().unwrap_or_else(|_| "deck-mail".into());
    let out = Command::new(me)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("running deck-mail")?;
    if !out.status.success() {
        bail!(
            "{}",
            String::from_utf8_lossy(&out.stderr)
                .trim()
                .trim_start_matches("deck-mail: ")
        );
    }
    Ok(out.stdout)
}

/// The archive's categories, and the PDFs of these messages.
pub fn pdfs(msgs: &[String]) -> Result<(Vec<String>, Vec<Pdf>)> {
    let mut args = vec!["pdfs"];
    args.extend(msgs.iter().map(String::as_str));
    let p: Pdfs = serde_json::from_slice(&deck_mail(&args)?).context("reading deck-mail pdfs")?;
    Ok((p.categories, p.pdfs))
}

/// The mail itself goes to the archive too, as a PDF: deck-mail makes it now (a second or so)
/// and it waits like any PDF. The archive's categories, and that PDF.
pub fn mail(id: &str) -> Result<(Vec<String>, Pdf)> {
    let p: Pdfs =
        serde_json::from_slice(&deck_mail(&["mail", "--", id])?).context("reading deck-mail mail")?;
    let pdf = p
        .pdfs
        .into_iter()
        .find(|p| p.mail)
        .context("deck-mail made no PDF of the mail")?;
    Ok((p.categories, pdf))
}

/// Not the mail itself after all: back to how it was before `mail`.
pub fn forget_mail(id: &str) -> Result<()> {
    deck_mail(&["mail", "--forget", "--", id]).map(|_| ())
}

pub fn choose(sha: &str, choice: &Choice) -> Result<()> {
    match choice {
        Choice::To(c, n) => deck_mail(&["file", sha, c, n]),
        Choice::Out => deck_mail(&["file", sha, "-"]),
        Choice::Forget => deck_mail(&["file", sha, "--forget"]),
    }
    .map(|_| ())
}

pub fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// An attachment deck-mail would look at as a PDF.
pub fn is_pdf(name: &str, ctype: &str) -> bool {
    ctype == "application/pdf" || name.to_ascii_lowercase().ends_with(".pdf")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_deck_mail() {
        let p: Pdfs = serde_json::from_str(
            r#"{"categories": ["Računi"], "pdfs": [
              {"message": "a@b", "file": "x.pdf", "sha256": "ab", "state": "waiting",
               "suggested": ["Računi", "HEP - račun"]},
              {"message": "a@b", "file": "y.pdf", "sha256": "cd", "state": "left out", "suggested": null},
              {"message": "a@b", "file": "Receipt.pdf", "mail": true, "sha256": "aa", "state": "waiting",
               "suggested": null},
              {"message": "a@b", "file": "z.pdf", "sha256": "ef", "state": "sent",
               "where": "2026/10/17-Racuni.pdf", "suggested": null}]}"#,
        )
        .unwrap();
        assert_eq!(p.pdfs[0].state, State::Waiting);
        assert_eq!(p.pdfs[0].suggested, Some(("Računi".into(), "HEP - račun".into())));
        assert_eq!(p.pdfs[1].choice(), Choice::Out);
        assert!(!p.pdfs[0].mail && p.pdfs[2].mail);
        assert_eq!(p.pdfs[2].file, "Receipt.pdf");
        assert_eq!(p.pdfs[3].r#where.as_deref(), Some("2026/10/17-Racuni.pdf"));
        assert_eq!(sha256(b"abc").len(), 64);
    }
}
