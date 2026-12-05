"""etc/kernel/install.d/00-deck-bootcheck.install against a made-up root (DECK_BOOTCHECK_ROOT): the
disks a kernel command line names have to exist, else kernel-install stops (77) or the check fails."""
import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

from _load import BASE

PLUGIN = BASE / "etc/kernel/install.d/00-deck-bootcheck.install"
HERE = "11111111-2222-3333-4444-555555555555"
OTHER = "99999999-8888-7777-6666-555555555555"


class BootCheck(unittest.TestCase):
    def setUp(self):
        self.root = pathlib.Path(tempfile.mkdtemp(prefix="bootcheck-test."))
        self.addCleanup(shutil.rmtree, self.root)
        (self.root / "dev/disk/by-uuid").mkdir(parents=True)
        (self.root / "dev/disk/by-uuid" / HERE).touch()
        (self.root / "etc/kernel").mkdir(parents=True)
        (self.root / "etc/dracut.conf.d").mkdir(parents=True)

    def write(self, rel, text):
        (self.root / rel).write_text(text)

    def run_plugin(self, *args):
        env = dict(os.environ, DECK_BOOTCHECK_ROOT=str(self.root))
        return subprocess.run(["sh", str(PLUGIN), *args], capture_output=True, text=True, env=env)

    def test_this_machines_disks_pass(self):
        self.write("etc/kernel/cmdline", f"rd.luks.name={HERE}=root root=/dev/mapper/root rw quiet\n")
        self.write("etc/dracut.conf.d/10-luks.conf", f'kernel_cmdline="rd.luks.uuid=luks-{HERE} quiet"\n')
        for mode in ("check", "add"):
            r = self.run_plugin(mode, "6.18.1", "/boot/vmlinuz")
            self.assertEqual(r.returncode, 0, r.stderr)

    def test_another_machines_cmdline_stops_the_install(self):
        self.write("etc/kernel/cmdline", f"rd.luks.name={OTHER}=root root=/dev/mapper/root rw\n")
        r = self.run_plugin("add", "6.18.1", "/boot/vmlinuz")
        self.assertEqual(r.returncode, 77)  # kernel-install skips the plugins after it: no new image
        self.assertIn(OTHER, r.stderr)
        self.assertIn("NOT installed", r.stderr)
        self.assertEqual(self.run_plugin("check").returncode, 1)

    def test_dracut_kernel_cmdline_and_root_uuid_count_too(self):
        self.write("etc/dracut.conf.d/10-luks.conf", f'kernel_cmdline="root=UUID={OTHER} rw"\n')
        r = self.run_plugin("check")
        self.assertEqual(r.returncode, 1)
        self.assertIn(OTHER, r.stderr)

    def test_other_commands_are_left_alone(self):
        self.write("etc/kernel/cmdline", f"rd.luks.name={OTHER}=root\n")
        self.assertEqual(self.run_plugin("remove", "6.18.1").returncode, 0)

    def test_fstab_is_verified_by_check_only(self):
        if not shutil.which("findmnt"):
            self.skipTest("no findmnt")
        self.write("etc/fstab", f"UUID={OTHER} / btrfs defaults 0 0\n")
        self.assertEqual(self.run_plugin("add", "6.18.1", "/boot/vmlinuz").returncode, 0)
        r = self.run_plugin("check")
        self.assertEqual(r.returncode, 1)
        self.assertIn("fstab", r.stderr)


if __name__ == "__main__":
    unittest.main()
