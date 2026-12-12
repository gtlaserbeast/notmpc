//! The command line besides the UI (see `USAGE`).
//!
//! `add` / `insert` queue files or whole directory trees from a file
//! manager (yazi's `ma` / `mi`). Directories are walked in natural order (`Disc 2` before `Disc 10`,
//! folders and files alike). Files under MPD's music directory are added
//! by their database URI, anything else as `file://` (which MPD allows
//! over a local socket).
//!
//! - add: appends to the queue.
//! - insert: places the songs right after the current one.
//!
//! If MPD is stopped, the first new song starts.
//!
//! `next`, `prev`, `toggle` and `clear` are the plain controls, for key
//! bindings elsewhere (yazi's, a compositor's).
//!
//! With `[caldera]` enabled, all of these act on the player notmpc's
//! `ToggleTarget` key last picked (`notmpc target` shows or sets it).

use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::caldera::{self, Link, Player};
use crate::config::{Config, State};
use crate::enqueue::{Item, Where, enqueue, natural_cmp};
use crate::mpd::{Conn, Song, Status, Target, quote};

pub const USAGE: &str = "\
usage: notmpc                      run the player
       notmpc add PATH...          append files / directory trees to the queue
       notmpc insert PATH...       queue them right after the current song
       notmpc update [DIR] [--wait]
                                   scan the music directory (or DIR) for changes
       notmpc rescan [DIR] [--wait]
                                   same, re-reading unchanged files too
       notmpc next | prev          skip to the next / previous song
       notmpc toggle               play or pause (plays from stopped too)
       notmpc clear                empty the queue
       notmpc albumart [FILE|-]    save the playing song's cover (default: stdout)
                                   exit 2: no cover, 3: nothing playing
       notmpc target [mpd|caldera] show or set the player add/insert/next/prev/
                                   toggle/clear act on (with [caldera] enabled)
       notmpc handoff              replace Caldera's queue with MPD's, carry on
                                   from MPD's song and position, pause MPD and
                                   make Caldera the target
       notmpc config               print an example config with every setting
       notmpc --help | --version

MPD is found as mpc finds it: MPD_HOST, MPD_PORT, else
$XDG_RUNTIME_DIR/mpd/socket, else localhost:6600.";

/// Handles `args` if they name a command; None means run the UI.
pub fn dispatch(args: &[String]) -> Option<Result<ExitCode>> {
    let ok = |r: Result<()>| r.map(|()| ExitCode::SUCCESS);
    let rest = args.get(1..).unwrap_or_default();
    Some(match args.first()?.as_str() {
        "add" => ok(run(Where::End, rest)),
        "insert" => ok(run(Where::Next, rest)),
        "update" => ok(update("update", rest)),
        "rescan" => ok(update("rescan", rest)),
        "next" | "prev" | "toggle" | "clear" => ok(control(args[0].as_str(), rest)),
        "target" => ok(target(rest)),
        "handoff" => ok(handoff(rest)),
        "albumart" => albumart(rest),
        "config" => {
            print!("{}", include_str!("../config.example.toml"));
            Ok(ExitCode::SUCCESS)
        }
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        "-V" | "--version" | "version" => {
            println!("notmpc {}", env!("CARGO_PKG_VERSION"));
            Ok(ExitCode::SUCCESS)
        }
        other => Err(anyhow::anyhow!("unknown command {other:?}\n\n{USAGE}")),
    })
}

/// `update` / `rescan`: starts a database scan, of everything or one
/// directory (relative to the music directory); `--wait` blocks until
/// MPD has finished it.
fn update(cmd: &str, args: &[String]) -> Result<()> {
    let wait = args.iter().any(|a| a == "--wait");
    let dirs: Vec<&String> = args.iter().filter(|a| *a != "--wait").collect();
    let cmd = match dirs.as_slice() {
        [] => cmd.to_owned(),
        [dir] => format!("{cmd} {}", quote(dir.trim_end_matches('/'))),
        _ => bail!("usage: notmpc {cmd} [DIR] [--wait]"),
    };
    let mut conn = Conn::connect(&Target::from_env())?;
    let job = conn.command(&cmd)?.into_iter().find(|(k, _)| k == "updating_db").map(|(_, v)| v);
    let job = job.unwrap_or_else(|| "?".into());
    if !wait {
        eprintln!("notmpc: database update #{job} started");
        return Ok(());
    }
    // MPD runs one scan at a time and queues the rest; ours is done once
    // no scan at or before it is running.
    let ours: u64 = job.parse().unwrap_or(u64::MAX);
    loop {
        let running = conn.command("status")?.into_iter().find(|(k, _)| k == "updating_db");
        match running.and_then(|(_, v)| v.parse::<u64>().ok()) {
            Some(n) if n <= ours => thread::sleep(Duration::from_millis(250)),
            _ => break,
        }
    }
    eprintln!("notmpc: database update #{job} done");
    Ok(())
}

/// `next`, `prev`, `toggle`, `clear`: one MPD command each. `toggle`
/// pauses while playing and otherwise plays, as mpc's does.
fn control(cmd: &str, args: &[String]) -> Result<()> {
    if !args.is_empty() {
        bail!("usage: notmpc {cmd}");
    }
    if let Some(link) = caldera_link()? {
        return caldera_control(&link, cmd);
    }
    let mut conn = Conn::connect(&Target::from_env())?;
    let cmd = match cmd {
        "next" => "next",
        "prev" => "previous",
        "clear" => "clear",
        _ => match Status::parse(&conn.command("status")?).state {
            crate::mpd::State::Play => "pause 1",
            _ => "play",
        },
    };
    conn.command(cmd)?;
    Ok(())
}

/// `albumart [FILE|-]`: the playing song's cover, embedded or `cover.*`,
/// with rmpc's exit codes.
fn albumart(args: &[String]) -> Result<ExitCode> {
    let out = match args {
        [] => None,
        [f] if f == "-" => None,
        [f] => Some(f),
        _ => bail!("usage: notmpc albumart [FILE|-]"),
    };
    if out.is_none() && std::io::stdout().is_terminal() {
        bail!("not writing an image to the terminal; give a FILE or redirect stdout");
    }
    let mut conn = Conn::connect(&Target::from_env())?;
    let status = Status::parse(&conn.command("status")?);
    let song = Song::parse(&conn.command("currentsong")?).filter(|_| status.state != crate::mpd::State::Stop);
    let Some(song) = song else {
        eprintln!("notmpc: nothing playing");
        return Ok(ExitCode::from(3));
    };
    let Some(picture) = conn.picture(&song.file)? else {
        eprintln!("notmpc: no cover for {}", song.file);
        return Ok(ExitCode::from(2));
    };
    match out {
        Some(f) => fs::write(f, &picture).with_context(|| format!("writing {f}"))?,
        None => std::io::stdout().write_all(&picture)?,
    }
    Ok(ExitCode::SUCCESS)
}

const AUDIO: &[&str] = &[
    "flac", "mp3", "ogg", "oga", "opus", "m4a", "mp4", "aac", "wav", "aif", "aiff", "wv", "ape", "dsf", "dff", "mpc",
    "wma",
];

pub fn run(at: Where, paths: &[String]) -> Result<()> {
    if paths.is_empty() {
        bail!("usage: notmpc add|insert PATH...");
    }
    let mut files = Vec::new();
    for p in paths {
        let p = fs::canonicalize(p).with_context(|| format!("{p}: no such file or directory"))?;
        collect(&p, &mut files)?;
    }
    if files.is_empty() {
        bail!("no audio files found");
    }

    let mut conn = Conn::connect(&Target::from_env())?;
    let music_dir = music_dir(&mut conn);
    // By database URI when under the music directory, falling back to
    // file:// (e.g. not scanned yet).
    let items: Vec<Item> = files
        .iter()
        .map(|f| {
            let rel = music_dir.as_deref().and_then(|d| f.strip_prefix(d).ok()).and_then(Path::to_str);
            rel.map(str::to_owned).into_iter().chain([format!("file://{}", f.display())]).collect()
        })
        .collect();
    if let Some(link) = caldera_link()? {
        return caldera_add(&link, &items, at);
    }
    let n = enqueue(&mut conn, &items, at)?.len();
    eprintln!("notmpc: queued {n} song{}", if n == 1 { "" } else { "s" });
    Ok(())
}

/// Caldera's connection when it's the active player; None for MPD.
fn caldera_link() -> Result<Option<Link>> {
    let (cfg, _) = Config::load();
    let caldera = State::load().target.as_deref().and_then(Player::from_name) == Some(Player::Caldera);
    if !cfg.caldera.enabled || !caldera {
        return Ok(None);
    }
    Link::new(&cfg.caldera).map(Some)
}

/// `add` / `insert` for Caldera: the files under MPD's music directory,
/// found in Plex by path.
fn caldera_add(link: &Link, items: &[Item], at: Where) -> Result<()> {
    let files: Vec<String> =
        items.iter().filter_map(|i| i.first()).filter(|f| !f.starts_with("file://")).cloned().collect();
    let outside = items.len() - files.len();
    let mut index = caldera::Index::load(link)?;
    let (keys, missing) = caldera::lookup(link, &mut index, &files)?;
    let n = link.add(&index.root, &keys, at, false)?.len();
    let unknown = missing.len() + outside;
    let note = if unknown > 0 { format!(" ({unknown} not in Plex)") } else { String::new() };
    eprintln!("notmpc: queued {n} song{} on Caldera{note}", if n == 1 { "" } else { "s" });
    Ok(())
}

fn caldera_control(link: &Link, cmd: &str) -> Result<()> {
    match cmd {
        "next" => link.command("playback/skipNext", &[]),
        "prev" => link.command("playback/skipPrevious", &[]),
        "clear" => {
            let tl = link.timeline()?;
            let Some(qid) = tl.queue else { return Ok(()) };
            let (_, root) = link.music_section()?;
            let ids: Vec<u32> =
                link.queue(qid, &root)?.iter().filter_map(|i| i.song.id).filter(|&id| Some(id) != tl.item).collect();
            link.remove(qid, &ids)
        }
        _ => {
            let playing = link.timeline()?.state == crate::mpd::State::Play;
            link.command(if playing { "playback/pause" } else { "playback/play" }, &[])
        }
    }
}

/// `handoff`: MPD's queue to Caldera, from where MPD is; then MPD
/// pauses and Caldera becomes the target.
fn handoff(args: &[String]) -> Result<()> {
    if !args.is_empty() {
        bail!("usage: notmpc handoff");
    }
    let (cfg, _) = Config::load();
    if !cfg.caldera.enabled {
        bail!("[caldera] isn't enabled in config.toml");
    }
    let link = Link::new(&cfg.caldera)?;
    let mut conn = Conn::connect(&Target::from_env())?;
    let files: Vec<String> = Song::parse_list(&conn.command("playlistinfo")?).into_iter().map(|s| s.file).collect();
    let status = Status::parse(&conn.command("status")?);
    let current = status.song_pos.filter(|_| status.state != crate::mpd::State::Stop);
    let mut index = caldera::Index::load(&link)?;
    let (n, missing) = caldera::handoff(&link, &mut index, &files, current, status.elapsed)?;
    if status.state == crate::mpd::State::Play {
        conn.command("pause 1")?;
    }
    let saved = State::update(|s| s.target = Some("caldera".into()));
    let note = if missing > 0 { format!(" ({missing} not in Plex)") } else { String::new() };
    eprintln!("notmpc: sent {n} song{} to Caldera{note}; target: Caldera{saved}", if n == 1 { "" } else { "s" });
    Ok(())
}

/// `target [mpd|caldera]`: prints the active player, or sets it.
fn target(args: &[String]) -> Result<()> {
    let (cfg, _) = Config::load();
    let current = State::load().target.as_deref().and_then(Player::from_name).unwrap_or_default();
    match args {
        [] => {
            let shown = if cfg.caldera.enabled { current } else { Player::Mpd };
            println!("{}", shown.name().to_ascii_lowercase());
            Ok(())
        }
        [name] => {
            let Some(p) = Player::from_name(name) else { bail!("usage: notmpc target [mpd|caldera]") };
            if p == Player::Caldera && !cfg.caldera.enabled {
                bail!("[caldera] isn't enabled in config.toml");
            }
            let saved = State::update(|s| s.target = Some(p.name().to_ascii_lowercase()));
            eprintln!("notmpc: {}{saved}", p.name());
            Ok(())
        }
        _ => bail!("usage: notmpc target [mpd|caldera]"),
    }
}

/// MPD's music directory, canonicalized. Only reported to local clients.
fn music_dir(conn: &mut Conn) -> Option<PathBuf> {
    let pairs = conn.command("config").ok()?;
    let dir = pairs.iter().find(|(k, _)| k == "music_directory")?;
    fs::canonicalize(&dir.1).ok()
}

/// Audio files under `path`, in natural order.
fn collect(path: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if path.is_dir() {
        let mut entries: Vec<PathBuf> = fs::read_dir(path)?.filter_map(|e| e.ok().map(|e| e.path())).collect();
        entries.sort_by(|a, b| natural_cmp(&name(a), &name(b)));
        for e in entries {
            collect(&e, out)?;
        }
    } else if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| AUDIO.contains(&e.to_ascii_lowercase().as_str()))
    {
        out.push(path.to_owned());
    }
    Ok(())
}

fn name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}
