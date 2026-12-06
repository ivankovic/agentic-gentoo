//! deck-documents: the family archive and the scanner, in one TUI.
//!
//! The archive is a folder of PDFs filed as deck-mail files a mail's PDFs
//! (`{year}/{month}/{day}-{category}-{name}.pdf`, 00 for a day or month not known), with deck-mail's
//! categories and name style (`deck-mail naming`); files-sync keeps it with the file server. The
//! scanner is a network one, over eSCL (AirPrint scanning: HTTP or HTTPS, no SANE, no driver), page by page
//! from the glass. Each page is read by Tesseract as it comes in, so the PDF is searchable and the
//! dates it mentions are offered; MuPDF joins the pages and writes the title and date into the PDF.
//! Nothing in the archive is ever overwritten (a name taken gets -2, -3…), and nothing is deleted.
//!
//!   deck-documents          the documents, newest first: o opens, e renames, c re-categorises,
//!                           d re-dates (to that month's folder), u undoes, / filters, s scans
//!   deck-documents scan     straight to scanning a new one
//!   deck-documents check    the scanner: is it there, and what it can do
//!
//! ~/.config/deck-documents, on deck only (the first run writes an example):
//!
//!   archive  ~/Files/Archive              # the archive's folder (required)
//!   scanner  https://192.0.2.10/eSCL      # the printer's eSCL address
//!   scanner-cert sha256:…                 # its certificate, pinned: `check` writes it the first
//!                                         # time; another certificate is refused after that
//!   ocr      hrv+deu+eng                  # Tesseract's languages; - for none

mod archive;
mod dates;
mod escl;
mod http;
mod pdf;
mod ui;

use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use std::time::Duration;

const EXAMPLE: &str = "\
# deck-documents: where the archive is, and the scanner. On deck only, not in the repo.
archive  ~/Files/Archive              # the archive's folder
scanner  https://192.0.2.10/eSCL      # the printer's eSCL address: its IP is in its network settings
ocr      hrv+deu+eng                  # Tesseract's languages for reading scans; - for none
";

pub struct Config {
    pub archive: PathBuf,
    /// The eSCL address; empty when not set.
    pub scanner: String,
    /// The fingerprint of the scanner's certificate (https), once `check` has pinned it.
    pub scanner_cert: Option<String>,
    pub ocr: String,
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

pub fn config_path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map_or_else(|| home().join(".config"), PathBuf::from)
        .join("deck-documents")
}

impl Config {
    fn parse(text: &str) -> Config {
        let mut c = Config {
            archive: PathBuf::new(),
            scanner: String::new(),
            scanner_cert: None,
            ocr: "hrv+deu+eng".into(),
        };
        for line in text.lines() {
            let line = line.split(" #").next().unwrap_or("").trim();
            let Some((key, value)) = line.split_once(char::is_whitespace) else {
                continue;
            };
            let value = value.trim();
            match key {
                "archive" => {
                    c.archive = match value.strip_prefix("~/") {
                        Some(rest) => home().join(rest),
                        None => PathBuf::from(value),
                    }
                }
                // The example's address is no scanner.
                "scanner" if !value.contains("192.0.2.") => c.scanner = value.trim_end_matches('/').into(),
                "scanner-cert" if value.starts_with("sha256:") => c.scanner_cert = Some(value.into()),
                "ocr" => c.ocr = value.into(),
                _ => {}
            }
        }
        c
    }

    fn load() -> Result<Config> {
        let path = config_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::write(&path, EXAMPLE).with_context(|| format!("writing {}", path.display()))?;
                eprintln!(
                    "deck-documents: wrote an example {}: the scanner's address goes there",
                    path.display()
                );
                EXAMPLE.into()
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Config::parse(&text))
    }
}

fn check(conf: &mut Config) -> Result<()> {
    let there = if conf.archive.is_dir() {
        ""
    } else {
        "  (not there!)"
    };
    println!("archive: {}{there}", conf.archive.display());
    let ocr = if conf.ocr == "-" || pdf::which("tesseract") {
        ""
    } else {
        "  (tesseract isn't installed: scans won't be searchable)"
    };
    println!("ocr:     {}{ocr}", conf.ocr);
    if conf.scanner.is_empty() {
        bail!(
            "no scanner set: `scanner https://IP/eSCL` in {}",
            config_path().display()
        );
    }
    if conf.scanner.starts_with("https://") && conf.scanner_cert.is_none() {
        // The first time: the certificate it shows now is the one trusted from here on.
        let client = http::Client {
            pin: None,
            timeout: Duration::from_secs(10),
        };
        let fp = client
            .learn(&conf.scanner)
            .with_context(|| format!("the scanner doesn't answer at {}", conf.scanner))?;
        let path = config_path();
        let mut text = std::fs::read_to_string(&path).unwrap_or_default();
        if !text.ends_with('\n') && !text.is_empty() {
            text.push('\n');
        }
        text += &format!("scanner-cert {fp}   # the scanner's certificate, pinned by `check`\n");
        std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        println!(
            "pinned:  the scanner's certificate {fp}\n         (in {}; another one is refused from now on)",
            path.display()
        );
        conf.scanner_cert = Some(fp);
    }
    let s = escl::Scanner::new(&conf.scanner, conf.scanner_cert.clone(), Duration::from_secs(10));
    let caps = s.capabilities()?;
    println!("scanner: {} at {}, {}", caps.model, conf.scanner, s.status()?);
    println!("  sources:     {}", caps.sources.join(", "));
    let res: Vec<String> = caps.resolutions.iter().map(u32::to_string).collect();
    println!("  resolutions: {}", res.join(", "));
    println!("  colour:      {}", caps.color_modes.join(", "));
    println!("  formats:     {}", caps.formats.join(", "));
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut conf = Config::load()?;
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] | ["scan"] => {
            if !conf.archive.is_dir() {
                bail!(
                    "no archive folder {} (archive in {})",
                    conf.archive.display(),
                    config_path().display()
                );
            }
            let naming = archive::Naming::load().unwrap_or_else(|e| {
                eprintln!("deck-documents: {e:#}; deck-mail's defaults instead");
                archive::Naming::default()
            });
            ui::run(conf, naming, args.first().is_some_and(|a| a == "scan"))
        }
        ["check"] => check(&mut conf),
        _ => {
            eprintln!("deck-documents [scan | check]");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config() {
        let c = Config::parse("archive  /srv/a   # x\nscanner  http://198.51.100.5/eSCL/\nocr -\n");
        assert_eq!(c.archive, PathBuf::from("/srv/a"));
        assert_eq!(
            (c.scanner.as_str(), c.ocr.as_str()),
            ("http://198.51.100.5/eSCL", "-")
        );
        assert_eq!(Config::parse(EXAMPLE).scanner, "");
        assert!(Config::parse(EXAMPLE).archive.ends_with("Files/Archive"));
        assert_eq!(Config::parse("ocr -\n").archive, PathBuf::new());
    }
}
