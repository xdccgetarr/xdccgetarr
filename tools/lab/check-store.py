#!/usr/bin/env python3
"""
xgobjects.sqlite: what XG writes, what it leaves alone, and what it says of a store it can't use.

    tools/lab/check-store.py <build dir> [<other build dir>]

With another build, an older one, both take turns on the same store. Without one, the same build
takes both parts. The store has long names in many scripts and with NUL, dates at the limits, values
that are not there and many packets. In each turn XG meets a new bot on the fake network, and is told
to stop or is killed. Only what the network changes may change. XG also writes everything again.
"""

import contextlib
import importlib.util
import json
import os
import pathlib
import re
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time
import uuid
from concurrent.futures import ThreadPoolExecutor

LAB = pathlib.Path(__file__).resolve().parent
# its Folder starts XG itself, as another user when this is root
SPEC = importlib.util.spec_from_file_location("settings", LAB / "check-settings.py")
settings = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(settings)
same = settings.same

OBJECTS = ("server", "channel", "bot", "packet", "file", "search", "api_key")
PARENTS = {"channel": "server_guid", "bot": "channel_guid", "packet": "bot_guid"}
LONG = "Ünïcödé 日本語 🎬 עברית e\u0301 " * 4000
# dates: two bits of kind, then 100 ns ticks since year 1
UTC, LOCAL, LAST = 1 << 62, -(1 << 63), 3155378975999999999
DATES = (0, LAST, UTC, UTC | LAST, LOCAL, LOCAL | LAST, LOCAL | (UTC - 36_000_000_000), UTC | 638_000_000_001_234_567)
UNIX_EPOCH = 621_355_968_000_000_000
# what the fake network changes, and only for what is on it
CHANGES = {
    "server": {"connected_time"},
    "channel": {"connected_time", "topic", "user_count"},
    "bot": {"connected_time", "last_message", "last_message_time", "last_contact", "info_speed_max", "info_speed_current",
            "info_slot_total", "info_slot_current", "info_queue_total", "info_queue_current"},
    "packet": {"last_mentioned"},
}
PACKS = [{"id": n, "name": name, "size": n << 20} for n, name in enumerate(("Été.Show.S01E01.mkv", "日本語.S01E02.mkv", "Plain.S01E03.mkv"), 1)]


def tables(path):
    """Every row of a store by its GUID, the samples and the downloads. Of a copy: XG recovers its own store after a kill."""
    with tempfile.TemporaryDirectory(dir=WORK) as folder:
        for file in path.parent.glob(path.name + "*"):
            shutil.copy(file, folder)
        with contextlib.closing(sqlite3.connect(pathlib.Path(folder) / path.name)) as store:
            store.row_factory = sqlite3.Row
            same("the check of SQLite", store.execute("PRAGMA integrity_check").fetchone()[0], "ok")
            same("rows without a parent", store.execute("PRAGMA foreign_key_check").fetchall(), [])
            found = {table: {row["guid"]: dict(row) for row in store.execute("SELECT * FROM %s ORDER BY rowid" % table)} for table in OBJECTS}
            found["download"] = {row["id"]: dict(row) for row in store.execute("SELECT * FROM download")}
            # XG adds each one again
            found["samples"] = {tuple(row) for row in store.execute(
                "SELECT time, bytes_received, bots_online, packets, server_guid, name, connected FROM snapshot s "
                "LEFT JOIN snapshot_network n ON n.snapshot_id = s.id LEFT JOIN snapshot_server v ON v.id = n.server")}
            found["meta"] = dict(map(tuple, store.execute("SELECT name, value FROM meta")))
    return found


def add(store, table, **values):
    """A row; its other columns are 0 or, where they may be, NULL."""
    row = {column: None if text else 0 for _, column, text in
           ((c[0], c[1], not c[3]) for c in store.execute("PRAGMA table_info(%s)" % table))}
    row.update(values)
    if table in OBJECTS:
        row["guid"] = row["guid"] or str(uuid.uuid4())
    if table == "download" or table.startswith("snapshot"):
        row = {name: value for name, value in row.items() if name != "id" or value}
    store.execute("INSERT INTO %s (%s) VALUES (%s)" % (table, ", ".join(row), ", ".join("?" * len(row))), list(row.values()))
    return row.get("guid")


def dates(n, *columns):
    return {column: DATES[(n + i) % len(DATES)] for i, column in enumerate(columns)}


def fill(path):
    with contextlib.closing(sqlite3.connect(path)) as store, store:
        lab, = store.execute("SELECT guid FROM channel").fetchone()
        big = 2**63 - 1
        for n in range(8):
            when = dates(n, "enabled_time", "connected_time")
            server = add(store, "server", name=LONG + str(n), port=(1 << 31) - 1 - n, **when)
            channel = add(store, "channel", server_guid=server, name="#ä\0%d" % n, enabled=n % 2, topic=LONG if n % 2 else None,
                          user_count=-n, ask_for_version=1, message_after_connect="" if n % 3 else None, **when)
            bot = add(store, "bot", channel_guid=channel, name="[ä]\0%d" % n, last_message=LONG if n % 2 else None, info_speed_max=big,
                      info_speed_current=-big - 1, info_slot_total=-1, info_queue_total=(1 << 31) - 1, **when,
                      **dates(n + 2, "last_message_time", "last_contact", "passive_dcc_time"))
            add(store, "packet", bot_guid=bot, name=LONG if n % 2 else "", id=-n, size=big, real_size=-big, real_name=LONG if n % 3 else None,
                **when, **dates(n + 2, "last_updated", "last_mentioned"))
            add(store, "file", name=LONG if n % 2 else None, tmp_name="part.%d" % n, size=big, **when)
            (path.parent / "tmp" / ("part.%d" % n)).touch()
            add(store, "search", name=LONG + str(n) if n % 2 else None, enabled=n % 2, size=-n, **when)
            add(store, "api_key", name=LONG + str(n), enabled=n % 2, error_count=-n, success_count=(1 << 31) - 1, **when)
            # in ticks without a kind
            add(store, "download", nzo_id="XG_%d" % n if n % 2 else None, name=LONG, manual=n % 2, bot="[ä]", size=big, path="/dl/" + LONG,
                started=None if n % 3 else 1, finished=UNIX_EPOCH + (1 << 54) + n, completed=n % 2, message="why\r\n\t'\"" if n % 2 else None)
            add(store, "snapshot", id=n + 1, time=300 * n, bytes_received=big, bots_online=n, packets=n)
            add(store, "snapshot_server", id=n + 1, server_guid=server, name=LONG if n % 2 else None)
            if n % 3:
                add(store, "snapshot_network", snapshot_id=n + 1, server=n + 1, connected=n % 2)
        for n in range(20_000):
            add(store, "packet", bot_guid=bot, name="Many.Show.S%02dE%04d.1080p.mkv" % (n % 50, n), id=n + 1, size=n << 20, last_updated=UTC | n)
        # it is on the network, with values that XG does not have for a bot of its own
        bot = add(store, "bot", channel_guid=lab, name="LAB-ODD", passive_dcc_time=UTC | LAST, **dates(5, "enabled_time", "connected_time"))
        for pack in PACKS:
            # asked for, so that no other bot's copy takes its place
            add(store, "packet", bot_guid=bot, id=pack["id"], name=pack["name"], size=pack["size"], real_size=7, real_name=LONG, **dates(1, "enabled_time", "last_updated"))


def add_duplicates(path):
    """What XG must remove at its start, with all that is below it."""
    with contextlib.closing(sqlite3.connect(path)) as store, store:
        server, name = store.execute("SELECT guid, name FROM server WHERE port = ?", ((1 << 31) - 8,)).fetchone()
        channel, = store.execute("SELECT guid FROM channel WHERE server_guid = ?", (server,)).fetchone()
        bot, bot_name = store.execute("SELECT guid, name FROM bot WHERE channel_guid = ?", (channel,)).fetchone()
        twice = add(store, "channel", server_guid=add(store, "server", name=name), name="#below")
        add(store, "packet", bot_guid=add(store, "bot", channel_guid=twice, name="below"), name="below", id=1)
        add(store, "channel", server_guid=server, name="#ä\x007")
        add(store, "bot", channel_guid=channel, name=bot_name)
        add(store, "packet", bot_guid=bot, name="another", id=1)


def start(build, state, n):
    """XG and the fake network, with a bot that is new in this turn."""
    bots = [{"nick": "LAB-ODD", "packs": PACKS},
            {"nick": "LAB-TURN-%d" % n, "packs": [dict(pack, name="Turn.%d.%s" % (n, pack["name"])) for pack in PACKS]}]
    scenario = state.parent / "scenario.json"
    scenario.write_text(json.dumps({"port": 16667, "channel": "#lab", "announce_every": 5, "bots": bots}))
    environment = dict(os.environ, TZ="UTC", XG_PASSIVE_DCC_PORTS="", XG_LAB_REWRITE="1")
    subprocess.run([LAB / "run.sh", build, scenario, state], env=environment, check=True, stdout=subprocess.DEVNULL)


def wait(what, ready):
    until = time.monotonic() + 60
    while not ready():
        if time.monotonic() > until:
            raise AssertionError("waited 60 seconds for " + what)
        time.sleep(0.2)


def running():
    return subprocess.run(["pgrep", "-x", "xg-lab"], stdout=subprocess.PIPE, text=True).stdout.split()


def stop(state, killed):
    if killed:
        for process in running():
            os.kill(int(process), signal.SIGKILL)
    else:
        with open(state / "cmd", "a") as commands:
            commands.write("quit\n")
    wait("XG to stop", lambda: not running())
    subprocess.run([LAB / "stop.sh", state], check=True)


def seconds(date):
    assert date < 0, "%d is no local time" % date
    return ((date & (UTC - 1)) - UNIX_EPOCH) / 10_000_000


def turn(build, state, path, n, killed):
    before = tables(path)
    add_duplicates(path)
    began = time.time()
    start(build, state, n)
    log = (state / "xg.log").read_text()

    def announced():
        """The new packets and the times of the old ones are in the store."""
        with contextlib.closing(sqlite3.connect("file:%s?mode=ro" % path, uri=True)) as store:
            times = store.execute("SELECT last_mentioned FROM packet JOIN bot ON bot.guid = bot_guid WHERE bot.name IN ('LAB-ODD', ?)",
                                  ("LAB-TURN-%d" % n,)).fetchall()
        return len(times) == 6 and all(time < 0 and seconds(time) >= began - 1 for time, in times)

    wait("the packets of the fake network in the store", announced)
    seen = time.time()
    stop(state, killed)
    after = tables(path)

    loaded = re.search(r"SqliteStore.* Load\(\) (\d+) objects", log)
    same("the number of objects in the log", loaded and int(loaded[1]), sum(len(before[table]) for table in OBJECTS) + 7)
    network = {guid for guid, row in after["server"].items() if row["name"] == "127.0.0.1"}
    for table in OBJECTS:
        # a parent comes before its children
        network |= {guid for guid, row in after[table].items() if row.get(PARENTS.get(table)) in network}
        same("the %ss, in their order" % table, list(after[table])[:len(before[table])], list(before[table]))
        for guid, old in before[table].items():
            new = after[table][guid]
            may = CHANGES.get(table, ()) if guid in network else ()
            changed = {name: (str(new[name])[:80], str(old[name])[:80]) for name in old if new[name] != old[name] and name not in may}
            same("the changes of %s %s" % (table, guid), changed, {})
        for row in after[table].values():
            for column in row:
                if row["guid"] in network and column in ("connected_time", "last_contact", "last_mentioned") and row[column] < 0:
                    assert seconds(row[column]) <= time.time(), "%s of %s is later than now" % (column, row)
    # what this turn brought
    bot, = [row for guid, row in after["bot"].items() if guid not in before["bot"]]
    same("the new bot", (bot["name"], bot["enabled"], bot["enabled_time"], bot["passive_dcc_time"]), ("LAB-TURN-%d" % n, 0, UTC, UTC))
    packets = [row for guid, row in after["packet"].items() if guid not in before["packet"]]
    same("the new packets", [(row["bot_guid"], row["id"], row["name"], row["size"], row["real_name"], row["real_size"], row["enabled_time"]) for row in packets],
         [(bot["guid"], pack["id"], "Turn.%d.%s" % (n, pack["name"]), pack["size"], "", 0, UTC) for pack in PACKS])
    for name in ("server", "channel", "file", "search", "api_key"):
        same("the number of %ss" % name, len(after[name]), len(before[name]))
    # XG writes every two seconds
    late = seen - max(seconds(row["last_mentioned"]) for row in packets)
    assert killed or late < 5, "the last packet took %.1f seconds to the store" % late
    same("the downloads", after["download"], before["download"])
    same("the samples", after["samples"], before["samples"])
    same("the notes", after["meta"], before["meta"])


def turns(xg, other):
    state = WORK / "turns/state"
    path = state / "home/.config/XG/xgobjects.sqlite"
    state.mkdir(parents=True)
    # no network yet: only the lab's server, channel and API key
    start(xg, state, 0)
    stop(state, False)
    with contextlib.closing(sqlite3.connect(path)) as store, store:
        # one that was quick to announce goes with its packets
        store.execute("PRAGMA foreign_keys = ON")
        store.execute("DELETE FROM bot")
    fill(path)
    for n, (build, killed) in enumerate(((xg, False), (other, False), (xg, True), (other, True), (xg, False)), 1):
        try:
            turn(build, state, path, n, killed)
        except Exception as error:
            raise AssertionError("turn %d, %s: %s" % (n, build.name, error)) from error


def a_new_store(xg, other):
    """Made by one, opened by the other."""
    for n, builds in enumerate(((xg, other), (other, xg))):
        folder = settings.Folder("new-%d" % n, 15581 + n)
        path = folder.data / "xgobjects.sqlite"
        folder.start_and_stop(builds[0])
        before = tables(path)
        same("the notes", sorted(before["meta"]), ["api_keys_guid", "created_by", "files_guid", "schema_version", "searches_guid", "servers_guid", "xg_version"])
        folder.start_and_stop(builds[1])
        same("the store", tables(path), before)
        same("the files", sorted(file.name for file in folder.data.glob("xgobjects*")), ["xgobjects.sqlite"])


NEVER_IMPORTED = ("WARN  Storage: Open() xgobjects.db4o was never imported into xgobjects.sqlite, which XG started empty: XG does not use it. To "
                  "import it, move xgobjects.sqlite away and start XG 3.4.0.0 once; otherwise leave it, it is not read")
CHANGED = ("WARN  Storage: Open() xgobjects.db4o changed after it was imported into xgobjects.sqlite (XG 3.3 ran again?): XG uses xgobjects.sqlite, "
           "without those changes. XG 3.4.0.0 with XG_DB_IMPORT=force imports it again; otherwise delete xgobjects.db4o")
IMPORTED = "INFO  Storage: Open() xgobjects.db4o is no longer used, its data is in xgobjects.sqlite: it can be deleted"
STOPS = "FATAL Storage: Open() XG can not open its data in {data}/ and stops: "
NOTES = "INSERT INTO meta VALUES ('db4o_size', '%d'), ('db4o_time', '2020-01-01T00:00:00.1234567Z')"
SERVER = "INSERT INTO server VALUES ('%s', 'x', 0, %%d, 0, %%d)" % uuid.uuid4()

# a store, what is done to it (SQL, a mode or its content), xgobjects.db4o next to it, and what XG says
# of it. A line that ends with "stops: " goes on in the words of each version.
STORES = {
    "read-only": (0o444, False, [STOPS + "SQLite Error 8: 'attempt to write a readonly database'."]),
    "closed": (0o000, False, [STOPS + "SQLite Error 14: 'unable to open database file'."]),
    "newer": ("PRAGMA user_version = 2", False, [STOPS + "{data}/xgobjects.sqlite has schema version 2, this XG knows up to 1: it was written by a newer XG"]),
    "no-version": ("PRAGMA user_version = 0", False, [STOPS + "SQLite Error 1: 'table meta already exists'."]),
    "no-packets": ("DROP TABLE packet", False, [STOPS + "SQLite Error 1: 'no such table: packet'."]),
    "damaged": (lambda data: data[:4096] + b"\xff" * (len(data) - 4096), False, [STOPS + "SQLite Error 11: 'database disk image is malformed'."]),
    "cut": (lambda data: data[:9000], False, [STOPS + "SQLite Error 11: 'database disk image is malformed'."]),
    "wrong-date": (SERVER % (LAST + 1, 1), False, [STOPS]),
    "wrong-number": (SERVER % (0, 1 << 31), False, [STOPS]),
    "orphan": ("INSERT INTO file SELECT guid, name, 0, 0, 0, NULL, 0, 0 FROM server; INSERT INTO bot VALUES ('%s', '%s', 'x', 0, 0, 0, NULL, 0, 0, 0, 0, 0, 0, 0, 0, 0)"
               % (uuid.uuid4(), uuid.uuid4()), False, [STOPS]),
    "older": ("DROP TABLE download; DELETE FROM meta WHERE name = 'searches_guid'", False, []),
    "empty": (lambda data: b"", False, []),
    "never-imported": ("", True, [NEVER_IMPORTED]),
    "imported": (NOTES % 4, True, [IMPORTED]),
    "changed": (NOTES % 3, True, [CHANGED]),
    "db4o-and-damaged": (lambda data: b"this is no database, whatever its name says", True, [IMPORTED, STOPS + "SQLite Error 26: 'file is not a database'."]),
}


def one_store(xg, name, port):
    change, db4o, expected = STORES[name]
    folder = settings.Folder(name, port)
    path = folder.data / "xgobjects.sqlite"
    shutil.copy(WORK / "new-0/.config/XG/xgobjects.sqlite", path)
    if isinstance(change, str):
        with contextlib.closing(sqlite3.connect(path)) as store:
            store.executescript(change)
    elif callable(change):
        path.write_bytes(change(path.read_bytes()))
    else:
        path.chmod(change)
    if db4o:
        (folder.data / "xgobjects.db4o").write_text("data")
        os.utime(folder.data / "xgobjects.db4o", ns=(0, 1_577_836_800_123_456_789))
    folder.give()
    fatal = expected and expected[-1].startswith("FATAL")
    with folder.run(xg, "waits 5 minutes" if fatal else "listening on") as ran:
        ran.send_signal(signal.SIGTERM)
        same("the exit code", ran.wait(30), 1 if fatal else 0)
    lines = [line for line in ran.lines() if " Storage: " in line]
    if expected and expected[-1] == STOPS:
        lines[-1] = lines[-1].split("stops: ")[0] + "stops: "
    same("the log", lines, [line.replace("{data}", str(folder.data)) for line in expected])
    if not fatal:
        same("the notes", len(tables(path)["meta"]), 9 if "INSERT" in str(change) else 7)


def stores(xg, other):
    def result(name):
        try:
            one_store(xg, name, 15583 + list(STORES).index(name))
        except Exception as error:
            return "%s: %s" % (name, error)

    with ThreadPoolExecutor(4) as pool:
        wrong = [result for result in pool.map(result, STORES) if result]
    assert not wrong, "\n".join(wrong)


def main():
    failed = False
    try:
        for check in (a_new_store, stores, turns):
            try:
                check(*BUILDS)
                print("ok   " + check.__name__.replace("_", " "), flush=True)
            except Exception as error:
                failed = True
                print("FAIL %s: %s" % (check.__name__, error), flush=True)
    finally:
        subprocess.run([LAB / "stop.sh", WORK / "turns/state"])
    if failed:
        print("the logs are in %s" % WORK)
        return 1
    shutil.rmtree(WORK, ignore_errors=True)
    return 0


if __name__ == "__main__":
    BUILDS = [pathlib.Path(build).resolve() for build in sys.argv[1:]]
    if len(BUILDS) not in (1, 2):
        raise SystemExit(__doc__)
    BUILDS = [BUILDS[0], BUILDS[-1]]
    WORK = settings.WORK = pathlib.Path(tempfile.mkdtemp())
    WORK.chmod(0o755)
    sys.exit(main())
