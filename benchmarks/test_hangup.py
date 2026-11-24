"""wim and shellswim must exit, not spin, when their terminal goes away.

crossterm 0.29 loops forever on a 0-byte read once the tty is gone
(crossterm #793), so the main loop waits with poll(2) first.
Set WIM_STARTUP_BIN_WIM / WIM_STARTUP_BIN_SHELLSWIM to the real binaries.
"""
import fcntl
import json
import os
import pty
import select
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
import tomllib
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from test_startup_integration import FAKE_MPV

TICKS = os.sysconf("SC_CLK_TCK")


def cpu_seconds(pid):
    # comm may contain spaces; fields after the last ')' are stable
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / TICKS


class Session:
    def __init__(self, test, binary, args=(), seed_state=False, share=None, config=None, files=None):
        # `share`: another Session whose HOME/XDG dirs this one reuses, i.e.
        # a second wim on the same machine
        self.tmp = share.tmp if share else tempfile.TemporaryDirectory(
            prefix="wim-hangup-test-", dir="/tmp/opencode")
        root = self.root = Path(self.tmp.name)
        self.shared = share is not None
        if not share:
            for name in ("bin", "config/wim", "cache", "state/wim", "data", "music", "tmp"):
                (root / name).mkdir(parents=True)
            fake = root / "bin/mpv"
            fake.write_text(FAKE_MPV)
            fake.chmod(0o755)
            (root / "config/wim/config.toml").write_text(
                config or "library_paths = [" + json.dumps(str(root / "music")) + "]\n")
        for name, text in (files or {}).items():
            (root / name).parent.mkdir(parents=True, exist_ok=True)
            (root / name).write_text(text)
        self.state = root / "state/wim/state.toml"
        if seed_state:
            track = root / "music/first.flac"
            track.touch()
            self.state.write_text("now_playing_path = " + json.dumps(str(track)) +
                                  "\nqueue_paths = []\nposition_secs = 1.0\nvolume = 50.0\n")
        env = os.environ.copy()
        env.update(HOME=self.tmp.name, XDG_CONFIG_HOME=str(root / "config"),
                   XDG_CACHE_HOME=str(root / "cache"), XDG_STATE_HOME=str(root / "state"),
                   XDG_DATA_HOME=str(root / "data"), TMPDIR=str(root / "tmp"),
                   TERM="xterm-256color", TERM_PROGRAM="Alacritty",
                   PATH=str(root / "bin") + os.pathsep + env.get("PATH", ""))
        for key in ("WIM_DIAGNOSTICS_FILE", "WIM_STARTUP_TRACE", "MPV_HOME"):
            env.pop(key, None)
        self.master, self.slave = pty.openpty()
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
        self.err = open(root / "stderr.log", "wb")
        self.process = subprocess.Popen([binary, *args], stdin=self.slave, stdout=self.slave,
                                        stderr=self.err, env=env, start_new_session=True)
        self.data = bytearray()
        self.master_open = True

    def pump(self, seconds):
        end = time.monotonic() + seconds
        while time.monotonic() < end and self.master_open:
            ready, _, _ = select.select([self.master], [], [], .05)
            if ready:
                try:
                    self.data.extend(os.read(self.master, 65536))
                except OSError:
                    return

    def close_terminal(self):
        os.close(self.slave)  # the child holds the only other slave fds
        os.close(self.master)
        self.master_open = False
        self.slave = -1

    def close(self):
        try:
            os.killpg(self.process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        self.process.wait()
        for fd in (self.master, self.slave):
            if fd >= 0 and (fd != self.master or self.master_open):
                os.close(fd)
        self.err.close()
        if not self.shared:
            self.tmp.cleanup()


class HangupTests(unittest.TestCase):
    def binaries(self):
        paths = [("wim", os.environ.get("WIM_STARTUP_BIN_WIM")),
                 ("shellswim", os.environ.get("WIM_STARTUP_BIN_SHELLSWIM"))]
        if not all(path for _, path in paths):
            self.skipTest("set both WIM_STARTUP_BIN_* paths to test real binaries")
        return paths

    def test_closing_the_terminal_exits_without_spinning(self):
        for frontend, binary in self.binaries():
            with self.subTest(frontend=frontend):
                s = Session(self, binary, ["--resume"] if frontend == "wim" else [],
                            seed_state=frontend == "wim")
                try:
                    s.pump(3)
                    self.assertIsNone(s.process.poll(), bytes(s.data[-300:]))
                    s.close_terminal()
                    start = time.monotonic()
                    cpu = None
                    while time.monotonic() - start < 5 and s.process.poll() is None:
                        try:
                            cpu = cpu_seconds(s.process.pid)
                        except FileNotFoundError:
                            break
                        time.sleep(.05)
                    self.assertIsNotNone(s.process.poll(), f"still running; cpu {cpu}s")
                    print(f"{frontend}: exit {s.process.returncode}, cpu {cpu}s")
                    self.assertLess(cpu if cpu is not None else 0, 1.0)
                    if frontend == "wim":
                        self.assertNotEqual(tomllib.loads(s.state.read_text())["position_secs"], 1.0,
                                            "state not saved on hang-up")
                finally:
                    s.close()

    def test_q_still_quits_and_saves_state(self):
        binary = dict(self.binaries())["wim"]
        s = Session(self, binary, ["--resume"], seed_state=True)
        try:
            s.pump(3)
            self.assertIsNone(s.process.poll(), bytes(s.data[-300:]))
            os.write(s.master, b"q")
            try:
                s.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                os.write(s.master, b"\x03")  # not a quit key here; fall back
                s.process.wait(timeout=5)
                self.fail("q did not quit")
            self.assertEqual(s.process.returncode, 0)
            self.assertNotEqual(tomllib.loads(s.state.read_text())["position_secs"], 1.0,
                                "state not saved on quit")
        finally:
            s.close()

    def test_a_second_wim_leaves_config_and_cache_untouched(self):
        binary = dict(self.binaries())["wim"]
        text = ('library_paths = ["/nonexistent-music"]\n'
                '[[navidrome_servers]]\nurl = "http://127.0.0.1:9"\n'
                'username = "me"\npassword = "pw"\n')
        holder = Session(self, binary, config=text,
            files={"cache/wim/index.ndjson": '{"format":1}\n'})
        second = None
        try:
            config = holder.root / "config/wim/config.toml"
            index = holder.root / "cache/wim/index.ndjson"
            holder.pump(3)
            self.assertIsNone(holder.process.poll(), bytes(holder.data[-300:]))
            # wim rewrites a config without eq_gains at startup (the live curve
            # differs from the missing key). Put back such a hand-edited file:
            # a second wim that saved would normalise it
            config.write_text("# hand-edited\n" + text)
            before = (config.read_bytes(), index.read_bytes())
            second = Session(self, binary, share=holder)
            second.pump(3)
            self.assertIsNone(second.process.poll(), bytes(second.data[-300:]))
            self.assertIn(b"another wim is running", bytes(second.data))
            os.write(second.master, b"q")
            second.process.wait(timeout=5)
            self.assertEqual((config.read_bytes(), index.read_bytes()), before)
        finally:
            if second:
                second.close()
            holder.close()


if __name__ == "__main__":
    unittest.main()
