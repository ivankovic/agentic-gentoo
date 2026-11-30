//! `deck mail view`: reading and writing mail in the terminal, over notmuch (it was the view, Marko's
//! Mail Machine, until 2026-11-29). Tags it changes reach Gmail through `deck-mail sync`, as
//! anything else's do.

pub mod addresses;
pub mod app;
pub mod archive;
pub mod compose;
pub mod config;
pub mod notmuch;
pub mod render;
pub mod screen;
pub mod ui;

use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use std::time::Duration;

/// Where something of the view's is: its new place, or mmm's while only that one is there.
pub fn moved(new: std::path::PathBuf, old: std::path::PathBuf) -> std::path::PathBuf {
    if !new.exists() && old.exists() { old } else { new }
}

/// What mmm kept, moved to deck-mail's folders once: its signatures, and its state (drafts, the
/// outbox, languages) when no mail waits in its outbox, whose timer names the old place. Until
/// then the old places are used as they are.
pub fn migrate() {
    let moves = [
        (compose::old_config_dir().join("signatures"), {
            let c = std::env::var_os("XDG_CONFIG_HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| {
                    std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
                });
            c.join("deck-mail/signatures")
        }),
        (
            compose::old_state_dir(),
            compose::old_state_dir().with_file_name("deck-mail").join("view"),
        ),
    ];
    for (i, (old, new)) in moves.iter().enumerate() {
        if !old.exists() || new.exists() {
            continue;
        }
        let waiting = i == 1
            && std::fs::read_dir(old.join("outbox")).is_ok_and(|mut d| {
                d.any(|e| e.is_ok_and(|e| e.file_name().to_string_lossy().contains(".eml")))
            });
        if waiting {
            continue;
        }
        if let Some(dir) = new.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::rename(old, new);
    }
}

pub fn run(args: &[String]) -> Result<()> {
    migrate();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "deck mail view [notmuch query]: read and write mail; ? in it explains what is selected, ? twice lists every key.\ndeck mail view addresses PREFIX: the people to complete an address with, best first (the editor's Tab)."
        );
        println!(
            "Searches along the top: {} (Name = query, a line each).",
            config::path().display()
        );
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("addresses") {
        return addresses::print(&args[1..].join(" "));
    }
    let query = (!args.is_empty()).then(|| args.join(" "));
    let mut app = app::App::new(query)?;
    let mut terminal = ratatui::init();
    let res = (|| -> Result<()> {
        while !app.quit {
            if let Some(d) = app.edit.take() {
                // The editor gets the terminal; the view comes back when it exits. The draft is kept
                // first, so it's in Drafts should the view not come back.
                let line = d.write()?;
                let _ = d.save();
                ratatui::restore();
                let editor = std::env::var("VISUAL")
                    .or_else(|_| std::env::var("EDITOR"))
                    .unwrap_or_else(|_| "nvim".into());
                let mut cmd = std::process::Command::new(&editor);
                cmd.arg(format!("+{line}"));
                // nvim and vim: Tab completes addresses on the To, Cc and Bcc lines.
                if let Some(script) = editor_script(&editor) {
                    cmd.arg("-c").arg(format!("source {}", script.display()));
                }
                let ok = cmd.arg(&d.file).status().is_ok_and(|s| s.success());
                terminal = ratatui::init();
                terminal.clear()?;
                app.edited(d, ok);
            }
            terminal.draw(|f| ui::draw(f, &mut app))?;
            // New mail or tags from the sync timer show up within a couple of seconds; a mail
            // in its minute counts down by the second.
            let counting = app.pending.iter().any(|p| p.fate == compose::Fate::Waiting);
            let wait = if counting { 1 } else { 2 };
            if event::poll(Duration::from_secs(wait))? {
                if let Event::Key(k) = event::read()?
                    && k.kind == KeyEventKind::Press
                {
                    app.key(k);
                }
            } else {
                app.tick();
            }
        }
        Ok(())
    })();
    ratatui::restore();
    res
}

/// The editor's address completion, written where the editor can source it, for nvim and vim.
fn editor_script(editor: &str) -> Option<std::path::PathBuf> {
    let name = std::path::Path::new(editor.split_whitespace().next()?)
        .file_name()?
        .to_str()?;
    if !matches!(name, "nvim" | "vim" | "vi") {
        return None;
    }
    let me = std::env::current_exe().ok()?;
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("deck-mail");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("draft.vim");
    std::fs::write(&path, addresses::vim_script(&me.to_string_lossy())).ok()?;
    Some(path)
}
