//! mswarm: a fast terminal torrent client built on the librqbit engine.

use std::{
    collections::VecDeque,
    fs::File,
    io::IsTerminal,
    path::PathBuf,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ConnectionOptions, ListenerMode, ListenerOptions,
    ManagedTorrent, PeerConnectionOptions, Session, SessionOptions, SessionPersistenceConfig,
    TorrentStats, TorrentStatsState, api::TorrentIdOrHash,
};
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::{
        event::{
            self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
            KeyModifiers,
        },
        execute,
    },
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, BorderType, Cell, Clear, Padding, Paragraph, Row, Sparkline, Table, TableState,
    },
};
use tokio::runtime::Runtime;

const HELP: &str = "\
mswarm - fast terminal torrent client

USAGE:
    mswarm [OPTIONS] [MAGNET | FILE.torrent | URL]...

OPTIONS:
    -d, --dir <DIR>     Download folder (default: ~/Downloads/movies)
    -p, --peers <N>     Max peers per torrent (default: 500)
    -s, --search <TEXT> Search for torrents (index: torrents-csv.com;
                        add your own in settings.json, see README)
        --plain         No dashboard: print one status line per second,
                        exit when all torrents finish (default when piped)
        --tidy          Give existing downloads the same shape, then exit
    -h, --help          Show this help

KEYS:
    a  add (or just paste a magnet link)     p / space  pause, resume
    d  remove torrent, keep files            D          remove and delete files
    o / enter  open the downloaded file      q          quit
    f  open the torrent's folder (or the download folder)
    j/k or arrows  move
    /  search torrents, enter downloads the selected result
    s  in search results: sort by seeders or by quality

Torrents are remembered between runs and resume automatically.
A finished download leaves the list and is reduced to its movie files:
one movie becomes title_year.ext, several stay in a title_year folder.";

/// Public trackers added to every torrent, so magnets find peers faster.
const TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.demonii.com:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://exodus.desync.com:6969/announce",
    "udp://explodie.org:6969/announce",
];

struct Args {
    dir: PathBuf,
    peers: usize,
    plain: bool,
    search: Option<String>,
    tidy: bool,
    torrents: Vec<String>,
}

fn parse_args() -> Result<Args> {
    let mut args = Args {
        dir: dirs::download_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join("Downloads")))
            .context("cannot find a download folder, pass --dir")?
            .join("movies"),
        peers: 500,
        plain: !std::io::stdout().is_terminal(),
        search: None,
        tidy: false,
        torrents: Vec::new(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                std::process::exit(0);
            }
            "-d" | "--dir" => args.dir = it.next().context("--dir needs a value")?.into(),
            "-p" | "--peers" => {
                args.peers = it
                    .next()
                    .context("--peers needs a value")?
                    .parse()
                    .context("--peers must be a number")?
            }
            "-s" | "--search" => args.search = Some(it.next().context("--search needs text")?),
            "--plain" => args.plain = true,
            "--tidy" => args.tidy = true,
            s if s.starts_with('-') => bail!("unknown option {s} (see --help)"),
            _ => args.torrents.push(a),
        }
    }
    Ok(args)
}

type Handle = Arc<ManagedTorrent>;

fn add_opts() -> AddTorrentOptions {
    AddTorrentOptions {
        // Required to resume into files that already exist.
        overwrite: true,
        ..Default::default()
    }
}

/// The download folder, set once at startup.
static DOWNLOAD_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Marker file inside a download's folder, holding the info hash of the torrent that owns it.
/// Keeps the name from when the project was called dc++, so existing downloads stay owned.
const OWNER_FILE: &str = ".dcpp";

/// Lowercase words of a name; punctuation separates, apostrophes and accents-as-marks vanish.
fn words(text: &str) -> Vec<String> {
    let text: String = text
        .chars()
        .filter(|c| !matches!(c, '\'' | '’' | '\u{300}'..='\u{36f}'))
        .collect();
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Folder name for a download: "title_year" in snake case, release tags dropped.
/// Without a year, the whole name minus bracketed tags and the media extension.
fn clean_name(name: &str) -> String {
    let all = words(name);
    let is_year =
        |w: &str| w.len() == 4 && w.parse::<u16>().is_ok_and(|y| (1900..=2099).contains(&y));
    // The last year wins: "Blade Runner 2049 (2017)" was released in 2017.
    if let Some(i) = (1..all.len()).rev().find(|&i| is_year(&all[i])) {
        // Keep a season or episode tag ("s01", "s01e02") that follows the year.
        let is_episode = |w: &&String| {
            let rest = w.strip_prefix('s').unwrap_or("");
            let (season, episode) = rest.split_once('e').unwrap_or((rest, "0"));
            !season.is_empty()
                && season.len() <= 2
                && episode.len() <= 3
                && season.chars().chain(episode.chars()).all(|c| c.is_ascii_digit())
        };
        let mut kept = all[..=i].to_vec();
        kept.extend(all[i + 1..].iter().find(is_episode).cloned());
        return kept.join("_");
    }
    let stem = match name.rsplit_once('.') {
        Some((stem, ext)) if MEDIA_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()) => stem,
        _ => name,
    };
    let mut depth = 0usize;
    let mut bare = String::new();
    for c in stem.chars() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            _ if depth == 0 => bare.push(c),
            _ => {}
        }
    }
    let mut kept = words(&bare);
    if kept.is_empty() {
        return all.join("_");
    }
    // No year to stop at: stop at the first release tag instead, and keep
    // the name short, since some torrents carry a whole sentence.
    if let Some(i) = (1..kept.len()).find(|&i| is_release_tag(&kept[i])) {
        kept.truncate(i);
    }
    kept.truncate(MAX_WORDS_WITHOUT_YEAR);
    kept.join("_")
}

/// Longest name, in words, for a download whose title has no year.
const MAX_WORDS_WITHOUT_YEAR: usize = 6;

/// A word that starts the technical part of a release name: "1080p", "x265", "bluray".
fn is_release_tag(word: &str) -> bool {
    let resolution = word
        .strip_suffix('p')
        .is_some_and(|n| (3..=4).contains(&n.len()) && n.chars().all(|c| c.is_ascii_digit()));
    resolution
        || MEDIA_EXTENSIONS.contains(&word)
        || matches!(
            word,
            "4k" | "uhd" | "webrip" | "webdl" | "bluray" | "brrip" | "bdrip" | "dvdrip" | "hdrip"
                | "hdtv" | "remux" | "x264" | "x265" | "h264" | "h265" | "hevc" | "xvid" | "divx"
                | "xxx" | "p2p"
        )
}

async fn add(session: &Arc<Session>, what: &str) -> Result<String> {
    let what = what.trim();
    // Resolve the metadata first: the folder name comes from the torrent's name.
    let listed = session
        .add_torrent(
            AddTorrent::from_cli_argument(what)?,
            Some(AddTorrentOptions {
                list_only: true,
                ..add_opts()
            }),
        )
        .await?;
    let AddTorrentResponse::ListOnly(listed) = listed else {
        bail!("torrent was not added");
    };
    let hash = listed.info_hash.as_string();
    let name = listed
        .info
        .name()
        .map(|n| n.to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| hash.clone());
    let mut folder = clean_name(&name);
    if folder.is_empty() {
        folder = hash.clone();
    }
    let dir = DOWNLOAD_DIR.get().context("download folder is not set")?;
    let target = dir.join(&folder);
    drop_stale(session, dir);
    let owner = std::fs::read_to_string(target.join(OWNER_FILE)).unwrap_or_default();
    // Same title already on disk from another torrent: do not download it twice.
    let have_file = std::fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
        let path = e.path();
        is_movie(&path) && path.file_stem().and_then(|s| s.to_str()) == Some(folder.as_str())
    });
    if have_file || (target.exists() && owner.trim() != hash) {
        bail!("already have {folder} (delete it to download it again)");
    }
    session
        .add_torrent(
            AddTorrent::from_bytes(listed.torrent_bytes),
            Some(AddTorrentOptions {
                sub_folder: Some(folder.clone()),
                initial_peers: Some(listed.seen_peers),
                ..add_opts()
            }),
        )
        .await?
        .into_handle()
        .context("torrent was not added")?;
    std::fs::create_dir_all(&target)?;
    std::fs::write(target.join(OWNER_FILE), &hash)?;
    Ok(folder)
}

/// Removing a torrent with its files leaves its folder behind, holding only the owner
/// marker. Such a folder would block the next download of that title: delete it, unless
/// its torrent is still in the session.
fn drop_stale(session: &Session, dir: &std::path::Path) {
    let active: Vec<String> = torrents(session)
        .iter()
        .map(|(_, h)| h.info_hash().as_string())
        .collect();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let folder = entry.path();
        let marker = folder.join(OWNER_FILE);
        let Ok(owner) = std::fs::read_to_string(&marker) else {
            continue;
        };
        let only_marker = std::fs::read_dir(&folder)
            .is_ok_and(|mut it| it.all(|e| e.is_ok_and(|e| e.path() == marker)));
        if only_marker && !active.iter().any(|h| h == owner.trim()) {
            // remove_dir refuses a folder that gained a file in the meantime.
            let _ = std::fs::remove_file(&marker).and_then(|()| std::fs::remove_dir(&folder));
        }
    }
}

/// A media file worth keeping: not a release's short "sample" clip.
fn is_movie(path: &std::path::Path) -> bool {
    let media = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| MEDIA_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()));
    let sample = path
        .file_name()
        .is_some_and(|n| n.to_string_lossy().to_ascii_lowercase().contains("sample"));
    media && !sample && path.is_file()
}

fn movies_in(folder: &std::path::Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            movies_in(&path, found);
        } else if is_movie(&path) {
            found.push(path);
        }
    }
}

/// Inside a folder of several movies: rename each movie, delete every other file,
/// drop folders left empty and snake-case the rest.
fn strip_tree(folder: &std::path::Path) -> Result<()> {
    for entry in std::fs::read_dir(folder)?.flatten() {
        let path = entry.path();
        let old = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type()?.is_dir() {
            strip_tree(&path)?;
            if std::fs::read_dir(&path)?.next().is_none() {
                std::fs::remove_dir(&path)?;
                continue;
            }
            let target = folder.join(words(&old).join("_"));
            if target != path && !target.exists() {
                std::fs::rename(&path, target)?;
            }
        } else if is_movie(&path) {
            let ext = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
            let mut target = folder.join(format!("{}.{ext}", clean_name(&old)));
            if target != path && target.exists() {
                // Episodes can share "title_year": fall back to every word of the name.
                let stem = path.file_stem().unwrap_or_default().to_string_lossy();
                target = folder.join(format!("{}.{ext}", words(&stem).join("_")));
            }
            if target != path && !target.exists() {
                std::fs::rename(&path, target)?;
            }
        } else {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Reduce a finished download to its movies. One movie: it becomes "<folder>.<ext>" in the
/// download folder and the folder goes away with everything else in it. Several: the folder
/// stays, holding only the renamed movies. Returns what is left, for the status line.
fn finalize(folder: &std::path::Path, dir: &std::path::Path) -> Result<String> {
    // Never touch anything but a direct sub-folder of the download folder.
    if folder.parent() != Some(dir) || !folder.is_dir() {
        bail!("not a download folder: {}", folder.display());
    }
    let name = folder.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let mut movies = Vec::new();
    movies_in(folder, &mut movies);
    match movies.as_slice() {
        [] => Ok(name),
        [movie] => {
            let ext = movie.extension().unwrap_or_default().to_string_lossy().to_lowercase();
            let target = dir.join(format!("{name}.{ext}"));
            if target.exists() {
                bail!("{} already exists", target.display());
            }
            std::fs::rename(movie, &target)?;
            std::fs::remove_dir_all(folder)?;
            Ok(format!("{name}.{ext}"))
        }
        many => {
            let count = many.len();
            strip_tree(folder)?;
            Ok(format!("{name}/ ({count} files)"))
        }
    }
}

/// Finished torrents leave the session (no seeding) and are reduced to their movie files.
fn finish_done(rt: &Runtime, session: &Arc<Session>) -> Vec<String> {
    let Some(dir) = DOWNLOAD_DIR.get() else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    for (id, h) in torrents(session) {
        let folder = h.output_folder().to_path_buf();
        if !h.stats().finished || folder.parent() != Some(dir.as_path()) {
            continue;
        }
        if let Err(e) = rt.block_on(session.delete(TorrentIdOrHash::Id(id), false)) {
            messages.push(format!("could not finish {}: {e:#}", folder.display()));
            continue;
        }
        messages.push(match finalize(&folder, dir) {
            Ok(left) => format!("done: {left}"),
            Err(e) => format!("done, but not tidied: {e:#}"),
        });
    }
    messages
}

/// Bring what is already in the download folder to the same shape as a finished download.
/// Works while another mswarm runs: folders named in its saved session are skipped.
fn tidy(session_file: &std::path::Path, dir: &std::path::Path) -> Result<()> {
    let session = std::fs::read_to_string(session_file).unwrap_or_default();
    for entry in std::fs::read_dir(dir)?.flatten() {
        let mut path = entry.path();
        let old = entry.file_name().to_string_lossy().into_owned();
        if old.starts_with('.') || session.contains(&*path.to_string_lossy()) {
            continue;
        }
        if path.is_dir() {
            let new = clean_name(&old);
            if !new.is_empty() && new != old {
                let target = dir.join(&new);
                if target.exists() {
                    println!("duplicate, left alone: {old} (already have {new})");
                    continue;
                }
                std::fs::rename(&path, &target)?;
                path = target;
            }
            match finalize(&path, dir) {
                Ok(left) => println!("{old} -> {left}"),
                Err(e) => println!("left alone: {old} ({e:#})"),
            }
        } else if is_movie(&path) {
            let ext = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
            let new = format!("{}.{ext}", clean_name(&old));
            if new != old && !dir.join(&new).exists() {
                std::fs::rename(&path, dir.join(&new))?;
                println!("{old} -> {new}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod name_tests {
    use super::clean_name;

    #[test]
    fn names() {
        for (from, to) in [
            ("All Quiet On The Western Front (2022) [1080p] [WEBRip] [5.1] [RLS.GRP]", "all_quiet_on_the_western_front_2022"),
            ("Anora 2024 1080p WEB-DL HEVC x265 5.1 BONE.mkv", "anora_2024"),
            ("Blade.Runner.2049.2017.2160p.UHD.BluRay", "blade_runner_2049_2017"),
            ("1917 (2019) [1080p]", "1917_2019"),
            ("Guillermo Del Toro's Pinocchio (2022)", "guillermo_del_toros_pinocchio_2022"),
            ("[ WebToolTip.com ] Udemy - Vibe Coding (Advanced)", "udemy_vibe_coding"),
            ("Some.Show.S01E02.mkv", "some_show_s01e02"),
            ("Show.2019.S01E02.1080p.x264.mkv", "show_2019_s01e02"),
            ("Show 2019 S01 Complete", "show_2019_s01"),
            ("Movie 2019 1080p x264 5.1", "movie_2019"),
            ("Some.Show.S01E02.720p.HDTV.x264-GRP.mkv", "some_show_s01e02"),
            ("studio.26.08.26.first.last.a.very.long.scene.title.here.xxx.1080p.mp4.p2p", "studio_26_08_26_first_last"),
            ("Some Movie 1080p BluRay x264", "some_movie"),
            ("A Pack With A Very Long Descriptive Name And No Tags", "a_pack_with_a_very_long"),
        ] {
            assert_eq!(clean_name(from), to);
        }
    }
}

/// One search result, from any of the indexes.
struct Hit {
    /// Short name of the index it came from.
    source: String,
    infohash: String,
    name: String,
    size_bytes: u64,
    seeders: u64,
    leechers: u64,
}

impl Hit {
    /// Resolution read from the release name: (rank, label). Rank 0 is unknown.
    fn quality(&self) -> (u8, &'static str) {
        let name = self.name.to_ascii_lowercase();
        let has = |words: &[&str]| {
            name.split(|c: char| !c.is_ascii_alphanumeric())
                .any(|w| words.contains(&w))
        };
        if has(&["2160p", "4k", "uhd"]) {
            (4, "4K")
        } else if has(&["1080p", "1080i"]) {
            (3, "1080p")
        } else if has(&["720p"]) {
            (2, "720p")
        } else if has(&["480p", "576p", "dvdrip", "xvid"]) {
            (1, "SD")
        } else {
            (0, "")
        }
    }

    fn magnet(&self) -> String {
        format!(
            "magnet:?xt=urn:btih:{}&dn={}",
            self.infohash,
            urlencoding::encode(&self.name)
        )
    }
}

async fn fetch<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: String,
) -> Result<T> {
    Ok(client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

/// torrents-csv.com: an open index of torrents seen on the DHT.
async fn search_csv(client: &reqwest::Client, query: &str) -> Result<Vec<Hit>> {
    #[derive(serde::Deserialize)]
    struct Response {
        torrents: Vec<Item>,
    }
    #[derive(serde::Deserialize)]
    struct Item {
        infohash: String,
        name: String,
        size_bytes: u64,
        seeders: u64,
        leechers: u64,
    }
    let response: Response = fetch(
        client,
        format!("https://torrents-csv.com/service/search?size=50&q={query}"),
    )
    .await?;
    Ok(response
        .torrents
        .into_iter()
        .map(|t| Hit {
            source: "csv".into(),
            infohash: t.infohash,
            name: t.name,
            size_bytes: t.size_bytes,
            seeders: t.seeders,
            leechers: t.leechers,
        })
        .collect())
}

/// A search index the user added in `settings.json`: any address that answers
/// with JSON, plus the names of the fields to read.
#[derive(serde::Deserialize)]
struct CustomIndex {
    /// Short name, shown next to each result.
    name: String,
    /// One address or several, with `{query}` where the search text goes.
    url: OneOrMany,
    /// Dotted path to the array of rows; empty when the answer is the array.
    #[serde(default)]
    items: String,
    /// An array inside each row, when one row lists several torrents. Fields
    /// are read from the inner entry first, then from the row.
    #[serde(default)]
    each: String,
    /// Release name: text with `{field}` placeholders.
    title: String,
    /// Field holding the info hash.
    hash: String,
    #[serde(default)]
    size: String,
    #[serde(default)]
    seeders: String,
    #[serde(default)]
    leechers: String,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn all(&self) -> &[String] {
        match self {
            OneOrMany::One(url) => std::slice::from_ref(url),
            OneOrMany::Many(urls) => urls,
        }
    }
}

#[derive(serde::Deserialize, Default)]
struct Settings {
    /// Search indexes asked next to the built-in one.
    #[serde(default)]
    indexes: Vec<CustomIndex>,
}

/// `settings.json` in the data folder; a missing file means no settings.
fn load_settings() -> Result<Settings> {
    let path = state_dir()?.join("settings.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Settings::default()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    serde_json::from_str(&text).with_context(|| format!("cannot read {}", path.display()))
}

/// Follow a dotted path into a JSON value; an empty path is the value itself.
fn lookup<'a>(value: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    path.split('.')
        .filter(|key| !key.is_empty())
        .try_fold(value, |v, key| v.get(key))
}

fn as_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

/// Indexes send numbers as numbers or as strings.
fn as_count(value: Option<&serde_json::Value>) -> u64 {
    match value {
        Some(serde_json::Value::Number(n)) => {
            n.as_u64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as u64)
        }
        Some(serde_json::Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// Replace each `{field}` in the template with what `get` returns for it.
fn fill(template: &str, get: impl Fn(&str) -> String) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        match rest[start..].find('}') {
            Some(end) => {
                out.push_str(&get(&rest[start + 1..start + end]));
                rest = &rest[start + end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// Read the hits out of one answer of a custom index.
fn custom_hits(index: &CustomIndex, answer: &serde_json::Value) -> Vec<Hit> {
    let rows = lookup(answer, &index.items).and_then(|v| v.as_array());
    let mut hits = Vec::new();
    for row in rows.into_iter().flatten() {
        let entries: Vec<&serde_json::Value> = if index.each.is_empty() {
            vec![row]
        } else {
            lookup(row, &index.each)
                .and_then(|v| v.as_array())
                .map(|inner| inner.iter().collect())
                .unwrap_or_default()
        };
        for entry in entries {
            let get = |key: &str| lookup(entry, key).or_else(|| lookup(row, key));
            let infohash = get(&index.hash).map(as_text).unwrap_or_default();
            // Some indexes answer "no results" with a placeholder row whose
            // hash is all zeros.
            if !infohash.chars().any(|c| c != '0') {
                continue;
            }
            hits.push(Hit {
                source: index.name.clone(),
                infohash,
                // Names can arrive with HTML-escaped ampersands.
                name: fill(&index.title, |key| get(key).map(as_text).unwrap_or_default())
                    .replace("&amp;", "&"),
                size_bytes: as_count(get(&index.size)),
                seeders: as_count(get(&index.seeders)),
                leechers: as_count(get(&index.leechers)),
            });
        }
    }
    hits
}

/// Ask every index at once and merge the answers. Returns the hits and the
/// indexes that did not answer; fails only when none of them did.
async fn search(query: &str) -> Result<(Vec<Hit>, Vec<String>)> {
    let settings = load_settings()?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()?;
    let query = urlencoding::encode(query.trim()).into_owned();
    // One request per address of every custom index, all running while the
    // built-in index is asked.
    let mut requests = tokio::task::JoinSet::new();
    for (i, index) in settings.indexes.iter().enumerate() {
        for url in index.url.all() {
            let client = client.clone();
            let url = url.replace("{query}", &query);
            requests.spawn(async move { (i, fetch::<serde_json::Value>(&client, url).await) });
        }
    }
    let csv = search_csv(&client, &query).await;
    // An index with several addresses fails only when every one of them did.
    let mut custom: Vec<Option<Result<Vec<Hit>>>> = settings.indexes.iter().map(|_| None).collect();
    while let Some(joined) = requests.join_next().await {
        let (i, answer) = joined?;
        let found = answer.map(|a| custom_hits(&settings.indexes[i], &a));
        custom[i] = Some(match (custom[i].take(), found) {
            (Some(Ok(mut hits)), Ok(more)) => {
                hits.extend(more);
                Ok(hits)
            }
            (Some(Ok(hits)), Err(_)) => Ok(hits),
            (Some(Err(_)) | None, found) => found,
        });
    }
    let mut results = vec![("csv".to_string(), csv)];
    for (index, result) in settings.indexes.iter().zip(custom) {
        if let Some(result) = result {
            results.push((index.name.clone(), result));
        }
    }
    let asked = results.len();
    let mut hits = Vec::new();
    let mut failed = Vec::new();
    let mut last_error = None;
    for (name, result) in results {
        match result {
            Ok(found) => hits.extend(found),
            Err(e) => {
                failed.push(name);
                last_error = Some(e);
            }
        }
    }
    if let Some(e) = last_error
        && failed.len() == asked
    {
        return Err(e);
    }
    // The same torrent often sits in several indexes: keep the copy that
    // reports the most seeders.
    for h in &mut hits {
        h.infohash.make_ascii_lowercase();
    }
    hits.sort_by(|a, b| a.infohash.cmp(&b.infohash).then(b.seeders.cmp(&a.seeders)));
    hits.dedup_by(|later, first| later.infohash == first.infohash);
    sort_hits(&mut hits, false);
    Ok((hits, failed))
}

#[cfg(test)]
mod index_tests {
    use super::*;

    fn index(json: &str) -> CustomIndex {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn flat_rows_with_text_numbers() {
        let index = index(
            r#"{"name":"a","url":"https://example.org/q?q={query}","title":"{name}",
                "hash":"info_hash","size":"size","seeders":"seeders","leechers":"leechers"}"#,
        );
        let answer = serde_json::json!([
            {"name":"One &amp; Two","info_hash":"AB12","size":"700","seeders":"5","leechers":"1"},
            {"name":"No results","info_hash":"0000","size":"0","seeders":"0","leechers":"0"},
        ]);
        let hits = custom_hits(&index, &answer);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "One & Two");
        assert_eq!((hits[0].size_bytes, hits[0].seeders, hits[0].leechers), (700, 5, 1));
        assert_eq!(hits[0].source, "a");
    }

    #[test]
    fn nested_rows_read_the_parent_too() {
        let index = index(
            r#"{"name":"b","url":["https://example.org/1?q={query}","https://example.org/2?q={query}"],
                "items":"data.movies","each":"torrents","title":"{title} {quality}",
                "hash":"hash","size":"size_bytes","seeders":"seeds","leechers":"peers"}"#,
        );
        assert_eq!(index.url.all().len(), 2);
        let answer = serde_json::json!({"data":{"movies":[
            {"title":"Film (2020)","torrents":[
                {"hash":"aa","quality":"720p","size_bytes":10,"seeds":3,"peers":2},
                {"hash":"bb","quality":"1080p","size_bytes":20,"seeds":4,"peers":0}
            ]},
            {"title":"No torrents"}
        ]}});
        let hits = custom_hits(&index, &answer);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[1].name, "Film (2020) 1080p");
        assert_eq!(hits[1].seeders, 4);
        // Nothing under the path: no hits, no panic.
        assert!(custom_hits(&index, &serde_json::json!({"data":{}})).is_empty());
    }
}

/// Most seeders first, or best resolution first with seeders as tie-break.
fn sort_hits(hits: &mut [Hit], by_quality: bool) {
    hits.sort_by(|a, b| {
        let quality = if by_quality {
            b.quality().0.cmp(&a.quality().0)
        } else {
            std::cmp::Ordering::Equal
        };
        quality.then(b.seeders.cmp(&a.seeders))
    });
}

/// Extensions Mplay should queue; everything else in a torrent (subtitles,
/// artwork, .nfo) is left out of the playlist.
const MEDIA_EXTENSIONS: [&str; 19] = [
    "mkv", "mp4", "m4v", "avi", "mov", "webm", "wmv", "flv", "ts", "mpg", "mpeg", "mp3", "flac",
    "m4a", "ogg", "opus", "wav", "aac", "wma",
];

/// Open the torrent in Mplay: a folder of media becomes one playlist in path
/// order, anything else opens its largest file (the movie, not its
/// subtitles). Falls back to the default app for that largest file when
/// `mplay` is not installed. Returns what was opened.
fn open_file(h: &Handle) -> Result<String> {
    let mut files: Vec<(std::path::PathBuf, u64)> = h
        .with_metadata(|m| {
            m.file_infos
                .iter()
                .map(|f| (f.relative_filename.clone(), f.len))
                .collect()
        })
        .context("still fetching metadata")?;
    let largest = files
        .iter()
        .max_by_key(|(_, len)| *len)
        .map(|(path, _)| path.clone())
        .context("torrent has no files")?;

    let folder = h.output_folder();
    files.retain(|(path, _)| {
        let is_media = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| MEDIA_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()));
        // Release folders ship a short "sample" clip next to the real thing.
        let is_sample = path.to_string_lossy().to_ascii_lowercase().contains("sample");
        is_media && !is_sample && folder.join(path).exists()
    });
    files.sort_by_cached_key(|(path, _)| path.to_string_lossy().to_lowercase());
    let mut playlist: Vec<std::path::PathBuf> =
        files.into_iter().map(|(path, _)| path).collect();
    if playlist.is_empty() {
        if !folder.join(&largest).exists() {
            bail!("not on disk yet: {}", folder.join(&largest).display());
        }
        playlist.push(largest.clone());
    }

    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let spawn = |program: &str, relative: &[std::path::PathBuf]| {
        std::process::Command::new(program)
            .args(relative.iter().map(|path| folder.join(path)))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
    };
    match spawn("mplay", &playlist) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // The system opener takes one file; give it the main one.
            let main = if playlist.contains(&largest) {
                largest
            } else {
                playlist[0].clone()
            };
            playlist = vec![main];
            spawn(opener, &playlist)
        }
        other => other,
    }
    .with_context(|| format!("cannot run mplay or {opener}"))?;

    Ok(match playlist.as_slice() {
        [one] => one
            .file_name()
            .unwrap_or(one.as_os_str())
            .to_string_lossy()
            .into_owned(),
        many => format!("{} files as a playlist", many.len()),
    })
}

fn torrents(session: &Session) -> Vec<(usize, Handle)> {
    session.with_torrents(|it| it.map(|(id, h)| (id, h.clone())).collect())
}

fn human(bytes: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{v:.0} {}", UNITS[u])
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

fn speed(mib_per_sec: f64) -> String {
    format!("{}/s", human(mib_per_sec * 1024.0 * 1024.0))
}

fn status(s: &TorrentStats) -> (&'static str, Color) {
    match s.state {
        TorrentStatsState::Error => ("error", RED),
        TorrentStatsState::Paused => ("paused", DIM),
        TorrentStatsState::Initializing { .. } => ("checking", AMBER),
        TorrentStatsState::Live if s.finished => ("seeding", GREEN),
        TorrentStatsState::Live => ("down", CYAN),
    }
}

fn percent(s: &TorrentStats) -> f64 {
    if s.total_bytes == 0 {
        0.0
    } else {
        s.progress_bytes as f64 / s.total_bytes as f64 * 100.0
    }
}

/// Where the session, the lock and `settings.json` live.
fn state_dir() -> Result<PathBuf> {
    Ok(dirs::data_dir()
        .context("cannot find the user data folder")?
        // Folder name from when the project was called dc++; kept so saved sessions still load.
        .join("dc++"))
}

fn main() -> Result<()> {
    let args = parse_args()?;
    std::fs::create_dir_all(&args.dir)
        .with_context(|| format!("cannot create {}", args.dir.display()))?;

    let state_dir = state_dir()?;
    std::fs::create_dir_all(&state_dir)?;

    if args.tidy {
        return tidy(&state_dir.join("session").join("session.json"), &args.dir);
    }

    // One instance at a time: two would corrupt the shared session state.
    let lock = File::create(state_dir.join("lock"))?;
    if lock.try_lock().is_err() {
        bail!("mswarm is already running");
    }

    // Many peers means many sockets; lift the open-file limit.
    let _ = librqbit::try_increase_nofile_limit();

    let cores = std::thread::available_parallelism().map_or(8, |n| n.get());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .max_blocking_threads(cores * 4)
        .build()?;

    let opts = SessionOptions {
        fastresume: true,
        persistence: Some(SessionPersistenceConfig::Json {
            folder: Some(state_dir.join("session")),
        }),
        listen: Some(ListenerOptions {
            mode: ListenerMode::TcpAndUtp,
            enable_upnp_port_forwarding: true,
            ..Default::default()
        }),
        connect: Some(ConnectionOptions {
            peer_opts: Some(PeerConnectionOptions {
                // Give up on dead peers quickly, move to the next one.
                connect_timeout: Some(Duration::from_secs(4)),
                ..Default::default()
            }),
            ..Default::default()
        }),
        peer_limit: Some(args.peers),
        // Hash and write pieces on every core.
        runtime_worker_threads: Some(cores),
        concurrent_init_limit: Some(cores),
        trackers: TRACKERS.iter().filter_map(|t| t.parse().ok()).collect(),
        ..Default::default()
    };

    let session = rt
        .block_on(Session::new_with_opts(args.dir.clone(), opts))
        .context("cannot start the torrent session")?;

    let _ = DOWNLOAD_DIR.set(args.dir.clone());
    let result = if args.plain {
        run_plain(&rt, &session, &args)
    } else {
        run_tui(&rt, &session, &args)
    };

    rt.block_on(session.stop());
    drop(lock);
    result
}

/// No dashboard: add, print progress, exit when everything is downloaded.
fn run_plain(rt: &Runtime, session: &Arc<Session>, args: &Args) -> Result<()> {
    if let Some(query) = &args.search {
        let (hits, failed) = rt.block_on(search(query)).context("search failed")?;
        if !failed.is_empty() {
            eprintln!("no answer from: {}", failed.join(", "));
        }
        for h in hits {
            println!(
                "{:>6} seeds {:>3} {:>5} {:>10}  {}\n    {}",
                h.seeders,
                h.source,
                h.quality().1,
                human(h.size_bytes as f64),
                h.name,
                h.magnet()
            );
        }
        return Ok(());
    }
    for t in &args.torrents {
        let name = rt.block_on(add(session, t))?;
        println!("added: {name}");
    }
    let mut finished_any = false;
    loop {
        for message in finish_done(rt, session) {
            println!("{message}");
            finished_any = true;
        }
        let list = torrents(session);
        if list.is_empty() {
            if !finished_any {
                println!("nothing to download");
            }
            return Ok(());
        }
        let mut all_done = true;
        for (id, h) in &list {
            let s = h.stats();
            let (label, _) = status(&s);
            if let Some(e) = &s.error {
                bail!("{}: {e}", h.name().unwrap_or_default());
            }
            let (down, peers) = s.live.as_ref().map_or((0.0, 0), |l| {
                (l.download_speed.mbps, l.snapshot.peer_stats.live)
            });
            println!(
                "{id} {label:8} {:5.1}% {:>10} of {:<10} {:>12} {peers:>4} peers  {}",
                percent(&s),
                human(s.progress_bytes as f64),
                human(s.total_bytes as f64),
                speed(down),
                h.name().unwrap_or_default(),
            );
            // A paused torrent never finishes; do not wait for it.
            let paused = matches!(s.state, TorrentStatsState::Paused);
            all_done &= s.finished || paused;
        }
        if all_done {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

enum Mode {
    Normal,
    Adding(String),
    Searching(String),
    /// The bool is "sorted by quality" (otherwise by seeders).
    Results(Vec<Hit>, TableState, bool),
    /// Waiting for y/n. The bool is "also delete files".
    Confirm(usize, String, bool),
}

struct App {
    mode: Mode,
    table: TableState,
    message: String,
    message_at: Instant,
    /// Total download speed samples in bytes per second, newest last.
    history: VecDeque<u64>,
    sampled_at: Instant,
    peak: u64,
    /// Frame counter, drives the spinner.
    tick: usize,
    /// Results of background adds and searches.
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
}

enum Msg {
    Say(String),
    Results(Vec<Hit>),
}

impl App {
    fn say(&mut self, msg: impl Into<String>) {
        self.message = msg.into();
        self.message_at = Instant::now();
    }

    /// Adding a magnet waits for metadata from peers; never block the UI on it.
    fn add_in_background(&mut self, rt: &Runtime, session: &Arc<Session>, what: String) {
        let what = what.trim().to_string();
        if what.is_empty() {
            return;
        }
        self.say("adding...");
        let (session, tx) = (session.clone(), self.tx.clone());
        rt.spawn(async move {
            let msg = match add(&session, &what).await {
                Ok(name) => format!("added: {name}"),
                Err(e) => format!("add failed: {e:#}"),
            };
            let _ = tx.send(Msg::Say(msg));
        });
    }

    fn search_in_background(&mut self, rt: &Runtime, query: String) {
        if query.trim().is_empty() {
            return;
        }
        self.say(format!("searching for {}...", query.trim()));
        let tx = self.tx.clone();
        rt.spawn(async move {
            let (msg, failed) = match search(&query).await {
                Ok((hits, failed)) if hits.is_empty() => {
                    (Msg::Say(format!("no results for {}", query.trim())), failed)
                }
                Ok((hits, failed)) => (Msg::Results(hits), failed),
                Err(e) => (Msg::Say(format!("search failed: {e:#}")), Vec::new()),
            };
            let _ = tx.send(msg);
            if !failed.is_empty() {
                let _ = tx.send(Msg::Say(format!("no answer from: {}", failed.join(", "))));
            }
        });
    }
}

fn run_tui(rt: &Runtime, session: &Arc<Session>, args: &Args) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let mut app = App {
        mode: Mode::Normal,
        table: TableState::default().with_selected(0),
        message: String::new(),
        message_at: Instant::now(),
        history: VecDeque::new(),
        sampled_at: Instant::now(),
        peak: 0,
        tick: 0,
        tx,
        rx,
    };
    for t in &args.torrents {
        app.add_in_background(rt, session, t.clone());
    }
    if let Some(query) = &args.search {
        app.search_in_background(rt, query.clone());
    }

    let mut terminal = ratatui::init();
    let _ = execute!(std::io::stdout(), EnableBracketedPaste);
    let result = tui_loop(&mut terminal, rt, session, &mut app);
    let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    result
}

fn tui_loop(
    terminal: &mut DefaultTerminal,
    rt: &Runtime,
    session: &Arc<Session>,
    app: &mut App,
) -> Result<()> {
    loop {
        while let Ok(msg) = app.rx.try_recv() {
            match msg {
                Msg::Say(text) => app.say(text),
                Msg::Results(hits) => {
                    app.message.clear();
                    app.mode = Mode::Results(hits, TableState::default().with_selected(0), false)
                }
            }
        }
        app.tick += 1;
        if app.sampled_at.elapsed() >= Duration::from_millis(500) {
            app.sampled_at = Instant::now();
            for message in finish_done(rt, session) {
                app.say(message);
            }
            let now = session.stats_snapshot().download_speed.as_bytes();
            app.peak = app.peak.max(now);
            app.history.push_back(now);
            if app.history.len() > 600 {
                app.history.pop_front();
            }
        }
        let list = torrents(session);
        if let Some(sel) = app.table.selected()
            && sel >= list.len()
        {
            app.table.select(Some(list.len().saturating_sub(1)));
        }
        terminal.draw(|f| draw(f, session, &list, app))?;

        if !event::poll(Duration::from_millis(120))? {
            continue;
        }
        let selected = app.table.selected().and_then(|i| list.get(i));
        match event::read()? {
            Event::Paste(text) => match &mut app.mode {
                Mode::Adding(input) | Mode::Searching(input) => input.push_str(text.trim()),
                Mode::Normal => app.add_in_background(rt, session, text),
                Mode::Confirm(..) | Mode::Results(..) => {}
            },
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                let ctrl_c =
                    key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
                match &mut app.mode {
                    Mode::Adding(input) => match key.code {
                        KeyCode::Esc => app.mode = Mode::Normal,
                        _ if ctrl_c => app.mode = Mode::Normal,
                        KeyCode::Enter => {
                            let what = std::mem::take(input);
                            app.mode = Mode::Normal;
                            app.add_in_background(rt, session, what);
                        }
                        KeyCode::Backspace => {
                            input.pop();
                        }
                        KeyCode::Char(c) => input.push(c),
                        _ => {}
                    },
                    Mode::Searching(input) => match key.code {
                        KeyCode::Esc => app.mode = Mode::Normal,
                        _ if ctrl_c => app.mode = Mode::Normal,
                        KeyCode::Enter => {
                            let query = std::mem::take(input);
                            app.mode = Mode::Normal;
                            app.search_in_background(rt, query);
                        }
                        KeyCode::Backspace => {
                            input.pop();
                        }
                        KeyCode::Char(c) => input.push(c),
                        _ => {}
                    },
                    Mode::Results(hits, picked, by_quality) => match key.code {
                        KeyCode::Char('s') => {
                            *by_quality = !*by_quality;
                            sort_hits(hits, *by_quality);
                            picked.select(Some(0));
                        }
                        KeyCode::Esc | KeyCode::Char('q') => app.mode = Mode::Normal,
                        _ if ctrl_c => app.mode = Mode::Normal,
                        KeyCode::Char('/') => app.mode = Mode::Searching(String::new()),
                        KeyCode::Down | KeyCode::Char('j') => {
                            let next = picked.selected().map_or(0, |i| i + 1);
                            picked.select(Some(next.min(hits.len().saturating_sub(1))));
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            let prev = picked.selected().map_or(0, |i| i.saturating_sub(1));
                            picked.select(Some(prev));
                        }
                        KeyCode::Enter => {
                            let magnet =
                                picked.selected().and_then(|i| hits.get(i)).map(Hit::magnet);
                            // Stay on the results so several can be added in a row.
                            if let Some(magnet) = magnet {
                                app.add_in_background(rt, session, magnet);
                            }
                        }
                        _ => {}
                    },
                    Mode::Confirm(id, name, files) => {
                        let (id, name, files) = (*id, name.clone(), *files);
                        app.mode = Mode::Normal;
                        if key.code == KeyCode::Char('y') {
                            match rt.block_on(session.delete(TorrentIdOrHash::Id(id), files)) {
                                Ok(()) => {
                                    if let Some(dir) = DOWNLOAD_DIR.get() {
                                        drop_stale(session, dir);
                                    }
                                    app.say(format!("removed: {name}"))
                                }
                                Err(e) => app.say(format!("remove failed: {e:#}")),
                            }
                        }
                    }
                    Mode::Normal => match key.code {
                        KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                        _ if ctrl_c => return Ok(()),
                        KeyCode::Char('a') => app.mode = Mode::Adding(String::new()),
                        KeyCode::Char('/') | KeyCode::Char('s') => {
                            app.mode = Mode::Searching(String::new())
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            let next = app.table.selected().map_or(0, |i| i + 1);
                            app.table
                                .select(Some(next.min(list.len().saturating_sub(1))));
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            let prev = app.table.selected().map_or(0, |i| i.saturating_sub(1));
                            app.table.select(Some(prev));
                        }
                        KeyCode::Char('p') | KeyCode::Char(' ') => {
                            if let Some((_, h)) = selected {
                                let r = if h.is_paused() {
                                    rt.block_on(session.unpause(h))
                                } else {
                                    rt.block_on(session.pause(h))
                                };
                                if let Err(e) = r {
                                    app.say(format!("{e:#}"));
                                }
                            }
                        }
                        KeyCode::Char('o') | KeyCode::Enter => {
                            if let Some((_, h)) = selected {
                                match open_file(h) {
                                    Ok(name) => app.say(format!("opened: {name}")),
                                    Err(e) => app.say(format!("open failed: {e:#}")),
                                }
                            }
                        }
                        KeyCode::Char('f') => {
                            // The selected torrent's folder, or the download folder itself.
                            let folder = selected
                                .map(|(_, h)| h.output_folder().to_path_buf())
                                .filter(|p| p.is_dir())
                                .or_else(|| DOWNLOAD_DIR.get().cloned());
                            if let Some(folder) = folder {
                                let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
                                match std::process::Command::new(opener)
                                    .arg(&folder)
                                    .stdin(std::process::Stdio::null())
                                    .stdout(std::process::Stdio::null())
                                    .stderr(std::process::Stdio::null())
                                    .spawn()
                                {
                                    Ok(_) => app.say(format!("opened folder: {}", folder.display())),
                                    Err(e) => app.say(format!("open folder failed: {e}")),
                                }
                            }
                        }
                        KeyCode::Char(c @ ('d' | 'D')) => {
                            if let Some((id, h)) = selected {
                                app.mode =
                                    Mode::Confirm(*id, h.name().unwrap_or_default(), c == 'D');
                            }
                        }
                        _ => {}
                    },
                }
            }
            _ => {}
        }
    }
}

// Palette (24-bit colour).
const VIOLET: Color = Color::Rgb(167, 139, 250);
const PINK: Color = Color::Rgb(244, 114, 182);
const CYAN: Color = Color::Rgb(34, 211, 238);
const GREEN: Color = Color::Rgb(74, 222, 128);
const AMBER: Color = Color::Rgb(251, 191, 36);
const RED: Color = Color::Rgb(248, 113, 113);
const TEXT: Color = Color::Rgb(226, 232, 240);
const DIM: Color = Color::Rgb(100, 116, 139);
const FAINT: Color = Color::Rgb(51, 65, 85);
const SELECTED: Color = Color::Rgb(30, 41, 59);

fn lerp(from: Color, to: Color, t: f64) -> Color {
    let (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) = (from, to) else {
        return from;
    };
    let mix = |a: u8, b: u8| (a as f64 + (b as f64 - a as f64) * t.clamp(0.0, 1.0)).round() as u8;
    Color::Rgb(mix(r1, r2), mix(g1, g2), mix(b1, b2))
}

/// Text coloured with a left-to-right gradient.
fn gradient(text: &str, from: Color, to: Color) -> Vec<Span<'static>> {
    let n = text.chars().count().max(2) - 1;
    text.chars()
        .enumerate()
        .map(|(i, c)| {
            Span::styled(
                c.to_string(),
                Style::new()
                    .fg(lerp(from, to, i as f64 / n as f64))
                    .add_modifier(Modifier::BOLD),
            )
        })
        .collect()
}

/// Thin progress bar with a gradient fill.
fn bar(pct: f64, width: usize, from: Color, to: Color) -> Line<'static> {
    let filled = (((pct / 100.0) * width as f64).round() as usize).min(width);
    let mut spans: Vec<Span> = (0..filled)
        .map(|i| {
            Span::styled(
                "━",
                Style::new().fg(lerp(from, to, i as f64 / width.max(2) as f64)),
            )
        })
        .collect();
    spans.push(Span::styled(
        "━".repeat(width - filled),
        Style::new().fg(FAINT),
    ));
    Line::from(spans)
}

fn panel(title: &str, color: Color) -> Block<'static> {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(FAINT))
        .padding(Padding::horizontal(1));
    if title.is_empty() {
        block
    } else {
        block.title(Span::styled(
            format!(" {title} "),
            Style::new().fg(color).add_modifier(Modifier::BOLD),
        ))
    }
}

fn spinner(tick: usize) -> &'static str {
    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    FRAMES[tick % FRAMES.len()]
}

/// A centred box drawn over the dashboard.
fn popup(f: &mut Frame, title: &str, color: Color, lines: Vec<Line>) {
    let area = f.area();
    let width = area.width.saturating_sub(4).min(92);
    let height = (lines.len() as u16 + 4).min(area.height);
    let rect = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };
    f.render_widget(Clear, rect);
    f.render_widget(
        Paragraph::new(lines).block(
            panel(title, color)
                .border_style(Style::new().fg(color))
                .padding(Padding::new(2, 2, 1, 1)),
        ),
        rect,
    );
}

/// The text field inside a popup. Shows the end of long input, like a magnet link.
fn input_line(f: &Frame, input: &str) -> Line<'static> {
    let room = (f.area().width.saturating_sub(4).min(92) as usize).saturating_sub(10);
    let count = input.chars().count();
    let tail: String = input.chars().skip(count.saturating_sub(room)).collect();
    Line::from(vec![
        Span::styled("❯ ", Style::new().fg(PINK).add_modifier(Modifier::BOLD)),
        Span::styled(tail, Style::new().fg(TEXT)),
        Span::styled("▎", Style::new().fg(CYAN)),
    ])
}

fn hint(text: &'static str) -> Line<'static> {
    Line::styled(text, Style::new().fg(DIM))
}

fn chips(keys: &[(&'static str, &'static str)]) -> Line<'static> {
    let mut spans = Vec::new();
    for (key, label) in keys {
        spans.push(Span::styled(
            format!(" {key} "),
            Style::new().fg(TEXT).bg(FAINT).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(format!(" {label}  "), Style::new().fg(DIM)));
    }
    Line::from(spans)
}

fn draw(f: &mut Frame, session: &Session, list: &[(usize, Handle)], app: &mut App) {
    let area = f.area();
    let show_graph = area.height >= 22;
    let selected = app.table.selected().and_then(|i| list.get(i));
    let show_detail =
        area.height >= 16 && selected.is_some() && !matches!(app.mode, Mode::Results(..));
    let [head, graph, body, detail, foot] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(if show_graph { 6 } else { 0 }),
        Constraint::Min(3),
        Constraint::Length(if show_detail { 4 } else { 0 }),
        Constraint::Length(1),
    ])
    .areas(area);

    // Header.
    let total = session.stats_snapshot();
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let mut title = vec![Span::styled("⚡ ", Style::new().fg(AMBER))];
    title.extend(gradient("mswarm", VIOLET, CYAN));
    title.extend([
        Span::styled("   ↓ ", Style::new().fg(CYAN)),
        Span::styled(speed(total.download_speed.mbps), bold.fg(TEXT)),
        Span::styled("   ↑ ", Style::new().fg(GREEN)),
        Span::styled(speed(total.upload_speed.mbps), bold.fg(TEXT)),
        Span::styled("   ● ", Style::new().fg(VIOLET)),
        Span::styled(format!("{} torrents", list.len()), Style::new().fg(TEXT)),
        Span::styled("   ◆ ", Style::new().fg(PINK)),
        Span::styled(format!("{} peers", total.peers.live), Style::new().fg(TEXT)),
    ]);
    let header = panel("", VIOLET);
    let inner = header.inner(head);
    f.render_widget(header, head);
    f.render_widget(Line::from(title), inner);
    f.render_widget(
        Line::styled(
            format!("peak {}/s", human(app.peak as f64)),
            Style::new().fg(DIM),
        )
        .alignment(Alignment::Right),
        inner,
    );

    // Download speed graph.
    if show_graph {
        let block = panel("throughput", CYAN);
        let inner = block.inner(graph);
        f.render_widget(block, graph);
        let skip = app.history.len().saturating_sub(inner.width as usize);
        let data: Vec<u64> = app.history.iter().skip(skip).copied().collect();
        f.render_widget(
            Sparkline::default()
                .data(&data)
                .style(Style::new().fg(CYAN)),
            inner,
        );
    }

    // Main list: search results or torrents.
    if let Mode::Results(hits, picked, by_quality) = &mut app.mode {
        let most = hits.iter().map(|h| h.seeders).max().unwrap_or(1).max(1);
        let rows = hits.iter().map(|h| {
            let health = h.seeders as f64 / most as f64 * 100.0;
            Row::new(vec![
                Cell::from(h.name.as_str()).style(Style::new().fg(TEXT)),
                Cell::from(h.source.as_str()).style(Style::new().fg(DIM)),
                Cell::from(h.quality().1).style(bold.fg(match h.quality().0 {
                    4 => VIOLET,
                    3 => CYAN,
                    2 => AMBER,
                    _ => DIM,
                })),
                Cell::from(human(h.size_bytes as f64)).style(Style::new().fg(DIM)),
                Cell::from(bar(health, 10, GREEN, CYAN)),
                Cell::from(h.seeders.to_string()).style(bold.fg(GREEN)),
                Cell::from(h.leechers.to_string()).style(Style::new().fg(PINK)),
            ])
        });
        let table = Table::new(
            rows,
            [
                Constraint::Min(20),
                Constraint::Length(4),
                Constraint::Length(7),
                Constraint::Length(10),
                Constraint::Length(10),
                Constraint::Length(7),
                Constraint::Length(7),
            ],
        )
        .header(
            Row::new(["NAME", "SRC", "QUALITY", "SIZE", "HEALTH", "SEEDS", "LEECH"])
                .style(Style::new().fg(DIM)),
        )
        .column_spacing(2)
        .row_highlight_style(Style::new().bg(SELECTED).add_modifier(Modifier::BOLD))
        .highlight_symbol("▌ ")
        .block(panel(
            &format!(
                "search results · {} · by {}",
                hits.len(),
                if *by_quality { "quality" } else { "seeders" }
            ),
            PINK,
        ));
        f.render_stateful_widget(table, body, picked);
    } else if list.is_empty() {
        let mut logo = vec![Span::styled("⚡ ", Style::new().fg(AMBER))];
        logo.extend(gradient("d c + +", VIOLET, CYAN));
        let lines = vec![
            Line::raw(""),
            Line::from(logo),
            Line::raw(""),
            Line::styled("nothing here yet", Style::new().fg(TEXT)),
            Line::styled(
                "paste a magnet link  ·  a to add  ·  / to search",
                Style::new().fg(DIM),
            ),
        ];
        f.render_widget(
            Paragraph::new(lines)
                .alignment(Alignment::Center)
                .block(panel("torrents", VIOLET)),
            body,
        );
    } else {
        let rows = list.iter().map(|(_, h)| {
            let s = h.stats();
            let (label, color) = status(&s);
            let pct = percent(&s);
            let (icon, from, to) = match label {
                "down" => ("▼", VIOLET, CYAN),
                "seeding" => ("▲", GREEN, CYAN),
                "checking" => (spinner(app.tick), AMBER, PINK),
                "paused" => ("⏸", DIM, DIM),
                _ => ("✖", RED, PINK),
            };
            let (down, up, eta, peers) = match &s.live {
                Some(l) => (
                    speed(l.download_speed.mbps),
                    speed(l.upload_speed.mbps),
                    l.time_remaining
                        .as_ref()
                        .map(|t| t.to_string())
                        .unwrap_or_default(),
                    l.snapshot.peer_stats.live.to_string(),
                ),
                None => Default::default(),
            };
            let name = match &s.error {
                Some(e) => format!("{} ({e})", h.name().unwrap_or_default()),
                None => h.name().unwrap_or_else(|| "fetching metadata...".into()),
            };
            Row::new(vec![
                Cell::from(Line::from(vec![
                    Span::styled(format!("{icon} "), Style::new().fg(color)),
                    Span::styled(name, Style::new().fg(TEXT)),
                ])),
                Cell::from(bar(pct, 14, from, to)),
                Cell::from(format!("{pct:5.1}%")).style(bold.fg(color)),
                Cell::from(human(s.total_bytes as f64)).style(Style::new().fg(DIM)),
                Cell::from(down).style(Style::new().fg(CYAN)),
                Cell::from(up).style(Style::new().fg(GREEN)),
                Cell::from(peers).style(Style::new().fg(PINK)),
                Cell::from(eta).style(Style::new().fg(DIM)),
            ])
        });
        let table = Table::new(
            rows,
            [
                Constraint::Min(20),
                Constraint::Length(14),
                Constraint::Length(6),
                Constraint::Length(9),
                Constraint::Length(10),
                Constraint::Length(10),
                Constraint::Length(5),
                Constraint::Length(8),
            ],
        )
        .header(
            Row::new(["NAME", "PROGRESS", "", "SIZE", "DOWN", "UP", "PEERS", "ETA"])
                .style(Style::new().fg(DIM)),
        )
        .column_spacing(2)
        .row_highlight_style(Style::new().bg(SELECTED).add_modifier(Modifier::BOLD))
        .highlight_symbol("▌ ")
        .block(panel("torrents", VIOLET));
        f.render_stateful_widget(table, body, &mut app.table);
    }

    // Details of the selected torrent.
    if show_detail && let Some((_, h)) = selected {
        let s = h.stats();
        let (label, color) = status(&s);
        let ratio = if s.progress_bytes == 0 {
            0.0
        } else {
            s.uploaded_bytes as f64 / s.progress_bytes as f64
        };
        let field = |name: &'static str, value: String| {
            vec![
                Span::styled(format!("{name} "), Style::new().fg(DIM)),
                Span::styled(format!("{value}   "), Style::new().fg(TEXT)),
            ]
        };
        let mut first = vec![Span::styled(format!("{label}   "), bold.fg(color))];
        first.extend(field(
            "done",
            format!(
                "{} of {}",
                human(s.progress_bytes as f64),
                human(s.total_bytes as f64)
            ),
        ));
        first.extend(field("uploaded", human(s.uploaded_bytes as f64)));
        first.extend(field("ratio", format!("{ratio:.2}")));
        first.extend(field("hash", h.info_hash().as_string()));
        let second = field("folder", h.output_folder().display().to_string());
        f.render_widget(
            Paragraph::new(vec![Line::from(first), Line::from(second)])
                .block(panel("details", PINK)),
            detail,
        );
    }

    // Footer: toast, or key hints.
    let toast = !app.message.is_empty() && app.message_at.elapsed().as_secs() < 6;
    let footer = if toast {
        let busy = app.message.ends_with("...");
        Line::from(vec![
            Span::styled(
                format!(" {} ", if busy { spinner(app.tick) } else { "✦" }),
                Style::new().fg(AMBER),
            ),
            Span::styled(app.message.clone(), Style::new().fg(TEXT)),
        ])
    } else if matches!(app.mode, Mode::Results(..)) {
        chips(&[
            ("enter", "download"),
            ("j/k", "move"),
            ("s", "sort seeds/quality"),
            ("/", "new search"),
            ("esc", "back"),
        ])
    } else {
        chips(&[
            ("a", "add"),
            ("/", "search"),
            ("space", "pause"),
            ("o", "open"),
            ("f", "folder"),
            ("d", "remove"),
            ("D", "delete files"),
            ("q", "quit"),
        ])
    };
    f.render_widget(footer, foot);

    // Popups.
    match &app.mode {
        Mode::Adding(input) => {
            let lines = vec![
                input_line(f, input),
                Line::raw(""),
                hint("magnet link, .torrent path or URL  ·  enter to add  ·  esc to cancel"),
            ];
            popup(f, "add torrent", VIOLET, lines);
        }
        Mode::Searching(input) => {
            let lines = vec![
                input_line(f, input),
                Line::raw(""),
                hint("enter to search  ·  esc to cancel"),
            ];
            popup(f, "search torrents", PINK, lines);
        }
        Mode::Confirm(_, name, files) => {
            let lines = vec![
                Line::styled(name.clone(), bold.fg(TEXT)),
                Line::raw(""),
                if *files {
                    Line::styled(
                        "The downloaded files will be DELETED from disk.",
                        bold.fg(RED),
                    )
                } else {
                    hint("Downloaded files stay on disk.")
                },
                Line::raw(""),
                chips(&[("y", "remove"), ("n", "cancel")]),
            ];
            let title = if *files {
                "remove and delete files?"
            } else {
                "remove torrent?"
            };
            popup(f, title, RED, lines);
        }
        Mode::Normal | Mode::Results(..) => {}
    }
}
