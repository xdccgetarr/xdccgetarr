<img src="ui/public/favicon.svg" alt="XDCCGetarr logo" width="96" align="right">

# XDCCGetarr

XDCCGetarr (XG for short) downloads files from XDCC bots on IRC; each file a bot offers is a *packet*. You search and download from its web page, or let Prowlarr, Sonarr, Radarr and Lidarr do it: to them, XG is an indexer and a download client.

![The search page of XDCCGetarr](docs/images/search.png)

## Quick start

You need Docker. The image runs on amd64 and arm64.

1. In an empty folder, save this as `docker-compose.yml`, with your own values for:

   - `user`: your user and group. The command `id` shows both numbers. XG doesn't run as root.
   - `TZ`: your time zone, such as `America/New_York`.

   ```yaml
   services:
     xg:
       image: ghcr.io/xdccgetarr/xdccgetarr:latest
       container_name: xdccgetarr
       restart: unless-stopped
       user: "1000:1000"
       logging:
         driver: json-file
         options: { max-size: "10m", max-file: "3" }
       ports:
         - "5556:5556"
       environment:
         TZ: Etc/UTC
       volumes:
         - ./config:/config
         - ./downloads:/downloads
   ```

2. Create the two folders, give them to the same user, and start XG. In `chown`, write the numbers you put in `user`.

   ```bash
   mkdir -p config downloads
   sudo chown -R 1000:1000 config downloads
   docker compose up -d
   ```

3. Open `http://YOUR-SERVER:5556` and log in as `xdccgetarr` with the password `xgisgreat`. XG asks for a password of your own at once.

4. Set these before you add a network:

   | Where | Setting | Value |
   | --- | --- | --- |
   | Settings › Downloads | Download Folder | `/downloads` |
   | Settings › General › IRC | Nick | your nick, the same on every network |
   | Settings › General › IRC | NickServ Password | only if your nick is registered on the network |

5. Open **Networks › Add Server**, pick a network and press **Save**: its channels are already ticked. For a network that is not in the list, pick **Generic** and write its server and channels. After a few minutes the packets its bots announce are in **Search**. Click the arrow of one to download it. If none appear, the network may [only answer searches](#add-a-network-that-only-answers-searches).

   To leave a word out of a search, put `-` in front of it: `matrix -720p`. In the list that shows while you type, `**` stands for a number of two digits: `show s01e**` finds all episodes of season 1. **Type** shows only movies, TV, music, audiobooks, ebooks or other files.

## Connect the *arr apps

First create a key in **Settings › API Keys** and tick **Enable**: new keys start disabled.

**Prowlarr:** Indexers › Add Indexer › *Generic Newznab*

| Setting | Value |
| --- | --- |
| URL | `http://YOUR-SERVER:5556/newznab` |
| API Path (advanced) | `/api` |
| API Key | the key from XG |
| Sync Profile | *Standard* |

Use an address that Sonarr, Radarr and Lidarr can reach too, not `localhost`: they fetch the result from XG themselves. The test needs at least one bot online.

**Sonarr, Radarr and Lidarr:** Settings › Download Clients › + › *SABnzbd*

| Setting | Value |
| --- | --- |
| Host, Port | your server, `5556` |
| URL Base (advanced) | `/sabnzbd` |
| API Key | the key from XG |
| Username, Password | empty |
| Category | Sonarr `tv`, Radarr `movies`, Lidarr `music` |

Click *Show Advanced* if you don't see a field marked *advanced*.

**Folders:** mount the same downloads folder as `/downloads` in these containers too. If the path differs there, add a Remote Path Mapping in the app.

If you also use a real Usenet client, or want music, read [Sonarr and Radarr](docs/arr-apps.md) and [Lidarr](docs/lidarr.md).

## Add a network that only answers searches

On many networks the bots announce nothing: you have to search. In Networks › Add Server, pick a network of the list, or **Generic** for any other, and choose the search engine that covers it, such as [xdcc.eu](https://www.xdcc.eu/networks.php). XG then looks up every search from the *arr apps there. On XG's own Search page, type a title and press **Search**.

If no search engine knows the network, XG can ask its bots.

More in [Networks](docs/networks.md). To put a network's list of new releases in the RSS feed, see [Showcases](docs/showcases.md).

## Before you rely on it

- **Use a VPN.** On IRC, the network and the bots see your address. Run XG inside a VPN container if you want to hide it.
- **Keep it on your LAN.** Don't open port 5556 to the internet. For access from outside, put a reverse proxy with TLS and a login in front: see [Security](docs/security.md).
- **Back up.** XG makes a backup every 7 days in `config/.config/XG/Backups/`. Copy them to another disk, and keep them private: they hold your API keys and NickServ password. See [Backups](docs/backups.md).

## Common problems

| What you see | What to do |
| --- | --- |
| XG doesn't start, and `docker logs xdccgetarr` says *Permission denied* | The folders don't belong to XG's user. Repeat the `chown` of step 2, then run `docker compose restart`. |
| *API Key Incorrect* or *Incorrect user credentials* | The key is still disabled. Click it in Settings › API Keys and tick Enable. |
| The indexer test finds nothing | No bot with a matching packet is online. Wait until XG has joined a channel, then test again. |
| The download ends in XG, but the app doesn't import it | The app sees the folder under another path. Mount it at the same path, or add a Remote Path Mapping. |
| Results go to SABnzbd instead of XG, or the reverse | [Tie the indexer to its download client](docs/arr-apps.md#you-also-have-a-usenet-client). |
| *The bot only offers passive DCC transfers* | The bot has to connect to you: forward a few ports. See [Passive DCC](docs/passive-dcc.md). |
| A download stays *queued* | You are in the bot's queue. XG waits; the bot's last message is under Networks. |
| You lost the password | Click *Forgot your password?*, then take the token from `docker logs xdccgetarr`. |

There are [more problems with the *arr apps](docs/arr-apps.md#problems). System › Log Files shows what happened to each download.

## More

| Page | What's in it |
| --- | --- |
| [Sonarr and Radarr](docs/arr-apps.md), [Lidarr](docs/lidarr.md) | paths, categories, how searches and downloads work |
| [Networks](docs/networks.md), [Showcases](docs/showcases.md) | every field of a network file |
| [Downloads](docs/downloads.md), [Passive DCC](docs/passive-dcc.md) | folders, free space, file handlers, ports |
| [Security](docs/security.md), [Backups](docs/backups.md) | login, reverse proxy, restore |
| [Notifications, logs and tasks](docs/system.md) | Discord, webhooks, log files, jobs |
| [Environment variables](docs/environment.md), [Web API](docs/api.md) | reference |
| [Upgrading](docs/upgrading.md), [Changelog](CHANGELOG.md) | what's new, older versions |
| [Building from source](docs/building.md) | without the ready-made image |

## Licence and credits

- XDCCGetarr is free software under the [GNU GPL, version 3 or later](LICENSE).
- It is a fork of XG (XDCC Grabscher) (GPL-2.0-or-later) and of xdcc-grabscher. The web page uses code from [Sonarr](ui/README.md#code-from-sonarr) (GPL-3.0-or-later).
- How it talks to IRC servers follows the library [SmartIrc4net](https://github.com/meebey/SmartIrc4net) (LGPL-2.1-or-later). The copyright notices are in [NOTICE](NOTICE).
