//! The family archive: a folder of PDFs named as deck-mail names a mail's PDFs
//! (`{year}/{month}/{day}-{category}-{name}.pdf`), read back into their parts and made from them.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::Path;
use std::process::{Command, Stdio};
use unicode_normalization::UnicodeNormalization;

/// How the archive names a file: deck-mail's categories, layout and style (`deck-mail naming`).
#[derive(Deserialize, Clone, Debug)]
pub struct Naming {
    pub categories: Vec<String>,
    pub layout: String,
    pub style: String,
}

impl Default for Naming {
    /// deck-mail's own defaults, for when it can't be asked.
    fn default() -> Self {
        Naming {
            categories: [
                "Bills",
                "Home",
                "Family",
                "Health",
                "Finance",
                "Taxes",
                "Insurance",
                "Car",
                "Travel",
                "Work",
                "Education",
                "Documents",
            ]
            .map(String::from)
            .to_vec(),
            layout: "{year}/{month}/{day}-{category} - {name}".into(),
            style: "spaces".into(),
        }
    }
}

impl Naming {
    /// deck-mail's, so a scan is named as a mail's PDF is.
    pub fn load() -> Result<Naming> {
        let out = Command::new("deck-mail")
            .arg("naming")
            .stdin(Stdio::null())
            .output()
            .context("running deck-mail naming")?;
        if !out.status.success() {
            anyhow::bail!(
                "deck-mail naming: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        serde_json::from_slice(&out.stdout).context("reading deck-mail naming")
    }

    pub fn hyphens(&self) -> bool {
        self.style == "hyphens"
    }

    /// Where a document goes, as deck-mail's archive would put it: the layout filled in, each
    /// part made safe, in the archive's style. No category: that part of the layout goes; no day
    /// (`None`, a name that never had one): the day's part goes too.
    pub fn place(
        &self,
        year: &str,
        month: &str,
        day: Option<&str>,
        category: Option<&str>,
        name: &str,
    ) -> String {
        let name = safe(name, 90);
        let category = category.map(|c| safe(c, 40));
        let mut layout = self.layout.clone();
        if category.is_none() {
            layout = drop_field(&layout, "{category}");
        }
        if day.is_none() {
            layout = drop_field(&layout, "{day}");
        }
        let day = day.unwrap_or("00");
        let rel = layout
            .replace("{year}", year)
            .replace("{month}", month)
            .replace("{day}", day)
            .replace("{date}", &format!("{year}-{month}-{day}"))
            .replace("{category}", category.as_deref().unwrap_or(""))
            .replace("{sender}", "")
            .replace("{subject}", &name)
            .replace("{file}", &name)
            .replace("{name}", &name);
        let rel = rel.split('/').map(|p| safe(p, 120)).collect::<Vec<_>>().join("/");
        let rel = rel
            .strip_suffix(".pdf")
            .or(rel.strip_suffix(".PDF"))
            .unwrap_or(&rel);
        let rel = if self.hyphens() {
            rel.split('/').map(hyphenated).collect::<Vec<_>>().join("/")
        } else {
            rel.to_string()
        };
        rel + ".pdf"
    }
}

/// The layout without a field and what joins it to the next ("{category} - ").
fn drop_field(layout: &str, field: &str) -> String {
    match layout.find(field) {
        Some(at) => {
            let rest = layout[at + field.len()..].trim_start_matches([' ', '-', '_']);
            format!("{}{rest}", &layout[..at])
        }
        None => layout.to_string(),
    }
}

/// The archive's hyphens style: ASCII letters and digits, words joined by hyphens
/// ("Kuća - račun 12/3" → "Kuca-racun-12-3"). As deck-mail's `hyphenated`.
pub fn hyphenated(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| match c {
            'đ' => "d".into(),
            'Đ' => "D".into(),
            'ß' => "ss".into(),
            'ø' => "o".into(),
            'Ø' => "O".into(),
            'ł' => "l".into(),
            c => c.to_string(),
        })
        .collect();
    let ascii: String = s.nfkd().filter(char::is_ascii).collect();
    let mut out = String::new();
    for c in ascii.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_matches('-');
    if out.is_empty() {
        "unnamed".into()
    } else {
        out.into()
    }
}

/// A file name's worth of text: no slashes or control characters, short. As deck-mail's `safe`.
pub fn safe(s: &str, limit: usize) -> String {
    let s: String = s
        .chars()
        .map(|c| {
            if c.is_control() || "/\\:*?\"<>|".contains(c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    let s: String = s
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect();
    let s = s.trim_matches([' ', '.']);
    if s.is_empty() { "unnamed".into() } else { s.into() }
}

/// One PDF in the archive: its path in it, and what the path says. Year and month are `None`
/// outside the `{year}/{month}` folders; the day is "00" when not known and `None` when the name
/// doesn't start with one.
#[derive(Clone, Debug, PartialEq)]
pub struct Doc {
    pub rel: String,
    pub year: Option<String>,
    pub month: Option<String>,
    pub day: Option<String>,
    pub category: Option<String>,
    pub name: String,
}

fn digits(s: &str, n: usize) -> bool {
    s.len() == n && s.bytes().all(|b| b.is_ascii_digit())
}

impl Doc {
    pub fn new(rel: &str, naming: &Naming) -> Doc {
        let parts: Vec<&str> = rel.split('/').collect();
        let file = parts[parts.len() - 1];
        let mut stem = if file.to_lowercase().ends_with(".pdf") {
            &file[..file.len() - 4]
        } else {
            file
        };
        let (mut year, mut month, mut day) = (None, None, None);
        if parts.len() == 3 && digits(parts[0], 4) && digits(parts[1], 2) {
            year = Some(parts[0].to_string());
            month = Some(parts[1].to_string());
            if stem.len() > 3 && digits(&stem[..2], 2) && stem.as_bytes()[2] == b'-' {
                day = Some(stem[..2].to_string());
                stem = &stem[3..];
            }
        }
        let mut category = None;
        let mut name = stem.to_string();
        'found: for c in &naming.categories {
            for form in [hyphenated(c), c.clone()] {
                for sep in ["-", " - "] {
                    let prefix = format!("{form}{sep}");
                    if stem.len() > prefix.len() && stem.starts_with(&prefix) {
                        category = Some(c.clone());
                        name = stem[prefix.len()..].to_string();
                        break 'found;
                    }
                }
            }
        }
        Doc {
            rel: rel.to_string(),
            year,
            month,
            day,
            category,
            name,
        }
    }

    /// YYYY-MM-DD, YYYY-MM for a name without a day, None outside the year folders.
    pub fn date(&self) -> Option<String> {
        let (y, m) = (self.year.as_ref()?, self.month.as_ref()?);
        Some(match &self.day {
            Some(d) => format!("{y}-{m}-{d}"),
            None => format!("{y}-{m}"),
        })
    }

    fn sort_key(&self) -> (bool, &str, &str, &str, &str) {
        (
            self.year.is_some(),
            self.year.as_deref().unwrap_or(""),
            self.month.as_deref().unwrap_or(""),
            self.day.as_deref().unwrap_or(""),
            &self.rel,
        )
    }
}

/// Every PDF in the archive, newest first; those outside the year folders (vazno) after them.
pub fn documents(root: &Path, naming: &Naming) -> Vec<Doc> {
    fn walk(root: &Path, dir: &Path, naming: &Naming, out: &mut Vec<Doc>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let path = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => walk(root, &path, naming, out),
                Ok(t) if t.is_file() && name.to_lowercase().ends_with(".pdf") => {
                    if let Ok(rel) = path.strip_prefix(root) {
                        out.push(Doc::new(&rel.to_string_lossy(), naming));
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = vec![];
    walk(root, root, naming, &mut out);
    out.sort_by(|a, b| b.sort_key().cmp(&a.sort_key()));
    out
}

/// `rel`, or the next name not taken: -2, -3… (hyphens) or " (2)".
pub fn free(root: &Path, rel: &str, hyphens: bool) -> String {
    let stem = rel.strip_suffix(".pdf").unwrap_or(rel);
    let mut rel = rel.to_string();
    let mut n = 1;
    while root.join(&rel).exists() {
        n += 1;
        rel = if hyphens {
            format!("{stem}-{n}.pdf")
        } else {
            format!("{stem} ({n}).pdf")
        };
    }
    rel
}

/// Moves a document within the archive, never over another; returns where it went.
pub fn move_doc(root: &Path, src: &str, dst: &str, hyphens: bool) -> Result<String> {
    if src == dst {
        return Ok(src.into());
    }
    let dst = free(root, dst, hyphens);
    let to = root.join(&dst);
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::rename(root.join(src), &to).with_context(|| format!("moving {src} to {dst}"))?;
    Ok(dst)
}

/// Puts a finished PDF in the archive under `rel` (or the next name free), never over another.
pub fn file_new(root: &Path, rel: &str, src: &Path, hyphens: bool) -> Result<String> {
    let rel = free(root, rel, hyphens);
    let dst = root.join(&rel);
    let dir = dst.parent().context("a file in the archive has a folder")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let part = dir.join(format!(
        ".{}.part",
        dst.file_name().unwrap_or_default().to_string_lossy()
    ));
    std::fs::copy(src, &part).with_context(|| format!("writing {}", part.display()))?;
    // Linked, not renamed: a file that appeared meanwhile (a sync) is never replaced.
    match std::fs::hard_link(&part, &dst) {
        Ok(()) => {
            let _ = std::fs::remove_file(&part);
            Ok(rel)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(&part);
            file_new(root, &rel, src, hyphens)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            Err(e).with_context(|| format!("filing {rel}"))
        }
    }
}

/// YYYY-MM-DD (or YYYY-MM, YYYY), 00 for a month or day not known: (year, month, day).
pub fn valid_date(text: &str) -> Option<(String, String, String)> {
    let parts: Vec<&str> = text.trim().split('-').collect();
    if parts.is_empty() || parts.len() > 3 || !digits(parts[0], 4) {
        return None;
    }
    let num = |i: usize| -> Option<u32> {
        match parts.get(i) {
            None => Some(0),
            Some(p) if (1..=2).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()) => p.parse().ok(),
            _ => None,
        }
    };
    let (y, m, d): (i32, u32, u32) = (parts[0].parse().ok()?, num(1)?, num(2)?);
    if !(1800..=2200).contains(&y) || m > 12 || d > 31 || (m == 0 && d != 0) {
        return None;
    }
    if m != 0 && d != 0 {
        chrono::NaiveDate::from_ymd_opt(y, m, d)?;
    }
    Some((parts[0].to_string(), format!("{m:02}"), format!("{d:02}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn naming(style: &str) -> Naming {
        Naming {
            categories: ["Računi", "Kuća", "Djeca", "Dokumenti"]
                .map(String::from)
                .to_vec(),
            layout: "{year}/{month}/{day}-{category} - {name}".into(),
            style: style.into(),
        }
    }

    fn tmp() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "deck-documents-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn touch(root: &Path, rel: &str, data: &[u8]) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    }

    #[test]
    fn names_as_deck_mail_makes_them() {
        assert_eq!(hyphenated("Kuća - račun 12/3"), "Kuca-racun-12-3");
        assert_eq!(hyphenated("Đurđevac Straße"), "Durdevac-Strasse");
        assert_eq!(hyphenated("..."), "unnamed");
        assert_eq!(safe("a/b:c\t d. ", 80), "a b c d");
        assert_eq!(safe("abcdef", 3), "abc");
    }

    #[test]
    fn reads_the_archive_names() {
        let n = naming("hyphens");
        let d = Doc::new("2025/03/13-Racuni-Coop-racun-za-dostavu.pdf", &n);
        assert_eq!(d.date().as_deref(), Some("2025-03-13"));
        assert_eq!(
            (d.category.as_deref(), d.name.as_str()),
            (Some("Računi"), "Coop-racun-za-dostavu")
        );
        let d = Doc::new("2025/03/05-Test-rezultat.pdf", &n);
        assert_eq!((d.category, d.name.as_str()), (None, "Test-rezultat"));
        let d = Doc::new("2025/01/AXA-login.pdf", &n);
        assert_eq!((d.date().as_deref(), d.day.as_deref()), (Some("2025-01"), None));
        let d = Doc::new("vazno/Ana-putovnica.pdf", &n);
        assert_eq!((d.date(), d.name.as_str()), (None, "Ana-putovnica"));
        let d = Doc::new("2024/06/17-Kuca - Vrt.pdf", &n);
        assert_eq!((d.category.as_deref(), d.name.as_str()), (Some("Kuća"), "Vrt"));
    }

    #[test]
    fn place_gives_a_name_back_as_it_was() {
        let n = naming("hyphens");
        for rel in [
            "2025/03/13-Racuni-Coop-racun-za-dostavu.pdf",
            "2025/03/05-Test.pdf",
            "2025/01/AXA-login.pdf",
            "2025/00/00-Karate-potvrda.pdf",
        ] {
            let d = Doc::new(rel, &n);
            let back = n.place(
                d.year.as_deref().unwrap(),
                d.month.as_deref().unwrap(),
                d.day.as_deref(),
                d.category.as_deref(),
                &d.name,
            );
            assert_eq!(back, rel);
        }
    }

    #[test]
    fn place_makes_names() {
        let n = naming("hyphens");
        assert_eq!(
            n.place("2026", "11", Some("29"), Some("Kuća"), "Račun za struju 11/2026"),
            "2026/11/29-Kuca-Racun-za-struju-11-2026.pdf"
        );
        assert_eq!(
            n.place("2026", "11", Some("00"), None, "Brief"),
            "2026/11/00-Brief.pdf"
        );
        let n = naming("spaces");
        assert_eq!(
            n.place("2026", "11", Some("29"), Some("Kuća"), "Račun"),
            "2026/11/29-Kuća - Račun.pdf"
        );
    }

    #[test]
    fn never_overwrites() {
        let root = tmp();
        touch(&root, "2025/03/13-Racuni-a.pdf", b"%PDF a");
        touch(&root, "2025/04/01-Racuni-a.pdf", b"%PDF b");
        let got = move_doc(&root, "2025/03/13-Racuni-a.pdf", "2025/04/01-Racuni-a.pdf", true).unwrap();
        assert_eq!(got, "2025/04/01-Racuni-a-2.pdf");
        assert_eq!(
            std::fs::read(root.join("2025/04/01-Racuni-a.pdf")).unwrap(),
            b"%PDF b"
        );
        assert_eq!(std::fs::read(root.join(&got)).unwrap(), b"%PDF a");
        let src = root.join("new.pdf");
        std::fs::write(&src, b"%PDF new").unwrap();
        assert_eq!(
            file_new(&root, "2025/04/01-Racuni-a.pdf", &src, true).unwrap(),
            "2025/04/01-Racuni-a-3.pdf"
        );
        assert_eq!(
            file_new(&root, "2025/04/01-Racuni-a.pdf", &src, false).unwrap(),
            "2025/04/01-Racuni-a (2).pdf"
        );
        let names: Vec<String> = std::fs::read_dir(root.join("2025/04"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into())
            .filter(|n: &String| n.starts_with('.'))
            .collect();
        assert!(names.is_empty(), "no .part left: {names:?}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn documents_newest_first_and_the_rest_after() {
        let root = tmp();
        for rel in [
            "2024/01/02-a.pdf",
            "2025/03/13-b.pdf",
            "vazno/c.pdf",
            "2025/03/x.txt",
            ".hidden/d.pdf",
        ] {
            touch(&root, rel, b"%PDF");
        }
        let rels: Vec<String> = documents(&root, &naming("hyphens"))
            .into_iter()
            .map(|d| d.rel)
            .collect();
        assert_eq!(rels, ["2025/03/13-b.pdf", "2024/01/02-a.pdf", "vazno/c.pdf"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn dates_typed() {
        let t = |y: &str, m: &str, d: &str| Some((y.to_string(), m.to_string(), d.to_string()));
        assert_eq!(valid_date("2025-03-13"), t("2025", "03", "13"));
        assert_eq!(valid_date("2025-3"), t("2025", "03", "00"));
        assert_eq!(valid_date("1968"), t("1968", "00", "00"));
        for bad in [
            "2025-02-30",
            "2025-13-01",
            "2025-00-05",
            "13.3.2025",
            "",
            "2025-1-2-3",
        ] {
            assert_eq!(valid_date(bad), None, "{bad}");
        }
    }
}
