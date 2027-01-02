# Web API

XG has three APIs, all on port 5556:

| Path | For | Login |
| --- | --- | --- |
| `/newznab/api` | Prowlarr, Lidarr | API key |
| `/sabnzbd/api` | Sonarr, Radarr, Lidarr, Prowlarr | API key |
| `/api/v1` | the web page | the login of the page |

The rest of this page is about `/api/v1`; the routes below start with it. It is made for the web page and can change with it. The fields of every answer are in [types.ts](../ui/src/Api/types.ts).

## Basics

- Send the header `X-Requested-With` with any value. Without it the answer is 403.
- Log in with `POST /api/v1/login` and `{"username", "password", "rememberMe"}`, and send the cookie it sets with every request. API keys don't work here.
- Dates are ISO 8601 in UTC, sizes are bytes.
- An error has an HTTP status and `{"message": "..."}`: 400 for a wrong value, 401 without a login, 404 for something unknown.
- A list with `page` and `pageSize` (500 at most) answers `{page, pageSize, sortKey, sortDirection, totalRecords, records}`.
- Routes marked **P** also need the web password. A missing or wrong one is 401 with `"passwordRequired": true`.

```bash
curl -c jar -H 'X-Requested-With: curl' -H 'Content-Type: application/json' \
  -d '{"username":"xdccgetarr","password":"...","rememberMe":false}' http://localhost:5556/api/v1/login
curl -b jar -H 'X-Requested-With: curl' http://localhost:5556/api/v1/system/status
```

## Login

| Route | What it does |
| --- | --- |
| `GET /auth` | whether you are logged in, and need to be; no header or login needed |
| `POST /login`, `POST /logout` | |
| `PUT /password` | `{currentPassword, newPassword, username}` |
| `POST /reset-password/request` | writes a token to the console, for `docker logs` |
| `POST /reset-password` | `{token, username, password, passwordConfirmation}` |

## Networks and packets

| Route | What it does |
| --- | --- |
| `GET`, `POST /servers`; `PUT`, `DELETE /servers/{guid}` | `{definition, channels}` to add a network of the list, `{name, port, channels, engine, season}` for any other; `{enabled}` or `{name, port, engine, season}` to change. `connected` is true once the server has let XG in; `errorCode` is why it closed the last connection, in its own words (200 characters at most), else `null` |
| `GET /channels?server=`, `POST /channels`; `PUT`, `DELETE /channels/{guid}` | `{serverGuid, name, messageAfterConnect}` to add |
| `GET /bots?channel=` | the bots of a channel |
| `GET /networks` | the networks XG knows: your [network files](networks.md) in use, and those that come with XG (`file` is `null`) |
| `GET /packets?term=&bot=&size=&offline=&type=&page=&pageSize=&sortKey=&sortDirection=` | search the known packets: `-word` leaves out, `**` stands for a number of two digits, such as 01; `type` is `movies`, `tv`, `music`, `audiobooks`, `ebooks` or `other` |
| `PUT /packets/{guid}` | `{enabled, title}`: start or cancel the download. `title` is optional, see `POST /release` |
| `POST /packets/state` | `{packets: [{guid, title, size}]}`, 100 at most: those that are in the download queue (`queued`), or that the history has as downloaded (`downloaded`, with the date), in both cases also from another bot. The title and the size are those of the list the packet came from |
| `GET /release?term=&season=&ep=` | search as Prowlarr does; it asks the search engines or the bots, and takes up to a minute |
| `POST /release` | `{guid, title}`: download a result. `title` is optional, the one that the list showed: if the bot has given the number to another file since, the answer is an error (409) and nothing is downloaded. Nothing is asked for either when the file is on its way already |
| `GET`, `POST /searches`; `PUT`, `DELETE /searches/{guid}` | saved searches, `{name, size}` |

## Downloads and events

| Route | What it does |
| --- | --- |
| `GET /files`, `DELETE /files/{guid}` | running and unfinished downloads; `DELETE` cancels one |
| `GET`, `DELETE /history?page=&filter=` | every finished and failed download; `filter` is `all`, `completed`, `failed` or `manual`. `DELETE` clears them, not the jobs the *arr apps see |
| `GET`, `DELETE /notifications` | the events; `DELETE` clears them |
| `GET /stats?from=&to=` | the samples of the Stats page, 35 days at most |

## Settings

| Route | What it does |
| --- | --- |
| `GET`, `PUT /config` | the settings, without passwords. A field you leave out stays as it is. A change that weakens the security needs `"confirm": true`. One of `authenticationMethod`, `authenticationRequired` or `trustedNetworks` needs the web password in `password`; without it the answer is a 401 with `"passwordRequired": true` |
| `PUT /config/filehandlers` **P** | `{fileHandlers, password}` |
| `GET`, `POST /apikeys`; `PUT`, `DELETE /apikeys/{id}` | `{name}` to add, `{enabled}` to change |
| `GET /notification`, `GET /notification/schema` | the connections, and their fields |
| `POST /notification`; `PUT`, `DELETE /notification/{id}` **P** | with `password` in the body |
| `POST /notification/test` | sends a test; **P** for a saved connection |

## System

| Route | What it does |
| --- | --- |
| `GET /system/status`, `GET /health`, `GET /diskspace` | version, problems, free space |
| `GET /system/task`, `GET /system/task/{id}` | the tasks |
| `GET /command`, `GET /command/{id}`, `POST /command` | the runs; `{name}` starts a task |
| `GET /log/file`, `GET /log/file/{name}`, `DELETE /log/file` | the log files |
| `GET`, `POST /system/backup`, `DELETE /system/backup/{id}` | the backups; `POST` makes one |
| `GET /system/backup/{id}/file` **P** | the zip; password in the header `X-XG-Password`, percent-encoded |
| `POST /system/backup/restore/{id}` **P** | `{password}`; XG then stops |
| `POST /system/backup/restore/upload` **P** | the zip as the body, password in `X-XG-Password` |
