#!/usr/bin/env python3
"""
What /api/v1 answers to reads and what the messages hub sends.

    tools/lab/check-api.py <build dir> [<other build dir>]

The store has long names in many scripts, values that are not there, dates at the limits and thousands
of packets. Each request says what status it must get, and the hub must send what /api/v1 then answers.
All answers, and the messages after the events of an IRC server of this check, on 127.0.0.1, must be the
recorded ones. With another build, an older one, both get the same requests at the same time.
"""

import base64
import calendar
import contextlib
import http.client
import importlib.util
import json
import os
import pathlib
import re
import shutil
import socket
import sqlite3
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from urllib.parse import quote

from recorded import Recorded

LAB = pathlib.Path(__file__).resolve().parent


def lab(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), LAB / (name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


# its XG starts a build with a home of its own, and Both two of them
web = lab("check-web")
store = lab("check-store")
# of the logs, only what an error of these parts says
web.LINE = re.compile(r"(?m)^[\d: -]{19} ((?:ERROR|FATAL) (?:ApiV1Module|KestrelHost).*)$")
UTC, LOCAL = store.UTC, store.LOCAL
NAMES = [None, "", " ", "a", "A", "á", "Á", "ab", "a b", "a-b", "a_b", "#a", "Zebra", "zebra", "éa", "Eb", "10", "9", "1", "ß", "ss", "ı", "I", "ſ",
         "İ", "日本語", "中文", "עברית", "Привет", "ελλάς", "ᾳ", "ᾼ", "ŉa", "🎬 film", "\ufffd", "\ue000", "𐐨b", "𐐀a", "ǆ", "ǅ", "ẞ", "K", "Å", "e\u0301", "\u2028line\u2029\x85", "tab\t\"quote\"\\/<&>'", "x" * 5000]
DAY = 864_000_000_000
# a whole minute: XG sorts by dates of less than all digits, and how they fall together must be the same each time
NOW = store.UNIX_EPOCH + int(time.time()) // 60 * 600_000_000
# more than one page holds, and than a client may be behind
MANY = 6000
GUID = r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}"


def guid(n):
    return "%08x-1111-4222-8333-444444444444" % n


def fill(path, irc):
    """A store that XG just made. The IDs are such that their order says nothing."""
    n = iter(range(1, 1 << 30))
    new = lambda: guid(next(n) * 0x9E3779B1 % (1 << 32))
    first = {}
    with contextlib.closing(sqlite3.connect(path)) as db, db:
        def add(table, **values):
            values["guid"] = new()
            first.setdefault(table, values["guid"])
            return store.add(db, table, **values)

        # each of these has a name
        some = None
        named = [name or "" for name in NAMES]
        # nor two of the same name, in capitals or not: XG removes the second at its start
        servers = [add("server", name=name, port=i) for i, name in enumerate(named)]
        channels = [add("channel", server_guid=servers[1 + i % 3], name=name, topic=name, user_count=-i, enabled=i % 2) for i, name in enumerate(named)]
        for i, name in enumerate(named):
            bot = add("bot", channel_guid=channels[i % 5], name=name, last_message=name, info_speed_max=2**63 - 1, info_speed_current=-i, info_slot_total=-1,
                      info_slot_current=i, info_queue_total=2**31 - 1, enabled=i % 2,
                      **store.dates(i, "last_message_time", "last_contact"), passive_dcc_time=UTC | (NOW - i * DAY))
            some = bot if i == 7 else some
            for j, other in enumerate(NAMES):
                add("packet", bot_guid=bot, id=j - 3, name=other, real_name=NAMES[(i + j) % len(NAMES)] if i % 3 else None, enabled=j % 2,
                    size=(-1, 0, 1, 999_999_999_999, 10**12, 2**63 - 1, 5 << 20)[(i + j) % 7], real_size=(0, 0, 7, 2**62)[j % 4],
                    **store.dates(i + j, "last_updated", "last_mentioned"))
            name = NAMES[i]
            add("file", name=name, tmp_name="part.%d" % i, size=2**63 - 1 - i, current_size=0)
            (path.parent / "tmp").mkdir(exist_ok=True)
            (path.parent / "tmp" / ("part.%d" % i)).touch()
            add("search", name=name or "s%d" % i, size=i - 1)
            add("api_key", name=name, enabled=i % 2, error_count=-i, success_count=i)
        many = add("bot", channel_guid=channels[7], name="Many")
        for i in range(MANY):
            add("packet", bot_guid=many, id=i + 1, name="Many.Show.S%02dE%04d.mkv" % (i % 50, i // 3), size=(i % 1000) << 20,
                last_updated=UTC | (NOW - i % 100 * 5_000_000), last_mentioned=LOCAL | (NOW - i % 9 * DAY))
        for i in range(130):
            name = NAMES[i % len(NAMES)]
            finished = NOW - i // 2 * 5_000_001
            store.add(db, "download", nzo_id="XG_%d" % i if i % 2 else None, name=name, manual=i % 3 == 0, client=name if i % 5 else None, category=name,
                      bot=NAMES[i % 7], network=NAMES[i % 11], size=2**63 - 1 - i if i % 4 else -i, started=None if i % 6 == 0 else finished + (i - 100) * 7_654_321,
                      finished=finished, completed=i % 2, message=name if i % 3 else None, path="/dl/%s" % name)
        store.add(db, "download", name="old", manual=0, size=1, finished=NOW - 400 * DAY, completed=1)
        store.add(db, "download", name="future", manual=0, size=1, finished=3155378975999999999, completed=1)
        # the only one that XG may connect to
        server = add("server", name="127.0.0.1", port=irc, enabled=1)
        channel = add("channel", server_guid=server, name="#lab", enabled=1)
        for i in range(3):
            bot = add("bot", channel_guid=channel, name="LAB-%d" % i)
            add("packet", bot_guid=bot, id=1, name="Lab.Show.S01E%02d.mkv" % i, size=1 << 20)
    return dict(first, bot=some, many=many, channel=channels[5], channel_of_many=channels[7], server=servers[2])


def requests(ids):
    """Each with its status."""
    orders = ("ascending", "descending")
    sorts = ["sortKey=%s&sortDirection=%s" % (key, order) for key in ("name", "id", "size", "lastUpdated", "lastMentioned") for order in orders]
    none, bot = guid(0), ids["bot"]
    good = ["/servers", "/channels", "/bots", "/files", "/searches", "/apikeys", "/history", "/networks", "/config", "/servers/",
            "/channels?server=" + ids["server"], "/channels?server=%20", "/channels?SERVER=" + ids["server"].upper(), "/channels?server={%s}" % ids["server"],
            "/channels?server=(%s)" % ids["server"], "/channels?server=%20" + ids["server"].replace("-", ""), "/bots?channel=" + ids["channel"],
            "/bots?channel=" + ids["channel_of_many"], "/packets", "/packets?offline=TRUE", "/packets?offline=1&pageSize=5000", "/packets?offline=0"]
    good += ["/packets?offline=true&pageSize=500&page=%d&%s" % (page, sort) for sort in sorts for page in (1, 2, 16)]
    good += ["/packets?bot=%s&pageSize=7&page=%d&%s" % (bot, page, sort) for sort in sorts for page in (1, 3, 6, 7)]
    good += ["/packets?bot=%s&%s" % (ids["many"], sort) for sort in sorts]
    good += ["/packets?offline=true&pageSize=500&size=%s" % size for size in ("0", "1", "999999999999", "1000000000000", "5000000", "%2B7", "9223372036854775807")]
    good += ["/packets?bot=%s&size=9999999&term=nothing%%00" % bot, "/packets?page=4294967&pageSize=500&offline=true", "/packets?page=99999&bot=" + bot,
             "/packets?page=%202%20&pageSize=%2B3&offline=true", "/packets?page=&pageSize=&sortKey=&sortDirection=&offline=&size=&bot=&term=",
             "/packets?offline=&offline=true", "/packets?offline=true&pageSize=5%00&page=2%00&size=3%00%00"]
    good += ["/history?pageSize=%d&page=%d&sortKey=%s&sortDirection=%s&filter=%s" % (size, page, key, order, filter)
             for key in ("completed", "name", "client", "bot", "network", "size", "duration") for order in orders
             for size, page, filter in ((500, 1, "all"), (11, 2, "completed"), (20, 1, "failed"), (7, 3, "manual"), (50, 9, "all"))]
    bad = ["/channels?server=x", "/channels?server=urn:uuid:" + none, "/channels?server=URN:uuid:" + none, "/channels?server=(%s)" % none.replace("-", ""), "/packets?pageSize=%00", "/bots?channel=1", "/packets?bot=x"]
    for path in ("/packets?", "/history?"):
        bad += [path + "page=" + value for value in ("0", "-1", "x", "1.5", "2147483648")]
        bad += [path + "pageSize=" + value for value in ("0", "x")]
        bad += [path + "page=2147483647", path + "sortKey=x", path + "sortKey=Name", path + "sortDirection=x", path + "page=x&sortKey=x", path + "sortKey=x&sortDirection=x"]
    bad += ["/history?filter=x", "/history?sortDirection=x&filter=x", "/packets?offline=yes", "/packets?size=-1", "/packets?size=x", "/packets?size=9223372036854775808",
            "/packets?term=a%00b", "/packets?term=a%C2%85b", "/packets?offline=x&size=x", "/packets?size=x&bot=x"]
    unknown = ["/channels?server=" + none, "/bots?channel=" + none, "/packets?term=%00&bot=" + none, "/bots?channel=" + ids["server"], "/nothing"]
    return [(path, status) for status, paths in ((200, good), (400, bad), (404, unknown)) for path in paths]


def cookie(xg):
    return xg.ticket()


def neutral(xg, text):
    """Without what each build has of its own."""
    return text.replace(str(xg.home), "{home}").replace(str(xg.build), "{build}").replace('"webserverPort":%d' % xg.port, '"webserverPort":{port}').replace('"port":%d,' % IRC.port, '"port":{irc},')


def basic(xg):
    """For the settings with that login."""
    return "Basic " + base64.b64encode(b"someone:xgisgreat").decode()


def told(text):
    """The dates near now as the time from it, in ticks: the store has them so."""
    def since(found):
        seconds, _, fraction = found[1].partition(".")
        ticks = (calendar.timegm(time.strptime(seconds, "%Y-%m-%dT%H:%M:%S"))) * 10_000_000 + int(fraction.ljust(7, "0")) + store.UNIX_EPOCH - NOW
        return '"{now%+d}"' % ticks if abs(ticks) < 500 * DAY else found[0]
    return re.sub(r'"(\d{4}-\d\d-\d\dT[\d:.]+)Z"', since, text)


def ask_all(both, asked):
    """Every request goes to the builds at the same time, on a connection for all."""
    def of(xg):
        connection = http.client.HTTPConnection("127.0.0.1", xg.port, timeout=60)
        answers, ticket = [], xg.ticket()
        for path, _ in asked:
            connection.request("GET", "/api/v1" + quote(path, safe="/?&=%+"), headers={"Host": "xg", "Cookie": ticket, "Authorization": basic(xg), "X-Requested-With": "lab"})
            response = connection.getresponse()
            text = response.read().decode()
            headers = sorted((name.lower(), value) for name, value in response.getheaders() if name.lower() not in ("date", "content-length"))
            answers.append((response.status, headers, neutral(xg, text)))
        connection.close()
        return answers

    all_answers = both.each(of)
    for at, (path, status) in enumerate(asked):
        answers = [answers[at] for answers in all_answers]
        for xg, answer in zip(both.all, answers):
            both.expect("%s: %s" % (xg.build.name, path), answer[0], status)
        both.same(path, *(json.dumps(answer[:2]) + " " + told(answer[2]) for answer in answers))
    return all_answers


def both_with(name, path, settings=None, variables=None, network=False):
    both = web.Both(name, settings, variables)
    for xg in both.all:
        with contextlib.closing(sqlite3.connect(shutil.copy(path, xg.data))) as db, db:
            if not network:
                db.execute("UPDATE server SET enabled = 0")
        if (path.parent / "tmp").exists():
            shutil.copytree(path.parent / "tmp", xg.data / "tmp")
    return both


def folders(both):
    """The settings of the folders name a place in the home of each."""
    for xg in both.all:
        text = (xg.data / "xg.config").read_text()
        (xg.data / "dl").mkdir()
        (xg.data / "xg.config").write_text(text.replace("HOME", str(xg.data)))


def reads():
    """every read of the lists"""
    both = both_with("reads", STORE)
    # nothing answers there: no bot comes online
    with both:
        both.expect("the number of packets", json.loads(ask_all(both, requests(IDS))[0][25][2])["totalRecords"] > MANY, True)
        status(both)


def status(both):
    """What it says of its own version is new in each."""
    texts = []
    for xg, answer in zip(both.all, both.ask("GET", "/api/v1/system/status", 200, same=False, Cookie=cookie)):
        found = json.loads(neutral(xg, answer.body.decode()))
        assert re.fullmatch(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z", found["startTime"]) and 0 <= found["uptimeSeconds"] < 600, found
        assert re.fullmatch(r"\d+(\.\d+){3}", found["version"]), found
        texts.append(json.dumps({name: value for name, value in found.items() if name not in (
            "version", "startTime", "uptimeSeconds", "runtime", "runtimeName", "runtimeVersion", "isNetCore", "databaseVersion")}) + str(list(found)))
    both.same("the status", *texts)


def configurations():
    """/config and /diskspace with other settings and variables"""
    handlers = '[{"Regex":".*\\\\.rar","Process":{"Command":"unrar","Arguments":"x","Next":{"Command":"rm","Arguments":null,"Next":null}}},{"Regex":"é"},null,{"Regex":5,"Process":{"Command":true,"Arguments":1.5}},{"Regex":"a","Regex":"b"}]'
    odd = {"IrcNick": "é日本", "IrcPasswort": "secret-of-irc", "ReadyPath": "HOME/dl/", "TempPath": "HOME/gone/", "TimeZone": "Europe/Rome", "Theme": "dark",
           "ShortDateFormat": "x", "LongDateFormat": "dddd, D MMMM YYYY", "HeaderColor": "gradient", "TimeFormat": "h(:mm)a", "MinimumFreeSpace": 5, "HistoryMaxAge": 0,
           "FileHandlers": handlers, "CategoryFolders": '{"tv":"shows","film":"é"}', "PassiveDccPorts": "wrong", "PassiveDccAddress": " 192.0.2.1 ",
           "TrustedNetworks": "10.0.0.1/8, 192.0.2.7", "AllowedHosts": "xg, LOCALHOST,*.example.org", "CertificateValidation": "DisabledForLocalAddresses",
           "AuthenticationRequired": "DisabledForLocalAddresses", "LogLevel": "debug", "InstanceName": "Mine", "UrlBase": "", "ShowRelativeDates": False}
    variables = {"XG_PASSIVE_DCC_PORTS": " 5000-5003 ", "XG_PASSIVE_DCC_IP": "wrong", "XG_PASSIVE_DCC_IP_URL": "https://ip.example.org/", "XG__LOG__LEVEL": "trace",
                 "XG__AUTH__METHOD": "Basic", "XG__AUTH__REQUIRED": "Enabled", "XG__SERVER__TRUSTEDNETWORKS": "10.1.2.3", "XG__AUTH__TRUSTCGNATIPADDRESSES": "true",
                 "XG__SERVER__ALLOWEDHOSTS": "xg", "XG__AUTH__USERNAME": "someone", "XG_CATEGORY_FOLDERS": "a=b"}
    for name, settings, given in (("odd", odd, {}), ("variables", odd, variables), ("broken", {"FileHandlers": "[{", "TimeZone": "Mars", "CategoryFolders": "true"}, {})):
        both = both_with(name, STORE, settings, given)
        folders(both)
        with both:
            for xg in both.all:
                shutil.rmtree(xg.data / "gone", ignore_errors=True)
            for client in (None, "192.0.2.9"):
                answers = both.ask("GET", "/api/v1/config", 200, same=False, client=client, Cookie=cookie, Authorization=basic)
                texts = [neutral(xg, answer.body.decode()) for xg, answer in zip(both.all, answers)]
                assert "secret" not in "".join(texts), "a secret in " + str(texts)
                both.same("/config", *texts)
            answers = both.ask("GET", "/api/v1/diskspace", 200, same=False, Cookie=cookie, Authorization=basic)
            texts = [re.sub(r'("(free|total)Space":)\d+', r"\1{\2}", neutral(xg, answer.body.decode())) for xg, answer in zip(both.all, answers)]
            both.same("/diskspace", *texts)
            ask_all(both, [("/history?pageSize=500", 200)])


class Irc:
    """An IRC server that does what the check says, for all that connect."""

    def __init__(self):
        self.socket = socket.create_server(("127.0.0.1", 0))
        self.port = self.socket.getsockname()[1]
        self.clients = []

    def accept(self, count):
        self.clients = []
        self.socket.settimeout(60)
        while len(self.clients) < count:
            client = self.socket.accept()[0]
            client.settimeout(60)
            self.clients.append([client, "", client.makefile("r", encoding="utf-8")])

    def until(self, command):
        for client in self.clients:
            for line in client[2]:
                if line.startswith("NICK "):
                    client[1] = line.split()[1].lstrip(":")
                if line.startswith("PING "):
                    client[0].sendall((":irc.lab PONG irc.lab " + line[5:]).encode())
                if line.startswith(command):
                    break
            else:
                raise AssertionError("the connection ended before " + command)

    def say(self, *lines):
        for client, nick, _ in self.clients:
            client.sendall("".join(line.replace("NICK", nick) + "\r\n" for line in lines).encode())

    def close(self):
        # nobody can come back
        self.socket.close()
        for client, _, lines in self.clients:
            client.shutdown(socket.SHUT_RDWR)
            lines.close()
            client.close()


class Client(threading.Thread):
    """A client of the hub that keeps what it gets."""

    def __init__(self, xg, polls):
        super().__init__(daemon=True)
        self.xg, self.polls = xg, polls
        self.messages, self.ended = [], None
        self.headers = {"Cookie": xg.ticket(), "X-Requested-With": "lab"}
        status, body = self.ask("POST", "/signalr/messages/negotiate?negotiateVersion=1")
        assert status == 200, status
        self.path = "/signalr/messages?id=" + json.loads(body)["connectionToken"]
        hello = '{"protocol":"json","version":1}\x1e'
        if polls:
            assert self.ask("GET", self.path) == (200, b""), "the first poll"
            assert self.ask("POST", self.path, hello)[0] == 200
        else:
            self.socket = socket.create_connection(("127.0.0.1", xg.port), timeout=60)
            head = {**self.headers, "Host": "xg", "Connection": "Upgrade", "Upgrade": "websocket", "Sec-WebSocket-Version": "13",
                    "Sec-WebSocket-Key": base64.b64encode(os.urandom(16)).decode()}
            self.socket.sendall(("GET %s HTTP/1.1\r\n%s\r\n" % (self.path, "".join("%s: %s\r\n" % item for item in head.items()))).encode())
            self.file = self.socket.makefile("rb")
            assert b" 101 " in self.file.readline(), "no WebSocket"
            while self.file.readline() != b"\r\n":
                pass
            data = hello.encode()
            # the mask is zeros: it changes nothing
            self.socket.sendall(bytes([0x81, 0x80 | len(data)]) + bytes(4) + data)
        self.start()

    def ask(self, method, path, body=None):
        connection = http.client.HTTPConnection("127.0.0.1", self.xg.port, timeout=100)
        connection.request(method, path, body, self.headers)
        response = connection.getresponse()
        answer = response.status, response.read()
        connection.close()
        return answer

    def run(self):
        for text in self.received():
            for message in filter(None, text.split("\x1e")):
                message = json.loads(message)
                if message.get("type") == 1:
                    self.messages.append(message["arguments"][0])

    def received(self):
        with contextlib.suppress(OSError):
            while self.polls:
                status, body = self.ask("GET", self.path)
                if status != 200:
                    self.ended = status
                    return
                yield body.decode()
            text = b""
            while head := self.file.read(2):
                size = head[1]
                if size > 125:
                    size = int.from_bytes(self.file.read(2 if size == 126 else 8), "big")
                data = self.file.read(size)
                if head[0] & 15 == 8:
                    return
                text += data
                if head[0] & 128:
                    yield text.decode()
                    text = b""


def quiet(clients):
    """Until no client got anything for two seconds: updates of an object come a second apart."""
    seen, since, end = None, time.monotonic(), time.monotonic() + 30
    while time.monotonic() < min(since + 2, end):
        now = [len(client.messages) for client in clients]
        if now != seen:
            seen, since = now, time.monotonic()
        time.sleep(0.05)


def hub():
    """the hub's messages after the same events, over WebSocket and long polling"""
    both = both_with("hub", STORE, network=True)
    with both:
        IRC.accept(len(both.all))
        clients = [Client(xg, polls) for xg in both.all for polls in (False, True)]
        lists = {"server": "/servers", "channel": "/channels", "bot": "/bots", "packet": "/packets?bot={guid}&pageSize=500"}

        def event(what, action):
            for client in clients:
                client.messages.clear()
            action()
            quiet(clients)
            told = []
            for at, client in enumerate(clients):
                last, added = {}, set()
                # check-writes.py has the notifications
                for message in (message for message in client.messages if message["name"] != "notification"):
                    resource = message["body"]["resource"]
                    last[message["name"], resource["name"]] = resource
                    if message["body"]["action"] == "added":
                        added.add((message["name"], resource["name"]))
                # the last message of each object is its state
                for kind in {kind for kind, _ in last}:
                    known = json.loads(client.ask("GET", "/api/v1" + lists[kind])[1])
                    for (_, name), resource in ((key, value) for key, value in last.items() if key[0] == kind):
                        now = next(item for item in known if item["guid"] == resource["guid"])
                        both.expect("%s: %s: the last message of %s" % (client.xg.build.name, what, name), steady(resource), steady(now))
                told.append({"added": sorted(added), "last": sorted(
                    (kind, name, steady(resource, True).replace(": %d," % IRC.port, ": {irc},")) for (kind, name), resource in last.items() if (kind, what) != ("server", "the join"))})
            for at, client in enumerate(clients[1:], 1):
                for kind in ("added", "last"):
                    more, less = ([item for item in a[kind] if item not in b[kind]] for a, b in ((told[at], told[0]), (told[0], told[at])))
                    both.expect("%s: %s: what is %s %s" % (client.xg.build.name, what, kind, "polled" if client.polls else "sent"), more, less)
            assert told[0]["last"], what + ": nothing came"
            both.same(what, told[0])

        def steady(resource, without_ids=False):
            text = json.dumps(resource)
            if without_ids:
                # these come with the next message of the bot
                text = re.sub(r'"last(Message|MessageTime|Contact)": ("[^"]*"|null), ', "", re.sub(GUID, "{guid}", text))
            return re.sub(r'"\d{4}-\d\d-\d\dT[\d:.]+Z"', '"{time}"', text)

        def welcome():
            IRC.until("USER ")
            IRC.say(":irc.lab 001 NICK :Welcome", ":irc.lab 376 NICK :End of MOTD")
            IRC.until("JOIN ")
            IRC.say(":NICK!x@y JOIN :#lab", ":irc.lab 332 NICK #lab :Ünï 日本語", ":irc.lab 353 NICK = #lab :NICK +LAB-0 +LAB-1 @someone",
                    ":irc.lab 366 NICK #lab :End of NAMES")

        event("the join", welcome)
        event("an offer of a new bot", lambda: IRC.say(":LAB-NEW!b@h PRIVMSG #lab :#1  5x [700M] Nëw.Show.S01E01.mkv"))
        event("offers of a bot that is known", lambda: IRC.say(*(":LAB-1!b@h PRIVMSG #lab :#%d  5x [70M] Show.S01E%02d.mkv" % (n, n) for n in range(2, 30))))
        event("the end of the connection", IRC.close)
        for client in clients:
            assert client.is_alive(), "%s: a client was closed" % client.xg.build.name
            if client.polls:
                both.expect(client.xg.build.name + ": the end of a poll", client.ask("DELETE", client.path)[0], 202)
                client.join(20)
                # 404 when it came just after the end of its connection
                assert not client.is_alive() and client.ended in (204, 404), "%s: the last poll: %s" % (client.xg.build.name, client.ended)
                both.expect(client.xg.build.name + ": a poll after it", client.ask("GET", client.path)[0], 404)
            else:
                client.socket.shutdown(socket.SHUT_RDWR)


def hub_answers():
    """what the hub answers to a client that does something else"""
    with both_with("answers", EMPTY) as both:
        path = "/signalr/messages"
        for query in ("", "?negotiateVersion=0", "?negotiateVersion=2", "?negotiateVersion=x", "?negotiateVersion=", "?negotiateVersion=-1"):
            texts = []
            for answer in both.ask("POST", path + "/negotiate" + query, 200, same=False, body={}, Cookie=cookie):
                body = re.sub(r'(?<="connection(?:Id|Token)":")'.replace("(?:Id|Token)", "Id") + r"[\w-]{22}|" + r'(?<="connectionToken":")[\w-]{22}', "{id}", answer.body.decode())
                texts.append(body + answer.get("content-type"))
            both.same("negotiate" + query, *texts)
        for method, tail, status, text in (
                ("GET", "", 400, "Connection ID required"), ("POST", "", 400, "Connection ID required"), ("DELETE", "", 400, "Connection ID required"),
                ("GET", "?id=x", 404, "No Connection with that ID"), ("POST", "?id=x", 404, "No Connection with that ID"), ("DELETE", "?id=x", 404, "No Connection with that ID"),
                ("PUT", "?id=x", 405, ""), ("GET", "/negotiate", 405, ""), ("GET", "/x", 404, "")):
            answers = both.ask(method, path + tail, status, text, same=False, Cookie=cookie)
            answers = [(answer.body, [header for header in answer.headers if header[0] not in ("date", "transfer-encoding", "content-length")]) for answer in answers]
            both.same("%s %s" % (method, path + tail), *map(str, answers))
        both.ask("POST", path + "/negotiate?negotiateVersion=1", 401, body={})
        both.ask("POST", path + "/negotiate?negotiateVersion=1", 403, body={}, Cookie=cookie, Origin="http://elsewhere.example")
        both.ask("GET", path, 401)
        both.ask("GET", path, 403, Cookie=cookie, Origin="http://elsewhere.example")

        hello = b'{"protocol":"json","version":1}\x1e'
        cases = ([hello[:9], hello[9:]], [b'{"protocol":"xml","version":1}\x1e'], [b'{"protocol":"json","version":9}\x1e'], [b"garbage\x1e"], [b"{}\x1e"], [b'{"protocol":"JSON","version":1}\x1e'], [b'{"protocol":"JSON","version":2}\x1e'], [b'{"protocol":"JSON","version":3}\x1e'], [b'{"protocol":"XML","version":3}\x1e'],
                     [hello, b'{"type":1,"invocationId":"2","target":"Foo"}\x1e'], [hello, b'{"type":1,"invocationId":2,"target":"Foo","arguments":[]}\x1e'],
                     [hello, b'{"type":1,"invocationId":"2","arguments":[]}\x1e'], [hello, b'{"type":1,"invocationId":"2","target":"Foo","arguments":{}}\x1e'],
                     [hello, b'{"type":4,"target":"Foo","arguments":[]}\x1e'], [hello, b'{"type":1,"invocationId":null,"target":"Foo","arguments":[]}\x1e'],
                     [hello, b"garbage\x1e"], [hello, b'{"a":1}\x1e'], [hello, b"x" * 40000], [hello, b'{"type":7}\x1e'], [hello, b'{"type":99}\x1e'],
                     [hello, b'{"type":6}\x1e{"type":1,"invocationId":"2","target":"Foo","arguments":[]}\x1e'],
                     [hello, b'{"type":1,"target":"Foo","arguments":[]}\x1e'], [hello, b'{"type":4,"invocationId":"3","target":"Foo","arguments":[]}\x1e'])
        with ThreadPoolExecutor(8) as pool:
            heard = [list(pool.map(lambda said: polled(xg, said), cases)) for xg in both.all]
        for said, first, last in zip(cases, heard[0], heard[-1]):
            both.same("after %r" % [part[:80] for part in said], str(first), str(last))


def polled(xg, said):
    """What a client hears that says this, one request each, and polls three times."""
    headers = {"Cookie": xg.ticket(), "X-Requested-With": "lab"}

    def ask(method, path, body=None, wait=30):
        with contextlib.closing(http.client.HTTPConnection("127.0.0.1", xg.port, timeout=wait)) as connection:
            connection.request(method, path, body, headers)
            response = connection.getresponse()
            head = sorted((name.lower(), value) for name, value in response.getheaders() if name.lower() not in ("date", "transfer-encoding", "content-length"))
            return response.status, response.read().decode(), head

    path = "/signalr/messages?id=" + json.loads(ask("POST", "/signalr/messages/negotiate?negotiateVersion=1")[1])["connectionToken"]
    heard = [ask("GET", path)]
    for part in said:
        heard.append(ask("POST", path, part)[:2])
        time.sleep(0.2)
    # what is there comes in one answer, or in more
    text = ""
    for _ in range(3):
        try:
            status, more, head = ask("GET", path, wait=1)
        except TimeoutError:
            break
        text += more
        if status != 200:
            heard.append((status, head))
            break
    return heard + [text, ask("DELETE", path)[:2]]


CHECKS = [reads, configurations, hub, hub_answers]


def main():
    global STORE, EMPTY, IDS, IRC
    IRC = Irc()
    maker = web.XG(web.BUILDS[0], "maker", {}, {})
    maker.start()
    maker.stop()
    (web.WORK / "store").mkdir()
    STORE, EMPTY = web.WORK / "store/xgobjects.sqlite", maker.data / "xgobjects.sqlite"
    shutil.copy(EMPTY, STORE)
    IDS = fill(STORE, IRC.port)

    def result(check):
        began = time.monotonic()
        try:
            check()
        except Exception as error:
            return "FAIL %s: %s: %s" % (check.__name__, type(error).__name__, error)
        return "ok   %s (%d s)" % (check.__doc__, time.monotonic() - began)

    chosen = [check for check in CHECKS if not ONLY or check.__name__ in ONLY]
    with ThreadPoolExecutor(2) as pool:
        for line in pool.map(result, chosen):
            print(line[:20000], flush=True)
            chosen = [] if line.startswith("FAIL") else chosen
    if left := web.RECORDED.end():
        print("FAIL not asked any more: %s" % left)
        chosen = []
    if not chosen:
        print("the logs are in %s" % web.WORK)
        return 1
    shutil.rmtree(web.WORK)
    return 0


if __name__ == "__main__":
    # names of checks after the folders: only these
    names = {check.__name__ for check in CHECKS}
    ONLY = [name for name in sys.argv[1:] if name in names]
    web.RECORDED = Recorded("api", "--record" in sys.argv)
    found = [pathlib.Path(build).resolve() for build in sys.argv[1:] if build not in {*names, "--record"}]
    if len(found) not in (1, 2):
        raise SystemExit(__doc__)
    web.WORK = pathlib.Path(tempfile.mkdtemp())
    web.WORK.chmod(0o755)
    web.BUILDS = [web.copy(build, "build-%d-%s" % (index + 1, build.name)) for index, build in enumerate(found)]
    sys.exit(main())
