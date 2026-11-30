# Email on deck

Status (2026-10-14): running. First sync done (Gmail throttles the last few); sync both ways:
flags by mbsync, archive and delete by deck-mail over Gmail's IMAP. Accounts: a personal Gmail
account (28,060 messages) and a Google Workspace account on the user's own domain (43,221
messages); more may follow. Addresses stay out of the repo. Disk: 323 GB free on `/home`.

## Decided

- **Offline**: a full local copy of every account, readable and searchable without a connection;
  mail written offline is sent when back online.
- **Everything syncs**: all history, promotions included; Spam too since 2026-10-21, so Gmail's
  verdicts and yours meet (see "Spam and the screener").
- **One view over all accounts**, plus each account on its own.
- **No Google Cloud OAuth client**: IMAP and SMTP with an **app password** per account.
- **No Gmail labels to sync**: only Gmail's built-ins are in use. Inbox, Starred, read/unread,
  Sent, Drafts and Trash map onto IMAP; the inbox tabs (Primary, Social, Promotions, Updates,
  Forums) exist only in Gmail's own apps. So mbsync loses nothing that matters, and the
  label-aware sync tool once considered isn't needed (see the end).
- Tools through Portage; building and patching are acceptable.

## Setup

```
gmail ────┐ mbsync ┌→ ~/Mail/gmail/      ┐
          │ (every │                     ├→ notmuch → aerc: "All" + one tab per account
workspace ┘ 5 min) └→ ~/Mail/ivankovic/  ┘
                                                 aerc → msmtpq → the right account's SMTP
```

| Layer | Tool | Package |
|---|---|---|
| Sync | mbsync, a user timer every 5 min | `net-mail/isync` (stable) |
| Index, tags, search | notmuch, one database over `~/Mail` | `net-mail/notmuch` (0.39 stable) |
| Reader | aerc: "All" tab (combined inbox, unread, flagged, sent) + one tab per account | `mail-client/aerc` (`~amd64`) |
| Reader, to come | `deck mail view` ([tools/deck-mail](../../tools/deck-mail/)): reads and writes, signature by language, a minute to take a mail back; aerc stays until it has proved itself | `mail-client/deck-mail` (local overlay, live) |
| Send | msmtp: picks the account by the From address (`--read-envelope-from`); `msmtpq` queues mail written offline | `mail-mta/msmtp` (`~amd64` for current) |
| Secrets | app passwords in `pass` (GPG; gpg-agent caches the passphrase) | `app-admin/pass` (stable) |
| HTML, images | `w3m` renders HTML as text; `chafa` shows image attachments as sixel in aerc's viewer; `:open` sends anything to Firefox or `imv` | `www-client/w3m`, `media-gfx/chafa`, `media-gfx/imv` (stable) |

### Files

| Where | What |
|---|---|
| `deck-mail` ([tools/deck-mail](../../tools/deck-mail/src/main.rs), `mail-client/deck-mail`) | all of it, in Rust since 2026-11-29: `view` reads and writes (it was mmm); `config` writes each account's config; `sync` (the timer) pushes deck's changes to Gmail, fetches, indexes, sends the queue, then runs the archive; `unlock` asks for the GPG passphrase; `send` is the outgoing command (msmtpq); `top`, `filter`, `screener`, `why`, `unsubscribe`; the family archive (`archive`, `review`, `mail`, `pdfs`, `file`, `naming`) |
| `~/.config/deck-mail/accounts` | on deck only, not in the repo: one line per account, `name address Your Name`; the first is the default sender. After a change: `deck-mail config` |
| generated from it | `~/.config/isyncrc`, `~/.config/msmtp/config`, `~/.config/notmuch/default/config`, `~/.config/aerc/accounts.conf` |
| `home/.config/aerc/` | `aerc.conf`; `all.map`, the "All" tab's searches |
| `home/.config/notmuch/default/hooks/post-new` | tags from Gmail folders: `inbox`, `sent`, `draft`, `deleted` |
| `home/.config/systemd/user/deck-mail.{service,timer}` | `deck-mail sync` 1 min after login, then 5 min after each sync ends |
| `~/.gnupg/gpg-agent.conf` | cache times, set by `deck-mail config`: the passphrase stays cached while used, at most 12 h |
| `portage/package.{use,accept_keywords}/mail` | aerc with notmuch (`~amd64`); pass and imv without X |
| `pass`: `mail/<name>` | each account's app password |

Mail is in `~/Mail/<name>/{INBOX,All,Sent,Drafts,Trash}`; the notmuch index in `~/Mail/.notmuch`,
its own subvolume (out of the snapshots: `notmuch new` rebuilds it). msmtpq's queue and log, and
deck-mail's own state, in `~/.local/state/deck-mail/`. msmtp is the stable 1.8.32; nothing
newer is needed.

**The passphrase**: the timer never asks for it. When gpg-agent doesn't have it (after login,
after 12 h), the sync notifies once ("Mail sync is waiting") and skips; `deck-mail unlock`, or a
`deck-mail sync` in a terminal, asks for it. Sending from aerc asks for it itself if needed;
mail that can't go out waits in the queue for the next sync.

### Gmail over IMAP

Per account, mbsync syncs `INBOX`, `[Gmail]/All Mail`, `[Gmail]/Sent Mail`, `[Gmail]/Drafts` and
`[Gmail]/Trash`. A message in several folders is one message to notmuch.

| Gmail | notmuch |
|---|---|
| Inbox | `inbox` tag (both ways) |
| Starred | `flagged` tag (both ways, maildir flag) |
| read / unread | `unread` tag (both ways, maildir flag) |
| Sent, Drafts | `sent`, `draft`, from their folders |
| Trash | `deleted` |
| inbox tabs | not visible over IMAP; local rules instead (below) |

mbsync (`Sync PullNew PullGone Flags`, `Expunge Near`) brings Gmail's state down and carries
flags both ways; it never uploads or deletes messages on Gmail. The `post-new` hook sets
`inbox`, `draft` and `deleted` from the folders, so whatever Gmail does shows here.

From deck (aerc: `d` delete, `a` archive; `home/.config/aerc/binds.conf`):

- **Read/unread and starred**: notmuch `synchronize_flags` keeps maildir flags and tags in step;
  mbsync carries the flags.
- **Archive** = remove `inbox`. `deck-mail sync`, before mbsync, takes the Inbox label off in
  Gmail (`UID STORE -X-GM-LABELS (\Inbox)`, found by Message-ID with `X-GM-RAW rfc822msgid:`);
  mbsync then brings the INBOX copy's disappearance down.
- **Delete** = tag `deleted`. `deck-mail sync` moves it from All Mail to the Bin (`UID MOVE`);
  Gmail keeps the Bin 30 days. Undelete in Gmail. A message in both accounts (mail between
  them) goes in both.
- Neither depends on Gmail's IMAP expunge settings. aerc's own `:delete`/`:archive` are rebound:
  they'd only touch deck's files.
- If Gmail can't be reached, the whole sync waits (the hook would otherwise put `inbox` and
  `deleted` back as the folders say). A tag changed while a sync runs can still be undone by
  it; do it again.
- A message Gmail refuses to act on, or doesn't have, is tried at five syncs and then left as it
  is there, with one notification (`~/.local/state/deck-mail/push.json` counts the tries); an
  account where Gmail refused something isn't synced that time, the others are.

### Finding what to clean up

`deck-mail top [N] [query]` lists the N (default 50) most frequent senders, sender domains and
subjects among received mail (`not tag:sent`; deleted and spam left out), each with its message
count and the month of the newest one: a sender with hundreds of messages and nothing newer than
last year is a candidate. Subjects have Re:/Fwd: removed and numbers shown as `#`, so "Invoice 1234"
and "Invoice 1240" count together. The sender lines are notmuch searches: `notmuch tag +deleted --
from:…` (or in aerc, search, select all and `d`) puts them in Gmail's Bin at the next sync.

### PDFs to the family archive

`deck-mail archive` copies PDFs from mail into a family-archive folder on the file server over
WebDAV (with deck's client certificate), each where its category and name say
(`{year}/{month}/{day}-{category} - {name}`, hyphenated), and keeps a copy in `~/Documents/Arhiva`.
`deck-mail sync` runs it after each `notmuch new`. Where it all is: `~/.config/deck-mail/archive`
(on deck only). It is Rust since 2026-11-29 (tools/deck-mail), the same as the Python it replaced: on
every PDF in mail the two gave the same sha256, state, name and place. Nextcloud (its tags) is no
longer supported: `server webdav` only.

- **Nothing goes unasked**: each PDF waits until it's been chosen, in deck mail view (`t` file it as a
  category and name, `x` leave it out, `u` undoes) or in `deck-mail review` (every PDF at once,
  as for the backfill). Until then its mail is tagged `pdf-waiting`: the view's Waiting tab, ☁ in
  the list. The next sync sends what was chosen.
- **The mail itself**: `P` in deck mail view (on the message being read), `m` in review (on a PDF's
  message) or `deck-mail mail ID` makes the mail a PDF, as a mail program shows it: From, To,
  Date, Subject and the attachments' names above its HTML or text, dated by the mail (WeasyPrint,
  A4). It's made once, kept in `~/.local/state/deck-mail/mail/`, and the message tagged
  `mail-pdf`; from there it is one more PDF of the message, filed or left out like the others
  (its name is the subject). Pictures come only from the mail itself: those on the web (logos,
  and the pixels that tell the sender a mail was opened) only with `images remote` in the archive
  config; nothing on deck is ever read into it. Esc in the view's form, or `u`, takes it back
  (`deck-mail mail ID --forget`), until it's sent.
- **Suggestions**: the sender and file name lines in `~/.config/deck-mail/archive-names` (on deck
  only: the senders are personal; `sender regex | file regex | category | name`, `{1}` for a
  group) only fill in `t`'s form, so a known bill is `t`, Enter. Choices are `sha256:` lines
  in the same file, at the top; a tag `noarchive` keeps a whole message out.
- **Categories**: `~/.config/deck-mail/categories`, one a line, at most 12 (on deck only); without
  it a general built-in list.
- **Once each**: a message done is tagged `archived`; the PDFs sent are remembered by their
  SHA-256 (`~/.local/state/deck-mail/archive.json`), so the same PDF in two messages or two
  accounts goes once. Nothing on the server is overwritten: a name taken gets " (2)" (or -2).
- **Credentials**: the WebDAV password in `pass` under the name the config gives, and the client
  certificate (`cert`, a PEM file with its key).
- `deck-mail archive --dry-run` lists what would go where, and what waits, without the password
  or any upload. deck mail view asks `deck-mail pdfs` what became of a thread's PDFs, and records a choice
  with `deck-mail file`.

### Spam and the screener

Gmail filters spam before deck-mail sees anything; this adds three things after it (2026-10-21).

- **Telling Gmail.** `!` in deck mail view tags the thread `spam`; the next sync moves it to Gmail's Spam,
  which is Gmail's "Report spam": its filter learns, for every device. Gmail's Spam folder is
  synced, so what Gmail calls spam is `spam` here too (the view's Spam tab, key 0), and `!` there takes
  a message out, back to the inbox. Spam wins over delete.
- **The screener.** New mail from a sender you don't know gets `screener` and waits in the view's
  Screener tab instead of its Inbox. Gmail isn't told: it stays in the inbox there, so the phone
  still shows it. Known: anyone you wrote to, an `allow` line in `~/.config/deck-mail/senders`, or
  a sender whose mail you kept from before the screener started (its first run; a Date header
  can't backdate a sender in). `A` lets the sender in, `B` blocks them (their mail goes to the
  Bin, now and later); `u` undoes either. Lines can name a whole `@domain`.
- **Suspect.** `suspect` (also in the Screener tab, ⚠ in the list, the reason in the view's footer)
  when Gmail's DMARC check failed (or SPF failed with no DKIM signature that passed), when the
  sender's domain is one letter off a domain you know or written in another script (punycode),
  when bogofilter calls it spam, or when an optional language model does; mail from an `allow`ed
  sender is not given to either, so only DMARC or a lookalike domain marks it. bogofilter
  (`mail-filter/bogofilter`) learns once a day from `spam` and from mail you kept (not deleted,
  screened or suspect), in `~/.local/state/deck-mail/bogofilter`; it gives no verdicts until it has
  50 spam and 200 others. The language model is asked only about new senders the other checks
  left unsure, at most five a sync, and only if `~/.config/deck-mail/filter` names an
  OpenAI-compatible endpoint (llama.cpp, ollama): a machine of yours, since the mail goes to it.

`deck-mail filter` does the screening, from notmuch's post-new hook, on new mail in the inbox; why
each mail was screened is kept for 90 days in `~/.local/state/deck-mail/filter.json`.

**Unsubscribing**: `U` in deck mail view reads the mail's `List-Unsubscribe`: a one-click request (RFC 8058,
an HTTPS POST that deck-mail sends; logged in `unsubscribed.log`), else a mail to write, else the
list's page in the browser. `U` again does it.

### Promotions and other bulk mail

All of it comes to disk. To keep it out of the way:

- **Gmail filter** per account: `category:promotions` → *Skip the Inbox* (and "also apply to
  matching conversations" for the existing ones). They stay in All Mail, so they're synced and
  searchable, but out of the inbox everywhere, on the phone too.
- **Local rules** in the notmuch `post-new` hook: tag bulk mail by its headers
  (`List-Unsubscribe`, `Precedence: bulk`, `List-Id`) as `promotions` or `lists`; aerc's views
  leave those out of the inbox. Rules live in the repo and can grow.

### First sync

Gmail allows about 2.5 GB of IMAP download per account per day: a large account takes more than
a day the first time. mbsync resumes where it stopped, so the timer just keeps going. Check each
account's size first (Google storage page). Maildir is many small files: fine on btrfs with zstd;
the notmuch index adds a fraction on top (to measure). Mail stays in the hourly snapshots: it
churns little.

### Adding an account

One block each in the mbsync, msmtp and aerc configs and one password in `pass`; notmuch picks up
the new folder by itself. A non-Google account is the same, minus the Gmail folder names.

## Steps

The user, per account, before setup (about 15 minutes):

1. 2-Step Verification on; an app password (myaccount.google.com → Security).
2. The Workspace account: in the Workspace admin console, IMAP enabled for users and app passwords
   allowed.
3. Gmail settings → Forwarding and POP/IMAP: IMAP on (the expunge settings don't matter).
   Gmail names its folders in the account's language (British English: Trash is `[Gmail]/Bin`);
   `deck-mail config` finds them by their IMAP special-use flags.
4. The promotions filter above, applied to existing conversations.
5. Note the account's size.

Then on deck:

1. ~~Keywords and packages; a GPG key, `pass init`, the two app passwords
   (`pass insert mail/<name>`)~~ (2026-10-14).
2. ~~Configs: deck-mail, aerc, notmuch hook, the sync timer~~ (2026-10-14).
3. ~~A first sync pulling only, then both ways~~ (2026-10-14). The accounts held far less than
   the sizes noted above: 17,343 and 1,901 messages in All Mail.
4. A maintenance-tile line when sync has been failing for an hour (`~/.local/state/deck-mail/synced`
   is touched after each good sync).

## Other options considered

| Instead of | Considered | Why not now |
|---|---|---|
| mbsync | lieer (Gmail API, labels as tags) | needs a Google Cloud OAuth client |
| mbsync | OfflineIMAP (`synclabels`) | slow, old, not in Portage; labels not needed |
| notmuch | mu | folder model, Emacs-centred |
| aerc | neomutt | most mature, but much more configuration; weaker images |
| aerc | alot, notmuch-vim, Emacs (notmuch.el, mu4e) | smaller; vim has no images; Emacs is Emacs |
| app passwords | OAuth2 (`cyrus-sasl-xoauth2`, a token helper) | needs a Google Cloud OAuth client |

**Gmail-label-aware IMAP sync** (designed 2026-10-14, shelved): Gmail's IMAP has `X-GM-EXT-1`,
with permanent message IDs (`X-GM-MSGID`), thread IDs, labels readable and writable
(`X-GM-LABELS`), Gmail search (`X-GM-RAW`) and CONDSTORE for "what changed". A Python tool could
sync only All Mail and map labels to tags both ways (three-way merge against the last-synced
state, never deleting permanently, read-only phase first). Not needed while only Gmail's built-in
labels are in use; worth revisiting if custom labels or the inbox tabs as tags become wanted
(`X-GM-RAW "category:promotions"` would give the tabs).
