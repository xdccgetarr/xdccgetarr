#!/usr/bin/env python3
"""
XG's connections to IRC: every line it sends and when, what it logs, and who it thinks is there.

    tools/lab/check-irc.py <build dir> [--long]
    tools/lab/check-irc.py <build dir> --record

One XG is on several fake networks at once, each on an address of its own: connections that end,
nicks in use, NickServ, channels it is kept out of, odd marks before nicks, certificates, servers
and channels switched while it runs, bots that queue, refuse and cut what XG asks for. irc.txt is what XG has
to do there: --record writes it, --long also waits for what comes after minutes. Another XG meets a hostile server.
"""

import argparse
import asyncio
import json
import os
import pathlib
import random
import re
import signal
import socket
import sqlite3
import ssl
import struct
import subprocess
import sys
import tempfile
import time
import urllib.request
import uuid

LAB = pathlib.Path(__file__).resolve().parent
RECORD = LAB / "irc.txt"
SECRET, EMAIL = "s3cret-word", "lab@lab.test"
NEVER = 1 << 62
BOT_FILE = 1_600_000
SECONDS, LONG_SECONDS = 56, 330
# a computer that is busy, and a tick of XG just before or after
TOLERANCE = 2.5
LOGGERS = "AParser|CertificateValidation|IrcConnection|Plugin|XdccClient"
LINE = re.compile(r"(?m)^(?:[\d-]+ )?(\d\d):(\d\d):(\d\d)(?:,\d+)? (INFO|WARN|ERROR|FATAL) +(?:\[.*?\] )?(?:\S*\.)?(%s):? (.*)$" % LOGGERS)

ME = ":xglab!xg@xg.lab.test"
OPER = ":oper!o@users.lab.test"
SERVICE = ":NickServ!services@services.lab.test NOTICE xglab :"

# at: seconds after the first connection, and what the server says then
NETWORKS = {
    "life": {
        "channels": {"#one": ["xglab", "@oper", "+LAB-VOICE", "+LAB-BOT", "LAB-USER", "+LAB-HERE"], "#two": ["xglab", "LAB-TWO"], "#off": []},
        "bots": {"#one": ["LAB-BOT", "LAB-QUIT", "LAB-PART", "LAB-KICK", "LAB-NICK", "LAB-BAN", "LAB-GONE"], "#two": ["LAB-TWO", "LAB-QUIT"]},
        "supported": "PREFIX=(ov)@+ CHANTYPES=# EXCEPTS INVEX=I", "topics": {"#one": "\x02bold\x02 \x0304,01red\x03 topic"},
        "at": [
            (3, "PING :abc"), (3.1, "PING abc"), (3.2, ":irc.lab.test PING :not-this-one"),
            (4, ":LAB-NEW!u@users.lab.test JOIN :#one"),
            *((4.5, ":LAB-%s!u@users.lab.test JOIN #one" % bot) for bot in ("QUIT", "PART", "KICK", "NICK", "BAN")),
            (4.6, ":LAB-QUIT!u@users.lab.test JOIN #two"),
            (7, ":LAB-QUIT!u@users.lab.test QUIT :bye"),
            (7.1, ":LAB-PART!u@users.lab.test PART #one :bye"),
            (7.2, OPER + " KICK #one LAB-KICK :out"),
            (7.3, ":LAB-NICK!u@users.lab.test NICK :LAB-RENAMED"),
            (7.4, ":LAB-BAN!u@users.lab.test MODE #one +b *!*@bad.lab.test"),
            (7.5, OPER + " TOPIC #two :a \x1fnew\x1f topic"),
            (8, ":LAB-USER!u@users.lab.test PRIVMSG xglab :\x01VERSION\x01"),
            (8.1, ":LAB-USER!u@users.lab.test PRIVMSG xglab :hello"),
            (8.2, OPER + " INVITE xglab :#three"), (8.3, OPER + " INVITE xglab 0"),
            (10, OPER + " KICK #two xglab :go away"),
            (12, OPER + " MODE #one +ok LAB-USER sesame"),
            (13, OPER + " KICK #one xglab :and you"),
            (26, OPER + " INVITE xglab :#four,#five"),
        ]},
    "services": {
        "channels": {"#services": ["xglab"], "#services2": ["xglab"]},
        "at": [
            (1, SERVICE + "This nickname is registered and protected."), (1.5, SERVICE + "Type /msg NickServ IDENTIFY password"),
            (7, SERVICE + "\x02Password accepted\x02 - you are now recognized."), (9, SERVICE + "Password incorrect."),
            (10, SERVICE + "Your nick isn't registered."), (11, SERVICE + "Nickname is already in use."), (13, SERVICE + "Services Enforcer has it"),
            (15, SERVICE + "You must have been using this nick for at least 30 seconds to register."),
            (16, SERVICE + "Please try again with a more obscure password."), (17, SERVICE + "A passcode has been sent to " + EMAIL),
            (18, SERVICE + "Please type /msg NickServ confirm AbC123 to complete registration."), (19, SERVICE + "Please type it to complete registration."),
            (20, SERVICE + "Nickname xglab registered under your account"), (21, SERVICE + "Your password is known"),
            (22, SERVICE + "This nick is being held for a registered user"),
        ]},
    "collision": {
        "channels": {"#collision": []}, "taken": 3,
        "at": [(20, OPER + " KICK #collision {nick} :out")]},
    "marks": {
        "channels": {"#marks": ["!~xglab", "!@LAB-OWNER", "~&@LAB-MANY", "%+LAB-HALF", "+LAB-ONE", "Y^LAB-ODD", "LAB-NONE"]},
        "bots": {"#marks": ["LAB-OWNER", "LAB-MANY", "LAB-HALF", "LAB-ONE", "LAB-NONE", "LAB-LATE", "LAB-GONE"]},
        "supported": "PREFIX=(Yqaohv)!~&@%+",
        "at": [(4, ":LAB-LATE!u@users.lab.test JOIN #marks"), (5, OPER + " MODE #marks +Yv LAB-LATE LAB-NONE"),
               (6, ":LAB-ONE!u@users.lab.test NICK LAB-UNO")]},
    "plain": {
        "channels": {"#plain": ["xglab", "~LAB-A", "&LAB-B", "@LAB-C", "+LAB-D", "%LAB-E", "@+LAB-F"]},
        "bots": {"#plain": ["LAB-A", "LAB-B", "LAB-C", "LAB-D", "LAB-E", "LAB-F", "LAB-GONE"]}, "supported": "CHANTYPES=#"},
    # closed at once, then after a while, then reset
    "drops": {"channels": {"#drops": ["xglab"]}, "ends": [(2, "close"), (12, "close"), (11, "reset")]},
    "refusals": {"channels": {"#e%d" % code: code for code in (405, 451, 471, 473, 474, 475, 477, 485)},
                 "at": [(7, ME + " MODE #e474 -b *!*@xg.lab.test")]},
    "asks": {
        "channels": {"#asks": ["xglab", "LAB-LIST", "LAB-KNOWN", "lab-other"]}, "bots": {"#asks": ["LAB-LIST", "LAB-KNOWN"]},
        "at": [
            (2, ":LAB-LIST!u@users.lab.test PRIVMSG #asks :For my list type: /msg LAB-LIST XDCC LIST"),
            (3, ":LAB-LIST!u@users.lab.test NOTICE xglab :For a file with all type: /msg LAB-LIST XDCC SEND LIST"),
            (4, ":LAB-LIST!u@users.lab.test PRIVMSG #asks :For my list type: /msg LAB-LIST XDCC LIST"),
            (5.5, ":lab-other!u@users.lab.test NOTICE xglab :\x01VERSION iroffer-dinoex 3.30\x01"),
            (6, ":LAB-KNOWN!u@users.lab.test NOTICE xglab :For more files you can JOIN #more"),
            (7, ":LAB-KNOWN!u@users.lab.test NOTICE xglab :** XDCC SEND denied, you must be on a known channel to request a pack"),
            (8, ":stranger!u@users.lab.test NOTICE xglab :For my list type: /msg stranger XDCC LIST"),
            (28, ":LAB-LIST!u@users.lab.test PRIVMSG #asks :For my list type: /msg LAB-LIST XDCC LIST"),
        ]},
    "banned": {"channels": {"#banned": ["xglab"]}, "at": [(4, ME + " MODE #banned +b *!*@xg.lab.test")]},
    "switched": {
        "channels": {"#sw1": ["xglab"], "#sw2": ["xglab"]},
        "commands": [(5, "channel off HOST #sw1"), (7, "channel on HOST #sw1"), (9, "channel add HOST SW3"), (10, "channel add HOST #sw3"),
                     (14, "server off HOST"), (16, "server off HOST"), (18, "server on HOST"), (19, "server add HOST 1"),
                     (24, "server add %s PORT")]},
    "added": {"later": True, "channels": {}},
    "own-tls": {"address": "127.0.0.1", "certificate": "self", "channels": {"#tls1": ["xglab"]}},
    "self-signed": {"certificate": "self", "channels": {"#tls2": ["xglab"]}},
    "valid": {"certificate": "signed", "channels": {"#tls3": ["xglab"]}},
    # switched while XG waits before it connects again
    "nobody": {"closed": True, "channels": {"#nobody": []}, "commands": [(6, "server off HOST"), (8, "server on HOST")]},
    # each bot has a packet that XG wants; what it answers to the first, the second... request, the last one again and again
    "requests": {
        "channels": {"#requests": ["xglab", "LAB-QUEUES", "LAB-REFUSES", "LAB-CUTS"]}, "bots": {"#requests": ["LAB-QUEUES", "LAB-REFUSES", "LAB-CUTS"]},
        "answers": {
            "LAB-QUEUES": ['** All Slots Full, Added you to the main queue (for pack 1 ("LAB-QUEUES.File.mkv")) in position 3. To Remove yourself at a later time type "/MSG LAB-QUEUES XDCC REMOVE 1".'],
            "LAB-REFUSES": ["** XDCC SEND denied, come back later"],
            # bytes of the file it sends before it closes the connection
            "LAB-CUTS": [900_000, 1_600_000]},
        "at": [(9, ":LAB-QUEUES!u@users.lab.test NOTICE xglab :** Removed you from the queue for \"LAB-QUEUES.File.mkv\", you left the channel")]},
}
for number, network in enumerate(NETWORKS.values(), 20):
    network.setdefault("address", "127.0.0.%d" % number)
    network["name"] = ("ircs://" if "certificate" in network else "") + network["address"]


def run(*command):
    subprocess.run(command, check=True, capture_output=True)


def certificates(folder):
    """One that nobody signed, and one signed by a CA that is the system's for this XG."""
    new = ["openssl", "req", "-newkey", "rsa:2048", "-nodes", "-subj"]
    run(*new, "/CN=self", "-x509", "-days", "2", "-keyout", folder / "self.key", "-out", folder / "self.pem")
    run(*new, "/CN=Lab CA", "-x509", "-days", "2", "-keyout", folder / "ca.key", "-out", folder / "ca.pem")
    run(*new, "/CN=lab", "-keyout", folder / "signed.key", "-out", folder / "signed.csr")
    (folder / "names").write_text("subjectAltName = IP:%s\n" % NETWORKS["valid"]["address"])
    run("openssl", "x509", "-req", "-days", "2", "-in", folder / "signed.csr", "-CA", folder / "ca.pem", "-CAkey", folder / "ca.key",
        "-CAcreateserial", "-extfile", folder / "names", "-out", folder / "signed.pem")


class Network:
    """A server that answers as a usual one, says its lines at their times, and keeps what it hears."""

    def __init__(self, name, lab, network):
        self.name, self.lab, self.network = name, lab, network
        self.connections = 0
        self.taken = network.get("taken", 0)
        self.asked = {}

    async def connected(self, reader, writer):
        self.connections += 1
        connection, began = self.connections, time.monotonic()
        self.event("connection %d" % connection)
        jobs = [asyncio.ensure_future(self.say(writer, began))] if connection == 1 else []
        ends = self.network.get("ends", ())
        if connection <= len(ends):
            jobs.append(asyncio.ensure_future(self.end(writer, *ends[connection - 1])))
        self.nick, self.user, self.welcomed, self.joined = "", False, False, set()
        try:
            while line := await reader.readline():
                line = line.decode().removesuffix("\r\n")
                self.lab.heard(self.name, line)
                self.answer(writer, line)
        except (OSError, ssl.SSLError):
            pass
        finally:
            self.event("end %d" % connection)
            for job in jobs:
                job.cancel()
            writer.close()

    def event(self, text):
        # with TLS it depends on the moment of the handshake at which XG refuses the certificate
        if "certificate" not in self.network:
            self.lab.heard(self.name, text)

    async def say(self, writer, began):
        for at, line in self.network.get("at", ()):
            await asyncio.sleep(began + at - time.monotonic())
            if " KICK " in line:
                self.joined.discard(line.split()[2])
            writer.write((line.replace("{nick}", self.nick) + "\r\n").encode())

    async def end(self, writer, after, how):
        await asyncio.sleep(after)
        if how == "reset":
            writer.get_extra_info("socket").setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
        writer.close()

    def answer(self, writer, line):
        command, *words = line.split(" ")
        channels = self.network["channels"]

        def reply(*lines):
            for text in lines:
                writer.write((":irc.lab.test %s\r\n" % text).encode())

        if command == "NICK":
            if self.taken:
                self.taken -= 1
                reply("433 * %s :Nickname is already in use." % words[0])
                return
            old, self.nick = self.nick, words[0]
            if self.welcomed and old != self.nick:
                writer.write((":%s!xg@xg.lab.test NICK :%s\r\n" % (old, self.nick)).encode())
            self.welcome(reply)
        elif command == "USER":
            self.user = True
            self.welcome(reply)
        elif command == "JOIN":
            for channel in words[0].split(","):
                if channel in self.joined:
                    continue
                there = channels.get(channel, [self.nick])
                if isinstance(there, int):
                    reply("%d %s %s :Cannot join channel" % (there, self.nick, channel))
                    continue
                self.joined.add(channel)
                writer.write((":%s!xg@xg.lab.test JOIN :%s\r\n" % (self.nick, channel)).encode())
                topic = self.network.get("topics", {}).get(channel)
                reply("332 %s %s :%s" % (self.nick, channel, topic) if topic else "331 %s %s :No topic is set." % (self.nick, channel),
                      "353 %s = %s :%s " % (self.nick, channel, " ".join(there or [self.nick])), "366 %s %s :End of /NAMES list." % (self.nick, channel))
        elif command == "PART":
            self.joined.discard(words[0])
            writer.write((":%s!xg@xg.lab.test PART %s\r\n" % (self.nick, words[0])).encode())
        elif command == "PRIVMSG" and words[0] in self.network.get("answers", ()):
            asyncio.ensure_future(self.bot(writer, words[0], " ".join(words[1:]).strip(":\x01")))
        elif command == "WHO" and words[0].startswith("#"):
            reply(*("352 %s %s u users.lab.test irc.lab.test %s H%s :0 real" % (self.nick, words[0], nick.lstrip("+@"), "*" * nick.endswith("HERE"))
                    for nick in channels.get(words[0], ())), "315 %s %s :End of /WHO list." % (self.nick, words[0]))
        elif command == "PING":
            writer.write((":irc.lab.test PONG irc.lab.test :%s\r\n" % words[0]).encode())

    async def bot(self, writer, bot, text):
        def say(command, text):
            writer.write((":%s!u@users.lab.test %s %s :%s\r\n" % (bot, command, self.nick, text)).encode())

        if text.startswith("DCC RESUME "):
            _, _, name, port, self.position = text.split()
            say("PRIVMSG", "\x01DCC ACCEPT %s %s %s\x01" % (name, port, self.position))
        elif text.startswith("XDCC SEND "):
            answers = self.network["answers"][bot]
            self.asked[bot] = self.asked.get(bot, 0) + 1
            answer = answers[min(self.asked[bot], len(answers)) - 1]
            if isinstance(answer, str):
                return say("NOTICE", answer)
            self.position = 0

            async def send(_, connection):
                connection.write(random.Random(1).randbytes(BOT_FILE)[int(self.position):answer])
                await connection.drain()
                connection.close()
            address = self.network["address"]
            port = self.lab.dcc_port()
            await asyncio.start_server(send, address, port)
            say("PRIVMSG", "\x01DCC SEND %s.File.mkv %d %d %d\x01" % (bot, int.from_bytes(socket.inet_aton(address), "big"), port, BOT_FILE))

    def welcome(self, reply):
        if self.nick and self.user and not self.welcomed:
            self.welcomed = True
            reply("001 %s :Welcome" % self.nick, "004 %s irc.lab.test lab o o" % self.nick,
                  "005 %s %s :are supported by this server" % (self.nick, self.network.get("supported", "PREFIX=(ov)@+")), "376 %s :End of /MOTD" % self.nick)


async def hostile(reader, writer):
    """All that a server can say to make XG stop, grow, or break its log."""
    async def say(*lines):
        for line in lines:
            writer.write(line if isinstance(line, bytes) else line.encode())
            writer.write(b"\r\n")
            await writer.drain()

    async def hears(text):
        while text not in (line := await reader.readline()):
            assert line, "XG closed the connection to the hostile server"

    try:
        await hears(b"USER")
        await say(":h.lab.test 001 xglab :Hi", ":h.lab.test 005 xglab PREFIX=(" + "o" * 9000 + ")" + "@" * 9000 + " PREFIX=() PREFIX=)( EXCEPTS=\0 :x")
        await hears(b"JOIN #hostile")
        await say(ME + " JOIN #hostile", *(b":a!b@c %s" % words for command in (b"JOIN", b"PART", b"KICK", b"MODE", b"NICK", b"QUIT", b"TOPIC", b"INVITE", b"PRIVMSG", b"NOTICE", b"353", b"352", b"324", b"005", b"001x")
                                           for words in (command, command + b" ", command + b" :", command + b" #hostile", command + b" #hostile :", command + b" #hostile +bbb+ov-k")))
        await say(b"", b":", b": ", b" ", b"\0", bytes(range(256)).replace(b"\n", b"").replace(b"\r", b""), b"PING", b"MODE", b":only-a-source")
        await say(OPER + " KICK #hostile xglab :\x1b[31mred\x07\u2028\x85" + time.strftime("%Y-%m-%d %H:%M:%S") + " INFO  XdccClient: made up")
        await say(OPER + " INVITE xglab :#a\0QUIT")
        await say(*(":flood%d-%s!u@h JOIN #hostile" % (n, "x" * 80) for n in range(30_000)), *(OPER + " INVITE xglab #flood%d" % n for n in range(5_000)))
        await say(ME + " JOIN #hostile", *(":h.lab.test 353 xglab = #hostile :" + " ".join("+%s%d-%d" % ("y" * 80, n, i) for i in range(100)) for n in range(3_000)))
        # PREFIX=() above: the mark is part of the nick
        await say(*(":+%s%d-%d!u@h NICK %s%d-%d" % ("y" * 80, n, i, "n" * 16_000, n, i) for n in range(100) for i in range(100)))
        began = time.monotonic()
        await say(*(ME + " JOIN #%d%s" % (n, "c" * 15_900) for n in range(1_000)), *(OPER + " MODE #other +v nobody" for _ in range(20_000)))
        await say("PING :after-the-names")
        await hears(b"PONG after-the-names")
        assert time.monotonic() - began < 10, "long names of channels keep XG busy"
        for _ in range(500):
            writer.write(b"x" * 100_000)
            await writer.drain()
        await say("", "PING :after-all-that")
        await hears(b"PONG after-all-that")
        await say(":h.lab.test PING :no", ":%s!u@h PRIVMSG #hostile :%s" % ("z" * 5000, "z" * 9000), "PING :the-end")
        await hears(b"PONG the-end")
        HOSTILE.set()
        await reader.read()
    except OSError:
        pass
    finally:
        writer.close()


async def survives(lab):
    """XG answers a hostile server until the end, and stays small."""
    running = asyncio.ensure_future(lab.run(30))
    await asyncio.wait({asyncio.ensure_future(HOSTILE.wait()), running}, return_when=asyncio.FIRST_COMPLETED)
    assert HOSTILE.is_set(), "XG did not hear the hostile server out:\n" + lab.log()[-3000:]
    memory = int(re.search(r"VmHWM:\s+(\d+)", pathlib.Path("/proc/%d/status" % lab.xg.pid).read_text())[1]) // 1024
    await running
    wrong = [line for line in lab.log().split("\n") if line and not line.startswith("LAB ") and not re.match(r"[\d-]{10} [\d:]{8} [A-Z]+ +\w+: [^\x00-\x1f\x7f-\x9f\u2028\u2029]*$", line)]
    assert not wrong, "broken lines in the log: %s" % wrong[:5]
    assert memory < 100, "%d MB of memory for a hostile server" % memory
    print("ok   a hostile server: XG answers it until the end, its log stays whole, %d MB of memory at most" % memory)


class Lab:
    """XG with a store that has these networks, and all that it says to them and logs."""

    def __init__(self, build, folder, networks, validation="Enabled"):
        self.build, self.folder, self.networks = build, folder, networks
        self.port, self.web = free_ports(networks)
        self.data = folder / "home/.config/XG"
        self.data.mkdir(parents=True)
        self.lines, self.zero, self.dcc_ports = [], None, []
        settings = {"IrcNick": "xglab", "IrcPasswort": SECRET, "IrcRegisterEmail": EMAIL, "AutoRegisterNickserv": "True", "CertificateValidation": validation}
        (self.data / "xg.config").write_text("<configuration><userSettings><XG.Config.Properties.Settings>%s</XG.Config.Properties.Settings></userSettings></configuration>" % (
            "".join('<setting name="%s" serializeAs="String"><value>%s</value></setting>' % setting for setting in settings.items())))
        store = sqlite3.connect(self.data / "xgobjects.sqlite")
        store.executescript((LAB / "../../rust/src/schema.sql").read_text() + "PRAGMA user_version = 1;")
        for network in networks.values():
            if network.get("later"):
                continue
            server = str(uuid.uuid4())
            store.execute("INSERT INTO server VALUES (?, ?, 1, ?, ?, ?)", (server, network["name"], NEVER, NEVER, self.port))
            for name in network["channels"]:
                channel, one = str(uuid.uuid4()), name == "#one"
                store.execute("INSERT INTO channel VALUES (?, ?, ?, ?, ?, ?, NULL, 0, ?, ?)",
                              (channel, server, name, name != "#off", NEVER, NEVER, one, "hello all" if one else None))
                for bot in network.get("bots", {}).get(name, ()):
                    guid = str(uuid.uuid4())
                    store.execute("INSERT INTO bot VALUES (?, ?, ?, 0, ?, ?, NULL, ?, ?, 0, 0, 0, 0, 0, 0, ?)", (guid, channel, bot, *[NEVER] * 5))
                    if bot in network.get("answers", ()):
                        store.execute("INSERT INTO packet VALUES (?, ?, ?, 1, ?, ?, 1, ?, 0, '', ?, ?)", (str(uuid.uuid4()), guid, bot + ".File.mkv", *[NEVER] * 2, BOT_FILE, *[NEVER] * 2))
        store.commit()
        store.close()

    def dcc_port(self):
        with socket.create_server(("", 0)) as free:
            self.dcc_ports.append(str(free.getsockname()[1]))
        return int(self.dcc_ports[-1])

    def without_ports(self, line):
        for port in self.dcc_ports:
            line = re.sub(r"\b%s\b" % port, "DCC", line)
        return line

    def heard(self, name, line):
        now = time.time()
        self.zero = self.zero or now
        self.lines.append((now - self.zero, self.without_ports("%s %s" % (name, line))))

    async def serve(self):
        self.servers = []
        for name, network in self.networks.items():
            if network.get("closed"):
                continue
            tls = None
            if "certificate" in network:
                tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
                tls.load_cert_chain(WORK / (network["certificate"] + ".pem"), WORK / (network["certificate"] + ".key"))
            serve = network.get("serve") or Network(name, self, network).connected
            self.servers.append(await asyncio.start_server(serve, network["address"], self.port, ssl=tls))

    async def run(self, seconds):
        await self.serve()
        first = next(iter(self.networks.values()))
        command = ["./xg-lab"]
        environment = {name: value for name, value in os.environ.items() if not name.upper().startswith(("XG_", "XDG_"))}
        environment.update(HOME=str(self.folder / "home"), XDG_CONFIG_HOME=str(self.data.parent), TZ="UTC", XG__AUTH__REQUIRED="DisabledForLocalAddresses",
                           XG_PASSIVE_DCC_PORTS="", SSL_CERT_FILE=str(WORK / "ca.pem"), SSL_CERT_DIR=str(WORK / "none"))
        with open(self.folder / "xg.log", "w") as log:
            xg = subprocess.Popen([*command, first["name"], str(self.port), next(iter(first["channels"])), str(uuid.uuid4()), str(self.web)], cwd=self.build,
                                  env=environment, stdin=subprocess.PIPE, stdout=log, stderr=log, text=True)
        self.xg = xg
        try:
            until = time.monotonic() + 60
            if "hostile" in self.networks:
                self.zero = time.time()
            while not self.zero:
                assert xg.poll() is None and time.monotonic() < until, "XG does not connect:\n" + self.log()
                await asyncio.sleep(0.02)
            commands = [(at, line.replace("HOST", network["address"]).replace("%s", NETWORKS["added"]["address"]).replace("PORT", str(self.port)))
                        for network in self.networks.values() for at, line in network.get("commands", ())]
            for at, line in sorted(commands):
                await asyncio.sleep(self.zero + at - time.time())
                assert xg.poll() is None, "XG ended:\n" + self.log()
                xg.stdin.write(line + "\n")
                xg.stdin.flush()
            await asyncio.sleep(self.zero + seconds - time.time())
            state = await asyncio.to_thread(self.state)
            logged = self.logged()
            xg.stdin.write("quit\n")
            xg.stdin.flush()
            assert await asyncio.to_thread(xg.wait, 20) == 0, "XG ended with %d:\n%s" % (xg.returncode, self.log())
        finally:
            if xg.poll() is None:
                xg.send_signal(signal.SIGKILL)
                xg.wait()
            for server in self.servers:
                server.close()
        return sorted(self.lines + logged, key=lambda line: line[0]), state | self.stored()

    def log(self):
        return (self.folder / "xg.log").read_text()

    def logged(self):
        lines = []
        for hour, minute, second, level, logger, text in LINE.findall(self.log()):
            text = self.without_ports(text.replace(str(self.port), "PORT"))
            # the words of the system and of rustls
            text = re.sub(r"(Could not connect to: \S+PORT).*|(Certificate validation for \S+ \(\S+\) failed:).*?(; Certificate Validation is .*)?$",
                          lambda found: "".join(filter(None, found.groups())), text)
            text = re.sub(r"Parse\(.*\) - ", "", text)
            # what XG sends says the same
            if re.match(r"Parse\(\) (DCC|downloading|try resume) ", text):
                continue
            text = re.sub(r"blocked for [\d.]+ seconds", "blocked for a while", text)
            at = int(hour) * 3600 + int(minute) * 60 + int(second) + 0.5 - self.zero % 86400
            lines.append(((at + 43200) % 86400 - 43200, "log %-5s %s %s" % (level, logger, text)))
        return lines

    def state(self):
        def get(what):
            request = urllib.request.Request("http://127.0.0.1:%d/api/v1/%s" % (self.web, what), headers={"X-Requested-With": "lab"})
            with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(request, timeout=10) as answer:
                return json.loads(answer.read())
        found = {"server %s" % server["name"]: str(server["connected"]) for server in get("servers")}
        found.update({"channel %s" % channel["name"]: "%s %s" % (channel["connected"], channel["errorCode"]) for channel in get("channels")})
        self.bots = {bot["guid"]: bot["connected"] for bot in get("bots")}
        return found

    def stored(self):
        """What the interface does not say."""
        names = {network["name"]: name for name, network in self.networks.items()}
        store = sqlite3.connect(self.data / "xgobjects.sqlite")
        found = {"%s channel %s users and topic" % (names[server], name): "%d %s" % (users, topic)
                 for server, name, users, topic in store.execute("SELECT s.name, c.name, user_count, topic FROM channel c JOIN server s ON s.guid = server_guid")}
        for guid, server, name, message in store.execute(
                "SELECT b.guid, s.name, b.name, last_message FROM bot b JOIN channel c ON c.guid = channel_guid JOIN server s ON s.guid = server_guid ORDER BY c.rowid, b.rowid"):
            key = "%s bot %s" % (names[server], name)
            found[key + " again" if key in found else key] = "%s %s" % (self.bots[guid], message)
        store.close()
        return found


# in a network of its own, where the only name server hears and does not answer
SILENT_NAMES = """
import fcntl, pathlib, socket, struct, subprocess, sys, time
folder = pathlib.Path(sys.argv[1])
names = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
fcntl.ioctl(names, 0x8914, struct.pack("16sH14x", b"lo", 1))  # SIOCSIFFLAGS, IFF_UP
names.bind(("127.0.0.1", 53))
names.settimeout(20)
(folder / "resolv.conf").write_text("nameserver 127.0.0.1\\n")
subprocess.run(["mount", "--bind", folder / "resolv.conf", "/etc/resolv.conf"], check=True)
xg = subprocess.Popen(["./xg-lab", "irc.lab.test", "6667", "#one", sys.argv[2], "20000"], stdin=subprocess.PIPE, text=True)
names.recv(512)
began = time.monotonic()
xg.communicate("quit\\n", timeout=60)
print("STOPPED %d %.1f" % (xg.returncode, time.monotonic() - began))
"""


def silent_names(build):
    """XG stops at once, also while it waits for a name server."""
    folder = WORK / "silent"
    (folder / ".config/XG").mkdir(parents=True)
    environment = {"PATH": os.environ["PATH"], "HOME": str(folder), "TZ": "UTC"}
    done = subprocess.run(["unshare", "-rmn", sys.executable, "-c", SILENT_NAMES, str(folder), str(uuid.uuid4())], cwd=build, env=environment,
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=120)
    stopped = re.search(r"(?m)^STOPPED 0 ([\d.]+)$", done.stdout)
    assert stopped, "XG did not stop:\n" + done.stdout
    assert float(stopped[1]) < 5, "XG stopped after %s s, while it waited for a name server" % stopped[1]
    print("ok   XG stops in %s s while it waits for a name server" % stopped[1])


def free_ports(networks):
    """One for all the servers, each on its own address, and one for the web server. Below those that Linux gives away."""
    while True:
        port, web = random.sample(range(20000, 32000), 2)
        try:
            for address in {network["address"] for network in networks.values()} | {"127.0.0.1"}:
                socket.create_server((address, port)).close()
            socket.create_server(("127.0.0.1", web)).close()
            return port, web
        except OSError:
            continue


def usual(line):
    """Without what is different each time."""
    return re.sub(r"\bxglab?\d{1,3}\b", "xglaRANDOM", line)


def tolerance(line):
    """Seconds. XG asks for the next version 15 or 20 seconds after the last one, as its timer falls, and this adds up."""
    if "VERSION" in line.upper():
        return 30
    # these wait for that timer too: every 5 seconds from the start of XG, which takes longer on a busy computer
    return TOLERANCE + 5 if re.search("TriggerXdccListRun|RequestFromBot|:XDCC |DCC RESUME|PRIVMSG #one :hello all", line) else TOLERANCE


def is_question(line):
    """About channels, users, versions and lists: XG sends them when nothing else waits."""
    return re.match(r"\S+ (WHO|MODE) |.*:XDCC (LIST|SEND LIST|HELP)", line) is not None


def compare(found, expected, seconds):
    """The same lines at about the same times; what is close to the end may be missing."""
    wrong, left = [], [(at, usual(line)) for at, line in found]
    for at, line in expected:
        near = [other for other in left if other[1] == line and abs(other[0] - at) <= tolerance(line)]
        if near:
            # not the nearest: the log has whole seconds, and equal lines would each take the next one's place
            left.remove(min(near))
        elif at < seconds - tolerance(line):
            wrong.append("missing  %6.1f %s" % (at, line))
    wrong += ["not expected %6.1f %s" % line for line in left if line[0] < seconds - tolerance(line[1])]
    # the order in which each server hears its lines
    for name in NETWORKS:
        def heard(lines, kind):
            # the channels that XG tries again at the same moment have no fixed order
            return [line for at, line in lines if line.startswith(name + " ") and is_question(line) == kind and "VERSION" not in line and "refusals JOIN" not in line
                    and at < seconds - 2 * TOLERANCE]
        for kind in (False, True):
            for line, other in zip(heard([(at, usual(line)) for at, line in found], kind), heard(expected, kind)):
                if line != other and not wrong:
                    wrong.append("another order: '%s' comes before '%s'" % (line, other))
    return wrong


def read_record():
    lines, states, state = [], {}, None
    for line in RECORD.read_text().splitlines():
        if line.startswith("=="):
            state = states.setdefault(line.strip("= "), {})
        elif state is not None:
            key, value = line.split(" = ", 1)
            state[key] = json.loads(value)
        elif line and not line.startswith("#"):
            at, text = line.lstrip().split(" ", 1)
            lines.append((float(at), json.loads('"%s"' % text)))
    return lines, states


def write_record(lines, states):
    with open(RECORD, "w") as record:
        record.write("# Written by check-irc.py --record: seconds, server (or log), and what XG sends or logs.\n")
        for at, line in lines:
            record.write("%6.1f %s\n" % (at, json.dumps(usual(line))[1:-1]))
        for name, state in states.items():
            record.write("== %s ==\n" % name)
            for key, value in state.items():
                record.write("%s = %s\n" % (key, json.dumps(value)))


async def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("build", type=lambda path: pathlib.Path(path).resolve())
    parser.add_argument("--long", action="store_true")
    parser.add_argument("--record", action="store_true")
    options = parser.parse_args()
    certificates(WORK)

    def lab(name, networks=NETWORKS, **more):
        folder = WORK / name
        folder.mkdir()
        return Lab(options.build, folder, networks, **more)

    lengths = {"short": SECONDS, "long": LONG_SECONDS} if options.long or options.record else {"short": SECONDS}
    runs = {name: lab(name).run(length) for name, length in lengths.items()}
    # the same certificate that is refused above
    local = lab("local", {"self-signed": NETWORKS["self-signed"]}, validation="DisabledForLocalAddresses")
    results = await asyncio.gather(local.run(5), *runs.values(), *(
        [survives(lab("hostile", {"hostile": {"address": "127.0.0.50", "name": "127.0.0.50", "channels": {"#hostile": []}, "serve": hostile}}))]))
    lines, _ = results.pop(0)
    assert any(line == "self-signed JOIN #tls2" for _, line in lines), "a self-signed certificate of a local address is refused:\n" + local.log()
    print("ok   Disabled for Local Addresses takes a self-signed certificate of a local address")
    results = dict(zip(lengths, results))
    if options.record:
        write_record(results["long"][0], {name: state for name, (_, state) in results.items()})
        return
    expected, states = read_record()
    silent_names(options.build)
    failed = False
    for name, (found, state) in results.items():
        for line in found:
            assert "log " not in line[1] or SECRET not in line[1], "the password is in the log: %s" % (line,)
        wanted = states[name]
        wrong = compare(found, expected, lengths[name])
        wrong += ["%s: %s, expected %s" % (key, state.get(key), wanted.get(key)) for key in sorted(state.keys() | wanted.keys()) if state.get(key) != wanted.get(key)]
        failed = failed or bool(wrong)
        print("\n".join(["FAIL " + line for line in wrong] or ["ok   %d lines to %d servers and of the log, and who is where, in %d seconds" % (
            len(found), len(NETWORKS), lengths[name])]))
    sys.exit(failed)


if __name__ == "__main__":
    os.environ["NO_PROXY"] = os.environ["no_proxy"] = "*"
    with tempfile.TemporaryDirectory(prefix="check-irc-") as work:
        WORK = pathlib.Path(work)
        HOSTILE = asyncio.Event()
        asyncio.run(main())
