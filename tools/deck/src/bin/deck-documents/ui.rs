//! The TUI: the archive's documents, and a new document's pages from the scanner. Scanning and
//! reading a page (OCR) run on threads and report back, so the screen never waits on them.

use crate::archive::{self, Doc, Naming};
use crate::escl::Scanner;
use crate::{Config, pdf};
use anyhow::Result;
use chrono::{Local, NaiveDate};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row, Table, TableState};
use ratatui::{DefaultTerminal, Frame};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

/// The keys that pick a category, in order: as deck-mail's review and the mail view.
const CATEGORY_KEYS: &str = "1234567890-=";

enum Msg {
    /// A page from the scanner, for the end of the list or in place of page `replace`.
    Scanned {
        replace: Option<usize>,
        result: Result<Vec<u8>, String>,
    },
    /// A page read: its text, or why it couldn't be made a PDF.
    Read {
        id: usize,
        result: Result<String, String>,
    },
}

/// What a line typed at the bottom is for.
#[derive(Clone, Copy, PartialEq)]
enum Then {
    Filter,
    Rename,
    Redate,
    ScanName,
    ScanDate,
    /// "Leave the pages unfiled? [y/N]"
    Leave,
}

#[derive(Clone, Copy, PartialEq)]
enum PickFor {
    Refile,
    Scan,
}

enum Prompt {
    None,
    Line {
        label: String,
        buf: Vec<char>,
        cursor: usize,
        then: Then,
    },
    Category(PickFor),
}

struct Page {
    id: usize,
    image: PathBuf,
    /// None while it's being read; "" when there is no text (or no OCR).
    text: Option<String>,
    error: Option<String>,
}

struct Scan {
    pages: Vec<Page>,
    cur: usize,
    date: (String, String, String),
    category: Option<String>,
    name: String,
    dpi: u32,
    color: bool,
    /// Which found date `D` takes next.
    offer: usize,
    /// A scan under way: for the end of the list (None) or in place of a page.
    scanning: Option<Option<usize>>,
    /// `w` came while pages were still being read: filed once they are.
    file_when_read: bool,
}

impl Scan {
    fn new() -> Scan {
        let today = Local::now().date_naive();
        Scan {
            pages: vec![],
            cur: 0,
            date: (
                today.format("%Y").to_string(),
                today.format("%m").to_string(),
                today.format("%d").to_string(),
            ),
            category: None,
            name: String::new(),
            dpi: 300,
            color: true,
            offer: 0,
            scanning: None,
            file_when_read: false,
        }
    }

    fn found_dates(&self) -> Vec<NaiveDate> {
        let text: Vec<&str> = self.pages.iter().filter_map(|p| p.text.as_deref()).collect();
        crate::dates::dates_in(&text.join("\n"), Local::now().date_naive())
    }
}

pub struct App {
    conf: Config,
    naming: Naming,
    docs: Vec<Doc>,
    /// The documents shown (indices into `docs`), after the filter.
    rows: Vec<usize>,
    table: TableState,
    filter: String,
    previews: HashMap<String, Vec<String>>,
    /// The last move, (where it is now, where it was), for `u`.
    undo: Option<(String, String)>,
    status: String,
    prompt: Prompt,
    scan: Option<Scan>,
    next_page: usize,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    tmp: PathBuf,
    quit: bool,
}

pub fn run(conf: Config, naming: Naming, scanning: bool) -> Result<()> {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let tmp = base.join(format!("deck-documents-{}", std::process::id()));
    std::fs::create_dir_all(&tmp)?;
    let (tx, rx) = channel();
    let mut app = App {
        docs: archive::documents(&conf.archive, &naming),
        conf,
        naming,
        rows: vec![],
        table: TableState::default().with_selected(0),
        filter: String::new(),
        previews: HashMap::new(),
        undo: None,
        status: String::new(),
        prompt: Prompt::None,
        scan: scanning.then(Scan::new),
        next_page: 0,
        tx,
        rx,
        tmp: tmp.clone(),
        quit: false,
    };
    app.refilter(None);
    let mut terminal = ratatui::init();
    let res = app.run(&mut terminal);
    ratatui::restore();
    let _ = std::fs::remove_dir_all(&tmp);
    res
}

impl App {
    fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        while !self.quit {
            while let Ok(m) = self.rx.try_recv() {
                self.message(m);
            }
            terminal.draw(|f| self.draw(f))?;
            if event::poll(Duration::from_millis(250))?
                && let Event::Key(k) = event::read()?
                && k.kind == KeyEventKind::Press
            {
                self.key(k);
            }
        }
        Ok(())
    }

    fn hyphens(&self) -> bool {
        self.naming.hyphens()
    }

    fn root(&self) -> &Path {
        &self.conf.archive
    }

    // --- the list ----------------------------------------------------------------------------

    /// The rows the filter lets through; the selection on `keep` (a path) if it is among them.
    fn refilter(&mut self, keep: Option<&str>) {
        let f = self.filter.to_lowercase();
        self.rows = (0..self.docs.len())
            .filter(|&i| {
                let d = &self.docs[i];
                f.is_empty()
                    || d.rel.to_lowercase().contains(&f)
                    || d.category
                        .as_deref()
                        .is_some_and(|c| c.to_lowercase().contains(&f))
            })
            .collect();
        let at = keep.and_then(|k| self.rows.iter().position(|&i| self.docs[i].rel == k));
        let sel = at.unwrap_or_else(|| self.table.selected().unwrap_or(0));
        self.table
            .select(Some(sel.min(self.rows.len().saturating_sub(1))));
    }

    fn reload(&mut self, keep: Option<&str>) {
        self.docs = archive::documents(&self.conf.archive, &self.naming);
        self.refilter(keep);
    }

    fn selected(&self) -> Option<&Doc> {
        self.table
            .selected()
            .and_then(|s| self.rows.get(s))
            .map(|&i| &self.docs[i])
    }

    /// Moves the selected document to where its new date, category or name puts it.
    fn refile(
        &mut self,
        date: Option<(String, String, String)>,
        category: Option<Option<String>>,
        name: Option<String>,
    ) {
        let Some(d) = self.selected().cloned() else { return };
        let (Some(year), Some(month)) = (&d.year, &d.month) else {
            self.status = "only documents in the year folders are refiled here".into();
            return;
        };
        let (y, m, day) = match &date {
            Some((y, m, day)) => (y.as_str(), m.as_str(), Some(day.as_str())),
            None => (year.as_str(), month.as_str(), d.day.as_deref()),
        };
        let category = category.unwrap_or(d.category.clone());
        let new = self
            .naming
            .place(y, m, day, category.as_deref(), name.as_deref().unwrap_or(&d.name));
        match archive::move_doc(self.root(), &d.rel, &new, self.hyphens()) {
            Ok(dst) => {
                self.status = format!("now {dst} · u undoes");
                self.undo = Some((dst.clone(), d.rel.clone()));
                self.reload(Some(&dst));
            }
            Err(e) => self.status = format!("not moved: {e:#}"),
        }
    }

    fn undo(&mut self) {
        let Some((now, was)) = self.undo.take() else {
            self.status = "nothing to undo".into();
            return;
        };
        match archive::move_doc(self.root(), &now, &was, self.hyphens()) {
            Ok(back) => {
                self.status = format!("undone: {back}");
                self.reload(Some(&back));
            }
            Err(e) => self.status = format!("not undone: {e:#}"),
        }
    }

    // --- scanning --------------------------------------------------------------------------

    fn take(&mut self, replace: Option<usize>) {
        let Some(s) = &mut self.scan else { return };
        if s.scanning.is_some() {
            self.status = "a page is being scanned already".into();
            return;
        }
        if self.conf.scanner.is_empty() {
            self.status = format!(
                "no scanner: its address goes in {} (scanner https://IP/eSCL, then deck documents check)",
                crate::config_path().display()
            );
            return;
        }
        s.scanning = Some(replace);
        let (base, pin, dpi, color, tx) = (
            self.conf.scanner.clone(),
            self.conf.scanner_cert.clone(),
            s.dpi,
            s.color,
            self.tx.clone(),
        );
        std::thread::spawn(move || {
            let result = Scanner::new(&base, pin, Duration::from_secs(90))
                .scan(dpi, color, Duration::from_secs(120))
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Scanned { replace, result });
        });
    }

    fn message(&mut self, m: Msg) {
        let Some(s) = &mut self.scan else { return };
        match m {
            Msg::Scanned { replace, result } => {
                s.scanning = None;
                let data = match result {
                    Ok(d) => d,
                    Err(e) => {
                        self.status = e;
                        return;
                    }
                };
                self.next_page += 1;
                let id = self.next_page;
                let image = self.tmp.join(format!("page-{id}.jpg"));
                if let Err(e) = std::fs::write(&image, data) {
                    self.status = format!("the page couldn't be kept: {e}");
                    return;
                }
                let page = Page {
                    id,
                    image: image.clone(),
                    text: None,
                    error: None,
                };
                match replace.filter(|&i| i < s.pages.len()) {
                    Some(i) => {
                        s.pages[i] = page;
                        s.cur = i;
                    }
                    None => {
                        s.pages.push(page);
                        s.cur = s.pages.len() - 1;
                    }
                }
                self.status = format!("page {} scanned · s the next one · w files it", s.cur + 1);
                let (langs, dpi, tx) = (self.conf.ocr.clone(), s.dpi, self.tx.clone());
                std::thread::spawn(move || {
                    let result = pdf::page(&image, &langs, dpi).map_err(|e| format!("{e:#}"));
                    let _ = tx.send(Msg::Read { id, result });
                });
            }
            Msg::Read { id, result } => {
                if let Some(p) = s.pages.iter_mut().find(|p| p.id == id) {
                    match result {
                        Ok(t) => p.text = Some(t),
                        Err(e) => {
                            p.text = Some(String::new());
                            p.error = Some(e);
                        }
                    }
                }
                if s.file_when_read && s.pages.iter().all(|p| p.text.is_some()) {
                    s.file_when_read = false;
                    self.file();
                }
            }
        }
    }

    /// `w`: the pages as one PDF, filed where its date, category and name say.
    fn file(&mut self) {
        let Some(s) = &mut self.scan else { return };
        if s.pages.is_empty() {
            self.status = "no pages yet: s scans one".into();
            return;
        }
        if s.name.is_empty() {
            self.ask("Name: ", "", Then::ScanName);
            return;
        }
        if let Some(n) = s.pages.iter().position(|p| p.text.is_none()) {
            s.file_when_read = true;
            self.status = format!("reading page {}… it's filed once the pages are read", n + 1);
            return;
        }
        if let Some((n, e)) = s
            .pages
            .iter()
            .enumerate()
            .find_map(|(n, p)| p.error.as_ref().map(|e| (n, e)))
        {
            self.status = format!("page {} couldn't be made a PDF (r scans it again): {e}", n + 1);
            return;
        }
        let (y, m, d) = s.date.clone();
        let when = NaiveDate::from_ymd_opt(
            y.parse().unwrap_or(0),
            m.parse().unwrap_or(0),
            d.parse().unwrap_or(0),
        );
        let title = match &s.category {
            Some(c) => format!("{c} - {}", s.name),
            None => s.name.clone(),
        };
        self.next_page += 1;
        let out = self.tmp.join(format!("document-{}.pdf", self.next_page));
        let pages: Vec<PathBuf> = s.pages.iter().map(|p| p.image.with_extension("pdf")).collect();
        let rel = self
            .naming
            .place(&y, &m, Some(&d), s.category.as_deref(), &s.name);
        let filed = pdf::merge(&pages, &out, &title, when, &self.tmp)
            .and_then(|()| archive::file_new(&self.conf.archive, &rel, &out, self.naming.hyphens()));
        let _ = std::fs::remove_file(&out);
        match filed {
            Ok(rel) => {
                for p in &s.pages {
                    for ext in ["jpg", "pdf", "txt"] {
                        let _ = std::fs::remove_file(p.image.with_extension(ext));
                    }
                }
                let (dpi, color) = (s.dpi, s.color);
                *s = Scan {
                    dpi,
                    color,
                    ..Scan::new()
                };
                self.status = format!("filed: {rel} · s starts the next document");
                self.reload(Some(&rel));
            }
            Err(e) => self.status = format!("not filed: {e:#}"),
        }
    }

    // --- keys ------------------------------------------------------------------------------

    fn ask(&mut self, label: &str, initial: &str, then: Then) {
        let buf: Vec<char> = initial.chars().collect();
        self.prompt = Prompt::Line {
            label: label.into(),
            cursor: buf.len(),
            buf,
            then,
        };
    }

    fn key(&mut self, k: KeyEvent) {
        match std::mem::replace(&mut self.prompt, Prompt::None) {
            Prompt::Line {
                label,
                buf,
                cursor,
                then,
            } => return self.key_line(k, label, buf, cursor, then),
            Prompt::Category(why) => return self.key_category(k, why),
            Prompt::None => {}
        }
        self.status.clear();
        if self.scan.is_some() {
            self.key_scan(k);
        } else {
            self.key_list(k);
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
                self.refilter(None);
            }
            Then::Rename if !text.is_empty() => self.refile(None, None, Some(text.into())),
            Then::Redate | Then::ScanDate => match archive::valid_date(text) {
                Some(d) if then == Then::Redate => self.refile(Some(d), None, None),
                Some(d) => {
                    if let Some(s) = &mut self.scan {
                        s.date = d;
                    }
                }
                None if text.is_empty() => {}
                None => {
                    self.status = "not a date: YYYY-MM-DD, YYYY-MM-00 or YYYY-00-00".into();
                    let label = if then == Then::Redate {
                        "Date: "
                    } else {
                        "Date of the document: "
                    };
                    self.ask(label, text, then);
                }
            },
            Then::ScanName if !text.is_empty() => {
                if let Some(s) = &mut self.scan {
                    let first = s.name.is_empty();
                    s.name = text.into();
                    if first && s.file_when_read {
                        self.file();
                    }
                }
            }
            Then::Leave => {
                if matches!(text, "y" | "Y") {
                    self.scan = None;
                }
            }
            _ => {}
        }
    }

    fn key_category(&mut self, k: KeyEvent, why: PickFor) {
        let chosen = match k.code {
            KeyCode::Esc => return,
            KeyCode::Backspace => None,
            KeyCode::Char(c) => match CATEGORY_KEYS.find(c).and_then(|i| self.naming.categories.get(i)) {
                Some(cat) => Some(cat.clone()),
                None => {
                    self.prompt = Prompt::Category(why);
                    return;
                }
            },
            _ => {
                self.prompt = Prompt::Category(why);
                return;
            }
        };
        match why {
            PickFor::Refile => self.refile(None, Some(chosen), None),
            PickFor::Scan => {
                if let Some(s) = &mut self.scan {
                    s.category = chosen;
                }
            }
        }
    }

    fn key_list(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let len = self.rows.len();
        let sel = self.table.selected().unwrap_or(0);
        let step = |by: isize| (sel as isize + by).clamp(0, len.saturating_sub(1) as isize) as usize;
        match k.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('j') | KeyCode::Down => self.table.select(Some(step(1))),
            KeyCode::Char('k') | KeyCode::Up => self.table.select(Some(step(-1))),
            KeyCode::Char('d') if ctrl => self.table.select(Some(step(15))),
            KeyCode::Char('u') if ctrl => self.table.select(Some(step(-15))),
            KeyCode::PageDown => self.table.select(Some(step(15))),
            KeyCode::PageUp => self.table.select(Some(step(-15))),
            KeyCode::Char('g') | KeyCode::Home => self.table.select(Some(0)),
            KeyCode::Char('G') | KeyCode::End => self.table.select(Some(len.saturating_sub(1))),
            KeyCode::Char('/') => {
                let f = self.filter.clone();
                self.ask("Filter: ", &f, Then::Filter);
            }
            KeyCode::Esc => {
                self.filter.clear();
                self.refilter(None);
            }
            KeyCode::Char('s') => self.scan = Some(Scan::new()),
            KeyCode::Char('r') => {
                let keep = self.selected().map(|d| d.rel.clone());
                self.previews.clear();
                self.reload(keep.as_deref());
            }
            KeyCode::Char('u') => self.undo(),
            KeyCode::Char('o') | KeyCode::Enter => {
                if let Some(d) = self.selected() {
                    let path = self.root().join(&d.rel);
                    self.status = open(&path);
                }
            }
            KeyCode::Char('e') => {
                if let Some(d) = self.selected() {
                    let name = d.name.clone();
                    self.ask("Name: ", &name, Then::Rename);
                }
            }
            KeyCode::Char('c') => {
                if self.selected().is_some() {
                    self.prompt = Prompt::Category(PickFor::Refile);
                }
            }
            KeyCode::Char('d') => {
                if let Some(d) = self.selected() {
                    let date = d.date().unwrap_or_default();
                    self.ask(
                        "Date (YYYY-MM-DD; 00 for a month or day not known): ",
                        &date,
                        Then::Redate,
                    );
                }
            }
            _ => {}
        }
    }

    fn key_scan(&mut self, k: KeyEvent) {
        let Some(s) = &mut self.scan else { return };
        let n = s.pages.len();
        match k.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                if n == 0 {
                    self.scan = None;
                } else {
                    self.ask(&format!("Leave the {n} pages unfiled? [y/N] "), "", Then::Leave);
                }
            }
            KeyCode::Char('s') => self.take(None),
            KeyCode::Char('r') if n > 0 => {
                let cur = s.cur;
                self.take(Some(cur));
            }
            KeyCode::Char('x') if n > 0 => {
                let p = s.pages.remove(s.cur);
                for ext in ["jpg", "pdf", "txt"] {
                    let _ = std::fs::remove_file(p.image.with_extension(ext));
                }
                s.cur = s.cur.min(s.pages.len().saturating_sub(1));
            }
            KeyCode::Char('j') | KeyCode::Down => s.cur = (s.cur + 1).min(n.saturating_sub(1)),
            KeyCode::Char('k') | KeyCode::Up => s.cur = s.cur.saturating_sub(1),
            KeyCode::Char('J') if s.cur + 1 < n => {
                s.pages.swap(s.cur, s.cur + 1);
                s.cur += 1;
            }
            KeyCode::Char('K') if s.cur > 0 => {
                s.pages.swap(s.cur, s.cur - 1);
                s.cur -= 1;
            }
            KeyCode::Char('o') if n > 0 => {
                let image = s.pages[s.cur].image.clone();
                self.status = open(&image);
            }
            KeyCode::Char('d') => {
                let (y, m, d) = s.date.clone();
                self.ask(
                    "Date of the document (YYYY-MM-DD; 00 if not known): ",
                    &format!("{y}-{m}-{d}"),
                    Then::ScanDate,
                );
            }
            KeyCode::Char('D') => {
                let found = s.found_dates();
                if found.is_empty() {
                    self.status = "no dates found in the pages (yet)".into();
                } else {
                    let f = found[s.offer % found.len()];
                    s.offer += 1;
                    s.date = (
                        f.format("%Y").to_string(),
                        f.format("%m").to_string(),
                        f.format("%d").to_string(),
                    );
                }
            }
            KeyCode::Char('c') => self.prompt = Prompt::Category(PickFor::Scan),
            KeyCode::Char('e') => {
                let name = s.name.clone();
                self.ask("Name: ", &name, Then::ScanName);
            }
            KeyCode::Char('m') => s.color = !s.color,
            KeyCode::Char('R') => {
                s.dpi = match s.dpi {
                    200 => 300,
                    300 => 600,
                    _ => 200,
                }
            }
            KeyCode::Char('w') => self.file(),
            _ => {}
        }
    }

    // --- drawing ---------------------------------------------------------------------------

    fn draw(&mut self, f: &mut Frame) {
        let [head, body, foot] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(3), Constraint::Length(1)])
                .areas(f.area());
        if self.scan.is_some() {
            self.draw_scan(f, head, body);
        } else {
            self.draw_list(f, head, body);
        }
        self.draw_footer(f, foot);
    }

    fn draw_list(&mut self, f: &mut Frame, head: Rect, body: Rect) {
        let sel = self.table.selected().unwrap_or(0);
        let mut title = format!(
            " {} documents in {}",
            self.docs.len(),
            self.conf.archive.display()
        );
        if !self.filter.is_empty() {
            title += &format!("   filter: {}", self.filter);
        }
        title += &format!(
            "   {}/{}",
            if self.rows.is_empty() { 0 } else { sel + 1 },
            self.rows.len()
        );
        f.render_widget(Paragraph::new(title).reversed(), head);
        let preview_h = (body.height / 3).clamp(4, 14);
        let [list, preview] =
            Layout::vertical([Constraint::Min(3), Constraint::Length(preview_h)]).areas(body);
        let rows = self.rows.iter().map(|&i| {
            let d = &self.docs[i];
            let date = d
                .date()
                .unwrap_or_else(|| d.rel.split('/').next().unwrap_or("").to_string());
            Row::new([
                Cell::from(date),
                Cell::from(d.category.clone().unwrap_or_default()).fg(Color::Cyan),
                Cell::from(d.name.clone()),
            ])
        });
        let table = Table::new(
            rows,
            [
                Constraint::Length(10),
                Constraint::Length(12),
                Constraint::Min(10),
            ],
        )
        .column_spacing(2)
        .row_highlight_style(Style::new().reversed());
        f.render_stateful_widget(table, list, &mut self.table);
        if let Some(rel) = self.selected().map(|d| d.rel.clone()) {
            let path = self.conf.archive.join(&rel);
            let text = self
                .previews
                .entry(rel.clone())
                .or_insert_with(|| pdf::first_page_text(&path));
            let mut lines = vec![
                Line::from("─".repeat(preview.width as usize)).dark_gray(),
                Line::from(rel).cyan(),
            ];
            lines.extend(text.iter().map(|l| Line::from(format!("  {l}")).dark_gray()));
            f.render_widget(Paragraph::new(lines), preview);
        }
    }

    fn draw_scan(&self, f: &mut Frame, head: Rect, body: Rect) {
        let Some(s) = &self.scan else { return };
        let scanner = if self.conf.scanner.is_empty() {
            "none set"
        } else {
            &self.conf.scanner
        };
        let mut title = format!(
            " New document · {} {} dpi · scanner: {scanner}",
            if s.color { "colour" } else { "grey" },
            s.dpi
        );
        if s.scanning.is_some() {
            title += "   · scanning…";
        }
        f.render_widget(Paragraph::new(title).reversed(), head);
        let [pages, form] = Layout::horizontal([Constraint::Length(22), Constraint::Min(20)]).areas(body);
        let mut left = vec![
            Line::from(""),
            Line::from(format!(" Pages ({})", s.pages.len())).bold(),
        ];
        for (i, p) in s.pages.iter().enumerate() {
            let state = match (&p.text, &p.error) {
                (None, _) => "reading…".to_string(),
                (_, Some(_)) => "error".into(),
                (Some(t), _) if !t.trim().is_empty() => format!("{} words", t.split_whitespace().count()),
                _ => "scanned".into(),
            };
            let line = Line::from(format!(" {:>2} {state:<16}", i + 1));
            left.push(if i == s.cur { line.reversed() } else { line });
        }
        if s.pages.is_empty() {
            left.push(
                Line::from(if s.scanning.is_some() {
                    " scanning…"
                } else {
                    " s scans one"
                })
                .dark_gray(),
            );
        } else if s.scanning.is_some() {
            left.push(Line::from(" scanning…").yellow());
        }
        f.render_widget(Paragraph::new(left), pages);
        let (y, m, d) = &s.date;
        let field = |k: &'static str, v: String| Line::from(vec![Span::raw(k).bold(), Span::raw(v).cyan()]);
        let mut right = vec![
            Line::from(""),
            field("Date      ", format!("{y}-{m}-{d}")),
            field("Category  ", s.category.clone().unwrap_or_else(|| "—".into())),
            field(
                "Name      ",
                if s.name.is_empty() {
                    "—".into()
                } else {
                    s.name.clone()
                },
            ),
            Line::from(if s.name.is_empty() {
                "→ (e names it)".to_string()
            } else {
                format!(
                    "→ {}",
                    self.naming.place(y, m, Some(d), s.category.as_deref(), &s.name)
                )
            })
            .dark_gray(),
            Line::from(""),
        ];
        let found = s.found_dates();
        if !found.is_empty() {
            let list: Vec<String> = found
                .iter()
                .take(6)
                .map(|d| d.format("%d.%m.%Y").to_string())
                .collect();
            right.push(Line::from(format!("Dates in it (D takes the next): {}", list.join(", "))).yellow());
            right.push(Line::from(""));
        }
        if let Some(p) = s.pages.get(s.cur) {
            if let Some(e) = &p.error {
                right.push(Line::from(format!("page {}: {e}", s.cur + 1)).red());
            }
            if let Some(t) = &p.text {
                right.extend(
                    t.lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .map(|l| Line::from(l.to_string()).dark_gray()),
                );
            }
        }
        f.render_widget(Paragraph::new(right), form);
    }

    fn draw_footer(&self, f: &mut Frame, area: Rect) {
        match &self.prompt {
            Prompt::Line {
                label, buf, cursor, ..
            } => {
                let text: String = buf.iter().collect();
                f.render_widget(
                    Paragraph::new(Line::from(vec![Span::raw(label.clone()).bold(), Span::raw(text)])),
                    area,
                );
                let x = area.x + (label.chars().count() + cursor) as u16;
                f.set_cursor_position((x.min(area.right().saturating_sub(1)), area.y));
            }
            Prompt::Category(_) => {
                let keys: Vec<char> = CATEGORY_KEYS.chars().collect();
                let options: Vec<String> = self
                    .naming
                    .categories
                    .iter()
                    .enumerate()
                    .map(|(i, c)| format!("{} {c}", keys[i]))
                    .collect();
                let line = format!("Category: {}   ⌫ none · Esc cancel", options.join("  "));
                f.render_widget(Paragraph::new(line).bold(), area);
            }
            Prompt::None if !self.status.is_empty() => {
                f.render_widget(Paragraph::new(self.status.clone()).bold(), area);
            }
            Prompt::None => {
                let help = if self.scan.is_some() {
                    "s scan page · r rescan · x remove · J/K move · o view · d date · D date found · c category · e name · m colour · R dpi · w file it · q back"
                } else {
                    "j/k move · o open · e rename · c category · d date · u undo · / filter · s scan a new one · r reload · q quit"
                };
                f.render_widget(Paragraph::new(help).dark_gray(), area);
            }
        }
    }
}

/// Opens a file with its program, apart from the terminal; returns what to say.
fn open(path: &Path) -> String {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    match Command::new("xdg-open")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
    {
        Ok(_) => format!(
            "opened {}",
            path.file_name().unwrap_or_default().to_string_lossy()
        ),
        Err(e) => format!("not opened: {e}"),
    }
}
