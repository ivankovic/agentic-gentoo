# deck-mail

Mail on deck, one program: `deck mail view` reads and writes mail in the terminal, over notmuch
(it was mmm, Marko's Mail Machine, until 2026-11-29); the rest of `deck-mail` (the family archive,
sync with Gmail) is here too
([hosts/deck/email.md](../../hosts/deck/email.md)). mmm's config and state moved to deck-mail's
folders the first time `deck mail view` ran; drafts keep their names (`…@mmm`, `~/Mail/mmm-drafts`).

```sh
deck mail view                     # the searches from ~/.config/deck-mail/searches, the first one open
deck mail view from:hep date:1y..  # one notmuch query
```

`?` explains what is selected and the keys that work on it; `?` again lists every key.

## What it does

- **Searches** along the top, `1`–`9` and `0`, from `~/.config/deck-mail/searches` (`Name = notmuch query`, a
  line each), with how many need you (unread, or a PDF waiting). `/` types any notmuch query.
- **The list**: threads, newest first, loaded 200 at a time as the cursor nears the end.
- **A thread**: every message, HTML as text (`H` for the plain text, where there is one),
  quotes and signatures dimmed. Reading starts at the first unread message.
- **Links and attachments** are what `Tab` / `Shift+Tab` move between. The footer shows where a
  link goes; behind a tracking or safe-links redirect, where it leads on to. A link whose
  text names one site and whose target is another is marked ⚠. `Enter` opens (http, https and
  mailto links through `xdg-open`, no other kind; attachments with their program from
  `$XDG_RUNTIME_DIR/deck-mail`), `y` copies, `w` saves an attachment to `~/Downloads`.
- **Tags**: `a` archive (`-inbox`), `d` delete (`+deleted`; again, back out), `s` star, `m`
  read/unread, `!` spam (Gmail's Spam at the next sync, which teaches Gmail; in the Spam tab, `!`
  takes it out). `u` undoes the last, on exactly the messages it changed. Opening a thread marks
  it read. `deck-mail sync` carries all of it to Gmail, as before.
- **PDFs to the family archive**: under each PDF, what became of it: in the archive
  (and where), going at the next sync, left out, or waiting. Nothing goes until it's chosen:
  `t` files it (a form with the category and name, filled in from deck-mail's rules when they
  know the sender, so a known bill is `t`, Enter), `x` leaves it out, `u` undoes. Both act on
  the focused PDF, or on the thread's only waiting one. `P` files the mail being read itself,
  as a PDF deck-mail makes of it (`deck-mail mail`); what became of it shows under its headers,
  Esc or `u` takes it back. Mail with a PDF waiting is in the
  Waiting tab and marked ☁ in the list; a tab's count is its mail that needs you, unread or
  waiting. `deck-mail sync` does the sending ([email.md](../../hosts/deck/email.md)).
- **The Screener**: new mail from senders you don't know (`?` in the list) and mail that looks like
  spam (`⚠`), from deck-mail's filter, wait in the Screener tab instead of the Inbox. Opening one
  says why in the footer. `A` lets the sender in, `B` blocks them (to the Bin, now and later); `u`
  undoes. `U` unsubscribes: it says how (one click, a mail to write, a page), `U` again does it.
  ([email.md](../../hosts/deck/email.md), "Spam and the screener".)
- **Writing**: `c` a new mail, `r` reply, `R` reply to all, `f` forward (the message being read;
  in the list, the thread's newest). The draft opens in `$VISUAL` / `$EDITOR` (nvim): headers
  (From, To, Cc, Bcc, Subject, and `Attach:` lines, one file each), then your text, then the
  quoted or forwarded mail. Who a reply goes to, from which of your addresses, `Re:` and the
  threading headers are `notmuch reply`'s; a forward carries the mail's attachments along.
- **Address completion**, in the editor (nvim, vim): `Tab` on a To, Cc or Bcc line offers the
  people whose name or address has a word starting with what you typed; `Tab` again for the
  next, `Enter` takes it. People you wrote to come first (a mail sent counts five times one
  received); no-reply addresses and your own are left out. It's `deck mail view addresses PREFIX`, over a
  list kept in `~/.cache/deck-mail/addresses` and made again (a second) when the mail has changed.
- **Drafts**: every time you come back from the editor, the draft is kept, as a message in notmuch
  (folder `~/Mail/mmm-drafts`, tag `draft`) and as JSON in `~/.local/state/deck-mail/view/drafts`. It shows
  in the Drafts tab, ✎ in the list, and a reply's draft inside its conversation. `q` on the
  review screen leaves it there; `e` resumes it (in the list, the thread's draft; in a thread,
  the message read); `D` discards it. Sending clears it away. Gmail never sees these: mbsync
  only syncs the accounts' own folders, and Gmail's drafts (from the web or phone) show as
  "a draft from Gmail", to finish there.
- **Review before it goes**: From, To, Cc, Bcc, attachments, the language and why, the text as it
  will go, and what's wrong: no recipient, an address that isn't one, a file that isn't there
  (these stop it), no subject, or "attached" / "u prilogu" / "anbei" with nothing attached.
  `e` edits again, `l` steps the language, `f` the From address, `q` keeps it as a draft, `D`
  discards it (y/n).
- **Language and signature**: the signature is `~/.config/deck-mail/signatures/hr`, `en` or `de`, used as
  written (start it with a `-- ` line for the usual separator); it goes after your text, above
  the quote. The language is the one you wrote in (whatlang, among the three); when the text is
  too short to tell, the one you last wrote to the first recipient in
  (`~/.local/state/deck-mail/view/languages`), then the one of the mail you answer, then English. A reply's
  "On … wrote:" line follows the language.
- **Sending**: `y`, and the mail goes a minute later, from a systemd user timer that runs
  `deck-mail send` (msmtpq: queued when offline, sent by the next sync). The footer counts down;
  `u` takes it back to the review screen until then, even after leaving deck mail view and starting it
  again (the outbox file, in `~/.local/state/deck-mail/view/outbox`, is the lock: whichever of `u` and the
  timer moves it first has it). Then the mail answered is tagged `replied`, or `passed` for a
  forward, and the draft is gone. "Sent" is said when the script has handed the mail over, not
  when the minute is up. The timer doesn't outlast a logout or a reboot: a mail it left in the
  outbox, or one `deck-mail send` failed on, is shown when deck mail view starts and in the footer, and `u`
  takes it back to the review screen, where `y` sends it again. `y` on a draft already in its
  minute replaces that send; `D` on it calls the send off, and so does `e`, which resumes it.
- New mail and tag changes from elsewhere show up within two seconds (notmuch's revision is
  checked between keys).

deck mail view runs `notmuch` for everything and never writes mail files; Gmail keeps the sent copy.

## The rest of deck-mail

The same program does the rest of deck's mail ([hosts/deck/email.md](../../hosts/deck/email.md)):
`sync` (deck's archives, deletes and spam reports to Gmail over IMAP, `imap.rs` and `push.rs`, then
mbsync and notmuch), `config`, `send`, `filter` and the screener (`filter.rs`), and the family
archive (`archive.rs`, `review.rs`, `dav.rs`, `render.rs`). All of it was a Python script until
2026-11-29; the port was checked against it on deck's own mail. The tests run Gmail, a WebDAV
server and a scanner-free mail as fakes; the mail-as-PDF test needs `weasyprint` and `mutool`.

## Not yet

Images. HTML mail: not planned; mail goes as plain text.

Installed through Portage from the local overlay's live ebuild `mail-client/deck-mail`, built from
this clone (`portage/env/deck-local-source.conf`), like `deck`.
