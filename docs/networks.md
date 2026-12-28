# Networks

In the web page, open Networks › Add Server:

- **A network of the list:** untick the channels you don't want, then Save. XG joins and can search it at once.
- **Generic,** for any other network: its server, its channels, and the search engine that knows it, if any. You can change all of this later.

To add or remove a channel, open the server. It also offers the channels of its network that you don't have. A server you delete doesn't come back.

A new version of XG can correct the address or the search of a network in the list: yours follows. Your channels stay as they are.

XG uses the nick and the NickServ password of its settings on every network, so only add networks you trust.

## Search engines

A search engine is a website that knows what the bots have. XG can use two, one for each network:

| Site | Its networks |
| --- | --- |
| xdcc.eu | [its list](https://www.xdcc.eu/networks.php) |
| xdcc-search.com | [its list](https://xdcc-search.com/networks) |

For Generic, write the server as the site does, or XG finds nothing. If a search finds nothing, the log says where the site has your channels: `xdcc-search.com has channels of the same name on irc.example.net`.

**Season** says how file names write a season: `{season}x` for `3x01`, `s{season:2}e` for `S03E01`. Set it, or a long series may not fit in one answer.

Only packets of bots that are in the channel now are returned. XG sends at most 300 requests a day to each site, and none twice in 6 hours. When XG can't read the page of a site, the log and System › Status say so. If this stays, look for a new version of XG.

## A network file

You only need a file to [ask the bots](#search-by-asking-the-bots) of a network, or for your own [showcases](showcases.md). Put it in `/config/.config/XG/networks/<name>.json` and restart XG.

- At every start XG adds the server and the channels that are missing. One you disabled stays disabled, but one you deleted comes back.
- A file wins over a network of the list with the same `id` or `host`.
- If you change `host`, XG removes the old server, with its channels and packets.
- If the file has a mistake, XG doesn't use it, and the log says why: look for `network definition`.

```json
{
  "id": "example",
  "name": "Example",
  "server": { "host": "irc.example.net", "port": 6667 },
  "channels": [ "#example" ],
  "season": "{season}x",
  "xdccEu": {}
}
```

### Search by asking the bots

For networks that no search engine knows. XG sends `xdcc search <title>` to one bot of each group.

```json
{
  "id": "example",
  "server": { "host": "irc.example.net", "port": 6667 },
  "channels": [ "#example" ],
  "season": "{season}x",
  "search": { "noResult": "nothing found" },
  "botGroups": [
    { "name": "series", "nick": "^Example\\|Series\\|\\d+$", "categories": [ "tv" ] }
  ]
}
```

The limits are low, so that the network doesn't take XG for a flood: one message a minute, 100 a day. Raise them with care.

## Fields

A *regular expression* is a search pattern: `^Example` means "starts with Example".

| Field | Default | Meaning |
| --- | --- | --- |
| `id` | required | small letters, digits, `-` and `_` |
| `name` | | for you |
| `enabled` | `true` | `false`: XG ignores the file |
| `server.host` | required | |
| `server.port` | `6667` | 6697 uses TLS |
| `channels` | required | joined at start; each starts with `#`: one channel each, without commas or spaces |
| `season` | none | how names write a season: `{season}x` for `3x01`, `s{season:2}e` for `S03E01`. Set it, or a long series may not fit in one answer |
| `xdccEu` | none | `{}` to search on xdcc.eu; not together with `xdccSearchCom` or `search` |
| `xdccSearchCom` | none | `{}` to search on xdcc-search.com; not together with `xdccEu` or `search` |
| `search` | none | asks the bots; needs at least one bot group |
| `showcases` | none | see [Showcases](showcases.md) |
| `botGroups[].name` | required | a name of your own, different for each group |
| `botGroups[].nick` | required | regular expression for bots with the same files; one of them is asked |
| `botGroups[].categories` | required | `tv`, `movies`, `music`: which searches ask this group |
| `search.command` | `xdcc search {query}` | the message to the bot |
| `search.separator` | space | between the words of the title |
| `search.result` | iroffer-dinoex | regular expression of a result line, with the groups `id` and `name` |
| `search.noResult` | none | regular expression of the "nothing found" line |
| `search.warmupSeconds` | `120` | no search this soon after joining |
| `search.minIntervalSeconds` | `60` | between two messages |
| `search.jitterSeconds` | `30` | up to this much more, at random |
| `search.maxPerDay` | `100` | messages in 24 hours |
| `search.queueLimit` | `5` | searches that may wait |
| `search.cacheHours` | `6` | the same search isn't sent again for this long |
| `search.replySeconds` | `30` | a bot silent this long is replaced by another |
| `search.quietSeconds` | `15` | the answer ends when the bot is silent this long |
| `search.maxSeconds` | `120` | the answer ends after this long |

## TLS

XG refuses a server whose certificate isn't valid. For a network with a certificate of its own, use its plain port, or lower [Certificate Validation](security.md#certificates).
