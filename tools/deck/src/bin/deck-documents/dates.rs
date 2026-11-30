//! The dates a document's text mentions: what `D` offers for a scan.

use chrono::NaiveDate;
use regex::Regex;
use std::sync::LazyLock;

/// Month names as dates write them: German, Croatian (the genitive a date uses, and the
/// nominative), English.
const MONTHS: &[(&str, u32)] = &[
    ("januar", 1),
    ("jänner", 1),
    ("jaenner", 1),
    ("februar", 2),
    ("märz", 3),
    ("maerz", 3),
    ("april", 4),
    ("mai", 5),
    ("juni", 6),
    ("juli", 7),
    ("august", 8),
    ("september", 9),
    ("oktober", 10),
    ("november", 11),
    ("dezember", 12),
    ("siječnja", 1),
    ("siječanj", 1),
    ("veljače", 2),
    ("veljača", 2),
    ("ožujka", 3),
    ("ožujak", 3),
    ("travnja", 4),
    ("travanj", 4),
    ("svibnja", 5),
    ("svibanj", 5),
    ("lipnja", 6),
    ("lipanj", 6),
    ("srpnja", 7),
    ("srpanj", 7),
    ("kolovoza", 8),
    ("kolovoz", 8),
    ("rujna", 9),
    ("rujan", 9),
    ("listopada", 10),
    ("listopad", 10),
    ("studenoga", 11),
    ("studenog", 11),
    ("studeni", 11),
    ("prosinca", 12),
    ("prosinac", 12),
    ("january", 1),
    ("february", 2),
    ("march", 3),
    ("may", 5),
    ("june", 6),
    ("july", 7),
    ("october", 10),
    ("december", 12),
];

fn month(name: &str) -> Option<u32> {
    let name = name.to_lowercase();
    MONTHS.iter().find(|(m, _)| *m == name).map(|&(_, n)| n)
}

struct Patterns {
    numeric: Regex,
    iso: Regex,
    day_month: Regex,
    month_day: Regex,
}

static PATTERNS: LazyLock<Patterns> = LazyLock::new(|| {
    let mut names: Vec<&str> = MONTHS.iter().map(|(m, _)| *m).collect();
    names.sort_by_key(|m| std::cmp::Reverse(m.chars().count()));
    let names = names
        .iter()
        .map(|m| regex::escape(m))
        .collect::<Vec<_>>()
        .join("|");
    Patterns {
        numeric: Regex::new(r"\b(\d{1,2})[./](\d{1,2})[./](\d{4})\b").unwrap(),
        iso: Regex::new(r"\b(\d{4})-(\d{2})-(\d{2})\b").unwrap(),
        day_month: Regex::new(&format!(r"(?i)\b(\d{{1,2}})\.?\s+({names})\.?\s+(\d{{4}})\b")).unwrap(),
        month_day: Regex::new(&format!(r"(?i)\b({names})\s+(\d{{1,2}}),?\s+(\d{{4}})\b")).unwrap(),
    }
});

/// The dates the text mentions, in the order it does, each once, none in the future or before
/// 1900: what a letter or a bill is dated is usually the first.
pub fn dates_in(text: &str, today: NaiveDate) -> Vec<NaiveDate> {
    let p = &*PATTERNS;
    let mut found: Vec<(usize, NaiveDate)> = vec![];
    let mut add = |at: usize, y: &str, m: Option<u32>, d: &str| {
        let (Ok(y), Some(m), Ok(d)) = (y.parse::<i32>(), m, d.parse::<u32>()) else {
            return;
        };
        if let Some(date) = NaiveDate::from_ymd_opt(y, m, d)
            && y >= 1900
            && date <= today
        {
            found.push((at, date));
        }
    };
    for c in p.numeric.captures_iter(text) {
        add(c.get(0).unwrap().start(), &c[3], c[2].parse().ok(), &c[1]);
    }
    for c in p.iso.captures_iter(text) {
        add(c.get(0).unwrap().start(), &c[1], c[2].parse().ok(), &c[3]);
    }
    for c in p.day_month.captures_iter(text) {
        add(c.get(0).unwrap().start(), &c[3], month(&c[2]), &c[1]);
    }
    for c in p.month_day.captures_iter(text) {
        add(c.get(0).unwrap().start(), &c[3], month(&c[1]), &c[2]);
    }
    found.sort_by_key(|&(at, _)| at);
    let mut out: Vec<NaiveDate> = vec![];
    for (_, d) in found {
        if !out.contains(&d) {
            out.push(d);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn in_the_order_written_and_once() {
        let text = "Rechnung vom 13.03.2025\nFällig bis 2025-04-12\nZagreb, 5. ožujka 2025.\n\
                    Datum: 13.03.2025\nSeptember 3, 2024";
        assert_eq!(
            dates_in(text, d(2026, 11, 29)),
            [d(2025, 3, 13), d(2025, 4, 12), d(2025, 3, 5), d(2024, 9, 3)]
        );
    }

    #[test]
    fn month_names() {
        assert_eq!(
            dates_in("Zürich, 1. Dezember 2026", d(2026, 12, 2)),
            [d(2026, 12, 1)]
        );
        assert_eq!(dates_in("am 7. März 2025", d(2026, 1, 1)), [d(2025, 3, 7)]);
        assert_eq!(dates_in("17. PROSINCA 2024.", d(2026, 1, 1)), [d(2024, 12, 17)]);
    }

    #[test]
    fn no_future_no_nonsense() {
        assert!(
            dates_in(
                "gültig bis 31.12.2030, Konto 31.02.2024, 1.1.1850",
                d(2026, 11, 29)
            )
            .is_empty()
        );
    }
}
