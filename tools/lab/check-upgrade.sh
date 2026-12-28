#!/usr/bin/env bash
# The upgrade to this build, on the data folders that older versions wrote.
#
#   tools/lab/check-upgrade.sh <xg build dir> [--record]
#
# old/3.4.zip is what XG 3.4 left on the network of check-compat.sh (scenarios/compat.json): the
# lab's server, channel and API key, two bots and their ten packets, a saved search, a second
# (disabled) API key and a SABnzbd job that completed. old/4.0.zip is the backup that the
# last 4.0 made of the same data later: a second search and job, and a statistics sample.
#
#  1. a folder with only xgobjects.db4o (3.3's data, which only 3.4 imports): XG stops with a
#     FATAL that names 3.4, writes no xgobjects.sqlite and leaves the file as it was.
#  2. for each folder, with the network down: XG seeds neither the lab's server nor its key again,
#     and what the web API v1 lists and the Newznab and SABnzbd APIs answer is the recorded
#     (recorded/upgrade.jsonl). With 3.4's, an xgobjects.db4o lies next to xgobjects.sqlite: XG
#     warns once that it was never imported and leaves it as it is.
#  3. on 3.4's folder, restarted with the network up: the answers of check-compat.sh are the
#     recorded ones (compat/), the packets keep their GUIDs, a second XG on the folder stops at
#     once, and the first statistics sample, five minutes after the start, counts the bytes of a
#     download, the bots online, the packets and the network. What changed stays after a restart.
#
# Every run keeps the answers and the logs in $XG_UPGRADE_OUT (default: a new temporary folder).
set -euo pipefail
NEW="$(realpath "$1")"
RECORD="${2:-}"
LAB="$(cd "$(dirname "$0")" && pwd)"
SCENARIO="$LAB/scenarios/compat.json"
STATE="$(realpath "$(mktemp -d)")"
OUT="$(realpath -m "${XG_UPGRADE_OUT:-$(mktemp -d)}")"
DATA="$STATE/home/.config/XG"
K="${XG_LAB_API_KEY:-0b1f5e2a-6c3d-4e7f-9a8b-1c2d3e4f5a6b}"
U="http://127.0.0.1:15556"
N="$U/newznab/api"
S="$U/sabnzbd/api"
export NO_PROXY=127.0.0.1 no_proxy=127.0.0.1
export XG_CATEGORY_FOLDERS=tv
unset XG_COMPAT_SILENT_BOT_SECONDS
rm -rf "$OUT"
mkdir -p "$OUT"
trap 'cp "$STATE"/xg.log* "$STATE/irc.log" "$OUT/" 2>/dev/null || true; "$LAB/stop.sh" "$STATE"' EXIT

fail() {
	echo "FAIL $*"
	tail -30 "$STATE/xg.log" 2>/dev/null || true
	exit 1
}

ready() {
	for i in $(seq 1 60); do
		curl -sS -m 2 -o /dev/null "$S?mode=version" 2>/dev/null && return 0
		sleep 1
	done
	return 1
}

start_irc() {
	python3 -u "$LAB/fakeirc.py" "$SCENARIO" >>"$STATE/irc.log" 2>&1 &
	echo $! >"$STATE/irc.pid"
	sleep 1
}

stop_irc() {
	kill "$(cat "$STATE/irc.pid")"
	sleep 1
}

# XG alone, the network as it is
start_xg() {
	LAB_XG_ONLY=1 "$LAB/run.sh" "$NEW" "$SCENARIO" "$STATE" >/dev/null
	ready || fail "XG did not start"
	login
}

# stops XG the way a container stop does, so that it writes what it has
stop_xg() {
	echo quit >>"$STATE/cmd"
	for i in $(seq 1 60); do
		pgrep -x xg-lab >/dev/null || return 0
		sleep 1
	done
	fail "XG did not stop"
}

login() {
	cookie=$(curl -sS -o /dev/null -D - -H 'Content-Type: application/json' -H 'X-Requested-With: lab' -d '{"username":"xdccgetarr","password":"xgisgreat"}' "$U/api/v1/login" | tr -d '\r' | sed -n 's/^[Ss]et-[Cc]ookie: *xg\.password=\([0-9a-f.]*\);.*/\1/p')
	[[ -n "$cookie" ]] || fail "no v1 login cookie"
}

v1() {
	local path="$1"
	shift
	curl -fsS -m 10 -b "xg.password=$cookie" -H "X-Requested-With: lab" "$@" "$U/api/v1/$path"
}

# lists <dir>: what the web API v1 lists, kept for a comparison
lists() {
	mkdir -p "$1"
	for list in servers channels bots searches apikeys files "packets?offline=true&pageSize=500" "history?pageSize=100"; do
		v1 "$list" >"$1/${list%%\?*}.json" || fail "/api/v1/$list has no answer"
	done
}

# ask <api> <name> <curl arguments>: one request, kept in $RAW as check-compat.sh keeps it
ask() {
	local api="$1" name="$2"
	shift 2
	n=$((n + 1))
	ANSWER="$RAW/$(printf %03d "$n")"
	printf '%s/%s\n' "$api" "$name" >"$ANSWER.request"
	: >"$ANSWER.body"
	curl -sS -m 90 -H 'Expect:' -D "$ANSWER.headers" -o "$ANSWER.body" -w '%{method} %{url_effective}\n' "$@" >>"$ANSWER.request" \
		|| fail "$api $name: no answer"
	printf '\n' >>"$ANSWER.request"
}

# the download link of the item titled $2 in the Newznab answer $1
link() {
	python3 - "$1" "$2" <<'PY'
import sys, xml.etree.ElementTree as ET
links = [i.findtext("link") for i in ET.parse(sys.argv[1]).getroot().iter("item") if i.findtext("title") == sys.argv[2]]
print(links[0] if links else "")
PY
}

sab_history() {
	curl -sS -m 10 "$S?mode=history&apikey=$K&output=json"
}

# unpack <version>: its data folder, as an update finds it
unpack() {
	rm -rf "$DATA"
	python3 - "$LAB/old/$1.zip" "$DATA" "$STATE" <<'PY'
import os, re, sqlite3, sys, zipfile
archive, data, state = sys.argv[1:]
with zipfile.ZipFile(archive) as files:
    files.extractall(data)
# the folder of the lab was /lab
for name in ("xg.config", "arr-jobs.json"):
    path = os.path.join(data, name)
    text = open(path, encoding="utf-8-sig").read().replace("/lab/", state + "/")
    if name == "xg.config":
        # the history must not expire
        text = re.sub(r'<setting name="HistoryMaxAge".*?</setting>', "", text, flags=re.S)
        end = "</XG.Config.Properties.Settings>"
        assert text.count(end) == 1
        text = text.replace(end, '<setting name="HistoryMaxAge" serializeAs="String"><value>0</value></setting>' + end)
    open(path, "w", encoding="utf-8").write(text)
store = sqlite3.connect(os.path.join(data, "xgobjects.sqlite"))
if store.execute("SELECT 1 FROM sqlite_master WHERE name = 'download'").fetchone():
    store.execute("UPDATE download SET path = replace(path, '/lab/', ?)", (state + "/",))
store.commit()
store.close()
PY
}

# offline_answers <version>: what XG lists and answers from its store, with the bots offline
offline_answers() {
	RAW="$OUT/$1/raw"
	n=0
	mkdir -p "$RAW"
	for list in servers channels bots searches apikeys files "packets?offline=true&pageSize=500" "history?pageSize=100" "stats?from=2026-12-27T15:00:00Z&to=2026-12-27T16:00:00Z"; do
		v1 "$list" >"$OUT/$1/${list%%\?*}.json" || fail "/api/v1/$list has no answer on the data of $1"
	done
	# offline bots included: the publish dates are the stored ones
	ask newznab rss-offline "$N?t=search&cat=2000,5000&extended=1&offline=1&apikey=$K&offset=0&limit=100"
	good=$(link "$RAW/001.body" "Compat.Show.S01E01.720p.mkv")
	second=$(link "$RAW/001.body" "Compat.Show.S01E02.720p.mkv")
	[[ -n $good && -n $second ]] || fail "download links missing from the RSS feed"
	ask newznab search-offline "$N?t=search&q=compat&offline=1&apikey=$K"
	ask newznab tvsearch-offline "$N?t=tvsearch&q=Compat%20Show&season=1&ep=1&cat=5000&extended=1&offline=1&apikey=$K"
	ask newznab get "$good"
	ask sabnzbd history "$S?mode=history&start=0&limit=60&apikey=$K&output=json"
	ask sabnzbd queue-empty "$S?mode=queue&start=0&limit=0&apikey=$K&output=json"
	PYTHONPATH="$LAB" python3 - "$OUT/$1" "$1" "$STATE" $RECORD <<'PY' || fail "XG lists or answers otherwise on the data of $1 (above)"
import json, pathlib, sys
from recorded import Recorded
folder, version = pathlib.Path(sys.argv[1]), sys.argv[2]
recorded = Recorded("upgrade", "--record" in sys.argv, 1 << 20)
found = {path.stem: path.read_text() for path in sorted(folder.glob("*.json"))}
for request in sorted((folder / "raw").glob("*.request")):
    status = request.with_suffix(".headers").read_text("latin-1").split()[1]
    found[request.read_text().split("\n")[0]] = status + " " + request.with_suffix(".body").read_text("utf-8")
wrong = [difference for name, text in found.items() if (difference := recorded.differs("%s: %s" % (version, name), text.replace(sys.argv[3], "{state}")))]
if left := recorded.end():
    wrong.append("not asked any more: %s" % left)
print("\n".join(wrong))
sys.exit(bool(wrong))
PY
}

count_log() {
	grep -c "$1" "$STATE/xg.log" || true
}

# lab_xg <home> <log>: xg-lab alone on <home>, on its own
# ports, for a minute at most; its exit code in $code
lab_xg() {
	set +e
	(cd "$NEW" && HOME="$1" XDG_CONFIG_HOME="$1/.config" timeout 60 ./xg-lab 127.0.0.1 16667 "#lab" "$K" 15557 </dev/null >"$2" 2>&1)
	code=$?
	set -e
}

# --- 1. 3.3's data alone: XG stops and names 3.4 ---
only="$STATE/db4o-only/.config/XG"
mkdir -p "$only"
head -c 65536 /dev/urandom >"$only/xgobjects.db4o"
only_sum=$(sha256sum <"$only/xgobjects.db4o")
lab_xg "$STATE/db4o-only" "$OUT/db4o-only.log"
[[ $code != 0 && $code != 124 ]] || fail "XG did not stop on xgobjects.db4o alone (exit $code): $(tail -5 "$OUT/db4o-only.log")"
grep -q "FATAL.*xgobjects.db4o is the data of XG 3.3, which this version no longer reads: start XG 3.4.0.0 once on " "$OUT/db4o-only.log" \
	|| fail "XG gave another reason: $(grep -m1 FATAL "$OUT/db4o-only.log")"
[[ ! -e "$only/xgobjects.sqlite" ]] || fail "XG wrote xgobjects.sqlite next to xgobjects.db4o"
[[ $(sha256sum <"$only/xgobjects.db4o") == "$only_sum" ]] || fail "xgobjects.db4o changed"
echo "ok   on xgobjects.db4o alone XG stops (exit $code) and says to start XG 3.4.0.0 first"

# --- 2. each folder, with the network down ---
unpack 4.0
start_xg
[[ $(count_log "LAB seeded") == 0 ]] || fail "the lab server was seeded again: XG lost it"
[[ $(count_log "ERROR\|FATAL") == 0 ]] || fail "XG logs errors"
offline_answers 4.0
stop_xg
echo "ok   XG starts on what 4.0 left, and lists and answers as recorded"

unpack 3.4
# what 3.4 leaves after its import: 3.3's file next to xgobjects.sqlite
echo "3.3's data" >"$DATA/xgobjects.db4o"
db4o_sum=$(sha256sum <"$DATA/xgobjects.db4o")
start_xg
[[ $(count_log "LAB seeded") == 0 ]] || fail "the lab server was seeded again: XG lost it"
offline_answers 3.4
# 3.4 started this store empty, so the xgobjects.db4o put next to it was never imported: XG must
# warn so, and never say that it can be deleted
[[ $(count_log "xgobjects.db4o was never imported into xgobjects.sqlite, which XG started empty") == 1 ]] || fail "XG did not warn once that xgobjects.db4o was never imported"
[[ $(count_log "it can be deleted") == 0 ]] || fail "XG said that an xgobjects.db4o it never imported can be deleted"
[[ $(sha256sum <"$DATA/xgobjects.db4o") == "$db4o_sum" ]] || fail "xgobjects.db4o changed"
stop_xg
echo "ok   XG starts on what 3.4 left, lists and answers as recorded, warns once that the xgobjects.db4o next to it was never imported and leaves it"

# --- 3. restarted, with the network up ---
start_irc
started=$(date +%s)
start_xg
for i in $(seq 1 60); do
	[[ $(v1 bots | grep -o '"connected":true' | wc -l) == 2 ]] && break
	sleep 1
done
[[ $(v1 bots | grep -o '"connected":true' | wc -l) == 2 ]] || fail "the bots are not online: $(v1 bots)"
# and announce their ten packets again, 2 s apart, a second after the join
sleep 25
v1 "packets?offline=true&pageSize=500" >"$OUT/packets.json"
python3 - "$OUT/3.4/packets.json" "$OUT/packets.json" <<'PY' || fail "the packets have other GUIDs once the bots announce them again"
import json, sys
guids = [sorted((r["botName"], r["id"], r["guid"]) for r in json.load(open(p, encoding="utf-8"))["records"]) for p in sys.argv[1:3]]
sys.exit(0 if guids[0] == guids[1] else 1)
PY
RAW="$OUT/compat/raw"
n=0
mkdir -p "$RAW"
for name in caps rss-search rss-tvsearch rss-movie search search-no-category search-accent tvsearch-episode tvsearch-episode-2x02 \
	tvsearch-season tvsearch-nothing movie movie-excluded-word page-1 page-2 page-past-end; do
	url=$(sed -n 's/^GET \/newznab\/api?\(.*\)/\1/p' "$LAB/compat/newznab/$name.txt" | sed "s/{apikey}/$K/")
	ask newznab "$name" "$N?$url"
done
cafe=$(link "$RAW/002.body" "Tom.&.Jerry's.Café.2019.720p.mkv")
ask newznab get "$good"
ask newznab get-non-ascii "$cafe"
ask sabnzbd version "$S?mode=version&output=json"
ask sabnzbd history "$S?mode=history&start=0&limit=60&apikey=$K&output=json"
ask sabnzbd queue-empty "$S?mode=queue&start=0&limit=0&apikey=$K&output=json"
python3 "$LAB/compat-clean.py" "$RAW" "$OUT/compat/answers" "$STATE" "$K" "$U" "$OUT/packets.json"
for answer in "$OUT/compat/answers"/*/*.txt; do
	recorded="$LAB/compat/${answer#"$OUT/compat/answers/"}"
	diff -u "$recorded" "$answer" || fail "${answer#"$OUT/compat/answers/"} is not the recorded answer (diff above)"
done
echo "ok   restarted: the $n answers of check-compat.sh are the recorded ones, the packets keep their GUIDs"

# a second XG on the same folder stops before it opens anything
second_log="$OUT/second-xg.log"
lab_xg "$STATE/home" "$second_log"
[[ $code != 0 && $code != 124 ]] || fail "a second XG on the same folder did not stop (exit $code): $(tail -5 "$second_log")"
grep -q "another XG is running on" "$second_log" || fail "the second XG gave another reason: $(tail -5 "$second_log")"
ready || fail "the first XG went away"
echo "ok   a second XG on the same folder stops at once (exit $code)"

# a change after the upgrade, and a download for the statistics sample
v1 searches -H 'Content-Type: application/json' -d '{"name":"after the upgrade"}' >/dev/null
curl -sS -m 10 -o "$OUT/second.nzb" "$second"
curl -sS -m 10 -o /dev/null -F "name=@$OUT/second.nzb;type=application/x-nzb;filename=Compat.Show.S01E02.720p.mkv.nzb" "$S?mode=addfile&cat=tv&priority=-100&apikey=$K&output=json"
for i in $(seq 1 90); do
	[[ $(sab_history | grep -o '"status":"Completed"' | wc -l) == 2 ]] && break
	sleep 1
done
[[ $(sab_history | grep -o '"status":"Completed"' | wc -l) == 2 ]] || fail "Compat.Show.S01E02.720p.mkv did not download: $(sab_history)"
# the first sample comes five minutes after the start
until python3 - "$DATA/xgobjects.sqlite" <<'PY'
import sqlite3, sys
db = sqlite3.connect("file:%s?mode=ro" % sys.argv[1], uri=True)
sys.exit(0 if db.execute("SELECT COUNT(*) FROM snapshot").fetchone()[0] > 0 else 1)
PY
do
	(( $(date +%s) - started < 420 )) || fail "no statistics sample 7 minutes after the start"
	sleep 10
done
python3 - "$DATA/xgobjects.sqlite" <<'PY' || fail "the statistics sample is not what XG had"
import sqlite3, sys
db = sqlite3.connect("file:%s?mode=ro" % sys.argv[1], uri=True)
sample = db.execute("SELECT id, time, bytes_received, bots_online, packets FROM snapshot").fetchone()
networks = db.execute("SELECT s.name, n.connected FROM snapshot_network n JOIN snapshot_server s ON s.id = n.server WHERE n.snapshot_id = ?", (sample[0],)).fetchall()
print("     sample: time %d, %d bytes received, %d bots online, %d packets, networks %s" % (sample[1], sample[2], sample[3], sample[4], networks))
# the download above (1 MB) and the XDCC lists, if any; both bots; every packet; the lab's network
sys.exit(0 if sample[2] >= 1048576 and sample[3] == 2 and sample[4] == 10 and networks == [("127.0.0.1", 1)] else 1)
PY
stop_xg
echo "ok   the first statistics sample counts the download, both bots, the 10 packets and the connected network"

# --- what changed stays ---
stop_irc
start_xg
v1 searches | grep -q '"after the upgrade"' || fail "the search made after the upgrade is gone"
[[ $(v1 "history?pageSize=100" | grep -o '"nzoId"' | wc -l) == 2 ]] || fail "a download of the history is gone"
[[ $(v1 "packets?offline=true&pageSize=500" | grep -o '"guid"' | wc -l) == 10 ]] || fail "packets are gone"
stop_xg
echo "ok   what changed after the upgrade is there after a restart"
