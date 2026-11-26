"""deck-terminals: which command line is recorded for a terminal whose foreground program is jailed.

The process table is made up here (pid: parent, argv, jailed); nothing is read from /proc and
nothing is written.

    python3 -m unittest discover -s tests/jail-git
"""
import importlib.machinery
import importlib.util
import json
import pathlib
import os
import shutil
import sys
import tempfile
import time
import unittest

SCRIPT = pathlib.Path(__file__).resolve().parents[2] / "hosts/deck/usr-local/bin/deck-terminals"


def load():
    loader = importlib.machinery.SourceFileLoader("deck_terminals", str(SCRIPT))
    spec = importlib.util.spec_from_loader("deck_terminals", loader)
    module = importlib.util.module_from_spec(spec)
    dont = sys.dont_write_bytecode
    sys.dont_write_bytecode = True  # no __pycache__ next to the script
    try:
        loader.exec_module(module)
    finally:
        sys.dont_write_bytecode = dont
    return module


SHELL = 100
JAIL = ["/bin/bash", "/usr/local/bin/jail"]


class Terminals(unittest.TestCase):
    def setUp(self):
        self.dt = load()
        self.procs = {SHELL: (10, ["bash"], False)}
        self.dt.parent = lambda pid: self.procs[pid][0] if pid in self.procs else 0
        self.dt.argv = lambda pid: list(self.procs[pid][1]) if pid in self.procs else []
        self.dt.in_jail = lambda pid: self.procs[pid][2] if pid in self.procs else True
        self.dt.children = lambda pid: [SHELL] if pid == 1 else []
        self.dt.os.readlink = lambda path: "/home/user/src/project"
        self.dt.claude_session = lambda *a: None
        self.dt.vibe_session = lambda *a: None

    def jail(self, *args, pid=200):
        """A jail started from the shell: the script outside, pasta and bwrap inside; returns the
        pid jailed programs hang under."""
        self.procs[pid] = (SHELL, [*JAIL, *args], False)
        self.procs[pid + 1] = (pid, ["/usr/bin/pasta", "--quiet"], True)
        self.procs[pid + 2] = (pid + 1, ["bwrap", "--unshare-user"], True)
        self.procs[pid + 3] = (pid + 2, ["bwrap", "--unshare-user"], True)
        return pid + 3

    def recorded(self, fg):
        self.dt.foreground = lambda shell: fg
        t = self.dt.terminal({"pid": 1, "title": "", "is_focused": False})
        return t["cmd"], t["run"]

    def test_host_editor_runs_again(self):
        self.procs[300] = (SHELL, ["nvim", "notes.md"], False)
        self.assertEqual(self.recorded(300), ("nvim notes.md", True))

    def test_jail_in_the_foreground_comes_back_as_the_jail(self):
        self.jail("nvim", "notes.md")
        self.assertEqual(self.recorded(200), ("jail nvim notes.md", True))

    def test_editor_from_a_jail_shell_comes_back_as_the_jail_shell(self):
        top = self.jail()
        self.procs[300] = (top, ["/bin/bash", "-i"], True)
        self.procs[301] = (300, ["nvim", "notes.md"], True)
        self.assertEqual(self.recorded(301), ("jail", True))
        self.assertEqual(self.recorded(300), ("jail", True))

    def test_jailed_foreground_program_is_recorded_as_the_jail_command(self):
        top = self.jail("claude")
        self.procs[300] = (top, ["claude"], True)
        self.procs[301] = (300, ["ssh", "host.example"], True)
        self.assertEqual(self.recorded(301), ("jail claude --continue", True))

    def test_jailed_program_calling_itself_jail_is_not_taken_for_one(self):
        top = self.jail("make")
        self.procs[300] = (top, ["/bin/bash", "/tmp/jail", "ssh", "host.example"], True)
        self.procs[301] = (300, ["ssh", "host.example"], True)
        self.assertEqual(self.recorded(301), ("jail make", False))
        self.assertEqual(self.recorded(300), ("jail make", False))

    def test_jailed_program_with_no_jail_above_it_is_not_recorded(self):
        self.procs[300] = (1, ["nvim", "notes.md"], True)  # its jail is gone
        self.assertEqual(self.recorded(300), (None, False))
        self.procs[301] = (SHELL, ["nvim", "notes.md"], True)  # no jail script between
        self.assertEqual(self.recorded(301), (None, False))

    def test_process_that_cannot_be_looked_at_is_not_recorded(self):
        self.assertEqual(self.recorded(999), (None, False))

    def test_jail_options_are_kept(self):
        self.procs[150] = (SHELL, [*JAIL, "--rw", "/data", "nvim"], False)
        self.procs[151] = (150, ["/usr/bin/pasta"], True)
        self.procs[152] = (151, ["nvim"], True)
        self.assertEqual(self.recorded(152), ("jail --rw /data nvim", False))

    def test_vibe_in_the_foreground_is_resumed(self):
        self.dt.vibe_session = lambda *a: "4e9cc417-3b88"
        self.procs[300] = (SHELL, ["vibe"], False)
        self.assertEqual(self.recorded(300), ("vibe --resume 4e9cc417-3b88", True))

    def test_vibe_with_no_session_found_continues(self):
        self.procs[300] = (SHELL, ["vibe"], False)
        self.assertEqual(self.recorded(300), ("vibe --continue", True))

    def test_jailed_vibe_is_recorded_as_the_jail_command(self):
        top = self.jail("vibe")
        self.dt.vibe_session = lambda *a: "4e9cc417-3b88"
        self.procs[300] = (top, ["vibe"], True)
        self.assertEqual(self.recorded(300), ("jail vibe --resume 4e9cc417-3b88", True))


class VibeSession(unittest.TestCase):
    """vibe_session: which saved session's id comes back for a window title and cwd."""

    CWD = "/home/user/src/project"

    def setUp(self):
        self.dt = load()
        self.sessions = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.sessions)

    def session(self, sid, title, cwd=CWD, parent=None, archived=None, ago=0):
        """A session's meta.json in the layout under ~/.vibe/logs/session/unified/."""
        directory = self.sessions / sid
        directory.mkdir()
        (directory / "meta.json").write_text(json.dumps({
            "session_id": sid, "title": title, "parent_session_id": parent,
            "archived_at": archived, "environment": {"working_directory": cwd}}))
        stamp = time.time() - ago
        os.utime(directory / "meta.json", (stamp, stamp))
        return directory

    def found(self, title="Vibe session"):
        return self.dt.vibe_session(self.CWD, title, self.sessions)

    def test_the_id_of_the_session_whose_title_and_cwd_match(self):
        self.session("1", "Vibe session")
        self.assertEqual(self.found(), "1")

    def test_the_newest_of_the_matching_ones(self):
        self.session("older", "Vibe session", ago=600)
        self.session("new", "Vibe session", ago=60)
        self.assertEqual(self.found(), "new")

    def test_another_directory_is_not_taken(self):
        self.session("1", "Vibe session", cwd="/elsewhere")
        self.session("2", "Vibe session", cwd="/home/user/src/project2")
        self.assertIsNone(self.found())

    def test_a_subagent_session_is_not_taken(self):
        self.session("1", "Vibe session", parent="3b3b0090-4618")
        self.assertIsNone(self.found())

    def test_an_archived_session_is_not_taken(self):
        self.session("1", "Vibe session", archived="2026-11-24T10:00:00+00:00")
        self.assertIsNone(self.found())

    def test_a_broken_meta_json_is_skipped(self):
        (self.sessions / "1").mkdir()
        (self.sessions / "1/meta.json").write_text("{ not json")
        self.assertIsNone(self.found())

    def test_a_broken_meta_json_does_not_stop_the_next_one(self):
        (self.sessions / "1").mkdir()
        (self.sessions / "1/meta.json").write_text("{ not json")
        self.session("2", "Vibe session")
        self.assertEqual(self.found(), "2")

    def test_missing_title_finds_nothing(self):
        self.session("1", "Vibe session")
        self.assertIsNone(self.found(""))


if __name__ == "__main__":
    unittest.main()
