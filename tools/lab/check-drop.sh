#!/usr/bin/env bash
# Dropped IRC connections (scenarios/drop.json): the server closes XG's
# connection 10 seconds after XG joined the channel, and resets the next one in
# the middle of a DCC transfer.
#
#   tools/lab/check-drop.sh <xg build dir>
#
# Expected: XG notices and logs each drop, connects again and joins the channel,
# indexes what a bot announces only after the first drop (the Newznab search
# finds it), the transfer goes on through the second drop and its file is
# byte-identical.
set -euo pipefail
XG="$1"
LAB="$(cd "$(dirname "$0")" && pwd)"
STATE="$(mktemp -d)"
K="0b1f5e2a-6c3d-4e7f-9a8b-1c2d3e4f5a6b"
U="http://127.0.0.1:15556"
export NO_PROXY=127.0.0.1 no_proxy=127.0.0.1
NAME="Drop.Show.S01E01.720p.mkv"
trap '"$LAB/stop.sh" "$STATE"' EXIT

fail() {
	echo "FAIL $*"
	grep -E "IrcConnection|XdccClient|Plugin|SmartIrc4net" "$STATE/xg.log" | grep -v SignalR | tail -30 || true
	grep -E '"event": "(irc_dropped|user_)' "$STATE/irc.log" | tail -10 || true
	exit 1
}
ok() {
	echo "ok   $*"
}
started() {
	for i in $(seq 1 30); do
		grep -q "LAB started" "$STATE/xg.log" 2>/dev/null && return 0
		sleep 1
	done
	return 1
}
# waits up to $4 seconds for the $3rd line of log $1 with the text $2
wait_for() {
	for i in $(seq 1 "$4"); do
		[[ $(grep -c -F -- "$2" "$1" || true) -ge $3 ]] && return 0
		sleep 1
	done
	return 1
}

"$LAB/run.sh" "$XG" "$LAB/scenarios/drop.json" "$STATE" >/dev/null
started || fail "XG did not start"

wait_for "$STATE/xg.log" "joined Channel|#lab" 1 60 || fail "XG did not join #lab"

# first drop: the server closes the connection 10 seconds after the join
wait_for "$STATE/irc.log" '"event": "irc_dropped"' 1 30 || fail "the server did not drop the connection"
wait_for "$STATE/xg.log" "connection stopped" 1 30 || fail "XG did not notice the first drop"
wait_for "$STATE/xg.log" "ServerReconnect(" 1 30 || fail "XG did not reconnect after the first drop"
wait_for "$STATE/xg.log" "joined Channel|#lab" 2 60 || fail "XG did not join #lab again after the first drop"
ok "the server closed the connection: XG logged it, connected again and joined #lab"

# LAB-LATER announces only to connections made after the first drop
found=""
for i in $(seq 1 60); do
	found="$(curl -sS -m 30 "$U/newznab/api?t=search&q=later%20show&apikey=$K" | grep -o 'Later\.Show\.S01E02[^<]*' | head -1 || true)"
	[[ -n "$found" ]] && break
	sleep 1
done
[[ -n "$found" ]] || fail "the search does not find what LAB-LATER announced after the reconnect"
ok "announced after the reconnect, indexed and found by the search: $found"

# second drop: the server resets the connection while LAB-DROP-DCC sends a file
echo "enable LAB-DROP-DCC 1" >>"$STATE/cmd"
wait_for "$STATE/irc.log" '"event": "irc_dropped"' 2 60 || fail "the server did not drop the connection during the transfer"
wait_for "$STATE/xg.log" "connection stopped" 2 30 || fail "XG did not notice the second drop"
wait_for "$STATE/xg.log" "ServerReconnect(" 2 30 || fail "XG did not reconnect after the second drop"
wait_for "$STATE/xg.log" "joined Channel|#lab" 3 60 || fail "XG did not join #lab again after the second drop"
ok "the server reset the connection during a transfer: XG logged it, connected again and joined #lab"
for i in $(seq 1 60); do
	[[ -f "$STATE/home/.config/XG/dl/$NAME" ]] && break
	sleep 1
done
# until the bot has said that it sent all
sleep 1

python3 - "$LAB" "$STATE" "$NAME" <<'PY'
import json, os, sys
sys.path.insert(0, sys.argv[1])
from fakeirc import file_bytes
state, name = sys.argv[2], sys.argv[3]
events = [json.loads(l) for l in open(os.path.join(state, "irc.log")) if l.startswith("{")]
drops = [e for e in events if e["event"] == "irc_dropped"]
sent = [e for e in events if e["event"] == "bot_sent" and e["bot"] == "LAB-DROP-DCC"]
path = os.path.join(state, "home/.config/XG/dl", name)
expected = file_bytes(name, 3145728)
got = open(path, "rb").read() if os.path.exists(path) else None
checks = [
    ("the first drop closed the connection, the second reset it during the transfer",
     [d["how"] for d in drops] == ["close", "reset"] and drops[1]["reason"].startswith("transfer of LAB-DROP-DCC")),
    ("the transfer went on through the drop: one transfer of the whole file, finished after the drop",
     len(drops) == 2 and len(sent) == 1 and sent[0]["start"] == 0 and sent[0]["bytes"] == len(expected) and sent[0]["t"] > drops[1]["t"]),
    (name + " is finished and byte-identical", got == expected),
]
for text, ok in checks:
    print(("ok   " if ok else "FAIL ") + text)
sys.exit(0 if all(ok for _, ok in checks) else 1)
PY
