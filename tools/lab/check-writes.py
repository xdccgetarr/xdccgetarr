#!/usr/bin/env python3
"""
What /api/v1 changes: right requests and wrong ones, two at once, one that is cut, a disk that is full.

    tools/lab/check-writes.py <build dir> [<other build dir>]

The answers, the logs, and at the end the store and xg.config must be the recorded ones. With another build,
an older one, both get the same requests at the same time. It needs no network: what XG would connect to is
on 127.0.0.1, also the webhook of this check.
"""

import contextlib
import http.server
import importlib.util
import io
import json
import pathlib
import re
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import zipfile
from concurrent.futures import ThreadPoolExecutor

from recorded import Recorded

LAB = pathlib.Path(__file__).resolve().parent


def lab(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), LAB / (name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


web, store = lab("check-web"), lab("check-store")
web.LINE = re.compile(r"(?m)^[\d: -]{19} ((?:INFO |WARN |ERROR|FATAL) (?:ApiV1Module|ConnectService|FileActions|FileSystem|CategoryFolders|PassiveDcc|SecuritySettings): (?!DetectAddress).*)$")
PASSWORD = web.PASSWORD
# the login's settings change only with one that is not the default
OWN = "own one of the lab"
GUID = r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}"
NONE = "00000000-1111-4222-8333-444444444444"
SERVER, CHANNEL, BOT, PACKET, OTHER_PACKET, FILE, GONE_FILE, SEARCH, OTHER_SEARCH, KEY, SECOND, BELOW = (
    "%08x-1111-4222-8333-444444444444" % n for n in range(1, 13))
MASK = "********"
BACKUP = r"xg_\d{4}\.\d\d\.\d\d_\d{4}(_\(\d\))?\.zip"


# of the packets
NOW = store.UTC | (store.UNIX_EPOCH + int(time.time()) * 10_000_000)


def fill(path):
    with contextlib.closing(sqlite3.connect(path)) as db, db:
        store.add(db, "server", guid=SERVER, name="irc.invalid", port=6667)
        store.add(db, "channel", guid=CHANNEL, server_guid=SERVER, name="#lab", enabled=1)
        store.add(db, "bot", guid=BOT, channel_guid=CHANNEL, name="[LAB]-Bot")
        store.add(db, "packet", guid=PACKET, bot_guid=BOT, id=1, name="Lab Show @everyone \"é\".mkv", size=3 << 20, last_updated=NOW, last_mentioned=NOW)
        store.add(db, "packet", guid=OTHER_PACKET, bot_guid=BOT, id=2, name="told.mkv", real_name="réal.mkv", size=1, real_size=1023, last_updated=NOW, last_mentioned=NOW)
        store.add(db, "server", guid=SECOND, name="second.invalid", port=6697)
        store.add(db, "channel", guid=BELOW, server_guid=SECOND, name="#below")
        for guid, name in ((FILE, "part.é"), (GONE_FILE, "part.gone")):
            store.add(db, "file", guid=guid, name="Näme", tmp_name=name, size=10, current_size=0)
        for guid, name in ((SEARCH, "one"), (OTHER_SEARCH, "two")):
            store.add(db, "search", guid=guid, name=name, size=5)
        store.add(db, "api_key", guid=KEY, name="Sonarr", enabled=1)
        for n in range(3):
            store.add(db, "download", name="d%d" % n, manual=0, size=1, finished=store.UNIX_EPOCH + int(time.time()) * 10_000_000, completed=1)


class Writes(web.Both):
    """The builds on the store of this check."""

    # from that address comes what is not in the recorded log
    unlogged = r"error reading a body|203\.0\.113\.77"

    def __init__(self, name, settings=None, variables=None):
        super().__init__(name, settings, variables)
        for xg in self.all:
            shutil.copy(STORE, xg.data)
            for folder in ("tmp", "dl"):
                (xg.data / folder).mkdir()
            for name in ("part.é", "part.gone"):
                (xg.data / "tmp" / name).touch()
            xg.guids = {}

    def __enter__(self):
        super().__enter__()
        self.each(lambda xg: setattr(xg, "cookie", xg.ticket()))
        return self

    def neutral(self, xg, text):
        """Without what each build has of its own; a new GUID by the order in which it comes."""
        for own, name in ((str(xg.home), "{home}"), (str(xg.build), "{build}"), (xg.build.name, "{name}"), (":%d" % xg.port, ":{port}")):
            text = text.replace(own, name)
        # another server of the check
        text = re.sub(r"(127\.0\.0\.1:)\d{4,5}\b", r"\1{port}", text)
        # which of those that write at once is the first one
        text = re.sub(r"192\.0\.2\.\d via", "{client} via", text)
        text = re.sub(GUID, lambda found: found[0] if found[0].endswith("-1111-4222-8333-444444444444") else xg.guids.setdefault(found[0], "{%d}" % len(xg.guids)), text)
        text = re.sub(r'("id":")[0-9a-f]{12,}"', r'\1{id}"', text)
        text = re.sub(BACKUP, "{backup}", re.sub(r'("id":|/backup/)\d+|("size":)\d+(?=,"time")', r"\1\2{number}", text))
        # so soon after it was enabled, a server is not connected
        text = re.sub(r'("(?:errorCode|lastError)":)("[^"]*"|\w+)', r"\1{error}", text)
        return re.sub(r'"\d{4}-\d\d-\d\dT[\d:.]+Z"', '"{time}"', text)

    def log(self, xg):
        # a backup may be of a minute later; the library says why a zip is none
        lines = [re.sub(BACKUP, "{backup}", re.sub("(It is no zip file: ).*", r"\1", line)) for line in super().log(xg)]
        return sorted(line for line in lines if not re.search(self.unlogged, line))

    def restarted(self):
        """XG ends by itself, and Docker starts it again."""
        def again(xg):
            assert xg.process.wait(30) == 0, "XG ended with an error"
            xg.text += xg.log.read_text()
            xg.start()
        self.each(again)

    def write(self, method, path, status, contains="", body=None, compare=True, **headers):
        """`HOME` in a body is the folder of each; the answer without what is its own."""
        def content(xg):
            text = body if isinstance(body, bytes) else json.dumps(body).encode()
            return text.replace(b"HOME", str(xg.data).encode()).replace(b"PORT", str(xg.port).encode())

        answers = self.ask(method, "/api/v1" + path, status, contains, content if body is not None else None, same=False,
                           Cookie=lambda xg: xg.cookie, **headers)
        texts = [self.neutral(xg, answer.body.decode()) for xg, answer in zip(self.all, answers)]
        if compare:
            self.same("%s %s %s" % (method, path, "" if body is None else body), *texts)
        return [json.loads(answer.body) if answer.body else None for answer in answers]

    def wrong_ones(self, method, path, bodies, status=400):
        for body in bodies:
            self.write(method, path, status, body=body)

    def results(self):
        """Once they have ended: the stores and the settings."""
        found = []
        for xg in self.all:
            tables = store.tables(xg.data / "xgobjects.sqlite")
            # connections() has the history
            for table in ("samples", "meta", "download"):
                del tables[table]
            text = json.dumps(tables, default=str).replace(str(NOW), '"{now}"')
            text = re.sub(r'("\w+_(?:time|contact)": )-?\d{12,}', r'\1"{time}"', self.neutral(xg, text))
            settings = {name: self.neutral(xg, value.replace("&quot;", '"').replace('"', "'")) for name, value in xg.settings().items()
                        if name not in ("Password", "PasswordSalt", "WebserverPort")}
            found.append({"store": json.loads(text), "xg.config": settings,
                          "files": sorted(re.sub(BACKUP, "{backup}", str(path.relative_to(xg.data))) for path in xg.data.rglob("*") if not re.search(r"xgobjects|log|xg.lock|sessionkey|xg\.pid|arr-jobs|networks\.hosts", str(path))),
                          })
            self.expect("the mode of xg.config", oct((xg.data / "xg.config").stat().st_mode & 0o777), "0o600")
        for part in found[0]:
            if isinstance(found[0][part], dict):
                for key in {key: 0 for side in found for key in side[part]}:
                    self.same("%s, %s" % (part, key), *(side[part].get(key) for side in found))
            else:
                self.same(part, *(side[part] for side in found))

    def __exit__(self, kind, error, trace):
        if not kind:
            self.each(web.XG.stop)
            self.results()
            # the rest of the end, without another stop
            for xg in self.all:
                xg.text = self.neutral(xg, xg.text)
            stop, web.XG.stop = web.XG.stop, lambda xg: None
            try:
                super().__exit__(kind, error, trace)
            finally:
                web.XG.stop = stop
        else:
            super().__exit__(kind, error, trace)


BODIES = [b"[]", b"x", b"{", b'"a"', b"null", b"x" * 65537, b"\xff"]


def objects():
    """networks, channels, packets, files, history, searches and API keys"""
    with Writes("objects") as both:
        ask, bad = both.write, both.wrong_ones
        bad("POST", "/servers", BODIES + [None, b"", {}, {"name": None}, {"name": ""}, {"name": " "}, {"name": "a b"}, {"name": "a\nb"}, {"name": 1}, {"name": "x" * 256},
                                          {"name": "irc.INVALID "}, {"name": "x", "port": 0}, {"name": "x", "port": 65536}, {"name": "x", "port": "1"}, {"name": "x", "port": 1.5},
                                          {"name": "x", "port": 1e3}, {"name": 1, "port": -1}, {"port": 99999}])
        ask("POST", "/servers", 201, body={"name": " Ircs://127.0.0.1 ", "x": 1})
        ask("POST", "/servers", 201, body={"name": "127.0.0.1", "port": 1})
        ask("POST", "/servers", 201, body={"name": "127.0.0.2"})
        for path, status in (("x", 400), (NONE, 404), (CHANNEL, 404), ("urn:uuid:" + SERVER, 400)):
            for kind in ("servers", "channels", "packets", "searches"):
                ask("PUT", "/%s/%s" % (kind, path if path != CHANNEL else FILE), status, body={"enabled": "x"})
            for kind in ("servers", "channels", "files", "searches"):
                ask("DELETE", "/%s/%s" % (kind, path if path != CHANNEL else PACKET), status)
        for path in ("/servers/" + SERVER, "/channels/" + CHANNEL, "/packets/" + PACKET):
            bad("PUT", path, BODIES + [None, {}, {"enabled": None}, {"enabled": 1}, {"enabled": "true"}])
        for enabled in (False, True, True, False):
            ask("PUT", "/channels/{%s}" % CHANNEL.upper(), 200, body={"enabled": enabled})
        ask("PUT", "/servers/" + SERVER, 200, body={"enabled": False})

        bad("POST", "/channels", BODIES + [{}, {"serverGuid": SERVER}, {"serverGuid": "x", "name": "#a"}, {"serverGuid": SERVER, "name": "a b"}, {"serverGuid": SERVER, "name": "##"},
                                           {"serverGuid": SERVER, "name": " #LAB"}, {"serverGuid": SERVER, "name": "lab"}, {"name": "x"}, {"serverGuid": 1, "name": 1, "messageAfterConnect": 1},
                                           {"serverGuid": SERVER, "name": "x" * 201}, {"serverGuid": SERVER, "name": "x", "messageAfterConnect": "é" * 201},
                                           {"serverGuid": SERVER, "name": "x", "messageAfterConnect": "x" * 401}, {"serverGuid": SERVER, "name": "x", "messageAfterConnect": "a\r\nb"}])
        ask("POST", "/channels", 404, body={"serverGuid": NONE, "name": "x"})
        for xg in both.all:
            text = json.dumps({"serverGuid": SERVER, "name": "#a,0"}).encode()
            head = "POST /api/v1/channels HTTP/1.1\r\nHost: xg\r\nConnection: close\r\nX-Requested-With: lab\r\nCookie: %s\r\nContent-Length: %d\r\n\r\n"
            answer = xg.raw((head % (xg.cookie, len(text))).encode() + text)
            both.expect("a channel with a comma", (answer.status, b"must not have commas" in answer.body), (400, True))
        for n, message in enumerate((None, "", "  ", " /msg x é ", "é" * 200)):
            ask("POST", "/channels", 201, body={"serverGuid": SERVER, "name": ("Chan%d", " #Chan%d ")[n % 2] % n, "messageAfterConnect": message})
        bad("PUT", "/channels/" + CHANNEL, [{"messageAfterConnect": "x" * 401}, {"messageAfterConnect": "é" * 201}, {"messageAfterConnect": 1}, {"askForVersion": 0}, {"messageAfterConnect": None}])
        for body in ({"askForVersion": True}, {"messageAfterConnect": " hello "}, {"messageAfterConnect": "x", "askForVersion": False, "enabled": True}, {"messageAfterConnect": " "}):
            ask("PUT", "/channels/" + CHANNEL, 200, body=body)

        for enabled in (False, True, True, False, True):
            ask("PUT", "/packets/" + PACKET, 200, body={"enabled": enabled})
        bad("POST", "/release", BODIES + [{}, {"guid": 1}, {"guid": "x"}, {"guid": ""}])
        ask("POST", "/release", 404, body={"guid": NONE})
        ask("POST", "/release", 200, body={"guid": "(%s)" % OTHER_PACKET.upper()})

        both.each(lambda xg: (xg.data / "tmp/part.gone").unlink())
        for guid in (FILE, GONE_FILE):
            ask("DELETE", "/files/" + guid, 204)
            ask("DELETE", "/files/" + guid, 404)
        ask("DELETE", "/history", 204)
        ask("DELETE", "/history", 204)
        ask("GET", "/history", 200, '"totalRecords":0')

        bad("POST", "/searches", BODIES + [{}, {"name": ""}, {"name": " "}, {"name": 1}, {"name": "x" * 256}, {"name": "a", "size": -1}, {"name": "a", "size": 2**63}, {"size": 1}, {"name": "a", "size": "1"}])
        for body, status in (({"name": " term "}, 201), ({"name": "term"}, 200), ({"name": "Term", "size": 2**63 - 1}, 201), ({"name": "one", "size": 5}, 200)):
            ask("POST", "/searches", status, body=body)
        bad("PUT", "/searches/" + SEARCH, BODIES + [{}, {"name": " "}, {"name": "two"}, {"size": -1}, {"name": "", "size": "x"}])
        for body in ({"name": "one"}, {"size": 7}, {"name": " öne ", "size": 0}):
            ask("PUT", "/searches/" + SEARCH, 200, body=body)
        ask("DELETE", "/searches/" + OTHER_SEARCH, 204)

        bad("POST", "/apikeys", BODIES + [{}, {"name": " "}, {"name": "x" * 101}, {"name": 1}, {"name": " sonarr"}])
        made_keys = ask("POST", "/apikeys", 201, body={"name": " Rädarr "})
        ids = {xg: made["id"] for xg, made in zip(both.all, made_keys)}
        for method, body, status in (("PUT", None, 400), ("PUT", {"enabled": "x"}, 400), ("PUT", {"enabled": True}, 200), ("PUT", {"enabled": False}, 200), ("DELETE", None, 204), ("DELETE", None, 404)):
            for answer in both.ask(method, lambda xg: "/api/v1/apikeys/" + ids[xg].upper(), status, body=body, same=False, Cookie=lambda xg: xg.cookie):
                both.expect("the key in the answer", '"enabled":%s' % json.dumps(body.get("enabled")) in str(answer) if status == 200 else True, True)
        ask("PUT", "/apikeys/" + KEY, 404, body={"enabled": "x"})
        ask("DELETE", "/apikeys/x", 404)

        # what is below it goes too, and what comes after it stays what it is
        ask("DELETE", "/servers/" + SERVER, 204)
        for path in ("/channels", "/bots", "/files", "/searches"):
            ask("GET", path, 200)
        for path in ("/channels/" + CHANNEL, "/packets/" + PACKET):
            ask("PUT", path, 404, body={"enabled": True})
        ask("PUT", "/channels/" + BELOW, 200, '"name":"#below"', body={"enabled": True})
        ask("DELETE", "/servers/" + SERVER, 404)
        both.each(lambda xg: time.sleep(2.5))
        ask("DELETE", "/channels/" + BELOW, 204)
        for method, path in (("POST", "/config"), ("PATCH", "/servers"), ("PUT", "/servers"), ("DELETE", "/config"), ("DELETE", "/channels")):
            both.ask(method, "/api/v1" + path, 405, body={}, Cookie=lambda xg: xg.cookie)
        both.ask("DELETE", "/api/v1/history", 403, X_Requested_With=None, Cookie=lambda xg: xg.cookie)


def lists():
    """what the lists say after each change"""
    with Writes("lists") as both:
        def read(xg):
            found = {}
            for kind in ("servers", "channels", "bots", "packets", "files", "searches", "apikeys"):
                path = "/api/v1/" + kind + ("?offline=true&pageSize=500" if kind == "packets" else "")
                answer = xg.raw(("GET %s HTTP/1.1\r\nHost: xg\r\nConnection: close\r\nX-Requested-With: lab\r\nCookie: %s\r\n\r\n" % (path, xg.cookie)).encode())
                assert answer.status == 200, "%s: %s" % (path, answer)
                items = json.loads(answer.body)
                for item in items["records"] if kind == "packets" else items:
                    found[kind, item.get("guid") or item["id"]] = item
            return found

        before = both.each(read)

        def told(method, path, status, body=None):
            nonlocal before
            both.write(method, path, status, body=body)
            now, sides = both.each(read), []
            for xg, old, new in zip(both.all, before, now):
                changes = [(kind, "deleted", {"id": name}) for kind, name in old if (kind, name) not in new]
                changes += [(key[0], "updated" if key in old else "added", item) for key, item in new.items() if old.get(key) != item]
                sides.append(sorted(both.neutral(xg, json.dumps(change, sort_keys=True, ensure_ascii=False, separators=(",", ":"))) for change in changes))
            before = now
            both.same("the lists after %s %s" % (method, path), *("\n".join(side) for side in sides))
            assert sides[0], "%s %s: nothing changed" % (method, path)

        told("PUT", "/channels/" + CHANNEL, 200, {"enabled": False, "askForVersion": True})
        told("POST", "/channels", 201, {"serverGuid": SERVER, "name": "new"})
        told("PUT", "/packets/" + PACKET, 200, {"enabled": True})
        told("PUT", "/packets/" + PACKET, 200, {"enabled": False})
        told("PUT", "/searches/" + SEARCH, 200, {"name": "other"})
        told("POST", "/searches", 201, {"name": "new"})
        told("DELETE", "/searches/" + SEARCH, 204)
        told("POST", "/apikeys", 201, {"name": "new"})
        told("DELETE", "/files/" + FILE, 204)
        told("DELETE", "/channels/" + CHANNEL, 204)
        told("DELETE", "/servers/" + SERVER, 204)


CONFIG_WRONG = [
    {"autoRegisterNickserv": 1}, {"ircNick": ""}, {"ircNick": "a b"}, {"ircNick": " a"}, {"ircNick": 5}, {"ircNick": "a\tb"}, {"ircPassword": 1}, {"ircPassword": "a\nb"}, {"ircPassword": "x" * 1025},
    {"ircRegisterEmail": []}, {"maxDownloadSpeedInKB": -1}, {"maxDownloadSpeedInKB": 2**31}, {"readyPath": 1}, {"readyPath": "HOME/../x"}, {"readyPath": "HOME/loop/x"}, {"tempPath": "a/../b"},
    {"useWebserver": "x"}, {"webserverPort": 0}, {"webserverPort": 65536}, {"maxDownloads": -1}, {"maxDownloads": "3"}, {"backupInterval": 0}, {"backupInterval": 8}, {"backupRetention": 91},
    {"historyMaxAge": 3651}, {"bindAddress": "example.org"}, {"bindAddress": "x" * 65}, {"bindAddress": "1.2.3"}, {"bindAddress": "x" * 64}, {"urlBase": "/a b"}, {"urlBase": "/a/../b"}, {"urlBase": "a//b"}, {"urlBase": "x" * 201},
    {"instanceName": " "}, {"instanceName": "x" * 65}, {"instanceName": "a\nb"}, {"applicationUrl": "xg.example.com"}, {"applicationUrl": "ftp://x"}, {"applicationUrl": "http://u:p@x"},
    {"applicationUrl": "http://x/?a"}, {"applicationUrl": "http://x/#a"}, {"applicationUrl": "http://"}, {"applicationUrl": "http://x/" + "y" * 1020}, {"applicationUrl": "javascript:alert(1)"},
    {"applicationUrl": "http://x:99999"}, {"backupFolder": ""}, {"backupFolder": "../x"}, {"backupFolder": "x" * 1025}, {"backupFolder": "a\tb"},
    {"authenticationMethod": "none"}, {"authenticationMethod": "1"}, {"authenticationRequired": "x"}, {"certificateValidation": "x"}, {"certificateValidation": 1}, {"trustedNetworks": "10.0.0.0/8"},
    {"trustedNetworks": ["x", "0.0.0.0/0", "10.0.0.0/33"]}, {"trustedNetworks": [1]}, {"trustedNetworks": ["10.0.0.%d" % n for n in range(101)]}, {"trustedNetworks": ["1" * 65]}, {"trustedNetworks": ["::/0", "10.0.0.1,10.0.0.2"]},
    {"allowedHosts": ["a b"]}, {"allowedHosts": ["http://x"]}, {"allowedHosts": ["*x", "x:80", "*.1.2.3.4"]}, {"allowedHosts": ["h%d" % n for n in range(51)]}, {"allowedHosts": ["x" * 256]},
    {"logLevel": "warn"}, {"logLevel": 1}, {"logSizeLimit": 0}, {"logSizeLimit": 11}, {"shortDateFormat": "x"}, {"longDateFormat": ""}, {"timeFormat": "HH:MM"}, {"timeZone": "Mars/Base"},
    {"theme": "Dark"}, {"theme": "x" * 33}, {"headerColor": "red"}, {"showRelativeDates": 0}, {"enableColorImpairedMode": "x"}, {"categoryFolders": {}}, {"categoryFolders": [1]},
    {"categoryFolders": [{"category": "tv"}]}, {"categoryFolders": [{"category": "tv", "folder": 1}]}, {"categoryFolders": [{"category": "*", "folder": "x"}, {"category": ".x", "folder": "x"}]},
    {"categoryFolders": [{"category": "tv", "folder": "/x"}, {"category": "a", "folder": "../x"}, {"category": "b", "folder": "~x"}, {"category": "c", "folder": ""}, {"category": "d", "folder": "a\u200bb"}]},
    {"categoryFolders": [{"category": "tv", "folder": "x"}, {"category": " TV ", "folder": "y"}]}, {"categoryFolders": [{"category": "c%d" % n, "folder": "x"} for n in range(101)]},
    {"categoryFolders": [{"category": "é", "folder": "x"}]}, {"categoryFolders": [{"category": "a", "folder": "x" * 256}]}, {"allCategoryFolders": "x"}, {"minimumFreeSpace": 99}, {"passiveDccPorts": "x"},
    {"passiveDccPorts": "5000-4000"}, {"passiveDccPorts": "1:2:3"}, {"passiveDccPorts": 5}, {"passiveDccAddress": "::1"}, {"passiveDccAddress": "x"}, {"passiveDccAddressUrl": "ftp://x"},
    {"passiveDccAddressUrl": "http://u:p@x/"}, {"confirm": 1}, {"ircNick": "a b", "webserverPort": 0, "theme": "x", "timeZone": "x", "headerColor": "x", "longDateFormat": "x", "bindAddress": "x y", "backupFolder": " ", "maxDownloads": -1, "readyPath": "..", "categoryFolders": 1, "passiveDccPorts": "x", "allowedHosts": ["x y"], "authenticationMethod": "x", "logLevel": "x"},
    # these need a confirmation
    {"authenticationMethod": "external"}, {"authenticationMethod": "Basic"}, {"authenticationRequired": "disabledForLocalAddresses"}, {"authenticationRequired": "disabledForLocalhost"},
    {"allowedHosts": ["elsewhere"]}, {"certificateValidation": "disabled"}, {"certificateValidation": "disabledForLocalAddresses"},
    {"authenticationMethod": "basic", "authenticationRequired": "disabledForLocalAddresses", "trustedNetworks": ["10.0.0.0/8", "192.0.2.1"], "allowedHosts": ["*"], "certificateValidation": "disabled", "confirm": False},
]


def only_with_the_password(both, xg):
    """Who needs the login changes with the web password, and XG's own folders are none for downloads."""
    def put(status, says, **body):
        text = json.dumps(body).encode()
        head = "PUT /api/v1/config HTTP/1.1\r\nHost: xg\r\nConnection: close\r\nX-Requested-With: lab\r\nX-Forwarded-For: 203.0.113.77\r\nCookie: %s\r\nContent-Length: %d\r\n\r\n"
        answer = xg.raw((head % (xg.cookie, len(text))).encode() + text)
        both.expect("%s for %s" % (says, body), (answer.status, says in answer.body.decode()), (status, True))

    before = xg.settings()
    external = {"authenticationMethod": "external", "ircNick": "never"}
    put(400, '"passwordRequired":true', **external)
    put(400, "Confirm these changes", **external, password=OWN)
    for change in ({**external, "confirm": True}, {"authenticationRequired": "disabledForLocalhost", "confirm": True}, {"trustedNetworks": ["192.0.2.0/24"]}):
        put(401, '"passwordRequired":true', **change)
        put(401, "The password is wrong", **change, password="wrong")
    put(400, "password must be a string", **external, confirm=True, password=1)
    for field in ("readyPath", "tempPath"):
        for folder in ("", "/", "/..", "/Backups", "/networks/x", "/LOGS"):
            put(400, field + (" must not be inside" if folder == "/.." else " is XG's data folder"), **{field: str(xg.data) + folder})
        put(400, field + " is XG's data folder", **{field: str(xg.home)})
        put(400, field + " has the name of a file of XG", **{field: str(xg.data) + "/xg.logouts"})
        put(400, field + " is where the backups go", **{field: str(xg.home / "both/manual/x"), "backupFolder": str(xg.home / "both")})
    both.expect("the settings", xg.settings(), before)


def settings():
    """the settings: every field, wrong ones, what must be confirmed, and a restart"""
    # the default folders of the two are written in another way
    base = {"ReadyPath": "/tmp/HOME/dl/", "TempPath": "/tmp/HOME/tmp/", "Password": OWN}
    both = Writes("settings", base)
    # of a file that is missing at the start
    both.unlogged += "|RemoveFile"
    for xg in both.all:
        file = xg.data / "xg.config"
        file.write_text(file.read_text().replace("/tmp/HOME", str(xg.data)))
        (xg.data / "loop").symlink_to(xg.data / "loop")
        for folder in (xg.data, xg.data / "dl"):
            (folder / "ui-link").symlink_to(xg.build / "ui")
    with both:
        ask = both.write
        both.wrong_ones("PUT", "/config", BODIES + CONFIG_WRONG + [{"readyPath": "HOME/ui-link/x"}, {"backupFolder": "HOME/ui-link"}])
        for xg in both.all:
            for field in ("readyPath", "tempPath", "backupFolder"):
                answer = xg.raw(("PUT /api/v1/config HTTP/1.1\r\nHost: xg\r\nConnection: close\r\nX-Requested-With: lab\r\nCookie: %s\r\nContent-Length: %d\r\n\r\n%s" % (
                    xg.cookie, len(body := json.dumps({field: "%s/UI/x" % xg.build})), body)).encode())
                both.expect("%s: %s in the ui folder" % (xg.build.name, field), (answer.status, "must not be inside XG's ui folder" in str(answer)), (400, True))
        both.wrong_ones("PUT", "/config", [{"categoryFolders": [{"category": "tv", "folder": "ui-link/x"}], "readyPath": "HOME/dl"}])
        for xg in both.all:
            only_with_the_password(both, xg)
        for body in ({}, None, {"x": 1}, {"ircPassword": ""}, {"readyPath": " ", "tempPath": ""}, {"ircPassword": "nick & <serv> \"é\" ", "ircNick": "Läb", "ircRegisterEmail": " a@b ", "autoRegisterNickserv": True},
                     {"ircPassword": ""}, {"maxDownloads": 2, "backupInterval": 3, "backupRetention": 90, "historyMaxAge": 0, "minimumFreeSpace": 200},
                     {"readyPath": " HOME/new dl", "tempPath": "HOME/new/tmp/"}, {"categoryFolders": [{"category": " tv ", "folder": " shows/é/ "}, {"category": "Film", "folder": "Film"}], "allCategoryFolders": True},
                     {"readyPath": "HOME/dl"}, {"categoryFolders": []}, {"categoryFolders": [{"category": "tv", "folder": "TV"}], "allCategoryFolders": False},
                     {"bindAddress": " LOCALHOST ", "urlBase": "xg/", "instanceName": " Mine ", "applicationUrl": " https://xg.example.com:5556/xg "}, {"bindAddress": "[::1]", "urlBase": "/", "applicationUrl": ""}, {"bindAddress": ""},
                     {"backupFolder": " Backups/é "}, {"logLevel": " DEBUG ", "logSizeLimit": 10}, {"shortDateFormat": "YYYY-MM-DD", "longDateFormat": "dddd, D MMMM YYYY", "timeFormat": "h(:mm)a", "timeZone": "Europe/Rome",
                      "showRelativeDates": False, "theme": "dark", "headerColor": "gradient", "enableColorImpairedMode": True}, {"timeZone": ""},
                     {"passiveDccPorts": " 5000-5002, 6000:7000 ", "passiveDccPortsFile": " /x/y ", "passiveDccAddress": "192.0.2.1", "passiveDccAddressUrl": "http://127.0.0.1:1/"}, {"passiveDccPorts": "", "passiveDccAddress": " "},
                     {"trustedNetworks": [" 10.1.2.3/8 ", "192.0.2.1", "10.0.0.0/8", ""]}, {"allowedHosts": ["XG.", "*.Example.org", "[::1]", "xg"]}, {"authenticationMethod": "Forms"},
                     {"authenticationRequired": "disabledForLocalhost", "confirm": True}, {"trustedNetworks": ["10.0.0.0/8", "172.16.0.0/12"], "confirm": True}, {"trustedNetworks": []},
                     {"authenticationMethod": "BASIC", "authenticationRequired": "enabled", "confirm": True}):
            ask("PUT", "/config", 200, body={**(body or {}), "password": OWN}, Authorization=web.basic(password=OWN))
        # in effect at once: the login of before is none now
        both.ask("GET", "/api/v1/servers", 401, Cookie=lambda xg: xg.cookie)
        ask("PUT", "/config", 200, body={"authenticationMethod": "forms", "password": OWN}, Authorization=web.basic(password=OWN))
        ask("PUT", "/config", 200, body={"authenticationMethod": "external", "allowedHosts": ["*"], "confirm": True, "password": OWN})
        both.ask("GET", "/api/v1/servers", 200)
        ask("PUT", "/config", 200, body={"authenticationMethod": "forms", "authenticationRequired": "disabledForLocalAddresses", "certificateValidation": "disabled", "allowedHosts": ["xg", "elsewhere"], "confirm": True, "password": OWN})
        ask("PUT", "/config", 200, body={"certificateValidation": "enabled", "authenticationRequired": "enabled", "confirm": True, "password": OWN})
        both.ask("GET", "/api/v1/servers", 401)
        both.ask("GET", "/api/v1/auth", 400, host="other")

        handler = {"regex": r".*\.rar", "process": {"command": " unrar ", "arguments": " x %PATH% ", "next": {"command": "rm", "arguments": "é \"q\""}}}
        deep = {"command": "a", "arguments": "b"}
        for _ in range(20):
            deep = {"command": "a", "arguments": "b", "next": deep}
        wrong = [{}, {"fileHandlers": None}, {"fileHandlers": {}}, {"fileHandlers": [1]}, {"fileHandlers": [{}]}, {"fileHandlers": [{**handler, "regex": " "}]},
                 {"fileHandlers": [{**handler, "regex": 1}]}, {"fileHandlers": [{"regex": "x", "process": 1}]}, {"fileHandlers": [{"regex": "x", "process": {}}]}, {"fileHandlers": [{"regex": "x", "process": {"command": 1}}]},
                 {"fileHandlers": [{"regex": "x", "process": {"command": "a", "arguments": "b", "next": {"command": " ", "arguments": "x" * 4097}}}]}, {"fileHandlers": [{"regex": "x", "process": deep}]}, {"fileHandlers": [handler] * 51},
                 {"fileHandlers": [handler], "password": 1}]
        both.wrong_ones("PUT", "/config/filehandlers", BODIES + wrong)
        # XG reads the patterns only once the password is right
        both.write("PUT", "/config/filehandlers", 400, "regular expression", body={"fileHandlers": [{**handler, "regex": "("}], "password": OWN}, compare=False)
        ask("PUT", "/config/filehandlers", 401, body={"fileHandlers": [handler]})
        ask("PUT", "/config/filehandlers", 401, body={"fileHandlers": [handler], "password": "wrong"})
        ask("PUT", "/config/filehandlers", 200, body={"fileHandlers": [handler, handler], "password": OWN})
        ask("GET", "/config", 200, "unrar")
        both.restart()
        ask("GET", "/config", 200, "unrar")


def variables():
    """what a variable sets can not be changed"""
    given = {"XG__AUTH__METHOD": "Forms", "XG__AUTH__REQUIRED": "Enabled", "XG__SERVER__TRUSTEDNETWORKS": "10.0.0.0/8 192.0.2.1", "XG__SERVER__ALLOWEDHOSTS": "xg,other", "XG__LOG__LEVEL": "info",
             "XG_CATEGORY_FOLDERS": "tv,Film", "XG_PASSIVE_DCC_PORTS": "5000", "XG_PASSIVE_DCC_IP": "192.0.2.1"}
    with Writes("variables", None, given) as both:
        both.wrong_ones("PUT", "/config", [
            {"authenticationMethod": "external", "authenticationRequired": "disabledForLocalhost", "trustedNetworks": [], "allowedHosts": ["xg"], "categoryFolders": [], "passiveDccPorts": "5001", "passiveDccAddress": ""},
            {"logLevel": "debug"}, {"allCategoryFolders": True}, {"categoryFolders": [{"category": "tv", "folder": "x"}, {"category": "Film", "folder": "Film"}]}])
        same = {"authenticationMethod": "forms", "authenticationRequired": "enabled", "trustedNetworks": ["192.0.2.1", "10.0.0.0/8"], "allowedHosts": ["other", "xg"], "logLevel": "info", "allCategoryFolders": False,
                "categoryFolders": [{"category": "film", "folder": "Film"}, {"category": "tv", "folder": "tv"}], "passiveDccPorts": "5000", "passiveDccAddress": "192.0.2.1", "passiveDccPortsFile": "/x", "readyPath": "HOME/dl2"}
        both.write("PUT", "/config", 200, body=same)


class Receiver(http.server.ThreadingHTTPServer):
    """The server of a webhook. The first part of a path says of which build it is, the second what to answer."""

    daemon_threads = True

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.got, self.arrived = [], threading.Condition()
        threading.Thread(target=self.serve_forever, daemon=True).start()

    def wait(self, count, seconds=10):
        with self.arrived:
            self.arrived.wait_for(lambda: len(self.got) >= count, seconds)
            got, self.got = self.got, []
        return got


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_POST(self):
        if self.headers.get("Transfer-Encoding") == "chunked":
            body = b""
            while size := int(self.rfile.readline(), 16):
                body += self.rfile.read(size + 2)[:size]
            self.rfile.readline()
        else:
            body = self.rfile.read(int(self.headers["Content-Length"]))
        build, answer = self.path.split("?")[0].strip("/").split("/")[:2]
        with self.server.arrived:
            self.server.got.append((build, self.command, self.path.replace("/" + build, "/{build}", 1), self.headers.get("Content-Type"), self.headers.get("Authorization"),
                                    self.headers.get("Host"), json.loads(body)))
            self.server.arrived.notify_all()
        if answer == "hang":
            time.sleep(15)
            return
        if answer == "endless":
            # a body without an end: nobody reads it
            self.send_response(200)
            self.end_headers()
            with contextlib.suppress(OSError):
                for _ in range(200):
                    self.wfile.write(b"x" * 65536)
            return
        self.send_response(int(answer))
        if answer == "302":
            self.send_header("Location", "http://127.0.0.1:%d/%s/204" % (self.server.server_address[1], build))
        self.send_header("Content-Length", "0")
        self.end_headers()

    do_PUT = do_POST

    def log_message(self, *_):
        pass


def connections():
    """the connections and what they send"""
    receiver = Receiver()
    port = receiver.server_address[1]
    # nothing listens there
    closed = web.port()
    base = {"ApplicationUrl": "http://xg.example.com/xg/", "InstanceName": "Läb"}
    neutral = lambda text: re.sub(r"(127\.0\.0\.1:)\d{4,5}\b", r"\1{port}", text)
    with Writes("connections", base) as both:
        names = {xg: xg.build.name for xg in both.all}

        def ask(method, path, status, contains="", body=None):
            text = None if body is None else json.dumps(body)
            answers = both.ask(method, "/api/v1" + path, status, contains, None if text is None else lambda xg: text.replace("BUILD", names[xg]).encode(), same=False, Cookie=lambda xg: xg.cookie, wait=20)
            texts = [answer.body.decode().replace(names[xg], "BUILD") for xg, answer in zip(both.all, answers)]
            texts = [re.sub(r'(?<="lockoutUntil":)\d{13}', "{until}", re.sub(r"again in [45]:\d\d", "{time}", text)) for text in texts]
            both.same("%s %s %s" % (method, path, "" if text is None else neutral(text)), *map(neutral, texts))
            return texts[0]

        def received(count):
            got = receiver.wait(count * len(set(names.values())))
            sides = [[item[1:] for item in got if item[0] == names[xg]] for xg in both.all]
            # without the backslash before each sign of Discord's markdown
            sides = [[(*item[:-1], json.loads(re.sub(r'\\\\([^\w\s"\\])', r"\1", json.dumps(item[-1]))) if "embeds" in item[-1] else item[-1]) for item in side] for side in sides]
            sides = [re.sub(r'"timestamp": "[\dT:.-]+Z"', '"timestamp": "{time}"', json.dumps(side, sort_keys=True)) for side in sides]
            both.same("the messages", *map(neutral, sides))
            both.expect("how many messages", len(json.loads(sides[0])), count)
            return json.loads(sides[0])

        ask("GET", "/notification", 200, "[]")
        ask("GET", "/notification/schema", 200)
        ask("GET", "/notifications", 200, '"totalRecords":0')
        ask("DELETE", "/notifications", 204)
        for query in ("?page=0", "?level=x", "?sortDirection=x", "?pageSize=x&level=x"):
            ask("GET", "/notifications" + query, 400)
        fields = lambda **values: [{"name": name, "value": value} for name, value in values.items()]
        hook = "http://127.0.0.1:%d/BUILD/" % port
        everything = dict.fromkeys(("onGrab", "onDownload", "onFailure", "onHealthIssue", "onHealthRestored", "includeHealthWarnings"), True)
        webhook = {"name": " Höok ", "implementation": "webhook", **everything, "fields": fields(url=hook + "204?token=sécret&x=1", Method="PUT", username="usér", password="p:ass word", more="x")}
        discord = {"name": "Dis", "implementation": "Discord", "onGrab": True, "fields": fields(webHookUrl=hook + "204/id/token-of-discord", username="Böt", avatar="https://example.com/a.png", author="Me")}
        for wrong in (*([body] for body in (1, "x")), {}, {"name": "x"}, {"name": 1, "implementation": 1}, {"name": "x", "implementation": "Slack"}, {"name": "x" * 101, "implementation": "Discord"},
                      {**webhook, "onGrab": 1}, {**webhook, "fields": 1}, {**webhook, "fields": None}, {**webhook, "fields": []}, {**webhook, "fields": [1, {"name": 1}]}, {**webhook, "fields": fields(url="x")},
                      {**webhook, "fields": fields(url="ftp://x/")}, {**webhook, "fields": fields(url="http://u:p@x/")}, {**webhook, "fields": fields(url=hook + "204", method="GET")},
                      {**webhook, "fields": fields(url="x" * 2049)}, {**webhook, "password": 1}, {**discord, "fields": fields(avatar="x")}):
            ask("POST", "/notification", 400, body=wrong)
        for path in ("/notification/x", "/notification/9"):
            ask("PUT", path, 404, body=webhook)
            ask("DELETE", path, 404)
        ask("POST", "/notification", 401, "passwordRequired", body=webhook)
        for one in (webhook, discord):
            ask("POST", "/notification", 201, "********", body={**one, "password": PASSWORD})
        ask("POST", "/notification", 400, "already", body={**webhook, "name": "HÖOK", "password": PASSWORD})
        saved = json.loads(ask("GET", "/notification", 200))

        def values(connection, **others):
            fields = [{"name": field["name"], "value": others.get(field["name"], field["value"])} for field in connection["fields"]]
            return {**connection, "fields": fields}

        discord, webhook = saved
        # the test of a connection that is not saved needs no password
        ask("POST", "/notification/test", 200, "{}", body={"name": "x", "implementation": "Webhook", "fields": fields(url=hook + "204")})
        got = received(1)
        assert got[0][5]["eventType"] == "Test" and got[0][5]["applicationUrl"] == "http://xg.example.com/xg/", got
        ask("POST", "/notification/test", 401, body=webhook)
        for one in saved:
            ask("POST", "/notification/test", 200, body={**one, "password": PASSWORD})
        got = received(2)
        assert "Basic" in str(got) and "token=" in str(got), got
        for answer, says in (("302", "The server answered 302 Found"), ("404", "The server answered 404 Not Found"), ("500", "500 Internal Server Error")):
            ask("POST", "/notification/test", 400, says, body={"name": "x", "implementation": "Webhook", "fields": fields(url=hook + answer)})
            received(1)
        ask("POST", "/notification/test", 200, body={"name": "x", "implementation": "Webhook", "fields": fields(url=hook + "endless")})
        received(1)
        ask("POST", "/notification/test", 400, "Could not reach the server: Connection refused (127.0.0.1:%d)" % closed, body={"name": "x", "implementation": "Webhook", "fields": fields(url="http://127.0.0.1:%d/?token=sec" % closed)})
        ask("POST", "/notification/test", 400, body={"name": "x"})
        ask("POST", "/notification/test", 400, body={**webhook, "id": -1})

        # a saved secret goes nowhere else
        elsewhere = {**values(webhook, url="http://127.0.0.1:1/BUILD/204?x"), "password": PASSWORD}
        for method, path in (("PUT", "/notification/1"), ("POST", "/notification/test")):
            ask(method, path, 400, "enter the Password again", body=elsewhere)
        ask("PUT", "/notification/1", 401, body=webhook)
        ask("PUT", "/notification/1", 400, "already", body={**webhook, "name": "dis", "password": PASSWORD})
        ask("PUT", "/notification/1", 200, body={**values(webhook, username="other"), "name": "Hook", "password": PASSWORD})

        # a download that somebody asks for
        for enabled in (True, False):
            both.write("PUT", "/packets/" + PACKET, 200, body={"enabled": enabled})
        got = received(2)
        both.expect("the methods", sorted(item[0] for item in got), ["POST", "PUT"])
        ask("PUT", "/notification/2", 200, body={**discord, "onGrab": False, "password": PASSWORD})
        both.write("POST", "/release", 200, body={"guid": OTHER_PACKET})
        received(1)
        # it fails later, and the log does not have the address
        ask("PUT", "/notification/1", 200, body={**values(webhook, url=hook + "500?token=sécret&x=1", password="p:ass word"), "name": "Hook", "password": PASSWORD})
        both.write("PUT", "/packets/" + PACKET, 200, body={"enabled": True})
        received(1)
        failed = "Send() Grab to 'Hook' failed: The server answered 500 Internal Server Error"
        both.each(lambda xg: store.wait(failed, lambda: failed in xg.text + xg.log.read_text()))
        both.logged(failed)
        for text in ("cret&", "token-of-discord", "p:ass"):
            both.logged(text, 0)
        ask("DELETE", "/notification/2", 401)
        ask("DELETE", "/notification/2", 204, body={"password": PASSWORD})
        ask("GET", "/notification", 200)
        both.restart()
        ask("GET", "/notification", 200, "Hook")


def network():
    """what takes effect at once on a fake network: servers, channels, packets, files and settings, with their events and messages"""
    receiver = Receiver()
    with contextlib.ExitStack() as ends, Writes("network", {"ApplicationUrl": "http://xg.example.com"}) as both:
        # what they say of a finished file differs
        both.unlogged = "FinishFile|RemoveFile"
        ask = both.write
        names = {xg: xg.build.name for xg in both.all}
        files = {"GOOD": "Good.Show.S01E01.mkv", "SLOW": "Slow.Show.S01E02.mkv", "KEPT": "Kept.Show.S01E03.mkv", "OTHER": "Announced.Name.mkv", "REFUSE": "Never.Comes.mkv", "WRONG": "Wrong.Port.mkv"}
        more = {"GOOD": {}, "SLOW": {"speed": 100_000}, "KEPT": {"speed": 400_000}, "OTHER": {"offer_name": "zzzzzz.mkv"}, "REFUSE": {"mode": "refuse"}, "WRONG": {"mode": "evil"}}
        ports = {xg: [web.port() for _ in range(len(files) + 1)] for xg in both.all}
        for xg in both.all:
            irc, *others = ports[xg]
            bots = [{"nick": "LAB-" + bot, "mode": "good", "ports": [port], "packs": [{"id": 1, "name": files[bot], "size": 2 << 20}], **more[bot]} for bot, port in zip(files, others)]
            scenario = xg.home / "network.json"
            scenario.write_text(json.dumps({"port": irc, "channel": "#lab", "announce_every": 3, "bots": bots}))
            xg.irc = open(xg.home / "irc.log", "w+")
            ends.callback(subprocess.Popen([sys.executable, "-u", LAB / "fakeirc.py", scenario], stdout=xg.irc, stderr=xg.irc).kill)

        def happened(xg):
            return [json.loads(line) for line in (xg.home / "irc.log").read_text().splitlines() if line.startswith("{")]

        def until(what, is_so, seconds=60):
            def wait(xg):
                end = time.monotonic() + seconds
                while not is_so(xg):
                    if time.monotonic() > end:
                        raise AssertionError("%s: not after %d seconds: %s" % (names[xg], seconds, what))
                    time.sleep(0.05)
            both.each(wait)

        def get(xg, path):
            request = "GET /api/v1%s HTTP/1.1\r\nHost: xg\r\nX-Requested-With: lab\r\nConnection: close\r\nCookie: %s\r\n\r\n" % (path, xg.cookie)
            answer = xg.raw(request.encode())
            found = json.loads(answer.body)
            assert answer.status == 200, "%s: %s" % (path, answer)
            return found["records"] if isinstance(found, dict) else found

        def irc(event, count=1, **fields):
            return lambda xg: sum(all(one.get(name) == value for name, value in {"event": event, **fields}.items()) for one in happened(xg)) >= count

        def packet(xg, bot):
            return next((one for one in get(xg, "/packets?pageSize=100&term=" + files[bot].split(".")[0]) if one["name"] == files[bot]), None)

        def want(bot, count=1, comes=True):
            until("%s has its packet" % bot, lambda xg: packet(xg, bot))
            guids = {xg: packet(xg, bot)["guid"] for xg in both.all}
            both.ask("POST", "/api/v1/release", 200, '"enabled":true', lambda xg: json.dumps({"guid": guids[xg]}).encode(), same=False, Cookie=lambda xg: xg.cookie)
            if comes:
                until("%s sends" % bot, lambda xg: any(one["currentSize"] for one in coming(xg, bot)))

        def coming(xg, bot):
            return [one for one in get(xg, "/files") if one["name"] == files[bot]]

        def ended(bot, status, name=None):
            until("%s in the history" % bot, lambda xg: any(one["status"] == status and one["name"] == (name or files[bot]) for one in get(xg, "/history?pageSize=100")))

        def parts(xg):
            return sorted(path.name for path in (xg.data / "tmp").iterdir())

        # another nick and a password for the next connection, and a hook for everything
        ask("PUT", "/config", 200, body={"ircNick": "livenick", "minimumFreeSpace": 100})
        hook = [{"name": "url", "value": "http://127.0.0.1:%d/BUILD/204" % receiver.server_address[1]}, {"name": "method", "value": "POST"}]
        body = json.dumps({"name": "hook", "password": PASSWORD, "implementation": "Webhook", "onGrab": True, "onDownload": True, "onFailure": True, "fields": hook})
        both.ask("POST", "/api/v1/notification", 201, "", lambda xg: body.replace("BUILD", names[xg]).encode(), same=False, Cookie=lambda xg: xg.cookie)

        servers = both.ask("POST", "/api/v1/servers", 201, "", lambda xg: json.dumps({"name": "127.0.0.1", "port": ports[xg][0]}).encode(), same=False, Cookie=lambda xg: xg.cookie)
        server = {xg: json.loads(answer.body)["guid"] for xg, answer in zip(both.all, servers)}
        until("XG connects with its new nick", irc("user_registered", nick="livenick"))
        until("the server is shown as connected", lambda xg: any(one["guid"] == server[xg] and one["connected"] for one in get(xg, "/servers")))

        def add_channel(count):
            answers = both.ask("POST", "/api/v1/channels", 201, "", lambda xg: json.dumps({"serverGuid": server[xg], "name": "#lab"}).encode(), same=False, Cookie=lambda xg: xg.cookie)
            until("XG joins", irc("user_joined", count))
            return {xg: json.loads(answer.body)["guid"] for xg, answer in zip(both.all, answers)}

        def change(method, path, status, body=None):
            both.ask(method, path, status, "", body, same=False, Cookie=lambda xg: xg.cookie)

        channel = add_channel(1)
        # asked three times
        want("REFUSE", comes=False)
        want("GOOD", comes=False)
        ended("GOOD", "completed")
        want("OTHER", comes=False)
        ended("OTHER", "completed", "zzzzzz.mkv")
        want("WRONG", comes=False)
        ended("WRONG", "failed")

        # the user stops a download by its file
        want("SLOW")
        change("DELETE", lambda xg: "/api/v1/files/" + coming(xg, "SLOW")[0]["guid"], 204)
        until("the part is gone", lambda xg: parts(xg) == ["part.gone", "part.é"])

        change("PUT", lambda xg: "/api/v1/channels/" + channel[xg], 200, {"enabled": False})
        until("XG leaves", irc("user_parted"))
        change("PUT", lambda xg: "/api/v1/channels/" + channel[xg], 200, {"enabled": True})
        until("XG is back", irc("user_joined", 2))

        ended("REFUSE", "failed")

        # a channel goes with what its bots send
        want("SLOW")
        change("DELETE", lambda xg: "/api/v1/channels/" + channel[xg], 204)
        until("XG leaves again", irc("user_parted", 2))
        ended("SLOW", "failed")
        until("the part is gone too", lambda xg: parts(xg) == ["part.gone", "part.é"])

        # a server goes, and what its bots send comes to its end
        add_channel(3)
        want("KEPT")
        change("DELETE", lambda xg: "/api/v1/servers/" + server[xg], 204)
        until("XG disconnects", irc("user_disconnected"))
        until("the file is there", lambda xg: (xg.data / "dl" / files["KEPT"]).exists())
        ended("KEPT", "completed")
        time.sleep(1)

        history = [[{name: one.get(name) for name in ("name", "bot", "network", "size", "status", "failMessage", "manual")} for one in get(xg, "/history?pageSize=100")] for xg in both.all]
        both.same("the history", *(sorted(map(str, side)) for side in history))
        events = [[[one.get(name) for name in ("type", "level", "objectName1", "parentName1", "objectName2", "parentName2", "reason")] for one in get(xg, "/notifications?pageSize=100")] for xg in both.all]
        # the words of the system
        events = [[[re.sub(r"(?<=attempt 3 of 3 failed \().*(?=\), )", "", value or "") for value in one] for one in side] for side in events]
        both.same("the events", *(sorted(map(str, side)) for side in events))
        said = [[(one["event"], one.get("target"), one.get("text"), one.get("nick")) for one in happened(xg) if one["event"].startswith("user_")] for xg in both.all]
        both.same("what XG said", *(sorted(map(str, side)) for side in said))
        got = receiver.wait(1000, 1)
        sent = [[both.neutral(xg, re.sub(r'"date": "[^"]*"', "", json.dumps(item[-1], sort_keys=True))) for item in got if item[0] == names[xg]] for xg in both.all]
        both.same("the messages", *(sorted(map(str, side)) for side in sent))


def system():
    """tasks, backups, restores and log files"""
    with Writes("system") as both:
        write = both.write
        both.wrong_ones("POST", "/command", [b"", b"[]", {}, {"name": 5}, {"name": " "}, {"name": "StatsSample"}])
        write("POST", "/command", 404, "Unknown task", {"name": "x"})
        write("POST", "/command", 201, '"name":"RemoveOfflineBots"', {"name": "removeofflinebots"})

        first = write("POST", "/system/backup", 201, '"type":"manual"')
        second = write("POST", "/system/backup", 201)
        ids = {xg: [one["id"], other["id"]] for xg, one, other in zip(both.all, first, second)}
        both.each(lambda xg: both.expect("the backups", len({*ids[xg]}), 2))

        def ask(method, path, status, contains="", same=True, **more):
            return both.ask(method, lambda xg: "/api/v1/system/backup" + path.replace("ID", str(ids[xg][0])), status, contains, same=same, Cookie=lambda xg: xg.cookie, **more)

        ask("DELETE", "/1", 404, "no such backup")
        ask("DELETE", "/x", 404)
        both.each(lambda xg: ids[xg].reverse())
        ask("DELETE", "/ID", 204)
        ask("DELETE", "/ID", 404)
        both.each(lambda xg: ids[xg].reverse())
        ask("GET", "/ID/file", 401, "The web password is needed to download a backup")
        ask("GET", "/ID/file", 401, "The password is wrong", X_XG_Password="%78")
        ask("GET", "/1/file", 404, X_XG_Password=PASSWORD)
        zips = {}
        for xg, answer in zip(both.all, ask("GET", "/ID/file", 200, same=False, X_XG_Password=PASSWORD.replace("x", "%78"))):
            headers = [answer.get(name) for name in ("content-type", "content-disposition", "cache-control", "content-length")]
            name = first[both.all.index(xg)]["name"]
            both.expect("the headers", headers, ["application/zip", 'attachment; filename="%s"' % name, "no-store", str(len(answer.body))])
            zips[xg] = answer.body
            with zipfile.ZipFile(io.BytesIO(answer.body)) as content:
                both.expect("what is in it", [file for file in content.namelist() if file != "arr-jobs.json"], ["xgobjects.sqlite", "xg.config", "INFO"])

        # what a restore undoes
        def change():
            write("PUT", "/config", 200, body={"ircNick": "later"})
            write("DELETE", "/servers/" + SECOND, 204)

        def restored():
            both.restarted()
            # a restore ends every login
            for xg in both.all:
                old = xg.raw(("GET /api/v1/config HTTP/1.1\r\nHost: xg\r\nConnection: close\r\nX-Requested-With: lab\r\nCookie: %s\r\n\r\n" % xg.cookie).encode())
                both.expect("a login of before the restore", old.status, 401)
                xg.cookie = xg.ticket()
            write("GET", "/config", 200, '"ircNick":"%s"' % both.all[0].settings()["IrcNick"])
            both.each(lambda xg: both.expect("the nick", xg.settings()["IrcNick"] != "later", True))
            write("GET", "/servers", 200, "second.invalid")
            both.each(lambda xg: both.expect("what is left", [file.name for file in xg.data.glob("*restore-*")] + list(xg.data.glob("*.restore")), []))

        for xg in both.all:
            body = json.dumps({"authenticationMethod": "external", "confirm": True, "password": PASSWORD})
            answer = xg.raw(("PUT /api/v1/config HTTP/1.1\r\nHost: xg\r\nConnection: close\r\nX-Requested-With: lab\r\nCookie: %s\r\nContent-Length: %d\r\n\r\n%s" % (xg.cookie, len(body), body)).encode())
            both.expect("the login with the default password", (answer.status, b"Set a web password of your own first" in answer.body), (400, True))
        ask("POST", "/restore/ID", 401, "The web password is needed to restore a backup", body={})
        ask("POST", "/restore/ID", 400, body={"password": 5})
        ask("POST", "/restore/ID", 401, "The password is wrong", body={"password": "x"})
        ask("POST", "/restore/1", 404, body={"password": PASSWORD})
        change()
        ask("POST", "/restore/ID", 200, '{"restartRequired":true}', body={"password": PASSWORD})
        restored()

        # the answer comes also when XG does not take the zip
        big = b"x" * 20_000_000
        ask("POST", "/restore/upload", 401, "The web password is needed", body=big)
        ask("POST", "/restore/upload", 401, "The password is wrong", body=big, X_XG_Password="x")
        ask("POST", "/restore/upload", 400, same=False, body=b"no zip", X_XG_Password=PASSWORD)

        def cut(xg, length):
            head = "POST /api/v1/system/backup/restore/upload HTTP/1.1\r\nHost: xg\r\nX-Requested-With: lab\r\nX-XG-Password: %s\r\nCookie: %s\r\nContent-Length: %d\r\n\r\n"
            with socket.create_connection(("127.0.0.1", xg.port), timeout=10) as client:
                client.sendall((head % (PASSWORD, xg.cookie, length)).encode() + zips[xg][:1000])
                if length > 500 << 20:
                    return client.recv(100)
                store.wait("an upload while it comes", lambda: len(list(xg.data.glob("restore-upload-*"))) == 1)
        for xg in both.all:
            both.expect("an upload that is too long", cut(xg, 600 << 20)[:12], b"HTTP/1.1 413")
            cut(xg, 5000)
            store.wait("a cut upload is deleted", lambda: not list(xg.data.glob("restore-upload-*")))
        change()
        ask("POST", "/restore/upload", 200, '{"restartRequired":true}', body=zips.get, X_XG_Password=PASSWORD)
        restored()

        write("PUT", "/config", 200, body={"logLevel": "debug", "logSizeLimit": 2})
        both.each(lambda xg: both.expect("the log of the level debug", (xg.data / "logs/xg.debug.txt").exists(), True))
        both.logged("Apply() log level debug")
        write("DELETE", "/log/file", 204)
        both.each(lambda xg: both.expect("the log after it", "listening on" in (xg.data / "logs/xg.txt").read_text(), False))


def slow_disk():
    """a disk that takes long and many patterns, while XG goes on"""
    source, slow = web.WORK / "slow.c", web.WORK / "slow.so"
    source.write_text("#include <unistd.h>\nint fsync(int file) { (void)file; usleep(1500000); return 0; }\n")
    subprocess.run(["cc", "-shared", "-fPIC", "-o", slow, source], check=True)
    both = Writes("slow-disk")
    for xg in both.all:
        xg.variables = {**xg.variables, "LD_PRELOAD": str(slow)}
    with both:
        command = {"command": "a", "arguments": "b"}
        fields = [{"name": "url", "value": "http://127.0.0.1:1/"}]
        for method, path, status, body in (
                ("PUT", "/config", 200, {"ircNick": "slow"}),
                ("PUT", "/config/filehandlers", 200, {"password": PASSWORD, "fileHandlers": [{"regex": r"\p{L}{20}", "process": command}] * 50}),
                ("POST", "/notification", 201, {"password": PASSWORD, "name": "x", "implementation": "Webhook", "fields": fields}),
                ("PUT", "/password", 204, {"currentPassword": PASSWORD, "newPassword": PASSWORD + "2"})):
            with ThreadPoolExecutor(1) as pool:
                began = time.monotonic()
                writing = pool.submit(both.write, method, path, status, body=body)
                longest = 0
                while not writing.done():
                    for xg in both.all:
                        asked = time.monotonic()
                        read = xg.raw(("GET /api/v1/config HTTP/1.1\r\nHost: xg\r\nConnection: close\r\nX-Requested-With: lab\r\nCookie: %s\r\n\r\n" % xg.cookie).encode())
                        # another password ends the login
                        assert read.status == 200 or path == "/password", read
                        longest = max(longest, time.monotonic() - asked)
                    time.sleep(0.01)
                writing.result()
            both.expect("%s waits for the disk" % path, time.monotonic() - began > 1.4, True)
            both.expect("XG answers during %s, the longest wait was %.2f s" % (path, longest), longest < 0.7, True)


def slow_webhook():
    """a webhook that never answers, while XG goes on"""
    receiver = Receiver()
    with Writes("slow") as both:
        body = json.dumps({"name": "x", "implementation": "Webhook", "fields": [{"name": "url", "value": "http://127.0.0.1:%d/x/hang" % receiver.server_address[1]}]}).encode()
        head = "POST /api/v1/notification/test HTTP/1.1\r\nHost: xg\r\nConnection: close\r\nX-Requested-With: lab\r\nCookie: %s\r\nContent-Length: %d\r\n\r\n"
        with ThreadPoolExecutor(2) as pool:
            slow = [pool.submit(xg.raw, (head % (xg.cookie, len(body))).encode() + body, 20) for xg in both.all]
            time.sleep(1)
            began = time.monotonic()
            both.write("GET", "/servers", 200)
            both.expect("XG answers meanwhile", time.monotonic() - began < 2, True)
            for one in slow:
                both.expect("the end of it", (one.result().status, one.result().body), (400, b'{"message":"No answer within 10 seconds"}'))


def at_once():
    """many at the same time, and requests that are cut in the middle"""
    with Writes("at-once") as both:
        def together(count, request):
            """What each build answers to all of them."""
            def of(xg):
                with ThreadPoolExecutor(count) as pool:
                    return [answer.status for answer in pool.map(lambda n: send(xg, *request(n)), range(count))]
            return both.each(of)

        def send(xg, method, path, body, client="127.0.0.1"):
            text = json.dumps(body).encode() if body else b""
            head = "%s /api/v1%s HTTP/1.1\r\nHost: xg\r\nConnection: close\r\nX-Requested-With: lab\r\nX-Forwarded-For: %s\r\nCookie: %s\r\nContent-Length: %d\r\n\r\n" % (method, path, client, xg.cookie, len(text))
            return xg.raw(head.encode() + text)

        for xg, searches, keys in zip(both.all, together(12, lambda n: ("POST", "/searches", {"name": "same"})), together(12, lambda n: ("POST", "/apikeys", {"name": "same"}))):
            both.expect("one search and one key for all", (sorted(searches), sorted(keys)), ([200] * 11 + [201], [201] + [400] * 11))

        def remove(xg):
            for kind, id in (("searches", "guid"), ("apikeys", "id")):
                for one in json.loads(send(xg, "GET", "/" + kind, None).body):
                    if one["name"] == "same":
                        send(xg, "DELETE", "/%s/%s" % (kind, one[id]), None)
        both.each(remove)
        for found in together(12, lambda n: ("PUT", "/config", {"maxDownloads": n} if n % 2 else {"ircNick": "nick%d" % n})):
            both.expect("the settings", found, [200] * 12)
        # one password of an address is checked at a time
        for found in together(4, lambda n: ("POST", "/notification", {"name": "hook", "implementation": "Webhook", "password": PASSWORD, "fields": [{"name": "url", "value": "http://127.0.0.1:1/"}]}, "192.0.2.%d" % n)):
            both.expect("connections", sorted(found), [201, 400, 400, 400])
        both.write("PUT", "/config", 200, body={"maxDownloads": 1, "ircNick": "nick"})

        def cut(xg):
            for method, path, body in (("POST", "/servers", {"name": "127.0.0.9"}), ("PUT", "/config", {"ircNick": "cut"}), ("DELETE", "/servers/" + SECOND, {})):
                text = json.dumps(body).encode()
                with socket.create_connection(("127.0.0.1", xg.port)) as client:
                    client.sendall(("%s /api/v1%s HTTP/1.1\r\nHost: xg\r\nX-Requested-With: lab\r\nCookie: %s\r\nContent-Length: %d\r\n\r\n" % (method, path, xg.cookie, len(text) + 5)).encode() + text)
                    time.sleep(0.2)
        both.each(cut)
        time.sleep(0.5)
        for answer in both.write("GET", "/servers", 200):
            both.expect("the servers after requests that were cut", sorted(server["name"] for server in answer), ["irc.invalid", "second.invalid"])
        both.write("GET", "/config", 200, '"ircNick":"nick"')


def full_disk():
    """no room for xg.config: the settings stay as they were, in the file and in XG"""
    if not web.ROOT:
        print("skip full disk: it needs root")
        return
    both = Writes("full")
    mounted = []
    try:
        for xg in both.all:
            kept = xg.home / "kept"
            shutil.copytree(xg.data, kept)
            if subprocess.run(["mount", "-t", "tmpfs", "-o", "size=6M", "tmpfs", xg.data]).returncode:
                print("skip full disk: no mount here")
                return
            mounted.append(xg.data)
            shutil.copytree(kept, xg.data, dirs_exist_ok=True)
            shutil.rmtree(kept)
        with both:
            before = [(xg.data / "xg.config").read_bytes() for xg in both.all]

            def fill_up(xg):
                with contextlib.suppress(OSError), open(xg.data / "filler", "wb", 0) as filler:
                    while True:
                        filler.write(b"x" * 1024)
            both.each(fill_up)
            both.ask("PUT", "/api/v1/config", 500, body={"ircNick": "x" * 1000, "urlBase": "x" * 200}, same=False, Cookie=lambda xg: xg.cookie)
            both.ask("POST", "/api/v1/notification", 500, body={"name": "h", "implementation": "Webhook", "password": PASSWORD, "fields": [{"name": "url", "value": "http://127.0.0.1:1/" + "x" * 2000}]}, same=False, Cookie=lambda xg: xg.cookie)
            both.expect("xg.config", [(xg.data / "xg.config").read_bytes() for xg in both.all], before)
            both.write("GET", "/config", 200, '"urlBase":""')
            both.write("GET", "/notification", 200)
            both.each(lambda xg: (xg.data / "filler").unlink())
            both.write("PUT", "/config", 200, body={"ircNick": "fits"})
    finally:
        for folder in mounted:
            subprocess.run(["umount", "-l", folder], check=True)


CHECKS = [objects, lists, settings, connections, network, system, variables, at_once, slow_disk, slow_webhook, full_disk]


def main():
    global STORE
    maker = web.XG(web.BUILDS[0], "maker", {}, {})
    maker.start()
    maker.stop()
    (web.WORK / "store").mkdir()
    STORE = pathlib.Path(shutil.copy(maker.data / "xgobjects.sqlite", web.WORK / "store"))
    fill(STORE)

    def result(check):
        began = time.monotonic()
        try:
            check()
        except Exception as error:
            return "FAIL %s: %s: %s" % (check.__name__, type(error).__name__, error)
        return "ok   %s (%d s)" % (check.__doc__, time.monotonic() - began)

    failed = False
    with ThreadPoolExecutor(1) as pool:
        for line in pool.map(result, [check for check in CHECKS if not ONLY or check.__name__ in ONLY]):
            print(line[:30000], flush=True)
            failed |= line.startswith("FAIL")
    if left := web.RECORDED.end():
        print("FAIL not asked any more: %s" % left)
        failed = True
    if failed:
        print("the logs are in %s" % web.WORK)
        return 1
    shutil.rmtree(web.WORK)
    return 0


if __name__ == "__main__":
    # names of checks after the folders: only these
    names = {check.__name__ for check in CHECKS}
    ONLY = [name for name in sys.argv[1:] if name in names]
    web.RECORDED = Recorded("writes", "--record" in sys.argv)
    found = [pathlib.Path(build).resolve() for build in sys.argv[1:] if build not in {*names, "--record"}]
    if len(found) not in (1, 2):
        raise SystemExit(__doc__)
    web.WORK = store.WORK = pathlib.Path(tempfile.mkdtemp())
    web.WORK.chmod(0o755)
    web.BUILDS = [web.copy(build, "build-%d-%s" % (index + 1, build.name)) for index, build in enumerate(found)]
    sys.exit(main())
