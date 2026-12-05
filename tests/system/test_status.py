"""hoststatus (the servers' side of deck-status) and deck-nosnap's options. deck-attention and
deck-status are Rust now (tools/deck), their tests there."""
import json
import os
import shutil
import subprocess
import tempfile
import unittest

from _load import DECK, script

hoststatus = script(DECK / "usr-local/share/deck-status/hoststatus")


class Hosts(unittest.TestCase):


    def test_unit_names_for_mount_points(self):
        for mount, name in (("/", "-"), ("/srv/data", "srv-data"), ("/srv/my-data", "srv-my\\x2ddata"),
                            ("/.x/y", "\\x2ex-y"), ("/a b", "a\\x20b")):
            self.assertEqual(hoststatus.escape(mount), name)

    def test_btrfs_filesystems(self):
        mounts = ("/dev/mapper/root / btrfs rw,subvol=/@ 0 0\n/dev/mapper/root /home btrfs rw 0 0\n"
                  "/dev/sdb1 /srv/data btrfs rw 0 0\n/dev/sda1 /efi vfat rw 0 0\ntmpfs /tmp tmpfs rw 0 0\n")
        self.assertEqual(hoststatus.btrfs_mounts(mounts), {"/dev/mapper/root": ["/", "/home"], "/dev/sdb1": ["/srv/data"]})

    def test_health_report_problems(self):
        report = "kernel: 6.18.1\nboot: 1 problem(s)\nPROBLEM: boot: the kernel command line names disk x\n"
        self.assertEqual(hoststatus.health(report, 2), {"age_days": 2, "problems": ["boot: the kernel command line names disk x"]})
        self.assertEqual(hoststatus.health("no problems\n", 0)["problems"], [])
        self.assertIsNone(hoststatus.health(None, None))

    def test_recovery_age(self):
        self.assertEqual(hoststatus.recovery_age("2000-01-01T00:00:00Z\n") > 9000, True)
        self.assertIsNone(hoststatus.recovery_age(None))
        self.assertIsNone(hoststatus.recovery_age("garbage"))

    def test_report_is_json_with_the_old_keys(self):
        r = subprocess.run(["python3", str(DECK / "usr-local/share/deck-status/hoststatus")], capture_output=True, text=True)
        report = json.loads(r.stdout)
        for key in ("host", "uptime", "load", "cpus", "reboot", "reboot_pkgs", "failed", "disks", "containers", "listening"):
            self.assertIn(key, report)


class Nosnap(unittest.TestCase):
    NOSNAP = DECK / "usr-local/bin/deck-nosnap"

    def run_it(self, *args):
        # A PATH without btrfs: no argument here may reach it.
        with tempfile.TemporaryDirectory() as d:
            for tool in ("sed", "bash", "stat"):
                os.symlink(shutil.which(tool), os.path.join(d, tool))
            return subprocess.run([shutil.which("bash"), str(self.NOSNAP), *args], capture_output=True, text=True,
                                  cwd=d, env={"PATH": d})

    def test_help(self):
        for flag in ("-h", "--help"):
            r = self.run_it(flag)
            self.assertEqual(r.returncode, 0)
            self.assertIn("deck-nosnap DIR...", r.stdout)

    def test_unknown_option(self):
        r = self.run_it("--bogus", "dir")
        self.assertEqual(r.returncode, 2)
        self.assertIn("unknown option --bogus", r.stderr)

    def test_no_folder(self):
        self.assertEqual(self.run_it().returncode, 2)
        self.assertEqual(self.run_it("--").returncode, 2)


if __name__ == "__main__":
    unittest.main()
