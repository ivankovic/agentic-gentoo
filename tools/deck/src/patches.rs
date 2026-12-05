//! Local patches: user patches (portage/patches, deployed to /etc/portage/patches), in the host's
//! directory and in the repository's layers it inherits (layers/<name>/portage/patches), and the
//! patches the local overlay's ebuilds carry in files/ (the repository's overlay/, or the host's).

use crate::vdb::{Pkg, dirs_sorted, split_pf};
use std::fs;
use std::path::{Path, PathBuf};

const SYSTEM_PATCHES: &str = "/etc/portage/patches";
const SYSTEM_OVERLAY: &str = "/var/db/repos/local";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    User,
    Overlay,
}

pub struct PatchFile {
    /// `category/package/file`: stays the same when the version directory is renamed on a bump.
    pub id: String,
    /// Where it is, for display: inside the host's directory (portage/...) or the repository
    /// (layers/<name>/portage/..., overlay/...).
    pub rel: String,
    /// The file itself.
    pub path: PathBuf,
    pub kind: Kind,
    /// The `Subject:` of a git format-patch, without its `[PATCH]` tag.
    pub subject: String,
    /// Whether the system holds the same file, i.e. it was deployed.
    pub deployed: bool,
    /// The installed package it applies to, as an index into the package list.
    pub applies: Option<usize>,
}

fn is_patch(p: &Path) -> bool {
    p.is_file() && matches!(p.extension().and_then(|e| e.to_str()), Some("patch" | "diff"))
}

fn files_sorted(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for p in files_sorted(dir) {
        if p.is_dir() {
            walk(&p, out);
        } else if is_patch(&p) {
            out.push(p);
        }
    }
}

fn subject(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    for line in text.lines().take(80) {
        if let Some(s) = line.strip_prefix("Subject: ") {
            let s = s.trim();
            return match s.strip_prefix("[PATCH").and_then(|r| r.split_once(']')) {
                Some((_, rest)) => rest.trim().to_string(),
                None => s.to_string(),
            };
        }
    }
    String::new()
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((fs::read(a), fs::read(b)), (Ok(x), Ok(y)) if x == y)
}

/// The user patch directories a host has: its own, then each layer's that its inherit file names
/// (a whole layer, or a path into the layer's portage/patches) as (directory, display prefix,
/// only files under this path).
fn patch_roots(host_dir: &Path, repo: &Path) -> Vec<(PathBuf, String, PathBuf)> {
    let own = host_dir.join("portage/patches");
    let mut roots = vec![(own.clone(), String::new(), own)];
    let inherit = fs::read_to_string(host_dir.join("inherit")).unwrap_or_default();
    for line in inherit.lines().map(str::trim) {
        let line = line.trim_end_matches('/');
        let mut parts = line.splitn(3, '/');
        let (Some("layers"), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        let base = format!("layers/{name}/portage/patches");
        let rest = parts.next().map(|r| format!("layers/{name}/{r}"));
        let only = match rest.as_deref() {
            None => base.clone(),
            Some(r) if base.starts_with(r) => base.clone(), // layers/x/portage: all of them
            Some(r) if r.starts_with(&base) => r.to_string(),
            Some(_) => continue,
        };
        roots.push((repo.join(&base), format!("{base}/"), repo.join(only)));
    }
    roots
}

pub fn scan(host_dir: &Path, repo: &Path, pkgs: &[Pkg]) -> Vec<PatchFile> {
    let mut out: Vec<PatchFile> = Vec::new();

    // User patches: <cat>/<PN|P|PF>[:slot]/*.patch, as eapply_user reads them. A host's own file
    // wins over a layer's with the same place in /etc/portage/patches, as deploy.sh does.
    for (root, shown, only) in patch_roots(host_dir, repo) {
        for (cat, cat_dir) in dirs_sorted(&root) {
            for (name, dir) in dirs_sorted(&cat_dir) {
                let (atom, slot) = match name.split_once(':') {
                    Some((a, s)) => (a, Some(s)),
                    None => (name.as_str(), None),
                };
                let applies = pkgs.iter().position(|p| {
                    p.cat == cat
                        && (p.pn == atom || p.p() == atom || p.pf() == atom)
                        && slot.is_none_or(|s| p.slot.split('/').next() == Some(s))
                });
                let pn = match applies {
                    Some(i) => pkgs[i].pn.clone(),
                    None => split_pf(atom).map_or(atom, |(pn, _)| pn).to_string(),
                };
                for file in files_sorted(&dir).into_iter().filter(|p| is_patch(p)) {
                    if !file.starts_with(&only) {
                        continue;
                    }
                    let fname = file.file_name().unwrap().to_string_lossy().into_owned();
                    let inside = file.strip_prefix(&root).unwrap();
                    let rel = format!("portage/patches/{}", inside.display());
                    if out.iter().any(|o| o.kind == Kind::User && o.rel.ends_with(&rel)) {
                        continue;
                    }
                    out.push(PatchFile {
                        id: format!("{cat}/{pn}/{fname}"),
                        rel: if shown.is_empty() {
                            rel
                        } else {
                            format!("{shown}{}", inside.display())
                        },
                        path: file.clone(),
                        kind: Kind::User,
                        subject: subject(&file),
                        deployed: same_file(&file, &Path::new(SYSTEM_PATCHES).join(inside)),
                        applies,
                    });
                }
            }
        }
    }

    // Patches carried by the local overlay's ebuilds, in <cat>/<pn>/files/.
    let root = [host_dir.join("overlay"), repo.join("overlay")]
        .into_iter()
        .find(|d| d.is_dir())
        .unwrap_or_default();
    for (cat, cat_dir) in dirs_sorted(&root) {
        for (pn, dir) in dirs_sorted(&cat_dir) {
            let files_dir = dir.join("files");
            let mut found = Vec::new();
            walk(&files_dir, &mut found);
            let applies = pkgs
                .iter()
                .position(|p| p.cat == cat && p.pn == pn && p.repo == "local");
            for file in found {
                let inside = file.strip_prefix(&root).unwrap();
                let under_files = file.strip_prefix(&files_dir).unwrap();
                out.push(PatchFile {
                    id: format!("{cat}/{pn}/{}", under_files.display()),
                    rel: format!("overlay/{}", inside.display()),
                    path: file.clone(),
                    kind: Kind::Overlay,
                    subject: subject(&file),
                    deployed: same_file(&file, &Path::new(SYSTEM_OVERLAY).join(inside)),
                    applies,
                });
            }
        }
    }

    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hosts_patches_follow_its_inherit_file() {
        let t = std::env::temp_dir().join(format!("deck-patches-test.{}", std::process::id()));
        let (host, repo) = (t.join("host"), t.join("repo"));
        let put = |p: PathBuf| {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, "Subject: [PATCH] x\n").unwrap();
        };
        put(host.join("portage/patches/app-misc/own/0001-own.patch"));
        put(repo.join("layers/email/portage/patches/dev-libs/gmime/0001-a.patch"));
        put(repo.join("layers/apps/portage/patches/games-board/chess/0001-b.patch"));
        put(repo.join("layers/apps/portage/patches/dev-util/ghr/0001-c.patch"));
        put(repo.join("layers/desktop/portage/patches/x11-libs/gtk/0001-d.patch"));
        fs::write(
            host.join("inherit"),
            "# comment\nlayers/email\nlayers/apps/portage/patches/games-board\nlayers/desktop/etc\n",
        )
        .unwrap();
        let mut found: Vec<String> = scan(&host, &repo, &[]).into_iter().map(|f| f.rel).collect();
        found.sort();
        fs::remove_dir_all(&t).unwrap();
        assert_eq!(
            found,
            [
                "layers/apps/portage/patches/games-board/chess/0001-b.patch",
                "layers/email/portage/patches/dev-libs/gmime/0001-a.patch",
                "portage/patches/app-misc/own/0001-own.patch",
            ]
        );
    }
}
