"""deploy.sh against a made-up repository and a made-up root (DEPLOY_ROOT): list, diff, apply,
untracked, and the errors that used to read as "up to date". Nothing outside the temporary
directory is read or written; nothing runs through sudo."""
import datetime
import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

from _load import ROOT


class Deploy(unittest.TestCase):
    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp(prefix="deploy-test."))
        self.addCleanup(shutil.rmtree, self.tmp)
        self.repo, self.root, self.home = self.tmp / "repo", self.tmp / "root", self.tmp / "home"
        for d in (self.repo, self.root / "etc", self.home):
            d.mkdir(parents=True)
        shutil.copy(ROOT / "deploy.sh", self.repo / "deploy.sh")
        self.write("hosts/base/etc/shared.conf", "from base\n")
        self.write("hosts/base/etc/both.conf", "base's\n")
        self.write("hosts/base/usr-local/bin/tool", "#!/bin/sh\n", mode=0o755)
        self.write("hosts/t/etc/both.conf", "t's own\n")
        self.write("hosts/t/etc/systemd/system/a.service", "[Unit]\n")
        self.write("hosts/t/portage/make.conf", "USE=x\n")
        self.write("hosts/t/home/.config/app.conf", "home\n")
        self.write("hosts/t/recovery/README.md", "recovery\n")
        self.write("hosts/t/state/record.txt", "not deployed\n")
        self.write("hosts/t/inherit", "# shared\nhosts/base/etc\nhosts/base/usr-local/bin/tool\n")
        self.write("etc/hostname", "t\n", base=self.root)  # the made-up root is host t
        self.git("init", "-q", ".")
        self.commit()

    def write(self, rel, text, mode=0o644, base=None):
        f = (base or self.repo) / rel
        f.parent.mkdir(parents=True, exist_ok=True)
        f.write_text(text)
        f.chmod(mode)
        return f

    def git(self, *args, cwd=None):
        subprocess.run(["git", "-c", "user.name=test", "-c", "user.email=test@example.invalid", *args],
                       cwd=cwd or self.repo, check=True, capture_output=True)

    def commit(self, cwd=None):
        self.git("add", "-A", cwd=cwd)
        self.git("commit", "-q", "-m", "test", cwd=cwd)

    def deploy(self, *args, answer="", env=None):
        e = dict(os.environ, HOME=str(self.home), DEPLOY_ROOT=str(self.root))
        e.pop("DECK_HOST_DIR", None)
        e.pop("XDG_STATE_HOME", None)
        e.update(env or {})
        return subprocess.run(["bash", str(self.repo / "deploy.sh"), *args], input=answer, capture_output=True,
                              text=True, env=e, cwd=self.tmp)

    def test_list_maps_own_and_inherited(self):
        r = self.deploy("t", "list")
        self.assertEqual(r.returncode, 0, r.stderr)
        got = dict(l.split("\t") for l in r.stdout.splitlines())
        root = str(self.root)
        self.assertEqual(got, {
            "hosts/t/etc/both.conf": root + "/etc/both.conf",  # its own wins over the inherited one
            "hosts/t/etc/systemd/system/a.service": root + "/etc/systemd/system/a.service",
            "hosts/t/portage/make.conf": root + "/etc/portage/make.conf",
            "hosts/t/home/.config/app.conf": str(self.home / ".config/app.conf"),
            "hosts/t/recovery/README.md": root + "/etc/deck-recovery/RECOVERY.md",
            "hosts/base/etc/shared.conf": root + "/etc/shared.conf",
            "hosts/base/usr-local/bin/tool": root + "/usr/local/bin/tool",
        })

    def test_a_private_host_dir_takes_whole_layers(self):
        # The host's directory in another checkout, named by ~/.config/deck/host-dir; it inherits
        # a whole layer of this repository and a part of another.
        self.write("layers/base/etc/base.conf", "base\n")
        self.write("layers/base/home/.bashrc", "# bashrc\n")
        self.write("layers/desktop/etc/a.conf", "a\n")
        self.write("layers/desktop/etc/b.conf", "b\n")
        self.commit()
        private = self.tmp / "private"
        self.write("hosts/p/etc/own.conf", "own\n", base=private)
        self.write("hosts/p/inherit", "layers/base\nlayers/desktop/etc/a.conf\n", base=private)
        self.git("init", "-q", ".", cwd=private)
        self.commit(cwd=private)
        self.write(".config/deck/host-dir", "../private/hosts/p\n", base=self.home)
        r = self.deploy("p", "list")
        self.assertEqual(r.returncode, 0, r.stderr)
        got = sorted(l.split("\t")[1] for l in r.stdout.splitlines())
        root = str(self.root)
        self.assertEqual(got, sorted([root + "/etc/own.conf", root + "/etc/base.conf", root + "/etc/a.conf",
                                      str(self.home / ".bashrc")]))
        self.write("hosts/p/inherit", "layers/nonsense\n", base=private)
        self.commit(cwd=private)
        r = self.deploy("p", "list")
        self.assertEqual(r.returncode, 2)
        self.assertIn("not a layer", r.stderr)

    def test_diff_then_apply_then_up_to_date(self):
        self.write("etc/both.conf", "edited on the system\n", base=self.root)
        self.write("usr/local/bin/tool", "#!/bin/sh\n", base=self.root)  # same content, not executable
        r = self.deploy("t")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn(f"changed:  {self.root}/etc/both.conf", r.stdout)
        self.assertIn("-edited on the system", r.stdout)
        self.assertIn(f"mode:     {self.root}/usr/local/bin/tool", r.stdout)
        self.assertIn(f"new:      {self.root}/etc/shared.conf", r.stdout)
        self.assertIn("7 file(s) differ", r.stdout)

        r = self.deploy("t", "apply", answer="n\n")
        self.assertEqual(r.returncode, 1)
        self.assertIn("-edited on the system", r.stdout)  # apply shows the diff before it asks
        self.assertEqual((self.root / "etc/both.conf").read_text(), "edited on the system\n")

        r = self.deploy("t", "apply", answer="y\n")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertEqual((self.root / "etc/both.conf").read_text(), "t's own\n")
        self.assertEqual((self.home / ".config/app.conf").read_text(), "home\n")
        self.assertTrue(os.access(self.root / "usr/local/bin/tool", os.X_OK))
        kept = list((self.root / "var/backups/deploy").iterdir())
        self.assertEqual(len(kept), 1)
        self.assertEqual((kept[0] / "etc/both.conf").read_text(), "edited on the system\n")
        self.assertIn(f"what was there before is in {kept[0]}", r.stdout)

        r = self.deploy("t")
        self.assertIn("t is up to date", r.stdout)

    def test_apply_backs_up_home_files(self):
        self.write(".config/app.conf", "mine\n", base=self.home)
        r = self.deploy("t", "apply", answer="y\n")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        kept = list((self.home / ".local/state/deck/deploy-backups").iterdir())
        self.assertEqual((kept[0] / ".config/app.conf").read_text(), "mine\n")

    def test_apply_prunes_backups_over_90_days_keeping_5(self):
        sysbaks, userbaks = self.root / "var/backups/deploy", self.home / ".local/state/deck/deploy-backups"
        old = [f"2020010{i}T000000" for i in range(1, 8)]
        for d in old:
            (sysbaks / d).mkdir(parents=True)
            (userbaks / d).mkdir(parents=True)
        (sysbaks / "not-a-backup").mkdir()
        self.write("etc/both.conf", "edited\n", base=self.root)
        self.write(".config/app.conf", "mine\n", base=self.home)
        r = self.deploy("t", "apply", answer="y\n")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        for parent in (sysbaks, userbaks):
            left = sorted(p.name for p in parent.iterdir() if p.name != "not-a-backup")
            self.assertEqual(len(left), 5)          # the new one and the 4 newest old ones
            self.assertEqual(left[:4], old[3:])
            self.assertIn(f"removed old backup {parent}/{old[0]}", r.stdout)
        self.assertTrue((sysbaks / "not-a-backup").is_dir())

    def test_apply_keeps_recent_backups(self):
        sysbaks = self.root / "var/backups/deploy"
        recent = [(datetime.datetime.now() - datetime.timedelta(days=d)).strftime("%Y%m%dT%H%M%S")
                  for d in range(1, 9)]
        for d in recent:
            (sysbaks / d).mkdir(parents=True)
        self.write("etc/both.conf", "edited\n", base=self.root)
        r = self.deploy("t", "apply", answer="y\n")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertEqual(len(list(sysbaks.iterdir())), 9)
        self.assertNotIn("removed old backup", r.stdout)

    def test_apply_marks_uncommitted(self):
        self.write("hosts/t/portage/make.conf", "USE=y\n")
        r = self.deploy("t", "apply", answer="n\n")
        marked = [l for l in r.stdout.splitlines() if "NOT COMMITTED" in l and l.startswith("  ")]
        self.assertEqual(len(marked), 1, r.stdout)
        self.assertIn("/etc/portage/make.conf", marked[0])

    def test_untracked_file_in_recovery_is_named(self):
        self.write("hosts/t/recovery/root/extra.sh", "#!/bin/sh\n")  # there, but not git-added
        r = self.deploy("t", "apply", answer="n\n")
        self.assertEqual(r.returncode, 1)
        self.assertIn("Not tracked by git", r.stdout)
        self.assertIn("recovery/root/extra.sh", r.stdout)

    def test_deleted_tracked_file_is_skipped(self):
        (self.repo / "hosts/t/portage/make.conf").unlink()
        r = self.deploy("t", "apply", answer="y\n")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("missing:  hosts/t/portage/make.conf", r.stdout)
        self.assertFalse((self.root / "etc/portage/make.conf").exists())
        self.assertTrue((self.root / "etc/shared.conf").exists())  # the rest went in

    def test_pam_module_must_exist(self):
        self.write("lib64/security/pam_unix.so", "", base=self.root)
        pam = ("# comment\nauth required pam_unix.so nullok\n-session optional pam_absent_ok.so\n"
               "auth include system-auth\naccount [success=1 default=ignore] pam_unix.so\n")
        self.write("hosts/t/etc/pam.d/login", pam)
        self.commit()
        r = self.deploy("t", "apply", answer="y\n")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

        self.write("hosts/t/etc/pam.d/login", pam + "auth [success=1 default=ignore] pam_gone.so try\n")
        self.write("hosts/t/etc/another.conf", "x\n")
        self.commit()
        r = self.deploy("t", "apply", answer="y\n")
        self.assertEqual(r.returncode, 1)
        self.assertIn("pam_gone.so", r.stderr)
        self.assertNotIn("pam_unix.so", r.stderr)
        self.assertFalse((self.root / "etc/another.conf").exists())  # nothing was installed

    def test_fstab_must_verify(self):
        self.write("hosts/t/etc/fstab", "this is not an fstab line\n")
        self.commit()
        r = self.deploy("t", "apply", answer="y\n")
        self.assertEqual(r.returncode, 1)
        self.assertIn("findmnt --verify", r.stderr)
        self.assertFalse((self.root / "etc/fstab").exists())

    def test_apply_refuses_another_hosts_files(self):
        (self.root / "etc/hostname").write_text("other\n")
        r = self.deploy("t", "apply", answer="y\n")
        self.assertEqual(r.returncode, 2)
        self.assertIn("this machine is other, not t", r.stderr)
        self.assertFalse((self.root / "etc/both.conf").exists())
        self.assertEqual(self.deploy("t").returncode, 0)  # diff still shows what would change
        r = self.deploy("t", "apply", answer="y\n", env={"DEPLOY_OTHER_HOST": "1"})
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertTrue((self.root / "etc/both.conf").exists())

    def test_apply_refuses_another_root_file_system(self):
        have = subprocess.run(["findmnt", "-no", "UUID", "--target", str(self.root)],
                              capture_output=True, text=True).stdout.strip()
        if not have:
            self.skipTest("the temporary directory's file system has no UUID")
        self.write("hosts/t/etc/fstab", "UUID=00000000-0000-0000-0000-000000000000 / btrfs defaults 0 0\n")
        self.commit()
        r = self.deploy("t", "apply", answer="y\n")  # the hostname matches; the root doesn't
        self.assertEqual(r.returncode, 2)
        self.assertIn("this machine's root is " + have, r.stderr)
        self.assertFalse((self.root / "etc/both.conf").exists())

    def test_apply_refuses_a_checkout_behind_its_upstream(self):
        up, other = self.tmp / "up.git", self.tmp / "other"
        self.git("clone", "-q", "--bare", str(self.repo), str(up), cwd=self.tmp)
        self.git("remote", "add", "origin", str(up))
        self.git("fetch", "-q", "origin")
        self.git("branch", "-q", "--set-upstream-to=origin/" + self.branch())
        self.git("clone", "-q", str(up), str(other), cwd=self.tmp)
        self.write("hosts/t/etc/newer.conf", "newer\n", base=other)
        self.commit(cwd=other)
        self.git("push", "-q", "origin", "HEAD", cwd=other)
        r = self.deploy("t", "apply", answer="y\n")
        self.assertEqual(r.returncode, 2)
        self.assertIn("1 commit(s) behind", r.stderr)
        self.assertFalse((self.root / "etc/both.conf").exists())
        r = self.deploy("t", "apply", answer="y\n", env={"DEPLOY_STALE_OK": "1"})
        self.assertEqual(r.returncode, 0, r.stderr)
        self.git("pull", "-q", "--ff-only")
        r = self.deploy("t", "apply", answer="y\n")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertTrue((self.root / "etc/newer.conf").exists())

    def branch(self):
        return subprocess.run(["git", "branch", "--show-current"], cwd=self.repo, capture_output=True,
                              text=True, check=True).stdout.strip()

    def test_untracked(self):
        self.deploy("t", "apply", answer="y\n")
        for rel, text in (("etc/portage/package.use/local", "x\n"), ("etc/portage/gnupg/key", "x\n"),
                          ("etc/portage/savedconfig/k", "x\n"), ("etc/portage/old.conf.disabled", "x\n"),
                          ("etc/portage/sets/tool", "# Written by a tool\nfoo\n"), ("etc/portage/sets/mine", "foo\n"),
                          ("etc/systemd/system/b.service.d/override.conf", "[Unit]\n"),
                          ("etc/systemd/system/ignored.service", "[Unit]\n"), ("etc/other/file", "x\n")):
            self.write(rel, text, base=self.root)
        (self.root / "etc/systemd/system/multi-user.target.wants").mkdir()
        (self.root / "etc/systemd/system/multi-user.target.wants/a.service").symlink_to("../a.service")
        self.write("etc/deck/host.conf", 'DEPLOY_UNTRACKED_IGNORE="/etc/systemd/system/ignored.*"\n', base=self.root)
        r = self.deploy("t", "untracked")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(sorted(r.stdout.split()), sorted(str(self.root / p) for p in (
            "etc/portage/package.use/local", "etc/portage/sets/mine", "etc/systemd/system/b.service.d/override.conf")))

    def test_host_dir_outside_the_repo(self):
        ext = self.tmp / "elsewhere"
        self.write("etc/ext.conf", "external\n", base=ext)
        self.write("inherit", "hosts/base/etc/shared.conf\n", base=ext)
        self.git("init", "-q", ".", cwd=ext)
        self.commit(cwd=ext)
        r = self.deploy("other", "list", env={"DECK_HOST_DIR": str(ext)})
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(r.stdout.splitlines(), [f"{ext}/etc/ext.conf\t{self.root}/etc/ext.conf",
                                                 f"hosts/base/etc/shared.conf\t{self.root}/etc/shared.conf"])

    def test_host_dir_that_is_no_checkout_fails(self):
        ext = self.tmp / "plain"
        self.write("etc/ext.conf", "external\n", base=ext)
        for mode in ("diff", "list", "untracked"):
            r = self.deploy("other", mode, env={"DECK_HOST_DIR": str(ext), "GIT_CEILING_DIRECTORIES": str(self.tmp)})
            self.assertNotEqual(r.returncode, 0, mode)
            self.assertIn("can't list the tracked files", r.stderr)
            self.assertNotIn("up to date", r.stdout)

    def test_inherit_without_tracked_files_fails(self):
        self.write("hosts/base/portage/untracked.conf", "x\n")  # there, but not added to git
        self.write("hosts/t/inherit", "hosts/base/portage\n")
        r = self.deploy("t")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("has no tracked files", r.stderr)
        self.assertNotIn("up to date", r.stdout)
        self.write("hosts/t/inherit", "hosts/base/nonsense\n")
        self.assertNotEqual(self.deploy("t").returncode, 0)


if __name__ == "__main__":
    unittest.main()
