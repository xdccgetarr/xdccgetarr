#!/usr/bin/env python3
"""
Backups, restores and log files of XG itself, not of xg-lab.

    tools/lab/check-backup.py <build dir> [<other build dir>]

With another build, an older one, each restores what the other one made. Without one, the same build
takes both parts. XG also restores a backup of an older version (old/), is killed in the middle of a
backup, of a restore, of the start after one and of a log rotation, and gets a full disk. It needs no
network: the servers are off.

Both make and restore a backup with the API. What is killed or has a full disk is xg-lab, while XG does not
run.
"""

import contextlib
import http.client
import importlib.util
import json
import os
import pathlib
import random
import re
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time
import zipfile
from concurrent.futures import ThreadPoolExecutor

LAB = pathlib.Path(__file__).resolve().parent
# its tables() reads a store, and its settings is check-settings.py, whose Folder starts XG
SPEC = importlib.util.spec_from_file_location("store", LAB / "check-store.py")
store = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(store)
settings = store.settings
same = settings.same

NAME = re.compile(r"xg_\d{4}\.\d\d\.\d\d_\d{4}(_\(\d+\))?\.zip")
DATA = ("xgobjects.sqlite", "xg.config", "arr-jobs.json")
JOBS, OTHER_JOBS = '[{"Id":"one","State":"Failed","Added":"2026-01-01T00:00:00Z","FailMessage":"why"}]', "[]"
PASSWORD = "xgisgreat"
UTC = store.UTC
# what a name of a packet keeps as a blank, and other signs that end a line somewhere
STRANGE = "a\x0bb\x0cc\u0085d\u2028e\u2029f\r\ng\x1b[31mh"
LINE = re.compile(r"\d{4}-\d\d-\d\d \d\d:\d\d:\d\d\.\d\|(DEBUG|INFO|WARN|ERROR|FATAL)\|[\w.]+\|[^\n]*")


def start_lab(folder, build, *command):
    """xg-lab as XG's user."""
    user = {"user": 99, "group": 100} if settings.ROOT else {}
    environment = dict(os.environ, HOME=str(folder.home), TZ="UTC")
    environment.pop("XDG_CONFIG_HOME", None)
    return subprocess.Popen(["./xg-lab", *map(str, command)], cwd=build, env=environment, text=True, umask=0o022,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, **user)


def lab(folder, build, *command):
    """Whether it could do it, and what it wrote."""
    process = start_lab(folder, build, *command)
    output = process.communicate(timeout=60)[0]
    return process.returncode == 0, output


class Client:
    """A logged in browser of a running XG."""

    def __init__(self, port):
        self.port = port
        self.cookie = ""
        status, headers, body = self.ask("POST", "/api/v1/login", json.dumps({"username": "xdccgetarr", "password": PASSWORD}))
        assert status == 204, (status, body)
        self.cookie = headers["Set-Cookie"].split(";")[0]

    def ask(self, method, path, body=None, **headers):
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=60)
        with contextlib.closing(connection):
            headers = {"X-Requested-With": "lab", "Content-Type": "application/json", "Cookie": self.cookie, **headers}
            connection.request(method, path, body, headers)
            answer = connection.getresponse()
            return answer.status, answer.headers, answer.read()

    def get(self, path):
        status, _, body = self.ask("GET", path)
        same("the status of " + path, status, 200)
        return body


def stop(ran):
    ran.send_signal(signal.SIGTERM)
    same("the exit code", ran.wait(30), 0)


def backup(folder, build):
    """A backup of XG as it is: its zip."""
    before = set(folder.data.glob("Backups/manual/*.zip"))
    with folder.run(build, "listening on") as ran:
        status, _, body = Client(folder.port).ask("POST", "/api/v1/system/backup")
        same("the status of a new backup", (status, body[:6]), (201, b'{"id":'))
        stop(ran)
    made, = set(folder.data.glob("Backups/manual/*.zip")) - before
    assert NAME.fullmatch(made.name), made.name
    return made


def restore(folder, build, path):
    """None when the next start puts the files of the zip in place, else why not."""
    with folder.run(build, "listening on") as ran:
        status, _, body = Client(folder.port).ask("POST", "/api/v1/system/backup/restore/upload", path.read_bytes(), **{
            "X-XG-Password": PASSWORD, "Content-Type": "application/zip"})
        if status != 200:
            stop(ran)
            return body.decode()
        # it ends, and Docker starts it again
        same("the exit code after a restore", ran.wait(30), 0)
    return None


def pending(folder):
    return sorted(file.name for file in folder.data.iterdir() if file.name.endswith((".restore", ".restoring")) or file.name in ("restore.tmp", "restore.signed"))


def filled(name, port, build, packets=50):
    """XG's data with a store of many kinds of rows, the servers switched off."""
    folder = settings.Folder(name, port)
    folder.start_and_stop(build)
    with contextlib.closing(sqlite3.connect(folder.data / "xgobjects.sqlite")) as data, data:
        for s in range(3):
            server = store.add(data, "server", name="irc.%d.test" % s, port=6667, enabled_time=UTC, connected_time=UTC)
            channel = store.add(data, "channel", server_guid=server, name="#ä%d" % s, enabled=1, topic=None if s else STRANGE, enabled_time=UTC, connected_time=UTC)
            bot = store.add(data, "bot", channel_guid=channel, name="[Bot]-%d" % s, last_message=STRANGE, enabled_time=UTC, connected_time=UTC,
                            last_message_time=UTC, last_contact=UTC, passive_dcc_time=UTC)
            for n in range(packets):
                store.add(data, "packet", bot_guid=bot, name="Äny.Show.S%02dE%05d.日本.mkv" % (s, n), id=n + 1, size=n << 20, real_name="",
                          enabled_time=UTC, connected_time=UTC, last_updated=UTC, last_mentioned=UTC | n)
        store.add(data, "api_key", name="Sonarr", enabled=1, enabled_time=UTC, connected_time=UTC)
        store.add(data, "download", nzo_id="XG_1", name="a", bot="b", size=1, path="/dl/a", finished=store.UNIX_EPOCH, completed=1)
    (folder.data / "arr-jobs.json").write_text(JOBS)
    folder.give()
    return folder


def rows(folder):
    found = store.tables(folder.data / "xgobjects.sqlite")
    # XG takes one while it runs
    found.pop("samples")
    return found


def change(folder):
    """The data after the backup, which a restore replaces."""
    with contextlib.closing(sqlite3.connect(folder.data / "xgobjects.sqlite")) as data, data:
        data.execute("UPDATE packet SET name = 'changed'")
        data.execute("DELETE FROM api_key")
    (folder.data / "arr-jobs.json").write_text(OTHER_JOBS)
    config = folder.data / "xg.config"
    text, count = re.subn(r'(name="IrcNick" serializeAs="String">\s*<value>)[^<]*', r"\1changed", config.read_text("utf-8"))
    same("the nick in xg.config", count, 1)
    config.write_text(text, "utf-8")
    folder.give()


def mode(path):
    return oct(path.stat().st_mode & 0o777)


def one_makes_the_other_restores(maker, restorer, name, port):
    folder = filled(name, port, maker)
    folder.start_and_stop(maker)
    before, config = rows(folder), (folder.data / "xg.config").read_bytes()
    made = backup(folder, maker)
    with zipfile.ZipFile(made) as content:
        same("the files of the backup", content.namelist(), [*DATA, "INFO"])
        same("xg.config in it", content.read("xg.config"), config)
        assert re.fullmatch(rb"v4\.\d+\.\d+\.\d+\r?\n\d{4}-\d\d-\d\d \d\d:\d\d:\d\d\r?\n", content.read("INFO")), content.read("INFO")
    same("what else is in its folder", list(made.parent.iterdir()), [made])
    same("the mode of the backup", mode(made), "0o600")

    # both show the same, with the same numbers
    shown = []
    for build in (maker, restorer):
        with folder.run(build, "listening on") as ran:
            shown.append(Client(folder.port).get("/api/v1/system/backup"))
            stop(ran)
    same("the list of backups", *shown)

    change(folder)
    same("what the restore says", restore(folder, restorer, made), None)
    same("the files that wait", pending(folder), sorted([*(file + ".restore" for file in DATA), "restore.signed"]))
    ran = folder.start_and_stop(restorer)
    for file in DATA:
        assert re.search(r"WARN  Programm: Main\(\) .*%s" % re.escape(file), ran.text()), ran.text()
    same("the files that wait", pending(folder), [])
    same("the store", rows(folder), before)
    # XG adds what a job has not
    same("the jobs", [job["Id"] for job in json.loads((folder.data / "arr-jobs.json").read_text())], ["one"])
    same("xg.config", (folder.data / "xg.config").read_bytes(), config)
    same("the jobs before the restore", (folder.data / "arr-jobs.json.pre-restore").read_text(), OTHER_JOBS)
    for file in ("xgobjects.sqlite", "xg.config", "xg.config.pre-restore", "xgobjects.sqlite.pre-restore"):
        same("the mode of " + file, mode(folder.data / file), "0o600")


def there(xg, other):
    one_makes_the_other_restores(xg, other, "there", 15651)


def and_back(xg, other):
    one_makes_the_other_restores(other, xg, "back", 15652)


def of_an_older_version(xg, other):
    """The backup that the version before made: its restore puts these data in place, and XG starts with them."""
    folder = filled("older", 15659, xg)
    old = pathlib.Path(folder.home) / "old.zip"
    with zipfile.ZipFile(LAB / "old/4.0.zip") as made, zipfile.ZipFile(old, "w") as copy:
        for name in made.namelist():
            text = made.read(name)
            if name != "xgobjects.sqlite":
                # its folders are there on this computer, and no download is ever too old for the history
                text = text.replace(b"/lab/home/.config/XG", str(folder.data).encode())
                text = re.sub(rb'("HistoryMaxAge" [^>]*>\s*<value>)365<', rb"\g<1>0<", text)
            copy.writestr(name, text)
    same("what the restore says", restore(folder, xg, old), None)
    ran = folder.start_and_stop(xg, until="Main\\(\\) .*arr-jobs.json")
    same("the files that wait", pending(folder), [])
    with zipfile.ZipFile(old) as content, tempfile.TemporaryDirectory() as unpacked:
        content.extractall(unpacked)
        before = store.tables(pathlib.Path(unpacked) / "xgobjects.sqlite")
        jobs = [job["Id"] for job in json.loads(content.read("arr-jobs.json").decode("utf-8-sig"))]
    same("the GUIDs", {table: sorted(map(str, found)) for table, found in rows(folder).items()}, {table: sorted(map(str, found)) for table, found in before.items() if table != "samples"})
    same("the jobs", [job["Id"] for job in json.loads((folder.data / "arr-jobs.json").read_text("utf-8-sig"))], jobs)
    assert "ERROR" not in ran.text() and "FATAL" not in ran.text(), ran.text()


def hostile_archives(xg, other):
    for number, build in enumerate(dict.fromkeys((xg, other))):
        folder = filled("hostile%d" % number, 15653 + number, build)
        made = backup(folder, build)
        with zipfile.ZipFile(made) as content:
            good = {name: content.read(name) for name in content.namelist()}
        before = rows(folder), (folder.data / "xg.config").read_bytes()
        bad = folder.home / "bad.zip"

        def refused(what, says, files=None, cut=None):
            if files is not None:
                with zipfile.ZipFile(bad, "w", zipfile.ZIP_DEFLATED) as content:
                    for name, text in files:
                        content.writestr(name, text)
            else:
                bad.write_bytes(cut)
            why = restore(folder, build, bad)
            assert why and says in why, "%s: %s" % (what, why)
            same("what is left of " + what, pending(folder), [])

        config = ("xg.config", good["xg.config"])
        refused("a path that leaves the folder", "../", [config, ("../../evil", b"x")])
        refused("a whole path", "/tmp/evil", [config, ("/tmp/evil", b"x")])
        refused("a huge file", "too large", [config, ("INFO", b"\0" * 10_000_000)])
        refused("a cut file", "zip", cut=made.read_bytes()[:-30])
        refused("another store", "xgobjects.sqlite", [config, ("xgobjects.sqlite", b"SQLite format 3\0" + b"x" * 5000)])
        refused("other settings", "xg.config", [("xg.config", b"<configuration>")])
        link = zipfile.ZipInfo("xg.config")
        link.external_attr = 0o120777 << 16
        refused("a link", "is no file", [(link, b"/etc/passwd")])
        # zipfile warns of it
        twice = [("xg.confiG", b"x"), config]
        with zipfile.ZipFile(bad, "w") as content:
            for name, text in twice:
                content.writestr(name, text)
        refused("a file that is there twice", "twice", cut=bad.read_bytes().replace(b"xg.confiG", b"xg.config"))
        assert not (folder.home / "evil").exists() and not (folder.home / ".config/evil").exists()
        folder.start_and_stop(build)
        same("the data after all of them", (rows(folder), (folder.data / "xg.config").read_bytes()), before)


def killed(xg, other):
    """In the middle of a backup, of a restore and of the start after it: it is the old data or the backup's."""
    folder = filled("killed", 15655, xg, 20_000)
    old = rows(folder)
    made = backup(folder, xg)
    change(folder)
    new = rows(folder)
    # the time that one takes, to be killed at any part of it
    chance = random.Random(1)
    times = {}
    for command in (("backup",), ("restore", made)):
        start = time.monotonic()
        assert lab(folder, xg, *command)[0]
        times[command[0]] = time.monotonic() - start
    for file in pending(folder):
        (folder.data / file).unlink()
    killed, restored = 0, 0
    for round in range(24):
        command = (("backup",), ("restore", made))[round % 2]
        process = start_lab(folder, xg, *command)
        if round < 22:
            time.sleep(chance.uniform(0.2, 1.1) * times[command[0]])
        else:
            process.wait(60)
        if process.poll() is None:
            killed += 1
        elif round < 22:
            # the machine was slower when the time was taken
            times[command[0]] *= 0.6
        process.kill()
        process.communicate()
        for zip in folder.data.glob("Backups/manual/xg_*.zip"):
            with zipfile.ZipFile(zip) as content:
                same("the test of a backup", content.testzip(), None)
        waits = pending(folder)
        if round % 4 == 3 and waits:
            # also in the middle of the start that puts them in place
            with folder.run(xg, "") as ran:
                time.sleep(chance.uniform(0, 0.03))
                ran.kill()
                ran.wait()
        folder.start_and_stop(xg)
        same("what is left to do", pending(folder), [])
        found = rows(folder)
        jobs = (folder.data / "arr-jobs.json").read_text()
        if found == old:
            same("the jobs of the backup", jobs, JOBS)
            restored += 1
            change(folder)
        else:
            same("the store that nobody restored", found, new)
            same("its jobs", jobs, OTHER_JOBS)
    print("     killed %d of 24 before their end, %d restored" % (killed, restored))
    assert killed >= 3 and restored, "killed %d of 24, restored %d" % (killed, restored)


def killed_in_a_rotation(xg, other):
    folder = settings.Folder("rotation", 15656)
    folder.start_and_stop(xg)
    logs = folder.data / "logs"
    archives = 30
    for name in ["xg.txt"] + ["xg.%d.txt" % n for n in range(1, archives + 1)]:
        line = "2026-01-01 00:00:00.0|INFO|XG.Test|%s\n" % name
        (logs / name).write_text(line * ((1 << 20) // len(line) + 1))
    folder.give()
    chance = random.Random(2)
    kept = {(logs / name).read_text().split("\n")[0] for name in os.listdir(logs)}
    for round in range(20):
        with folder.run(xg, "") as ran:
            time.sleep(chance.uniform(0.002, 0.02))
            ran.kill()
            ran.wait()
        # full again
        with open(logs / "xg.txt", "a") as log:
            line = "2026-01-01 00:00:00.0|INFO|XG.Test|round %d\n" % round
            log.write(line * ((1 << 20) // len(line) + 1))
        kept.add(line[:-1])
        found = set()
        for file in logs.iterdir():
            found |= set(file.read_text().split("\n"))
        assert kept <= found, "gone: %s" % sorted(kept - found)
    for file in logs.iterdir():
        for line in file.read_text().splitlines():
            assert LINE.fullmatch(line), (file.name, line)


def full_disk(xg, other):
    folder = filled("full", 15657, xg, 3000)
    made = backup(folder, xg)
    kept = folder.home / made.name
    shutil.copy(made, kept)
    made.unlink()
    change(folder)
    before = rows(folder)
    small = WORK / "small"
    small.mkdir()
    sudo = [] if settings.ROOT else ["sudo", "-n"]
    size = sum(file.stat().st_size for file in folder.data.rglob("*") if file.is_file())
    subprocess.run([*sudo, "mount", "-t", "tmpfs", "-o", "mode=777,size=%d" % (size + 400_000), "tmpfs", small], check=True)
    try:
        subprocess.run(["cp", "-a", folder.data, small / "XG"], check=True)
        shutil.rmtree(folder.data)
        folder.data.symlink_to(small / "XG")
        done, output = lab(folder, xg, "backup")
        assert not done and re.search("full|space", output), output
        same("what is left of the backup", list(folder.data.glob("Backups/manual/*")), [])
        done, output = lab(folder, xg, "restore", kept)
        assert not done and re.search("full|space", output), output
        same("what is left of the restore", pending(folder), [])
        log = folder.data / "logs/xg.txt"
        with folder.run(xg, "listening on") as ran:
            with contextlib.suppress(OSError), open(small / "rest", "wb") as rest:
                while True:
                    rest.write(b"\0" * 512)
                    rest.flush()
            # a login writes a line, a logout too: more than fit into the last page of the file
            for _ in range(60):
                size = log.stat().st_size
                Client(folder.port).ask("POST", "/api/v1/logout")
            same("the size of the log on a full disk", log.stat().st_size, size)
            (small / "rest").unlink(missing_ok=True)
            stop(ran)
        for line in log.read_text().splitlines():
            assert LINE.fullmatch(line), line
        assert "OnShutdown() done" in log.read_text(), log.read_text()
        same("the store", rows(folder), before)
    finally:
        subprocess.run([*sudo, "umount", small], check=True)


def one_line_each(xg, other):
    """A bot on the fake network announces a packet whose name ends a line somewhere, and so does a variable."""
    name = "Odd\x0bShow\x0cS01\x85E01\u2028720p\x1b[31m.mkv"
    scenario = WORK / "scenario.json"
    scenario.write_text(json.dumps({"port": 16671, "channel": "#lab", "announce_every": 1, "bots": [
        {"nick": "LAB-ODD", "packs": [{"id": 1, "name": name, "size": 1 << 20}]}]}))
    folder = settings.Folder("lines", 15658)
    folder.start_and_stop(xg)
    # as another version or a copy leaves them
    logs = folder.data / "logs"
    logs.chmod(0o755)
    (logs / "xg.txt").chmod(0o644)
    with contextlib.closing(sqlite3.connect(folder.data / "xgobjects.sqlite")) as data, data:
        server = store.add(data, "server", name="127.0.0.1", port=16671, enabled=1, enabled_time=UTC, connected_time=UTC)
        store.add(data, "channel", server_guid=server, name="#lab", enabled=1, enabled_time=UTC, connected_time=UTC)
    level = STRANGE + "\n2026-01-01 00:00:00.0|INFO|Auth|Auth-Success ip 127.0.0.1"
    with open(WORK / "irc.log", "w") as log:
        network = subprocess.Popen([sys.executable, "-u", LAB / "fakeirc.py", scenario], stdout=log, stderr=log)
    try:
        with folder.run(xg, r"updated [^\n]*Odd", {"XG__LOG__LEVEL": level}) as ran:
            client = Client(folder.port)
            names = [file["filename"] for file in json.loads(client.get("/api/v1/log/file"))]
            same("the log files", names, ["xg.txt"])
            text = client.get("/api/v1/log/file/xg.txt").decode("utf-8")
            same("the modes of the logs", [oct(path.stat().st_mode & 0o777) for path in (logs, logs / "xg.txt")], ["0o700", "0o600"])
            stop(ran)
    finally:
        network.kill()
        network.wait()
    # it also ends a line at \x0B, \x0C, U+0085 and U+2028
    for line in text.splitlines():
        assert LINE.fullmatch(line) and not line.startswith("2026-01-01"), line
    assert "'a b c d e f  g [31mh 2026-01-01 " in text, text
    with contextlib.closing(sqlite3.connect(folder.data / "xgobjects.sqlite")) as data:
        kept, = data.execute("SELECT name FROM packet").fetchone()
    assert "\x0b" in kept and "\x85" in kept and "\u2028" in kept, kept


CHECKS = [there, and_back, of_an_older_version, hostile_archives, killed, killed_in_a_rotation, full_disk, one_line_each]


def main():
    def result(check):
        try:
            check(*BUILDS)
        except Exception as error:
            return "FAIL %s: %s %s" % (check.__name__, type(error).__name__, error)
        return "ok   " + check.__name__.replace("_", " ")

    with ThreadPoolExecutor(4) as pool:
        results = list(pool.map(result, CHECKS))
    print("\n".join(results))
    return any(line.startswith("FAIL") for line in results)


if __name__ == "__main__":
    BUILDS = [pathlib.Path(build).resolve() for build in sys.argv[1:]]
    if len(BUILDS) not in (1, 2):
        sys.exit(__doc__)
    BUILDS = (BUILDS * 2)[:2]
    with tempfile.TemporaryDirectory() as folder:
        WORK = settings.WORK = store.WORK = pathlib.Path(folder)
        WORK.chmod(0o755)
        sys.exit(main())
