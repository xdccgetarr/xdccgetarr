#!/usr/bin/env python3
"""
Searches a large and odd store: every answer must be the recorded one.

    tools/lab/check-newznab.py <build dir> [--record] [--answers <folder>]

The store has names in many scripts, accents in both forms, one-letter words, names of signs only and
very long ones, sizes and dates at the limits. Some of its bots are on the fake network. One of them
changes a packet, repeats one and brings new ones. The searches, almost 4,000, go to the Newznab API and
to /api/v1: they are made from the names of the store, with fixed seeds.

recorded/newznab.txt has a hash of each answer, in the order of the searches. When one is wrong, run
this check with --answers on an older build and on this one, and compare the two folders with `diff -r`.
"""

import argparse
import contextlib
import hashlib
import json
import os
import pathlib
import random
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
import uuid
from email.utils import parsedate_to_datetime
from urllib.parse import quote, quote_plus

import compare

LAB = pathlib.Path(__file__).resolve().parent
RECORDED = LAB / "recorded/newznab.txt"
PACKETS = 20_000
KEY = "0b1f5e2a-6c3d-4e7f-9a8b-1c2d3e4f5a6b"
UTC, LOCAL, NEVER = 1 << 62, -(1 << 63), 1 << 62
UNIX_EPOCH = 621_355_968_000_000_000
DAY = 864_000_000_000
AGE = re.compile(r'("guid":"([0-9a-f-]{36})"(?:(?!"guid":").)*?"age":)(\d+)')
# all dates of the store are before
START = 1_760_000_000

ODD = """é e\u0301 É ß ẞ İ ı ﬁ ǅ Ａ１ ก กิน กัน ๑๒ 日本語 タイトル ｱ 한국어 Кино عربي ٢٠٢٠ עברית हिन्दी 🎬 𐐀 𐐨 \u200d \u00a0 a b 1 2 AT&T R&D a@b 1/2 05/12
05/12/2024 1,5 a/b/1 1,b,c - -- _ . .. ' ’ Rock'n'Roll It’s & @ / , + % # ? * ** [ ] ( ) { } < > " \\ | ~ ½ ™ Ⅷ \u0085 \u2028 \ufffd \ufffe L'esorcista lesorcista
Dell'amore unaltra Straße Cœur Æon Việt Tiếng ﬀ ŉ ǆ Ω Ω K ſ""".split(" ")
SHOWS = """Some.Show The.Office Breaking.Bad Café.del.Mar Señor.Ávila Naïve Il.Commissario L'Esorcista Dell'Amore Un'altra.Storia Кино.Ночь 日本語タイトル Tom.&.Jerry's AT&T
A.B.C Show S.W.A.T Pokémon Straße Æon.Flux The.Show.2 Lago lesorcista ภาษาไทย 한국어.드라마""".split()
QUALITY = "720p 1080p 2160p HDTV WEB-DL BluRay x264 x265 H.264 HEVC AAC DDP5.1 ITA ENG iTA-ENG MULTi REPACK -GRP -LOL [Group] (2021) 10bit".split()
ENDINGS = ".mkv .mkv .mkv .avi .mp4 .MKV .iso .ts .mp3 .flac .zip .rar .tar .srt .nfo .jpg .pdf .txt .exe .r01".split() + [""]


def name(r):
    if r.random() < 0.15:
        return r.choice(["", " ", ".", "_"]).join(r.choices(ODD, k=r.randint(1, 8))) + r.choice(ENDINGS)
    part = r.choice([
        lambda: "S%02dE%02d" % (r.randint(0, 12), r.randint(1, 30)), lambda: "%dx%02d" % (r.randint(1, 12), r.randint(1, 30)),
        lambda: "%02dx%02d" % (r.randint(1, 12), r.randint(1, 30)), lambda: "S%02d" % r.randint(1, 12), lambda: str(r.randint(1950, 2025)),
        lambda: "2024.%02d.%02d" % (r.randint(1, 12), r.randint(1, 28)), lambda: "Part.%d" % r.randint(1, 3), lambda: ""])()
    text = ".".join(filter(None, [r.choice(SHOWS), part, *r.sample(QUALITY, r.randint(0, 5))])) + r.choice(ENDINGS)
    return r.choice([text, text, text, text.replace(".", " "), text.replace(".", "_"), text.upper(), text.lower()])


def date(r):
    """The dates of the store: many in the same second, with halves of a second; some that never were."""
    if r.random() < 0.05:
        return r.choice([0, NEVER, UTC | 3155378975999999999, UTC | (630822816000000000 + r.choice([-5_000_000, 0, 1, 15_000_000]))])
    ticks = UNIX_EPOCH + (START - r.randint(0, 3000) ** 2) * 10_000_000 + r.choice([0, 5_000_000, r.randrange(10_000_000)])
    # those of XG 3.3 are of no zone; XG sorts UTC next to local ones by the hours as they are
    return ticks | LOCAL if r.random() < 0.9 else ticks


def size(r):
    return r.choice([0, -5, 1, 10**12 - 1, 10**12, 3 * 10**12, 2**63 - 1, 350 << 20, *[r.randrange(1 << 34) for _ in range(12)]])


def fill(path, count):
    r = random.Random(1)
    recorded = [json.loads(line) for line in (LAB / "../../rust/tests/names.jsonl").open(encoding="utf-8")]
    names = [line["name"] for line in recorded if "name" in line and "times" not in line]
    names += ["x" * 5000 + " longer", "a." * 2100 + "end", "日" * 4097, "word " * 900 + "last.mkv", "é" * 255 + ".mkv", "é" * 256 + ".mkv", "", " "]
    names += [name(r) for _ in range(count - len(names))]
    r.shuffle(names)
    names = [text.encode("utf-8", "replace").decode() for text in names]
    with contextlib.closing(sqlite3.connect(path)) as store, store:
        lab, = store.execute("SELECT guid FROM channel").fetchone()
        guid = lambda: str(uuid.UUID(int=r.getrandbits(128), version=4))
        other = guid()
        store.execute("INSERT INTO server VALUES (?, 'irc.example.invalid', 0, ?, ?, 6667)", (guid(), NEVER, NEVER))
        store.execute("INSERT INTO channel SELECT ?, guid, '#öther & <more>', 0, ?, ?, NULL, 0, 0, NULL FROM server WHERE port = 6667", (other, NEVER, NEVER))
        bots = []
        for n in range(40):
            bots.append(guid())
            passive = r.choice([NEVER, NEVER, LOCAL | (int(time.time()) - 86400 * r.choice([1, 6, 8])) * 10_000_000 + UNIX_EPOCH])
            store.execute("INSERT INTO bot VALUES (?, ?, ?, 0, ?, ?, NULL, ?, ?, 0, 0, 0, 0, 0, 0, ?)",
                          (bots[-1], lab if n < 25 else other, "LAB-%d" % n if n % 7 else "[ä]&<%d>" % n, NEVER, NEVER, NEVER, NEVER, passive))
        # the one that says something
        store.execute("UPDATE bot SET passive_dcc_time = ? WHERE guid = ?", (NEVER, bots[1]))
        for n, text in enumerate(names):
            real = r.choice([None, "", " ", name(r)]) if r.random() < 0.1 else ""
            store.execute("INSERT INTO packet VALUES (?, ?, ?, 0, ?, ?, ?, ?, ?, ?, ?, ?)",
                          (guid(), bots[1 + int(39 * r.random() ** 2)] if n > 5 else bots[1], text if r.random() < 0.999 else None, NEVER, NEVER,
                           n + 1, size(r), r.choice([0, 0, 0, size(r)]) if n > 5 else 0, real if n > 5 else "", date(r), date(r)))
    return names


def scenario(folder):
    packs = [{"id": 1, "name": "Now.Another.Show.S01E01.mkv", "size": 1 << 30}, {"id": 2, "name": "Now.日本語.S01E02.mkv", "size": 1 << 30},
             *({"id": 10**6 + n, "name": "New.Show.S01E%02d.mkv" % n, "size": 1 << 20} for n in range(20))]
    # every bot but one of those in the channel, and in another order than in the store
    online = [n for n in range(24, 0, -1) if n % 7 and n % 5]
    bots = [{"nick": "LAB-%d" % n, "packs": packs if n == 1 else [], "announce": n == 1, "announce_after_drops": 1} for n in online]
    path = folder / "scenario.json"
    # only after a new connection the order is always the same.
    # The first of three connections is for the store, the second one ends. The sorting has whole seconds, rounded at the half: all
    # that is new comes just after it, else some of it may be a second later than the rest.
    network = {"port": 16667, "channel": "#lab", "announce_every": 3600, "announce_at": 0.55, "drop_after": 11, "drop_times": 2}
    path.write_text(json.dumps({**network, "bots": bots}))
    return path


def requests(names):
    r = random.Random(2)
    newznab = lambda t, **p: "/newznab/api?t=%s&apikey=%s" % (t, KEY) + "".join("&%s=%s" % (k, r.choice([quote, quote_plus])(str(v), safe="")) for k, v in p.items())
    v1 = lambda path, **p: "/api/v1/%s?" % path + "&".join("%s=%s" % (k, quote(str(v), safe="")) for k, v in p.items())

    def words(few=3):
        text = r.choice(names)
        found = [word for word in re.split(r"[ ._\-\[\]()]+" if r.random() < 0.9 else " ", text) if word] or [text]
        found = r.sample(found, min(len(found), r.randint(1, few)))
        change = r.choice([str, str, str, str.lower, str.upper, lambda word: word[:-1], lambda word: word.replace("'", "")])
        found = [change(word) for word in found]
        if r.random() < 0.15:
            found.append("-" + r.choice(["mkv", "720p", "show", "ITA", "x264-LOL", "-", "&", r.choice(ODD)]))
        return r.choice([" ", " ", " ", ".", "  "]).join(found)

    def some(**options):
        return {key: r.choice(values) for key, values in options.items() if r.random() < 0.3}

    sorts = {"sortKey": ["name", "id", "size", "lastUpdated", "lastMentioned"], "sortDirection": ["ascending", "descending"]}
    numbers = {"offset": [0, 1, 50, 99, 1000, 10**4, 10**4 + 1, 2**31 - 1], "limit": [1, 7, 100, 0, -1, 500]}
    offline = {"offline": ["1", "true", "TRUE", "0", "yes"]}
    cats = {"cat": ["5000", "2000", "3000", "5040,5030", "2000,5000", "2000,3000,5000", "8000", "x, 3010 ,", "-5000"]}
    # the pages of all packets in every order
    for key in sorts["sortKey"]:
        for direction in sorts["sortDirection"]:
            for term in ("", "mkv", "show 720p", "-mkv"):
                for page in (1, 2, 9):
                    yield v1("packets", term=term, sortKey=key, sortDirection=direction, offline="true", page=page, pageSize=100)
    for _ in range(900):
        yield v1("packets", term=words(), **some(**sorts, size=[0, 1, 1 << 30, 10**12, 3 * 10**12], page=[1, 2, 3, 40], pageSize=[1, 10, 500], offline=["true", "1", "false"]))
    for term in ("some show s**e**", "**", "-**", "some -s**", "** show", "show **", "s**e** 720p", "the office s01e**", "****", "a****b", "show ****", "***", "*****",
                 "**-**", "some show s01e** -720p -hdtv", "** **", "s** **", "show.s**e**.mkv", "a**b**c**", "show s**", "show*", "sho*", "*", "/**,**", "1/**", "x**-a**"):
        for page in (1, 2, 7):
            yield v1("packets", term=term, offline="true", page=page, pageSize=r.choice([1, 50, 500]), **some(**sorts))
    # what is left out may be what one of the numbers of ** stands for
    for _ in range(150):
        episode = "s%02de%02d" % (r.randint(1, 12), r.randint(1, 30))
        terms = [r.choice(["-%02d" % r.randint(1, 30), "-" + episode, "-1x05", "-720p"]), r.choice(["**", "s**e**", "s**", "s01e**", "**x05", "-**"]), *r.sample(["mkv", "the", "show", "720p"], r.randint(0, 2))]
        yield v1("packets", term=" ".join(r.sample(terms, len(terms))), offline="true", page=r.choice([1, 1, 3]), pageSize=r.choice([50, 500]), **some(**sorts))
    for _ in range(700):
        yield newznab(r.choice(["search", "search", "tvsearch", "movie", "music", "s", "TV", "m"]), q=words(), **some(**cats, **numbers, **offline))
    for _ in range(400):
        title = r.choice(SHOWS + ["", "the", "show"]).replace(".", " ")
        yield newznab("tvsearch", q=title, season=r.choice([0, 1, 2, 9, 10, 12, "01", 2024, 100]),
                      **some(ep=[0, 1, 5, 12, 30, "05/12", "5/3", "x", -1, " "], **numbers, **offline))
    for _ in range(100):
        yield newznab("music", **some(q=[words(1)], artist=[words(2), "Some Show"], album=[words(2), "some.show", "L'amore"]), **some(**numbers, **offline))
    for t in ("search", "tvsearch", "movie", "music"):
        for cat in cats["cat"]:
            for offset in numbers["offset"]:
                yield newznab(t, cat=cat, offset=offset, limit=r.choice([1, 50, 100]), offline=r.randint(0, 1))
    for text in ODD + ["-" + odd for odd in ODD]:
        yield newznab("search", q=text, offline=1)
        yield v1("packets", term=text, offline=1)
        yield v1("release", term=text)
    for _ in range(100):
        yield v1("release", term=words(), **some(season=[1, 2, 10, "x"], ep=[1, 2, "05/12", "x"]))
    for blank in ("%C2%A0", "%C2%85", "%09", "%E2%80%8B"):
        yield "/newznab/api?apikey=%s&t=music&artist=%s&album=mkv" % (KEY, blank)
        yield "/newznab/api?apikey=%s&t=tvsearch&season=1&ep=%s&q=%s" % (KEY, blank, blank)
    # Lucene takes 1024 conditions
    for count in (900, 1019, 1020, 1021, 1022, 1023, 1024, 1025, 1100):
        for sign in ("", "-"):
            yield newznab("search", q=" ".join([sign + "a"] * count))
            yield newznab("search", q=" ".join([sign + "a"] * count), offline=1)
            yield v1("packets", term=" ".join([sign + "a"] * count))
            yield v1("packets", term=" ".join([sign + "a"] * count), offline=1)
    yield newznab("search", q=" ".join("w%x" % n for n in range(1000)), offline=1)
    yield newznab("search", q="x" * 5000, offline=1)
    yield newznab("search", q="é" * 255, offline=1)
    yield newznab("search", q="é" * 256, offline=1)
    # what the parameters may look like
    for query in ("q=%FF", "q=%E9t", "q=%C3", "q=caf%C3%A9", "q=caf%c3%a9", "q=a%2", "q=%", "q=%zz", "q=%+1show", "q=show%0Amkv", "q=show%00mkv", "q=show%09mkv", "Q=show", "q=show&q=mkv", "q",
                  "q=a=b", "&&q=show&", "q=%F0%9F%8E%AC", "q=%ED%A0%80", "q=%C0%AF", "q=show&limit=%2B5", "q=show&limit=5.0", "q=show&limit=99999999999", "q=show&offset=x",
                  "q=show&offset=%C2%A01%C2%A0", "q=show&season=x", "t=caps", "season=1&ep=x", "season=1&ep=-1", "season=-1", "season=1",
                  "q=show&limit=5%00", "q=show&offset=1%20%00%00", "q=show&limit=%00", "q=show&limit=%005", "season=1%00", "season=1&ep=2%00", "q=show&cat=5000%00"):
        yield "/newznab/api?apikey=%s&t=tvsearch&%s" % (KEY, query)
    for key in ("", "x", "{%s}" % KEY, "(%s)" % KEY, KEY.replace("-", ""), KEY.upper(), " %s " % KEY, "{%s}" % KEY.replace("-", ""), "urn:uuid:" + KEY, KEY[:-1], str(uuid.UUID(int=1))):
        yield "/newznab/api?t=search&q=show&apikey=" + quote(key)
    for t in ("caps", "CAPS", " caps ", "", "get", "details", "book", "g", "register"):
        yield newznab(quote(t))
    for query in ("page=0", "page=x", "pageSize=0", "page=99999999", "page=5000000&pageSize=500", "sortKey=Name", "sortKey=speed", "sortDirection=up", "offline=yes", "size=-1", "size=x", "term=a%0Ab",
                  "bot=x", "bot=" + str(uuid.UUID(int=1)), "term=%20show%20", "sortKey=%20name%20", "size=%20", "page=%2B1", "page=1%00", "pageSize=2%00%00", "size=5%00"):
        yield "/api/v1/packets?" + query
    for query in ("ep=1", "season=-1", "season=1&ep=-1", "term=a%0Ab", ""):
        yield "/api/v1/release?" + query


def by_guid(r, bots, stored):
    """The packets of some bots, and the download links of some packets, right and wrong."""
    for bot in r.sample(sorted(bots), 8):
        for key in ("name", "id", "size", "lastUpdated", "lastMentioned"):
            for direction in ("ascending", "descending"):
                yield "/api/v1/packets?bot=%s&pageSize=500&sortKey=%s&sortDirection=%s" % (bot, key, direction)
    for guid in r.sample(sorted(stored), 300):
        yield "/newznab/api?t=get&apikey=%s&id=%s" % (KEY, guid)
    for text in ("", "x", "{%s}", "(%s)", "%s ", "%s0", str(uuid.UUID(int=1))):
        yield "/newznab/api?t=get&apikey=%s&id=%s" % (KEY, quote(text.replace("%s", guid)))
    for v in ("", "x"):
        yield "/newznab/api?t=get&apikey=%s&id=%s&v=%s" % (KEY, guid, v)


def answer(path, cookie, stored):
    """The answer of one, without what is new since the store was made."""
    began = time.time()
    status, headers, body = compare.ask("GET", path, None, cookie)
    text = body.decode("utf-8", "backslashreplace")
    text = text.replace("127.0.0.1:%d" % compare.PORT, "127.0.0.1:{port}")
    text = compare.GUID.sub(lambda m: m[0] if m[0] in stored or m[0] == KEY else "{new}", text)
    new = lambda time: time > START + 86400

    def age(found):
        """Since which date of its packet; one without a zone is of Rome."""
        since = began - int(found[3])
        near = [column for column, date in stored.get(found[2], {}).items() if any(abs(date - zone - since) < 2 for zone in (0, 3600, 7200))]
        return found[1] + ("{since %s}" % near[0] if near else "{now}" if new(since) else found[3])
    text = AGE.sub(age, text)
    text = compare.TIME.sub(lambda m: "{now}" if new(compare.datetime.fromisoformat(m[0]).timestamp()) and m[0] < "9" else m[0], text)
    text = re.sub(r"(?<=<pubDate>)[^<]*", lambda m: "{now}" if new(parsedate_to_datetime(m[0]).timestamp()) and "9999" not in m[0] else m[0], text)
    # the fingerprint, the length of the body and the date say the same again
    headers = sorted("%s: %s" % header for header in headers if header[0] not in ("date", "content-length"))
    return "\n".join(["HTTP %d" % status, *headers, "", text])


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("build", type=pathlib.Path)
    parser.add_argument("--record", action="store_true")
    parser.add_argument("--answers", type=pathlib.Path, help="keep every answer in this folder")
    arguments = parser.parse_args()
    build = arguments.build.resolve()
    folder = pathlib.Path(tempfile.mkdtemp())
    state = folder / "state"
    compare.SCENARIO = scenario(folder)
    # dates without a zone are local ones
    os.environ["TZ"] = "Europe/Rome"
    try:
        compare.start(build, state)
        cookie = compare.login()
        # else its connection is not the first of the three, and one more drops among the searches
        compare.wait("the channel", lambda: b'"connected":true' in compare.ask("GET", "/api/v1/channels", None, cookie)[2])
        compare.stop(state)
        path = state / "home/.config/XG/xgobjects.sqlite"
        with contextlib.closing(sqlite3.connect(path)) as store, store:
            store.execute("PRAGMA foreign_keys = ON")
            store.execute("DELETE FROM bot")
        names = fill(path, PACKETS)
        with contextlib.closing(sqlite3.connect(path)) as store:
            seconds = lambda date: ((date & (UTC - 1)) - UNIX_EPOCH) / 10_000_000
            stored = {guid: {"last_updated": seconds(updated), "last_mentioned": seconds(mentioned)}
                      for guid, updated, mentioned in store.execute("SELECT guid, last_updated, last_mentioned FROM packet")}
            bots = {guid: {} for guid, in store.execute("SELECT guid FROM bot")}
        compare.start(build, state, True)
        # the order of what has the same time or name is that of the last change
        compare.wait("the new packets", lambda: b'"totalRecords":1' in compare.ask("GET", "/api/v1/packets?term=new+show+s01e19", None, cookie)[2])
        time.sleep(2)

        asked = list(dict.fromkeys([*requests(names), *by_guid(random.Random(3), bots, stored)]))
        slowest, found = (0, ""), []
        for n, request in enumerate(asked):
            began = time.monotonic()
            text = answer(request, cookie, stored | bots)
            slowest = max(slowest, (time.monotonic() - began, request[:150]))
            found.append(hashlib.sha256(text.encode()).hexdigest()[:12])
            if arguments.answers:
                arguments.answers.mkdir(parents=True, exist_ok=True)
                (arguments.answers / ("%04d" % n)).write_text(request + "\n" + text)
        print("the slowest: %.0f ms, %s" % (slowest[0] * 1000, slowest[1]))
    finally:
        subprocess.run([LAB / "stop.sh", state])
    if arguments.record:
        RECORDED.write_text("".join(line + "\n" for line in found))
    expected = RECORDED.read_text().split()
    wrong = [request for request, one, other in zip(asked, found, expected) if one != other]
    if wrong or len(found) != len(expected):
        for request in wrong[:20]:
            print("FAIL %s" % request[:300])
        print("FAIL %d of %d searches have another answer than the recorded one, of %d; the logs are in %s" % (len(wrong), len(asked), len(expected), folder))
        return 1
    print("ok   %d searches of %d packets have the recorded answer" % (len(asked), PACKETS))
    shutil.rmtree(folder)
    return 0


if __name__ == "__main__":
    sys.exit(main())
