"""etc/deck-health: what counts as a world update (portage.py), which installed package is the
running kernel, the host configuration and the NVMe controllers (check.py); etc/deck-vitals: the
power supplies by type and the memory threshold."""
import datetime
import pathlib
import shutil
import tempfile
import unittest

from _load import BASE, LAPTOP, script

portage = script(BASE / "etc/deck-health/portage.py", "deck_health_portage")
check = script(BASE / "etc/deck-health/check.py", "deck_health_check")
vitals = script(LAPTOP / "etc/deck-vitals/vitals.py", "deck_vitals")


class WorldUpdate(unittest.TestCase):
    def test_world_updates(self):
        for args in ("--update --deep --newuse @world", "-avuDN @world", "-uDN world", "--ask -u @world",
                     "--usepkg-exclude dev-util/foo -avuDN @world"):
            self.assertTrue(portage.is_world_update(args), args)

    def test_others(self):
        for args in ("-avuDN @system", "-pvuDN @world", "--pretend --update @world", "-av @world",
                     "--depclean", "-u app-misc/foo", "--sync", ""):
            self.assertFalse(portage.is_world_update(args), args)


class Kernel(unittest.TestCase):
    NAMES = ["gentoo-kernel-bin-6.18.5", "gentoo-kernel-bin-6.18.54", "gentoo-kernel-6.18.5-r2",
             "gentoo-sources-6.18.5", "gentoo-kernel-bin-6.18.50-r1", "linux-firmware-20261001"]

    def test_exact_version_only(self):
        self.assertEqual(check.kernel_packages(self.NAMES, "6.18.5"),
                         [("gentoo-kernel", "gentoo-kernel-6.18.5-r2"), ("gentoo-kernel-bin", "gentoo-kernel-bin-6.18.5")])
        self.assertEqual(check.kernel_packages(self.NAMES, "6.18.54"), [("gentoo-kernel-bin", "gentoo-kernel-bin-6.18.54")])
        self.assertEqual(check.kernel_packages(self.NAMES, "6.18.50"), [("gentoo-kernel-bin", "gentoo-kernel-bin-6.18.50-r1")])

    def test_no_match(self):
        self.assertEqual(check.kernel_packages(self.NAMES, "6.18"), [])
        self.assertEqual(check.kernel_packages(self.NAMES, "6.18.540"), [])
        self.assertEqual(check.kernel_packages(["gentoo-kernel-bin-6x18y5"], "6.18.5"), [])


class HostConf(unittest.TestCase):
    def test_absent_is_empty(self):
        self.assertEqual(check.host_conf(pathlib.Path("/nonexistent/host.conf")), {})

    def test_values(self):
        with tempfile.TemporaryDirectory() as d:
            f = pathlib.Path(d, "host.conf")
            f.write_text('# a comment\nBTRFS_POOL=/mnt/pool\nNVME="/dev/nvme0 /dev/nvme1"\nESP=\n\nnot a line\n')
            self.assertEqual(check.host_conf(f), {"BTRFS_POOL": "/mnt/pool", "NVME": "/dev/nvme0 /dev/nvme1", "ESP": ""})

    def test_no_nvme(self):
        with tempfile.TemporaryDirectory() as d:
            self.assertEqual(check.nvme_controllers(sys=d), [])
            pathlib.Path(d, "class/nvme/nvme1").mkdir(parents=True)
            self.assertEqual(check.nvme_controllers(sys=d), ["/dev/nvme1"])


def pe(sections):
    """A minimal PE image with these {name: bytes} sections, as a UKI is laid out."""
    head = bytearray(0x40)
    head[:2] = b"MZ"
    head[0x3C:0x40] = (0x40).to_bytes(4, "little")
    coff = bytearray(b"PE\0\0" + bytes(20))
    coff[6:8] = len(sections).to_bytes(2, "little")  # no optional header
    table, body = bytearray(), bytearray()
    at = len(head) + len(coff) + 40 * len(sections)
    for name, data in sections.items():
        h = bytearray(40)
        h[:8] = name.encode().ljust(8, b"\0")
        padded = data + bytes(-len(data) % 16)
        h[8:12] = len(data).to_bytes(4, "little")
        h[16:20] = len(padded).to_bytes(4, "little")
        h[20:24] = (at + len(body)).to_bytes(4, "little")
        table += h
        body += padded
    return bytes(head + coff + table + body)


class Recovery(unittest.TestCase):
    LUKS = "11111111-2222-3333-4444-555555555555"

    def setUp(self):
        self.d = pathlib.Path(tempfile.mkdtemp(prefix="recovery-test."))
        self.addCleanup(shutil.rmtree, self.d)
        for sub in ("dev/by-partlabel", "dev/by-uuid", "esp/EFI/Linux", "dev/sda2"):
            (self.d / sub).mkdir(parents=True, exist_ok=True)
        (self.d / "dev/by-partlabel/test-recovery").symlink_to(self.d / "dev/sda2")
        (self.d / f"dev/by-uuid/{self.LUKS}").symlink_to(self.d / "dev/sda2")
        self.conf = self.d / "host.conf"
        self.conf.write_text("RECOVERY_LABEL=test-recovery\nSSH=yes\n")
        self.stamp = self.d / "updated"
        self.stamp.write_text(datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ") + "\n")
        self.listing = "usr/lib/modules/6.18/kernel/drivers/hid/usbhid/usbhid.ko.xz\nusr/sbin/dropbear\n"

    def uki(self, cmdline):
        (self.d / "esp/EFI/Linux/test-recovery.efi").write_bytes(
            pe({".osrel": b"NAME=x\n", ".cmdline": cmdline.encode(), ".initrd": b"initrd"}))

    def check(self):
        return check.recovery(str(self.d / "esp"), self.conf, self.stamp, str(self.d / "dev"),
                              contents=lambda initrd: (self.listing if initrd == b"initrd" else "", ""))

    def test_sections(self):
        self.assertEqual(check.pe_sections(pe({".cmdline": b"quiet"}))[".cmdline"], b"quiet")
        self.assertEqual(check.pe_sections(b"not a PE"), {})

    def test_a_good_recovery(self):
        self.uki(f"rd.luks.name={self.LUKS}=recovery root=/dev/mapper/recovery rw")
        line, problems = self.check()
        self.assertEqual(problems, [])
        self.assertIn("updated 0 days ago, ok", line)

    def test_not_set_up(self):
        self.conf.unlink()
        self.assertEqual(self.check(), ("recovery: not set up here", []))

    def test_another_disk_and_missing_drivers(self):
        self.uki("rd.luks.name=99999999-8888-7777-6666-555555555555=recovery rw")
        self.listing = "usr/lib/modules/6.18/kernel/drivers/hid/hid-generic.ko.xz\n"
        problems = self.check()[1]
        self.assertEqual(len(problems), 3, problems)
        self.assertIn("doesn't have", problems[0])
        self.assertIn("usbhid", problems[1])
        self.assertIn("dropbear", problems[2])

    def test_another_machines_conf_and_an_old_update(self):
        self.conf.write_text("RECOVERY_LABEL=other-recovery\n")
        self.stamp.write_text("2000-01-01T00:00:00Z\n")
        problems = self.check()[1]
        self.assertIn("no partition labelled 'other-recovery'", problems[0])
        self.assertIn("last updated", problems[1])
        self.assertIn("other-recovery.efi: No such file", problems[2])


class Vitals(unittest.TestCase):
    def test_supplies_by_type(self):
        with tempfile.TemporaryDirectory() as d:
            for name, kind, scope in (("ADP1", "Mains", None), ("hid-mouse", "Battery", "Device"),
                                      ("CMB0", "Battery", "System"), ("usb", "USB", None)):
                pathlib.Path(d, name).mkdir()
                pathlib.Path(d, name, "type").write_text(kind + "\n")
                if scope:
                    pathlib.Path(d, name, "scope").write_text(scope + "\n")
            self.assertEqual(vitals.supply("Mains", d), d + "/ADP1")
            self.assertEqual(vitals.supply("Battery", d), d + "/CMB0")

    def test_machine_without_them(self):
        with tempfile.TemporaryDirectory() as d:
            self.assertIsNone(vitals.supply("Mains", d))
            self.assertIsNone(vitals.supply("Battery", d))

    def test_memory_threshold(self):
        self.assertAlmostEqual(vitals.short_of_memory(31), 12)
        self.assertAlmostEqual(vitals.short_of_memory(62), 24)


if __name__ == "__main__":
    unittest.main()
