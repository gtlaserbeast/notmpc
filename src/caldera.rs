//! Caldera: a Plex music player for Android TV, driven from notmpc.
//!
//! Caldera plays a Plex Media Server *play queue*. notmpc reads its state
//! from Caldera's Plex Companion server (port 32500), edits the queue on the
//! Plex server, then tells Caldera to refresh it; Caldera reconciles while
//! playing (gapless).
//!
//! Songs are picked in notmpc's own Directories and Search tabs (MPD's
//! database) and found in Plex by file path: the Plex library is expected
//! to be a copy of MPD's music directory, so a Plex path is the library
//! root plus the MPD URI. An index of path → Plex track is kept in
//! `$XDG_CACHE_HOME/notmpc/plex-index.tsv` and updated from what Plex
//! added or changed since.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::Value;

use crate::art::Art;
use crate::config::CalderaConfig;
use crate::enqueue::Where;
use crate::http::{self, Server, with_query};
use crate::meta::Meta;
use crate::mpd::{Song, State, Status};
use crate::queue::Queue;

/// Plex Companion's port on the player.
const COMPANION_PORT: u16 = 32500;
/// How long a request to Caldera or Plex may take before giving up.
const TIMEOUT: Duration = Duration::from_secs(3);
/// The index fetches whole pages of the library.
const INDEX_TIMEOUT: Duration = Duration::from_secs(60);
const INDEX_PAGE: usize = 5000;
/// A cached index older than this is rebuilt rather than updated.
const INDEX_MAX_AGE: u64 = 7 * 24 * 3600;
/// Tracks per request when adding to a queue (keeps URLs short).
const ADD_BATCH: usize = 100;
/// How often the poller asks Caldera what's playing, and the queue's
/// refresh interval (Caldera doesn't announce queue edits by others).
const POLL: Duration = Duration::from_secs(1);
const POLL_OFFLINE: Duration = Duration::from_secs(5);
const QUEUE_EVERY: Duration = Duration::from_secs(5);
/// After a skip, how often and how many times to check it took, and how
/// much of the queue Caldera loads when it didn't.
const JUMP_CHECK: Duration = Duration::from_millis(150);
const JUMP_CHECKS: usize = 8;
const JUMP_WINDOW: usize = 100;

/// Which player notmpc's transport keys, header and adds act on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Player {
    #[default]
    Mpd,
    Caldera,
}

impl Player {
    pub fn name(self) -> &'static str {
        match self {
            Self::Mpd => "MPD",
            Self::Caldera => "Caldera",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "mpd" => Some(Self::Mpd),
            "caldera" => Some(Self::Caldera),
            _ => None,
        }
    }
}

/// What Caldera reports about playback.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Timeline {
    pub state: State,
    pub time: Duration,
    pub duration: Duration,
    /// The playing queue entry.
    pub item: Option<u32>,
    pub queue: Option<u64>,
    pub shuffle: bool,
    /// 0 off, 1 one, 2 all.
    pub repeat: u8,
}

impl Timeline {
    fn parse(xml: &str) -> Self {
        let attrs = http::xml_element(xml, "Timeline", |a| a.iter().any(|(k, v)| k == "type" && v == "music"));
        let Some(attrs) = attrs else { return Self::default() };
        let get = |k: &str| attrs.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        let ms = |k: &str| Duration::from_millis(get(k).and_then(|v| v.parse().ok()).unwrap_or(0));
        Self {
            state: match get("state") {
                Some("playing" | "buffering") => State::Play,
                Some("paused") => State::Pause,
                _ => State::Stop,
            },
            time: ms("time"),
            duration: ms("duration"),
            item: get("playQueueItemID").and_then(|v| v.parse().ok()),
            queue: get("playQueueID").and_then(|v| v.parse().ok()),
            shuffle: get("shuffle") == Some("1"),
            repeat: get("repeat").and_then(|v| v.parse().ok()).unwrap_or(0),
        }
    }
}

/// A play queue entry.
#[derive(Clone, Debug)]
pub struct Item {
    /// `id` is the queue entry's id; `file` the MPD-relative path.
    pub song: Song,
    pub rating_key: String,
    pub bitrate: Option<u32>,
}

/// The connection details, shared by the UI, the poller and the CLI.
#[derive(Clone)]
pub struct Link {
    player: Server,
    pms: Server,
    token: String,
    client: String,
    section: Option<u32>,
    root: Option<String>,
    command_id: Arc<AtomicU32>,
}

impl Link {
    pub fn new(cfg: &CalderaConfig) -> Result<Self> {
        if cfg.host.trim().is_empty() || cfg.pms.trim().is_empty() {
            bail!("[caldera] needs host (the Caldera device) and pms (http://server:32400)");
        }
        let token_file = expand_home(&cfg.token_file);
        let token = fs::read_to_string(&token_file)
            .with_context(|| format!("reading the Plex token from {}", token_file.display()))?
            .trim()
            .to_owned();
        if token.is_empty() {
            bail!("{} is empty", token_file.display());
        }
        let host = hostname();
        Ok(Self {
            player: Server::parse(&cfg.host, COMPANION_PORT)?,
            pms: Server::parse(&cfg.pms, 32400)?,
            token,
            client: format!("notmpc-{host}"),
            section: cfg.section,
            root: cfg.music_root.clone().map(|r| r.trim_end_matches('/').to_owned()),
            command_id: Arc::new(AtomicU32::new(1)),
        })
    }

    fn client_headers(&self) -> [(&str, &str); 4] {
        [
            ("X-Plex-Client-Identifier", &self.client),
            ("X-Plex-Product", "notmpc"),
            ("X-Plex-Device-Name", &self.client),
            ("Accept", "application/json"),
        ]
    }

    /// A Plex Companion command (`playback/pause`, ...).
    pub fn command(&self, path: &str, params: &[(&str, String)]) -> Result<()> {
        let mut all = vec![("type", "music".to_owned())];
        all.extend(params.iter().cloned());
        all.push(("commandID", self.command_id.fetch_add(1, Ordering::Relaxed).to_string()));
        let path = with_query(&format!("/player/{path}"), &all);
        http::request("GET", &self.player, &path, &self.client_headers(), TIMEOUT)
            .and_then(http::Response::ok)
            .with_context(|| format!("Caldera {}", path.split('?').next().unwrap_or("")))?;
        Ok(())
    }

    pub fn timeline(&self) -> Result<Timeline> {
        let id = self.command_id.fetch_add(1, Ordering::Relaxed).to_string();
        let path = with_query("/player/timeline/poll", &[("wait", "0".into()), ("commandID", id)]);
        let body = http::request("GET", &self.player, &path, &self.client_headers(), TIMEOUT)
            .and_then(http::Response::ok)
            .context("Caldera")?;
        Ok(Timeline::parse(&String::from_utf8_lossy(&body)))
    }

    /// A request to the Plex server; its reply's body.
    fn pms(&self, method: &str, path: &str, timeout: Duration) -> Result<Vec<u8>> {
        let mut headers = self.client_headers().to_vec();
        headers.push(("X-Plex-Token", &self.token));
        http::request(method, &self.pms, path, &headers, timeout)
            .and_then(http::Response::ok)
            .with_context(|| format!("Plex {method} {}", path.split('?').next().unwrap_or("")))
    }

    fn pms_json(&self, method: &str, path: &str) -> Result<Value> {
        let body = self.pms(method, path, TIMEOUT)?;
        if body.is_empty() {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_slice::<Value>(&body)?.get("MediaContainer").cloned().unwrap_or(Value::Null))
    }

    pub fn machine_id(&self) -> Result<String> {
        str_of(&self.pms_json("GET", "/identity")?, "machineIdentifier").ok_or_else(|| anyhow!("Plex: no machine id"))
    }

    /// The music library's section and the folder Plex reads it from.
    pub fn music_section(&self) -> Result<(String, String)> {
        let mc = self.pms_json("GET", "/library/sections")?;
        let dirs = mc.get("Directory").and_then(Value::as_array).cloned().unwrap_or_default();
        let pick = dirs.iter().find(|d| match self.section {
            Some(want) => str_of(d, "key").as_deref() == Some(&want.to_string()),
            None => str_of(d, "type").as_deref() == Some("artist"),
        });
        let Some(dir) = pick else {
            bail!("Plex: no music library{}", self.section.map(|s| format!(" with section {s}")).unwrap_or_default())
        };
        let key = str_of(dir, "key").unwrap_or_default();
        let root = match &self.root {
            Some(r) => r.clone(),
            None => {
                let locs = dir.get("Location").and_then(Value::as_array).cloned().unwrap_or_default();
                match locs.as_slice() {
                    [one] => str_of(one, "path").unwrap_or_default().trim_end_matches('/').to_owned(),
                    _ => bail!("Plex: the music library has {} folders; set music_root in [caldera]", locs.len()),
                }
            }
        };
        Ok((key, root))
    }

    /// A play queue's entries, paths made MPD-relative.
    pub fn queue(&self, id: u64, root: &str) -> Result<Vec<Item>> {
        let path = with_query(&format!("/playQueues/{id}"), &[("own", "1".into()), ("window", "100000".into())]);
        let mc = self.pms_json("GET", &path)?;
        let items = mc.get("Metadata").and_then(Value::as_array).cloned().unwrap_or_default();
        Ok(items.iter().filter_map(|m| item_of(m, root)).collect())
    }

    /// `samplerate:bits:channels` and kbps of a track, as MPD reports them.
    fn track_audio(&self, rating_key: &str) -> Result<(Option<String>, Option<u32>)> {
        let mc = self.pms_json("GET", &format!("/library/metadata/{rating_key}"))?;
        let media = mc.pointer("/Metadata/0/Media/0").cloned().unwrap_or(Value::Null);
        let bitrate = num_of(&media, "bitrate").map(|b| b as u32);
        let streams = media.pointer("/Part/0/Stream").and_then(Value::as_array).cloned().unwrap_or_default();
        let audio = streams.iter().find(|s| num_of(s, "streamType") == Some(2)).and_then(|s| {
            let rate = num_of(s, "samplingRate")?;
            let bits = num_of(s, "bitDepth").map_or("*".into(), |b| b.to_string());
            let ch = num_of(s, "channels").unwrap_or(2);
            Some(format!("{rate}:{bits}:{ch}"))
        });
        Ok((audio, bitrate))
    }

    fn uri(machine: &str, keys: &[&str]) -> String {
        format!("server://{machine}/com.plexapp.plugins.library/library/metadata/{}", keys.join(","))
    }

    /// Adds Plex tracks to Caldera's queue (`at` the end or next), or
    /// starts a new queue with them if Caldera has none. If it's stopped
    /// (or `play`), the first new one starts. Returns the new entries' ids,
    /// in order.
    pub fn add(&self, root: &str, keys: &[String], at: Where, play: bool) -> Result<Vec<u32>> {
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let machine = self.machine_id()?;
        let tl = self.timeline()?;
        // Only a missing queue is replaced: "stopped" also shows briefly
        // between songs, and must not cost the queue.
        let Some(qid) = tl.queue else {
            let items = self.start(root, &machine, &keys, 0, Duration::ZERO)?;
            return Ok(items.iter().filter_map(|i| i.song.id).collect());
        };
        let play = play || tl.state == State::Stop;
        let (fresh, after) = self.put(qid, root, &machine, &keys, at)?;
        self.command("playback/refreshPlayQueue", &[("playQueueID", qid.to_string())])?;
        if play && let Some(&first) = fresh.first() {
            let key = after.iter().find(|i| i.song.id == Some(first)).map(|i| i.rating_key.clone());
            self.jump(qid, first, key.as_deref().unwrap_or_default())?;
        }
        Ok(fresh)
    }

    /// PUTs `keys` onto queue `qid`, `at` the end or next, in order.
    /// Returns the new entries' ids, in order, and the queue after.
    fn put(&self, qid: u64, root: &str, machine: &str, keys: &[&str], at: Where) -> Result<(Vec<u32>, Vec<Item>)> {
        let before: Vec<u32> = self.queue(qid, root)?.iter().filter_map(|i| i.song.id).collect();
        let batches: Vec<&[&str]> = keys.chunks(ADD_BATCH).collect();
        // `next` inserts right after the current song, so later batches go first.
        let order: Vec<&[&str]> = if at == Where::Next { batches.into_iter().rev().collect() } else { batches };
        for batch in order {
            let mut params = vec![("uri", Self::uri(machine, batch))];
            if at == Where::Next {
                params.push(("next", "1".into()));
            }
            self.pms("PUT", &with_query(&format!("/playQueues/{qid}"), &params), TIMEOUT)?;
        }
        let mut after = self.queue(qid, root)?;
        let fresh: Vec<u32> = after.iter().filter_map(|i| i.song.id).filter(|id| !before.contains(id)).collect();
        if at == Where::End {
            // Plex puts added songs after the current one ("Up Next");
            // move them to the real end, in order.
            let mut last = before.last().copied();
            for &id in &fresh {
                if let Some(l) = last {
                    self.move_after(qid, id, Some(l))?;
                }
                last = Some(id);
            }
            after = self.queue(qid, root)?;
        }
        Ok((fresh, after))
    }

    /// A new queue of `keys`, in order, playing entry `from` (or the
    /// first) from `offset` in. Returns its entries.
    fn start(&self, root: &str, machine: &str, keys: &[&str], from: usize, offset: Duration) -> Result<Vec<Item>> {
        let (first, rest) = keys.split_at(keys.len().min(ADD_BATCH));
        let path = with_query(
            "/playQueues",
            &[("type", "audio".into()), ("uri", Self::uri(machine, first)), ("own", "1".into())],
        );
        let mc = self.pms_json("POST", &path)?;
        let qid = num_of(&mc, "playQueueID").ok_or_else(|| anyhow!("Plex didn't make a play queue"))?;
        let items =
            if rest.is_empty() { self.queue(qid, root)? } else { self.put(qid, root, machine, rest, Where::End)?.1 };
        let (from, start) = match items.get(from) {
            Some(i) => (from, i),
            None => (0, items.first().ok_or_else(|| anyhow!("the new play queue is empty"))?),
        };
        // past the first entries, have Caldera load the part around it
        let center = start.song.id.filter(|_| from > 0);
        self.play_media(machine, qid, &format!("/library/metadata/{}", start.rating_key), center, offset)?;
        Ok(items)
    }

    /// Replaces Caldera's queue with `keys`, in order, playing entry
    /// `from` from `offset` in. Returns how many it holds.
    pub fn replace(&self, root: &str, keys: &[String], from: usize, offset: Duration) -> Result<usize> {
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        if keys.is_empty() {
            bail!("none of those songs are in Plex");
        }
        let machine = self.machine_id()?;
        Ok(self.start(root, &machine, &keys, from, offset)?.len())
    }

    pub fn remove(&self, qid: u64, ids: &[u32]) -> Result<()> {
        for id in ids {
            self.pms("DELETE", &format!("/playQueues/{qid}/items/{id}"), TIMEOUT)?;
        }
        self.command("playback/refreshPlayQueue", &[("playQueueID", qid.to_string())])
    }

    /// Moves entry `id` to right after `after` (None: to the top).
    fn move_after(&self, qid: u64, id: u32, after: Option<u32>) -> Result<()> {
        let params: Vec<(&str, String)> = after.map(|a| ("after", a.to_string())).into_iter().collect();
        self.pms("PUT", &with_query(&format!("/playQueues/{qid}/items/{id}/move"), &params), TIMEOUT)?;
        Ok(())
    }

    /// Moves entries and has Caldera pick up the new order.
    pub fn reorder(&self, qid: u64, moves: &[(u32, Option<u32>)]) -> Result<()> {
        for &(id, after) in moves {
            self.move_after(qid, id, after)?;
        }
        self.command("playback/refreshPlayQueue", &[("playQueueID", qid.to_string())])
    }

    pub fn shuffle_queue(&self, qid: u64) -> Result<()> {
        self.pms("PUT", &format!("/playQueues/{qid}/shuffle"), TIMEOUT)?;
        self.command("playback/refreshPlayQueue", &[("playQueueID", qid.to_string())])
    }

    /// Plays entry `id` (Plex track `rating_key`) of queue `qid`.
    ///
    /// Caldera loads only a window of a long queue (Plex's default, ~25
    /// entries) and ignores a skip to an entry outside it. So when the
    /// skip doesn't take, the queue is started again at that entry, from a
    /// window centred on it.
    pub fn jump(&self, qid: u64, id: u32, rating_key: &str) -> Result<()> {
        let key = format!("/library/metadata/{rating_key}");
        self.command("playback/skipTo", &[("key", key.clone()), ("playQueueItemID", id.to_string())])?;
        for _ in 0..JUMP_CHECKS {
            thread::sleep(JUMP_CHECK);
            if self.timeline()?.item == Some(id) {
                return Ok(());
            }
        }
        let machine = self.machine_id()?;
        self.play_media(&machine, qid, &key, Some(id), Duration::ZERO)
    }

    /// Has Caldera play queue `qid` from track `key`; `center` picks the
    /// part of the queue it loads (the entry to start from).
    fn play_media(&self, machine: &str, qid: u64, key: &str, center: Option<u32>, offset: Duration) -> Result<()> {
        let mut container = format!("/playQueues/{qid}?own=1");
        if let Some(c) = center {
            container.push_str(&format!("&window={JUMP_WINDOW}&center={c}"));
        }
        self.command(
            "playback/playMedia",
            &[
                ("key", key.to_owned()),
                ("offset", offset.as_millis().to_string()),
                ("machineIdentifier", machine.to_owned()),
                ("address", self.pms.host.clone()),
                ("port", self.pms.port.to_string()),
                ("protocol", "http".into()),
                ("containerKey", container),
                ("token", self.token.clone()),
            ],
        )
    }

    /// Path → Plex track pairs for the library (`since`: only tracks
    /// added or changed since then), page by page.
    fn tracks(&self, section: &str, since: Option<u64>) -> Result<Vec<(String, String)>> {
        let mut out = Vec::new();
        let filters: Vec<Option<(&str, u64)>> = match since {
            None => vec![None],
            Some(t) => vec![Some(("addedAt>>", t)), Some(("updatedAt>>", t))],
        };
        for filter in filters {
            let mut start = 0;
            loop {
                let params = vec![
                    ("type", "10".to_owned()),
                    ("X-Plex-Container-Start", start.to_string()),
                    ("X-Plex-Container-Size", INDEX_PAGE.to_string()),
                ];
                let mut path = with_query(&format!("/library/sections/{section}/all"), &params);
                // Plex's `addedAt>>=T` filter: the operator stays unencoded
                if let Some((k, t)) = filter {
                    path.push_str(&format!("&{k}={t}"));
                }
                let body = self.pms("GET", &path, INDEX_TIMEOUT)?;
                let page: Page = serde_json::from_slice(&body).context("Plex track list")?;
                let n = page.mc.items.len();
                for t in page.mc.items {
                    for part in t.media.iter().flat_map(|m| &m.parts) {
                        if let Some(f) = &part.file {
                            out.push((f.clone(), t.rating_key.0.clone()));
                        }
                    }
                }
                if n < INDEX_PAGE {
                    break;
                }
                start += n;
            }
        }
        Ok(out)
    }
}

#[derive(Deserialize)]
struct Page {
    #[serde(rename = "MediaContainer")]
    mc: PageItems,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PageItems {
    #[serde(rename = "Metadata")]
    items: Vec<PageTrack>,
}

#[derive(Deserialize)]
struct PageTrack {
    #[serde(rename = "ratingKey")]
    rating_key: Key,
    #[serde(rename = "Media", default)]
    media: Vec<PageMedia>,
}

#[derive(Deserialize)]
struct PageMedia {
    #[serde(rename = "Part", default)]
    parts: Vec<PagePart>,
}

#[derive(Deserialize)]
struct PagePart {
    #[serde(default)]
    file: Option<String>,
}

/// Plex sends ids as strings or numbers.
struct Key(String);

impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            S(String),
            N(u64),
        }
        Ok(Self(match Raw::deserialize(d)? {
            Raw::S(s) => s,
            Raw::N(n) => n.to_string(),
        }))
    }
}

fn str_of(v: &Value, k: &str) -> Option<String> {
    match v.get(k)? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn num_of(v: &Value, k: &str) -> Option<u64> {
    match v.get(k)? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// The MPD-relative path of a Plex file, if it's under the library root.
pub fn relative<'a>(root: &str, file: &'a str) -> &'a str {
    file.strip_prefix(root).and_then(|r| r.strip_prefix('/')).unwrap_or(file)
}

fn item_of(m: &Value, root: &str) -> Option<Item> {
    let id = num_of(m, "playQueueItemID")? as u32;
    let rating_key = str_of(m, "ratingKey")?;
    let file = m.pointer("/Media/0/Part/0/file").and_then(Value::as_str).unwrap_or_default();
    let album_artist = str_of(m, "grandparentTitle");
    let song = Song {
        file: relative(root, file).to_owned(),
        title: str_of(m, "title"),
        // a track artist other than the album's
        artist: str_of(m, "originalTitle").or_else(|| album_artist.clone()),
        album: str_of(m, "parentTitle"),
        album_artist,
        date: num_of(m, "parentYear").map(|y| y.to_string()),
        track: num_of(m, "index").map(|n| n as u32),
        disc: num_of(m, "parentIndex").map(|n| n as u32),
        duration: Duration::from_millis(num_of(m, "duration").unwrap_or(0)),
        id: Some(id),
        format: None,
    };
    let bitrate = m.pointer("/Media/0").and_then(|md| num_of(md, "bitrate")).map(|b| b as u32);
    Some(Item { song, rating_key, bitrate })
}

/// MPD path → Plex track, for the music library.
pub struct Index {
    server: String,
    section: String,
    pub root: String,
    /// When it was last brought up to date (seconds since the epoch).
    synced: u64,
    tracks: HashMap<String, String>,
}

pub enum IndexState {
    Loading,
    Ready(Index),
    Failed(String),
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Index {
    fn cache_path() -> Option<PathBuf> {
        env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
            .map(|d| d.join("notmpc/plex-index.tsv"))
    }

    /// From the cache if it's for this library and recent, brought up to
    /// date; otherwise fetched whole.
    pub fn load(link: &Link) -> Result<Self> {
        let (section, root) = link.music_section()?;
        let server = format!("{}:{}", link.pms.host, link.pms.port);
        if let Some(mut cached) = Self::read_cache().filter(|c| {
            c.server == server
                && c.section == section
                && c.root == root
                && now().saturating_sub(c.synced) < INDEX_MAX_AGE
        }) {
            cached.update(link)?;
            return Ok(cached);
        }
        let started = now();
        let mut idx = Self { server, section, root, synced: started, tracks: HashMap::new() };
        let all = link.tracks(&idx.section, None)?;
        idx.take(all);
        idx.save();
        Ok(idx)
    }

    fn take(&mut self, pairs: Vec<(String, String)>) {
        for (file, key) in pairs {
            let rel = relative(&self.root, &file).to_owned();
            self.tracks.insert(rel, key);
        }
    }

    /// Adds what Plex added or changed since the last sync (a little
    /// before, for clocks that disagree). Returns how many it saw.
    pub fn update(&mut self, link: &Link) -> Result<usize> {
        let started = now();
        let fresh = link.tracks(&self.section, Some(self.synced.saturating_sub(300)))?;
        let n = fresh.len();
        self.take(fresh);
        self.synced = started;
        self.save();
        Ok(n)
    }

    pub fn get(&self, rel: &str) -> Option<&str> {
        self.tracks.get(rel).map(String::as_str)
    }

    fn read_cache() -> Option<Self> {
        let text = fs::read_to_string(Self::cache_path()?).ok()?;
        let mut lines = text.lines();
        let head: Vec<&str> = lines.next()?.split('\t').collect();
        let ["notmpc-plex-index", "1", server, section, root, synced] = head.as_slice() else { return None };
        let tracks = lines.filter_map(|l| l.split_once('\t')).map(|(p, k)| (p.to_owned(), k.to_owned())).collect();
        Some(Self {
            server: (*server).to_owned(),
            section: (*section).to_owned(),
            root: (*root).to_owned(),
            synced: synced.parse().ok()?,
            tracks,
        })
    }

    /// Best effort: without a cache the next start just fetches again.
    fn save(&self) {
        let Some(path) = Self::cache_path() else { return };
        let mut out =
            format!("notmpc-plex-index\t1\t{}\t{}\t{}\t{}\n", self.server, self.section, self.root, self.synced);
        for (p, k) in &self.tracks {
            if !p.contains(['\t', '\n']) {
                out.push_str(&format!("{p}\t{k}\n"));
            }
        }
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("tmp");
        if fs::write(&tmp, out).is_ok() {
            let _ = fs::rename(tmp, path);
        }
    }
}

/// Plex tracks for MPD paths. Paths Plex hasn't seen get one update of
/// the index (they may be new); those still unknown are returned apart.
pub fn lookup(link: &Link, index: &mut Index, files: &[String]) -> Result<(Vec<String>, Vec<String>)> {
    if files.iter().any(|f| index.get(f).is_none()) {
        index.update(link)?;
    }
    let (mut keys, mut missing) = (Vec::new(), Vec::new());
    for f in files {
        match index.get(f) {
            Some(k) => keys.push(k.to_owned()),
            None => missing.push(f.clone()),
        }
    }
    Ok((keys, missing))
}

/// For a handoff: the Plex keys of MPD's queue `files`, in order, and
/// where in them to start: the song at `current` (true: that very song,
/// so its position carries over), else the next one Plex has. Songs
/// Plex lacks are left out and counted.
pub fn handoff_plan(index: &Index, files: &[String], current: Option<usize>) -> (Vec<String>, usize, bool, usize) {
    let (mut keys, mut from, mut same, mut missing) = (Vec::new(), None, false, 0);
    for (i, f) in files.iter().enumerate() {
        let Some(k) = index.get(f) else {
            missing += 1;
            continue;
        };
        if from.is_none() && current.is_some_and(|c| i >= c) {
            from = Some(keys.len());
            same = current == Some(i);
        }
        keys.push(k.to_owned());
    }
    (keys, from.unwrap_or(0), same, missing)
}

/// Brings MPD's queue (`files`, playing `current` at `elapsed`) to
/// Caldera, replacing its queue. Returns (songs sent, not in Plex).
pub fn handoff(
    link: &Link,
    index: &mut Index,
    files: &[String],
    current: Option<usize>,
    elapsed: Duration,
) -> Result<(usize, usize)> {
    if files.is_empty() {
        bail!("MPD's queue is empty");
    }
    if files.iter().any(|f| index.get(f).is_none()) {
        index.update(link)?;
    }
    let (keys, from, same, missing) = handoff_plan(index, files, current);
    let offset = if same { elapsed } else { Duration::ZERO };
    let n = link.replace(&index.root, &keys, from, offset)?;
    Ok((n, missing))
}

/// What the poller reports.
pub enum Event {
    Timeline(Timeline),
    Queue(u64, Vec<Item>),
    /// The playing entry's `samplerate:bits:channels` and kbps.
    Audio(u32, Option<String>, Option<u32>),
    Offline(String),
}

/// Asks Caldera what it's playing every second, and fetches its queue
/// when it changes (or every few seconds, for edits made elsewhere), on
/// its own thread so a slow or absent player never stalls the UI.
pub struct Poller {
    wake: Sender<()>,
    pub events: Receiver<Event>,
}

impl Poller {
    pub fn spawn(link: Link) -> Self {
        let (wake, woken) = mpsc::channel::<()>();
        let (tx, events) = mpsc::channel();
        thread::spawn(move || {
            let mut root: Option<String> = None;
            let mut queue: Option<(u64, Instant)> = None;
            let mut items: Vec<Item> = Vec::new();
            let mut audio_for: Option<u32> = None;
            let mut forced = true;
            loop {
                let wait = match Self::poll(&link, &tx, &mut root, &mut queue, &mut items, &mut audio_for, forced) {
                    Ok(()) => POLL,
                    Err(e) => {
                        queue = None;
                        audio_for = None;
                        if tx.send(Event::Offline(format!("{e:#}"))).is_err() {
                            return;
                        }
                        POLL_OFFLINE
                    }
                };
                forced = match woken.recv_timeout(wait) {
                    Ok(()) => {
                        while woken.try_recv().is_ok() {}
                        true
                    }
                    Err(RecvTimeoutError::Timeout) => false,
                    Err(RecvTimeoutError::Disconnected) => return,
                };
            }
        });
        Self { wake, events }
    }

    fn poll(
        link: &Link,
        tx: &Sender<Event>,
        root: &mut Option<String>,
        queue: &mut Option<(u64, Instant)>,
        items: &mut Vec<Item>,
        audio_for: &mut Option<u32>,
        forced: bool,
    ) -> Result<()> {
        let tl = link.timeline()?;
        let (qid, item) = (tl.queue, tl.item);
        let _ = tx.send(Event::Timeline(tl));
        if let Some(qid) = qid {
            let stale = queue.is_none_or(|(id, at)| id != qid || at.elapsed() >= QUEUE_EVERY);
            if forced || stale {
                if root.is_none() {
                    *root = Some(link.music_section()?.1);
                }
                *items = link.queue(qid, root.as_deref().unwrap_or_default())?;
                *queue = Some((qid, Instant::now()));
                let _ = tx.send(Event::Queue(qid, items.clone()));
            }
        }
        if item != *audio_for
            && let Some(id) = item
            && let Some(it) = items.iter().find(|i| i.song.id == Some(id))
        {
            let (audio, bitrate) = link.track_audio(&it.rating_key)?;
            *audio_for = item;
            let _ = tx.send(Event::Audio(id, audio, bitrate.or(it.bitrate)));
        }
        Ok(())
    }

    /// Polls again now (after a command, to show its effect quickly).
    pub fn wake(&self) {
        let _ = self.wake.send(());
    }
}

/// Builds or updates the index on its own thread.
pub fn load_index(link: Link) -> Arc<Mutex<IndexState>> {
    let state = Arc::new(Mutex::new(IndexState::Loading));
    let shared = Arc::clone(&state);
    thread::spawn(move || {
        let loaded = match Index::load(&link) {
            Ok(i) => IndexState::Ready(i),
            Err(e) => IndexState::Failed(format!("{e:#}")),
        };
        if let Ok(mut s) = shared.lock() {
            *s = loaded;
        }
    });
    state
}

/// Caldera as the UI sees it: what it plays and its queue, kept in the
/// same shapes as MPD's so the header, footer and lists draw it alike.
pub struct Caldera<'nc> {
    pub link: Link,
    pub poller: Poller,
    pub index: Arc<Mutex<IndexState>>,
    pub status: Status,
    pub song: Option<(Song, Meta)>,
    pub queue: Queue,
    pub queue_id: Option<u64>,
    /// Queue entry id → Plex track.
    rating_keys: HashMap<u32, String>,
    /// The playing entry's audio format and kbps, once fetched.
    audio: Option<(u32, Option<String>, Option<u32>)>,
    pub fetched_at: Instant,
    /// Why Caldera can't be reached, while it can't.
    pub offline: Option<String>,
    /// Has it answered yet?
    pub seen: bool,
    /// The last report, to tell whether a new one changes anything.
    last: Option<Timeline>,
    pub art: Art<'nc>,
}

impl<'nc> Caldera<'nc> {
    pub fn new(link: Link, grouping: bool, art: Art<'nc>) -> Self {
        let poller = Poller::spawn(link.clone());
        let index = load_index(link.clone());
        Self {
            link,
            poller,
            index,
            status: Status::default(),
            song: None,
            queue: Queue::new(grouping),
            queue_id: None,
            rating_keys: HashMap::new(),
            audio: None,
            fetched_at: Instant::now(),
            offline: None,
            seen: false,
            last: None,
            art,
        }
    }

    /// Takes in what the poller found; true if anything changed.
    pub fn drain(&mut self) -> bool {
        let mut changed = false;
        while let Ok(ev) = self.poller.events.try_recv() {
            match ev {
                // The same report again (paused, stopped): nothing to redraw.
                Event::Timeline(tl) if self.offline.is_none() && self.last.as_ref() == Some(&tl) => continue,
                Event::Timeline(tl) => {
                    self.offline = None;
                    self.seen = true;
                    self.apply(&tl);
                    self.last = Some(tl);
                }
                Event::Queue(id, items) => self.set_queue(id, items),
                Event::Audio(id, audio, bitrate) => self.audio = Some((id, audio, bitrate)),
                Event::Offline(why) => {
                    self.offline = Some(why);
                    self.status.state = State::Stop;
                    self.last = None;
                }
            }
            changed = true;
        }
        if changed {
            self.refresh_song();
        }
        changed
    }

    fn apply(&mut self, tl: &Timeline) {
        let s = &mut self.status;
        s.state = tl.state;
        s.elapsed = tl.time;
        s.duration = tl.duration;
        s.song_id = tl.item;
        s.random = tl.shuffle;
        s.repeat = tl.repeat == 2;
        s.single = tl.repeat == 1;
        s.consume = false;
        s.volume = None;
        self.fetched_at = Instant::now();
        if tl.queue.is_none() && self.queue_id.is_some() {
            // nothing loaded in Caldera any more
            self.queue_id = None;
            self.rating_keys.clear();
            self.queue.set_songs(Vec::new(), None);
        }
    }

    fn set_queue(&mut self, id: u64, items: Vec<Item>) {
        self.queue_id = Some(id);
        self.rating_keys = items.iter().filter_map(|i| Some((i.song.id?, i.rating_key.clone()))).collect();
        self.queue.set_songs(items.into_iter().map(|i| i.song).collect(), None);
    }

    /// The playing song and the next one, from the queue.
    fn refresh_song(&mut self) {
        let pos = self.status.song_id.and_then(|id| self.queue.pos_of_id(id));
        self.status.song_pos = pos;
        self.status.next_id = pos.and_then(|p| self.queue.songs.get(p + 1)).and_then(|s| s.id);
        let (audio, bitrate) = match &self.audio {
            Some((id, a, b)) if Some(*id) == self.status.song_id => (a.clone(), *b),
            _ => (None, None),
        };
        self.status.audio = audio.filter(|_| self.status.state != State::Stop);
        self.status.bitrate = bitrate.filter(|_| self.status.state != State::Stop);
        self.song = pos.map(|p| {
            let s = self.queue.songs[p].clone();
            let m = Meta::of(&s);
            (s, m)
        });
    }

    pub fn rating_key(&self, id: u32) -> Option<&str> {
        self.rating_keys.get(&id).map(String::as_str)
    }

    pub fn playing(&self) -> bool {
        self.status.state == State::Play && self.offline.is_none()
    }

    pub fn elapsed(&self) -> Duration {
        let e = if self.playing() { self.status.elapsed + self.fetched_at.elapsed() } else { self.status.elapsed };
        if self.status.duration.is_zero() { e } else { e.min(self.status.duration) }
    }

    /// The queue's id, or why there's nothing to edit.
    pub fn queue_id(&self) -> Result<u64> {
        if let Some(why) = &self.offline {
            bail!("Caldera unreachable ({why})");
        }
        self.queue_id.ok_or_else(|| anyhow!("Caldera has no queue"))
    }

    /// Re-reads the queue now and has the poller look again.
    pub fn refetch(&mut self) -> Result<()> {
        if let Some(qid) = self.queue_id {
            let root = self.root()?;
            let items = self.link.queue(qid, &root)?;
            self.set_queue(qid, items);
            self.refresh_song();
        }
        self.poller.wake();
        Ok(())
    }

    fn root(&self) -> Result<String> {
        match &*self.index.lock().map_err(|_| anyhow!("index lock"))? {
            IndexState::Ready(i) => Ok(i.root.clone()),
            _ => Ok(self.link.music_section()?.1),
        }
    }

    /// Replaces Caldera's queue with MPD's (see [`handoff`]).
    pub fn handoff(&mut self, files: &[String], current: Option<usize>, elapsed: Duration) -> Result<(usize, usize)> {
        let mut guard = self.index.lock().map_err(|_| anyhow!("index lock"))?;
        let index = match &mut *guard {
            IndexState::Ready(i) => i,
            IndexState::Loading => bail!("the Plex track list is still loading; try again in a few seconds"),
            IndexState::Failed(why) => bail!("no Plex track list ({why})"),
        };
        handoff(&self.link, index, files, current, elapsed)
    }

    /// Adds MPD paths to Caldera's queue. Returns (added, not in Plex).
    pub fn add(&mut self, files: &[String], at: Where, play: bool) -> Result<(usize, usize)> {
        let mut guard = self.index.lock().map_err(|_| anyhow!("index lock"))?;
        let index = match &mut *guard {
            IndexState::Ready(i) => i,
            IndexState::Loading => bail!("the Plex track list is still loading; try again in a few seconds"),
            IndexState::Failed(why) => bail!("no Plex track list ({why})"),
        };
        let (keys, missing) = lookup(&self.link, index, files)?;
        let root = index.root.clone();
        drop(guard);
        let added = self.link.add(&root, &keys, at, play)?;
        Ok((added.len(), missing.len()))
    }
}

fn hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
        .or_else(|| env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "cli".into())
}

/// `~/x` → `$HOME/x`.
pub fn expand_home(p: &str) -> PathBuf {
    match (p.strip_prefix("~/"), env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(p),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_a_handoff() {
        let tracks = [("a.flac", "1"), ("b.flac", "2"), ("d.flac", "4")];
        let index = Index {
            server: String::new(),
            section: String::new(),
            root: String::new(),
            synced: 0,
            tracks: tracks.iter().map(|(f, k)| ((*f).to_owned(), (*k).to_owned())).collect(),
        };
        let files: Vec<String> = ["a.flac", "b.flac", "c.flac", "d.flac"].iter().map(|f| (*f).to_owned()).collect();
        let keys = |v: &[&str]| v.iter().map(|k| (*k).to_owned()).collect::<Vec<_>>();
        // playing b: start there, position carries over; c isn't in Plex
        assert_eq!(handoff_plan(&index, &files, Some(1)), (keys(&["1", "2", "4"]), 1, true, 1));
        // playing c (not in Plex): start at d, from its beginning
        assert_eq!(handoff_plan(&index, &files, Some(2)), (keys(&["1", "2", "4"]), 2, false, 1));
        // stopped: from the top
        assert_eq!(handoff_plan(&index, &files, None), (keys(&["1", "2", "4"]), 0, false, 1));
        // past the last song Plex has: from the top
        let tail: Vec<String> = ["a.flac", "c.flac"].iter().map(|f| (*f).to_owned()).collect();
        assert_eq!(handoff_plan(&index, &tail, Some(1)), (keys(&["1"]), 0, false, 1));
    }

    #[test]
    fn reads_a_timeline() {
        let xml = r#"<MediaContainer commandID="1">
  <Timeline type="music" itemType="music" state="playing" controllable="playPause,stop" volume="100" shuffle="0" repeat="2" time="392153" duration="681512" key="/library/metadata/41529" ratingKey="41529" playQueueItemID="28831" playQueueID="2083" containerKey="/playQueues/2083"/>
  <Timeline type="video" state="stopped"/>
</MediaContainer>"#;
        let tl = Timeline::parse(xml);
        assert_eq!(tl.state, State::Play);
        assert_eq!(tl.time, Duration::from_millis(392_153));
        assert_eq!(tl.duration, Duration::from_millis(681_512));
        assert_eq!((tl.item, tl.queue, tl.repeat, tl.shuffle), (Some(28831), Some(2083), 2, false));
        let stopped = Timeline::parse(r#"<MediaContainer><Timeline type="music" state="stopped"/></MediaContainer>"#);
        assert_eq!((stopped.state, stopped.item, stopped.queue), (State::Stop, None, None));
        assert_eq!(Timeline::parse("<MediaContainer/>"), Timeline::default());
    }

    #[test]
    fn maps_queue_entries_to_mpd_paths() {
        let m: Value = serde_json::from_str(
            r#"{"playQueueItemID": 28830, "ratingKey": "41528", "title": "Narkopop 1",
                "grandparentTitle": "Gas", "parentTitle": "Narkopop", "parentYear": 2017,
                "index": 1, "parentIndex": 1, "duration": 292000,
                "Media": [{"bitrate": 676, "Part": [{"file": "/srv/Music/GAS/Narkopop/01 Narkopop 1.flac"}]}]}"#,
        )
        .unwrap();
        let it = item_of(&m, "/srv/Music").unwrap();
        assert_eq!(it.song.file, "GAS/Narkopop/01 Narkopop 1.flac");
        assert_eq!((it.song.id, it.rating_key.as_str(), it.bitrate), (Some(28830), "41528", Some(676)));
        assert_eq!(it.song.artist.as_deref(), Some("Gas"), "album artist stands in for the track artist");
        assert_eq!((it.song.date.as_deref(), it.song.track), (Some("2017"), Some(1)));
        assert_eq!(it.song.duration, Duration::from_millis(292_000));
        assert_eq!(relative("/srv/Music", "/elsewhere/x.flac"), "/elsewhere/x.flac");
        assert_eq!(relative("/srv/Music", "/srv/Musical/x.flac"), "/srv/Musical/x.flac", "a whole folder name");
    }

    #[test]
    fn parses_track_pages_with_either_id_type() {
        let page: Page = serde_json::from_str(
            r#"{"MediaContainer": {"size": 2, "Metadata": [
                {"ratingKey": "1", "title": "a", "Media": [{"Part": [{"file": "/m/a.flac"}]}]},
                {"ratingKey": 2, "Media": [{"Part": [{"key": "/x"}]}]}]}}"#,
        )
        .unwrap();
        assert_eq!(page.mc.items.len(), 2);
        assert_eq!(page.mc.items[1].rating_key.0, "2");
        assert_eq!(page.mc.items[0].media[0].parts[0].file.as_deref(), Some("/m/a.flac"));
        assert!(page.mc.items[1].media[0].parts[0].file.is_none());
        let empty: Page = serde_json::from_str(r#"{"MediaContainer": {"size": 0}}"#).unwrap();
        assert!(empty.mc.items.is_empty());
    }

    #[test]
    fn names_players() {
        assert_eq!(Player::from_name("Caldera"), Some(Player::Caldera));
        assert_eq!(Player::from_name("mpd").map(Player::name), Some("MPD"));
        assert_eq!(Player::from_name("vlc"), None);
    }
}
