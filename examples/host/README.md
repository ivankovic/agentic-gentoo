# An example host directory

A machine's own files live outside this public repository, in a private git checkout (for
example `~/src/<private repo>/hosts/<name>`). `~/.config/deck/host-dir` on the machine names that
directory, for `deploy.sh` and the deck tools; `DECK_HOST_DIR` overrides it.

What is in it:

| Path | What |
|------|------|
| `inherit` | the layers of this repository the machine takes ([inherit](inherit)) |
| `etc/`, `portage/`, `home/`, `usr-local/` | its own files, deployed as the layers' are: identity (`etc/hostname`), disks (`etc/fstab`, `etc/kernel/cmdline`, `etc/dracut.conf.d/`), the recovery's `etc/deck-recovery/host.conf`, firewall, `portage/make.conf`, CPU flags, personal settings (git's `[user]` in `home/.config/git/config`, mail accounts and signatures) |
| `review.toml` | what `deck review` reviews and with which agent ([review.toml](review.toml)) |
| `upstream.toml` | local patches on their way upstream (`deck patches`) |
| `README.md`, `runbook.md`, `state/` | the machine's hardware, install record and package state: records, not deployed |

`deploy.sh` checks before it installs that the directory is this machine's (the root
filesystem's UUID in its `etc/fstab`, else `etc/hostname`), so one machine's files don't land on
another.
