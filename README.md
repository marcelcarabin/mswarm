# mswarm

A fast terminal torrent client, in Rust. The engine is [librqbit](https://github.com/ikatson/rqbit), the dashboard is ratatui.

- Add a magnet link, a `.torrent` file or a URL; pasting a magnet link into the dashboard adds it.
- Built-in search (`/` or `--search`) over torrents-csv.com, plus any JSON index you add in the settings.
- `--plain` prints one status line per second, for scripts and pipes.

## Requirements

- A Rust toolchain that supports edition 2024 (Rust 1.85 or newer), from <https://rustup.rs>.
- macOS or Linux. The `o` and `f` keys use `open` on macOS and `xdg-open` elsewhere.

## Install

```
cargo install --path .
mswarm --help
```

## Keys

| Key | Action |
| --- | --- |
| `a` | Add a magnet link, `.torrent` path or URL (pasting a magnet link also adds it) |
| `/` or `s` | Search torrents; `enter` downloads the selected result |
| `p` or space | Pause or resume the selected torrent |
| `d` | Remove the torrent, keep the files (asks for `y` to confirm) |
| `D` | Remove the torrent and delete its files (asks for `y` to confirm) |
| `o` or `enter` | Open the downloaded file |
| `f` | Open the torrent's folder, or the download folder |
| `j` / `k` or arrows | Move |
| `q` or `esc` | Quit |

In search results: `s` sorts by seeders or by quality, `/` starts a new search, `j` / `k` or arrows move, `esc` or `q` returns to the list.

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

## License

MIT. See `LICENSE`.
