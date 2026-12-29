#!/usr/bin/env python3
"""
The web server of XG itself over HTTP: login, cookies, lockout, proxies, Allowed Hosts, the files of the
interface and the limits.

    tools/lab/check-web.py <build dir> [<other build dir>]

Each request says what it must get, and the answers (status, headers, body) and what XG logs must be the
recorded ones. With another build, an older one, both get the same requests at the same time.
It needs no network: the store has no servers. The clients are 127.0.0.1, or whom it names as a proxy.
"""

import base64
import contextlib
import hashlib
import hmac
import itertools
import json
import os
import pathlib
import re
import select
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor

from recorded import Recorded

ROOT = os.geteuid() == 0
USER, PASSWORD = "xdccgetarr", "xgisgreat"
TOKEN = "configured-token-of-the-lab"
DAY = 86400
# the parts of XG that this checks, and their lines
LOGGERS = "Auth|SecurityGate|HostOptions|KestrelHost|Plugin|ApiV1Module|NewznabHandler|SabnzbdHandler"
LINE = re.compile(r"(?m)^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d ((?:INFO |WARN |ERROR|FATAL) (?:%s): .*)$" % LOGGERS)
FRAME = {"x-frame-options": "DENY", "content-security-policy": "frame-ancestors 'none'"}
FILES = {
    "index.html": '<!DOCTYPE html><html><head><base href="/" /><title>XDCCGetarr</title></head><body>lab-ui</body></html>',
    "assets/app.js": "console.log(1)", "assets/app.css": "a{}", "assets/APP.JS": "x", "assets/big.js": "0123456789" * 50000,
    "manifest.webmanifest": "{}", "xg.zip": "secret", "xg.sqlite": "secret", "xg.config": "secret", "notes.txt": "secret",
    ".hidden/app.js": "secret", "assets/.app.js": "secret", "api/app.js": "secret",
    **{"assets/t." + e: "x" for e in "html mjs map png svg ico jpg webp gif woff woff2".split()}}
CHANGED = 1700000000


def port():
    with socket.socket() as free:
        free.bind(("127.0.0.1", 0))
        return free.getsockname()[1]


class Answer:
    def __init__(self, raw):
        head, _, self.body = raw.partition(b"\r\n\r\n")
        status, *lines = head.decode("latin-1").split("\r\n")
        self.status = int(status.split()[1]) if status else 0
        self.headers = sorted((name.lower(), value.strip()) for name, value in (line.split(":", 1) for line in lines))
        if self.get("transfer-encoding") == "chunked":
            rest, self.body = self.body, b""
            while rest:
                size, _, rest = rest.partition(b"\r\n")
                self.body += rest[:int(size, 16)]
                rest = rest[int(size, 16) + 2:]

    def get(self, name):
        return ", ".join(value for known, value in self.headers if known == name)

    def cookie(self):
        return self.get("set-cookie").split(";")[0]

    def __str__(self):
        """What must be the same in both builds."""
        headers = [(name, value) for name, value in self.headers if name not in ("date", "transfer-encoding")]
        text = "%d %s\n%s" % (self.status, headers, self.body.decode("utf-8", "replace"))
        text = re.sub(r"xg\.password=2\.[0-9a-f.]+", "xg.password={ticket}", text)
        text = re.sub(r'(?<="lockoutUntil":)\d{13}', "{until}", text)
        return re.sub(r"again in [45]:\d\d", "again in {time}", text)


class XG:
    """One build with a home of its own."""

    def __init__(self, build, name, settings, variables):
        self.home = WORK / name / build.name
        self.data = self.home / ".config/XG"
        self.data.mkdir(parents=True)
        self.build, self.variables, self.text = build, variables, ""
        self.port = port()
        settings = {"WebserverPort": self.port, **settings}
        self.write("".join('<setting name="%s"><value>%s</value></setting>' % item for item in settings.items()))

    def write(self, settings):
        (self.data / "xg.config").write_text(
            "<configuration><userSettings><XG.Config.Properties.Settings>%s</XG.Config.Properties.Settings></userSettings></configuration>" % settings)

    def start(self):
        if ROOT:
            subprocess.run(["chown", "-R", "99:100", self.home], check=True)
        environment = {name: value for name, value in os.environ.items() if not name.upper().startswith(("XG_", "XDG_"))}
        environment.update(HOME=str(self.home), TZ="UTC", **self.variables)
        self.log = self.home / "log"
        with open(self.log, "w") as log:
            self.process = subprocess.Popen(["./xg"], cwd=self.build, env=environment, stdout=log, stderr=log,
                                            **({"user": 99, "group": 100} if ROOT else {}))
        end = time.monotonic() + 60
        while "listening on" not in self.log.read_text().replace("listening on every", "").replace("listening on 127.0.0.1 only", ""):
            assert self.process.poll() is None and time.monotonic() < end, "XG did not start:\n" + self.log.read_text()
            time.sleep(0.05)

    def stop(self):
        self.process.send_signal(signal.SIGTERM)
        assert self.process.wait(30) == 0, "XG ended with an error"
        self.text += self.log.read_text()

    def settings(self):
        text = (self.data / "xg.config").read_text("utf-8-sig")
        return dict(re.findall(r'<setting name="(\w+)"[^>]*>\s*<value>\s*(.*?)\s*</value>', text, re.S))

    def raw(self, data, wait=10, address="127.0.0.1"):
        with socket.create_connection((address, self.port), timeout=wait) as client:
            received = b""
            with contextlib.suppress(ConnectionError):
                client.sendall(data)
            with contextlib.suppress(ConnectionError):
                while part := client.recv(65536):
                    received += part
            return Answer(received)

    def ticket(self, issued=0, life=7 * DAY, persistent=0, id="0123456789abcdef" * 2):
        """A cookie that XG would have made `issued` seconds ago."""
        settings, key = self.settings(), (self.data / "xg.sessionkey").read_bytes()
        issued = int(time.time()) - issued
        times = "%s.%d.%d.%d" % (id, issued, issued + life, persistent)
        signed = "\n".join(["2", settings["Username"], settings["PasswordSalt"], settings["Password"], *times.split(".")])
        return "xg.password=2.%s.%s" % (times, hmac.new(key, signed.encode(), hashlib.sha256).hexdigest())


class Both:
    """The builds with the same settings. What is asked of them goes to each at the same time."""

    # whether every run logs the same
    steady = True

    def __init__(self, name, settings=None, variables=None):
        self.name, self.wrong = name, []
        self.all = [XG(build, name, settings or {}, variables or {}) for build in BUILDS]
        self.pool = ThreadPoolExecutor(len(self.all))

    def __enter__(self):
        self.each(XG.start)
        return self

    def __exit__(self, kind, error, trace):
        for xg in self.all:
            if kind and hasattr(xg, "process"):
                xg.process.kill()
                xg.process.wait()
        if kind:
            return
        self.each(XG.stop)
        logs = [self.log(xg) for xg in self.all]
        if self.steady:
            self.same("the log", *("\n".join(log) for log in logs))
        assert not self.wrong, "\n  ".join(["", *self.wrong])

    def log(self, xg):
        text = xg.text.replace(str(xg.port), "{port}").replace(str(xg.home), "{home}")
        # the reason comes from the system
        text = re.sub(r"(127\.0\.0\.1 only|api v1 request failed).*", r"\1", text)
        # basic_login() sends this one's wrong passwords at once: how many of them come before the lockout differs
        text = re.sub(r"Auth-(Failure|Lockout) ip 203\.0\.113\.66\b.*", "Auth-Failure or Auth-Lockout", text)
        lines = [re.sub(r"token: \w{20} ", "token: {token} ", line) for line in LINE.findall(text)]
        return sorted(lines)

    def each(self, action):
        return list(self.pool.map(action, self.all))

    def restart(self):
        self.each(XG.stop)
        self.each(XG.start)

    def expect(self, what, found, expected):
        if found != expected:
            self.wrong.append("%s: %r, not %r" % (what, found, expected))

    def same(self, what, *answers):
        """The same from each build, and as it is recorded."""
        if answers[0] != answers[-1]:
            self.wrong.append("%s differs:\n    %s\n    %s" % (what, str(answers[0])[:4000], str(answers[-1])[:4000]))
        if wrong := RECORDED.differs("%s: %s" % (self.name, what), answers[0]):
            self.wrong.append(wrong)

    def ask(self, method, path, status, contains="", body=None, client=None, host="xg", same=True, wait=10, address="127.0.0.1", **headers):
        """The answers of a request. Its path, a header or its body may be a function of the XG that gets it."""
        def send(xg):
            lines = ["%s %s HTTP/1.1" % (method, path(xg) if callable(path) else path), "Connection: close"]
            if host is not None:
                lines.append("Host: " + host)
            values = {"X-Requested-With": "lab", **{name.replace("_", "-"): value for name, value in headers.items()}}
            if client:
                values["X-Forwarded-For"] = client
            for name, value in values.items():
                for one in value if isinstance(value, list) else [value]:
                    one = one(xg) if callable(one) else one
                    if one is not None:
                        lines.append("%s: %s" % (name, one))
            content = body(xg) if callable(body) else body
            content = b"" if content is None else content if isinstance(content, bytes) else json.dumps(content).encode()
            if body is not None:
                lines += ["Content-Type: application/json", "Content-Length: %d" % len(content)]
            return xg.raw("\r\n".join([*lines, "", ""]).encode() + content, wait, address)

        what = "%s %s %s" % (method, "{of XG}" if callable(path) else path[:80], {**headers, **({"client": client} if client else {}), **({"host": host} if host != "xg" else {})})
        answers = self.each(send)
        for xg, answer in zip(self.all, answers):
            self.expect("%s: %s" % (xg.build.name, what), answer.status, status)
            if contains not in str(answer):
                self.wrong.append("%s: %s has no %s: %s" % (xg.build.name, what, contains, answer))
        if same:
            self.same(re.sub("<(?:function|bound method|built-in method) .*? at 0x[0-9a-f]+>", "{of XG}", what), *map(str, answers))
        return answers

    def login(self, status=204, password=PASSWORD, username=USER, contains="", client=None, remember=None, **headers):
        body = {"username": username, "password": password, **({} if remember is None else {"rememberMe": remember})}
        answers = self.ask("POST", "/api/v1/login", status, contains, body, client, **headers)
        cookies = {xg: answer.cookie() for xg, answer in zip(self.all, answers)}
        return cookies.get

    def logged(self, what, count=1):
        for xg in self.all:
            self.expect("%s: lines with '%s'" % (xg.build.name, what), (xg.text + xg.log.read_text()).count(what), count)


def basic(username=USER, password=PASSWORD):
    return "Basic " + base64.b64encode(("%s:%s" % (username, password)).encode()).decode()


def pages_and_files():
    with Both("files") as xg:
        for path in "/ /networks /assets/ /.well-known/x /a//b /settings/general?x=1 /Networks/ /%6eetworks /apix /x.js/ /assets/app%2ejs".split():
            page = xg.ask("GET", path, 200, "lab-ui", Host=None)
        for answer in page:
            for name, value in {**FRAME, "cache-control": "no-cache", "content-type": "text/html; charset=utf-8"}.items():
                xg.expect(name, answer.get(name), value)
        xg.ask("HEAD", "/", 200)
        file = xg.ask("GET", "/assets/app.js", 200, "console.log(1)")[0]
        for name in FILES:
            path = "/" + name
            xg.ask("GET", path, 404 if FILES[name] == "secret" else 200)
        xg.ask("HEAD", "/assets/app.js", 200)
        xg.ask("GET", "//assets//app.js", 200)
        for path in ("/assets/no.js /assets/../index.html /assets/%2e%2e/index.html /..%2fxg.js /x.y /api /api/x "
                     "/sabnzbd /newznab /newznab/x /sabnzbd/api/x /assets/app.js. //example.org/x").split():
            xg.ask("GET", path, 404)
        tag, date = file.get("etag"), file.get("last-modified")
        xg.expect("Last-Modified", date, "Tue, 14 Nov 2023 22:13:20 GMT")
        for status, headers in ((304, {"If-None-Match": tag}), (200, {"If-None-Match": '"x"'}), (200, {"If-None-Match": '"x"', "If-Modified-Since": date}),
                                (304, {"If-Modified-Since": date}), (200, {"If-Modified-Since": "Mon, 13 Nov 2023 22:13:20 GMT"}),
                                (304, {"If-Modified-Since": "Wed, 15 Nov 2023 22:13:20 GMT"}), (200, {"If-Modified-Since": "x"}), (200, {"Range": "bytes=0-1"}),
                                (200, {"Accept-Encoding": "gzip, br"})):
            xg.ask("GET", "/assets/app.js", status, **headers)
        for method in "POST PUT DELETE OPTIONS PATCH TRACE".split():
            xg.ask(method, "/", 405)
            xg.ask(method, "/assets/app.js", 404)
        for path, target in {"/v2": "/", "/v2/": "/", "/V2/a?b=c": "/a?b=c", "/v2//example.org": "/example.org", "/v2/%5cexample.org": "/%5cexample.org",
                             "/v2/\\example.org": "/example.org", "/v2/x?a=//b": "/x?a=//b", "/v2/%0d%0aX:1": "/%0d%0aX:1"}.items():
            for answer in xg.ask("GET", path, 302):
                xg.expect("where %s leads" % path, answer.get("location"), target)
        xg.ask("GET", "/v2x", 200)


def host_options():
    with Both("base", {"UrlBase": "xg/", "InstanceName": "Den &amp; 'Té' &lt;b&gt;", "BindAddress": "127.0.0.1"}) as xg:
        for path in ("/xg/", "/xg", "/XG", "/xg/settings/general"):
            xg.ask("GET", path, 200, '<base href="/xg/" /><title>Den &amp; &#39;T&#233;&#39; &lt;b&gt;</title>')
        xg.ask("GET", "/xg/assets/app.js", 200)
        xg.ask("GET", "/xg/api/v1/auth", 200)
        xg.ask("GET", "/xg/api/v1/servers", 401)
        xg.ask("GET", "/xg/api/v1/nonexistent", 404)
        xg.ask("GET", "/xg/newznab/api?t=caps", 200, 'code="100"')
        xg.ask("POST", "/xg/signalr/messages/negotiate?negotiateVersion=1", 401)
        xg.ask("GET", "/xg/v2/networks?x=1", 302, "'/xg/networks?x=1'")
        xg.ask("GET", "/", 302, "'/xg/'")
        xg.ask("HEAD", "/", 302, "'/xg/'")
        xg.ask("POST", "/", 404)
        for path in "/api/v1/auth /networks /assets/app.js /sabnzbd/api?mode=version /xgx/ /v2 /signalr/messages //xg/".split():
            xg.ask("GET", path, 404)
    for name, settings, says in (
            ("address", {"BindAddress": "192.0.2.1"}, "can not listen on 192.0.2.1, listening on 127.0.0.1 only"),
            ("wrong", {"BindAddress": "example.org", "UrlBase": "/x y", "InstanceName": " "}, "'example.org' is not an IP address, localhost or *"),
            ("parts", {"BindAddress": "[127.0.0.1]", "UrlBase": "/a/../b", "InstanceName": "x" * 65}, "'/a/../b' is not a path like /xg"),
            ("deep", {"BindAddress": "localhost", "UrlBase": "/a/b-._~/", "InstanceName": "x" * 64}, "listening on localhost port")):
        with Both(name, settings) as xg:
            xg.logged(says)
            xg.ask("GET", "/" if name != "deep" else "/a/b-._~/", 200)


def addresses():
    """Every interface, IPv4 and IPv6."""
    ipv6 = socket.has_ipv6 and pathlib.Path("/proc/net/if_inet6").exists() and "00000000000000000000000000000001" in pathlib.Path("/proc/net/if_inet6").read_text()
    for name, bind, reached in (("any", "*", (1, 1)), ("any6", "::", (1, 1)), ("local", "localhost", (1, 1)), ("v4", "0.0.0.0", (1, 0)), ("one", "::1", (0, 1))):
        if not ipv6 and ":" in bind:
            continue
        both = Both("bind-" + name, {"BindAddress": bind, "AuthenticationRequired": "DisabledForLocalhost"})
        # not every computer has IPv6, so nothing of it is recorded
        both.steady = ":" not in bind
        with both as xg:
            answers = {}
            for address, open in zip(("127.0.0.1", "::1"), reached):
                if address == "::1" and not ipv6:
                    continue
                if open:
                    # the host itself, however its address is written
                    answers[address] = str(xg.ask("GET", "/api/v1/servers", 200, "[]", address=address, same=":" not in address + bind)[0])
                    continue
                for one in xg.all:
                    with socket.socket(socket.AF_INET6 if ":" in address else socket.AF_INET) as client:
                        xg.expect("%s open to %s" % (bind, address), client.connect_ex((address, one.port)) == 0, False)
            xg.expect("%s: different answers" % bind, len(set(answers.values())), 1)
        for one in xg.all:
            assert "listening on %s port %d" % (bind, one.port) in one.text, "%s is not in the log: %s" % (bind, one.text)


def login_and_logout():
    with Both("login") as xg:
        xg.ask("GET", "/api/v1/auth", 200, '{"loggedIn":false,"authenticationMethod":"forms","loginRequired":true}', X_Requested_With=None)
        xg.ask("HEAD", "/api/v1/auth", 401)
        for method, path in (("GET", "servers"), ("GET", "servers/"), ("POST", "servers"), ("DELETE", "history"), ("GET", "config"), ("PUT", "password"),
                             ("GET", "system/backup/x/file"), ("POST", "system/backup/restore/upload"), ("GET", "/auth"), ("GET", "SERVERS"), ("HEAD", "servers")):
            xg.ask(method, "/api/v1/" + path, 401)
        for method, path, status in (("GET", "x", 404), ("PATCH", "servers", 405), ("DELETE", "servers", 405), ("GET", "login", 405), ("GET", "servers/x/y", 404),
                                     ("POST", "auth", 405), ("GET", "", 404), ("GET", "reset-password", 405)):
            xg.ask(method, "/api/v1/" + path, status)
        xg.ask("GET", "/api/v1", 404)
        xg.ask("GET", "/api/v1x", 404)

        cookie = xg.login()
        kept = xg.login(remember=True)
        for wrong in ({}, {"username": USER}, {"password": PASSWORD}, {"username": 1, "password": PASSWORD}, {"username": USER, "password": None},
                      {"username": USER, "password": PASSWORD, "rememberMe": "yes"}, {"username": "x" * 257, "password": "x"}, {"username": USER, "password": "x" * 4097},
                      {"username": USER, "password": "a\nb"}, [], "x", b"{", b"", b"{}x", b"\xff", b"x" * 65537):
            xg.ask("POST", "/api/v1/login", 400, '{"message":"username and password are required"}', wrong)
        xg.login(403, contains="Writes need the X-Requested-With header", X_Requested_With=None)
        xg.login(403, X_Requested_With=" ")
        xg.login(username="XdccGetarr")
        xg.login(X_Forwarded_Proto="https", contains="; Secure")
        xg.login(X_Forwarded_Proto="HTTPS, http", remember=True, contains="; Secure")
        xg.login(X_Forwarded_Proto="http, https")
        for answer in xg.ask("POST", "/api/v1/login", 204, body={"username": USER, "password": PASSWORD, "rememberMe": True}):
            xg.expect("the cookie", re.sub(r"2\.[^;]+", "T", answer.get("set-cookie")), "xg.password=T; Path=/; HttpOnly; SameSite=Strict; Max-Age=604800")

        xg.ask("GET", "/api/v1/auth", 200, '"loggedIn":true,"authenticationMethod":"forms","loginRequired":true,"passwordIsDefault":true', Cookie=cookie)
        for path in ("servers", "channels", "packets", "servers/", "//servers", "SERVERS"):
            xg.ask("GET", "/api/v1/" + path, 200, Cookie=cookie)
        xg.ask("GET", "/api/v1/packets?page=0", 400, Cookie=cookie)
        xg.ask("GET", "/api/v1/servers", 403, Cookie=cookie, X_Requested_With=None)
        for status, change in ((200, "x=1; {}"), (200, "xg.password=x; {}"), (401, "{}; xg.password=x"), (200, "{};"), (200, "a=é; {}"), (401, "{}x"), (401, "x{}")):
            xg.ask("GET", "/api/v1/servers", status, Cookie=lambda one: change.format(cookie(one)))
        xg.ask("GET", "/api/v1/servers", 200, Cookie=lambda one: cookie(one).replace("xg.password", "XG.Password"))
        xg.ask("GET", "/api/v1/servers", 401, Cookie=lambda one: cookie(one).replace("=", '="') + '"')
        xg.ask("GET", "/api/v1/servers", 200, Cookie=["xg.password=x", cookie])
        xg.ask("GET", "/api/v1/servers", 401, Cookie=[cookie, "xg.password=x"])

        # the hub: the same login, and the interface's own origin only
        negotiate = "/signalr/messages/negotiate?negotiateVersion=1"
        xg.ask("POST", negotiate, 401)
        xg.ask("POST", negotiate, 200, Cookie=cookie, same=False)
        for status, origin in ((200, "http://xg"), (200, "https://XG"), (200, "http://xg:80"), (403, "http://xg:81"), (403, "http://evil"), (403, "null"), (403, "https://a.xg"), (200, "")):
            xg.ask("POST", negotiate, status, Cookie=cookie, Origin=origin, same=False)
        xg.ask("GET", "/signalr/x", 404, Cookie=cookie)
        xg.ask("GET", "/signalr/x", 401)

        xg.ask("POST", "/api/v1/logout", 204, "Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT", Cookie=cookie, client="198.51.100.7")
        # a copy of the cookie is worth nothing; the other login stays
        xg.ask("GET", "/api/v1/servers", 401, Cookie=cookie)
        xg.ask("GET", "/api/v1/servers", 200, Cookie=kept)
        xg.ask("POST", "/api/v1/logout", 204)
        xg.ask("POST", "/api/v1/logout", 403, Cookie=kept, X_Requested_With=None)
        xg.logged("Auth-Logout ip 198.51.100.7 username 'xdccgetarr'")
        xg.restart()
        xg.ask("GET", "/api/v1/servers", 200, Cookie=kept)


def hub_after_a_logout():
    """An open connection ends with its login."""
    with Both("hub") as xg:
        cookie = xg.login()

        def use(one):
            with socket.create_connection(("127.0.0.1", one.port), timeout=20) as client:
                client.sendall(("GET /signalr/messages HTTP/1.1\r\nHost: xg\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n"
                                "Sec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\nCookie: %s\r\n\r\n" % cookie(one)).encode())
                received = client.recv(4096)
                assert received.startswith(b"HTTP/1.1 101"), received
                hello = b'{"protocol":"json","version":1}\x1e'
                # masked with zeros
                client.sendall(bytes([0x81, 0x80 | len(hello), 0, 0, 0, 0]) + hello)
                # the answer and the first sign of life, at the latest 15 seconds before the next one
                while b'"type":6' not in received:
                    received += client.recv(4096)
                logout = "POST /api/v1/logout HTTP/1.1\r\nHost: xg\r\nConnection: close\r\nX-Requested-With: x\r\nCookie: %s\r\n\r\n" % cookie(one)
                xg.expect("the logout", one.raw(logout.encode()).status, 204)
                # a TimeoutError when it stays open
                while client.recv(4096):
                    pass
        xg.each(use)


def tickets():
    with Both("tickets") as xg:
        def use(status, renewed=False, **ticket):
            for answer in xg.ask("GET", "/api/v1/servers", status, Cookie=lambda one: one.ticket(**ticket)):
                xg.expect("a new cookie for %s" % ticket, bool(answer.cookie()), renewed)
            return answer

        use(200)
        use(200, issued=3 * DAY + 43000)
        use(200, True, issued=3 * DAY + 43300)
        kept = use(200, True, issued=5 * DAY, persistent=1)
        assert "Max-Age=604800" in kept.get("set-cookie") and kept.cookie().split(".")[2] == "0123456789abcdef" * 2, kept
        use(200, True, issued=7 * DAY - 30)
        use(401, issued=7 * DAY)
        use(401, issued=8 * DAY)
        use(401, life=7 * DAY + 1)
        use(401, id="A" * 32)
        use(401, id="0" * 31)
        # every part is signed
        for part in range(6):
            def forged(one):
                parts = one.ticket().removeprefix("xg.password=").split(".")
                parts[part] = parts[part].upper() if part == 5 else str(int(parts[part], 16 if part == 1 else 10) + 1)
                return "xg.password=" + ".".join(parts)
            xg.ask("GET", "/api/v1/servers", 401, Cookie=forged)
        xg.ask("GET", "/api/v1/servers", 401, Cookie=lambda one: re.sub(r"(2\.\w+\.)", r"\1+", one.ticket()))
        for wrong in "2", "2.....", "1.1796126400.1796731200.1", "x" * 5000:
            xg.ask("GET", "/api/v1/servers", 401, Cookie="xg.password=" + wrong)
        # a renewed cookie ends with the logout of the one before
        old = [one.ticket(issued=5 * DAY, id="f" * 32) for one in xg.all]
        new = dict(zip(xg.all, xg.ask("GET", "/api/v1/servers", 200, Cookie=lambda one: old[xg.all.index(one)])))
        xg.ask("POST", "/api/v1/logout", 204, Cookie=lambda one: old[xg.all.index(one)])
        xg.ask("GET", "/api/v1/servers", 401, Cookie=lambda one: new[one].cookie())
        # the key: of XG's user only; another one logs everybody out
        before = [one.ticket() for one in xg.all]
        for one in xg.all:
            path = one.data / "xg.sessionkey"
            xg.expect("the mode of xg.sessionkey", oct(path.stat().st_mode & 0o777), "0o600")
            xg.expect("its size", path.stat().st_size, 32)
            path.chmod(0o644)
        xg.restart()
        xg.expect("the mode after a restart", [oct((one.data / "xg.sessionkey").stat().st_mode & 0o777) for one in xg.all], ["0o600"] * len(xg.all))
        xg.ask("GET", "/api/v1/servers", 200, Cookie=lambda one: before[xg.all.index(one)])
        for one in xg.all:
            (one.data / "xg.sessionkey").write_bytes(b"short")
        xg.restart()
        xg.logged("is not 32 bytes: a new key logs everybody out")
        xg.ask("GET", "/api/v1/servers", 401, Cookie=lambda one: before[xg.all.index(one)])


def lockout():
    with Both("lockout") as xg:
        for index in range(4):
            began = time.monotonic()
            xg.login(401, "wrong %d" % index, contains='{"message":"Incorrect Username or Password"}', client="203.0.113.1")
            assert time.monotonic() - began > 0.9, "a wrong password was answered at once"
        xg.login(401, "wrong", contains='{"message":"Too many failed sign in attempts. Please try again in {time}.","lockoutUntil":{until}}', client="203.0.113.1")
        # the right one too; not another address, and not the hub or the pages
        xg.login(401, contains="Too many failed", client="203.0.113.1")
        xg.login(client="203.0.113.2")
        xg.ask("GET", "/api/v1/auth", 200, client="203.0.113.1")
        # a success forgets the failures, a wrong username and an empty password count, a broken body does not
        for name, password in ((USER, "x"), ("admin", PASSWORD), (USER, ""), ("", PASSWORD)):
            xg.login(401, password, name, client="203.0.113.3")
        xg.ask("POST", "/api/v1/login", 400, body={}, client="203.0.113.3")
        xg.login(client="203.0.113.3")
        xg.login(401, "x", contains="Incorrect", client="203.0.113.3")
        # what a client says of itself is no other address
        for index in range(5):
            xg.login(401, "x", client="198.51.100.%d, 203.0.113.4" % index)
            xg.login(401, "x", client="é, 203.0.113.6")
        xg.login(401, contains="Too many failed", client="203.0.113.4")
        xg.login(401, contains="Too many failed", client="203.0.113.6")
        xg.login()
        xg.logged("Auth-Lockout ip 203.0.113.1", 1)
        # a client that leaves does not take its wrong password back
        for index in range(5):
            def leave(one):
                body = json.dumps({"username": USER, "password": "x"}).encode()
                with socket.create_connection(("127.0.0.1", one.port)) as client:
                    client.sendall(b"POST /api/v1/login HTTP/1.1\r\nHost: xg\r\nX-Requested-With: x\r\nX-Forwarded-For: 203.0.113.5\r\nContent-Length: %d\r\n\r\n" % len(body) + body)
                    time.sleep(0.7)
            xg.each(leave)
        xg.login(401, contains="Too many failed", client="203.0.113.5")
        # a client that leaves a download of a backup can log in after it
        cookie = xg.login(client="203.0.113.7")
        for after in (0.01, 0.03, 0.06):
            def leave(one):
                with socket.create_connection(("127.0.0.1", one.port)) as client:
                    client.sendall(("GET /api/v1/system/backup/0/file HTTP/1.1\r\nHost: xg\r\nX-Requested-With: x\r\nX-Forwarded-For: 203.0.113.7\r\n"
                                    "Cookie: %s\r\nX-XG-Password: %s\r\n\r\n" % (cookie(one), PASSWORD)).encode())
                    time.sleep(after)
            xg.each(leave)
            time.sleep(1)
        xg.login(client="203.0.113.7")


def proxies():
    settings = {"AuthenticationRequired": "DisabledForLocalAddresses", "TrustedNetworks": "172.18.0.0/16,fd00:1::/64", "SecuritySettingsVersion": 1}
    status = [("127.0.0.1", 200), ("192.168.1.5", 200), ("10.1.2.3", 200), ("172.16.0.1", 200), ("172.32.0.1", 401), ("169.254.1.1", 200), ("203.0.113.5", 401),
              ("100.64.0.1", 401), ("::1", 200), ("[::1]", 200), ("fe80::1", 200), ("fd00::1", 200), ("2001:db8::1", 401), ("::ffff:192.168.1.5", 200), ("::ffff:203.0.113.5", 401),
              ("192.168.1.5:1234", 200), ("203.0.113.5:80", 401), ("[2001:db8::1]:80", 401), ("unknown", 401), ("", 200), (" ", 200), ("192.168.1.5,", 200), ("0.0.0.0", 401),
              # the last one that no known proxy sent; with others left before it, nobody vouches for it
              ("192.168.1.5, 203.0.113.5", 401), ("203.0.113.5, 192.168.1.5", 401), ("192.168.1.5, 172.18.0.2", 200), ("203.0.113.5, 172.18.0.2", 401),
              ("127.0.0.1, 203.0.113.5, 172.18.0.2, fd00:1::9", 401), ("x, 172.18.0.2", 401), ("172.18.0.2", 200), (["127.0.0.1", "203.0.113.5"], 401), (["203.0.113.5", "10.0.0.1"], 401),
              ("é, 203.0.113.5", 401), (["é", "203.0.113.5"], 401), ("é", 401)]
    with Both("local", settings) as xg:
        for client, expected in status:
            xg.ask("GET", "/api/v1/servers", expected, X_Forwarded_For=client)
        xg.ask("GET", "/api/v1/servers", 403, X_Requested_With=None)
        xg.ask("GET", "/api/v1/auth", 200, '"loginRequired":false,"passwordIsDefault":true')
        xg.ask("POST", "/signalr/messages/negotiate?negotiateVersion=1", 200, same=False)
        xg.ask("POST", "/signalr/messages/negotiate?negotiateVersion=1", 401, client="203.0.113.5")
        xg.ask("GET", "/newznab/api?t=search&q=x", 200, 'code="100"')
        # as in Sonarr: only the Allowed Hosts stop a page that points its own name here
        xg.ask("GET", "/api/v1/servers", 200, host="evil.example")
    with Both("localhost", {**settings, "AuthenticationRequired": "DisabledForLocalhost"}) as xg:
        for client, expected in ((None, 200), ("::1", 200), ("127.1.2.3", 200), ("192.168.1.5", 401), ("::ffff:127.0.0.1", 200), ("x", 401)):
            xg.ask("GET", "/api/v1/servers", expected, client=client)
    with Both("cgnat", {**settings, "TrustCgnatIpAddresses": True}, {"XG__SERVER__TRUSTEDNETWORKS": "203.0.113.0/24"}) as xg:
        for client, expected in (("100.64.0.1", 200), ("100.127.255.255", 200), ("100.128.0.1", 401), ("192.168.1.1, 203.0.113.9", 200), ("192.168.1.1, 172.18.0.2", 401)):
            xg.ask("GET", "/api/v1/servers", expected, client=client)
    with Both("external", {"AuthenticationMethod": "External"}) as xg:
        xg.ask("GET", "/api/v1/servers", 200, client="203.0.113.5")
        xg.ask("GET", "/api/v1/servers", 403, X_Requested_With=None)
        xg.ask("GET", "/api/v1/auth", 200, '{"loggedIn":true,"authenticationMethod":"external","loginRequired":false')
        xg.ask("POST", "/api/v1/reset-password/request", 200, '{"tokenUnavailable":true}')
        xg.ask("POST", "/api/v1/reset-password", 401, '{"resetFailed":true', {"token": "x", "username": "x", "password": "x", "passwordConfirmation": "x"})
        xg.ask("GET", "/newznab/api?t=search&q=x", 200, 'code="100"')


def allowed_hosts():
    with Both("hosts", {"AllowedHosts": "xg,*.example.org,192.0.2.4,::1", "AuthenticationMethod": "External"}) as xg:
        for host, status in (("xg", 200), ("XG.:80", 200), ("xg:99999", 200), ("a.example.org", 200), ("a.b.example.org:1", 200), ("example.org", 400), ("aexample.org", 400), ("xg.evil.example", 400),
                             ("192.0.2.4:80", 200), ("192.0.2.5", 400), ("[::1]:80", 200), ("[0:0::1]", 200), ("[::2]", 400), ("localhost", 400), ("127.0.0.1", 400), ("", 200)):
            xg.ask("GET", "/api/v1/servers", status, "" if status == 200 else "Bad Request: this host is not in the Allowed Hosts of XDCCGetarr", host=host)
        for path in "/ /networks /assets/app.js /api/v1/auth /sabnzbd/api?mode=version /newznab/api?t=caps /signalr/messages /api/x /v2".split():
            for answer in xg.ask("GET", path, 400, "Allowed Hosts", host="evil.example"):
                xg.expect("frame", answer.get("x-frame-options"), "DENY")
        # what a proxy says of the host is not looked at
        xg.ask("GET", "/api/v1/servers", 400, host="evil.example", X_Forwarded_Host="xg")
        # Kestrel's own: before XG sees it
        for host in "a: [::1]x [::1]: [::1 a,b a%b a@b a;b a* ::1 a:80:80 [zz] a/b é".split():
            xg.ask("GET", "/", 400, "[('connection', 'close'), ('content-length', '0')]", host=host)
        for host in (None, "xg\r\nHost: xg"):
            xg.ask("GET", "/", 400, host=host)
        # the whole URL, as to a proxy
        xg.ask("GET", "http://xg/networks", 200)
        xg.ask("GET", "http://xg/networks", 400, host="other")
        xg.logged("SecurityGate: Check() refused the host 'example.org' of 127.0.0.1: not in the Allowed Hosts")
    with Both("hosts-environment", {"AllowedHosts": "other"}, {"XG__SERVER__ALLOWEDHOSTS": "xg"}) as xg:
        xg.ask("GET", "/", 200)
        xg.ask("GET", "/", 400, host="other")


def basic_login():
    with Both("basic", {"AuthenticationMethod": "Basic"}) as xg:
        for path in "/ /networks /assets/app.js /api/v1/auth /api/v1/servers /api/x /signalr/messages /v2".split():
            for answer in xg.ask("GET", path, 401, "Unauthorized\n"):
                xg.expect("the question", answer.get("www-authenticate"), 'Basic realm="XDCCGetarr"')
        for header in (basic(), basic("XdccGetarr"), basic().replace("Basic", "bASIC")):
            xg.ask("GET", "/", 200, Authorization=header)
        xg.ask("GET", "/api/v1/servers", 200, Authorization=basic())
        xg.ask("GET", "/api/v1/servers", 403, Authorization=basic(), X_Requested_With=None)
        xg.ask("GET", "/api/v1/auth", 200, '{"loggedIn":true,"authenticationMethod":"basic","loginRequired":false', Authorization=basic())
        xg.ask("POST", "/signalr/messages/negotiate?negotiateVersion=1", 200, Authorization=basic(), same=False)
        # none of Basic is no guess
        for header in ("Bearer x", "Basic", "Basic x", "Basic " + base64.b64encode(b"no colon").decode(), "Basic !!!!", "x"):
            xg.ask("GET", "/", 401, Authorization=header, client="203.0.113.1")
        for path in ("/newznab/api?t=search&q=x", "/sabnzbd/api?mode=queue"):
            for answer in xg.ask("GET", path, 200):
                xg.expect("a question", answer.get("www-authenticate"), "")
        # a header that was right before clears no failures of its address
        wrong = [basic(password="x"), basic("admin"), basic(""), basic("xdccgetarr:xgisgreat", ""), basic(password="xgisgreat ")]
        for header in wrong:
            xg.ask("GET", "/", 401, Authorization=header, client="203.0.113.2")
            if header != wrong[-1]:
                xg.ask("GET", "/", 200, Authorization=basic(), client="203.0.113.2")
        xg.ask("GET", "/", 401, Authorization=basic(), client="203.0.113.2")
        xg.ask("GET", "/", 200, Authorization=basic(), client="203.0.113.3")
        # another password: the old one is not remembered
        xg.ask("PUT", "/api/v1/password", 204, body={"currentPassword": PASSWORD, "newPassword": "another one"}, Authorization=basic())
        xg.ask("GET", "/", 401, Authorization=basic(), client="203.0.113.4")
        xg.ask("GET", "/", 200, Authorization=basic(password="another one"))
        # the first page of a browser asks many things at once: they share a check, but each counts as a failure
        def page(header, client):
            def ask(one):
                data = "GET / HTTP/1.1\r\nHost: xg\r\nConnection: close\r\nAuthorization: %s\r\nX-Forwarded-For: %s\r\n\r\n" % (header, client)
                with ThreadPoolExecutor(8) as pool:
                    return {answer.status for answer in pool.map(one.raw, [data.encode()] * 8)}
            return xg.each(ask)
        xg.expect("eight requests at once", page(basic(password="another one"), "203.0.113.5"), [{200}] * len(xg.all))
        xg.expect("eight wrong ones", page(basic(), "203.0.113.66"), [{401}] * len(xg.all))
        xg.ask("GET", "/", 401, Authorization=basic(password="another one"), client="203.0.113.66")


def password_and_username():
    with Both("password") as xg:
        change = lambda status, contains, cookie=None, client=None, **body: xg.ask("PUT", "/api/v1/password", status, contains, body, client, Cookie=cookie)
        cookie, other = xg.login(), xg.login(remember=True)
        change(401, "Not logged in", currentPassword=PASSWORD, newPassword="x")
        xg.ask("PUT", "/api/v1/password", 403, body={}, Cookie=cookie, X_Requested_With=None)
        for says, body in {
                "currentPassword is required": {"newPassword": "x"}, "newPassword must not be empty": {"currentPassword": "x"},
                "newPassword must not be empty\"": {"currentPassword": "x", "newPassword": "  ", "username": "me"},
                "newPassword must not be XG's default password": {"currentPassword": PASSWORD, "newPassword": PASSWORD},
                "username must not contain ':'": {"currentPassword": "x", "username": "a:b"}, "username must not be empty": {"currentPassword": "x", "username": ""},
                "username must not start or end with a space": {"currentPassword": "x", "username": " a"},
                "username must not contain control or invisible format characters": {"currentPassword": "x", "username": "a\u200bb"},
                "username must be at most 256 characters": {"currentPassword": "x", "username": "\u0958" * 200},
                "currentPassword must be a string; newPassword must be at most 4096 characters, without control characters": {"currentPassword": 1, "newPassword": "a\tb"}}.items():
            change(400, says, cookie, **body)
        xg.ask("PUT", "/api/v1/password", 400, "The body is not valid JSON", b"{", Cookie=cookie)
        xg.ask("PUT", "/api/v1/password", 400, "The body must be a JSON object", [], Cookie=cookie)
        xg.ask("PUT", "/api/v1/password", 400, "The body is too large", b" " * 65537, Cookie=cookie)
        change(400, "The current password is wrong", cookie, "203.0.113.1", currentPassword="x", newPassword="y")
        for _ in range(5):
            change(400, "", cookie, "203.0.113.2", currentPassword="", newPassword="y")
        for _ in range(4):
            change(400, "", cookie, "203.0.113.3", currentPassword="x", newPassword="y")
        change(400, "Too many failed", cookie, "203.0.113.3", currentPassword="x", newPassword="y")
        change(400, "Too many failed", cookie, "203.0.113.3", currentPassword=PASSWORD, newPassword="y")

        new = xg.ask("PUT", "/api/v1/password", 204, "Max-Age", {"currentPassword": PASSWORD, "newPassword": "pässwört"}, Cookie=cookie)
        new = dict(zip(xg.all, (answer.cookie() for answer in new)))
        xg.ask("GET", "/api/v1/auth", 200, '"passwordIsDefault":false', Cookie=new.get)
        # every other login ends
        for old in (cookie, other):
            xg.ask("GET", "/api/v1/servers", 401, Cookie=old)
        xg.login(401)
        xg.login(password="pässwört")
        change(204, "", new.get, currentPassword="pässwört", username="Rene\u0301")
        xg.login(401, "pässwört", client="203.0.113.4")
        cookie = xg.login(password="pässwört", username="REN\u00c9")
        change(204, "", cookie, currentPassword="pässwört", username="Someone", newPassword="another one")
        xg.restart()
        xg.login(password="another one", username="someone")
        for one in xg.all:
            xg.expect("the username", one.settings()["Username"], "someone")
            xg.expect("the iterations", one.settings()["PasswordIterations"], "220000")
        # what can not be saved is not in effect
        cookie = xg.login(password="another one", username="someone")
        for one in xg.all:
            one.data.chmod(0o555)
        change(500, '{"message":"Internal error"}', cookie, currentPassword="another one", newPassword="lost")
        for one in xg.all:
            one.data.chmod(0o755)
        xg.ask("GET", "/api/v1/servers", 200, Cookie=cookie)
        xg.login(401, "lost", "someone", client="203.0.113.6")


def stored_password():
    """What xg.config can have as the username and the password."""
    salt = base64.b64encode(bytes(range(16))).decode()

    def stored(password, iterations, **more):
        digest = hashlib.pbkdf2_hmac("sha512", password.encode(), bytes(range(16)), min(max(iterations, 1), 220000), 32)
        return {"Password": base64.b64encode(digest).decode(), "PasswordSalt": salt, "PasswordIterations": iterations, **more}

    with Both("iterations", stored("an own one", 10000, Username="Me")) as xg:
        cookie = xg.login(password="an own one", username="me")
        xg.ask("GET", "/api/v1/auth", 200, '"passwordIsDefault":false', Cookie=cookie)
        for one in xg.all:
            xg.expect("hashed again", (one.settings()["PasswordIterations"], one.settings()["PasswordSalt"] != salt), ("220000", True))
        xg.logged("hashed the web password again with 220000 iterations, it had 10000")
        xg.login(password="an own one", username="me")
    with Both("few", stored(PASSWORD, 9999)) as xg:
        xg.logged("is broken: nobody can log in")
        xg.login(401)
        xg.ask("GET", "/api/v1/auth", 200, '"loggedIn":false')
    with Both("name", stored(PASSWORD, 220000, Username="a:b")) as xg:
        xg.logged("the Username in xg.config is wrong (username must not contain ':'): the username is xdccgetarr")
        xg.login()
    with Both("environment", stored(PASSWORD, 220000, Username="other"), {"XG__AUTH__USERNAME": "Me"}) as xg:
        xg.login(401, username="other")
        cookie = xg.login(username="me")
        xg.ask("PUT", "/api/v1/password", 400, "username is set from the environment (XG__AUTH__USERNAME): change it there", {"currentPassword": PASSWORD, "username": "x"}, Cookie=cookie)
        xg.ask("PUT", "/api/v1/password", 204, body={"currentPassword": PASSWORD, "username": "ME", "newPassword": "x"}, Cookie=cookie)
        for one in xg.all:
            xg.expect("the username of the file", one.settings()["Username"], "other")


def reset():
    def body(**fields):
        return {"token": TOKEN, "username": "me", "password": "new one", "passwordConfirmation": "new one", **fields}

    with Both("reset", variables={"XG__AUTH__RESETTOKEN": TOKEN}) as xg:
        cookie = xg.login()
        for wrong in (body(password=""), body(passwordConfirmation="x"), body(username=" "), body(token=1), body(password=None), {}, []):
            xg.ask("POST", "/api/v1/reset-password", 400, '{"message":"Username and password are required, and the passwords must match","resetInvalid":true}', wrong)
        xg.ask("POST", "/api/v1/reset-password", 400, "password must not be XG's default password", body(password=PASSWORD, passwordConfirmation=PASSWORD))
        xg.ask("POST", "/api/v1/reset-password", 400, "username must not contain ':'", body(username="a:b"))
        xg.ask("POST", "/api/v1/reset-password", 403, body=body(), X_Requested_With=None)
        for index in range(5):
            xg.ask("POST", "/api/v1/reset-password", 401, '{"resetFailed":true,"message":"' + ("Too many" if index == 4 else "Invalid or expired reset token"),
                   body(token=[TOKEN + "x", "", None, TOKEN.upper(), "x" * 1024][index]), "203.0.113.1")
        # locked out: the right token too, and the login
        xg.ask("POST", "/api/v1/reset-password", 401, "Too many", body(), "203.0.113.1")
        xg.login(401, client="203.0.113.1")
        # one that goes to the console: once a minute for an address, one at a time
        xg.ask("POST", "/api/v1/reset-password/request", 200, '{"tokenUnavailable":false}', client="203.0.113.2")
        xg.ask("POST", "/api/v1/reset-password/request", 200, '{"tokenUnavailable":true}', client="203.0.113.2")
        xg.ask("POST", "/api/v1/reset-password/request", 200, '{"tokenUnavailable":true}', client="203.0.113.3")
        xg.ask("POST", "/api/v1/reset-password/request", 403, X_Requested_With=None)

        def issued(one):
            return re.search(r"Auth-ResetRequested ip 203.0.113.2 token: ([A-HJ-NP-Za-km-z2-9]{20}) valid", one.log.read_text())[1]

        # nowhere else
        for one in xg.all:
            files = "".join(file.read_text() for file in (one.data / "logs").iterdir())
            shown = one.raw(("GET /api/v1/log/file/xg.txt HTTP/1.1\r\nHost: xg\r\nConnection: close\r\nX-Requested-With: lab\r\nCookie: %s\r\n\r\n" % cookie(one)).encode())
            for text in (files, shown.body.decode()):
                xg.expect("the token in the log files", ("Auth-ResetRequested ip 203.0.113.2 token: " in text, issued(one) in text), (True, False))
        xg.ask("POST", "/api/v1/reset-password", 204, body=lambda one: json.dumps(body(token=issued(one))).encode())
        xg.ask("GET", "/api/v1/servers", 401, Cookie=cookie)
        xg.login(password="new one", username="me")
        xg.ask("POST", "/api/v1/reset-password", 401, body=lambda one: json.dumps(body(token=issued(one))).encode())
        xg.ask("POST", "/api/v1/reset-password", 204, body=body(username="you", password="third", passwordConfirmation="third"))
        xg.ask("POST", "/api/v1/reset-password", 401, body=body())
        xg.login(password="third", username="you")
        xg.logged(TOKEN, 0)
    with Both("reset-environment", variables={"XG__AUTH__RESETTOKEN": TOKEN, "XG__AUTH__USERNAME": "me"}) as xg:
        xg.ask("POST", "/api/v1/reset-password", 400, "username is set from the environment (XG__AUTH__USERNAME): reset it with that username", body(username="x"))
        xg.ask("POST", "/api/v1/reset-password", 204, body=body(username="ME"))
        xg.login(password="new one", username="me")


def api_keys():
    with Both("keys") as xg:
        for path, status, says in (
                ("/newznab/api", 200, 'code="200" description="Missing parameter (t)"'), ("/newznab/api?t=caps", 200, 'code="100" description="Missing parameter (apikey)"'),
                ("/NEWZNAB/API/?T=caps&APIKEY=x", 200, "Incorrect user credentials"), ("/newznab/api?t=caps&apikey=00000000-0000-4000-8000-000000000001", 200, "Incorrect"),
                ("/sabnzbd/api", 200, '{"status":false,"error":"API Key Required"}'), ("/sabnzbd/api?mode=Version", 200, '{"version":"4.3.0"}'),
                ("/sabnzbd/api?mode=queue&apikey=x", 200, "API Key Incorrect"), ("/sabnzbd/api/?mode=queue&apikey=%20", 200, "API Key Required")):
            xg.ask("GET", path, status, says, X_Requested_With=None)
        for method, path, status in (("POST", "/newznab/api", 405), ("PUT", "/sabnzbd/api", 405), ("DELETE", "/newznab/api", 405), ("POST", "/sabnzbd/api", 200), ("HEAD", "/newznab/api", 200),
                                     ("POST", "/newznab/x", 404)):
            xg.ask(method, path, status, X_Requested_With=None)
        # the login's cookie is no API key
        xg.ask("GET", "/newznab/api?t=caps", 200, "Missing parameter (apikey)", Cookie=xg.login())
        # a wrong key is answered before the body comes
        for one in xg.all:
            with socket.create_connection(("127.0.0.1", one.port), timeout=3) as client:
                client.sendall(b"POST /sabnzbd/api?mode=addfile&apikey=x HTTP/1.1\r\nHost: xg\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 100\r\n\r\na")
                xg.expect("a wrong key without a body", b"API Key Incorrect" in client.recv(4096), True)
        # an enabled and a disabled one, and how often each was used
        guids = ["00000000-0000-4000-8000-00000000000%d" % index for index in range(2)]
        xg.each(XG.stop)
        for one in xg.all:
            with contextlib.closing(sqlite3.connect(one.data / "xgobjects.sqlite")) as store, store:
                store.executemany("INSERT INTO api_key VALUES (?, 'lab', ?, 0, 0, 0, 0)", [(guids[0], 0), (guids[1], 1)])
        xg.each(XG.start)
        for _ in range(2):
            xg.ask("GET", "/newznab/api?t=caps&apikey=" + guids[0], 200, "Incorrect user credentials")
        xg.ask("GET", "/sabnzbd/api?mode=queue&apikey=" + guids[0], 200, "API Key Incorrect")
        for answer in xg.each(lambda one: one.raw(("GET /newznab/api?t=caps&apikey=%s HTTP/1.1\r\nHost: xg\r\nConnection: close\r\n\r\n" % guids[1]).encode())):
            xg.expect("a right key is refused", b"Incorrect" in answer.body, False)
        xg.restart()
        for one in xg.all:
            with contextlib.closing(sqlite3.connect(one.data / "xgobjects.sqlite")) as store:
                xg.expect("the counts", store.execute("SELECT error_count, success_count FROM api_key ORDER BY guid").fetchall(), [(3, 0), (0, 1)])
            # one line a minute for each API, and XG was started twice for them
            for api in ("Newznab", "SABnzbd"):
                xg.expect("the lines of wrong keys", one.text.count(api + " request rejected"), 2)


def limits():
    with Both("limits") as xg:
        send = lambda data, wait=10: [answer.status for answer in xg.each(lambda one: one.raw(data, wait))]
        everyone = lambda status: [status] * len(xg.all)
        head = "GET /%s HTTP/1.1\r\nHost: xg\r\nConnection: close\r\n%s\r\n"
        for what, data, status in (
                ("a long path", head % ("a" * 7000, ""), 200), ("a longer path", head % ("a" * 8300, ""), 414),
                ("a big header", head % ("", "X: %s\r\n" % ("a" * 30000)), 200), ("a bigger header", head % ("", "X: %s\r\n" % ("a" * 33000)), 431),
                ("98 more headers", head % ("", "X: a\r\n" * 98), 200), ("99 more headers", head % ("", "X: a\r\n" * 99), 431),
                ("%00", head % ("a%00", ""), 400), ("no HTTP", "hello\r\n\r\n", 400), ("a folded header", head % ("", "X: a\r\n b\r\n"), 400),
                ("a broken body", "POST /api/v1/login HTTP/1.1\r\nHost: xg\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n", 500),
                ("a body announced as 31 MB", "POST /api/v1/login HTTP/1.1\r\nHost: xg\r\nConnection: close\r\nX-Requested-With: x\r\nContent-Length: 31000000\r\n\r\n", 500),
                # never read, not even asked for
                ("an upload", "POST /api/v1/system/backup/restore/upload HTTP/1.1\r\nHost: xg\r\nExpect: 100-continue\r\nContent-Length: 104857600\r\n\r\n", 401),
                ("an upload too", "POST /api/v1/system/backup/restore/upload/ HTTP/1.1\r\nHost: xg\r\nExpect: 100-continue\r\nContent-Length: 104857600\r\n\r\n", 401)):
            xg.expect(what, send(data.encode()), everyone(status))
        # a body that never comes is not waited for
        slow = b"POST /api/v1/login HTTP/1.1\r\nHost: xg\r\nX-Requested-With: x\r\nContent-Length: 100\r\n\r\n{"
        xg.expect("a body that never comes", send(slow, 20), everyone(500))
        # clients that say nothing, or half a request, keep nobody out
        def crowd(one):
            clients = [socket.create_connection(("127.0.0.1", one.port)) for _ in range(500)]
            for client in clients[::2]:
                client.sendall(b"GET / HTTP/1.1\r\nHost:")
            answer = one.raw((head % ("", "")).encode())
            for client in clients:
                client.close()
            return answer.status
        xg.expect("next to 500 connections", xg.each(crowd), everyone(200))
        # two checks at once, one of an address: the others wait or are refused, but none is lost
        def crowd_of_logins(one):
            def login(index):
                body = json.dumps({"username": USER, "password": PASSWORD}).encode()
                return one.raw(b"POST /api/v1/login HTTP/1.1\r\nHost: xg\r\nConnection: close\r\nX-Requested-With: x\r\nX-Forwarded-For: 203.0.113.%d\r\nContent-Length: %d\r\n\r\n" % (index, len(body)) + body).status
            with ThreadPoolExecutor(8) as pool:
                return set(pool.map(login, range(8)))
        xg.expect("8 logins at once", xg.each(crowd_of_logins), everyone({204}))


def crowds():
    # XG has 512 places: a new connection takes that of the one that waited longest for its request, after a second at least, never of one it works out an answer for
    both = Both("crowds")
    both.steady = False
    head = "GET /%s HTTP/1.1\r\nHost: xg\r\nConnection: close\r\n%s\r\n"
    with both as xg:
        for one in xg.all:
            address = ("127.0.0.1", one.port)
            for index, sent in enumerate((b"", b"GET / HTTP/1.1\r\nHost:", b"POST /api/v1/login HTTP/1.1\r\nHost: xg\r\nContent-Length: 9\r\n\r\n{", b"GET / HTTP/1.1\r\nHost: xg\r\n\r\n")):
                clients = []
                for _ in range(600):
                    clients.append(socket.create_connection(address))
                    clients[-1].sendall(sent)
                for path in ("/api/v1/auth", "/"):
                    began = time.monotonic()
                    xg.expect("%s next to 600 that sent %r" % (path, sent), one.raw((head % (path[1:], "")).encode()).status, 200)
                    xg.expect("its answer comes at once", time.monotonic() - began < 3, True)
                # one that waits for the answer to its wrong password meanwhile
                body = json.dumps({"username": USER, "password": "x"}).encode()
                with socket.create_connection(address, timeout=10) as login:
                    login.sendall(b"POST /api/v1/login HTTP/1.1\r\nHost: xg\r\nX-Requested-With: x\r\nX-Forwarded-For: 203.0.113.%d\r\nContent-Length: %d\r\n\r\n" % (80 + index, len(body)) + body)
                    time.sleep(0.2)
                    others = [socket.create_connection(address) for _ in range(600)]
                    xg.expect("one that is answered", login.recv(12), b"HTTP/1.1 401")
                    for client in others:
                        client.close()
                for client in clients:
                    client.close()
            auth = (head % ("api/v1/auth", "")).encode()
            big = b"GET /assets/big.js HTTP/1.1\r\nHost: xg\r\n\r\n"
            # a slow download goes on next to many others
            with socket.socket() as slow, ThreadPoolExecutor(1) as pool:
                slow.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 16384)
                slow.connect(address)
                slow.sendall(big * 19 + big.replace(b"\r\n\r\n", b"\r\nConnection: close\r\n\r\n"))

                def download():
                    received = 0
                    with contextlib.suppress(ConnectionError):
                        while part := slow.recv(8192):
                            received += len(part)
                            time.sleep(0.005)
                    return received

                received = pool.submit(download)
                with crowd(address, 700, lambda number: big * 20):
                    for _ in range(5):
                        began = time.monotonic()
                        xg.expect("a page next to many downloads", one.raw(auth).status, 200)
                        xg.expect("it comes soon", time.monotonic() - began < 3, True)
                    xg.expect("the slow download goes on", received.done(), False)
                    xg.expect("all of it comes", received.result() > 20 * len(FILES["assets/big.js"]), True)
            # many logins at the same time
            guess = json.dumps({"username": USER, "password": "x"}).encode()
            with crowd(address, 700, lambda number: b"POST /api/v1/login HTTP/1.1\r\nHost: xg\r\nX-Requested-With: x\r\nX-Forwarded-For: 2001:db8:0:%x::1\r\nContent-Length: %d\r\n\r\n" % (number % 65536, len(guess)) + guess):
                for _ in range(5):
                    with socket.create_connection(address, timeout=40) as client, contextlib.suppress(ConnectionError):
                        # as over a network
                        time.sleep(0.3)
                        answer = b""
                        client.sendall(auth)
                        answer = client.recv(12)
                    xg.expect("a page next to many logins", answer, b"HTTP/1.1 200")


@contextlib.contextmanager
def crowd(address, count, request):
    """So many clients, each with its request."""
    ended, numbers = threading.Event(), itertools.count()

    def run():
        poll, clients = select.poll(), {}

        def connect():
            client = socket.socket()
            client.setblocking(False)
            client.connect_ex(address)
            clients[client.fileno()] = client
            poll.register(client, select.POLLOUT)

        for _ in range(count):
            connect()
        while not ended.is_set():
            for number, event in poll.poll(50):
                if event & (select.POLLHUP | select.POLLERR | select.POLLRDHUP):
                    poll.unregister(number)
                    clients.pop(number).close()
                    connect()
                else:
                    with contextlib.suppress(OSError):
                        clients[number].send(request(next(numbers)))
                    poll.modify(number, select.POLLRDHUP)
        for client in clients.values():
            client.close()

    thread = threading.Thread(target=run)
    thread.start()
    try:
        time.sleep(3)
        yield
    finally:
        ended.set()
        thread.join()


CHECKS = [pages_and_files, host_options, addresses, login_and_logout, hub_after_a_logout, tickets, lockout, proxies, allowed_hosts, basic_login, password_and_username,
          stored_password, reset, api_keys, limits, crowds]


def copy(build, name):
    """The build with an interface of the lab."""
    folder = shutil.copytree(build, WORK / name, ignore=shutil.ignore_patterns("ui"))
    for file, text in FILES.items():
        path = folder / "ui" / file
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        os.utime(path, (CHANGED, CHANGED))
    return folder


def main():
    def result(check):
        began = time.monotonic()
        try:
            check()
        except Exception as error:
            return "FAIL %s: %s: %s" % (check.__name__, type(error).__name__, error)
        return "ok   %s (%d s)" % (check.__name__.replace("_", " "), time.monotonic() - began)

    chosen = [check for check in CHECKS if not NAMES or check.__name__ in NAMES]
    # two at a time: a check of a password takes a processor
    with ThreadPoolExecutor(2) as pool:
        results = list(pool.map(result, chosen))
    print("\n".join(results))
    if left := RECORDED.end():
        results.append("FAIL not asked any more: %s" % left)
        print(results[-1])
    if any(line.startswith("FAIL") for line in results):
        print("the logs are in %s" % WORK)
        return 1
    shutil.rmtree(WORK)
    return 0


if __name__ == "__main__":
    # names of checks after the folders: only these
    names = {check.__name__ for check in CHECKS}
    NAMES = [name for name in sys.argv[1:] if name in names]
    RECORDED = Recorded("web", "--record" in sys.argv)
    found = [pathlib.Path(build).resolve() for build in sys.argv[1:] if build not in {*names, "--record"}]
    if len(found) not in (1, 2):
        raise SystemExit(__doc__)
    WORK = pathlib.Path(tempfile.mkdtemp())
    WORK.chmod(0o755)
    BUILDS = [copy(build, "build-%d-%s" % (index + 1, build.name)) for index, build in enumerate(found)]
    sys.exit(main())
