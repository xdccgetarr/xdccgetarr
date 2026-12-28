# XG lab

Runs the real XG application against a local fake IRC network with scripted
XDCC bots, so downloads and the Prowlarr/Sonarr/Radarr APIs can be tested
without real IRC networks. Bots can be told to misbehave the way real bots do
(refused DCC ports, passive DCC, flaky port forwarding, late listeners,
dropped transfers, never answering); they support DCC RESUME like iroffer,
also for passive transfers, and the server can drop XG's IRC connection. Lab
builds run with passive DCC on ports 15600-15604 (`XG_PASSIVE_DCC_PORTS=` turns
it off).

The bots' DCC ports in `scenarios/` stay below 32768: from there to 60999
Linux hands ports to outgoing connections, and a bot whose port one of them
has taken fails with "address already in use".

Requirements: `cargo` and a C compiler (on Debian and Ubuntu `build-essential`), Python 3, `curl`
and `openssl`. Only `check-image.py` needs Docker. No check asks anything outside of this computer.

```bash
# build any git ref into a runnable directory
tools/lab/build.sh HEAD /tmp/xg

# start the fake network and XG (web UI and APIs on http://127.0.0.1:15556)
tools/lab/run.sh /tmp/xg tools/lab/scenarios/bots.json /tmp/lab-state

# click a packet, like in the web UI
echo "enable LAB-GOOD 1" >> /tmp/lab-state/cmd
echo "packets" >> /tmp/lab-state/cmd
# servers and channels too
echo "channel add 127.0.0.1 #more" >> /tmp/lab-state/cmd

# watch what happened
tail /tmp/lab-state/xg.log                     # XG
tail /tmp/lab-state/irc.log                    # bots (JSON events)

tools/lab/stop.sh /tmp/lab-state
```

## All checks

```bash
tools/lab/checks.py /tmp/xg
tools/lab/checks.py /tmp/xg check-web.py check.sh
```

runs all checks, or those named, but for `check-image.py`, `torture.py` and `soak.py`. As root, or with
`sudo` that asks for no password, six run at once, each in a network of its own: about six minutes. Without that
they run one after the other. On Ubuntu 24.04 `check-irc.py` first needs
`sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0`.

## Recorded answers

`compare.py`, `check-web.py`, `check-api.py`, `check-writes.py`, `check-newznab.py`, `check-networks.py`,
`check-jobs.py` and `check-upgrade.sh` compare what XG answers with `recorded/`, `check-irc.py` with `irc.txt` and
`check-compat.sh` with `compat/`. What is different each time, such as the date, is replaced. Long answers are
there as a hash.

When a change is meant to change an answer, record again, read the diff and commit it with the change:

```bash
tools/lab/check-web.py /tmp/xg --record
git diff tools/lab/recorded
```

For an answer that is there as a hash, keep the whole ones of both builds and compare them:

```bash
XG_LAB_ANSWERS=/tmp/before tools/lab/check-web.py /tmp/xg-before
XG_LAB_ANSWERS=/tmp/after tools/lab/check-web.py /tmp/xg
diff -r /tmp/before /tmp/after
```

## The checks

`tools/lab/compare.py <build dir>` sends XG the requests of `compare.txt` and compares the status, the headers
and the body with the recorded ones. A request in quotes after the folder runs only that one.

`tools/lab/check-start.sh <build dir>` starts XG, stops it and starts it again: it must be
connected, know the packets of the bots, and still have the same ones after the restart.

`tools/lab/check-settings.py <build dir> [<other build dir>]` starts XG itself, without the
fake network: a new folder, an `xg.config` changed by hand or broken, right and wrong
environment variables, a second XG on the same folder, a store it can't open, root, a port
in use. It compares the files, their permissions, the log lines and the exit code. With another
build, an older one, both take turns on one folder, and `xg.config` must stay the same byte for byte.
`--record` writes `settings/expected.config` again.

`tools/lab/check-web.py <build dir> [<other build dir>]` asks the web server of XG itself
about 500 times over HTTP: login, cookies, lockout, reset of the password, proxies, Allowed
Hosts, Basic, the files of the interface, the URL base, addresses and limits. Each request
says what it must get, and the answers and log lines must be the recorded ones.
The names of checks after the folder run only these: `check-web.py /tmp/xg tickets`.

`tools/lab/check-store.py <build dir> [<other build dir>]` checks `xgobjects.sqlite`. The store
has long names in many scripts, dates at the limits, missing values and 20,000 packets. In each
turn XG meets a new bot, then it is stopped or killed: the store must have the new packets, and
nothing else may change. It also opens stores that are read-only, damaged, older or newer. With
another build, an older one, both take turns on one store.

`tools/lab/check-irc.py <build dir>` puts XG on 16 fake networks at once: connections that end,
nicks in use, NickServ, channels it is kept out of, odd marks before nicks, certificates, servers
and channels switched while it runs, bots that queue, refuse and cut. Every line XG sends, its time, the log and who is where must
be as in `irc.txt`. Another XG meets a hostile server. It takes 50 seconds; `--long` also
waits for what comes after minutes. `--record` writes `irc.txt` again.

`tools/lab/check-newznab.py <build dir>` searches a store of 20,000 packets, about 3,900 times,
through Newznab and `/api/v1`: every answer must be the recorded one. The names are in many
scripts, with accents in both forms, one-letter words or only signs. It takes about a minute.

`tools/lab/check-servers.py <build dir>` adds servers and channels while XG runs, by hand and from the list of
networks.

`tools/lab/check-networks.py <build dir>` has a fake xdcc.eu page with thousands
of generated and broken rows, errors, a redirect and a slow answer, and a bot that lists some
hundred odd lines in its channel. The log lines about xdcc.eu, the packets and `showcase.json` must
be the recorded ones. It also gets pages that never end. It takes about
two minutes.

`tools/lab/check-backup.py <build dir> [<other build dir>]` checks backups, restores and log files.
It restores the backup of an older version (`old/`), and with another build, an older one, each restores
that of the other. Hostile and broken zips must change nothing. XG is also killed in the middle of a backup, of a restore and of a log rotation, and gets
a full disk: a small tmpfs, which needs root or `sudo`.

`tools/lab/check-api.py <build dir>` asks for every list of `/api/v1`, with each
page, sorting, filter and mistake, on a store with names in many scripts, missing values, dates at
the limits and thousands of packets. It also asks for the settings, and connects to the messages hub
over WebSocket and long polling while an IRC server of its own lets bots come and go. The answers
and the messages must be the recorded ones. The names of checks after the folder run only these.

`tools/lab/check-writes.py <build dir>` sends every request that changes something,
right and wrong ones: networks, channels, packets, files, history, saved searches, API keys, settings,
file handlers, connections, tasks, backups, restores and log files. A webhook on this host gets what XG sends. It also asks for many changes
at once, cuts requests in the middle, and fills the disk of `xg.config` (as root). The
answers, the hub's messages, the store and the settings at the end must be the recorded ones. The names of
checks after the folder run only these.

`tools/lab/check.sh <build dir>` runs the whole Prowlarr/Sonarr path (search,
NZB, addfile, download, history) against a good, a flaky, a refusing, a mute, a
passive and a silent bot and fails unless the downloads complete, the refusing
and the silent bot fail cleanly and a second grab of the same release completes
quickly under a new name.

`tools/lab/torture.py <build dir>` (about three minutes) grabs 27 releases at once
from 17 bots (slow, flaky, dropping, late, passive, silent, broken offers,
awkward and hostile file names) while other clients hammer the API, kills XG and
then the IRC network in the middle of transfers, and sends garbage to both APIs.
Every file must end up byte-identical, every job completed or failed, and XG must
survive all of it.

After each part it prints XG's memory and CPU.

`tools/lab/soak.py <build dir> <hours> [<folder>]` is the long run: downloads that end well and
badly, bots that come and go, dropped connections, searches, logins, hub connections and backups,
all the time. Once a minute it writes memory, open files, threads, the size of the store and the
errors to `numbers.csv` in the folder. It fails when a job gets stuck or ends in the wrong way,
when a request fails, or when a number only grows. It starts XG itself, so not as root. For the
memory of the image, build with musl, as the image does:

```bash
CARGO_BUILD_TARGET=x86_64-unknown-linux-musl tools/lab/build.sh HEAD /tmp/xg-musl
tools/lab/soak.py /tmp/xg-musl 3 /tmp/xg-soak
```

`tools/lab/check-search.sh <build dir>` searches through the Newznab API on a
network whose bots only answer `xdcc search`: one bot of a group is asked once,
never by the RSS feed, and the found episode downloads.

`tools/lab/check-index.sh <build dir>` does the same with the search on a fake
xdcc.eu page: one request for the title and the season, only the network's bots
that are in the channel, sizes included, no subtitles, and no bot gets a question.
A film a showcase lists is looked for there when it is grabbed, not before.

`tools/lab/check-showcase.sh <build dir>` has a bot list releases in the channel
(`"showcases"` in `scenarios/showcase.json`): the RSS feeds have its episodes as TV
and its film as Movies, no magazine, nothing old and nothing of another nick, and
ask no bot; a grab asks one bot once and gives the NZB of its packet, which
downloads, or HTTP 404, and then the item is hidden; a restart keeps all of it.

`tools/lab/check-drop.sh <build dir>` has the IRC server drop XG's connection,
first by closing it 10 seconds after the join, then by resetting it in the
middle of a DCC transfer (`scenarios/drop.json`). It fails unless XG logs each
drop, connects again and joins the channel, indexes what a bot announces only
after the first drop, and finishes the transfer byte-identical.

`tools/lab/check-resume.sh <build dir>` breaks transfers midway, within one bot,
across two bots offering the same file and with a passive bot, and fails unless
XG resumes and the finished files are complete and byte-identical.

`tools/lab/check-downloads.py <build dir> [<test>...]` kills XG while it downloads, moves and copies
to another disk, and fills both folders: at the end each file must be there once, byte for byte, with
nothing left over. Also downloads that do not fit on the disk; file handlers on files with hostile names; `passive`, 30 passive transfers on five ports
with strangers that connect to them all the time; `many`, 20 files at once. The last two print the
time and the memory. It mounts small disks, as root or with `sudo`.

`tools/lab/check-duplicate.sh <build dir>` grabs the same file from two bots
(`scenarios/duplicate.json`). While the first bot sends it, the second grab gets
the first job, or a job of its own in another category, and the second bot is not
asked. When the first bot fails, the second one is asked and the same job completes.

`tools/lab/check-free-bot.sh <build dir>` grabs files whose bot is busy, queues XG or
breaks the transfer (`scenarios/free-bot.json`). The job goes to a free bot with the same
file, never to both at once, and the history names that bot. A download started by hand stays.

`tools/lab/check-jobs.py <build dir> [<test>...]` follows the jobs of the \*arr apps. It sends what
Sonarr, Radarr and Lidarr send, from the test of the client to the removal after the import, then uploads
and forms that nobody should send: the answers must be the recorded ones. XG is killed at every stage of a
job, which must still complete. `many` prints the memory and the time with 1,000 jobs. `space` fills a small
disk, so it needs root or sudo: a job waits until there is space, and one whose file never fits fails.
In `interface` the user changes the Category Folders, stops a download and removes a channel while jobs run.

`tools/lab/check-compat.sh <build dir>` pins what the Newznab and SABnzbd APIs
answer Prowlarr, Sonarr and Radarr. On a network of its own (`scenarios/compat.json`: a
bot that sends, one that never answers, every packet announced once) it asks
for the caps, the RSS feeds, searches, pages, NZBs and errors, then adds, lists,
retries and deletes jobs (one completed, one failed, two queued). The status,
the headers a client reads (Content-Type, Content-Disposition, Content-Encoding,
Location, Retry-After, Set-Cookie) and the body of every answer must be the
same, byte for byte, as in `compat/<api>/<name>.txt`. Only what differs from run
to run is replaced: packet GUIDs by `{packet:BOT#PACK}`, job ids by `{job:N}` in
the order they first appear, the API key by `{apikey}`, the state folder by
`{state}`, publish dates by `{date}`, the finish and download times of the
history by `{unixtime}` and `{seconds}`. A difference is printed as a unified
diff and fails the check. Every run keeps its answers, the raw responses and
the logs in `$XG_COMPAT_OUT` (a temporary folder by default); the workflow Rust
uploads them as the `compat-answers` artifact when the check fails.

When a change is meant to change an answer, record them again, read the diff and
commit the new files with the change:

```bash
# writes tools/lab/compat/
tools/lab/check-compat.sh --record /tmp/xg
# or from the failed run of the branch
gh run download <run id> -R xdccgetarr/xdccgetarr -n compat-answers -D /tmp/compat-answers
rm -r tools/lab/compat && cp -r /tmp/compat-answers/answers tools/lab/compat
git diff tools/lab/compat
```

The lab API key is `0b1f5e2a-6c3d-4e7f-9a8b-1c2d3e4f5a6b` (override with
`XG_LAB_API_KEY`), so the Newznab and SABnzbd APIs can be driven with curl
exactly like Prowlarr, Sonarr and Radarr do.

`tools/lab/check-image.py <image>` starts the image as the compose file of the README does, which needs
Docker only: its settings, the programs in it, the health check, the page, the owner and the modes of the
files, the time zones of `TZ`, the stop, the folder of an older version, and 100,000 packets with 384 MB
of memory.

`tools/lab/check-music.sh <build dir>` searches and downloads as Lidarr does
(`scenarios/music.json`: an album in an archive, a song, a music video and an
episode): the caps have audio-search and Audio (3000); `t=music`, as the RSS feed
and with the artist and the album, and `t=search` in 3000 return the album and
the song as Audio, never the video, and a TV search no song; `get_config` has the
category `music`; the album added in `music` completes in a folder of its own,
which the history gives as its storage, the episode added in `tv` stays a file,
and deleting the album's job with its files deletes the folder.

`tools/lab/check-upgrade.sh <build dir>` starts XG on what older versions left: with only 3.3's
`xgobjects.db4o` it stops with a FATAL that names 3.4, on the data of 3.4 and of 4.0 (`old/`) it starts and gives
the recorded answers, and what it changed stays after a restart.

Files:

- `fakeirc.py` – IRC server and iroffer-like bots; see the header for bot modes
- `scenarios/*.json` – bot setups
- `build.sh`, `run.sh`, `stop.sh` – build XG, start it with the fake network, stop both. `rust/src/lab.rs` starts XG
  and seeds the lab server and API key
- `checks.py` – all checks; `check*`, `compare.py` – one each; `torture.py`, `soak.py` – the long runs
- `compare.txt`, `recorded.py`, `recorded/` – the requests of `compare.py`, and the recorded answers
- `irc.txt` – what XG sends and logs in `check-irc.py`
- `old/` – the data of XG 3.4 and a backup of XG 4.0, with addresses and names of the lab only
- `settings/` – an `xg.config` changed by hand, and what XG makes of it
- `compat/` – the answers `check-compat.sh` expects
