#!/usr/bin/env python3
"""
What /api/v1 answers to reads.

    tools/lab/check-api.py <build dir> [<other build dir>]

The store has long names in many scripts, values that are not there, dates at the limits and thousands
of packets. Each request says what status it must get. All answers, also those after the events of an IRC
server of this check, on 127.0.0.1, must be the recorded ones. With another build, an older one, both get the same requests at the same time.
"""

import base64
import calendar
import contextlib
import http.client
import importlib.util
import json
import pathlib
import re
import shutil
import socket
import sqlite3
import sys
import tempfile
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
# more than one page holds
MANY = 6000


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
        assert re.fullmatch(r"\d+(\.\d+){2,3}", found["version"]), found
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


def events():
    """the lists after the events of an IRC server"""
    both = both_with("events", STORE, network=True)
    with both:
        IRC.accept(len(both.all))

        def lists(xg):
            """The server of this check with all that is below it, as /api/v1 lists them."""
            def get(path):
                with contextlib.closing(http.client.HTTPConnection("127.0.0.1", xg.port, timeout=60)) as connection:
                    connection.request("GET", "/api/v1" + path, headers={"Host": "xg", "Cookie": xg.ticket(), "X-Requested-With": "lab"})
                    response = connection.getresponse()
                    assert response.status == 200, "%s: %d" % (path, response.status)
                    return json.loads(response.read())

            servers = [server for server in get("/servers") if server["port"] == IRC.port]
            channels = get("/channels?server=" + servers[0]["guid"])
            bots = get("/bots?channel=" + channels[0]["guid"])
            packets = [packet for bot in bots for packet in get("/packets?bot=%s&pageSize=500" % bot["guid"])["records"]]
            return {"servers": servers, "channels": channels, "bots": bots, "packets": packets}

        def quiet():
            """The lists once they have been the same for two seconds."""
            seen, since, end = None, time.monotonic(), time.monotonic() + 30
            while time.monotonic() < min(since + 2, end):
                now = both.each(lists)
                if now != seen:
                    seen, since = now, time.monotonic()
                time.sleep(0.1)
            return seen

        before = both.each(lists)

        def event(what, action):
            nonlocal before
            action()
            now = quiet()
            for xg, old, new in zip(both.all, before, now):
                assert new != old, "%s: %s: nothing changed" % (xg.build.name, what)
            before = now
            for kind in now[0]:
                both.same("%s: %s" % (what, kind), *(steady(json.dumps(one[kind], ensure_ascii=False)) for one in now))

        def steady(text):
            text = re.sub(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", "{guid}", text.replace(": %d," % IRC.port, ": {irc},"))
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


CHECKS = [reads, configurations, events]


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
