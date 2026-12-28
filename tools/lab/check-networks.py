#!/usr/bin/env python3
"""
xdcc.eu and showcases as strangers may write them, on a fake page and a fake IRC network.

    tools/lab/check-networks.py <xg build dir> [--record]

Each title that is searched gets another page: thousands of generated and broken rows, an error, a
redirect, one that takes its time, one that never ends, one that is compressed. XG must give up after a
while, with little memory. A bot lists some hundred generated lines in its channel. The log lines about
xdcc.eu, the packets in the store and showcase.json must be the recorded ones. It takes about two minutes.
"""

import argparse
import contextlib
import datetime
import gzip
import html
import http.server
import json
import pathlib
import random
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse

import compare
from recorded import Recorded

LAB = pathlib.Path(__file__).resolve().parent
KEY = "0b1f5e2a-6c3d-4e7f-9a8b-1c2d3e4f5a6b"
PAGE_PORT = 15580
BOTS = ["LAB|Serie|01", "LAB|Film|01", "LAB-PLAIN"]
# of the network whose bots are not there
CROWD = 30
# more than a page of xdcc.eu has
MAX_MEMORY_MB = 60

HEAD = "<html><body><p>I found %d results.</p><table><tr><th>Network</th><th>Channel</th><th>Bot</th><th>Slot #</th><th>Gets</th><th>Size</th><th>Name</th></tr>"
ROW = (
    '<tr><td>Lab</td><td>%s<br/><a href="irc://x"><img src="c.png"></a> <a href="#" data-s="%s" data-c="%s" data-p="x">'
    '</a></td><td>%s</td><td>#%s</td><td>0x</td><td>%s</td><td>%s</td></tr>\n'
)
NAMES = ["Lab.Show.1x%02d.ITA.mkv", "Città &amp; Nuvole %d.avi", "<b>Lab</b> &lt;%d&gt;.mkv", "日本語.%d.mkv", "Кино&nbsp;%d.mkv",
         "a\r\nb\t%d.mkv", "&#%d;x&#x4e2d;y.mkv", "&euro;&Alpha;&nosuch;&#xD800;%d.mkv", "%d &amp;amp; &quot;x&quot; &apos;.rar",
         "\x02bold\x02 \x0304red\x03 %d.mkv", "e\u0301\u200b\u202e%d.mkv", "\U0001f600 %d.mkv", "  .%d.  ", "x%d", "&#0;&#7;%d.mkv", "&AMP;&amp%d;.mkv"]
SIZES = ["2.0M", "745M", "7.7G", "40K", "123", "2 GB", "1TiB", "1.5 kib", "", "big", "-1M", "1.2.3M", "0", "0.5", "9.99999G", "1,5G", "٣M"]


def page(name):
    """The rows of a page: good ones, or broken in every way that a random choice finds."""
    choice = random.Random(name)
    rows = []
    for n in range(1, 2001):
        host = choice.choice(["127.0.0.1", "127.0.0.1", "127.0.0.1", "irc.elsewhere.example"])
        channel = choice.choice(["#lab", "#LAB", "#other"])
        bot = choice.choice(BOTS + ["lab|serie|01", "LAB|Gone|01", "<i>LAB-PLAIN</i>", " LAB-PLAIN\n"])
        pack = choice.choice([n, n, n, n, "%d " % n, "0", "-3", "", "x", "99999999999", "+7", "007"]) if name == "odd" else n
        size = choice.choice(SIZES) if name != "good" else "2.0M"
        text = choice.choice(NAMES) % n if name != "good" else "Lab.Good.%d.mkv" % n
        row = ROW % (channel, host, html.escape(channel), bot, pack, size, text)
        if name == "broken" and choice.random() < 0.6:
            for _ in range(choice.randint(1, 4)):
                at = choice.randrange(len(row))
                row = row[:at] + choice.choice(["", "", "<", ">", '"', "</td>", "<td>", "<td x>", "</tr>", "<TR>", "&", ";", "\n"]) + row[at + choice.randint(0, 9):]
        rows.append(row)
    return HEAD % len(rows) + "".join(rows) + "</table>" + ("I found more than 1000 results" if name == "odd" else "")


def one_row(host, channel, bots):
    return HEAD % len(bots) + "".join(ROW % (channel, host, channel, bot, n, "1M", "x.%d.mkv" % n) for n, bot in enumerate(bots, 1))


PAGES = {
    "good": page("good"),
    "odd": page("odd"),
    "broken": page("broken"),
    "empty": "",
    "slow": "<html><body><div class='noresult'>No result found!</div></body></html>",
    "binary": "".join(chr(random.Random(n).randrange(1, 0x2fff)) for n in range(50_000)),
    # the line of the log when no bot of a network is there: with nicks that look like bots, and without
    "gone": one_row("127.0.0.1", "#lab", ["LAB|Gone|%02d" % n for n in range(1, 6)]) + one_row("localhost", "#quiet", ["Q|1"]),
    "hosts": one_row("irc.a.example", "#lab", ["x"]) + one_row("irc.b.example", "#Lab", ["x"]),
}
NICKS = {"gone": [("lab", 1 + len(BOTS) + 1, BOTS[1::-1] + ["LAB|Vetrine"]), ("quiet", 1 + CROWD, [])]}
asked = []


class Page(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        url = urllib.parse.urlparse(self.path)
        title = urllib.parse.parse_qs(url.query).get("searchkey", [""])[0]
        asked.append((url.path, title, self.headers.get("User-Agent")))
        if title == "forbidden":
            return self.send_error(403)
        if title == "redirect":
            self.send_response(302)
            self.send_header("Location", "http://127.0.0.1:%d/secret" % PAGE_PORT)
            self.send_header("Content-Length", "0")
            return self.end_headers()
        if title == "slow":
            time.sleep(3)
        with contextlib.suppress(OSError):
            self.answer(title, PAGES.get(title, PAGES["empty"]).encode("utf-8", "replace"))

    def answer(self, title, body):
        self.send_response(200)
        if title == "compressed":
            body = gzip.compress(b" " * (500 << 20), 1)
            self.send_header("Content-Encoding", "gzip")
        if title not in ("endless", "drip"):
            self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        while title == "endless":
            self.wfile.write(b"<tr><td>" * 8192)
        while title == "drip":
            self.wfile.write(b"<tr>")
            time.sleep(1)
        self.wfile.write(body)

    def log_message(self, *args):
        pass


def lines():
    """What the bot of the showcase says."""
    choice = random.Random(7)
    words = ["ITA", "WEB", "x264", "Città", "2026", "1080p", "S01", "E04", "1x04", "2x11", "S02E03", "mkv", "avi", "pdf", "zip", "epub", "mp3",
             "FLAC", "[x]", "(y)", ".", "..", "-", "\x02b\x02", "\x0304,1c\x0f", "\u200b", "\u202e", "e\u0301", "日本", "\U0001f600", "Stagione", "Dicembre"]
    days = ["{today}", "{today}", "{days:-1}", "{days:-7}", "{days:-8}", "{days:1}", "31/02", "00/00", "{days:-180}", "99/99"]
    said = ["[XDCCManage PerlBot v1.1]", "[#LAB Novità Serie TV]", "[]", "[{today}]", "[{today}] ", "[{today}]x 1x01 mkv"]
    for n in range(300):
        name = " ".join(choice.choices(words, k=choice.randint(1, 9)))
        said.append("%s[%s]%s Lab Show %d %s" % (choice.choice(["", " ", "\x0304"]), choice.choice(days), choice.choice(["", " ", "\x0f"]), n, name))
        if n % 60 == 40:
            said.append("[#LAB Novità Edicola]")
        if n % 60 == 45:
            said.append("[#LAB Novità Film]")
    said.append("[#LAB Novità Serie TV]")
    said.append("[{today}] Lab Last Line 1x01 mkv")
    return said


def networks(folder):
    """Two networks on the one server of the lab, under its two names."""
    folder.mkdir(parents=True)
    page = {"url": "http://127.0.0.1:%d/search" % PAGE_PORT}
    lab = {"id": "lab", "server": {"host": "127.0.0.1", "port": 16667}, "channels": ["#lab"], "xdccEu": page,
           "showcases": [{"channel": "#lab", "nick": r"^LAB\|Vetrine$", "categories": ["tv", "movies", "music"],
                          "exclude": r"\bzip\b", "skipSections": "edicola"}]}
    quiet = {"id": "quiet", "server": {"host": "localhost", "port": 16667}, "channels": ["#quiet"], "xdccEu": page}
    for network in (lab, quiet):
        (folder / (network["id"] + ".json")).write_text(json.dumps(network))


def search(title):
    began = time.monotonic()
    path = "/newznab/api?" + urllib.parse.urlencode({"t": "search", "q": title, "apikey": KEY})
    status, _, body = compare.ask("GET", path, timeout=100)
    assert status == 200 and b"<error" not in body, body
    return time.monotonic() - began


def log_lines(state):
    """What XG said about xdcc.eu, without the time and the thread. The order of the networks in a line is by chance."""
    text = (state / "xg.log").read_text(errors="replace")
    found = re.findall(r"(?m)^.*? (INFO|WARN|ERROR) +(?:\[[^]]*\] )?(?:XdccEuSearch|Plugin):? (.*)$", text)
    parts = re.compile(r"(?<= packs, ).*(?=; the others)")
    ordered = lambda line: parts.sub(lambda all: ", ".join(sorted(re.split(r", (?=\d+ for )", all[0]))), line)
    return [level + " " + ordered(line) for level, line in found if line.startswith("xdcc.eu ")]


def stored(state):
    folder = state / "home/.config/XG"
    with contextlib.closing(sqlite3.connect(folder / "xgobjects.sqlite")) as store:
        packets = sorted(store.execute(
            "SELECT server.name, channel.name, bot.name, packet.id, packet.name, packet.size FROM packet JOIN bot ON packet.bot_guid = bot.guid"
            " JOIN channel ON bot.channel_guid = channel.guid JOIN server ON channel.server_guid = server.guid"))
    items = []
    for item in json.loads((folder / "showcase.json").read_text()):
        items.append({key: value for key, value in item.items() if key not in ("FirstHeard", "LastHeard")})
        # so many days ago
        items[-1]["Posted"] = (datetime.date.today() - datetime.date.fromisoformat(items[-1]["Posted"][:10])).days
    return packets, sorted(items, key=lambda item: item["Title"])


def memory(state):
    """The most XG had, in MB."""
    for path in pathlib.Path("/proc").glob("[0-9]*"):
        with contextlib.suppress(OSError):
            if str(state / "home") in (path / "environ").read_text() and "xg-lab" in (path / "cmdline").read_text().split("\0")[0]:
                return int(re.search(r"VmHWM:\s+(\d+)", (path / "status").read_text())[1]) // 1024
    raise SystemExit("ERROR XG is gone")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("build", type=pathlib.Path)
    parser.add_argument("--record", action="store_true")
    arguments = parser.parse_args()
    build = arguments.build.resolve()
    recorded = Recorded("networks", arguments.record)
    folder = pathlib.Path(tempfile.mkdtemp())
    compare.SCENARIO = folder / "scenario.json"
    bots = [{"nick": nick, "mode": "silent", "announce": False, "packs": []} for nick in BOTS]
    showcase = {"nick": "LAB|Vetrine", "every": 600, "lines": lines()}
    scenario = {"port": 16667, "channel": "#lab", "crowd": CROWD, "bots": bots, "showcases": [showcase]}
    compare.SCENARIO.write_text(json.dumps(scenario))
    state = folder / "state"
    failures = []

    def expect(what, good, detail=""):
        print(("ok   " if good else "FAIL ") + what + ("" if good else ": %s" % (detail,)))
        if not good:
            failures.append(what)

    page = http.server.ThreadingHTTPServer(("127.0.0.1", PAGE_PORT), Page)
    page.daemon_threads = True
    threading.Thread(target=page.serve_forever, daemon=True).start()
    try:
        networks(state / "home/.config/XG/networks")
        compare.start(build, state)
        compare.wait("XG to join", lambda: (state / "xg.log").read_text(errors="replace").count(" starts at ") == 2)
        # the search starts after 10 seconds, when all are there
        time.sleep(12)
        titles = [*PAGES, "forbidden", "redirect"]
        for title in titles:
            search(title)
        expect("one request for each title, for both networks", [(path, title) for path, title, _ in asked] == [("/search", title) for title in titles], asked)
        expect("the same user agent", len({agent for *_, agent in asked}) == 1, {agent for *_, agent in asked})
        found = log_lines(state)
        line = next(line for line in found if "'gone'" in line)
        for network, users, there in NICKS["gone"]:
            end = "; XG sees %d users there, %s)" % (users, "with bots such as " + ", ".join(sorted(there)) if there else "none looks like a bot")
            expect("the line about absent bots, " + network, end in line, line)
        for title, least, most in (("endless", 0, 10), ("compressed", 0, 10), ("drip", 28, 40)):
            seconds = search(title)
            expect("%s ends after %.0f seconds" % (title, seconds), least <= seconds <= most)
            expect("and is no answer", "WARN xdcc.eu '%s' failed: " % title in log_lines(state)[-1])
        used = memory(state)
        expect("%d MB at most" % used, used <= MAX_MEMORY_MB)
        compare.stop(state)
        packets, items = stored(state)
        expect("%d packets, %d items" % (len(packets), len(items)), len(packets) > 1000 and len(items) > 30)
        expect("no packet of a bot that is not there", {bot for _, _, bot, *_ in packets} <= set(BOTS))
        # the reason of a failure comes from the system
        found = [re.sub("( failed: ).*", r"\1", line) for line in found]
        for what, all_of_them in (("log", found), ("packet", packets), ("item", items)):
            wrong = list(filter(None, [recorded.differs("%s: %d" % (what, n), one) for n, one in enumerate(all_of_them, 1)]))
            expect("the recorded %ss" % what, not wrong, "\n".join(wrong[:20]))
        expect("all of them", not (left := recorded.end()), left)
    finally:
        subprocess.run([LAB / "stop.sh", state])
    if failures:
        print("the logs are in %s" % folder)
        return 1
    shutil.rmtree(folder)
    return 0


if __name__ == "__main__":
    sys.exit(main())
