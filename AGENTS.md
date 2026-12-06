# AGENT.md — how this repository is worked on (notes from a working session)

Written after surveying the whole repo, fixing its known gaps, and repairing two
status-bar checks end to end. Everything below was verified by running it.

## What this repository is

Public tooling and configuration for Gentoo hosts with an agent in the loop:

- `layers/<name>/` — the generic files (base, desktop, laptop, email, apps), laid out like the
  system (`home etc portage usr-local recovery`). Nothing machine-specific or personal: a
  host's own files (identity, disks, firewall, make.conf, git identity, mail accounts,
  review.toml, its runbook) live in its directory in a private repository (`~/src/infra/hosts/
  <host>` here), whose `inherit` file names the layers it takes. `examples/host` shows one.
  The secrets scan refuses anything new under `hosts/`.
- `deploy.sh [host] [diff|apply|list|untracked]` — installs a host's tracked files (its own,
  then what it inherits) onto the system; never deletes. The host directory comes from
  `DECK_HOST_DIR`, else `~/.config/deck/host-dir` (which the deck tools read too).
  `apply` asks first, backs up what it overwrites, validates a new `/etc/fstab` and PAM
  modules, and uses sudo for everything outside `~`. Commit before applying: uncommitted
  files are marked "NOT COMMITTED", and the repo's rule is to install reviewed commits only.
- `tools/deck` and `tools/deck-mail` (Rust) — the machine's own programs, built on the host
  by the local overlay's live ebuilds from this clone (`portage/env/deck-local-source.conf`, a host's
  own file: it names the user's home; `examples/host` has one).
- `.githooks/scan-secrets` + CI — keep secrets and private details out of this public repo
  (paths, token patterns, credential assignments, private addresses, EXIF, …).
- `tests/run.sh` — every test: `tests/*/` plus `cargo test` in both crates. No root, no network.

## Working on it (verified commands)

- Tests: `bash tests/run.sh`. Rust per crate: `cargo test`, `cargo fmt --check`,
  `cargo clippy --all-targets -- -D warnings` in `tools/deck` and `tools/deck-mail`.
- Shell lint: `shellcheck --severity=warning` over every `git ls-files` file with a bash
  shebang (CI runs a pinned shellcheck and fails on any warning). Python:
  `ruff check --isolated --select F,E9`. `bash -n` over the shell files.
- Scan the repo yourself: `PATH=/usr/bin:/bin .githooks/scan-secrets --range HEAD`. The leading
  PATH matters: the `git` first on this machine's PATH is the guarded wrapper
  (`/usr/local/bin/git`), which refuses to run in a repository it does not trust.
- CI (`.github/workflows/ci.yml`) mirrors all of the above, plus gitleaks and the repo's own
  scanner over the whole history on every push.

## Gotcha: the host git guard and the drift check

`git` on PATH is a wrapper that refuses to run in a repository whose `.git/config`, hooks or
layout changed since the last `git trust`. After editing anything under `.githooks/` (or the
repo's git config), review the diff that `git status` prints, then run `git trust` in the repo.
Otherwise every `git` call fails, and `deck-attention`'s drift check reports
`check failed: drift` — which shows in the status bar as the deck segment's "1 to look at".

## Gotcha: running privileged steps from the agent (the foot-window recipe)

The agent shell has no tty, so `sudo` fails with "a terminal is required". To run a script
that needs sudo passwords:

1. Write the script with explicit prompts: `sudo -v` before local privileged steps (later
   sudo calls on the same tty reuse the ticket), `ssh -tt <host>` for remote sudo.
2. Run it inside a foot window **under `script`**: a foot child spawned directly has no
   controlling terminal, so sudo reads stdin and fails with "Sorry, try again" instead of
   prompting. Wrapper: `script -qec 'bash /tmp/fix.sh' /dev/null`.
3. Spawn foot detached from the agent harness (or it gets reaped when the spawning command
   returns), with stdio redirected:
   `setsid env WAYLAND_DISPLAY=${WAYLAND_DISPLAY:-wayland-1} XDG_RUNTIME_DIR=/run/user/$(id -u) foot --title fix -e bash /tmp/run.sh </dev/null >/tmp/foot.log 2>&1 &`
   The repo's own niri bind uses `systemd-run --user --scope … -- foot` (so oomd can't take
   niri down with a terminal child); for a short script plain `setsid` is fine.
   `niri msg action spawn` worked once, then silently stopped spawning — prefer the direct
   spawn above.
4. The window lands on the active workspace (so be on the workspace you want it on), then
   focus it: `niri msg action focus-window --id <id>` with the id from `niri msg --json windows`.

Applied to: `./deploy.sh <host> apply` (answer `y`, then the sudo password) and, on another
host over ssh, installing its own `etc/deck-recovery/host.conf` and `systemctl reset-failed`.

## Gotcha: per-host files on other machines (a clobbered recovery config)

Every host keeps its own host dir (e.g. `~/src/infra/hosts/<name>`) with an `inherit` file
naming the layers it takes from this repo; its own files win over inherited ones. Deploying
one host's dir onto another machine overwrites per-host files such as
`etc/deck-recovery/host.conf` (disk labels, LUKS/ESP UUIDs, network, SSH) — that is what made
`deck-recovery-update.service` fail with "no /dev/disk/by-partlabel/\<label\>". Fix by
deploying with `DECK_HOST_DIR=<that dir>` (or restoring the single file from it), then
`systemctl reset-failed <unit>`. Verify by sourcing the restored host.conf and checking
`test -e /dev/disk/by-partlabel/$RECOVERY_LABEL`.

The same mistake from a stale clone once overwrote a server's fstab, hostname, firewall, kernel
command line and make.conf; it only showed at the next reboot, which ended in emergency mode.
The guards since then, each with a test:

- `deploy.sh apply` refuses another host's files (the root filesystem's UUID in the host's
  fstab, else `/etc/hostname`; `DEPLOY_OTHER_HOST=1` overrides) and a checkout behind its
  upstream (`DEPLOY_STALE_OK=1`), and snapshots @ first (`@snapshots/@.pre-deploy.<time>`,
  which `deck-rollback` in the recovery lists).
- `etc/kernel/install.d/00-deck-bootcheck.install` stops kernel-install (exit 77) when the
  command line names disks the machine doesn't have; deck-health runs it with `check`, and
  also checks the recovery's UKI, partition, initramfs drivers and age, without booting it.
- `hoststatus` (`layers/base/usr-local/share/deck-status/`) reports deck-health's problems
  and the recovery's age, so a server's show on deck's bar. A server keeps its copy in `~/.local/bin/deck-hoststatus`: copy the new one
  there by hand after changing it.

The recovery's initramfs takes dracut's generic drivers (`add_drivers+=`): `drivers=` is an
exclusive list, and it left out vendor HID drivers.

## Status bar

`deck-status` (user service) gathers `~/.local/state/deck/status.json` every 5 min; force a
refresh with `systemctl --user kill --kill-whom=main --signal=USR1 deck-status.service`.
`deck-attention` prints the same items as lines, `--details` explains them. The bar's deck
segment shows the count of `soon` items as "N to look at". Server/site checks live in
`~/.config/deck/hosts.toml` — untracked and private; edit them there, never in this repo.

## Changes made in the session (commit f322f80)

- `.githooks/scan-secrets` refuses any `hosts/<name>` that no commit on a remote carries
  (previously two hardcoded names); `tests/scan-secrets/run.sh` covers staged and committed
  foreign hosts.
- `deploy.sh` names untracked files under `recovery/` in its warning too.
- All shell scripts are shellcheck-clean at `--severity=warning`; the CI lint job is blocking
  and uses a pinned shellcheck.
- `tools/deck` is rustfmt-clean; CI runs `cargo fmt --check` for both crates.
