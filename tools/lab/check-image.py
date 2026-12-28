#!/usr/bin/env python3
"""
The image, started as the compose file of the README does.

    tools/lab/check-image.py <image>
    tools/lab/check-image.py --store <packets> <file>    only makes a store, for rust/lab/measure.py

What it checks: the user, the volume, the port, the working folder and the environment; the programs that a
file handler or a health check can call; the page and the health check; who owns the files that XG writes,
and their modes; the time zones of TZ; a second XG on the same folder; the stop; the folder of an older
version (old/); 3.3's data alone; two starts on 100,000 packets with 384 MB of memory. Needs Docker only.
"""

import contextlib
import datetime
import json
import pathlib
import re
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.request
import uuid
import zipfile
import zoneinfo
from concurrent.futures import ThreadPoolExecutor

LAB = pathlib.Path(__file__).resolve().parent
HEALTH = "curl -fsS http://localhost:5556/sabnzbd/api?mode=version"
# in summer one of the first two is an hour ahead, in winter the other one. A name without a file is UTC
ZONES = {"Europe/Rome": "Europe/Rome", "Australia/Adelaide": "Australia/Adelaide", "Asia/Kolkata": "Asia/Kolkata",
         "US/Eastern": "US/Eastern", "EST5EDT": "EST5EDT", ":Europe/Rome": "Europe/Rome",
         "Nowhere/Town": "UTC", "europe/rome": "UTC", "UTC+2": "UTC", "": "UTC", None: "UTC"}
SETTINGS = {
    "Env": ["HOME=/config", "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin", "container=docker"],
    "User": "99:100", "ExposedPorts": {"5556/tcp": {}}, "Volumes": {"/config": {}}, "WorkingDir": "/app",
    "Entrypoint": ["/app/xg"], "StopSignal": None, "Healthcheck": None, "Cmd": None, "Shell": None}
# what the documentation and the health checks and file handlers of users call
PROGRAMS = set("""bash sh curl openssl perl awk sed grep egrep fgrep find xargs sort uniq head tail cut tr wc tee cat cp mv rm ln ls mkdir rmdir
    mktemp chmod chown touch stat du df date sleep timeout env id basename dirname realpath readlink test expr seq printf echo nohup nice kill ps pgrep
    pkill tar gzip gunzip zcat md5sum sha1sum sha256sum base64 dd diff cmp flock mountpoint sync uname whoami true false yes""".split())
# below /config, after the first start: owner and mode. Only XG's user reads the settings and the logs
FILES = {"": "755", ".config": "755", ".config/XG": "755", ".config/XG/dl": "755", ".config/XG/tmp": "755", ".config/XG/logs": "700",
         ".config/XG/logs/xg.txt": "600", ".config/XG/xg.config": "600", ".config/XG/xg.lock": "644", ".config/XG/xg.sessionkey": "600",
         ".config/XG/networks.hosts": "644", ".config/XG/xgobjects.sqlite": "644", ".config/XG/xgobjects.sqlite-shm": "644", ".config/XG/xgobjects.sqlite-wal": "644"}
MANY, LIMIT_MB, UTC = 100_000, 384, 1 << 62
OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))
failures = []


def check(ok, text):
    print(("ok   " if ok else "FAIL ") + text, flush=True)
    if not ok:
        failures.append(text)


def docker(*arguments, fails=False):
    done = subprocess.run(["docker", *arguments], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    if done.returncode and not fails:
        raise RuntimeError("docker %s: %s" % (" ".join(arguments), done.stdout))
    return done.stdout


class Container:
    def __init__(self, image, folder, zone=None, options=()):
        docker("run", "--rm", "--user", "0", "--entrypoint", "sh", "-v", "%s:/data" % folder, image,
               "-c", "mkdir -p /data/config /data/downloads && chown -R 99:100 /data/config /data/downloads")
        self.id = docker("run", "-d", *([] if zone is None else ["-e", "TZ=" + zone]),
                         "-e", "XG__AUTH__REQUIRED=DisabledForLocalAddresses", "-p", "127.0.0.1::5556",
                         "-v", "%s/config:/config" % folder,
                         "-v", "%s/downloads:/downloads" % folder, *options, image).strip()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        docker("rm", "-f", self.id)

    def run(self, command):
        return docker("exec", self.id, "sh", "-c", command, fails=True)

    def log(self):
        return docker("logs", self.id)

    def until(self, what, happens):
        for _ in range(300):
            if happens():
                return self
            time.sleep(0.2)
        raise RuntimeError("%s: not after a minute\n%s" % (what, self.log()))

    def ready(self):
        return self.until("the health check", lambda: "version" in self.run(HEALTH))

    def page(self):
        port = docker("port", self.id, "5556").split()[0]
        with OPENER.open("http://%s/" % port, timeout=10) as answer:
            return answer.status, answer.read()

    def api(self, path):
        return json.loads(self.run("curl -fsS 'http://localhost:5556/api/v1/%s' -H 'X-Requested-With: lab'" % path))

    def stop(self):
        """as Docker does it, with its 10 seconds"""
        docker("stop", self.id)
        return int(docker("inspect", "-f", "{{.State.ExitCode}}", self.id))


def files(container):
    lines = container.run("cd /config && find . -printf '%P %U:%G %m\\n'").splitlines()
    return {path: rest for path, _, rest in (line.partition(" ") for line in sorted(lines))}


def zone_is_right(image, zone, folder):
    """The time of a line of the log is that of the zone, one of the API is in UTC."""
    with Container(image, folder, zone) as container:
        now = datetime.datetime.now(datetime.timezone.utc)
        status = container.ready().api("system/status")
        logged = datetime.datetime.strptime(container.log()[:19], "%Y-%m-%d %H:%M:%S")
        started = datetime.datetime.fromisoformat(status["startTime"])
        wanted = now.astimezone(zoneinfo.ZoneInfo(ZONES[zone])).replace(tzinfo=None)
        ok = all(abs(d.total_seconds()) < 60 for d in (wanted - logged, now - started))
        return ok, "%s and starts at %s" % (logged, status["startTime"])


def usual_start(image, folder):
    with Container(image, folder) as first:
        first.ready()
        status, page = first.page()
        check(status == 200 and b"<title>XDCCGetarr" in page, "the health check and the page answer")
        written, wanted = files(first), {path: "99:100 " + mode for path, mode in FILES.items()}
        differ = {path: (wanted.get(path), written.get(path)) for path in wanted.keys() | written.keys() if wanted.get(path) != written.get(path)}
        check(not differ, "owner and mode of %d files and folders: %s" % (len(wanted), differ))
        with Container(image, folder) as second:
            second.until("the second XG", lambda: "another XG is running" in second.log())
            check(second.stop() == 1, "a second XG on the folder ends with 1")
        first.ready()
        began = time.monotonic()
        check(first.stop() == 0 and time.monotonic() - began < 10, "the stop, in %.1f s" % (time.monotonic() - began))


def older_version(image, folder):
    data = folder / "config/.config/XG"
    data.mkdir(parents=True)
    with zipfile.ZipFile(LAB / "old/4.0.zip") as archive:
        archive.extractall(data)
    config = (data / "xg.config").read_text("utf-8-sig")
    (data / "xg.config").write_text(config.replace("/lab/home", "/config").replace(">15556<", ">5556<"))
    with Container(image, folder) as container:
        counts = container.ready().api("packets?offline=true")["totalRecords"], len(container.api("searches"))
        code, log = container.stop(), container.log()
        check((counts, code) == ((10, 2), 0) and not re.search("ERROR|FATAL", log), "XG starts and stops on the folder of 4.0: %s packets and searches, exit code %d" % (counts, code))


def data_of_3_3(image, folder):
    data = folder / "config/.config/XG"
    data.mkdir(parents=True)
    (data / "xgobjects.db4o").write_text("3.3's data")
    with Container(image, folder) as container:
        container.until("XG to wait", lambda: "XG waits 5 minutes" in container.log())
        code, log = container.stop(), container.log()
        check(code == 1 and re.search("FATAL.*xgobjects.db4o is the data of XG 3.3.*start XG 3.4.0.0", log) and not (data / "xgobjects.sqlite").exists(),
              "3.3's data alone: XG names 3.4, writes no store and ends with 1")


def many_packets(path, count=MANY):
    """A store with so many packets of 200 bots, whose server is off."""
    with contextlib.closing(sqlite3.connect(path)) as store, store:
        store.executescript((LAB / "../../rust/src/schema.sql").read_text() + "PRAGMA user_version = 1;")
        new = lambda: str(uuid.uuid4())
        server, channel, bots = new(), new(), [new() for _ in range(200)]
        store.execute("INSERT INTO server VALUES (?, 'irc.example.org', 0, ?, ?, 6667)", (server, UTC, UTC))
        store.execute("INSERT INTO channel VALUES (?, ?, '#many', 1, ?, ?, NULL, 0, 0, NULL)", (channel, server, UTC, UTC))
        store.executemany("INSERT INTO bot VALUES (?, ?, ?, 0, ?, ?, 'hello', ?, ?, 0, 0, 0, 0, 0, 0, ?)",
                          [(bot, channel, "Bot-%d" % n, *[UTC] * 5) for n, bot in enumerate(bots)])
        store.executemany("INSERT INTO packet VALUES (?, ?, ?, 0, ?, ?, ?, ?, 0, '', ?, ?)", (
            (new(), bots[n % len(bots)], "Some.Show.%d.S%02dE%02d.1080p.WEB-DL.x265-GROUP.mkv" % (n // 500, n // 20 % 25, n % 20), UTC, UTC, n // len(bots) + 1, 1 << 30, UTC, UTC)
            for n in range(count)))


def starts_on_many_packets(image, folder):
    data = folder / "config/.config/XG"
    data.mkdir(parents=True)
    many_packets(data / "xgobjects.sqlite")
    for start in ("first", "second"):
        # an OOM kill fails the exit code
        began = time.monotonic()
        with Container(image, folder, options=["--memory", "%dm" % LIMIT_MB]) as container:
            seconds = container.ready() and time.monotonic() - began
            found = container.api("packets?offline=true")["totalRecords"]
            most = int(re.search(r"VmHWM:\s+(\d+)", container.run("cat /proc/1/status"))[1]) // 1024
            code = container.stop()
            check(found == MANY and code == 0 and "ERROR" not in container.log(), "%s start on %d packets: answers after %.1f s, %d MB at most, exit code %d" % (start, found, seconds, most, code))


def main():
    if len(sys.argv) == 4 and sys.argv[1] == "--store":
        return many_packets(sys.argv[3], int(sys.argv[2]))
    if len(sys.argv) != 2:
        raise SystemExit(__doc__)
    image, = sys.argv[1:]
    config = json.loads(docker("image", "inspect", image))[0]["Config"]
    found = {name: sorted(config.get(name)) if name == "Env" else config.get(name) for name in SETTINGS}
    check(found == SETTINGS, "the settings of the image: %s" % found)
    there = set(docker("run", "--rm", "--entrypoint", "sh", image, "-c", 'IFS=:; for d in $PATH; do ls -L "$d"; done').split())
    check(PROGRAMS <= there, "no program is missing: %s" % sorted(PROGRAMS - there))

    licence = docker("run", "--rm", "--entrypoint", "head", image, "-n", "2", "/app/LICENSE", fails=True)
    check("GNU GENERAL PUBLIC LICENSE" in licence and "Version 3" in licence, "the licence is in the image")
    linked = docker("run", "--rm", "--entrypoint", "ldd", image, "/app/xg", fails=True).strip()
    check(linked in ("statically linked", "not a dynamic executable"), "the binary is static: %s" % linked)

    # a folder of the lab's own: XG's user owns what is in it
    work = pathlib.Path(tempfile.mkdtemp(prefix="xg-image-"))
    try:
        for part in (usual_start, older_version, data_of_3_3, starts_on_many_packets):
            part(image, work / part.__name__)
        with ThreadPoolExecutor(4) as pool:
            jobs = [(zone, pool.submit(zone_is_right, image, zone, work / ("zone-%d" % n))) for n, zone in enumerate(ZONES)]
            for zone, job in jobs:
                check(job.result()[0], "TZ %r logs %s" % (zone, job.result()[1]))
    finally:
        docker("run", "--rm", "--user", "0", "--entrypoint", "sh", "-v", "%s:/data" % work, image, "-c", "rm -rf /data/*")
        work.rmdir()
    print("%d failure(s)" % len(failures))
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
