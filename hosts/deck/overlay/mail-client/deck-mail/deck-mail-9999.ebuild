# Copyright 2026 Marko Ivankovic
# Distributed under the terms of the GNU General Public License v2

EAPI=8

# Live ebuild: builds tools/deck-mail from agentic-gentoo's main branch; crates are fetched in
# src_unpack from Cargo.lock. On deck, package.env points git-r3 at the local clone
# (env/deck-local-source.conf), so what is committed there is what gets built.
RUST_MIN_VER="1.89.0"

inherit cargo git-r3

DESCRIPTION="deck-mail: reading mail (deck mail view), the family archive, sync with Gmail"
HOMEPAGE="https://github.com/ivankovic/agentic-gentoo/tree/main/tools/deck-mail"
EGIT_REPO_URI="https://github.com/ivankovic/agentic-gentoo.git"
EGIT_BRANCH="main"
S="${WORKDIR}/${P}/tools/deck-mail"

# The repository's license; then the crates', from `cargo metadata` (where a crate offers a
# choice, one already listed).
LICENSE="CC-BY-NC-ND-4.0"
LICENSE+=" 0BSD Apache-2.0 BSD CDLA-Permissive-2.0 ISC MIT Unicode-3.0 Unicode-DFS-2016 WTFPL-2 ZLIB"
SLOT="0"

# notmuch reads and tags the mail; xdg-open opens links and attachments; wl-copy copies.
# deck-mail: pass holds the archive's password, WeasyPrint makes a mail a PDF, MuPDF titles it.
RDEPEND="
	net-mail/notmuch
	net-mail/isync
	mail-mta/msmtp
	app-admin/pass
	app-text/mupdf
	dev-python/weasyprint
	x11-misc/xdg-utils
	gui-apps/wl-clipboard
	sys-apps/systemd
"

src_unpack() {
	git-r3_src_unpack
	# cargo.eclass runs cargo fetch where it is called from: here, the crate's directory.
	pushd "${S}" >/dev/null || die
	cargo_live_src_unpack
	popd >/dev/null || die
}

src_install() {
	dobin "$(cargo_target_dir)/deck-mail"
	dodoc README.md
}
