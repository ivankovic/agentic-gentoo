//! What the archive calls a PDF: the choices made for each one (by its sha256), the sender and
//! file name rules that only suggest, the categories, and how a name is made safe for a file.
//! All in ~/.config/deck-mail (on deck only: senders are personal).

use crate::paths;
use anyhow::{Context, Result, bail};
use fancy_regex::{Regex, RegexBuilder};
use std::collections::BTreeMap;
use std::fs::File;
use unicode_normalization::UnicodeNormalization;

/// The fewest hex digits a sha256: line may have: fewer would be many PDFs' line, none every PDF's.
pub const SHA_MIN: usize = 12;

pub const REVIEW_START: &str = "# --- Chosen in deck-mail review: first, so they win over the lines below";
pub const REVIEW_END: &str = "# --- end of review choices";

/// A choice: (category, name); ("-", "-") leaves a PDF out.
pub type Choice = (String, String);

pub fn left_out() -> Choice {
    ("-".into(), "-".into())
}

pub enum Who {
    /// A sha256 prefix, lowercase: a choice for exactly that PDF.
    Sha(String),
    /// A sender rule: only a suggestion.
    Sender(Regex),
}

pub struct Rule {
    pub who: Who,
    pub file: Regex,
    pub category: String,
    pub name: String,
}

fn regex(s: &str) -> Result<Regex, fancy_regex::Error> {
    RegexBuilder::new(s).case_insensitive(true).build()
}

/// archive-names' lines: `sender regex or sha256:prefix | file regex | category | name`. The
/// regexes are Python's (lookaheads too), case-insensitive.
pub fn parse_rules(text: &str, path: &str) -> Result<Vec<Rule>> {
    let mut rules = vec![];
    for (n, line) in text.lines().enumerate().map(|(i, l)| (i + 1, l)) {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split(" | ").map(str::trim).collect();
        let [sender, file, category, name] = parts[..] else {
            bail!("{path}:{n}: not sender | file | category | name");
        };
        let who = match sender.strip_prefix("sha256:").or(sender.strip_prefix("SHA256:")) {
            Some(hex) => {
                let hex = hex.to_lowercase();
                if !(SHA_MIN..=64).contains(&hex.len()) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    eprintln!("deck-mail: {path}:{n}: ignored: sha256: takes {SHA_MIN} to 64 hex digits");
                    continue;
                }
                Who::Sha(hex)
            }
            None => Who::Sender(regex(sender).with_context(|| format!("{path}:{n}"))?),
        };
        let file = regex(file).with_context(|| format!("{path}:{n}"))?;
        rules.push(Rule {
            who,
            file,
            category: category.into(),
            name: name.into(),
        });
    }
    Ok(rules)
}

pub fn rules() -> Result<Vec<Rule>> {
    let path = paths::archive_names();
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    parse_rules(&text, &path.display().to_string())
}

/// What was chosen for this very PDF: its choice, ("-", "-") for one left out, None for one no
/// one has decided on yet. Only these go to the archive.
pub fn confirmed(rules: &[Rule], digest: &str) -> Option<Choice> {
    rules.iter().find_map(|r| match &r.who {
        Who::Sha(prefix) if digest.starts_with(prefix.as_str()) => Some((r.category.clone(), r.name.clone())),
        _ => None,
    })
}

/// What the sender and file name lines say a PDF is: only a suggestion until it's confirmed.
/// `{1}` in a category or name is the file regex's group.
pub fn suggested(rules: &[Rule], sender: &str, file: &str) -> Option<Choice> {
    for r in rules {
        let Who::Sender(s) = &r.who else { continue };
        let Ok(Some(m)) = r.file.captures(file) else {
            continue;
        };
        if !s.is_match(sender).unwrap_or(false) {
            continue;
        }
        if r.name == "-" {
            return Some(left_out());
        }
        let fill = |t: &str| {
            let mut out = String::new();
            let mut rest = t;
            while let Some(at) = rest.find('{') {
                out.push_str(&rest[..at]);
                let after = &rest[at + 1..];
                match after.find('}').map(|end| (&after[..end], end)) {
                    Some((num, end)) if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) => {
                        let g: usize = num.parse().unwrap_or(0);
                        out.push_str(m.get(g).map_or("", |x| x.as_str()));
                        rest = &after[end + 1..];
                    }
                    _ => {
                        out.push('{');
                        rest = after;
                    }
                }
            }
            out + rest
        };
        return Some((fill(&r.category), fill(&r.name)));
    }
    None
}

/// The archive's hyphens style: ASCII letters and digits, words joined by hyphens
/// ("Kuća - račun 12/3" → "Kuca-racun-12-3").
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
    let mut out = String::new();
    for c in s.nfkd().filter(char::is_ascii) {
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

/// A file name's worth of text: no slashes or control characters, short.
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

/// The built-in categories, for when ~/.config/deck-mail/categories isn't there. At most twelve:
/// a key picks each (1-9, 0, -, =).
pub const CATEGORIES_DEFAULT: [&str; 12] = [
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
];

pub fn parse_categories(text: &str) -> Vec<String> {
    let mut found: Vec<String> = vec![];
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if !line.is_empty() {
            let c = safe(line, 40);
            if !found.contains(&c) {
                found.push(c);
            }
        }
    }
    if found.len() > CATEGORIES_DEFAULT.len() {
        eprintln!(
            "deck-mail: {}: only the first {} categories are used",
            paths::categories().display(),
            CATEGORIES_DEFAULT.len()
        );
        found.truncate(CATEGORIES_DEFAULT.len());
    }
    if found.is_empty() {
        CATEGORIES_DEFAULT.map(String::from).to_vec()
    } else {
        found
    }
}

pub fn categories() -> Vec<String> {
    match std::fs::read_to_string(paths::categories()) {
        Ok(t) => parse_categories(&t),
        Err(_) => CATEGORIES_DEFAULT.map(String::from).to_vec(),
    }
}

/// The review section of archive-names: {sha256 prefix: choice}.
pub fn overrides(text: &str) -> BTreeMap<String, Choice> {
    let Some((_, rest)) = text.split_once(REVIEW_START) else {
        return BTreeMap::new();
    };
    let section = rest.split(REVIEW_END).next().unwrap_or("");
    let mut chosen = BTreeMap::new();
    for line in section.lines() {
        let parts: Vec<&str> = line.split(" | ").map(str::trim).collect();
        if let [who, _, c, n] = parts[..]
            && let Some(hex) = who.strip_prefix("sha256:")
        {
            chosen.insert(hex.to_string(), (c.to_string(), n.to_string()));
        }
    }
    chosen
}

/// The file with its review section made of `chosen`, at the top (before the first rule), the
/// rest as it was.
pub fn with_section(text: &str, chosen: &BTreeMap<String, Choice>) -> String {
    let text = match text.split_once(REVIEW_START) {
        Some((before, rest)) => {
            let after = rest.split_once(REVIEW_END).map_or("", |(_, a)| a);
            format!("{before}{}", after.trim_start_matches('\n'))
        }
        None => text.to_string(),
    };
    let lines: Vec<&str> = text.lines().collect();
    let at = lines
        .iter()
        .position(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .unwrap_or(lines.len());
    let mut out: Vec<String> = lines[..at].iter().map(|l| l.to_string()).collect();
    out.push(REVIEW_START.into());
    out.extend(
        chosen
            .iter()
            .map(|(d, (c, n))| format!("sha256:{d} | . | {c} | {n}")),
    );
    out.push(REVIEW_END.into());
    out.push(String::new());
    out.extend(lines[at..].iter().map(|l| l.to_string()));
    out.join("\n") + "\n"
}

/// Makes these choices ({sha256 prefix: choice, or None to forget it}) in the review section as
/// it is in the file now, and returns the whole section. One writer at a time: review and
/// `deck-mail file` (deck mail view) both write it, and neither loses the other's.
pub fn update(changes: &BTreeMap<String, Option<Choice>>) -> Result<BTreeMap<String, Choice>> {
    let state = paths::state();
    std::fs::create_dir_all(&state)?;
    let lock = File::create(state.join("archive-names.lock"))?;
    lock.lock()?;
    let path = paths::archive_names();
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut chosen = overrides(&text);
    for (digest, choice) in changes {
        match choice {
            Some(c) => chosen.insert(digest.clone(), c.clone()),
            None => chosen.remove(digest),
        };
    }
    paths::write(&path, with_section(&text, &chosen).as_bytes(), 0o644)?;
    Ok(chosen)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn rules_and_suggestions() {
        let r = parse_rules(
            &format!(
                "# comment\n\nsha256:{} | . | Bills | Power 2026-10\n\
                 billing@example\\.org | invoice-(\\d+) | Bills | Invoice {{1}}\n\
                 news@example.org | . | - | -\n\
                 school@example\\.org | ^(?!.*protokoll) | Family | Letter\n",
                &SHA[..16]
            ),
            "t",
        )
        .unwrap();
        assert_eq!(r.len(), 4);
        assert_eq!(confirmed(&r, SHA), Some(("Bills".into(), "Power 2026-10".into())));
        assert_eq!(
            suggested(&r, "Billing <BILLING@example.org>", "invoice-42"),
            Some(("Bills".into(), "Invoice 42".into()))
        );
        assert_eq!(suggested(&r, "news@example.org", "x"), Some(left_out()));
        assert_eq!(suggested(&r, "other@example.org", "x"), None);
        // Python's lookaheads, as the rules on deck use them.
        assert_eq!(
            suggested(&r, "school@example.org", "Brief"),
            Some(("Family".into(), "Letter".into()))
        );
        assert_eq!(suggested(&r, "school@example.org", "Sitzung Protokoll"), None);
    }

    #[test]
    fn bad_lines() {
        assert!(parse_rules("a | b | c\n", "t").is_err());
        assert!(parse_rules("( | . | Bills | x\n", "t").is_err());
        for prefix in ["", "0", &SHA[..11], "zzzzzzzzzzzzzzzz", &format!("{SHA}0")] {
            let r = parse_rules(&format!("sha256:{prefix} | . | Bills | x\n"), "t").unwrap();
            assert!(r.is_empty(), "{prefix}");
        }
        for prefix in [&SHA[..12], &SHA[..16], SHA, &SHA[..16].to_uppercase()] {
            let r = parse_rules(&format!("sha256:{prefix} | . | Bills | x\n"), "t").unwrap();
            assert_eq!(confirmed(&r, SHA), Some(("Bills".into(), "x".into())), "{prefix}");
        }
        let r = parse_rules(&format!("sha256:{} | . | - | -\n", "f".repeat(16)), "t").unwrap();
        assert_eq!(confirmed(&r, &"f".repeat(64)), Some(left_out()));
        assert_eq!(confirmed(&r, &"a".repeat(64)), None);
    }

    #[test]
    fn names() {
        assert_eq!(hyphenated("Kuća - račun 12/3"), "Kuca-racun-12-3");
        assert_eq!(hyphenated("Đorđe Straße"), "Dorde-Strasse");
        assert_eq!(hyphenated("  --  "), "unnamed");
        assert_eq!(hyphenated("a.pdf"), "a-pdf");
        assert_eq!(safe("a/b:c\t d. ", 80), "a b c d");
    }

    #[test]
    fn categories_from_text() {
        assert_eq!(
            parse_categories("# mine\nRačuni\n  Kuća  # the house\n\nRačuni\nA | B\n"),
            ["Računi", "Kuća", "A B"]
        );
        assert_eq!(parse_categories("# nothing\n").len(), 12);
        let many: String = (0..14).map(|i| format!("c{i}\n")).collect();
        assert_eq!(parse_categories(&many).len(), 12);
    }

    #[test]
    fn review_section() {
        let mut chosen = BTreeMap::new();
        chosen.insert("a".repeat(16), ("Bills".to_string(), "One".to_string()));
        let text = with_section("# head\nann@example.org | . | Home | Letter\n", &chosen);
        assert!(text.starts_with("# head\n# --- Chosen"));
        assert!(text.contains("ann@example.org | . | Home | Letter"));
        chosen.insert("b".repeat(16), ("-".into(), "-".into()));
        let again = with_section(&text, &chosen);
        assert_eq!(again.matches(REVIEW_START).count(), 1);
        assert_eq!(overrides(&again), chosen);
        let r = parse_rules(&again, "t").unwrap();
        assert_eq!(confirmed(&r, &"b".repeat(64)), Some(left_out()));
        assert!(again.ends_with("ann@example.org | . | Home | Letter\n"));
    }
}
