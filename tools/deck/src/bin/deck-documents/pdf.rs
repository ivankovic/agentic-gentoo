//! Scanned pages to a PDF: each page read by Tesseract as it comes in (its text under the
//! picture, so the PDF is searchable), then joined, titled and dated by MuPDF (`mutool run`).

use anyhow::{Context, Result, bail};
use chrono::NaiveDate;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// One page's PDF beside its image (page.jpg → page.pdf), and its text: Tesseract's, when it
/// is there and `langs` isn't "-"; else the picture alone (mutool, the JPEG as it is), no text.
pub fn page(image: &Path, langs: &str, dpi: u32) -> Result<String> {
    let base = image.with_extension("");
    let pdf = image.with_extension("pdf");
    if langs != "-" && !langs.is_empty() && which("tesseract") {
        let out = Command::new("tesseract")
            .arg(image)
            .arg(&base)
            .args(["-l", langs, "--dpi", &dpi.to_string(), "txt", "pdf"])
            .stdin(Stdio::null())
            .output()
            .context("running tesseract")?;
        if out.status.success() && pdf.exists() {
            return Ok(std::fs::read_to_string(image.with_extension("txt")).unwrap_or_default());
        }
    }
    run(Command::new("mutool")
        .arg("convert")
        .arg("-o")
        .arg(&pdf)
        .arg(image))?;
    Ok(String::new())
}

/// mutool's script: the pages' PDFs as one, with a title and a date (UTF-16 where it must be).
const MERGE_JS: &str = r#"
var a = scriptArgs, out = new PDFDocument();
for (var i = 3; i < a.length; i++) {
  var src = new PDFDocument(a[i]);
  for (var p = 0; p < src.countPages(); p++) out.graftPage(-1, src, p);
}
var info = out.newDictionary();
info.put("Title", out.newString(a[1]));
info.put("Producer", out.newString("deck-documents"));
if (a[2]) { info.put("CreationDate", out.newString(a[2])); info.put("ModDate", out.newString(a[2])); }
out.getTrailer().put("Info", out.addObject(info));
out.save(a[0], "garbage,compress");
"#;

/// The pages' PDFs as one at `out`, titled, and dated when the day is known.
pub fn merge(pages: &[PathBuf], out: &Path, title: &str, date: Option<NaiveDate>, tmp: &Path) -> Result<()> {
    let script = tmp.join("merge.js");
    std::fs::write(&script, MERGE_JS).context("writing mutool's script")?;
    let date = date
        .map(|d| d.format("D:%Y%m%d000000").to_string())
        .unwrap_or_default();
    run(Command::new("mutool")
        .arg("run")
        .arg(&script)
        .arg(out)
        .arg(title)
        .arg(date)
        .args(pages))
}

fn run(cmd: &mut Command) -> Result<()> {
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {cmd:?}"))?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

pub fn which(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(program).is_file()))
}

/// A PDF's first page as text (mutool), for the list's preview.
pub fn first_page_text(pdf: &Path) -> Vec<String> {
    Command::new("mutool")
        .args(["draw", "-q", "-F", "txt", "-o", "-"])
        .arg(pdf)
        .arg("1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small grey PNG, to stand in for a scanned page.
    fn png(path: &Path) {
        // A 2×2 8-bit greyscale image, zlib-stored (no compression), CRCs computed.
        fn crc(data: &[u8]) -> u32 {
            let mut c = 0xffff_ffffu32;
            for &b in data {
                c ^= b as u32;
                for _ in 0..8 {
                    c = if c & 1 != 0 {
                        0xedb8_8320 ^ (c >> 1)
                    } else {
                        c >> 1
                    };
                }
            }
            !c
        }
        fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
            out.extend((data.len() as u32).to_be_bytes());
            let mut body = kind.to_vec();
            body.extend(data);
            out.extend(&body);
            out.extend(crc(&body).to_be_bytes());
        }
        let raw = [0u8, 200, 200, 0, 200, 200];
        let mut z = vec![0x78, 0x01, 1, raw.len() as u8, 0, !(raw.len() as u8), 0xff];
        z.extend(raw);
        let adler = {
            let (mut a, mut b) = (1u32, 0u32);
            for &x in &raw {
                a = (a + x as u32) % 65521;
                b = (b + a) % 65521;
            }
            (b << 16) | a
        };
        z.extend(adler.to_be_bytes());
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        chunk(&mut out, b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 2, 8, 0, 0, 0, 0]);
        chunk(&mut out, b"IDAT", &z);
        chunk(&mut out, b"IEND", b"");
        std::fs::write(path, out).unwrap();
    }

    #[test]
    fn pages_to_one_titled_pdf() {
        if !which("mutool") {
            return;
        }
        let dir = std::env::temp_dir().join(format!("deck-documents-pdf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut pages = vec![];
        for i in 1..=2 {
            let img = dir.join(format!("page-{i}.png"));
            png(&img);
            assert_eq!(page(&img, "-", 300).unwrap(), "");
            pages.push(img.with_extension("pdf"));
        }
        let out = dir.join("doc.pdf");
        merge(
            &pages,
            &out,
            "Kuća - Vrt",
            NaiveDate::from_ymd_opt(2025, 3, 13),
            &dir,
        )
        .unwrap();
        let info = Command::new("mutool")
            .arg("show")
            .arg(&out)
            .arg("trailer/Info")
            .output()
            .unwrap();
        let info = String::from_utf8_lossy(&info.stdout);
        assert!(info.contains("/CreationDate (D:20250313000000)"), "{info}");
        assert!(info.contains("/Title <FEFF"), "{info}");
        let n = Command::new("mutool").arg("info").arg(&out).output().unwrap();
        assert!(String::from_utf8_lossy(&n.stdout).contains("Pages: 2"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
