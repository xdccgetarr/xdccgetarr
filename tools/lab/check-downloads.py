#!/usr/bin/env python3
"""
Downloads that XG must not lose, mix or cut: 20 at once, XG killed at every stage of a download and of
the move to another disk, full disks, passive bots with strangers at XG's ports, and the user's commands on
files with hostile names. Every finished file is compared byte for byte.

    tools/lab/check-downloads.py <build dir> [<test>...]

It mounts small file systems for the full disks: as root, or with sudo. Each test has ports of its own,
and they run at the same time, but for `many` and `passive`, which measure.
"""

import contextlib
import json
import os
import pathlib
import random
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor

LAB = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(LAB))
from xml.sax.saxutils import escape

from fakeirc import file_bytes  # noqa: E402

MB = 1 << 20
# of the log of a test that failed
LINES = 25
SUDO = [] if os.geteuid() == 0 else ["sudo", "-n"]


class Lab:
    """A fake network with its bots, and XG's folder."""

    def __init__(self, name, number, files, speed=0, settings=None, bot=None, bots=None):
        self.name, self.files, self.build = name, files, BUILD
        self.port = 17100 + number
        self.home = WORK / name
        self.data = self.home / ".config/XG"
        self.temp, self.ready = self.data / "tmp", self.data / "dl"
        self.data.mkdir(parents=True)
        self.data.joinpath("xg.config").write_text(
            "<configuration><userSettings><XG.Config.Properties.Settings>%s</XG.Config.Properties.Settings></userSettings></configuration>"
            % "".join('<setting name="%s"><value>%s</value></setting>' % (name, escape(value)) for name, value in (settings or {}).items()))
        self.passive_ports = range(32000 + number * 100, 32005 + number * 100)
        bots = bots or [{"nick": "BOT-%d" % n, "mode": "good", "ports": [31000 + number * 100 + n], "speed": speed,
                 "packs": [{"id": 1, "name": file, "size": size}], **(bot or {})} for n, (file, size) in enumerate(files.items())]
        scenario = self.home / "scenario.json"
        scenario.write_text(json.dumps({"port": self.port, "channel": "#lab", "announce_every": 5, "bots": bots}))
        self.irc = subprocess.Popen([sys.executable, "-u", LAB / "fakeirc.py", scenario], stdout=open(self.home / "irc.log", "w"), stderr=subprocess.STDOUT)
        self.xg = None
        self.runs = 0

    def start(self):
        self.runs += 1
        self.log = self.home / ("xg.%d.log" % self.runs)
        program = ["./xg-lab"]
        self.xg = subprocess.Popen(
            [*program, "127.0.0.1", str(self.port), "#lab", "0b1f5e2a-6c3d-4e7f-9a8b-1c2d3e4f5a6b", str(self.port + 1000)],
            cwd=self.build, env={**os.environ, "HOME": str(self.home), "XDG_CONFIG_HOME": str(self.home / ".config"),
                             "XG_PASSIVE_DCC_PORTS": "%d-%d" % (self.passive_ports[0], self.passive_ports[-1]), "XG_PASSIVE_DCC_IP": "127.0.0.1", "TZ": "EST5EDT"},
            stdin=subprocess.PIPE, stdout=open(self.log, "w"), stderr=subprocess.STDOUT, text=True, bufsize=1)
        self.until(lambda: "LAB started" in self.log.read_text(), "XG starts")

    def want(self):
        """Asks for all files, once the bots have told of them."""
        def known():
            self.xg.stdin.write("packets\n")
            time.sleep(0.3)
            return all(file in self.log.read_text() for file in self.files)
        self.until(known, "the packets are there")
        for n in range(len(self.files)):
            self.xg.stdin.write("enable BOT-%d 1\n" % n)

    def kill(self):
        self.xg.kill()
        self.xg.wait()

    def quit(self):
        self.xg.stdin.write("quit\n")
        if self.xg.wait(30) != 0:
            raise AssertionError("XG ended with %s" % self.xg.returncode)

    def until(self, is_so, what, seconds=60, pause=0.05):
        end = time.monotonic() + seconds
        while not is_so():
            if self.xg.poll() is not None:
                raise AssertionError("XG ended before: " + what)
            if time.monotonic() > end:
                raise AssertionError("not after %d seconds: %s" % (seconds, what))
            time.sleep(pause)

    def part_size(self):
        return size_of(self.temp, "*")

    def is_ready(self):
        return all((self.ready / file).exists() for file in self.files)

    def asked(self):
        return (self.home / "irc.log").read_text().count("XDCC SEND")

    def is_logged(self, text, times=1):
        return self.log.read_text().count(text) >= times

    def check(self):
        """All files are there, once and the same, and nothing else."""
        self.quit()
        found = sorted(file.name for file in self.ready.iterdir())
        if found != sorted(self.files):
            raise AssertionError("in the Download Folder: %s" % found)
        for file, size in self.files.items():
            if (self.ready / file).read_bytes() != file_bytes(file, size):
                raise AssertionError(file + " differs")
        left = [file.name for file in self.temp.iterdir()]
        if left:
            raise AssertionError("in the Temporary Folder: %s" % left)
        with contextlib.closing(sqlite3.connect(self.data / "xgobjects.sqlite")) as store:
            done = sorted(name for name, in store.execute("SELECT name FROM download WHERE completed"))
            rows = store.execute("SELECT (SELECT count(*) FROM file), (SELECT count(*) FROM packet WHERE enabled)").fetchone()
        if done != sorted(self.files) or rows != (0, 0):
            raise AssertionError("in the store: %s done, %s unfinished files and wanted packets" % (done, rows))

    def mount(self, folder, size, options=""):
        folder.mkdir(exist_ok=True)
        subprocess.run([*SUDO, "mount", "-t", "tmpfs", "-o", "mode=777,size=%d%s" % (size, options), "tmpfs", folder], check=True)
        MOUNTS.append(folder)

    def grow(self, folder, size):
        subprocess.run([*SUDO, "mount", "-o", "remount,size=%d" % size, folder], check=True)

    def fill(self, folder, leave=0):
        """Something else takes the disk."""
        with open(folder / "filler", "wb", buffering=0) as filler:
            free = os.statvfs(folder)
            size = free.f_bavail * free.f_frsize - leave
            with contextlib.suppress(OSError):
                while size > 0:
                    size -= filler.write(bytes(min(size, MB)))

    def end(self):
        for process in (self.xg, self.irc):
            if process and process.poll() is None:
                process.kill()
                process.wait()


def size_of(folder, pattern):
    """Of the only file with such a name; 0 when it is not there, or no longer."""
    for file in folder.glob(pattern):
        with contextlib.suppress(FileNotFoundError):
            return file.stat().st_size
    return 0


def killed(name, number, size, speed, stages, other_disk=False):
    """Kills XG when each stage is reached, and starts it again."""
    lab = Lab(name, number, {"Killed.Show.S01E%02d.mkv" % number: size}, speed)
    with ending(lab):
        if other_disk:
            lab.mount(lab.ready, size * 2 + MB)
        lab.start()
        lab.want()
        for what, is_reached in stages:
            # on a busy computer a short stage can be over before it is seen
            lab.until(lambda: is_reached(lab) or lab.is_ready(), what, pause=0.0005)
            lab.kill()
            if not is_reached(lab):
                print("note %s: killed after the stage '%s', not in it" % (name, what))
            lab.start()
        lab.until(lab.is_ready, "the file is there")
        time.sleep(1)
        lab.check()


@contextlib.contextmanager
def ending(lab):
    try:
        yield
    except BaseException:
        if lab.log.exists():
            print("--- %s\n%s" % (lab.name, "\n".join(lab.log.read_text().splitlines()[-LINES:])))
        raise
    finally:
        lab.end()


def killed_while_it_downloads():
    rng = random.Random(1)
    size, stages, at = 12 * MB, [], 0
    for _ in range(6):
        at += rng.randrange(MB, 2 * MB)
        stages.append(("%d bytes" % at, lambda lab, at=at: lab.part_size() >= at))
    killed("downloading", 1, size, 4 * MB, stages)


def killed_at_the_end():
    size = 3 * MB
    killed("last-byte", 2, size, 0, [("all bytes", lambda lab: lab.part_size() == size)])


def killed_after_the_move():
    killed("moved", 3, 3 * MB, 0, [("the file", lambda lab: lab.is_ready())])


def killed_while_it_copies():
    # the copy has a name of its own
    killed("copying", 4, 150 * MB, 0, [("%d bytes copied" % count, lambda lab, count=count: size_of(lab.ready, ".*.part") >= count)
                                       for count in (1, 40 * MB, 100 * MB)], True)


def killed_after_the_copy():
    killed("copied", 5, 100 * MB, 0, [("the file", lambda lab: lab.is_ready())], True)


def full_temporary_folder():
    """Something else fills the disk while a download runs."""
    lab = Lab("full-temp", 6, {"Full.Show.S01E01.mkv": 60 * MB}, 20 * MB)
    with ending(lab):
        lab.mount(lab.temp, 300 * MB)
        lab.start()
        lab.want()
        lab.until(lambda: lab.part_size() > 5 * MB, "it runs")
        lab.fill(lab.temp)
        lab.until(lambda: lab.is_logged("SaveData()"), "the disk is full")
        lab.until(lambda: lab.is_logged("downloads paused"), "XG is paused")
        asked = lab.asked()
        time.sleep(8)
        if lab.asked() != asked:
            raise AssertionError("the bot is asked while the disk is full")
        lab.temp.joinpath("filler").unlink()
        lab.until(lab.is_ready, "the file is there")
        if not lab.is_logged("try resume"):
            raise AssertionError("it started again")
        lab.check()


def full_download_folder():
    """The file waits in the Temporary Folder, also over a restart."""
    file = "Full.Show.S01E02.mkv"
    lab = Lab("full-ready", 7, {file: 40 * MB}, 10 * MB)
    with ending(lab):
        lab.mount(lab.ready, 200 * MB)
        lab.start()
        lab.want()
        lab.until(lambda: lab.part_size() > 5 * MB, "it runs")
        # more than the file, less than what stays free
        lab.fill(lab.ready, 60 * MB)
        for _ in range(2):
            lab.until(lambda: lab.is_logged("waits for space"), "the file waits")
            time.sleep(6)
            if [file.name for file in lab.ready.iterdir()] != ["filler"] or lab.part_size() != 40 * MB:
                raise AssertionError("the file is not whole in the Temporary Folder")
            lab.quit()
            lab.start()
        lab.ready.joinpath("filler").unlink()
        lab.until(lab.is_ready, "the file is there")
        lab.check()


def full_during_the_copy():
    """The Download Folder seems to have space, but the copy finds none."""
    lab = Lab("full-copy", 12, {"Full.Show.S01E03.mkv": 5 * MB})
    with ending(lab):
        # room for the folder and one file
        lab.mount(lab.ready, 300 * MB, ",nr_inodes=2")
        lab.ready.joinpath("filler").touch()
        lab.start()
        lab.want()
        lab.until(lambda: lab.is_logged("waits for space"), "the file waits")
        time.sleep(6)
        if lab.part_size() != 5 * MB:
            raise AssertionError("the file is not whole in the Temporary Folder")
        lab.ready.joinpath("filler").unlink()
        lab.until(lab.is_ready, "the file is there")
        lab.check()


def too_little_space():
    """What fits is loaded, the rest waits for space; what never fits is given up."""
    small, big, huge = ("Space.Show.S01E%02d.mkv" % n for n in (1, 2, 3))
    lab = Lab("space", 9, {small: 5 * MB, big: 60 * MB, huge: 400 * MB})
    with ending(lab):
        lab.mount(lab.temp, 300 * MB)
        lab.start()
        # a file that is not XG's
        lab.fill(lab.temp, 130 * MB)
        # XG looks every 5 seconds
        time.sleep(6)
        lab.want()
        lab.until(lambda: lab.is_logged("asking again when there is space") and lab.is_logged("disabling packet"), "two are refused")
        lab.until((lab.ready / small).exists, "the small one is there")
        time.sleep(6)
        if (lab.ready / big).exists() or [file.name for file in lab.temp.iterdir()] != ["filler"]:
            raise AssertionError("the big one was loaded")
        lab.temp.joinpath("filler").unlink()
        lab.until((lab.ready / big).exists, "the big one is there")
        time.sleep(1)
        del lab.files[huge]
        lab.check()


def commands_for_files():
    """No name of a file runs anything, or is more than one argument. The commands get TZ as it was set."""
    names = ["$(touch hacked)`touch hacked`;touch hacked.mkv", "-rf.mkv", "a' 'b.mkv", "100%PATH%.mkv", "x.-x", "&&touch hacked|x.mkv"]
    say = r"""-c "printf '%s\n' \"$#\" \"$@\" \"$TZ\" >> \"$0\"" %FOLDER%/../said %FILE% %PATH%"""
    commands = [("cp", '"%PATH%" "%FOLDER%/../copied/"'), ("sh", say), ("false", "x"), ("touch", "%FOLDER%/../wrong")]
    process = None
    for command, arguments in reversed(commands):
        process = {"Command": command, "Arguments": arguments, "Next": process}
    rows = [{"Regex": r"^/.*/dl/[^/]+$", "Process": process}, {"Regex": "NOTHING", "Process": {"Command": "touch", "Arguments": "%FOLDER%/../wrong"}}]
    lab = Lab("commands", 10, {name: 1000 + n for n, name in enumerate(names)}, settings={"FileHandlers": json.dumps(rows)})
    with ending(lab):
        (lab.data / "copied").mkdir()
        lab.start()
        # XG shows the names in its own way
        lab.until(lambda: lab.is_logged("LAB started") and time.sleep(3) is None, "the packets are there")
        for n in range(len(names)):
            lab.xg.stdin.write("enable BOT-%d 1\n" % n)
        lab.until(lambda: lab.is_logged("Run(false", len(names)), "the commands ran")
        time.sleep(1)
        lab.quit()
        contents = lambda folder: {file.name: file.read_bytes() for file in (lab.data / folder).iterdir()}
        ready = contents("dl")
        if len(ready) != len(names) or contents("copied") != ready:
            raise AssertionError("copied: %s, not %s" % (list(contents("copied")), list(ready)))
        said = sorted((lab.data / "said").read_text().split("2\n")[1:])
        if said != sorted("%s\n%s\nEST5EDT\n" % (name, lab.ready / name) for name in ready):
            raise AssertionError("arguments: %s" % said)
        if any(name.startswith("-") for name in ready):
            raise AssertionError("names: %s" % list(ready))
        wrong = [path for folder in (BUILD, lab.data) for path in folder.iterdir() if path.name in ("hacked", "wrong", "hacked.mkv")]
        if wrong:
            raise AssertionError("made: %s" % wrong)


def passive():
    """Many transfers on five ports, while strangers knock at each of them all the time."""
    files = {"Passive.Show.S01E%02d.mkv" % n: 2 * MB for n in range(30)}
    lab = Lab("passive", 11, files, bot={"mode": "passive"})
    over = threading.Event()
    knocks = [0]

    def knock(port):
        while not over.wait(0.002):
            with contextlib.suppress(OSError), socket.socket() as stranger:
                stranger.bind(("127.0.0.2", 0))
                stranger.connect(("127.0.0.1", port))
                knocks[0] += 1
                stranger.sendall(b"x" * 100000)

    with ending(lab):
        lab.start()
        time.sleep(3)
        proc = pathlib.Path("/proc/%d" % lab.xg.pid)
        memory = lambda field: int((proc / "status").read_text().split(field)[1].split()[0]) / 1024
        open_files = lambda: len(list((proc / "fd").iterdir()))
        before = memory("VmRSS:"), open_files()
        for port in lab.passive_ports:
            threading.Thread(target=knock, args=(port,), daemon=True).start()
        try:
            started = time.monotonic()
            lab.want()
            lab.until(lab.is_ready, "all files are there", 240)
            seconds = time.monotonic() - started
        finally:
            over.set()
        time.sleep(2)
        after = memory("VmRSS:"), open_files()
        for port in lab.passive_ports:
            with contextlib.suppress(ConnectionRefusedError), socket.create_connection(("127.0.0.1", port), 1):
                raise AssertionError("port %d is still open" % port)
        lab.check()
        return "%d files in %.1f s, %d strangers; memory %.0f MB before, %.0f MB after; %d files open before, %d after" % (
            len(files), seconds, knocks[0], before[0], after[0], before[1], after[1])


def many():
    """20 at once: how fast, and how much memory."""
    size = 40 * MB
    lab = Lab("many", 8, {"Many.Show.S01E%02d.mkv" % n: size for n in range(20)})
    with ending(lab):
        lab.start()
        lab.xg.stdin.write("packets\n")
        time.sleep(8)
        status = pathlib.Path("/proc/%d/status" % lab.xg.pid)
        memory = lambda field: int(status.read_text().split(field)[1].split()[0]) / 1024
        before, cpu = memory("VmRSS:"), cpu_seconds(lab.xg.pid)
        started = time.monotonic()
        lab.want()
        lab.until(lab.is_ready, "all files are there", 180)
        seconds = time.monotonic() - started
        text = "20 files of %d MB in %.1f s, %.1f s of CPU; memory %.0f MB before, at most %.0f MB" % (
            size / MB, seconds, cpu_seconds(lab.xg.pid) - cpu, before, memory("VmHWM:"))
        time.sleep(1)
        lab.check()
        return text


def cpu_seconds(pid):
    fields = pathlib.Path("/proc/%d/stat" % pid).read_text().rsplit(")")[1].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")


TESTS = [killed_while_it_downloads, killed_at_the_end, killed_after_the_move, killed_while_it_copies, killed_after_the_copy,
         full_temporary_folder, full_download_folder, full_during_the_copy, too_little_space, commands_for_files]
# these measure, one after the other
MEASURES = [passive, many]


def main():
    wanted = sys.argv[2:]
    chosen = [test for test in [*TESTS, *MEASURES] if not wanted or test.__name__ in wanted]
    failed = False

    def run(test):
        try:
            return "ok   %s%s" % (test.__name__, ": " + text if (text := test()) else "")
        except Exception as error:
            return "FAIL %s: %s" % (test.__name__, error)

    try:
        with ThreadPoolExecutor(4) as pool:
            for line in pool.map(run, [test for test in chosen if test not in MEASURES]):
                print(line, flush=True)
                failed |= line.startswith("FAIL")
        for test in [test for test in MEASURES if test in chosen]:
            line = run(test)
            print(line, flush=True)
            failed |= line.startswith("FAIL")
    finally:
        for folder in MOUNTS:
            subprocess.run([*SUDO, "umount", "-l", folder], check=False)
    return failed


if __name__ == "__main__":
    BUILD = pathlib.Path(sys.argv[1]).resolve()
    MOUNTS = []
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as work:
        WORK = pathlib.Path(work)
        sys.exit(main())
