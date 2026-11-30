//! `~/.config/notmpc/config.toml`. Every setting is optional; the defaults
//! are rmpc's keymap and a theme in the terminal's own palette.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;

use crate::keys::Keymap;
use crate::nc::Color;

#[derive(Clone, Copy, Debug)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub bold: bool,
    pub italic: bool,
}

impl Style {
    const fn fg(fg: Color) -> Self {
        Self { fg, bg: Color::Default, bold: false, italic: false }
    }

    const fn bold(mut self) -> Self {
        self.bold = true;
        self
    }

    const fn on(mut self, bg: Color) -> Self {
        self.bg = bg;
        self
    }
}

#[derive(Clone, Debug)]
pub struct Theme {
    pub text: Style,
    /// Playback state in the footer (`[Playing]`).
    pub state: Style,
    pub title: Style,
    pub artist: Style,
    pub volume: Style,
    pub mode_on: Style,
    pub mode_off: Style,
    pub tab_active: Style,
    pub tab_inactive: Style,
    /// The highlight: the song that's playing, or plays next.
    pub cursor: Style,
    /// The browse cursor's row tint and dotted rails.
    pub browse: Style,
    pub browse_rail: Style,
    /// The song that's playing.
    pub current: Style,
    pub album: Style,
    pub date: Style,
    pub group_header: Style,
    pub dim: Style,
    pub progress_elapsed: Style,
    pub progress_thumb: Style,
    pub progress_track: Style,
    /// start cap, elapsed, thumb, remaining, end cap
    pub progress_symbols: [String; 5],
    /// The header's mode toggles: repeat, random, consume, single, follow.
    pub mode_symbols: [String; 5],
    /// Field names in the Directories preview.
    pub label: Style,
    /// Album artist on queue album headers.
    pub album_artist: Style,
    /// Overlay panels (help, song info, ...): body and border.
    pub panel: Style,
    pub panel_border: Style,
    /// Spectrum gradient stops, bass to treble (RGB). Each bar takes the
    /// colour at its frequency, brighter the taller it is.
    pub visualizer_colors: Vec<Color>,
    pub dir_symbol: String,
    pub song_symbol: String,
}

const BLACK: Color = Color::Palette(0);
const YELLOW: Color = Color::Palette(3);
const BLUE: Color = Color::Palette(4);
const CYAN: Color = Color::Palette(6);
const DARK_GRAY: Color = Color::Palette(8);
/// From the 256-colour grey ramp, which terminal themes leave alone.
const SHADE: Color = Color::Palette(236);
const DARK_SHADE: Color = Color::Palette(235);

impl Default for Theme {
    /// Terminal palette colours, so it follows the terminal's theme, and
    /// symbols any monospace font has.
    fn default() -> Self {
        Self {
            text: Style::fg(Color::Default),
            state: Style::fg(BLUE).bold(),
            title: Style::fg(Color::Default).bold(),
            artist: Style::fg(YELLOW).bold(),
            volume: Style::fg(BLUE),
            mode_on: Style::fg(Color::Default).bold(),
            mode_off: Style::fg(DARK_GRAY),
            tab_active: Style::fg(BLACK).on(BLUE).bold(),
            tab_inactive: Style::fg(Color::Default),
            cursor: Style::fg(BLACK).on(BLUE).bold(),
            browse: Style::fg(Color::Default).on(SHADE),
            browse_rail: Style::fg(CYAN).bold(),
            current: Style::fg(BLUE).bold(),
            album: Style::fg(Color::Default),
            date: Style::fg(YELLOW),
            group_header: Style::fg(BLUE).bold(),
            dim: Style::fg(DARK_GRAY),
            progress_elapsed: Style::fg(BLUE),
            progress_thumb: Style::fg(CYAN),
            progress_track: Style::fg(DARK_GRAY),
            progress_symbols: ["", "━", "●", "─", ""].map(String::from),
            mode_symbols: ["Repeat", "Random", "Consume", "Single", "Follow"].map(String::from),
            label: Style::fg(YELLOW),
            album_artist: Style::fg(CYAN),
            panel: Style::fg(Color::Default).on(DARK_SHADE),
            panel_border: Style::fg(BLUE).on(DARK_SHADE),
            visualizer_colors: palette("aurora").expect("built-in palette"),
            dir_symbol: "▸".into(),
            song_symbol: "♪".into(),
        }
    }
}

/// Settings notmpc changes itself (`~/.local/state/notmpc/state.toml`),
/// kept apart from the hand-edited config. They win over the config.
#[derive(Default, Deserialize, serde::Serialize)]
#[serde(default)]
pub struct State {
    pub visualizer_delay_ms: Option<u64>,
    pub visualizer: Option<bool>,
    /// The Visualizer tab's mode (its name) and colour source.
    pub scene: Option<String>,
    pub scene_cover_colors: Option<bool>,
    /// Which player the transport keys and adds act on: "mpd" or "caldera".
    pub target: Option<String>,
}

impl State {
    fn path() -> Option<PathBuf> {
        env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
            .map(|d| d.join("notmpc/state.toml"))
    }

    pub fn load() -> Self {
        Self::path().and_then(|p| fs::read_to_string(p).ok()).and_then(|t| toml::from_str(&t).ok()).unwrap_or_default()
    }

    /// Loads the state file, applies `change` and saves it; returns
    /// " (saved)" or why not, for a status message.
    pub fn update(change: impl FnOnce(&mut Self)) -> String {
        let mut state = Self::load();
        change(&mut state);
        state.save().map_or_else(|e| format!(" (not saved: {e})"), |()| " (saved)".into())
    }

    fn save(&self) -> Result<()> {
        let path = Self::path().context("no HOME")?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&path, toml::to_string(self)?)?;
        Ok(())
    }
}

/// How the progress bar is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProgressBar {
    /// Braille dots: half-cell steps, a gradient behind the playhead. Only
    /// the cells that change are sent, so it's the cheapest.
    Braille,
    /// A small image, when the terminal has pixel graphics (else braille).
    Pixel,
    /// rmpc's whole-cell bar from `progress_symbols`.
    Symbols,
}

/// How many times cut text scrolls round: a number, `"off"` (0),
/// `"once"` (1) or `"infinite"` (`None`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "CountOrWord")]
pub struct MarqueeCount(pub Option<u32>);

#[derive(Deserialize)]
#[serde(untagged)]
enum CountOrWord {
    Count(u32),
    Word(String),
}

impl TryFrom<CountOrWord> for MarqueeCount {
    type Error = String;
    fn try_from(v: CountOrWord) -> Result<Self, String> {
        match v {
            CountOrWord::Count(n) => Ok(Self(Some(n))),
            CountOrWord::Word(w) => match w.as_str() {
                "off" => Ok(Self(Some(0))),
                "once" => Ok(Self(Some(1))),
                "infinite" => Ok(Self(None)),
                _ => Err(format!("marquee_count: {w:?} isn't a number, \"off\", \"once\" or \"infinite\"")),
            },
        }
    }
}

/// How album art is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArtStyle {
    /// Real pixels where the terminal has them (kitty, sixel), character
    /// cells elsewhere.
    Pixels,
    /// Braille dots following the cover's light and dark, in its colours.
    Braille,
    /// Half blocks: two pixels a cell, in full colour.
    Blocks,
}

/// How the spectrum's bars are drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VisualizerStyle {
    /// Two bars per column in braille dots: twice the detail of blocks,
    /// the same CPU, half the bytes.
    Braille,
    /// A bar per column in eighth blocks, full cells as background.
    Blocks,
    /// Two solid bars per column in Unicode 16 octants (2×4 blocks): the
    /// detail of braille, filled in like blocks. Needs a font or terminal
    /// that draws them (kitty does), and glibc ≥ 2.41 to know their width.
    Octants,
}

/// Which way the header spectrum is mirrored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VisualizerMirror {
    Off,
    /// Bars grow up and down from the middle row.
    Vertical,
    /// Bass in the middle, treble out at both edges.
    Horizontal,
    Both,
}

impl VisualizerMirror {
    pub fn vertical(self) -> bool {
        matches!(self, Self::Vertical | Self::Both)
    }

    pub fn horizontal(self) -> bool {
        matches!(self, Self::Horizontal | Self::Both)
    }
}

/// `[caldera]`: also drive the Caldera music app (Android TV, playing from
/// a Plex server) from notmpc: a Caldera tab, and a key that switches
/// which player the transport keys and adds act on. Off by default.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CalderaConfig {
    pub enabled: bool,
    /// The device running Caldera (its Plex Companion server, port 32500).
    pub host: String,
    /// The Plex server, `http://host:32400`.
    pub pms: String,
    /// A file holding the Plex token.
    pub token_file: String,
    /// The Plex music library's section id (default: the first one).
    pub section: Option<u32>,
    /// Where Plex reads the library that mirrors MPD's music directory
    /// (default: the library's folder, when it has one).
    pub music_root: Option<String>,
}

impl Default for CalderaConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: String::new(),
            pms: String::new(),
            token_file: "~/.config/caldera/plex-token".into(),
            section: None,
            music_root: None,
        }
    }
}

/// What was wrong in a config: (the entry, why).
type Problem = (String, String);

/// The footer message for a config's `problems`, if it has any. The
/// footer cuts what doesn't fit, so the entries' names come first.
fn problems_note(problems: &[Problem]) -> Option<String> {
    match problems {
        [] => None,
        [(what, why)] => Some(format!("config.toml: {what}: {why} (using the default)")),
        many => {
            let names: Vec<&str> = many.iter().map(|(what, _)| what.as_str()).collect();
            let whys: Vec<String> = many.iter().map(|(what, why)| format!("{what}: {why}")).collect();
            Some(format!("config.toml: defaults used for {}. {}", names.join(", "), whys.join("; ")))
        }
    }
}

/// Whether `name` is a top-level config key: parsing it alone fails on its
/// value, not as an unknown field.
fn is_setting(name: &str) -> bool {
    !matches!(toml::from_str::<Config>(&format!("{name} = []")), Err(e) if e.message().starts_with("unknown field"))
}

/// The config file's keys, one to one; anything left out keeps its default.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub volume_step: u8,
    pub seek_step: u32,
    /// The most of the queue tab's width album art may take, in percent;
    /// it takes what a square cover needs to fill the height.
    pub art_width: u32,
    pub art_style: ArtStyle,
    pub group_by_album: bool,
    /// Playback follows the queue cursor (toggle with ToggleFollow).
    pub follow_cursor: bool,
    /// How often to refresh bitrate and position while playing.
    pub status_update_interval_ms: u64,
    pub progress_bar: ProgressBar,
    /// Spectrum behind the header, fed by MPD's `fifo` output.
    pub visualizer: bool,
    pub visualizer_fifo: PathBuf,
    /// How tall the header is while the spectrum shows, in rows above the
    /// progress bar (2 without it); the title and artist / album sit in
    /// the middle and the spectrum fills it and the bar's row.
    pub visualizer_rows: u32,
    pub visualizer_fps: u32,
    pub visualizer_style: VisualizerStyle,
    /// A cap over each bar that marks its recent peak and falls slowly.
    pub visualizer_peaks: bool,
    pub visualizer_mirror: VisualizerMirror,
    /// How far the speakers lag MPD's FIFO (PipeWire buffering). Tuned
    /// live with [ and ], which saves it to the state file.
    pub visualizer_delay_ms: u64,
    /// How fast text too long for its column scrolls on the highlighted
    /// row, in cells per second; 0 truncates it with `…` instead.
    pub marquee_speed: u32,
    /// How many times it scrolls round before stopping at `…`.
    pub marquee_count: MarqueeCount,
    pub caldera: CalderaConfig,
    /// The defaults with `[keys.*]` merged in (see `parse`).
    #[serde(skip)]
    pub keys: Keymap,
    #[serde(skip)]
    pub theme: Theme,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            volume_step: 5,
            seek_step: 5,
            art_width: 60,
            art_style: ArtStyle::Pixels,
            group_by_album: true,
            follow_cursor: true,
            status_update_interval_ms: 1000,
            progress_bar: ProgressBar::Braille,
            visualizer: true,
            visualizer_fifo: env::var_os("XDG_RUNTIME_DIR")
                .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
                .join("mpd/visualizer.fifo"),
            visualizer_rows: 6,
            visualizer_fps: 20,
            visualizer_style: VisualizerStyle::Braille,
            visualizer_peaks: true,
            visualizer_mirror: VisualizerMirror::Off,
            visualizer_delay_ms: 150,
            marquee_speed: 8,
            marquee_count: MarqueeCount(Some(1)),
            caldera: CalderaConfig::default(),
            keys: Keymap::defaults(),
            theme: Theme::default(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum ThemeEntry {
    /// `accent = "#dd6f00"`
    Color(String),
    /// `cursor = { fg = "black", bg = "#dd6f00", bold = true }`
    Style {
        fg: Option<String>,
        bg: Option<String>,
        #[serde(default)]
        bold: bool,
        #[serde(default)]
        italic: bool,
    },
    /// `progress_symbols = [...]`, `mode_symbols = [...]`
    Symbols([String; 5]),
    /// `visualizer_colors = ["#..", ...]`
    List(Vec<String>),
}

impl Config {
    pub fn path() -> Option<PathBuf> {
        env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .map(|d| d.join("notmpc/config.toml"))
    }

    /// Loads the config file if there is one, then the saved state.
    /// Also returns what to tell the user about the file, if anything:
    /// settings it got wrong (each left at its default), or why none of it
    /// could be used.
    pub fn load() -> (Self, Option<String>) {
        let (mut cfg, note) = match Self::load_config() {
            Ok((cfg, problems)) => (cfg, problems_note(&problems)),
            Err(e) => {
                // the reason first: the file's path (the outermost context) is long
                let why: Vec<String> = e.chain().skip(1).map(ToString::to_string).collect();
                let why = if why.is_empty() { e.to_string() } else { why.join(": ") };
                (Self::default(), Some(format!("config.toml ignored: {why}")))
            }
        };
        let state = State::load();
        if let Some(ms) = state.visualizer_delay_ms {
            cfg.visualizer_delay_ms = ms;
        }
        if let Some(on) = state.visualizer {
            cfg.visualizer = on;
        }
        (cfg, note)
    }

    fn load_config() -> Result<(Self, Vec<Problem>)> {
        let Some(path) = Self::path().filter(|p| p.exists()) else {
            return Ok((Self::default(), Vec::new()));
        };
        let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| path.display().to_string())
    }

    /// The config in `text`, and what was wrong in it. Only a file that
    /// isn't TOML at all fails; otherwise each setting, key binding and
    /// theme entry is checked on its own, and a bad one is left at its
    /// default (and listed) without costing the rest.
    fn parse(text: &str) -> Result<(Self, Vec<Problem>)> {
        // toml's own text is several lines with a caret under the spot,
        // too much for the footer: the line and the reason will do
        let mut table: toml::Table = text.parse().map_err(|e: toml::de::Error| {
            let line = e.span().map_or(1, |s| text.get(..s.start).unwrap_or(text).matches('\n').count() + 1);
            anyhow!("line {line}: {}", e.message().trim_end())
        })?;
        let mut problems = Vec::new();
        let keys = table.remove("keys");
        let theme = table.remove("theme");
        let names: Vec<String> = table.keys().cloned().collect();
        for name in names {
            let alone = toml::Table::from_iter([(name.clone(), table[&name].clone())]);
            if let Err(e) = alone.try_into::<Self>() {
                let why = if e.message().starts_with("unknown field") { "not a setting" } else { e.message() };
                problems.push((name.clone(), why.to_owned()));
                table.remove(&name);
            }
        }
        let mut cfg: Self = table.try_into()?;
        cfg.art_width = cfg.art_width.min(90);
        cfg.status_update_interval_ms = cfg.status_update_interval_ms.max(100);
        cfg.visualizer_rows = cfg.visualizer_rows.clamp(2, 12);
        cfg.visualizer_fps = cfg.visualizer_fps.clamp(5, 60);
        cfg.marquee_speed = cfg.marquee_speed.min(60);

        match keys {
            None => {}
            Some(toml::Value::Table(sections)) => {
                for (section, entries) in sections {
                    let toml::Value::Table(entries) = entries else {
                        problems.push((format!("[keys.{section}]"), "expected a table of keys".into()));
                        continue;
                    };
                    let mut good = HashMap::new();
                    for (k, a) in entries {
                        match a {
                            toml::Value::String(a) => {
                                good.insert(k, a);
                            }
                            _ => problems.push((format!("[keys.{section}] {k:?}"), "expected an action name".into())),
                        }
                    }
                    problems.extend(cfg.keys.merge(&section, &good));
                }
            }
            Some(_) => problems.push(("keys".into(), "expected [keys.<section>] tables".into())),
        }
        match theme {
            None => {}
            Some(toml::Value::Table(entries)) => {
                for (name, value) in entries {
                    // TOML puts every key after a `[theme]` header in that
                    // table, so a setting added at the end of the file lands
                    // there.
                    if is_setting(&name) {
                        problems.push((name, "a setting, not a theme entry: move it above [theme]".into()));
                        continue;
                    }
                    let set = value
                        .try_into::<ThemeEntry>()
                        .map_err(|_| anyhow!("expected a colour, a style table or a list"))
                        .and_then(|entry| cfg.theme.set(&name, entry));
                    if let Err(e) = set {
                        problems.push((format!("[theme] {name}"), format!("{e:#}")));
                    }
                }
            }
            Some(_) => problems.push(("theme".into(), "expected a [theme] table".into())),
        }
        let c = &mut cfg.caldera;
        if c.enabled && (c.host.trim().is_empty() || c.pms.trim().is_empty()) {
            problems.push(("[caldera]".into(), "needs host and pms; left off".into()));
            c.enabled = false;
        }
        // Without Caldera nothing about it shows: no tab, no player switch.
        if !cfg.caldera.enabled {
            cfg.keys.drop_caldera();
        }
        Ok((cfg, problems))
    }

    pub fn status_interval(&self) -> Duration {
        Duration::from_millis(self.status_update_interval_ms)
    }

    pub fn visualizer_delay(&self) -> Duration {
        Duration::from_millis(self.visualizer_delay_ms)
    }
}

impl Theme {
    fn set(&mut self, name: &str, entry: ThemeEntry) -> Result<()> {
        if let ("dir_symbol" | "song_symbol", ThemeEntry::Color(sym)) = (name, &entry) {
            *if name == "dir_symbol" { &mut self.dir_symbol } else { &mut self.song_symbol } = sym.clone();
            return Ok(());
        }
        if name == "visualizer_colors" {
            // Terminal palette colours are fine: they're resolved to RGB
            // with the palette notcurses reads at startup.
            let one = |c: &String| match parse_color(c)? {
                Color::Default => bail!("\"default\" has no fixed colour; use #rrggbb or a palette colour"),
                c => Ok(c),
            };
            let colors = match entry {
                ThemeEntry::Color(name) => match palette(&name) {
                    Some(p) => p,
                    None => vec![one(&name).with_context(|| format!("not a palette ({PALETTES}) or a colour"))?],
                },
                ThemeEntry::Style { .. } => bail!("expected a palette name or a list of colours"),
                // a list of exactly five parses as the symbols shape
                ThemeEntry::Symbols(five) => five.iter().map(one).collect::<Result<_>>()?,
                ThemeEntry::List(list) => list.iter().map(one).collect::<Result<_>>()?,
            };
            if colors.is_empty() {
                bail!("need at least one colour");
            }
            self.visualizer_colors = colors;
            return Ok(());
        }
        if name == "progress_symbols" || name == "mode_symbols" {
            let ThemeEntry::Symbols(s) = entry else { bail!("expected a list of 5 strings") };
            *if name == "mode_symbols" { &mut self.mode_symbols } else { &mut self.progress_symbols } = s;
            return Ok(());
        }
        let slot = match name {
            "text" => &mut self.text,
            "state" => &mut self.state,
            "title" => &mut self.title,
            "artist" => &mut self.artist,
            "volume" => &mut self.volume,
            "mode_on" => &mut self.mode_on,
            "mode_off" => &mut self.mode_off,
            "tab_active" => &mut self.tab_active,
            "tab_inactive" => &mut self.tab_inactive,
            "cursor" => &mut self.cursor,
            "browse" => &mut self.browse,
            "browse_rail" => &mut self.browse_rail,
            "current" => &mut self.current,
            "album" => &mut self.album,
            "date" => &mut self.date,
            "group_header" => &mut self.group_header,
            "dim" => &mut self.dim,
            "progress_elapsed" => &mut self.progress_elapsed,
            "progress_thumb" => &mut self.progress_thumb,
            "progress_track" => &mut self.progress_track,
            "label" => &mut self.label,
            "album_artist" => &mut self.album_artist,
            "panel" => &mut self.panel,
            "panel_border" => &mut self.panel_border,

            _ => bail!("unknown theme entry"),
        };
        *slot = match entry {
            ThemeEntry::Color(c) => Style::fg(parse_color(&c)?),
            ThemeEntry::Style { fg, bg, bold, italic } => Style {
                fg: fg.as_deref().map(parse_color).transpose()?.unwrap_or(Color::Default),
                bg: bg.as_deref().map(parse_color).transpose()?.unwrap_or(Color::Default),
                bold,
                italic,
            },
            ThemeEntry::Symbols(_) | ThemeEntry::List(_) => bail!("expected a colour or a style table"),
        };
        Ok(())
    }
}

const PALETTES: &str = "aurora, ember, ocean, sunset, mono";

/// Built-in spectrum palettes, bass to treble.
pub fn palette(name: &str) -> Option<Vec<Color>> {
    let rgb: Vec<u32> = match name {
        "aurora" => vec![0x7b2ff7, 0x2f80ed, 0x12c2a0],
        "ember" => vec![0xdd6f00, 0xe8b100, 0xa7ff04],
        "ocean" => vec![0x0b3d91, 0x1f8fd6, 0x7fe0f0],
        "sunset" => vec![0xc2185b, 0xff6f3c, 0xffc94a],
        "mono" => vec![0x8a8a8a],
        _ => return None,
    };
    Some(rgb.into_iter().map(Color::Rgb).collect())
}

/// `#rrggbb`, `default`, or an rmpc/ratatui colour name, which maps to the
/// terminal's own palette.
pub fn parse_color(s: &str) -> Result<Color> {
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6 {
            return Ok(Color::Rgb(u32::from_str_radix(hex, 16)?));
        }
        bail!("bad colour {s:?}: use #rrggbb");
    }
    let idx = match s.to_ascii_lowercase().replace('-', "_").as_str() {
        "default" | "reset" => return Ok(Color::Default),
        "black" => 0,
        "red" => 1,
        "green" => 2,
        "yellow" => 3,
        "blue" => 4,
        "magenta" => 5,
        "cyan" => 6,
        "gray" | "grey" => 7,
        "dark_gray" | "dark_grey" => 8,
        "light_red" => 9,
        "light_green" => 10,
        "light_yellow" => 11,
        "light_blue" => 12,
        "light_magenta" => 13,
        "light_cyan" => 14,
        "white" => 15,
        other => other.parse::<u8>().map_err(|_| anyhow::anyhow!("unknown colour {s:?}"))?,
    };
    Ok(Color::Palette(idx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::parse_seq;

    /// The config in `text`, or what was wrong with it.
    fn strict(text: &str) -> std::result::Result<Config, Vec<Problem>> {
        match Config::parse(text) {
            Ok((cfg, problems)) if problems.is_empty() => Ok(cfg),
            Ok((_, problems)) => Err(problems),
            Err(e) => Err(vec![("file".into(), e.to_string())]),
        }
    }

    /// `problems` as the footer's "what: why" parts, one per line.
    fn listed(problems: &[Problem]) -> String {
        problems.iter().map(|(what, why)| format!("{what}: {why}\n")).collect()
    }

    #[test]
    fn parses_colors() {
        assert_eq!(parse_color("#dd6f00").unwrap(), Color::Rgb(0xdd6f00));
        assert_eq!(parse_color("yellow").unwrap(), Color::Palette(3));
        assert_eq!(parse_color("dark_gray").unwrap(), Color::Palette(8));
        assert_eq!(parse_color("default").unwrap(), Color::Default);
        assert!(parse_color("#fff").is_err());
    }

    #[test]
    fn visualizer_colours_take_palettes_hex_or_terminal_colours() {
        let viz = |v: &str| strict(&format!("[theme]\nvisualizer_colors = {v}")).map(|c| c.theme.visualizer_colors);
        assert_eq!(viz(r#""mono""#).unwrap(), vec![Color::Rgb(0x8a8a8a)]);
        assert_eq!(
            viz(r##"["2", "light_blue", "#112233"]"##).unwrap(),
            vec![Color::Palette(2), Color::Palette(12), Color::Rgb(0x112233)]
        );
        assert_eq!(viz(r#""cyan""#).unwrap(), vec![Color::Palette(6)], "one colour, not a palette");
        assert!(viz(r#"["default", "2"]"#).is_err());
        assert!(viz(r#""auroraa""#).is_err());
    }

    #[test]
    fn marquee_count_takes_numbers_and_words() {
        let count = |v: &str| strict(&format!("marquee_count = {v}\n")).map(|c| c.marquee_count.0);
        assert_eq!(count("3").unwrap(), Some(3));
        assert_eq!(count("\"off\"").unwrap(), Some(0));
        assert_eq!(count("\"once\"").unwrap(), Some(1));
        assert_eq!(count("\"infinite\"").unwrap(), None);
        assert!(count("\"twice\"").is_err());
        assert_eq!(Config::default().marquee_count.0, Some(1));
    }

    #[test]
    fn a_setting_under_theme_says_where_it_goes() {
        let (_, problems) = Config::parse("[theme]\nvisualizer_style = \"blocks\"\n").unwrap();
        assert!(listed(&problems).contains("visualizer_style: a setting, not a theme entry: move it above [theme]"));
        let (_, problems) = Config::parse("[theme]\nno_such_thing = \"1\"\n").unwrap();
        assert!(listed(&problems).contains("[theme] no_such_thing: unknown theme entry"), "{problems:?}");
        assert!(!is_setting("cursor") && is_setting("marquee_speed"));
    }

    #[test]
    fn a_bad_value_costs_only_its_own_setting() {
        let (cfg, problems) = Config::parse(
            r##"
            visualizer_style = "pixels"
            volume_step = 2
            no_such_key = 1
            art_width = "wide"
            [keys.global]
            "<C-p>" = "NoSuchAction"
            "<C-x>" = "TogglePause"
            [keys.nowhere]
            "a" = "Quit"
            [theme]
            cursor = { fg = "black", bg = "#112233" }
            volume = "not-a-colour"
            visualizer_colors = ["1", "4"]
            title = 7
            "##,
        )
        .unwrap();
        assert_eq!(cfg.volume_step, 2, "good settings still apply");
        assert_eq!(cfg.visualizer_style, VisualizerStyle::Braille, "the bad one is at its default");
        assert_eq!(cfg.art_width, 60);
        assert_eq!(cfg.theme.cursor.bg, Color::Rgb(0x112233));
        assert_eq!(cfg.theme.visualizer_colors.len(), 2);
        assert_eq!(format!("{:?}", cfg.theme.volume), format!("{:?}", Theme::default().volume));
        let ctrl_x = parse_seq("<C-x>").unwrap();
        assert!(cfg.keys.global.contains_key(&ctrl_x), "good keys still apply");
        let all = listed(&problems);
        for what in [
            "visualizer_style: unknown variant `pixels`",
            "no_such_key: not a setting",
            "art_width:",
            "[keys.global] \"<C-p>\"",
            "[keys.nowhere]",
            "[theme] volume",
            "[theme] title: expected a colour",
        ] {
            assert!(all.contains(what), "{what:?} in {all}");
        }
        assert_eq!(problems.len(), 7, "{all}");
    }

    #[test]
    fn only_a_file_that_isnt_toml_is_ignored_whole() {
        let err = Config::parse("volume_step = 2\nart_width = ").unwrap_err().to_string();
        assert!(err.starts_with("line 2: ") && !err.contains('\n'), "{err}");
        assert_eq!(problems_note(&[]), None);
        let p = |what: &str, why: &str| (what.to_owned(), why.to_owned());
        assert_eq!(problems_note(&[p("a", "b")]).unwrap(), "config.toml: a: b (using the default)");
        assert_eq!(
            problems_note(&[p("a", "bad"), p("[theme] c", "worse")]).unwrap(),
            "config.toml: defaults used for a, [theme] c. a: bad; [theme] c: worse"
        );
    }

    #[test]
    fn caldera_is_off_unless_configured() {
        use crate::keys::{Action, Ctx, Lookup};
        let off = strict("").unwrap();
        assert!(!off.caldera.enabled);
        let t = parse_seq("T").unwrap();
        assert!(matches!(off.keys.lookup(Ctx::Global, &t), Lookup::None), "no player switch");
        assert!(matches!(off.keys.lookup(Ctx::Global, &parse_seq("5").unwrap()), Lookup::None), "no tab key");
        let on = strict("[caldera]\nenabled = true\nhost = \"10.0.0.5\"\npms = \"http://10.0.0.2:32400\"\n").unwrap();
        assert!(on.caldera.enabled);
        assert!(matches!(on.keys.lookup(Ctx::Global, &t), Lookup::Action(Action::ToggleTarget)));
        assert_eq!(on.caldera.token_file, "~/.config/caldera/plex-token");
        let (half, problems) = Config::parse("[caldera]\nenabled = true\nhost = \"10.0.0.5\"\n").unwrap();
        assert!(!half.caldera.enabled);
        assert!(listed(&problems).contains("[caldera]: needs host and pms"), "{problems:?}");
        let (_, problems) = Config::parse("[caldera]\nenabled = true\nport = 1\n").unwrap();
        assert!(listed(&problems).contains("caldera:"), "unknown keys are reported: {problems:?}");
    }

    #[test]
    fn example_config_parses() {
        let (_, problems) = Config::parse(include_str!("../config.example.toml")).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
    }

    #[test]
    fn parses_a_config_file() {
        let cfg = Config::parse(
            r##"
            volume_step = 2
            visualizer_rows = 20
            [keys.global]
            "<C-p>" = "TogglePause"
            "s" = "None"
            [theme]
            cursor = { fg = "black", bg = "#112233", bold = true }
            progress_symbols = ["[", "=", ">", "-", "]"]
            mode_symbols = ["R", "Z", "C", "S", "F"]
            "##,
        )
        .unwrap()
        .0;
        assert_eq!(cfg.volume_step, 2);
        assert_eq!(cfg.seek_step, 5, "unset keys keep their defaults");
        assert_eq!(cfg.visualizer_rows, 12, "clamped");
        assert_eq!(cfg.theme.cursor.bg, Color::Rgb(0x112233));
        assert_eq!(cfg.theme.progress_symbols[0], "[");
        assert_eq!(cfg.theme.mode_symbols[4], "F");
        assert!(cfg.keys.global.len() > 20, "skipped fields come from Config::default");
        assert_eq!(listed(&Config::parse("no_such_key = 1").unwrap().1), "no_such_key: not a setting\n");
    }
}
