#!/usr/bin/env python3
"""
The jobs of the *arr apps.

    tools/lab/check-jobs.py <build dir> [--record] [<test>...]

apps      what Sonarr, Radarr and Lidarr send, from the test of the download client to the removal after
          the import
hostile   uploads, forms and links that nobody should send: no file and no memory for them
kept      the jobs stay what they are over a restart
killed    XG killed at every stage of a job, which still completes
many      1,000 jobs: memory and time
space     a full disk, while a job waits for space, and for a file that never fits
interface what the user stops or changes there while jobs run, and the messages to a webhook

The answers of apps, hostile, space and interface must be the recorded ones. `space` mounts a small file
system: as root, or with sudo.
"""

import base64
import http.server
import importlib.util
import json
import os
import pathlib
import re
import socket
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
import xml.etree.ElementTree as ET
from concurrent.futures import ThreadPoolExecutor

LAB = pathlib.Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("downloads", LAB / "check-downloads.py")
downloads = importlib.util.module_from_spec(spec)
spec.loader.exec_module(downloads)
from fakeirc import file_bytes  # noqa: E402
from recorded import Recorded  # noqa: E402

KEY = "0b1f5e2a-6c3d-4e7f-9a8b-1c2d3e4f5a6b"
MB = 1 << 20
EPISODE, NEXT, MOVIE, ALBUM = ("Some.Show.S01E01.720p.mkv", "Some.Show.S01E02.720p.mkv", "Some.Movie.2021.1080p.mkv", "Some.Band-Some.Album-2021-WEB-FLAC.zip")
SIZES = {EPISODE: 2 * MB, NEXT: 3 * MB, MOVIE: MB, ALBUM: MB}
OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


class Lab(downloads.Lab):
    """With the APIs as the apps use them, and what they were told."""

    def __init__(self, name, number, bots, settings=None):
        # below those that Linux gives to outgoing connections: one of them would keep a bot from listening
        ports = 31000 + number * 100
        super().__init__(name, number, {}, settings=settings, bots=[{"mode": "good", "ports": [ports + n], **bot} for n, bot in enumerate(bots)])
        self.told, self.ids, self.guids = [], {}, {}

    def start(self):
        super().start()

        def answers():
            try:
                return self.send("/sabnzbd/api?mode=version")
            except OSError:
                return False
        self.until(answers, "the web server answers")

    def send(self, path, body=None, headers=None, app="Sonarr/4.0.11.2680 (ubuntu 22.04)", method=None):
        url = path if path.startswith("http") else "http://127.0.0.1:%d%s" % (self.port + 1000, path)
        try:
            with OPENER.open(urllib.request.Request(url, body, {"User-Agent": app, **(headers or {})}, method=method), timeout=60) as answer:
                return answer.read()
        except urllib.error.HTTPError as error:
            return b"%d" % error.code

    def api(self, method, path, **body):
        """A request of the interface."""
        login = "Basic " + base64.b64encode(b"xdccgetarr:xgisgreat").decode()
        answer = self.send("/api/v1" + path, json.dumps(body).encode() if body else None,
                           {"Authorization": login, "Content-Type": "application/json", "X-Requested-With": "lab"}, method=method)
        answer = json.loads(answer or b"null")
        if type(answer) is int:
            raise AssertionError("%s %s: %d" % (method, path, answer))
        return answer

    def sab(self, mode, told=True, upload=None, **parameters):
        """A request as the apps make it."""
        query = "&".join("%s=%s" % (k, urllib.parse.quote(str(v), safe="")) for k, v in {"mode": mode, **parameters, "apikey": KEY, "output": "json"}.items())
        body, headers = multipart(upload) if upload else (None, {})
        answer = self.send("/sabnzbd/api?" + query, body, headers).decode()
        if told:
            self.told.append("%s %s\n%s" % (mode, parameters, answer))
        return json.loads(answer)

    def clean(self):
        """The answers without what changes from run to run."""
        text = "\n".join(self.told).replace(str(self.home), "{home}").replace(str(self.port + 1000), "{port}")
        text = re.sub("XG_[0-9a-f]{32}", lambda m: self.ids.setdefault(m[0], "{job %d}" % len(self.ids)), text)
        text = re.sub("[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}", lambda m: self.guids.setdefault(m[0], "{guid %d}" % len(self.guids)), text)
        text = re.sub(r'"completed":[1-9]\d*', '"completed":{time}', text)
        return re.sub(r'"download_time":\d+', '"download_time":{seconds}', text)

    def release(self, title, search=None):
        """The link of a release, once its bot told of it."""
        found, search = {}, search or "t=search&q=" + title.split(".")[0]

        def is_there():
            feed = ET.fromstring(self.send("/newznab/api?%s&extended=1&apikey=%s&offset=0&limit=100" % (search, KEY)))
            found.update((item.findtext("title"), item.findtext("link")) for item in feed.iter("item"))
            return title in found
        self.until(is_there, title + " is found", pause=0.5)
        return found[title]

    def grab(self, title, category, **options):
        nzb = self.send(self.release(title))
        return self.sab("addfile", upload=(title + ".nzb", nzb), cat=category, priority=-100, **options)["nzo_ids"][0]

    def slot(self, job, of="history", **parameters):
        slots = self.sab(of, told=False, start=0, limit=60, **parameters)[of]["slots"]
        return next((slot for slot in slots if slot["nzo_id"] == job), None)

    def completed(self, job):
        self.until(lambda: self.slot(job), "the job ends", pause=0.2)
        slot = self.slot(job)
        if slot["status"] != "Completed":
            raise AssertionError("the job: %s" % slot)
        return pathlib.Path(slot["storage"])

    def command(self, text):
        self.xg.stdin.write(text + "\n")

    def memory(self, field="VmRSS:"):
        return int(pathlib.Path("/proc/%d/status" % self.xg.pid).read_text().split(field)[1].split()[0]) / 1024


def multipart(upload, fields=()):
    """As the apps write it."""
    name, data = upload
    boundary = "-----------------------------0%x" % time.time_ns()
    parts = ["--%s\r\nContent-Disposition: form-data; name=\"%s\"\r\n\r\n%s\r\n" % (boundary, *field) for field in fields]
    head = "--%s\r\nContent-Disposition: form-data; name=\"name\"; filename=\"%s\"\r\nContent-Type: application/x-nzb\r\n\r\n" % (boundary, name)
    return "".join([*parts, head]).encode() + data + ("\r\n--%s--\r\n" % boundary).encode(), {"Content-Type": "multipart/form-data; boundary=" + boundary}


def good_bots():
    return [{"nick": "LAB-GOOD", "packs": [{"id": n + 1, "name": name, "size": size} for n, (name, size) in enumerate(SIZES.items()) if name != NEXT]},
            {"nick": "LAB-SILENT", "mode": "silent", "packs": [{"id": 1, "name": NEXT, "size": SIZES[NEXT]}]}]


def apps(build, number):
    lab = Lab("apps-%d" % number, number, good_bots())
    lab.build = build
    library = lab.home / "library"
    library.mkdir()
    with downloads.ending(lab):
        lab.start()
        for title, category, search in ((EPISODE, "tv", "t=tvsearch&cat=5000&q=Some%20Show&season=1&ep=1"), (MOVIE, "movies", "t=movie&cat=2000&q=Some%20Movie%202021"),
                                        (ALBUM, "music", "t=music&cat=3000&artist=Some%20Band&album=Some%20Album")):
            # the test of the client in the settings of the app
            lab.sab("version")
            lab.sab("get_config")
            lab.sab("fullstatus", skip_dashboard=1)
            lab.release(title, search)
            job = lab.grab(title, category)
            storage = lab.completed(job)
            lab.sab("queue", start=0, limit=0, category=category)
            lab.sab("history", start=0, limit=60, category=category)
            file = storage / title if storage.is_dir() else storage
            if file.read_bytes() != file_bytes(title, SIZES[title]):
                raise AssertionError(title + " differs")
            # imported: moved away, then the client is told
            file.rename(library / title)
            lab.sab("history", name="delete", del_files=1, value=job, archive=1)
            lab.sab("history", start=0, limit=60, category=category)
            if left := list(lab.ready.iterdir()):
                raise AssertionError("left after the import: %s" % left)

        # one that fails: the app removes it and asks for another release
        job = lab.grab(NEXT, "tv")
        lab.sab("queue", start=0, limit=0, category="tv")
        lab.command("disable LAB-SILENT 1")
        lab.until(lambda: lab.slot(job), "the job fails", pause=0.2)
        lab.sab("history", start=0, limit=60, category="tv")
        lab.sab("retry", value=job)
        lab.command("disable LAB-SILENT 1")
        lab.until(lambda: lab.slot(job), "the job fails again", pause=0.2)
        lab.sab("history", name="delete", del_files=1, value=job)
        # one that the user removes in the app
        job = lab.grab(NEXT, "tv")
        lab.sab("queue", name="delete", del_files=1, value=job)
        lab.sab("queue", start=0, limit=0, category="tv")
        lab.sab("history", start=0, limit=60, category="tv")
        # what a script sends: everything in the form
        body, headers = multipart((NEXT + ".nzb", lab.send(lab.release(NEXT))), [("mode", "addfile"), ("apikey", KEY), ("cat", "tv")])
        lab.told.append(lab.send("/sabnzbd/api", body, headers).decode())
        lab.told.append(lab.send("/sabnzbd/api", b"mode=queue&output=json&apikey=" + KEY.encode()).decode())
    return lab.clean()


def hostile(build, number):
    lab = Lab("hostile-%d" % number, number, good_bots())
    lab.build = build
    with downloads.ending(lab):
        lab.start()
        good = lab.send(lab.release(NEXT)).decode()
        guid = re.search("[0-9a-f-]{36}", good)[0]
        name = good.replace(NEXT, "%s")
        entity = '<!DOCTYPE nzb [<!ENTITY a "aaaaaaaaaa">%s]>' % "".join('<!ENTITY %s "%s">' % (b, "&%s;" % a * 10) for a, b in zip("abcdefgh", "bcdefghi"))
        head, body = good.split("?>", 1)
        nzbs = {
            "bomb": head + "?>" + entity + body.replace(NEXT, "&i;"), "file": head + '?><!DOCTYPE nzb [<!ENTITY i SYSTEM "file:///etc/passwd">]>' + body.replace(NEXT, "&i;"),
            "entity": body.replace(NEXT, "&i;"), "empty": "", "blank": " \n", "broken": good[:200], "text": "x", "deep": "<nzb>" * 12000, "nul": good.replace("Some", "So\0me"),
            "path": name.replace("%s", "../../../../tmp/evil.mkv"), "absolute": name.replace("%s", "/etc/cron.d/evil"), "case": good.replace("Some.Show", "some.show"),
            "large": good + " " * 70000, "no title": re.sub("<meta type=\"xg-title\">.*?</meta>", "", good), "two titles": good.replace("</head>", '<meta type="xg-title">x</meta></head>'),
            "in a meta": good.replace(guid, "<b>%s</b>" % guid), "guid": good.replace(guid, "{%s}" % guid), "short guid": good.replace(guid, guid.replace("-", "")), "comment": good.replace(guid, guid[:9] + "<!-- x -->" + guid[9:]),
            "cdata": good.replace(guid, "<![CDATA[%s]]>" % guid), "prefix": body.replace("<nzb xmlns", '<n:nzb xmlns:n="x" xmlns').replace("</nzb>", "</n:nzb>"), "bom": "\ufeff" + good, "after": good + "<nzb/>",
        }
        raw = {key: text.encode() for key, text in nzbs.items()}
        raw |= {"not utf-8": good.replace("Some", "So\xffme").encode("latin-1"), "gzip": bytes.fromhex("1f8b08") + bytes(100)}
        for key, data in raw.items():
            lab.told.append("%s: %s" % (key, lab.send("/sabnzbd/api?mode=addfile&cat=tv&apikey=" + KEY, *multipart(("../../evil.nzb", data))).decode()))
            for job in lab.sab("queue", told=False)["queue"]["slots"]:
                lab.sab("queue", told=False, name="delete", value=job["nzo_id"])

        # broken forms, and categories that are paths
        form = "multipart/form-data; boundary=x"
        part = '--x\r\nContent-Disposition: form-data; name="%s"%s\r\n\r\n%s\r\n'
        key = part % ("apikey", "", KEY)
        for text, kind in [("", form), ("--x--", form), (key + "--x--\r\n", form), (key + "--x--", "multipart/form-data"), (key + "--x--", "multipart/form-data; boundary="), (key + "--x--", 'multipart/form-data; boundary="x"'),
                           (key + "--x--", "MULTIPART/Form-Data; Boundary=x"), ("before\r\n" + key + "--x--", form), (key.replace("\r\n", "\n") + "--x--", form), (key + part % ("mode", "", "queue") + "--x--\r\nafter", form),
                           (part % ("mode", '; filename=""', "queue") + key + "--x--", form), (part % ("mode", '; filename="a"', "queue") + key + "--x--", form), ("mode=queue&apikey=" + KEY, "application/x-www-form-urlencoded; charset=utf-8"),
                           ("mode=&mode=queue&apikey=&apikey=" + KEY, "application/x-www-form-urlencoded"), ("mode=queue&apikey=" + KEY, "text/plain"), ("mode=queue&MODE=x&apikey=" + KEY, "application/x-www-form-urlencoded"), ("&&=&mode&apikey=" + KEY, "application/x-www-form-urlencoded"), ("{}", "application/json")]:
            lab.told.append("form %r %s: %s" % (text.replace(KEY, "KEY"), kind, lab.send("/sabnzbd/api", text.encode(), {"Content-Type": kind}).decode()))
        for query in ["mode=addurl", "mode=addurl&name=ftp://x/api?t=get", "mode=addurl&name=/newznab/api?t=get%26id=" + guid, "mode=addurl&name=http:/x/api", "mode=addurl&name=http://", "mode=addurl&name=mailto:a@b",
                      "mode=addurl&name=http://169.254.169.254/latest/api?t=get%26id=" + str(uuid.UUID(int=7)), "mode=addurl&name=http://x/api?t=get%26t=x%26id=" + guid + "%26v=0", "mode=&mode=queue", "mode=queue&apikey=", "mode=queue&mode=&mode=", "mode=&mode=", "mode=queue&mode=queue", "mode=Version", "mode=+version+", "MODE=version&mode=queue",
                      "mode=queue&start=-1&limit=-1", "mode=queue&start=99999999999", "mode=queue&start=x&limit=1.5", "mode=history&name=DELETE", "mode=queue&name=delete&value=,", "mode=history&name=delete&value=a,,b&del_files=1", "mode=retry&value=../x"]:
            lab.told.append("%s: %s" % (query, lab.send("/sabnzbd/api?%s&apikey=%s" % (query, KEY)).decode()))
        # the query wins over the form, also when it is empty there
        for query in ["?mode=", "?mode=&mode=version"]:
            lab.told.append("%s: %s" % (query, lab.send("/sabnzbd/api" + query, ("mode=queue&apikey=" + KEY).encode(), {"Content-Type": "application/x-www-form-urlencoded"}).decode()))
        for category in ["../../evil", "/tmp/evil", "..", ".x", "a/b", "x" * 100, "*", " tv ", "\x01", "<b>", "'"]:
            job = lab.sab("addfile", upload=("a.nzb", good.encode()), cat=category)["nzo_ids"][0]
            lab.sab("queue")
            lab.sab("get_cats")
            lab.sab("queue", name="delete", value=job)

        before = lab.memory()

        def large(n):
            """50 MB, or a body that says so and ends early."""
            size = 50 * MB
            head = ("--x\r\nContent-Disposition: form-data; name=\"name\"; filename=\"a\"\r\n\r\n" if n % 2 else "mode=").encode()
            kind = form if n % 2 else "application/x-www-form-urlencoded"
            with socket.create_connection(("127.0.0.1", lab.port + 1000), 60) as connection:
                connection.sendall(b"POST /sabnzbd/api?mode=addfile&apikey=%s HTTP/1.1\r\nHost: x\r\nContent-Type: %s\r\nContent-Length: %d\r\n\r\n" % (KEY.encode(), kind.encode(), size) + head)
                try:
                    for _ in range(size // MB):
                        connection.sendall(b"a" * MB)
                except OSError:
                    pass
        with ThreadPoolExecutor(8) as pool:
            list(pool.map(large, range(16)))
        used = lab.memory("VmHWM:") - before
        lab.sab("queue")
        if used > 16:
            raise AssertionError("%d MB for large bodies" % used)
        if left := [*lab.ready.iterdir(), *lab.temp.iterdir(), *pathlib.Path("/tmp").glob("evil*"), *lab.home.glob("evil*")]:
            raise AssertionError("files: %s" % left)
    return lab.clean()


def kept(build, number):
    lab = Lab("kept", number, good_bots())
    lab.build = build
    seen = []
    with downloads.ending(lab):
        lab.start()
        lab.grab(ALBUM, "music")
        failed = lab.grab(MOVIE, "movies")
        lab.command("disable LAB-GOOD 3")
        lab.until(lambda: lab.slot(failed), "the job fails", pause=0.2)
        lab.grab(NEXT, "tv")
        for _ in range(2):
            lab.until(lambda: len(lab.sab("history", told=False)["history"]["slots"]) == 2 + len(seen), "the jobs ended", pause=0.2)
            jobs = lab.sab("history", told=False), lab.sab("queue", told=False)
            # a bot of the lab offers the old file again for a second after it sent it
            time.sleep(1.5)
            lab.quit()
            before = json.loads((lab.data / "arr-jobs.json").read_text("utf-8-sig"))
            lab.start()
            now = lab.sab("history", told=False), lab.sab("queue", told=False)
            if now != jobs:
                raise AssertionError("XG says\n%s\nnot\n%s" % (now, jobs))
            job = lab.grab(EPISODE, "anime")
            lab.completed(job)
            time.sleep(0.5)
            after = {entry["Id"]: entry for entry in json.loads((lab.data / "arr-jobs.json").read_text("utf-8-sig"))}
            for entry in before:
                if after.get(entry["Id"]) != entry:
                    raise AssertionError("XG changed\n%s\nto\n%s" % (entry, after.get(entry["Id"])))
            seen.append(job)
        # the names that the file has: those of the older XG too
        if wrong := RECORDED.differs("kept: names", [*after[job]]):
            raise AssertionError(wrong)
    return "%d jobs" % (3 + len(seen))


def killed(build, number):
    """The file arrives once, whatever the job was doing."""
    names = {"asked": 1, "downloading": 4, "last byte": 3, "moved": 3, "completed": 1, "next bot": 2}
    title = lambda stage: "Killed.%s.2021.1080p.mkv" % stage.title().replace(" ", ".")
    bots = [{"nick": "LAB-%d" % n, "speed": 0 if size < 4 else 2 * MB, "packs": [{"id": 1, "name": title(stage), "size": size * MB}]} for n, (stage, size) in enumerate(names.items())]
    bots.append({**bots[-1], "nick": "LAB-NEXT"})
    bots[-2]["mode"] = "silent"
    lab = Lab("killed", number, bots)
    lab.build = build
    with downloads.ending(lab):
        lab.start()
        for stage, size in names.items():
            file = lab.ready / title(stage)
            lab.release(title(stage))
            if stage == "next bot":
                feed = ET.fromstring(lab.send("/newznab/api?t=search&q=killed&apikey=" + KEY))
                links = {bot: item.findtext("link") for item in feed.iter("item") for bot in ("LAB-5", "LAB-NEXT") if bot + " " in item.findtext("description")}
                jobs = [lab.sab("addfile", upload=("a", lab.send(links[bot])), cat="tv")["nzo_ids"][0] for bot in ("LAB-5", "LAB-NEXT")]
                assert jobs[0] == jobs[1], jobs
                job = jobs[0]
                lab.command("disable LAB-5 1")
                lab.until(lambda: lab.is_logged("goes on with"), "the job left its bot")
            else:
                job = lab.grab(title(stage), "tv")
            if stage in ("downloading", "last byte"):
                # on a busy computer a short stage can be over before it is seen
                lab.until(lambda: file.exists() or lab.part_size() >= size * MB // (2 if stage == "downloading" else 1), stage, pause=0.0005)
                if file.exists():
                    print("note killed: after the stage '%s', not in it" % stage)
            elif stage == "moved":
                lab.until(file.exists, stage, pause=0.0005)
            elif stage == "completed":
                # the app imports it at once
                lab.completed(job).rename(lab.home / "imported")
            lab.kill()
            # the bot sees after a second that XG is gone: asked before, it repeats an offer that is over,
            # and XG asks again after four minutes
            time.sleep(1.5)
            lab.start()
            if stage == "completed":
                assert lab.completed(job) == file, "another file"
                time.sleep(3)
                assert not file.exists() and not lab.part_size(), "an imported file came again"
                (lab.home / "imported").rename(file)
            storage = lab.completed(job)
            if storage != file or file.read_bytes() != file_bytes(file.name, size * MB):
                raise AssertionError("%s: %s" % (stage, storage))
            print("     killed:", stage, flush=True)
        lab.files = {title(stage): size * MB for stage, size in names.items()}
        time.sleep(1)
        lab.check()
    return "%d stages" % len(names)


def many(build, number):
    """Half of them in the queue of bots that are not there."""
    lab = Lab("many-%d" % number, number, good_bots())
    lab.build = build
    with downloads.ending(lab):
        lab.start()
        # that of LAB-SILENT, which may tell of it after the other bot
        lab.release(NEXT)
        lab.quit()
        store = downloads.sqlite3.connect(lab.data / "xgobjects.sqlite")
        with store:
            columns = [row[1] for row in store.execute("PRAGMA table_info(packet)")]
            bot, *_ = store.execute("SELECT guid FROM bot WHERE name = 'LAB-SILENT'").fetchone()
            rows = [dict(zip(columns, row)) for row in store.execute("SELECT * FROM packet LIMIT 1")] * 500
            guids = [str(uuid.uuid4()) for _ in rows]
            store.executemany("INSERT INTO packet VALUES (%s)" % ",".join("?" * len(columns)), [
                [*{**row, "guid": guid, columns[1]: bot, "name": "Many.Show.S%02dE%02d.mkv" % (n // 50 + 1, n % 50), "id": n + 100, "enabled": 1}.values()] for n, (row, guid) in enumerate(zip(rows, guids))])
        store.close()
        job = {"OtherPackets": None, "LeftPackets": None, "KeepsBot": False, "Category": "tv", "Client": "Sonarr", "Priority": -100, "Added": "2026-01-01T00:00:00Z", "Finishing": False, "FileName": None, "Size": MB, "StoragePath": None,
               "JobFolder": None, "JobFolderRealPath": None, "Finished": None, "FailMessage": None}
        jobs = [{**job, "Id": "XG_%032x" % n, "PacketGuid": guids[n % 500], "Title": "Many.Show.S%02dE%02d.mkv" % (n % 500 // 50 + 1, n % 50), "State": "Active",
                 **({} if n < 500 else {"State": "Failed", "Finished": "2026-01-01T01:00:00Z", "FailMessage": "x"})} for n in range(1000)]
        (lab.data / "arr-jobs.json").write_text(json.dumps(jobs))
        lab.start()
        time.sleep(5)
        started = time.monotonic()
        for _ in range(20):
            active, ended = lab.sab("queue", told=False)["queue"]["slots"], lab.sab("history", told=False)["history"]["slots"]
        took = (time.monotonic() - started) / 20 * 1000
        if (len(active), len(ended)) != (500, 500):
            raise AssertionError("%d active, %d ended" % (len(active), len(ended)))
        return "%.0f MB with 1,000 jobs, %.0f ms for the queue and the history" % (lab.memory(), took)


def space(build, number):
    big, huge = "Space.Show.S01E01.mkv", "Space.Show.S01E02.mkv"
    # two bots: the job for one must not wait for the other
    sizes = {big: 60 * MB, huge: 400 * MB}
    lab = Lab("space-%d" % number, number, [{"nick": "LAB-%d" % n, "packs": [{"id": 1, "name": name, "size": size}]} for n, (name, size) in enumerate(sizes.items())])
    lab.build = build
    with downloads.ending(lab):
        lab.mount(lab.temp, 300 * MB)
        lab.start()
        # 30 MB more than what stays free
        lab.fill(lab.temp, 130 * MB)
        # XG looks every 5 seconds
        time.sleep(6)
        waits, fails = lab.grab(big, "tv"), lab.grab(huge, "tv")
        lab.until(lambda: lab.slot(fails), "the huge one fails", pause=0.2)
        lab.until(lambda: lab.slot(waits, "queue")["status"] == "Paused", "the big one waits", pause=0.2)
        lab.sab("queue", start=0, limit=0, category="tv")
        lab.sab("history", start=0, limit=60, category="tv")
        lab.fill(lab.temp)
        lab.until(lambda: lab.sab("queue", told=False)["queue"]["paused"], "XG is paused")
        # longer than a bot may be silent
        time.sleep(80)
        lab.sab("queue", start=0, limit=0, category="tv")
        lab.temp.joinpath("filler").unlink()
        file = lab.completed(waits)
        file = file / big if file.is_dir() else file
        if file.read_bytes() != file_bytes(big, sizes[big]):
            raise AssertionError("the file differs")
        lab.sab("history", start=0, limit=60, category="tv")
    return lab.clean()


class Hook(http.server.BaseHTTPRequestHandler):
    """A webhook that keeps what it gets."""

    def do_POST(self):
        self.server.got.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
        self.send_response(204)
        self.end_headers()

    def log_message(self, *_):
        pass


def interface(build, number):
    hook = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Hook)
    hook.got = []
    threading.Thread(target=hook.serve_forever, daemon=True).start()
    connection = {"Id": 1, "Name": "Hook", "Implementation": "Webhook", "OnGrab": True, "OnDownload": True, "OnFailure": True,
                  "Fields": {"url": "http://127.0.0.1:%d/" % hook.server_address[1], "method": "POST"}}
    silent = [{"nick": "LAB-SILENT-%d" % n, "mode": "silent", "packs": [{"id": 1, "name": NEXT, "size": SIZES[NEXT]}]} for n in range(2)]
    lab = Lab("interface-%d" % number, number, [good_bots()[0], *silent], {"AuthenticationMethod": "Basic", "Connections": json.dumps([connection])})
    lab.build = build

    def heard(*kinds):
        lab.until(lambda: len(hook.got) >= len(kinds), "the webhook hears of %s" % (kinds,), pause=0.2)
        # nothing more comes
        time.sleep(2)
        got, hook.got[:] = list(hook.got), []
        lab.told.append("webhook %s" % [(message["eventType"], message.get("message"), (message.get("release") or {}).get("releaseTitle")) for message in got])
        if len(got) != len(kinds) or any(kind not in message["eventType"] for kind, message in zip(kinds, got)):
            raise AssertionError("the webhook got %s, not %s" % (got, kinds))

    def packets():
        return [packet for packet in lab.api("GET", "/packets?pageSize=100")["records"] if packet["name"] == NEXT]

    with downloads.ending(lab):
        lab.start()
        # a folder for the category, from the next file on
        lab.api("PUT", "/config", categoryFolders=[{"category": "tv", "folder": "Shows/New"}])
        lab.sab("get_config")
        storage = lab.completed(lab.grab(EPISODE, "tv"))
        lab.told.append("stored in " + str(storage))
        if lab.ready / "Shows/New" not in storage.parents:
            raise AssertionError("stored in %s" % storage)
        heard("Grab", "Download")
        # the user stops the packet: the other bot that has the file is not asked
        lab.until(lambda: len(packets()) == 2, "both bots offer it", pause=0.5)
        job = lab.grab(NEXT, "tv")
        lab.until(lambda: any(packet["enabled"] for packet in packets()), "a bot is asked", pause=0.2)
        lab.api("PUT", "/packets/" + next(packet["guid"] for packet in packets() if packet["enabled"]), enabled=False)
        lab.until(lambda: lab.slot(job), "the job fails", pause=0.2)
        lab.sab("history", start=0, limit=60, category="tv")
        heard("Grab", "Failure")
        if any(packet["enabled"] for packet in packets()):
            raise AssertionError("another bot is asked")
        lab.sab("retry", value=job)
        # its channel goes
        lab.api("DELETE", "/channels/" + lab.api("GET", "/channels")[0]["guid"])
        lab.until(lambda: lab.slot(job), "the job fails without its channel", pause=0.2)
        # the same packet fails again: told of once
        heard("Grab")
        lab.sab("queue", start=0, limit=0, category="tv")
        lab.sab("history", start=0, limit=60, category="tv")
        lab.told.append(json.dumps(sorted((row["name"], row["status"]) for row in lab.api("GET", "/history?pageSize=100")["records"])))
    hook.shutdown()
    return lab.clean()


def as_recorded(name, test):
    def run(build, number):
        lines = test(build, number).splitlines()
        wrong = list(filter(None, [RECORDED.differs("%s: %d" % (name, n), line) for n, line in enumerate(lines, 1)]))
        if wrong:
            raise AssertionError("%d other answers\n%s" % (len(wrong), "\n".join(wrong[:20])))
        return "%d lines are as recorded" % len(lines)
    return run


TESTS = {"apps": as_recorded("apps", apps), "hostile": as_recorded("hostile", hostile), "kept": kept, "killed": killed, "many": many,
         "space": as_recorded("space", space), "interface": as_recorded("interface", interface)}


def main():
    build, *chosen = [argument for argument in sys.argv[1:] if argument != "--record"]
    build, chosen = pathlib.Path(build).resolve(), chosen or list(TESTS)

    def run(name):
        try:
            return "ok   %s: %s" % (name, TESTS[name](build, list(TESTS).index(name)))
        except Exception as error:
            return "FAIL %s: %s" % (name, error)
    with ThreadPoolExecutor(4) as pool:
        failed = False
        for line in pool.map(run, chosen):
            print(line, flush=True)
            failed |= line.startswith("FAIL")
    if left := RECORDED.end():
        print("FAIL not there any more: %s" % left)
        failed = True
    return failed


if __name__ == "__main__":
    RECORDED = Recorded("jobs", "--record" in sys.argv)
    downloads.BUILD, downloads.MOUNTS = None, []
    # how often XG looks after the jobs is a quarter of it
    os.environ["XG_COMPAT_SILENT_BOT_SECONDS"] = "60"
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as work:
        downloads.WORK = pathlib.Path(work)
        try:
            sys.exit(main())
        finally:
            for folder in downloads.MOUNTS:
                downloads.subprocess.run([*downloads.SUDO, "umount", "-l", folder], check=False)
