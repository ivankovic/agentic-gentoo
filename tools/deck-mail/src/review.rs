//! `deck-mail review`: every PDF archive would look at, at once (as for a backfill): which go to
//! the archive, as what, which are left out, and which mail to delete. Choices go to the review
//! section of archive-names, as the view's do.

use crate::archive::{self, Row};
use crate::names::{self, Choice, safe};
use crate::{mail, notmuch, render};
use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Row as TRow, Table, TableState};
use ratatui::{DefaultTerminal, Frame};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

const VIEWS: [&str; 5] = ["all", "transfer", "left out", "waiting", "delete"];
const KEYS: &str = "1234567890-=";

#[derive(Clone)]
enum Then {
    Filter,
    /// The name of a PDF being filed, in this category.
    Name {
        digest: String,
        category: String,
    },
    /// T or X on every row shown.
    All(char),
}

enum Prompt {
    None,
    Line {
        label: String,
        buf: Vec<char>,
        cursor: usize,
        then: Then,
    },
    /// A category for this PDF; then its name, when `name` is None.
    Category {
        digest: String,
        current: Option<String>,
        name: Option<String>,
    },
}

struct Review {
    rows: Vec<Row>,
    deleted: HashSet<String>,
    categories: Vec<String>,
    view: usize,
    filter: String,
    table: TableState,
    prompt: Prompt,
    msg: String,
    texts: HashMap<String, Vec<String>>,
    tmp: PathBuf,
    quit: bool,
}

fn key(r: &Row) -> String {
    r.digest[..16].to_string()
}

fn status(r: &Row) -> char {
    match &r.choice {
        None => '?',
        Some(c) if *c == names::left_out() => '·',
        Some(_) => '✓',
    }
}

pub fn run() -> Result<i32> {
    eprintln!("deck-mail: reading the PDFs in mail…");
    let (rows, deleted) = archive::rows()?;
    let base = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let tmp = base.join(format!("deck-mail-review-{}", std::process::id()));
    std::fs::create_dir_all(&tmp)?;
    let mut r = Review {
        rows,
        deleted,
        categories: names::categories(),
        view: 0,
        filter: String::new(),
        table: TableState::default().with_selected(0),
        prompt: Prompt::None,
        msg: String::new(),
        texts: HashMap::new(),
        tmp: tmp.clone(),
        quit: false,
    };
    let mut terminal = ratatui::init();
    let res = r.run(&mut terminal);
    ratatui::restore();
    let _ = std::fs::remove_dir_all(&tmp);
    res?;
    let left = r.rows.iter().filter(|x| x.choice.is_none()).count();
    println!(
        "deck-mail: review: choices are in {}{}. deck-mail archive --dry-run shows what will go; sync sends it and deletes the mail.",
        crate::paths::archive_names().display(),
        if left > 0 {
            format!("; {left} PDFs still wait for a decision")
        } else {
            String::new()
        }
    );
    Ok(0)
}

impl Review {
    fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        while !self.quit {
            terminal.draw(|f| self.draw(f))?;
            if let Event::Key(k) = event::read()?
                && k.kind == KeyEventKind::Press
            {
                self.key(k);
            }
        }
        Ok(())
    }

    fn visible(&self) -> Vec<usize> {
        let f = self.filter.to_lowercase();
        (0..self.rows.len())
            .filter(|&i| {
                let r = &self.rows[i];
                let s = status(r);
                let shown = match VIEWS[self.view] {
                    "transfer" => s == '✓',
                    "left out" => s == '·',
                    "waiting" => s == '?',
                    "delete" => r.mids.iter().any(|m| self.deleted.contains(m)),
                    _ => true,
                };
                let text = || {
                    let c = r.choice.clone().unwrap_or_default();
                    format!("{} {} {} {} {}", r.from, r.subject, r.file, c.0, c.1).to_lowercase()
                };
                shown && (f.is_empty() || text().contains(&f))
            })
            .collect()
    }

    fn current(&self) -> Option<usize> {
        self.visible().get(self.table.selected().unwrap_or(0)).copied()
    }

    fn step(&mut self, by: isize) {
        let len = self.visible().len();
        let at = self.table.selected().unwrap_or(0) as isize + by;
        self.table
            .select(Some(at.clamp(0, len.saturating_sub(1) as isize) as usize));
    }

    /// Makes choices in archive-names; every row shows the section as it is now (the view's too).
    fn save(&mut self, changes: BTreeMap<String, Option<Choice>>) {
        match names::update(&changes) {
            Ok(chosen) => {
                for r in &mut self.rows {
                    if let Some(c) = chosen.get(&key(r)) {
                        r.choice = Some(c.clone());
                    }
                }
            }
            Err(e) => self.msg = format!("not saved: {e:#}"),
        }
    }

    fn choose(&mut self, digest: &str, choice: Choice) {
        self.save(BTreeMap::from([(digest[..16].to_string(), Some(choice))]));
    }

    /// t, space, c, e: files a PDF; asks for what it doesn't know (or `rename`, `recategorise`).
    fn transfer(&mut self, i: usize, rename: bool, recategorise: bool) {
        let r = &self.rows[i];
        let c = r
            .choice
            .clone()
            .or(r.suggestion.clone())
            .filter(|c| *c != names::left_out());
        let (cat, name) = c.map_or((None, None), |(c, n)| (Some(c), Some(n)));
        let name = if rename { None } else { name };
        if cat.is_none() || recategorise {
            self.prompt = Prompt::Category {
                digest: r.digest.clone(),
                current: cat,
                name,
            };
        } else {
            self.named(i, cat.unwrap_or_default(), name);
        }
    }

    fn named(&mut self, i: usize, category: String, name: Option<String>) {
        let r = &self.rows[i];
        match name {
            Some(n) => {
                let d = r.digest.clone();
                self.choose(&d, (category, safe(&n, 90)));
            }
            None => {
                let c = r
                    .choice
                    .clone()
                    .or(r.suggestion.clone())
                    .filter(|c| *c != names::left_out());
                let guess = c.map(|c| c.1).unwrap_or_else(|| {
                    format!(
                        "{} - {}",
                        r.sender,
                        r.file.strip_suffix(".pdf").unwrap_or(&r.file)
                    )
                });
                let buf: Vec<char> = guess.chars().collect();
                self.prompt = Prompt::Line {
                    label: "Name: ".into(),
                    cursor: buf.len(),
                    buf,
                    then: Then::Name {
                        digest: r.digest.clone(),
                        category,
                    },
                };
            }
        }
    }

    fn set_deleted(&mut self, i: usize, on: bool) {
        let mids = self.rows[i].mids.clone();
        match notmuch::tag(&[if on { "+deleted" } else { "-deleted" }], &mids) {
            Ok(()) => {
                for m in mids {
                    if on {
                        self.deleted.insert(m);
                    } else {
                        self.deleted.remove(&m);
                    }
                }
            }
            Err(e) => self.msg = format!("{e:#}"),
        }
    }

    /// m: the mail of this PDF as a PDF too: a row of its own, just above.
    fn add_mail(&mut self, i: usize) -> String {
        let (mid, path) = (self.rows[i].mids[0].clone(), self.rows[i].path.clone());
        if self.rows.iter().any(|x| x.mail && x.mids.contains(&mid)) {
            return "its mail is in the list already".into();
        }
        if let Err(e) = archive::file_mail(&mid, false) {
            return format!("{e:#}");
        }
        let read = match mail::read(&path, Some(&mid)) {
            Ok(r) => r,
            Err(e) => return format!("{e:#}"),
        };
        let Ok(rules) = names::rules() else {
            return "archive-names can't be read".into();
        };
        let p = &read.pdfs[0];
        let row = archive::row(
            &rules,
            archive::sha256(&p.data),
            &read.date,
            &read.from,
            &read.sender,
            &read.subject,
            &p.file,
            &mid,
            &path,
            true,
        );
        self.rows.insert(i, row);
        "the mail itself is the row above: t files it".into()
    }

    /// The PDF as a file, to open or read: the attachment, or the mail's own.
    fn pdf_file(&self, r: &Row) -> Option<PathBuf> {
        let out = self.tmp.join(format!("{}.pdf", key(r)));
        if !out.exists() {
            let data = if r.mail {
                render::rendering(&r.mids[0], &r.path).ok()?
            } else {
                mail::read(&r.path, None)
                    .ok()?
                    .pdfs
                    .into_iter()
                    .find(|p| p.file == r.file)?
                    .data
            };
            std::fs::write(&out, data).ok()?;
        }
        Some(out)
    }

    fn preview(&mut self, i: usize) -> Vec<String> {
        let k = key(&self.rows[i]);
        if !self.texts.contains_key(&k) {
            let text = self.pdf_file(&self.rows[i]).map(|p| {
                let out = std::process::Command::new("mutool")
                    .args(["draw", "-q", "-F", "txt", "-o", "-"])
                    .arg(p)
                    .arg("1")
                    .output();
                out.map(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default()
            });
            self.texts.insert(k.clone(), text.unwrap_or_default());
        }
        self.texts[&k].clone()
    }

    fn key(&mut self, k: KeyEvent) {
        match std::mem::replace(&mut self.prompt, Prompt::None) {
            Prompt::Line {
                label,
                buf,
                cursor,
                then,
            } => return self.key_line(k, label, buf, cursor, then),
            Prompt::Category {
                digest,
                current,
                name,
            } => return self.key_category(k, digest, current, name),
            Prompt::None => {}
        }
        self.msg.clear();
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('q' | 'Q') => return self.quit = true,
            KeyCode::Char('j') | KeyCode::Down => return self.step(1),
            KeyCode::Char('k') | KeyCode::Up => return self.step(-1),
            KeyCode::PageDown => return self.step(20),
            KeyCode::PageUp => return self.step(-20),
            KeyCode::Char('f') if ctrl => return self.step(20),
            KeyCode::Char('b') if ctrl => return self.step(-20),
            KeyCode::Char('g') | KeyCode::Home => return self.table.select(Some(0)),
            KeyCode::Char('G') | KeyCode::End => return self.step(isize::MAX / 2),
            KeyCode::Char('v') => {
                self.view = (self.view + 1) % VIEWS.len();
                return self.table.select(Some(0));
            }
            KeyCode::Char('/') => {
                let buf: Vec<char> = self.filter.chars().collect();
                self.prompt = Prompt::Line {
                    label: "Filter: ".into(),
                    cursor: buf.len(),
                    buf,
                    then: Then::Filter,
                };
                return;
            }
            KeyCode::Esc => {
                self.filter.clear();
                return self.table.select(Some(0));
            }
            _ => {}
        }
        let Some(i) = self.current() else { return };
        match k.code {
            KeyCode::Char('t') => {
                self.transfer(i, false, false);
                self.step(1);
            }
            KeyCode::Char('x') => {
                let d = self.rows[i].digest.clone();
                self.choose(&d, names::left_out());
                self.step(1);
            }
            KeyCode::Char(' ') => {
                if status(&self.rows[i]) == '✓' {
                    let d = self.rows[i].digest.clone();
                    self.choose(&d, names::left_out());
                } else {
                    self.transfer(i, false, false);
                }
            }
            KeyCode::Char('c') => self.transfer(i, false, true),
            KeyCode::Char('e' | 'r') => self.transfer(i, true, false),
            KeyCode::Char('m') => self.msg = self.add_mail(i),
            KeyCode::Char('d') => {
                let on = !self.rows[i].mids.iter().any(|m| self.deleted.contains(m));
                self.set_deleted(i, on);
                self.step(1);
            }
            KeyCode::Char('o') => {
                if let Some(p) = self.pdf_file(&self.rows[i]) {
                    use std::os::unix::process::CommandExt;
                    use std::process::Stdio;
                    let _ = std::process::Command::new("xdg-open")
                        .arg(p)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .process_group(0)
                        .spawn();
                }
            }
            KeyCode::Char(c @ ('T' | 'X')) => {
                let vis = self.visible();
                let named = |r: &Row| r.choice.clone().or(r.suggestion.clone());
                let todo = vis
                    .iter()
                    .filter(|&&j| c == 'X' || named(&self.rows[j]).is_some_and(|n| n != names::left_out()))
                    .count();
                let mut what = if c == 'T' {
                    "to the archive, as named or suggested".to_string()
                } else {
                    "left out".into()
                };
                if c == 'T' && todo < vis.len() {
                    what += &format!(" ({} with no name skipped)", vis.len() - todo);
                }
                self.prompt = Prompt::Line {
                    label: format!("All {todo} shown {what}? [y/N] "),
                    buf: vec![],
                    cursor: 0,
                    then: Then::All(c),
                };
            }
            _ => {}
        }
    }

    fn key_line(&mut self, k: KeyEvent, label: String, mut buf: Vec<char>, mut cursor: usize, then: Then) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Esc => return,
            KeyCode::Enter => return self.answered(then, buf.iter().collect::<String>().trim()),
            KeyCode::Char('u') if ctrl => {
                buf.clear();
                cursor = 0;
            }
            KeyCode::Char('a') if ctrl => cursor = 0,
            KeyCode::Char('e') if ctrl => cursor = buf.len(),
            KeyCode::Home => cursor = 0,
            KeyCode::End => cursor = buf.len(),
            KeyCode::Left => cursor = cursor.saturating_sub(1),
            KeyCode::Right => cursor = (cursor + 1).min(buf.len()),
            KeyCode::Backspace if cursor > 0 => {
                buf.remove(cursor - 1);
                cursor -= 1;
            }
            KeyCode::Delete if cursor < buf.len() => {
                buf.remove(cursor);
            }
            KeyCode::Char(c) if !ctrl => {
                buf.insert(cursor, c);
                cursor += 1;
            }
            _ => {}
        }
        self.prompt = Prompt::Line {
            label,
            buf,
            cursor,
            then,
        };
    }

    fn answered(&mut self, then: Then, text: &str) {
        match then {
            Then::Filter => {
                self.filter = text.into();
                self.table.select(Some(0));
            }
            Then::Name { digest, category } if !text.is_empty() => {
                self.choose(&digest, (category, safe(text, 90)))
            }
            Then::All(c) if matches!(text, "y" | "Y") => {
                let named = |r: &Row| r.choice.clone().or(r.suggestion.clone());
                let changes: BTreeMap<String, Option<Choice>> = self
                    .visible()
                    .into_iter()
                    .map(|j| &self.rows[j])
                    .filter(|r| c == 'X' || named(r).is_some_and(|n| n != names::left_out()))
                    .map(|r| {
                        (
                            key(r),
                            Some(if c == 'X' {
                                names::left_out()
                            } else {
                                named(r).unwrap_or_default()
                            }),
                        )
                    })
                    .collect();
                let n = changes.len();
                self.save(changes);
                self.msg = format!("{n} changed");
            }
            _ => {}
        }
    }

    fn key_category(&mut self, k: KeyEvent, digest: String, current: Option<String>, name: Option<String>) {
        let chosen = match k.code {
            KeyCode::Esc | KeyCode::Char('q') => return,
            KeyCode::Enter => current.clone().filter(|c| self.categories.contains(c)),
            KeyCode::Char(c) => KEYS.find(c).and_then(|i| self.categories.get(i)).cloned(),
            _ => None,
        };
        let Some(category) = chosen else {
            self.prompt = Prompt::Category {
                digest,
                current,
                name,
            };
            return;
        };
        if let Some(i) = self.rows.iter().position(|r| r.digest == digest) {
            self.named(i, category, name);
        }
    }

    fn draw(&mut self, f: &mut Frame) {
        let area = f.area();
        let vis = self.visible();
        let sel = self
            .table
            .selected()
            .unwrap_or(0)
            .min(vis.len().saturating_sub(1));
        self.table.select(Some(sel));
        let [head, list, detail, foot] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(10.min(area.height.saturating_sub(5))),
            Constraint::Length(1),
        ])
        .areas(area);
        let count = |s: char| self.rows.iter().filter(|r| status(r) == s).count();
        let mut title = format!(
            " {} to the archive  {} left out  {} waiting  {} mail to delete   view: {}",
            count('✓'),
            count('·'),
            count('?'),
            self.deleted.len(),
            VIEWS[self.view]
        );
        if !self.filter.is_empty() {
            title += &format!("   filter: {}", self.filter);
        }
        title += &format!("   {}/{}", if vis.is_empty() { 0 } else { sel + 1 }, vis.len());
        f.render_widget(Paragraph::new(title).reversed(), head);
        let rows = vis.iter().map(|&i| {
            let r = &self.rows[i];
            let s = status(r);
            let c = r.choice.clone().or(r.suggestion.clone());
            let filed = c.clone().filter(|c| *c != names::left_out());
            let cat = filed.as_ref().map_or(String::new(), |c| c.0.clone());
            let mut name = filed.map_or_else(|| format!("({}: {})", r.sender, r.file), |c| c.1);
            if r.choice.is_none() && c.is_some() {
                name += if c == Some(names::left_out()) {
                    "  (suggested, leave out)"
                } else {
                    "  (suggested, not confirmed)"
                };
            }
            let del = r.mids.iter().any(|m| self.deleted.contains(m));
            let style = match s {
                '✓' => Style::new().fg(Color::Green),
                '·' => Style::new().dark_gray(),
                _ => Style::new().fg(Color::Yellow),
            };
            TRow::new(vec![
                Line::from(vec![
                    Span::raw(s.to_string()),
                    if del {
                        Span::raw("D").red().bold()
                    } else {
                        Span::raw(" ")
                    },
                ]),
                Line::from(r.date.format("%Y-%m-%d").to_string()),
                Line::from(cat),
                Line::from(name),
            ])
            .style(style)
        });
        let table = Table::new(
            rows,
            [
                Constraint::Length(2),
                Constraint::Length(10),
                Constraint::Length(11),
                Constraint::Min(10),
            ],
        )
        .row_highlight_style(Style::new().reversed());
        f.render_stateful_widget(table, list, &mut self.table);
        if let Some(&i) = vis.get(sel) {
            let text = self.preview(i);
            let r = &self.rows[i];
            let what = if r.mail {
                "The mail itself, as a PDF".to_string()
            } else {
                format!("File:    {}", r.file)
            };
            let mut lines = vec![
                Line::from("─".repeat(detail.width as usize)).dark_gray(),
                Line::from(format!("From:    {}", r.from)).cyan(),
                Line::from(format!("Subject: {}", r.subject)),
                Line::from(format!(
                    "{what}    sha256:{}{}",
                    key(r),
                    if r.mids.len() > 1 {
                        format!("    in {} messages", r.mids.len())
                    } else {
                        String::new()
                    }
                )),
            ];
            lines.extend(text.into_iter().map(|l| Line::from(format!("  {l}")).dark_gray()));
            f.render_widget(Paragraph::new(lines), detail);
        }
        match &self.prompt {
            Prompt::Line {
                label, buf, cursor, ..
            } => {
                let text: String = buf.iter().collect();
                f.render_widget(
                    Paragraph::new(Line::from(vec![Span::raw(label.clone()).bold(), Span::raw(text)])),
                    foot,
                );
                f.set_cursor_position((foot.x + (label.chars().count() + cursor) as u16, foot.y));
            }
            Prompt::Category { .. } => {
                let keys: Vec<char> = KEYS.chars().collect();
                let options: Vec<String> = self
                    .categories
                    .iter()
                    .enumerate()
                    .map(|(i, c)| format!("{} {c}", keys[i]))
                    .collect();
                f.render_widget(
                    Paragraph::new(format!("Category: {}  (Esc: cancel)", options.join("  "))).bold(),
                    foot,
                );
            }
            Prompt::None if !self.msg.is_empty() => {
                f.render_widget(Paragraph::new(self.msg.clone()).bold(), foot)
            }
            Prompt::None => f.render_widget(
                Paragraph::new(
                    "j/k move  t transfer  x leave out  space toggle  c category  e rename  m the mail too  \
                     d delete mail  o open  / filter  v view  T/X all shown  q quit",
                )
                .dark_gray(),
                foot,
            ),
        }
    }
}
