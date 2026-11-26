"""deck-clean: which folders inside build output are emptied, and that only their contents go.

Everything happens in a temporary home; times are set with os.utime, running programs are made up.

    python3 -m unittest discover -s tests/deck-clean
"""
import importlib.machinery
import importlib.util
import os
import pathlib
import sys
import tempfile
import time
import unittest

SCRIPT = pathlib.Path(__file__).resolve().parents[2] / "hosts/deck/usr-local/bin/deck-clean"
DAY = 86400


def load():
    loader = importlib.machinery.SourceFileLoader("deck_clean", str(SCRIPT))
    spec = importlib.util.spec_from_loader("deck_clean", loader)
    module = importlib.util.module_from_spec(spec)
    dont = sys.dont_write_bytecode
    sys.dont_write_bytecode = True
    try:
        loader.exec_module(module)
    finally:
        sys.dont_write_bytecode = dont
    return module


clean = load()


class Clean(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.home = pathlib.Path(self.tmp.name)
        self.now = time.time()

    def tearDown(self):
        self.tmp.cleanup()

    def file(self, rel, age_days, data=b"x" * 4096):
        p = self.home / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(data)
        t = self.now - age_days * DAY
        os.utime(p, (t, t))
        return p

    def age(self, rel, age_days):
        """Sets a folder's own time (creating a file changed it to now)."""
        t = self.now - age_days * DAY
        os.utime(self.home / rel, (t, t))

    def target(self, rel):
        self.file(f"{rel}/CACHEDIR.TAG", 30, b"Signature: 8a477f597d28d172789f06886806bc55\n")

    def stale(self, **kw):
        return [p.relative_to(self.home).as_posix()
                for p, _ in clean.stale(self.home, 7, now=self.now, exes=kw.get("exes", set()))]

    def test_old_profile_is_due_and_a_fresh_one_is_not(self):
        self.target("src/a/target")
        self.file("src/a/target/release/deps/a", 20)
        self.age("src/a/target/release/deps", 20)
        self.age("src/a/target/release", 20)
        self.file("src/a/target/debug/deps/a", 1)
        self.assertEqual(self.stale(), ["src/a/target/release"])

    def test_one_new_file_deep_inside_keeps_the_folder(self):
        self.target("src/a/target")
        self.file("src/a/target/ci/deps/old", 30)
        self.file("src/a/target/ci/deps/x/y/new", 2)
        for d in ("ci/deps/x/y", "ci/deps/x", "ci/deps", "ci"):
            self.age(f"src/a/target/{d}", 30)
        self.assertEqual(self.stale(), [])

    def test_a_running_program_keeps_its_folder(self):
        self.target("src/a/target")
        exe = self.file("src/a/target/release/tool", 30)
        self.age("src/a/target/release", 30)
        self.assertEqual(self.stale(exes={str(exe)}), [])

    def test_files_in_target_itself_and_folders_without_a_tag_stay(self):
        self.target("src/a/target")
        self.file("src/a/target/old.log", 30)
        self.file("src/b/build/out/old", 30)
        self.age("src/b/build/out", 30)
        self.assertEqual(self.stale(), [])

    def test_cache_git_dot_caches_and_mounts_are_not_gone_into(self):
        for rel in (".cache/x/target", "src/a/.git/target", "src/a/.pytest_cache", "mnt/target"):
            self.target(rel)
            self.file(f"{rel}/debug/f", 30)
            self.age(f"{rel}/debug", 30)
        mounts = {str(self.home / "mnt")}
        found = clean.build_dirs(self.home, mounts=mounts)
        self.assertEqual(found, [])

    def swept(self, **kw):
        return [p.relative_to(self.home).as_posix()
                for p, _ in clean.sweepable(self.home, 7, now=self.now, exes=kw.get("exes", set()),
                                            skip=kw.get("skip", ()))]

    def test_sweep_takes_old_entries_of_a_folder_in_use(self):
        self.target("src/a/target")
        self.file("src/a/target/debug/deps/libold-1.rlib", 20)
        self.file("src/a/target/debug/deps/libnew-2.rlib", 1)
        self.file("src/a/target/debug/incremental/a-old/s/f", 20)
        for d in ("incremental/a-old/s", "incremental/a-old"):
            self.age(f"src/a/target/debug/{d}", 20)
        self.file("src/a/target/debug/incremental/a-new/s/f", 1)
        self.file("src/a/target/debug/a", 20)  # the binary itself, outside deps/: stays
        self.assertEqual(self.swept(), ["src/a/target/debug/deps/libold-1.rlib",
                                        "src/a/target/debug/incremental/a-old"])

    def test_sweep_goes_into_a_target_triple_and_spares_running_programs(self):
        self.target("src/a/target")
        exe = self.file("src/a/target/x86_64-unknown-linux-musl/release/deps/tool-1", 20)
        self.file("src/a/target/x86_64-unknown-linux-musl/release/deps/old-2", 20)
        self.file("src/a/target/x86_64-unknown-linux-musl/release/new", 1)
        self.assertEqual(self.swept(exes={str(exe)}),
                         ["src/a/target/x86_64-unknown-linux-musl/release/deps/old-2"])

    def test_sweep_leaves_what_is_emptied_whole(self):
        self.target("src/a/target")
        self.file("src/a/target/release/deps/old", 20)
        self.assertEqual(self.swept(skip=[str(self.home / "src/a/target/release")]), [])

    def test_empty_keeps_the_folder(self):
        self.target("src/a/target")
        self.file("src/a/target/release/deps/a", 30)
        self.file("src/a/target/release/b", 30)
        path = self.home / "src/a/target/release"
        clean.empty(path)
        self.assertTrue(path.is_dir())
        self.assertEqual(list(path.iterdir()), [])
        self.assertTrue((self.home / "src/a/target/CACHEDIR.TAG").exists())


if __name__ == "__main__":
    unittest.main()
