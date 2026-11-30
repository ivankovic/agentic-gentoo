//! A message file read for the archive: its date, sender and subject, its PDFs, and what the
//! PDF of the mail itself is made from (its body, its pictures, its attachments' names).

use crate::names::safe;
use anyhow::{Context, Result};
use chrono::{DateTime, Local, TimeZone};
use mailparse::{DispositionType, MailHeaderMap, ParsedMail};
use std::path::Path;

pub struct Pdf {
    pub file: String,
    pub data: Vec<u8>,
    /// The mail itself, as a PDF (`mail ID`), not an attachment.
    pub itself: bool,
}

pub struct Mail {
    pub date: DateTime<Local>,
    /// The sender's name, or their domain: short, for a file name.
    pub sender: String,
    /// "Name <address>", for the rules and for showing.
    pub from: String,
    pub subject: String,
    pub pdfs: Vec<Pdf>,
}

/// A value's encoded words (=?utf-8?Q?…?=) decoded, as Python's email does: also where one
/// touches the text around it, which mailers do in file names. Whitespace between two encoded
/// words goes.
pub fn decoded(s: &str) -> String {
    if !s.contains("=?") {
        return s.to_string();
    }
    let word = fancy_regex::Regex::new(r"=\?([^?\s]+)\?([QqBb])\?([^?\s]*)\?=").expect("a fixed regex");
    let (mut out, mut last, mut after_word) = (String::new(), 0, false);
    for c in word.captures_iter(s).flatten() {
        let m = c.get(0).expect("the match");
        let between = &s[last..m.start()];
        if !(after_word && between.trim().is_empty()) {
            out.push_str(between);
        }
        let text = c[3].as_bytes();
        let data = if c[2].eq_ignore_ascii_case("b") {
            base64_lenient(text)
        } else {
            let mut d = vec![];
            let mut i = 0;
            while i < text.len() {
                let hex = text.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok());
                match (text[i], hex.and_then(|h| u8::from_str_radix(h, 16).ok())) {
                    (b'_', _) => d.push(b' '),
                    (b'=', Some(v)) => {
                        d.push(v);
                        i += 2;
                    }
                    (b, _) => d.push(b),
                }
                i += 1;
            }
            d
        };
        let label = c[1].split('*').next().unwrap_or("utf-8");
        let text = match charset::Charset::for_label(label.as_bytes()) {
            Some(cs) => cs.decode_without_bom_handling(&data).0.into_owned(),
            None => String::from_utf8_lossy(&data).into_owned(),
        };
        out.push_str(&text);
        last = m.end();
        after_word = true;
    }
    out.push_str(&s[last..]);
    out
}

pub fn filename(part: &ParsedMail) -> Option<String> {
    let d = part.get_content_disposition();
    d.params
        .get("filename")
        .or(part.ctype.params.get("name"))
        .map(|f| decoded(f))
        .filter(|f| !f.is_empty())
}

/// A part's bytes, its transfer encoding undone. Base64 as Python reads it: anything not of its
/// alphabet skipped (mail with a space at the start of each line exists), so the same PDF has
/// the same sha256 as before.
pub fn bytes(part: &ParsedMail) -> Vec<u8> {
    match part.get_body_encoded() {
        mailparse::body::Body::Base64(b) => base64_lenient(b.get_raw()),
        _ => part.get_body_raw().unwrap_or_default(),
    }
}

pub fn base64_lenient(data: &[u8]) -> Vec<u8> {
    let value = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let (mut out, mut acc, mut bits) = (Vec::with_capacity(data.len() * 3 / 4), 0u32, 0);
    for &c in data {
        if c == b'=' {
            break;
        }
        let Some(v) = value(c) else { continue };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

pub fn is_attachment(part: &ParsedMail) -> bool {
    part.get_content_disposition().disposition == DispositionType::Attachment || filename(part).is_some()
}

/// The leaves of a message: every part that isn't itself a container.
pub fn leaves<'a>(m: &'a ParsedMail<'a>, out: &mut Vec<&'a ParsedMail<'a>>) {
    if m.subparts.is_empty() {
        out.push(m);
    } else {
        for p in &m.subparts {
            leaves(p, out);
        }
    }
}

pub fn date(m: &ParsedMail, path: &Path) -> DateTime<Local> {
    m.headers
        .get_first_value("Date")
        .and_then(|d| mailparse::dateparse(&d).ok())
        .and_then(|t| Local.timestamp_opt(t, 0).single())
        .unwrap_or_else(|| {
            let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
            mtime.map_or_else(Local::now, DateTime::<Local>::from)
        })
}

/// The first sender: (name, address).
pub fn from(m: &ParsedMail) -> (String, String) {
    let Some(header) = m.headers.get_first_header("From") else {
        return (String::new(), String::new());
    };
    match mailparse::addrparse_header(header)
        .ok()
        .and_then(|l| l.into_inner().into_iter().next())
    {
        Some(mailparse::MailAddr::Single(s)) => (s.display_name.unwrap_or_default(), s.addr),
        Some(mailparse::MailAddr::Group(g)) => g
            .addrs
            .into_iter()
            .next()
            .map_or((String::new(), String::new()), |s| {
                (s.display_name.unwrap_or_default(), s.addr)
            }),
        None => (String::new(), header.get_value()),
    }
}

/// The message's date, sender, subject and PDFs. `whole`, its id: the mail itself as a PDF
/// comes first, named after its subject (`mail ID` asked for it).
pub fn read(path: &Path, whole: Option<&str>) -> Result<Mail> {
    let raw = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let m = mailparse::parse_mail(&raw).with_context(|| format!("parsing {}", path.display()))?;
    let (name, addr) = from(&m);
    let sender = if name.is_empty() {
        let domain = addr.rsplit('@').next().unwrap_or("");
        domain
            .strip_prefix("email.")
            .or(domain.strip_prefix("mail."))
            .unwrap_or(domain)
            .to_string()
    } else {
        name.clone()
    };
    // "unnamed" for no subject, as the Python deck-mail had it: the names it chose stay.
    let subject = safe(&m.headers.get_first_value("Subject").unwrap_or_default(), 80);
    let mut pdfs = vec![];
    if let Some(mid) = whole {
        let file = safe(&subject, 70) + ".pdf";
        pdfs.push(Pdf {
            file,
            data: crate::render::rendering(mid, path)?,
            itself: true,
        });
    }
    let mut parts = vec![];
    leaves(&m, &mut parts);
    for part in parts {
        let fname = filename(part).unwrap_or_default();
        if part.ctype.mimetype == "application/pdf" || fname.to_lowercase().ends_with(".pdf") {
            let data = bytes(part);
            if data.starts_with(b"%PDF") {
                let stem = fname
                    .strip_suffix(".pdf")
                    .or(fname.strip_suffix(".PDF"))
                    .unwrap_or(&fname);
                let stem = if stem.is_empty() { "attachment" } else { stem };
                pdfs.push(Pdf {
                    file: safe(stem, 80) + ".pdf",
                    data,
                    itself: false,
                });
            }
        }
    }
    Ok(Mail {
        date: date(&m, path),
        sender: safe(&sender, 40),
        from: format!("{name} <{addr}>"),
        subject,
        pdfs,
    })
}

#[cfg(test)]
pub const SAMPLE: &[u8] = b"From: Shop <billing@example.org>\r
To: You <you@example.org>\r
Date: Fri, 27 Nov 2026 20:06:00 +0100\r
Subject: =?utf-8?q?Your_r=C3=A9ceipt?=\r
Message-ID: <r1@example.org>\r
MIME-Version: 1.0\r
Content-Type: multipart/mixed; boundary=\"b\"\r
\r
--b\r
Content-Type: multipart/related; boundary=\"r\"\r
\r
--r\r
Content-Type: text/html; charset=utf-8\r
\r
<html><body><p>Paid: 12 CHF</p><img src=\"cid:logo@x\">\r
<img src=\"file:///etc/hostname\"><img src=\"https://tracker.example.org/open.gif\"></body></html>\r
--r\r
Content-Type: image/png\r
Content-ID: <logo@x>\r
Content-Transfer-Encoding: base64\r
\r
iVBORw0KGgo=\r
--r--\r
--b\r
Content-Type: application/pdf\r
Content-Disposition: attachment; filename=\"invoice-7.pdf\"\r
\r
%PDF-1.4 the invoice\r
--b--\r
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_the_archive_needs() {
        let dir = std::env::temp_dir().join(format!("deck-mail-mail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("m.eml");
        std::fs::write(&path, SAMPLE).unwrap();
        let m = read(&path, None).unwrap();
        assert_eq!(m.subject, "Your réceipt");
        assert_eq!(
            (m.sender.as_str(), m.from.as_str()),
            ("Shop", "Shop <billing@example.org>")
        );
        assert_eq!(m.date.timestamp(), 1795806360);
        assert_eq!(m.pdfs.len(), 1);
        assert_eq!(m.pdfs[0].file, "invoice-7.pdf");
        assert!(m.pdfs[0].data.starts_with(b"%PDF-1.4 the invoice"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn base64_as_python_reads_it() {
        assert_eq!(base64_lenient(b"JVBE\r\n Ri0x"), b"%PDF-1");
        assert_eq!(base64_lenient(b"Zm9v\nYg=="), b"foob");
        assert_eq!(base64_lenient(b""), b"");
    }

    #[test]
    fn encoded_words() {
        assert_eq!(decoded("=?utf-8?q?ra=C4=8Dun.pdf?="), "račun.pdf");
        assert_eq!(decoded("plain.pdf"), "plain.pdf");
        assert_eq!(
            decoded("MARKO =?utf-8?Q?IVANKOVIC=CC=81_?=potvrda.pdf"),
            "MARKO IVANKOVIC\u{301} potvrda.pdf"
        );
        assert_eq!(
            decoded("=?iso-8859-2?q?ra=E8un?= =?utf-8?b?LnBkZg==?="),
            "račun.pdf"
        );
    }
}
