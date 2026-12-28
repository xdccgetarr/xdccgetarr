#!/usr/bin/env python3
"""
Servers that a user adds while XG runs.

    tools/lab/check-servers.py <xg build dir>

1. One set up by hand, and a channel: XG joins, has both after a restart, and not once they are removed.
2. One from the list of networks, without one of its channels: XG joins, and its search engine is asked at once.

The network of the list is a file of the user: those that XG ships are real ones.
"""

import http.server
import json
import pathlib
import shutil
import subprocess
import sys
import tempfile
import threading
import time

import compare

LAB = pathlib.Path(__file__).resolve().parent
KEY = "0b1f5e2a-6c3d-4e7f-9a8b-1c2d3e4f5a6b"
PAGE_PORT = 15580
ROW = ('<tr><td>Lab</td><td>%s <a href="#" data-s="localhost" data-c="%s" data-p="x"></a></td><td>LAB|01</td><td>#%d</td><td>0x</td>'
       '<td>1M</td><td>Lab.Show.1x0%d.mkv</td></tr>')
asked = []


class Page(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        asked.append(self.path)
        rows = "".join(ROW % (channel, channel, n, n) for n, channel in enumerate(("#lab", "#unticked"), 1))
        body = ("<html><body><p>I found 2 results.</p><table><tr><th>Network</th><th>Channel</th><th>Bot</th><th>Slot #</th><th>Gets</th>"
                "<th>Size</th><th>Name</th></tr>%s</table>" % rows).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


def ask(method, path, body=None, right=200):
    status, _, answer = compare.ask(method, "/api/v1" + path, body and json.dumps(body), compare.login())
    assert status == right, "%s %s: %d %s" % (method, path, status, answer)
    return json.loads(answer) if answer else None


def server():
    return next((server for server in ask("GET", "/servers") if server["name"] == "localhost"), None)


def joined(*names):
    found = server()
    channels = ask("GET", "/channels?server=" + found["guid"]) if found else []
    return sorted(channel["name"] for channel in channels if channel["connected"]) == sorted(names) and len(channels) == len(names)


def main():
    build = pathlib.Path(sys.argv[1]).resolve()
    folder = pathlib.Path(tempfile.mkdtemp())
    state = folder / "state"
    compare.SCENARIO = folder / "scenario.json"
    bots = [{"nick": "LAB|01", "mode": "silent", "announce": False, "packs": []}]
    compare.SCENARIO.write_text(json.dumps({"port": 16667, "channel": "#lab", "bots": bots}))
    page = http.server.ThreadingHTTPServer(("127.0.0.1", PAGE_PORT), Page)
    threading.Thread(target=page.serve_forever, daemon=True).start()

    def restart():
        compare.stop(state)
        compare.start(build, state, only_xg=True)

    try:
        compare.start(build, state)
        by_hand = {"name": "localhost", "port": 16667, "channels": ["hand"], "engine": "", "season": "{season}x"}
        guid = ask("POST", "/servers", by_hand, 201)["guid"]
        ask("POST", "/channels", {"serverGuid": guid, "name": "#more"}, 201)
        compare.wait("the server set up by hand", lambda: joined("#hand", "#more"))
        ask("PUT", "/servers/" + guid, {**by_hand, "season": "s{season:2}e"})
        restart()
        compare.wait("it after a restart", lambda: joined("#hand", "#more"))
        assert server()["season"] == "s{season:2}e", server()
        ask("DELETE", "/servers/" + guid, right=204)
        restart()
        assert server() is None, "the server is back"
        print("ok   a server and a channel by hand: joined, there after a restart, removed for good")

        compare.stop(state)
        networks = state / "home/.config/XG/networks"
        networks.mkdir()
        (networks / "pick.json").write_text(json.dumps({
            "id": "pick", "server": {"host": "localhost", "port": 16667}, "channels": ["#lab", "#unticked"],
            "xdccEu": {"url": "http://127.0.0.1:%d/search" % PAGE_PORT}}))
        compare.start(build, state, only_xg=True)
        # a file adds its server at the start: only without it the network is in the list
        ask("DELETE", "/servers/" + server()["guid"], right=204)
        ask("POST", "/servers", {"definition": "pick", "channels": ["#lab"]}, 201)
        compare.wait("the network of the list", lambda: joined("#lab"))
        # the search starts after 10 seconds, when all nicks are there
        time.sleep(12)
        status, _, body = compare.ask("GET", "/newznab/api?t=search&q=lab+show&apikey=" + KEY, timeout=100)
        assert status == 200 and len(asked) == 1, asked
        assert b"Lab.Show.1x01" in body and b"Lab.Show.1x02" not in body, body
        assert joined("#lab"), "it has another channel"
        print("ok   a network of the list without a channel: joined and searched without a restart")
    finally:
        subprocess.run([LAB / "stop.sh", state])
    shutil.rmtree(folder)


if __name__ == "__main__":
    main()
