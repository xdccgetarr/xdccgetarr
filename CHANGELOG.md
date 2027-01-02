# Changelog

What changed for users. How to upgrade is in [docs/upgrading.md](docs/upgrading.md).

## 4.3.1

**Changed**
- The Search page shows which files are in the download queue and which you have already downloaded, as XG's queue and history know them.

**Fixed**
- An old search result no longer downloads another file that the bot offers under the same number by now.
- On a phone, the label Notification Triggers of a connection is no longer drawn over its checkboxes.
- A file that two bots have no longer comes twice when the first bot sends it under another name.
- The history gets no failed entry when a bot renames a packet while another bot sends the same file.
- Settings › Downloads: with a Ports File, the help of Ports says that it is not used.
- On a touch screen, a tap on an icon, a date or a label shows the text that a mouse shows when it rests there.
- On a phone, the buttons of Unsaved Changes and Restore Backup are no longer squeezed.
- On a touch screen, the Search page says under a file why its download was refused.
- When an IRC server closes the connection before it lets XG in, XG waits longer after each try, from 15 seconds to 10 minutes. It asked again every few seconds.
- The Networks page and the log say why a server closed the connection, and a server shows as connected only once it has let XG in.
- The Channels page says under the name of a channel why XG is not in it, on every screen.

## 4.3.0

**Changed**
- Search in the menu opens your last search with its results; the X in the box clears it.

## 4.2.0

**New**
- The results on the Search page can be filtered by type: movies, TV, music, audiobooks, ebooks, other.

**Changed**
- The example `docker-compose.yml` runs XG as `1000:1000`: keep your own `user` line, or give your folders to `1000:1000`.

## 4.1.3

**Changed**
- Fewer writes to the disk when bots repeat their packets.
- The search of the Search page is faster.

**Fixed**
- A channel whose name starts with `##` keeps both signs when you add it with its server.
- `XG_CATEGORY_FOLDERS` and `XG_JOB_FOLDER_CATEGORIES` also take one category per line.
- The web page refuses addresses such as `192.168.001.0` at once.

## 4.1.2

**Removed**
- The live-update hub at `/signalr/messages`. XG's pages never used it. A program of your own that did can read the [web API](docs/api.md) instead.

## 4.1.1.0

**Changed**
- System › Stats: Average Speed is the average while XG downloads, not over the whole time.
- System › Stats: the samples are kept for a year.
- Smaller limits and fixes for the login, the connections and the showcases.

**Fixed**
- With Folder for Every Category, when an app removes the last download of a category with its files, the download's own folder is deleted too.

## 4.1.0.0

Before you update, read [From 4.0](docs/upgrading.md#from-40).

**New**
- Networks › Add Server has a list of networks, and Generic for any other: channels and search engine are set there, without a file or a restart. See [Networks](docs/networks.md).
- Search on xdcc-search.com, for more networks: see [Networks](docs/networks.md#search-engines).
- When XG can't read the page of a search engine, the log and System › Status say so.

**Changed**
- XG is a new program with the same web page, data and APIs. It needs far less memory: about 40 MB with 100,000 packets.
- A restore that you prepared in the old version must be finished before the update.
- After a restore, everybody has to log in again.
- Changing the login settings asks for the password.
- With more than about 130,000 packets, XG drops those nobody asked for, first those of bots that left.
- When `xg.config` can't be read, the web page stays off, and the log says why.
- `xg.config`, the backups and the logs can only be read by XG's user.
- The Speed Limit has to be set again.
- A few rare forms of regular expressions no longer work in file handlers. The log names the handler.
- `log4net.xml`, `HTTP_PROXY` and `HTTPS_PROXY` are no longer used.

**Fixed**
- A file is moved to the Download Folder only when all of it is there, also to another disk. A full disk makes it wait instead of fail.
- A download goes on after XG was killed at any moment, also at its end.
- Two files with the same size and nearly the same name no longer mix.
- On the Search page, a packet is shown as Offline only when its bot is not in the channel.
- A release that Radarr or Sonarr blocklisted is no longer grabbed again when its bot leaves and comes back.
- The Networks page and the page of a server show the state of servers and channels as it changes, without a reload.

## 4.0.0.0

**New**
- A new web page, for computers and phones, with the look of Sonarr.
- Music with Lidarr.
- Showcases: a network's list of new releases in the RSS feed of the *arr apps.
- Search on xdcc.eu, or by asking the bots, for networks that announce nothing.
- Settings for downloads: category folders, minimum free space and passive DCC.
- Discord messages and webhooks.
- Backups, by hand and every week, with restore.
- A history of every finished and failed download, by hand or by an app, with its bot, duration and reason.
- Downloads of the *arr apps go to a free bot with the same file when theirs is busy or slow.
- Pages for tasks, events, log files and statistics.
- Settings for dates, time zone, theme and colours.
- Username, Remember Me, lockout after wrong passwords, and reset of a lost password.
- Settings for reverse proxies: trusted networks, allowed hosts, URL base.
- Certificate validation for IRC, xdcc.eu and webhooks.

**Changed**
- The password is stored as a hash only.
- Each release in the RSS feed is labelled by its name: only episodes for Sonarr, only films for Radarr.
- A file handler stops at the first command that fails.
- `docker-compose.yml` uses the ready-made image, and mounts the downloads at `/downloads`.
- The container's log (`docker logs`) shows what XG does, not only fatal errors. An empty or broken `log4net.xml` no longer silences it.
- Shorter README, with the details in `docs/`.

**Fixed**
- The instructions for a first start failed on an empty folder.
- A network with an address that doesn't answer connects within seconds instead of minutes.
- The columns of the queue and of a channel's bots no longer jump while the speed changes.
- A file grabbed from two bots no longer fails the second grab, which made the *arr app block the release. The second bot is asked only if the first one fails.
- Removing a running download, or stopping XG during one, no longer logs a FATAL error with a stack trace.

**Removed**
- The old web page and its API.
- The Elasticsearch, Jabber and Import plugins, and the Windows installer.

## 3.5.0.0

- No longer reads the data of XG 3.3: go through 3.4 first.

## 3.4.0.0

- Keeps its data in SQLite, and imports that of XG 3.3 once.

## 3.3.3.x (xdcc-grabscher, by CaptainEpix)

- Works with Prowlarr, Sonarr and Radarr.
- Passive DCC.
- A folder for each category.
- Downloads resume, also from another bot, and never overwrite a finished file.
- IRC with TLS, and a working NickServ login.
- Much less memory with large packet lists.
- A Docker image.

## 3.3.0.0 and earlier

XG (XDCC Grabscher), by Lars Formella.
