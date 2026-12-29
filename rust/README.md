# The program

XG is one binary: the IRC connections and downloads, the web server with its APIs, and the SQLite store. The web page is in [ui/](../ui/README.md).

- It keeps its data in `$XDG_CONFIG_HOME/XG`, or `$HOME/.config/XG`. To try something, set `HOME` to another folder.
- It connects to the **real IRC servers** in the store. The [Lab](../tools/lab/README.md) has a fake network.
- When it can't read an `xg.config` that is there, it starts without the web server, IRC and downloads, and says why in the log. Repair the file, or delete it to start with new settings.
- It starts without the web server when `Password` is empty or missing and there is another `Password` setting with a value, one that is written in other letters (`<Setting Name="password">`), or a `PasswordSalt` without a `Password` setting. An emptied `<value></value>` alone brings back the default password.
- After a restore it stops: Docker starts it again. It doesn't run as root.

## What is where

| File | What it does |
|---|---|
| `src/main.rs` | the program: signals and exit codes |
| `src/lib.rs` | start, saving, stop |
| `src/settings.rs` | `xg.config`, the data folder |
| `src/environment.rs` | the variables that go over a setting, the old security settings |
| `src/lock.rs` | `xg.lock` |
| `src/log.rs` | the console and the log files: level, rotation, hidden secrets |
| `src/scheduler.rs` | when the jobs run, the tasks and commands of `/api/v1` |
| `src/jobs.rs` | the jobs for offline bots, statistics and backups |
| `src/backups.rs` | makes, lists and restores backups |
| `src/stats.rs` | the samples of the page Stats |
| `src/health.rs` | the checks of System › Status, also for the connections |
| `src/system.rs` | the routes of these: tasks, backups, restores, log files |
| `src/model.rs` | the objects in memory, the dates of the store |
| `src/names.rs` | what a name says (label, category, episode, date) and the names made from it |
| `src/words.rs` | the words of a name |
| `src/search.rs` | which packets match, and in which order |
| `src/newznab.rs` | the Newznab API: searches, feeds, NZBs |
| `src/search/keys.rs` | the packets of a release, however its name is written |
| `src/networks.rs`, `src/networks/` | the definitions of networks, from the user's files or shipped with XG: servers and channels, questions to bots, the lines of the showcases; `engines.rs` has what all search engines share, `xdcc_eu.rs` and `xdcc_search_com.rs` only their request and their page |
| `src/showcases.rs` | what the showcases listed, `showcase.json`, and the packet of a grab |
| `src/channel_text.rs` | `XG_CHANNEL_TEXT` |
| `src/parsers.rs` | what the bots say: packets, slots, queue, refusals |
| `src/store.rs` | loads and saves everything; the download history and the statistics |
| `src/schema.sql`, `src/history.sql`, `src/network.sql` | the tables |
| `src/irc.rs` | the connections: TLS, reconnects, waits, sending; servers and channels switched while XG runs |
| `src/irc/client.rs` | what each line of a server changes, and what XG answers; NickServ; asking bots for their lists |
| `src/irc/requests.rs` | which bot is asked for which packet and when; DCC offers |
| `src/downloads/offer.rs`, `transfer.rs`, `finish.rs` | what an offer says; one transfer; the move of a finished file |
| `src/downloads/passive.rs` | passive DCC: XG's ports, its public address, who may connect |
| `src/downloads/handlers.rs` | the user's commands for finished files |
| `src/space.rs` | Minimum Free Space: when XG pauses, which offers fit, which wait |
| `src/tls.rs` | which certificates are taken |
| `src/server.rs` | the web server: addresses, limits, headers, routes, the files of the interface |
| `src/policy.rs` | who needs a login: proxies, local addresses, Allowed Hosts |
| `src/body.rs` | the JSON body of a request and what is wrong with it |
| `src/write.rs` | what `/api/v1` changes: networks, channels, packets, files, history, saved searches, API keys |
| `src/change.rs` | the settings and the file handlers of `/api/v1`: checks, what must be confirmed, saving |
| `src/connections.rs` | the page Connect: Discord and webhooks, with their secrets masked |
| `src/connect.rs` | what is sent to Discord and webhooks; Discord shows names and texts as they are, without markdown |
| `src/events.rs` | the page Events |
| `src/login.rs` | username and password, cookies, lockout, reset of the password |
| `src/web.rs` | the lists of `/api/v1`: servers, channels, bots, packets, files, history |
| `src/downloads.rs` | which downloads run, what follows when one ends, the start after a stop |
| `src/sabnzbd.rs`, `src/sabnzbd/form.rs` | the SABnzbd API; the forms that the \*arr apps send |
| `src/arr_jobs.rs` | the jobs of the \*arr apps: which bot each waits for, how it ends |
| `src/arr_jobs/file.rs`, `folders.rs` | `arr-jobs.json`; where the file of a job goes, and what of it may be deleted |
| `src/config.rs` | the settings, the status and the free space of `/api/v1` |
| `src/hub.rs` | the messages hub over WebSocket and long polling, how often each object is sent |
| `src/lab.rs` | the start for `tools/lab` |

## Build and test

```bash
cd rust && cargo test && cargo build --release
HOME=/tmp/xg-try target/release/xg
```

`tests/names.jsonl` holds a long list of names and what XG makes of each, and `tests/messages.jsonl` the same for the messages of bots. To add one, write a line with only `{"name":"..."}` or `{"text":"..."}`. Then record, and read the diff:

```bash
XG_RECORD=1 cargo test recorded
git diff tests
```

Once a week the workflow `Search engines` searches the real sites. By hand:

```bash
cargo test on_the_real_site -- --ignored --nocapture
```

The [Lab](../tools/lab/README.md) runs XG against a fake IRC network:

```bash
tools/lab/build.sh HEAD /tmp/xg
tools/lab/checks.py /tmp/xg
```

The image, for amd64 or arm64:

```bash
docker build -t xg .
tools/lab/check-image.py xg
```

The version is in `src/store.rs`, `Cargo.toml` and `.github/workflows/publish.yml`. A push to `main` publishes the image, unless it changes only text (`*.md`, `docs/`).

`lab/measure.py` measures the memory of an image, on a store and under load. With `--crowd 500` it also joins 20 channels with 500 users in each:

```bash
tools/lab/check-image.py --store 100000 store.sqlite
sudo rust/lab/measure.py xg store.sqlite
```
