# mswarm

A fast terminal torrent client, in Rust. The engine is [librqbit](https://github.com/ikatson/rqbit), the dashboard is ratatui.

- Add a magnet link, a `.torrent` file or a URL; pasting a magnet link into the dashboard adds it.
- Built-in search (`/` or `--search`) over torrents-csv.com, plus any JSON index you add in the settings.
- `--plain` prints one status line per second, for scripts and pipes.

```
cargo install --path .
mswarm --help
```

## Settings

`settings.json` in the data folder (`~/Library/Application Support/dc++/` on macOS, `~/.local/share/dc++/` on Linux) adds search indexes. Any address that answers with JSON works:

```json
{
  "indexes": [
    {
      "name": "mine",
      "url": "https://example.org/search?q={query}",
      "items": "results",
      "title": "{name}",
      "hash": "info_hash",
      "size": "size",
      "seeders": "seeders",
      "leechers": "leechers"
    }
  ]
}
```

- `url`: one address or a list; `{query}` is replaced with the search text.
- `items`: dotted path to the array of rows. Leave it out when the answer itself is the array.
- `each`: an array inside each row, when one row lists several torrents. Fields are read from the inner entry first, then from the row.
- `title`: text with `{field}` placeholders. `hash`, `size`, `seeders`, `leechers` are field names; numbers may arrive as numbers or as text.

Formerly named dc++. The data folder and the `.dcpp` marker file keep the old name, so earlier sessions still load.
