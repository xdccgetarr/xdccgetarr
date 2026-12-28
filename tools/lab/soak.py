#!/usr/bin/env python3
"""
The long run: keeps XG busy with the lab's fake network and watches what only grows.

    tools/lab/soak.py <build dir> <hours> [<folder for the numbers>]

All the time: one client for each bot grabs, waits for the end, checks the file and removes it, as the *arr
apps do. The bots send, cut, refuse, are late, silent, passive or send nonsense, and two leave and come back
with new names. The server drops XG every three minutes. Others search, read feeds and lists, log in, also
with a wrong password, and connect to the messages hub over WebSocket and long polling, some without a
goodbye. A backup is made every ten minutes.

Once a minute it writes memory, open files, threads, the size of the store and of the logs, and the errors to
numbers.csv. It fails when XG ends, a job gets stuck or ends otherwise than its bot promises, a file differs,
a request fails, or no job of a bot ends in the last quarter of the time, or when memory, open files, threads or
files in tmp/ are higher in the last quarter than in the second one, or the store grows by more than its history.
From one hour on that means something.

For numbers like those of the image, build with CARGO_BUILD_TARGET=x86_64-unknown-linux-musl.
"""

import csv
import importlib.util
import itertools
import json
import os
import pathlib
import random
import re
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import types
import urllib.error
import urllib.parse
import urllib.request

import torture
from fakeirc import file_bytes
from torture import KEY, check, http, sab

MB = 1 << 20
# a job ends in this time, whatever its bot does
STUCK = 900
# what a client waits in the queue of a bot, which has no end, before it gives up
QUEUED = 240
KEPT_BACKUPS = 3
# what each end may be higher than in the second quarter: MiB, files, threads, files in tmp/.
# SQLite keeps up to 2 MB of the store in memory, so XG grows by that much with its history
SLACK = {"rss": 3, "files": 10, "threads": 2, "parts": 10}
# what the store may grow by: at once, for a download in the history, and for the statistics of an hour
BYTES_AT_ONCE, BYTES_PER_JOB, BYTES_PER_HOUR = 256 << 10, 2048, 64 << 10

spec = importlib.util.spec_from_file_location("api", pathlib.Path(torture.LAB) / "check-api.py")
api = importlib.util.module_from_spec(spec)
spec.loader.exec_module(api)


def bots():
    """nick, how it behaves, and how a job of it has to end: None when both are right.

    A job of a silent bot fails, but waits for ever after a reconnect: the join counts as an answer"""
    port = iter(range(26200, 26400))
    kinds = [("GOOD-1", {"mode": "good"}, "Completed"), ("GOOD-2", {"mode": "good"}, "Completed"),
             ("LATE", {"mode": "late", "late_ms": 1500}, "Completed"),
             ("CUT", {"mode": "good", "cut_after": 700_000}, "Completed"),
             ("PASSIVE", {"mode": "passive"}, "Completed"),
             ("REFUSE", {"mode": "refuse"}, "Failed"), ("SILENT", {"mode": "silent"}, "Failed or queued"),
             ("QUEUE", {"mode": "queue"}, "Queued"), ("EVIL", {"mode": "evil"}, "Failed"),
             ("GUEST-1", {"mode": "good", "comes_and_goes": [150, 60]}, None),
             ("GUEST-2", {"mode": "good", "comes_and_goes": [220, 90]}, None)]
    for nick, settings, end in kinds:
        guest = ".v{visit}" if "comes_and_goes" in settings else ""
        packs = [{"id": n, "size": MB * (1 + n % 3) + n, "name": "Soak.%s%s.S01E%02d.720p.mkv" % (nick.replace("-", "."), guest, n)}
                 for n in range(1, 13)]
        for pack in packs:
            # a guest's file is the same under each of its names
            pack["content"] = pack["name"]
        yield {"nick": "S-" + nick, "ports": [next(port) for _ in range(4)], "speed": 800_000, "packs": packs, **settings}, end


class Soak:
    def __init__(self, folder):
        self.lab = torture.Lab(sys.argv[1])
        self.folder = folder
        self.running = True
        self.xg = None
        self.problems = []
        self.counts = dict.fromkeys(("jobs", "completed", "failed", "requests", "logins", "hub", "messages", "backups"), 0)
        self.lock = threading.Lock()
        # when the last job of each bot ended
        self.ended = {}

    def count(self, name, number=1):
        with self.lock:
            self.counts[name] += number

    def problem(self, text):
        print("FAIL %s %s" % (time.strftime("%H:%M:%S"), text), flush=True)
        self.problems.append(text)

    def always(self, work, pause, name=None):
        """Does it again and again: what it raises is a problem."""
        def run():
            while self.running:
                try:
                    work()
                except Exception:  # noqa: BLE001 - any failure counts
                    if self.running:
                        self.problem("%s: %s" % (name or work.__name__, traceback.format_exc(limit=-2)))
                for _ in range(int(pause * 10)):
                    if self.running:
                        time.sleep(0.1)
        thread = threading.Thread(target=run, daemon=True)
        thread.start()
        return thread

    def ask(self, path, *arguments, **options):
        status, body = http(path, *arguments, **options)
        self.count("requests")
        if status != 200:
            raise RuntimeError("%s: %d %s" % (path, status, body[:200]))
        return body

    # --- what the clients do ---

    def job(self, nick, end, pack):
        """One release of a bot, as an *arr app takes it."""
        wanted = re.escape(os.path.splitext(pack["name"])[0]).replace(re.escape("{visit}"), r"\d")
        query = "%s S01E%02d" % (nick.replace("S-", "Soak ").replace("-", " "), pack["id"])
        feed = self.ask("/newznab/api?t=search&apikey=%s&q=%s" % (KEY, urllib.parse.quote(query))).decode()
        found = [re.search(r"<title>(%s.*?)</title>.*?<link>(.*?)</link>" % wanted, item, re.S)
                 for item in re.findall(r"<item>.*?</item>", feed, re.S)]
        found = next(filter(None, found), None)
        if not found:
            # a guest that is away, or a bot that XG hides for a while
            return time.sleep(5)
        title = found[1]
        try:
            job = torture.grab(found[2].replace("&amp;", "&"), "tv")
        except urllib.error.HTTPError as error:
            # the guest came back with other names in between
            if end is None and error.code == 404:
                return None
            raise
        if end in ("Queued", "Failed or queued"):
            self.waits(job, title, end)
            self.ended[nick] = time.time()
            return None
        slot = self.end_of(job, title)
        if slot is None:
            return None
        self.ended[nick] = time.time()
        self.count("jobs")
        self.count("completed" if slot["status"] == "Completed" else "failed")
        if end not in (None, slot["status"]):
            self.problem("%s of %s: %s %s" % (title, nick, slot["status"], slot["fail_message"]))
        if slot["status"] == "Completed":
            if pathlib.Path(slot["storage"]).read_bytes() != file_bytes(pack["content"], pack["size"]):
                self.problem("%s is another file" % slot["storage"])
        sab(mode="history", name="delete", value=job, del_files=1)
        if os.path.exists(slot["storage"] or "/nothing"):
            self.problem("%s is still there after its removal" % slot["storage"])

    def waits(self, job, name, end):
        """A job that waits in the queue until the client gives up."""
        until = time.time() + QUEUED
        state = "Queued"
        while self.running and state == "Queued" and time.time() < until:
            time.sleep(2)
            slots = [slot for mode in ("queue", "history") for slot in sab(mode=mode)[mode]["slots"] if slot["nzo_id"] == job]
            state = slots[0]["status"] if slots else "gone"
        if state.lower() not in end.lower():
            self.problem("%s is %s and not %s" % (name, state, end))
        self.count("jobs")
        for mode in ("queue", "history"):
            sab(mode=mode, name="delete", value=job, del_files=1)
            if any(slot["nzo_id"] == job for slot in sab(mode=mode)[mode]["slots"]):
                self.problem("%s is still there after its removal" % name)

    def end_of(self, job, name):
        until = time.time() + STUCK
        while self.running:
            for slot in sab(mode="history")["history"]["slots"]:
                if slot["nzo_id"] == job:
                    return slot
            if time.time() > until:
                self.problem("%s is stuck: %s" % (name, [s for s in sab(mode="queue")["queue"]["slots"] if s["nzo_id"] == job]))
                sab(mode="queue", name="delete", value=job, del_files=1)
                return None
            time.sleep(2)
        return None

    def reads(self):
        for path in ("/newznab/api?t=search&extended=1&cat=5000&limit=100&apikey=" + KEY, "/newznab/api?t=tvsearch&q=soak&season=1&ep=3&apikey=" + KEY,
                     "/newznab/api?t=caps&apikey=" + KEY, "/sabnzbd/api?mode=queue&output=json&apikey=" + KEY,
                     "/api/v1/packets?term=%s&offline=true&pageSize=100" % random.choice(("soak+good", "s01e0", "720p+-cut", "nothing+here")),
                     "/api/v1/bots", "/api/v1/channels", "/api/v1/files", "/api/v1/history?pageSize=50", "/api/v1/stats", "/api/v1/health",
                     "/api/v1/system/task", "/api/v1/log/file/xg.txt"):
            self.ask(path, headers={"X-Requested-With": "lab"})

    def login(self, password="xgisgreat"):
        body = json.dumps({"username": "xdccgetarr", "password": password}).encode()
        return http("/api/v1/login", body, {"Content-Type": "application/json", "X-Requested-With": "lab"})[0]

    def logins(self):
        # a right one ends the count of the wrong ones
        answers = self.login("wrong"), self.login()
        if answers != (401, 204):
            self.problem("a wrong login and a right one were answered with %d and %d" % answers)
        self.count("logins", 2)

    def hub(self):
        xg = types.SimpleNamespace(port=15556, ticket=lambda: "")
        polls = random.random() < 0.3
        client = api.Client(xg, polls)
        time.sleep(random.uniform(1, 30))
        if client.ended or not client.is_alive():
            self.problem("the hub closed a connection: %s" % client.ended)
        self.count("hub")
        self.count("messages", len(client.messages))
        if polls:
            client.ask("DELETE", client.path)
        else:
            if random.random() < 0.5:
                # the close of a WebSocket: the others go without it
                client.socket.sendall(b"\x88\x80" + bytes(4))
            client.socket.shutdown(socket.SHUT_RDWR)
        client.join(timeout=10)
        if not polls:
            client.file.close()
            client.socket.close()

    def backup(self):
        backups = "/api/v1/system/backup"
        headers = {"X-Requested-With": "lab", "Content-Type": "application/json"}
        status, body = http(backups, b"", headers)
        if status not in (200, 201):
            raise RuntimeError("backup: %d %s" % (status, body[:200]))
        self.count("backups")
        manual = [b for b in json.loads(self.ask(backups, headers=headers)) if b["type"] == "manual"]
        for old in sorted(manual, key=lambda b: b["time"])[:-KEPT_BACKUPS]:
            request = urllib.request.Request(torture.URL + "%s/%s" % (backups, old["id"]), headers=headers, method="DELETE")
            urllib.request.urlopen(request, timeout=20).close()

    # --- the numbers ---

    def sample(self, started):
        process = pathlib.Path("/proc/%d" % self.xg.pid)
        status = dict(line.split(":", 1) for line in process.joinpath("status").read_text().splitlines())
        data = pathlib.Path(self.lab.state, "home/.config/XG")

        def size(pattern):
            total = 0
            for file in data.glob(pattern):
                try:
                    total += file.stat().st_size
                except FileNotFoundError:
                    pass
            return total // 1024
        log = self.lab.log()
        return {"minute": round((time.time() - started) / 60, 1), "rss": round(int(status["VmRSS"].split()[0]) / 1024, 1),
                "private": round(int(status["RssAnon"].split()[0]) / 1024, 1), "files": len(os.listdir(process / "fd")),
                "threads": int(status["Threads"]), "store_kb": size("xgobjects.sqlite"), "wal_kb": size("xgobjects.sqlite-wal"),
                "logs_kb": size("logs/*"), "parts": len(list(data.glob("tmp/*"))),
                "errors": len(re.findall(r"^\S+ \S+ (?:ERROR|FATAL)", log, re.M)), **self.counts, "problems": len(self.problems)}

    def start(self):
        """XG itself, as the image starts it: unlike the lab's program it writes log files."""
        build = pathlib.Path(self.lab.build).resolve()
        home = self.lab.state + "/home"
        environment = {**os.environ, "HOME": home, "XDG_CONFIG_HOME": home + "/.config", "XG__AUTH__REQUIRED": "DisabledForLocalAddresses",
                       "XG_PASSIVE_DCC_PORTS": "15600-15604", "XG_PASSIVE_DCC_IP": "127.0.0.1"}
        log = open(self.lab.state + "/xg.log", "a")
        self.xg = subprocess.Popen(["./xg"], cwd=build, env=environment, stdout=log, stderr=log)
        for _ in range(60):
            try:
                if http("/sabnzbd/api?mode=version", timeout=2)[0] == 200:
                    return
            except OSError:
                pass
            time.sleep(1)
        raise RuntimeError("XG did not start")

    def stop(self):
        self.xg.terminate()
        return self.xg.wait(timeout=60)

    def run(self, hours):
        # the lab's program makes the settings and the store
        self.lab.start()
        with open(self.lab.state + "/cmd", "a") as commands:
            commands.write("quit\n")
        while self.lab.processes("xg-lab"):
            time.sleep(0.2)
        self.start()
        started = time.time()
        self.ended = {bot["nick"]: started for bot, _ in SCENARIO_BOTS}
        threads = []
        for bot, end in SCENARIO_BOTS:
            packs = itertools.cycle(bot["packs"])
            threads.append(self.always(lambda n=bot["nick"], e=end, p=packs: self.job(n, e, next(p)), 0.5, bot["nick"]))
        threads += [self.always(self.reads, 1), self.always(self.logins, 20), self.always(self.backup, 600)]
        threads += [self.always(self.hub, 1) for _ in range(3)]
        rows = []
        with open(self.folder / "numbers.csv", "w", newline="") as file:
            while time.time() < started + hours * 3600:
                time.sleep(min(60, hours * 360))
                try:
                    rows.append(self.sample(started))
                except (OSError, KeyError):
                    self.problem("XG is gone (%s): %s" % (self.xg.poll(), self.lab.log()[-2000:]))
                    break
                if len(rows) == 1:
                    writer = csv.DictWriter(file, rows[0])
                    writer.writeheader()
                writer.writerow(rows[-1])
                file.flush()
                if len(rows) % 10 == 1:
                    print(" ".join("%s=%s" % item for item in rows[-1].items()), flush=True)
        self.running = False
        # a job in the queue takes QUEUED. EVIL has no packets left after a while: XG hides one for seven
        # days when its bot offers port 0
        idle = max(hours * 900, QUEUED + 120)
        asleep = {nick: "%d s" % (time.time() - ended) for nick, ended in self.ended.items()
                  if nick != "S-EVIL" and time.time() - ended > idle}
        check(not asleep, "each bot had a job that ended in the last %d s: %s" % (idle, asleep))
        for thread in threads:
            thread.join(timeout=60)
        self.verdict(rows, hours)

    def verdict(self, rows, hours):
        check(not self.problems, "%d problems in %d jobs, %d requests, %d logins, %d hub connections and %d backups" % (
            len(self.problems), *(self.counts[n] for n in ("jobs", "requests", "logins", "hub", "backups"))))
        check(self.counts["completed"] > 0 and self.counts["failed"] > 0 and self.counts["messages"] > 0, "jobs ended well and badly, the hub had messages")
        quarter = len(rows) // 4
        if not quarter:
            return check(False, "too short to say anything")
        for name, slack in SLACK.items():
            quarters = [statistics.median(row[name] for row in rows[n * quarter:(n + 1) * quarter]) for n in range(4)]
            check(quarters[3] <= quarters[1] + slack, "%s does not grow: %s by quarters of the time" % (name, quarters))
        first, last = rows[quarter], rows[-1]
        grown = (last["store_kb"] - first["store_kb"]) * 1024
        jobs = last["jobs"] - first["jobs"]
        allowed = BYTES_AT_ONCE + jobs * BYTES_PER_JOB + hours * BYTES_PER_HOUR
        check(grown <= allowed, "the store grew by %d KiB in %d jobs, at most %d are its history" % (grown // 1024, jobs, allowed // 1024))
        check(last["wal_kb"] <= 32 << 10 and last["logs_kb"] <= 60 << 10, "the store's log has %(wal_kb)d KiB, the log files %(logs_kb)d" % last)
        ends = [self.stop()]
        self.start()
        ends.append(self.stop())
        check(ends == [0, 0], "XG stopped, started again and stopped: %s" % ends)


SCENARIO_BOTS = list(bots())


def main():
    # kill too ends XG and the fake network
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
    folder = pathlib.Path(sys.argv[3] if len(sys.argv) > 3 else tempfile.mkdtemp(prefix="xg-soak-"))
    folder.mkdir(parents=True, exist_ok=True)
    torture.SCENARIO = str(folder / "scenario.json")
    pathlib.Path(torture.SCENARIO).write_text(json.dumps({
        "port": 16667, "channel": "#lab", "announce_every": 30, "drop_after": 180, "drop_times": 1 << 30, "bots": [bot for bot, _ in SCENARIO_BOTS]}))
    soak = Soak(folder)
    print("the numbers are in %s, XG's folder is %s" % (folder, soak.lab.state), flush=True)
    try:
        soak.run(float(sys.argv[2]))
    finally:
        soak.running = False
        if soak.xg:
            soak.xg.kill()
        soak.lab.stop()
    print("%d failure(s)" % len(torture.failures))
    sys.exit(1 if torture.failures else 0)


if __name__ == "__main__":
    main()
