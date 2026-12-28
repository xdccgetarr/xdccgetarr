#!/usr/bin/env python3
"""
Sends the requests of compare.txt to XG and compares every answer with the recorded one.

    tools/lab/compare.py <build dir> [--record] ['GET /api/v1/bots' ...]

XG first fills a store on the fake network and then starts again on it. The status, all headers and
every byte of the body must be the same as in recorded/compare.jsonl, but for what is new in each run:
the MARKS below. A date or a GUID of the store must be the one that the store has.
"""

import contextlib
import http.client
import json
import os
import pathlib
import re
import sqlite3
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timedelta

from recorded import Recorded

LAB = pathlib.Path(__file__).resolve().parent
SCENARIO = LAB / "scenarios/bots.json"
LAST_PACKET = "Passive.Show.S01E47.720p.mkv"
PORT = 15556
LOGIN = '{"username":"xdccgetarr","password":"xgisgreat"}'

TIME = re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{0,6}[1-9])?Z")
GUID = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}")
# what each run has of its own
MARKS = [
    (re.compile(r"(?m)^date: .*"), "date: {now}"),
    (re.compile(r'(?<="uptimeSeconds":)\d+|(?<="lastDuration":)[\d.]+|(?<="ended":"{time}","duration":)[\d.]+'), "{seconds}"),
    (re.compile(r'(?<="connectionId":")[\w-]{22}(?=")|(?<="connectionToken":")[\w-]{22}(?=")'), "{connection}"),
    (re.compile(r'(?<="version":")[^"]*(?=","startTime":)'), "{version}"),
    (re.compile(r'(?<="databaseVersion":)"[^"]*"'), "{version}"),
    (re.compile(r'(?<="freeSpace":)\d+|(?<="totalSpace":)\d+'), "{bytes}"),
    (re.compile(r"(?<![\d.])%d(?!\d)" % PORT), "{port}"),
]

# the time columns of the store: two bits of kind, then 100 ns ticks since year 1
DATES = {
    "bot": ("last_message_time", "last_contact"),
    "packet": ("last_updated", "last_mentioned"),
}


def ask(method, path, body=None, cookie=None, timeout=30):
    connection = http.client.HTTPConnection("127.0.0.1", PORT, timeout=timeout)
    headers = {"X-Requested-With": "lab"}
    if body is not None:
        headers["Content-Type"] = "application/json"
    if cookie:
        headers["Cookie"] = cookie
    connection.request(method, path, body, headers)
    response = connection.getresponse()
    content = response.read()
    connection.close()
    return response.status, [(name.lower(), value) for name, value in response.getheaders()], content


def wait(what, ready):
    until = time.monotonic() + 60
    while time.monotonic() < until:
        try:
            if ready():
                return
        except (OSError, http.client.HTTPException):
            pass
        time.sleep(0.2)
    raise SystemExit("ERROR waited 60 seconds for " + what)


def interface(build):
    """A page and a file for the web server, as check.sh has them."""
    files = build / "ui"
    (files / "assets").mkdir(parents=True, exist_ok=True)
    (files / "index.html").write_text("<!doctype html><title>lab-ui</title>")
    (files / "assets/lab.js").write_text('console.log("lab-asset")')
    # the ETag and Last-Modified come from the file's time
    for file in ("index.html", "assets/lab.js"):
        os.utime(files / file, (1_700_000_000, 1_700_000_000))


def start(build, state, only_xg=False):
    environment = dict(os.environ, XG_LAB_PORT=str(PORT), XG_PASSIVE_DCC_PORTS="")
    if only_xg:
        environment["LAB_XG_ONLY"] = "1"
    subprocess.run([LAB / "run.sh", build, SCENARIO, state], env=environment, check=True, stdout=subprocess.DEVNULL)
    wait("the web server", lambda: ask("GET", "/api/v1/auth")[0] == 200)


def stop(state):
    """XG alone: the fake network goes on."""
    with open(state / "cmd", "a") as commands:
        commands.write("quit\n")
    wait("XG to stop", lambda: "OnShutdown() done" in (state / "xg.log").read_text(errors="replace"))
    time.sleep(1)


def login():
    _, headers, _ = ask("POST", "/api/v1/login", LOGIN)
    return next(value.split(";")[0] for name, value in headers if name == "set-cookie")


def stored_values(path):
    """The GUIDs of a store, and its dates as /api/v1 writes them."""
    guids, dates = {"00000000-0000-0000-0000-000000000000"}, set()
    with contextlib.closing(sqlite3.connect(path)) as store:
        for table in ("server", "channel", "bot", "packet", "file", "search", "api_key"):
            guids.update(guid for guid, in store.execute("SELECT guid FROM " + table))
        for table, columns in DATES.items():
            for row in store.execute("SELECT %s FROM %s" % (", ".join(columns), table)):
                for binary in row:
                    seconds, ticks = divmod(binary & ((1 << 62) - 1), 10_000_000)
                    date = (datetime(1, 1, 1) + timedelta(seconds=seconds)).isoformat()
                    dates.add((date + ".%07d" % ticks).rstrip("0").rstrip(".") + "Z")
    return guids, dates


def neutral(answer, folders, guids, dates, names):
    """The answer as text, without what each run has of its own."""
    status, headers, body = answer
    # a length changes with what is marked in the body, which is compared itself
    lines = sorted("%s: %s" % (name, "{right}" if (name, value) == ("content-length", str(len(body))) else value) for name, value in headers)
    text = "\n".join(["HTTP %d" % status, *lines, "", body.decode("utf-8", "backslashreplace")])
    for folder, name in folders.items():
        text = text.replace(str(folder), name)
    new = {}
    text = GUID.sub(lambda m: "{%s}" % names[m[0]] if m[0] in names else "{stored}" if m[0] in guids else new.setdefault(m[0], "{new %d}" % len(new)), text)
    text = TIME.sub(lambda m: "{stored time}" if m[0] in dates else "{time}", text)
    for pattern, mark in MARKS:
        text = pattern.sub(mark, text)
    return text


def main():
    arguments = [argument for argument in sys.argv[1:] if argument != "--record"]
    if not arguments:
        raise SystemExit(__doc__)
    build = pathlib.Path(arguments[0]).resolve()
    lines = map(str.strip, (LAB / "compare.txt").read_text().splitlines())
    requests = arguments[1:] or [line for line in lines if line and not line.startswith("#")]
    recorded = Recorded("compare", "--record" in sys.argv, 20_000)
    # no cleanup by `with`: the logs stay for a look when something fails
    folder = pathlib.Path(tempfile.mkdtemp())
    state = folder / "state"
    print("the logs are in %s" % folder, flush=True)
    wrong = 0
    try:
        interface(build)
        start(build, state)
        cookie = login()
        wait("the packets", lambda: LAST_PACKET.encode() in ask("GET", "/api/v1/packets?offline=true", None, cookie)[2])
        # all bots have told of all theirs
        time.sleep(3)
        stop(state)
        guids, dates = stored_values(state / "home/.config/XG/xgobjects.sqlite")
        start(build, state, True)
        # every bot is back in the channel
        wait("the bots", lambda: ask("GET", "/api/v1/bots", None, cookie)[2].count(b'"connected":true') == 4)
        # until the task that runs every 5 seconds has run
        time.sleep(6)
        names = {item["guid"]: item["name"] for kind in ("servers", "channels", "bots") for item in json.loads(ask("GET", "/api/v1/" + kind, None, cookie)[2])}
        ids = {name: guid for guid, name in names.items()}
        for request in requests:
            method, path, *body = request.split(None, 2)
            path = re.sub(r"\{(.+?)\}", lambda found: ids[found[1]], path)
            answer = ask(method, path, body[0] if body else None, cookie)
            difference = recorded.differs(request, neutral(answer, {state: "{data}", build: "{build}"}, guids, dates, names))
            print("FAIL " + difference if difference else "ok   " + request)
            wrong += bool(difference)
    finally:
        subprocess.run([LAB / "stop.sh", state])
    if not arguments[1:]:
        if left := recorded.end():
            print("FAIL not asked any more: %s" % left)
            wrong += len(left)
    print("%d of the requests are not as expected" % wrong)
    return wrong > 0


if __name__ == "__main__":
    sys.exit(main())
