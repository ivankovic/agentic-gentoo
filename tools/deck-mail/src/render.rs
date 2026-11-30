//! The mail itself as a PDF, as a mail program shows it: From, To, Cc, Date, Subject and the
//! attachments' names above its HTML (or its text). WeasyPrint lays it out (its command); the
//! pictures sent with the mail go in as data: URIs, and WeasyPrint may fetch nothing else, unless
//! `images remote` in the archive config lets it fetch those on the web (which tells the sender
//! the mail was opened). Never a file on this computer. MuPDF then writes its title, author and date.
//!
//! Made once and kept in the state folder (`mail/`), so it is the same bytes every time and goes
//! to the archive, like any PDF, by its sha256.

use crate::{archive, mail, paths};
use anyhow::{Context, Result, bail};
use mailparse::{MailHeaderMap, ParsedMail};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn rendered_path(mid: &str) -> PathBuf {
    let hash: String = Sha256::digest(mid.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    paths::state().join("mail").join(format!("{}.pdf", &hash[..32]))
}

/// The mail (its id, its file) as a PDF: made the first time, then the same file.
pub fn rendering(mid: &str, path: &Path) -> Result<Vec<u8>> {
    let out = rendered_path(mid);
    if !out.exists() {
        let data = render(path)?;
        paths::write(&out, &data, 0o600)?;
    }
    std::fs::read(&out).with_context(|| format!("reading {}", out.display()))
}

const PAGE: &str = "@page { size: A4; margin: 12mm 12mm 14mm; \
    @bottom-right { content: counter(page) \" / \" counter(pages); font: 8pt sans-serif; color: #666 } }";

pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn percent_decoded(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The part a mail program shows: its HTML, else its text (not an attachment).
fn body<'a>(leaves: &[&'a ParsedMail<'a>]) -> Option<&'a ParsedMail<'a>> {
    let shown = |t: &str| {
        leaves
            .iter()
            .copied()
            .find(|p| p.ctype.mimetype == t && !mail::is_attachment(p))
    };
    shown("text/html").or_else(|| shown("text/plain"))
}

/// The page WeasyPrint lays out: the headers' table, then the mail's own HTML (its cid:
/// pictures inlined), or its text.
pub fn page(m: &ParsedMail, path: &Path) -> String {
    let mut leaves = vec![];
    mail::leaves(m, &mut leaves);
    let date = mail::date(m, path);
    let attached: Vec<String> = leaves
        .iter()
        .filter(|p| mail::is_attachment(p))
        .map(|p| mail::filename(p).unwrap_or_else(|| p.ctype.mimetype.clone()))
        .collect();
    let mut rows: Vec<(&str, String)> = ["From", "To", "Cc"]
        .into_iter()
        .filter_map(|k| m.headers.get_first_value(k).map(|v| (k, v)))
        .collect();
    rows.push(("Date", date.format("%Y-%m-%d %H:%M").to_string()));
    rows.push((
        "Subject",
        m.headers.get_first_value("Subject").unwrap_or_default(),
    ));
    if !attached.is_empty() {
        rows.push(("Attached", attached.join(", ")));
    }
    let cell = "padding:1pt 8pt 1pt 0;vertical-align:top;border:none;background:none;color:#000";
    let mut head = format!(
        "<style>{PAGE}</style><div style=\"display:block;margin:0 0 12pt;padding:0 0 6pt;\
         border-bottom:1px solid #999;font:9pt sans-serif;color:#000;background:#fff;text-align:left\">\
         <table style=\"border-collapse:collapse;width:auto;margin:0\">"
    );
    for (k, v) in rows {
        head += &format!(
            "<tr><td style=\"{cell};font-weight:bold\">{k}</td><td style=\"{cell}\">{}</td></tr>",
            escape(&v)
        );
    }
    head += "</table></div>";
    let Some(b) = body(&leaves) else { return head };
    let text = b
        .get_body()
        .unwrap_or_else(|_| String::from_utf8_lossy(&b.get_body_raw().unwrap_or_default()).into());
    if b.ctype.mimetype != "text/html" {
        return format!(
            "{head}<pre style=\"white-space:pre-wrap;overflow-wrap:anywhere;font:9.5pt monospace\">{}</pre>",
            escape(&text)
        );
    }
    // The pictures sent with the mail, by Content-ID, as data: URIs.
    let cids: Vec<(String, String)> = leaves
        .iter()
        .filter_map(|p| {
            let id = p.headers.get_first_value("Content-ID")?;
            let data = mail::bytes(p);
            let id = id
                .trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_string();
            Some((id, format!("data:{};base64,{}", p.ctype.mimetype, base64(&data))))
        })
        .collect();
    let cid = fancy_regex::Regex::new(r#"(?i)cid:([^"'\s)>]+)"#).expect("a fixed regex");
    let html = cid.replace_all(&text, |c: &fancy_regex::Captures<str>| {
        let want = percent_decoded(&c[1]);
        let want = want.trim_start_matches('<').trim_end_matches('>');
        cids.iter()
            .find(|(id, _)| id == want)
            .map_or_else(|| c[0].to_string(), |(_, uri)| uri.clone())
    });
    let body_tag = fancy_regex::Regex::new(r"(?i)<body\b[^>]*>").expect("a fixed regex");
    let html = html.into_owned();
    match body_tag.find(html.as_str()).ok().flatten() {
        Some(at) => format!("{}{head}{}", &html[..at.end()], &html[at.end()..]),
        None => format!("{head}{html}"),
    }
}

/// mutool's script: the PDF's title, author and dates.
const INFO_JS: &str = r#"
var a = scriptArgs, doc = new PDFDocument(a[0]);
doc.setMetaData("info:Title", a[2]);
doc.setMetaData("info:Author", a[3]);
doc.setMetaData("info:Producer", "deck-mail (WeasyPrint)");
doc.setMetaData("info:CreationDate", a[4]);
doc.setMetaData("info:ModDate", a[4]);
doc.save(a[1], "garbage,compress");
"#;

/// The mail at `path` as a PDF.
pub fn render(path: &Path) -> Result<Vec<u8>> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let m = mailparse::parse_mail(&bytes).with_context(|| format!("parsing {}", path.display()))?;
    if !archive::which("weasyprint") {
        bail!("a mail as a PDF needs WeasyPrint (dev-python/weasyprint)");
    }
    let html = page(&m, path);
    let remote = archive::option("images").as_deref() == Some("remote");
    let tmp = tempdir()?;
    let laid = tmp.join("laid.pdf");
    let mut child = Command::new("weasyprint")
        .args([
            "-",
            &laid.to_string_lossy(),
            "-e",
            "utf-8",
            "-q",
            "-t",
            "15",
            "--allowed-protocols",
        ])
        .arg(if remote { "data,http,https" } else { "data" })
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running weasyprint (dev-python/weasyprint): a mail as a PDF needs it")?;
    child
        .stdin
        .take()
        .context("weasyprint's input")?
        .write_all(html.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() || !laid.exists() {
        let _ = std::fs::remove_dir_all(&tmp);
        bail!("weasyprint: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let date = mail::date(&m, path);
    let z = date.format("%z").to_string();
    let when = format!("D:{}{}'{}'", date.format("%Y%m%d%H%M%S"), &z[..3], &z[3..]);
    let script = tmp.join("info.js");
    std::fs::write(&script, INFO_JS)?;
    let done = tmp.join("mail.pdf");
    let info = Command::new("mutool")
        .arg("run")
        .arg(&script)
        .arg(&laid)
        .arg(&done)
        .arg(m.headers.get_first_value("Subject").unwrap_or_default())
        .arg(m.headers.get_first_value("From").unwrap_or_default())
        .arg(when)
        .stdin(Stdio::null())
        .output()
        .context("running mutool");
    let data = match info {
        Ok(o) if o.status.success() => std::fs::read(&done)?,
        other => {
            // Without its title and date: still the mail.
            let why = other.map_or_else(
                |e| format!("{e:#}"),
                |o| String::from_utf8_lossy(&o.stderr).trim().to_string(),
            );
            eprintln!("deck-mail: the mail's PDF has no title: mutool: {why}");
            std::fs::read(&laid)?
        }
    };
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(data)
}

fn tempdir() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = base.join(format!("deck-mail-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_inlines_the_mails_own_pictures_only() {
        let m = mailparse::parse_mail(crate::mail::SAMPLE).unwrap();
        let p = page(&m, Path::new("/nonexistent"));
        assert!(p.contains("<td style=\"padding:1pt 8pt 1pt 0;vertical-align:top;border:none;background:none;color:#000;font-weight:bold\">Subject</td>"));
        assert!(p.contains("Your réceipt"));
        assert!(p.contains("Attached</td><td"));
        assert!(p.contains("invoice-7.pdf"));
        assert!(p.contains("src=\"data:image/png;base64,iVBORw0KGgo=\""), "{p}");
        assert!(!p.contains("cid:"));
        // Left for WeasyPrint to refuse: only data: is allowed it.
        assert!(p.contains("file:///etc/hostname"));
        let body = p.find("<body>").unwrap();
        assert!(p[body..].starts_with("<body><style>@page"));
    }

    #[test]
    fn small_encoders() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(percent_decoded("a%40b%2"), "a@b%2");
        assert_eq!(
            escape("<a href=\"x\">&</a>"),
            "&lt;a href=&quot;x&quot;&gt;&amp;&lt;/a&gt;"
        );
    }

    #[test]
    fn renders_without_reading_files_here() {
        if !crate::archive::which("weasyprint") {
            return;
        }
        let dir = tempdir().unwrap();
        // A stylesheet on this computer that would write into the page, were it read.
        let css = dir.join("leak.css");
        std::fs::write(&css, "body::before { content: \"LEAKED\" }").unwrap();
        let sample = String::from_utf8_lossy(crate::mail::SAMPLE).replace(
            "<html><body>",
            &format!(
                "<html><head><link rel=\"stylesheet\" href=\"file://{}\"></head><body>",
                css.display()
            ),
        );
        let path = dir.join("m.eml");
        std::fs::write(&path, sample).unwrap();
        let pdf = render(&path).unwrap();
        assert!(pdf.starts_with(b"%PDF"));
        let out = dir.join("out.pdf");
        std::fs::write(&out, &pdf).unwrap();
        let text = Command::new("mutool")
            .args(["draw", "-q", "-F", "txt", "-o", "-"])
            .arg(&out)
            .and_then_output();
        assert!(text.contains("Paid: 12 CHF"), "{text}");
        assert!(
            !text.contains("LEAKED"),
            "a file here was read into the mail's PDF"
        );
        let info = Command::new("mutool")
            .arg("show")
            .arg(&out)
            .arg("trailer/Info")
            .and_then_output();
        assert!(info.contains("/CreationDate (D:202611"), "{info}");
        assert!(info.contains("/Title <FEFF"), "{info}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    trait Output {
        fn and_then_output(&mut self) -> String;
    }
    impl Output for Command {
        fn and_then_output(&mut self) -> String {
            String::from_utf8_lossy(&self.output().unwrap().stdout).into_owned()
        }
    }
}
