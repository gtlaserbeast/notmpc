//! App state and what each action does. Drawing lives in `ui.rs`; the
//! queue's display state lives in `queue.rs`.

use std::cell::RefCell;
use std::collections::HashSet;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::art::Art;
use crate::browser::{Browser, Entry};
use crate::caldera::{Caldera, Link, Player};
use crate::config::{Config, ProgressBar};
use crate::enqueue::{self, Item, Where};
use crate::keys::{Action, Ctx, Lookup};
use crate::marquee::Marquee;
use crate::meta::Meta;
use crate::mpd::{Ack, Conn, Song, State, Status};
use crate::nc::{Input, Mouse, Nc, OwnedPlane};
use crate::overlay::Overlay;
use crate::pixelbar::PixelBar;
use crate::queue::{Displaced, Queue, Row};
use crate::scene::{Mode as SceneMode, Scene};
use crate::search::{Edit, Search};
use crate::viz::{Bars, Visualizer};

/// Idle subsystems that mean the queue changed / status may have changed.
const QUEUE_EVENTS: &[&str] = &["playlist"];
const STATUS_EVENTS: &[&str] = &["player", "mixer", "options", "playlist", "update"];
const DATABASE_EVENTS: &[&str] = &["database"];
/// Enough to refetch everything.
pub const ALL_EVENTS: &[&str] = &["playlist", "player"];

/// How long a message stays in the footer.
const MESSAGE_TTL: Duration = Duration::from_secs(4);
/// Two clicks on the same row within this count as a double-click.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
/// Rows a mouse wheel step scrolls a list (Directories: moves its cursor).
const WHEEL_ROWS: isize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Queue,
    Directories,
    Search,
    Visualizer,
    /// With `[caldera]` enabled: the Caldera player's queue.
    Caldera,
}

const TABS: [(Tab, &str); 5] = [
    (Tab::Queue, "Queue"),
    (Tab::Directories, "Directories"),
    (Tab::Search, "Search"),
    (Tab::Visualizer, "Visualizer"),
    (Tab::Caldera, "Caldera"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Repeat,
    Random,
    Consume,
    Single,
    Follow,
}

/// Which song list a row belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum List {
    Queue,
    Search,
    Caldera,
}

/// What's under a clickable region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Tab(Tab),
    /// The progress bar's track, starting at `Hit::x`.
    Progress,
    Mode(Mode),
    Row(List, Row),
    /// The fold arrow on an album header.
    Caret(List, usize),
    /// The Search tab's query line.
    SearchInput,
    /// A queue's collapse-all / expand-all button.
    FoldAll(List),
    /// An overlay panel, and one of its lines.
    OverlayPanel,
    OverlayLine(usize),
    /// A Directories entry: column (0 parent, 1 current, 2 preview), index.
    Entry(u8, usize),
    /// The Visualizer tab's mode buttons and colour switch.
    SceneMode(SceneMode),
    SceneColors,
}

/// A clickable region recorded while drawing: `w` cells from (y, x).
#[derive(Clone, Copy, Debug)]
pub struct Hit {
    pub y: u32,
    pub x: u32,
    pub w: u32,
    pub target: Target,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prompt {
    ClearQueue,
    ClearCaldera,
    /// Replace Caldera's queue with MPD's.
    SendToCaldera,
}

pub struct App<'nc> {
    pub(crate) nc: &'nc Nc,
    pub(crate) cfg: Config,
    pub(crate) conn: Conn,
    pub(crate) status: Status,
    pub(crate) song: Option<(Song, Meta)>,
    pub(crate) queue: Queue,
    pub(crate) fetched_at: Instant,
    pub(crate) tab: Tab,
    pub(crate) prompt: Option<Prompt>,
    /// A footer message and when it expires; `None`: at the next key.
    pub(crate) message: Option<(String, Option<Instant>)>,
    /// Why MPD is unreachable, while it is.
    pub(crate) offline: Option<String>,
    /// Rows the queue list showed last frame, for paging.
    pub(crate) list_height: usize,
    /// Clickable regions from the last frame (drawing only has `&self` in
    /// places, hence the RefCell).
    pub(crate) hits: RefCell<Vec<Hit>>,
    last_click: Option<(Instant, Target)>,
    /// Keys typed so far of a multi-key binding (`g` of `gg`).
    pub(crate) pending: Vec<Input>,
    /// Playback follows the highlight (foobar2000-style): the highlighted
    /// song plays next. The highlight sits on the playing song until it's
    /// moved by hand (`PlayNext`, or a click); the browse cursor
    /// (`queue.sel`) moves freely without affecting playback.
    pub(crate) follow: bool,
    /// The highlighted song's id.
    pub(crate) primary: Option<u32>,
    /// The playing song, moved by `retarget` to just before the highlight.
    displaced: Option<Displaced>,
    /// Songs that appeared right after the moved song; see `place_inserted`.
    inserted: Vec<u32>,
    pub(crate) art: Art<'nc>,
    pub(crate) browser: Browser,
    pub(crate) preview_art: Art<'nc>,
    pub(crate) search: Search,
    pub(crate) overlay: Option<Overlay>,
    pub(crate) overlay_plane: Option<OwnedPlane<'nc>>,
    /// The progress bar in pixels; None for the symbol bar.
    pub(crate) pixel_bar: Option<PixelBar<'nc>>,
    pub(crate) viz: Option<Visualizer>,
    /// Whether the spectrum is drawn (`viz` stays alive once started).
    pub(crate) viz_on: bool,
    /// The spectrum's plane and the header's above it; see `layer_header`.
    pub(crate) header_plane: Option<OwnedPlane<'nc>>,
    pub(crate) viz_plane: Option<OwnedPlane<'nc>>,
    /// The header spectrum's bars, and each one's (steps lit, cap, brightness
    /// step) as last drawn.
    pub(crate) viz_bars: Bars,
    pub(crate) viz_shown: Vec<(u32, u32, u8)>,
    /// Scrolls too-long text on highlighted rows.
    pub(crate) marquee: Marquee,
    /// The Visualizer tab's picture, and where it goes.
    pub(crate) scene: Scene<'nc>,
    pub(crate) scene_area: Option<crate::art::Rect>,
    /// With `[caldera]` enabled (and reachable config): the Caldera player.
    pub(crate) caldera: Option<Caldera<'nc>>,
    /// Which player the transport keys, header and adds act on.
    pub(crate) player: Player,
}

impl<'nc> App<'nc> {
    pub fn new(nc: &'nc Nc, cfg: Config, conn: Conn) -> Result<Self> {
        let pixel_bar = if cfg.progress_bar == ProgressBar::Pixel { PixelBar::new(nc) } else { None };
        let marquee = Marquee::new(cfg.marquee_speed, cfg.marquee_count.0);
        let art_style = cfg.art_style;
        let state = crate::config::State::load();
        let scene_mode = state.scene.as_deref().and_then(SceneMode::from_name).unwrap_or(SceneMode::Spectrum);
        let scene = Scene::new(nc, scene_mode, state.scene_cover_colors.unwrap_or(false));
        let (caldera, caldera_err) = match cfg.caldera.enabled.then(|| Link::new(&cfg.caldera)) {
            Some(Ok(link)) => {
                let art = Art::new(nc, crate::art::MAX_PX, art_style);
                (Some(Caldera::new(link, cfg.group_by_album, art)), None)
            }
            Some(Err(e)) => (None, Some(format!("Caldera off: {e:#}"))),
            None => (None, None),
        };
        let player = match state.target.as_deref().and_then(Player::from_name) {
            Some(p) if caldera.is_some() => p,
            _ => Player::Mpd,
        };
        let mut app = Self {
            nc,
            scene,
            scene_area: None,
            marquee,
            queue: Queue::new(cfg.group_by_album),
            follow: cfg.follow_cursor,
            cfg,
            conn,
            status: Status::default(),
            song: None,
            fetched_at: Instant::now(),
            tab: Tab::Queue,
            prompt: None,
            message: None,
            offline: None,
            list_height: 20,
            hits: RefCell::new(Vec::new()),
            last_click: None,
            pending: Vec::new(),
            primary: None,
            displaced: None,
            inserted: Vec::new(),
            art: Art::new(nc, crate::art::MAX_PX, art_style),
            browser: Browser::default(),
            preview_art: Art::new(nc, crate::art::PREVIEW_MAX_PX, art_style),
            search: Search::new(),
            overlay: None,
            overlay_plane: None,
            pixel_bar,
            viz: None,
            viz_on: false,
            header_plane: None,
            viz_plane: None,
            viz_bars: Bars::default(),
            viz_shown: Vec::new(),
            caldera,
            player,
        };
        if let Some(e) = caldera_err {
            app.say_until_key(e);
        }
        if app.cfg.visualizer {
            app.viz_on = true;
            app.listen();
        }
        app.update(ALL_EVENTS)?;
        if let Some(cur) = app.current_pos() {
            app.queue.sel = app.queue.row_of_song(cur);
        }
        Ok(app)
    }

    pub fn is_playing(&self) -> bool {
        self.status.state == State::Play && self.offline.is_none()
    }

    /// The tabs shown: Caldera's only when it's enabled.
    pub fn tabs(&self) -> Vec<(Tab, &'static str)> {
        TABS.iter().copied().filter(|(t, _)| *t != Tab::Caldera || self.caldera.is_some()).collect()
    }

    /// What the current tab shows: the Queue tab shows the active
    /// player's queue, so it's Caldera's while Caldera is the player.
    pub(crate) fn view(&self) -> Tab {
        if self.tab == Tab::Queue && self.active_caldera().is_some() { Tab::Caldera } else { self.tab }
    }

    /// Caldera, when it's the player the keys and header act on.
    pub(crate) fn active_caldera(&self) -> Option<&Caldera<'nc>> {
        self.caldera.as_ref().filter(|_| self.player == Player::Caldera)
    }

    // What the header and footer show: the active player's state.
    pub(crate) fn hud_status(&self) -> &Status {
        self.active_caldera().map_or(&self.status, |c| &c.status)
    }

    pub(crate) fn hud_song(&self) -> Option<&(Song, Meta)> {
        match self.active_caldera() {
            Some(c) => c.song.as_ref(),
            None => self.song.as_ref(),
        }
    }

    pub(crate) fn hud_queue(&self) -> &Queue {
        self.active_caldera().map_or(&self.queue, |c| &c.queue)
    }

    /// Why the active player can't be reached, and its name.
    pub(crate) fn hud_offline(&self) -> Option<(&'static str, &str)> {
        match self.active_caldera() {
            Some(c) => c.offline.as_deref().map(|w| ("Caldera", w)),
            None => self.offline.as_deref().map(|w| ("MPD", w)),
        }
    }

    pub(crate) fn hud_playing(&self) -> bool {
        self.active_caldera().map_or_else(|| self.is_playing(), Caldera::playing)
    }

    /// The active player's song, by queue position.
    pub(crate) fn hud_current_pos(&self) -> Option<usize> {
        match self.active_caldera() {
            Some(c) => c.status.song_id.and_then(|id| c.queue.pos_of_id(id)),
            None => self.current_pos(),
        }
    }

    /// Forces every image to be re-sent on the next draw. notcurses clears
    /// the screen on a resize, and kitty drops its images with it, even
    /// when the size didn't change and so nothing would be redrawn.
    pub fn forget_images(&mut self) {
        self.art.hide();
        self.preview_art.hide();
        if let Some(c) = self.caldera.as_mut() {
            c.art.hide();
        }
        if let Some(bar) = self.pixel_bar.as_mut() {
            bar.hide();
        }
        self.scene.forget();
    }

    /// Reads MPD's FIFO while the header spectrum or the Visualizer tab
    /// shows, and not otherwise. The reader starts on first need and
    /// stays for the session (two would split the FIFO's data).
    pub(crate) fn listen(&mut self) {
        let want = self.viz_on || self.tab == Tab::Visualizer;
        match &self.viz {
            Some(viz) => viz.set_reading(want),
            None if want => {
                self.viz = Some(Visualizer::new(self.cfg.visualizer_fifo.clone(), self.cfg.visualizer_delay()));
            }
            None => {}
        }
    }

    /// How long the main loop may wait for input: until the screen next
    /// changes by itself (a visualizer frame, the clock's next second, a
    /// search or preview due, a message expiring, text scrolling), at most
    /// a second.
    pub fn frame_interval(&self) -> Duration {
        // wake just after a deadline, not just before it
        const MARGIN: Duration = Duration::from_millis(2);
        let mut wait = Duration::from_secs(1);
        let live = self.viz.as_ref().is_some_and(Visualizer::live);
        let scene = self.tab == Tab::Visualizer && self.overlay.is_none() && self.scene.moving(live);
        if (self.viz_on && (live || self.viz_bars.moving())) || scene {
            wait = wait.min(Duration::from_secs(1) / self.cfg.visualizer_fps);
        }
        if let Some(step) = self.marquee.next_step() {
            wait = wait.min(step + MARGIN);
        }
        if self.hud_playing() {
            let into = Duration::from_nanos(self.elapsed().subsec_nanos().into());
            wait = wait.min(Duration::from_secs(1) - into + MARGIN);
        }
        let now = Instant::now();
        let deadlines = [
            self.search.settles_at().filter(|_| self.tab == Tab::Search),
            self.browser.settles_at().filter(|_| self.tab == Tab::Directories),
            self.message.as_ref().and_then(|(_, until)| *until).filter(|_| self.current_message().is_some()),
        ];
        for d in deadlines.into_iter().flatten() {
            wait = wait.min(d.saturating_duration_since(now) + MARGIN);
        }
        wait
    }

    /// What changes on screen with time alone, apart from the visualizer.
    pub fn clock(&self) -> (u64, bool, Option<(u64, Option<usize>)>) {
        (self.elapsed().as_secs(), self.current_message().is_some(), self.marquee.step())
    }

    /// Refetches whatever the idle subsystems in `changed` affect.
    pub fn update<S: AsRef<str>>(&mut self, changed: &[S]) -> Result<()> {
        let any = |set: &[&str]| changed.iter().any(|c| set.contains(&c.as_ref()));
        if any(QUEUE_EVENTS) {
            self.fetch_queue()?;
            self.place_inserted()?;
        }
        if any(STATUS_EVENTS) {
            let before = self.status.song_id;
            self.status = Status::parse(&self.conn.command("status")?);
            self.song = Song::parse(&self.conn.command("currentsong")?).map(|s| {
                let m = Meta::of(&s);
                (s, m)
            });
            self.fetched_at = Instant::now();
            // A cover that won't load mustn't hold up the rest.
            if let Err(e) = self.art.load(&mut self.conn, self.song.as_ref().map(|(s, _)| s.file.as_str())) {
                self.say(format!("cover: {e:#}"));
            }

            let song_changed = self.status.song_id != before;
            // The moved song is done playing, or following no longer applies.
            if self.displaced.is_some_and(|d| Some(d.id) != self.status.song_id) || !self.can_follow() {
                self.restore()?;
            }
            // The highlight rides along with playback until moved by hand.
            if self.follow && (song_changed || !self.can_follow()) {
                self.primary = self.status.song_id;
            }
        }
        if any(DATABASE_EVENTS) && self.browser.is_open() {
            self.browser.refresh(&mut self.conn)?;
        }
        if self.follow && !self.primary.is_some_and(|id| self.queue.pos_of_id(id).is_some()) {
            self.primary = self.status.song_id;
        }
        Ok(())
    }

    fn fetch_queue(&mut self) -> Result<()> {
        let known: HashSet<u32> = self.queue.songs.iter().filter_map(|s| s.id).collect();
        let songs = Song::parse_list(&self.conn.command("playlistinfo")?);
        // Songs inserted right after the moved (playing) song were meant to
        // play next (`notmpc insert`, `mpc insert`). See `place_inserted`.
        if let Some(d) = self.displaced
            && let Some(m) = songs.iter().position(|s| s.id == Some(d.id))
        {
            let fresh: Vec<u32> = songs[m + 1..].iter().map_while(|s| s.id.filter(|id| !known.contains(id))).collect();
            if !fresh.is_empty() {
                self.inserted = fresh;
            }
        }
        self.queue.set_songs(songs, self.displaced);
        Ok(())
    }

    /// Someone inserted songs to play next while the playing song was moved
    /// for following: that wins over the cursor. Put the playing song back
    /// home and the new songs right after it.
    fn place_inserted(&mut self) -> Result<()> {
        let fresh = std::mem::take(&mut self.inserted);
        if fresh.is_empty() {
            return Ok(());
        }
        self.restore()?;
        let Some(cur) = self.status.song_id.and_then(|id| self.queue.pos_of_id(id)) else { return Ok(()) };
        let cmds: Vec<String> =
            fresh.iter().enumerate().map(|(k, id)| format!("moveid {id} {}", cur + 1 + k)).collect();
        self.conn.command_list(&cmds)?;
        self.fetch_queue()
    }

    /// Called every loop iteration; true if it changed what's on screen.
    pub fn tick(&mut self) -> Result<bool> {
        let mut changed = false;
        // a little early, so polls ride the clock's wakeups
        let due = self.cfg.status_interval().saturating_sub(Duration::from_millis(100));
        if self.is_playing() && self.fetched_at.elapsed() >= due {
            self.poll_status()?;
            changed = true;
        }
        if self.tab == Tab::Search {
            changed |= self.search.settle(&mut self.conn)?;
        }
        if self.tab == Tab::Directories && self.browser.moved_at.is_some() {
            if let Some((key, cover)) = self.browser.settle(&mut self.conn)? {
                self.preview_art.set(&key, cover.as_deref());
            }
            changed |= self.browser.moved_at.is_none();
        }
        if let Some(c) = self.caldera.as_mut()
            && c.drain()
        {
            changed = true;
            // The same files as MPD's, so MPD has their covers; one it
            // doesn't know just shows none.
            let file = c.song.as_ref().map(|(s, _)| s.file.clone());
            let _ = c.art.load(&mut self.conn, file.as_deref());
        }
        Ok(changed)
    }

    /// MPD announces song and state changes but not the bitrate, which
    /// varies as it plays (like rmpc, poll it). Only same-song fields are
    /// taken: song changes go through `update` so following sees them.
    fn poll_status(&mut self) -> Result<()> {
        let new = Status::parse(&self.conn.command("status")?);
        if new.song_id == self.status.song_id && new.state == self.status.state {
            self.status.bitrate = new.bitrate;
            self.status.audio = new.audio;
            self.status.elapsed = new.elapsed;
        }
        self.fetched_at = Instant::now();
        Ok(())
    }

    /// Following only makes sense when MPD plays the queue in order.
    fn can_follow(&self) -> bool {
        let s = &self.status;
        self.follow && !s.random && !s.single && s.state != State::Stop
    }

    /// The playing song's queue position, looked up by id: MPD's reported
    /// position goes stale while songs are being moved.
    pub fn current_pos(&self) -> Option<usize> {
        self.status.song_id.and_then(|id| self.queue.pos_of_id(id))
    }

    /// Makes the highlighted song play next, foobar2000-style, without
    /// interrupting the current one and keeping the queue's order: the
    /// playing song moves to just before it (MPD then flows into it
    /// gaplessly and continues from there), and moves back home once the
    /// next song starts. The display always shows the original order.
    fn retarget(&mut self) -> Result<()> {
        if !self.can_follow() {
            return Ok(());
        }
        let (Some(cur_id), Some(target_id)) = (self.status.song_id, self.primary) else {
            return Ok(());
        };
        self.fetch_queue()?;
        let (Some(cur), Some(target)) = (self.queue.pos_of_id(cur_id), self.queue.pos_of_id(target_id)) else {
            return Ok(());
        };
        let Some(to) = self.queue.follow_to(cur, target) else {
            return self.restore();
        };
        if self.displaced.is_none() {
            self.displaced = Some(self.queue.displaced_from(cur));
        }
        if to != cur {
            self.mpd(&format!("moveid {cur_id} {to}"))?;
        }
        self.fetch_queue()
    }

    /// Moves the displaced song back to its home position.
    fn restore(&mut self) -> Result<()> {
        let Some(d) = self.displaced.take() else { return Ok(()) };
        self.fetch_queue()?;
        let (Some(m), Some(to)) = (self.queue.pos_of_id(d.id), self.queue.home_of(d)) else { return Ok(()) };
        if to != m {
            self.mpd(&format!("moveid {} {to}", d.id))?;
        }
        self.fetch_queue()
    }

    /// Moves the highlight to the browse cursor's song (an album header
    /// means its first song), which then plays next. With following off,
    /// moves that song to right after the current one instead.
    fn play_next(&mut self) -> Result<()> {
        let Some(id) = self.queue.selected_first_song().and_then(|q| self.queue.songs[q].id) else {
            return Ok(());
        };
        if self.follow {
            if !self.can_follow() {
                self.say("the highlight can't lead playback in random or single mode, or while stopped");
                return Ok(());
            }
            self.primary = Some(id);
            return self.retarget();
        }
        if let Some(cur) = self.current_pos()
            && Some(id) != self.status.song_id
        {
            let from = self.queue.pos_of_id(id).unwrap_or(cur);
            let to = if from > cur { cur + 1 } else { cur };
            self.mpd(&format!("moveid {id} {to}"))?;
        }
        Ok(())
    }

    /// The active player's elapsed time, advanced locally between fetches
    /// while playing.
    pub fn elapsed(&self) -> Duration {
        if let Some(c) = self.active_caldera() {
            return c.elapsed();
        }
        let e = match self.status.state {
            State::Play if self.offline.is_none() => self.status.elapsed + self.fetched_at.elapsed(),
            _ => self.status.elapsed,
        };
        if self.status.duration.is_zero() { e } else { e.min(self.status.duration) }
    }

    pub fn say(&mut self, msg: impl Into<String>) {
        self.message = Some((msg.into(), Some(Instant::now() + MESSAGE_TTL)));
    }

    /// A message that stays until the next key, for one that mustn't be
    /// missed.
    pub fn say_until_key(&mut self, msg: impl Into<String>) {
        self.message = Some((msg.into(), None));
    }

    pub fn current_message(&self) -> Option<&str> {
        self.message.as_ref().filter(|(_, until)| until.is_none_or(|t| Instant::now() < t)).map(|(m, _)| m.as_str())
    }

    /// Runs an MPD command; a server-side refusal becomes a footer message
    /// instead of an error.
    fn mpd(&mut self, cmd: &str) -> Result<()> {
        match self.conn.command(cmd) {
            Err(e) if e.is::<Ack>() => {
                self.say(e.to_string());
                Ok(())
            }
            r => r.map(drop),
        }
    }

    /// Returns false to quit.
    pub fn handle(&mut self, input: Input) -> Result<bool> {
        if matches!(self.message, Some((_, None))) {
            self.message = None;
        }
        if self.overlay.is_some() {
            self.handle_overlay(input)?;
            return Ok(true);
        }
        if let Some(prompt) = self.prompt.take() {
            if input.id == 'y' as u32 && !input.ctrl {
                match prompt {
                    Prompt::ClearQueue => {
                        self.displaced = None;
                        self.mpd("clear")?;
                    }
                    Prompt::ClearCaldera => self.caldera_clear(),
                    Prompt::SendToCaldera => self.send_to_caldera()?,
                }
            }
            return Ok(true);
        }
        if self.tab == Tab::Search && self.search.editing && self.pending.is_empty() {
            match self.search.edit(input) {
                Edit::Consumed => return Ok(true),
                Edit::Submit => {
                    self.search.run(&mut self.conn)?;
                    self.search.editing = false;
                    return Ok(true);
                }
                Edit::Leave => {
                    self.search.editing = false;
                    return Ok(true);
                }
                Edit::Pass => {}
            }
        }
        let ctx = match self.view() {
            Tab::Queue => Ctx::Queue,
            Tab::Directories => Ctx::List,
            // While typing a query only global keys apply (Tab, ...).
            Tab::Search if self.search.editing => Ctx::Global,
            Tab::Search => Ctx::List,
            Tab::Visualizer => Ctx::List,
            Tab::Caldera => Ctx::Queue,
        };
        self.pending.push(input);
        let action = match self.cfg.keys.lookup(ctx, &self.pending) {
            Lookup::Action(a) => Some(a.clone()),
            Lookup::Prefix => return Ok(true),
            // A key that doesn't continue the sequence starts a new one.
            Lookup::None if self.pending.len() > 1 => {
                self.pending.clear();
                return self.handle(input);
            }
            Lookup::None => None,
        };
        self.pending.clear();
        match action {
            Some(a) => self.act(a),
            None => Ok(true),
        }
    }

    /// Keys while a panel is open: move, toggle (outputs), close. Nothing
    /// else, so `q` closes the panel rather than quitting.
    fn handle_overlay(&mut self, input: Input) -> Result<()> {
        use Action::*;
        self.pending.push(input);
        let action = match self.cfg.keys.lookup(Ctx::List, &self.pending) {
            Lookup::Prefix => return Ok(()),
            Lookup::Action(a) => Some(a.clone()),
            Lookup::None => None,
        };
        self.pending.clear();
        let page = self.overlay_rows().max(1) as isize;
        let Some(o) = self.overlay.as_mut() else { return Ok(()) };
        match action {
            Some(Up) => o.move_by(-1, page as usize),
            Some(Down) => o.move_by(1, page as usize),
            Some(UpHalf) => o.move_by(-page / 2, page as usize),
            Some(DownHalf) => o.move_by(page / 2, page as usize),
            Some(PageUp) => o.move_by(-page, page as usize),
            Some(PageDown) => o.move_by(page, page as usize),
            Some(Top) => o.move_by(isize::MIN / 2, page as usize),
            Some(Bottom) => o.move_by(isize::MAX / 2, page as usize),
            Some(Confirm | Select) => self.toggle_output()?,
            _ if input.id == crate::nc::key::ESC || (input.id == 'q' as u32 && !input.ctrl) => self.overlay = None,
            Some(Close | Quit | ShowHelp | ShowInfo | ShowCurrentSongInfo | ShowOutputs | ShowDecoders) => {
                self.overlay = None;
            }
            _ => {}
        }
        Ok(())
    }

    /// Toggles the output selected in the outputs panel, then shows what
    /// MPD actually did (it may refuse).
    fn toggle_output(&mut self) -> Result<()> {
        let Some(cmd) = self.overlay.as_ref().and_then(Overlay::toggle) else { return Ok(()) };
        self.mpd(&cmd)?;
        let fresh = Overlay::outputs(&mut self.conn)?;
        if let Some(o) = self.overlay.as_mut() {
            o.reload_outputs(fresh);
        }
        Ok(())
    }

    /// Lines an overlay panel shows (set while drawing).
    fn overlay_rows(&self) -> usize {
        let (rows, _) = self.nc.stdplane().dim_yx();
        rows.saturating_sub(8) as usize
    }

    /// The file under the current tab's cursor, for "song info".
    fn selected_file(&self) -> Option<String> {
        match self.view() {
            Tab::Queue => self.queue.selected_first_song().map(|q| self.queue.songs[q].file.clone()),
            Tab::Search => {
                let r = &self.search.results;
                r.selected_first_song().map(|q| r.songs[q].file.clone())
            }
            Tab::Directories => match self.browser.selected() {
                Some(Entry::Song(s, _)) => Some(s.file.clone()),
                _ => None,
            },
            Tab::Visualizer => self.song.as_ref().map(|(s, _)| s.file.clone()),
            Tab::Caldera => {
                self.caldera.as_ref().and_then(|c| c.queue.selected_first_song().map(|q| c.queue.songs[q].file.clone()))
            }
        }
    }

    fn act(&mut self, action: Action) -> Result<bool> {
        use Action::*;
        match action {
            ShowHelp => {
                self.overlay = Some(Overlay::help(&self.cfg.keys));
                return Ok(true);
            }
            ShowCurrentSongInfo | ShowInfo => {
                let file = if action == ShowInfo {
                    self.selected_file()
                } else {
                    self.hud_song().map(|(s, _)| s.file.clone())
                };
                match file {
                    Some(f) => self.overlay = Some(Overlay::info(&mut self.conn, &f)?),
                    None => self.say("no song there"),
                }
                return Ok(true);
            }
            ShowOutputs => {
                self.overlay = Some(Overlay::outputs(&mut self.conn)?);
                return Ok(true);
            }
            ShowDecoders => {
                self.overlay = Some(Overlay::decoders(&mut self.conn)?);
                return Ok(true);
            }
            _ => {}
        }
        if self.tab == Tab::Directories && self.act_dirs(&action)? {
            return Ok(true);
        }
        if self.tab == Tab::Visualizer && self.act_scene(&action) {
            return Ok(true);
        }
        if self.tab == Tab::Search && self.act_search(&action)? {
            return Ok(true);
        }
        if self.view() == Tab::Caldera && self.act_caldera_list(&action) {
            return Ok(true);
        }
        if self.active_caldera().is_some() && self.act_caldera_player(&action) {
            return Ok(true);
        }
        if let Some(by) = action.list_step(self.page()) {
            self.queue.move_sel(by);
            return Ok(true);
        }
        let s = &self.status;
        let step = self.cfg.volume_step;
        match action {
            Quit => {
                // Put the song follow-mode moved back, or the queue stays
                // reordered for every other client.
                let _ = self.restore();
                return Ok(false);
            }
            TogglePause => {
                let cmd = if s.state == State::Play { "pause 1" } else { "play" };
                self.mpd(cmd)?;
            }
            Stop => self.mpd("stop")?,
            NextTrack => self.mpd("next")?,
            PreviousTrack => {
                // "previous" means the song before it in the real order
                self.restore()?;
                self.mpd("previous")?;
            }
            SeekForward => self.mpd(&format!("seekcur +{}", self.cfg.seek_step))?,
            SeekBack => self.mpd(&format!("seekcur -{}", self.cfg.seek_step))?,
            VolumeUp | VolumeDown => match s.volume {
                Some(v) => {
                    let v = if action == VolumeUp { v.saturating_add(step).min(100) } else { v.saturating_sub(step) };
                    self.mpd(&format!("setvol {v}"))?;
                }
                None => self.say("MPD has no mixer"),
            },
            ToggleRepeat => self.mpd(&format!("repeat {}", u8::from(!s.repeat)))?,
            ToggleRandom => self.mpd(&format!("random {}", u8::from(!s.random)))?,
            ToggleSingle => self.mpd(&format!("single {}", u8::from(!s.single)))?,
            ToggleConsume => self.mpd(&format!("consume {}", u8::from(!s.consume)))?,
            ToggleVisualizer => {
                self.viz_on = !self.viz_on;
                self.listen();
                let on = self.viz_on;
                let saved = crate::config::State::update(|s| s.visualizer = Some(on));
                self.say(format!("visualizer {}{saved}", if on { "on" } else { "off" }));
            }
            VisualizerDelayDown | VisualizerDelayUp => {
                let showing = self.viz_on || self.tab == Tab::Visualizer;
                let Some(viz) = self.viz.as_mut().filter(|_| showing) else {
                    self.say("the visualizer is off");
                    return Ok(true);
                };
                const STEP: i64 = 5;
                let ms = viz.delay().as_millis() as i64 + if action == VisualizerDelayUp { STEP } else { -STEP };
                let ms = ms.clamp(0, 2000) as u64;
                viz.set_delay(Duration::from_millis(ms));
                let saved = crate::config::State::update(|s| s.visualizer_delay_ms = Some(ms));
                self.say(format!("visualizer delay {ms} ms{saved}"));
            }
            ToggleFollow => {
                self.follow = !self.follow;
                if self.follow {
                    self.primary = self.status.song_id;
                } else {
                    self.restore()?;
                    self.primary = None;
                }
                self.say(if self.follow { "playback follows the highlight" } else { "playback follows the queue" });
            }
            NextTab | PreviousTab => {
                let tabs = self.tabs();
                let i = tabs.iter().position(|(t, _)| *t == self.tab).unwrap_or(0);
                let n = tabs.len();
                let i = if action == NextTab { (i + 1) % n } else { (i + n - 1) % n };
                self.set_tab(tabs[i].0)?;
            }
            SwitchToTab(name) => match self.tabs().into_iter().find(|(_, label)| label.eq_ignore_ascii_case(&name)) {
                Some((t, _)) => self.set_tab(t)?,
                None => self.say(format!("no tab named {name:?}")),
            },
            ToggleTarget => self.toggle_player(),
            SendToCaldera => match &self.caldera {
                None => self.say("Caldera isn't enabled"),
                Some(_) if self.queue.songs.is_empty() => self.say("MPD's queue is empty"),
                Some(_) => self.prompt = Some(Prompt::SendToCaldera),
            },
            // `/` outside Search: go there and type
            EnterSearch => {
                self.set_tab(Tab::Search)?;
                self.search.editing = true;
            }
            Update => {
                self.mpd("update")?;
                self.say("updating database…");
            }
            Rescan => {
                self.mpd("rescan")?;
                self.say("rescanning database…");
            }

            Left => self.queue.collapse_selected(),
            Right => self.queue.expand_selected(),
            CollapseAll => self.queue.set_all_collapsed(true),
            ExpandAll => self.queue.set_all_collapsed(false),
            Confirm | Play => self.play_selected()?,
            Delete => self.delete()?,
            DeleteAll => self.prompt = Some(Prompt::ClearQueue),
            MoveUp | MoveDown => self.move_song(action == MoveUp)?,
            JumpToCurrent => {
                if let Some(cur) = self.current_pos() {
                    self.queue.sel = self.queue.row_of_song(cur);
                }
            }
            PlayNext => self.play_next()?,
            Shuffle => {
                self.displaced = None;
                self.mpd("shuffle")?;
            }
            Select => self.queue.toggle_mark_selected(),
            InvertSelection => self.queue.invert_marks(),
            Close => self.queue.marked.clear(),
            PaneUp | PaneDown | PaneLeft | PaneRight | Unbind => {}
            other => self.say(format!("{other:?} isn't implemented yet")),
        }
        Ok(true)
    }

    /// Rows a page-up/down moves.
    fn page(&self) -> isize {
        self.list_height.max(2) as isize
    }

    fn play_selected(&mut self) -> Result<()> {
        if let Some(id) = self.queue.selected_first_song().and_then(|q| self.queue.songs[q].id) {
            self.mpd(&format!("playid {id}"))?;
        }
        Ok(())
    }

    /// Deletes the marked songs, or what's under the cursor (a song, or a
    /// whole album on its header).
    fn delete(&mut self) -> Result<()> {
        let ids: Vec<u32> = if self.queue.marked.is_empty() {
            self.queue.selected_songs().iter().filter_map(|&q| self.queue.songs[q].id).collect()
        } else {
            self.queue.marked.drain().collect()
        };
        let cmds: Vec<String> = ids.iter().map(|id| format!("deleteid {id}")).collect();
        match self.conn.command_list(&cmds) {
            Err(e) if e.is::<Ack>() => self.say(e.to_string()),
            r => r?,
        }
        Ok(())
    }

    /// Swaps the cursor's song with its neighbour in the real queue order.
    fn move_song(&mut self, up: bool) -> Result<()> {
        self.restore()?;
        let Some(Row::Song(q)) = self.queue.selected() else { return Ok(()) };
        let Some(id) = self.queue.songs[q].id else { return Ok(()) };
        let to = if up { q.checked_sub(1) } else { Some(q + 1).filter(|&p| p < self.queue.songs.len()) };
        if let Some(to) = to {
            self.mpd(&format!("moveid {id} {to}"))?;
            self.fetch_queue()?;
        }
        Ok(())
    }

    fn set_tab(&mut self, tab: Tab) -> Result<()> {
        if self.tab == Tab::Visualizer && tab != Tab::Visualizer {
            self.scene.hide();
        }
        self.tab = tab;
        self.listen();
        // Arriving at an empty search: start typing straight away.
        if tab == Tab::Search && self.search.is_empty_query() {
            self.search.editing = true;
        }
        if tab == Tab::Directories && !self.browser.is_open() {
            self.browser.open_root(&mut self.conn)?;
        }
        if self.view() == Tab::Caldera
            && let Some(c) = &self.caldera
        {
            c.poller.wake();
        }
        Ok(())
    }

    /// Visualizer-tab actions: left and right change the mode, select or
    /// confirm switch the colours. Returns false for the rest.
    fn act_scene(&mut self, action: &Action) -> bool {
        match action {
            Action::Left | Action::Right => {
                let mode = self.scene.mode.step(if *action == Action::Left { -1 } else { 1 });
                self.set_scene_mode(mode);
            }
            Action::Select | Action::Confirm => self.toggle_scene_colors(),
            _ => return false,
        }
        true
    }

    pub(crate) fn set_scene_mode(&mut self, mode: SceneMode) {
        self.scene.set_mode(mode);
        let _ = crate::config::State::update(|s| s.scene = Some(mode.name().to_owned()));
    }

    pub(crate) fn toggle_scene_colors(&mut self) {
        let on = !self.scene.cover_colors;
        self.scene.set_cover_colors(on);
        let saved = crate::config::State::update(|s| s.scene_cover_colors = Some(on));
        self.say(format!("visualizer colours from the {}{saved}", if on { "cover" } else { "theme" }));
    }

    /// Directories-tab actions. Returns false for ones it doesn't handle
    /// (global keys like play/pause fall through).
    fn act_dirs(&mut self, action: &Action) -> Result<bool> {
        use Action::*;
        if let Some(by) = action.list_step(self.page()) {
            self.browser.move_sel(by);
            return Ok(true);
        }
        let b = &mut self.browser;
        match action {
            Left => b.up(),
            Right => _ = b.enter(&mut self.conn)?,
            Confirm => {
                if !b.enter(&mut self.conn)?
                    && let Some(Entry::Song(s, _)) = b.selected()
                {
                    // Enter on a song: queue it and play it now.
                    let item = vec![s.file.clone()];
                    self.enqueue(&[item], Where::End, true)?;
                }
            }
            Add | PlayNext => {
                let targets = b.targets();
                self.queue_uris(&targets, if *action == Add { Where::End } else { Where::Next })?;
            }
            AddAll => {
                let all: Vec<String> = b.current().entries.iter().map(|e| e.uri().to_owned()).collect();
                self.queue_uris(&all, Where::End)?;
            }
            Select => b.toggle_mark_selected(),
            InvertSelection => b.invert_marks(),
            Close => b.marked.clear(),
            // C on Directories: open the playing song's folder.
            JumpToCurrent => {
                if let Some((s, _)) = &self.song {
                    let uri = s.file.clone();
                    self.browser.reveal(&mut self.conn, &uri)?;
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Queues songs under each database URI (folders recursively, natural
    /// order); clears marks.
    fn queue_uris(&mut self, uris: &[String], at: Where) -> Result<()> {
        let mut items: Vec<Item> = Vec::new();
        for u in uris {
            items.extend(enqueue::db_songs(&mut self.conn, u)?.into_iter().map(|f| vec![f]));
        }
        self.enqueue(&items, at, false)?;
        self.browser.marked.clear();
        Ok(())
    }

    /// Adds `items` (`at` the end or next), optionally playing the first
    /// right away, and says so in the footer.
    fn enqueue(&mut self, items: &[Item], at: Where, play: bool) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        if self.active_caldera().is_some() {
            self.caldera_enqueue(items, at, play);
            return Ok(());
        }
        // Insert positions are relative to the real order.
        self.restore()?;
        let ids = enqueue::enqueue(&mut self.conn, items, at)?;
        if play && let Some(id) = ids.first() {
            self.mpd(&format!("playid {id}"))?;
        }
        self.say_queued(ids.len(), at);
        Ok(())
    }

    /// Search-tab actions on the results. Returns false for ones it
    /// doesn't handle.
    fn act_search(&mut self, action: &Action) -> Result<bool> {
        use Action::*;
        if let Some(by) = action.list_step(self.page()) {
            self.search.results.move_sel(by);
            return Ok(true);
        }
        let r = &mut self.search.results;
        match action {
            Left => r.collapse_selected(),
            Right => r.expand_selected(),
            FocusInput | EnterSearch => self.search.editing = true,
            Close if r.marked.is_empty() => self.search.editing = true,
            Close => r.marked.clear(),
            Select => r.toggle_mark_selected(),
            InvertSelection => r.invert_marks(),
            Add => self.queue_results(false, Where::End, false)?,
            AddAll => self.queue_results(true, Where::End, false)?,
            PlayNext => self.queue_results(false, Where::Next, false)?,
            Confirm => self.queue_results(false, Where::End, true)?,
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Queues search results: the marked songs or what's under the cursor
    /// (`all`: every result), optionally playing the first right away.
    fn queue_results(&mut self, all: bool, at: Where, play: bool) -> Result<()> {
        let r = &self.search.results;
        let picked: Vec<usize> = if all {
            r.order.clone()
        } else if !r.marked.is_empty() {
            r.order.iter().copied().filter(|&q| r.songs[q].id.is_some_and(|id| r.marked.contains(&id))).collect()
        } else {
            r.selected_songs()
        };
        let items: Vec<Item> = picked.iter().map(|&q| vec![r.songs[q].file.clone()]).collect();
        self.enqueue(&items, at, play)?;
        self.search.results.marked.clear();
        Ok(())
    }

    fn say_queued(&mut self, n: usize, at: Where) {
        let verb = if at == Where::Next { "playing next" } else { "queued" };
        self.say(format!("{verb}: {n} song{}", if n == 1 { "" } else { "s" }));
    }

    /// Whether a click on `t` completes a double-click; remembers it as
    /// the first click otherwise.
    fn double_click(&mut self, t: Target) -> bool {
        let double = self.last_click.is_some_and(|(at, prev)| prev == t && at.elapsed() < DOUBLE_CLICK);
        self.last_click = if double { None } else { Some((Instant::now(), t)) };
        double
    }

    pub fn click(&mut self, m: Mouse) -> Result<()> {
        self.prompt = None;
        // Last drawn is on top (overlay panels over everything).
        let hit = self.hits.borrow().iter().rev().find(|h| h.y == m.y && (h.x..h.x + h.w).contains(&m.x)).copied();
        if self.overlay.is_some() {
            let rows = self.overlay_rows();
            let Some(o) = self.overlay.as_mut() else { return Ok(()) };
            match hit.map(|h| h.target) {
                _ if m.button == 4 => o.move_by(-WHEEL_ROWS, rows),
                _ if m.button == 5 => o.move_by(WHEEL_ROWS, rows),
                Some(Target::OverlayLine(i)) if m.button == 1 && o.selectable() => {
                    o.sel = i;
                    self.toggle_output()?;
                }
                Some(Target::OverlayPanel | Target::OverlayLine(_)) => {}
                // a click outside the panel closes it
                _ => self.overlay = None,
            }
            return Ok(());
        }
        let wheel = match m.button {
            4 => -WHEEL_ROWS,
            5 => WHEEL_ROWS,
            _ => 0,
        };
        if wheel != 0 {
            let h = self.list_height;
            match self.view() {
                Tab::Directories => self.browser.move_sel(wheel),
                // Lists scroll the view; the cursor stays put.
                Tab::Search => self.search.results.scroll_by(wheel, h),
                Tab::Queue => self.queue.scroll_by(wheel, h),
                Tab::Caldera => {
                    if let Some(c) = self.caldera.as_mut() {
                        c.queue.scroll_by(wheel, h);
                    }
                }
                Tab::Visualizer => {}
            }
            return Ok(());
        }
        if m.button != 1 {
            return Ok(());
        }
        match hit.map(|h| (h, h.target)) {
            Some((_, t @ Target::Entry(col, i))) => {
                let double = self.double_click(t);
                match col {
                    0 => self.browser.up(),
                    // a click in the preview opens the folder it shows
                    2 if !self.browser.enter(&mut self.conn)? => return Ok(()),
                    _ => {}
                }
                self.browser.set_sel(i);
                if double {
                    self.act_dirs(&Action::Confirm)?;
                }
            }
            Some((_, Target::SearchInput)) => self.search.editing = true,
            Some((_, t @ Target::Row(List::Search, row))) => {
                self.search.results.select_row(row);
                self.search.editing = false;
                if self.double_click(t) {
                    self.queue_results(false, Where::End, true)?;
                }
            }
            Some((_, Target::Caret(List::Search, g))) => self.search.results.toggle_collapsed(g),
            Some((_, Target::Tab(t))) => self.set_tab(t)?,
            Some((_, Target::SceneMode(m))) => self.set_scene_mode(m),
            Some((_, Target::SceneColors)) => self.toggle_scene_colors(),
            Some((_, Target::FoldAll(kind))) => {
                let q = match kind {
                    List::Caldera => match self.caldera.as_mut() {
                        Some(c) => &mut c.queue,
                        None => return Ok(()),
                    },
                    _ => &mut self.queue,
                };
                let all = q.groups.iter().all(|g| q.collapsed.contains(&g.key));
                q.set_all_collapsed(!all);
            }
            Some((h, Target::Progress)) => {
                let d = self.hud_status().duration.as_secs_f64();
                if d > 0.0 && h.w > 0 {
                    let frac = f64::from(m.x - h.x) / f64::from(h.w);
                    if self.active_caldera().is_some() {
                        self.caldera_seek(Duration::from_secs_f64(d * frac));
                    } else {
                        self.mpd(&format!("seekcur {:.1}", d * frac))?;
                    }
                }
            }
            Some((_, Target::Caret(List::Caldera, g))) => {
                if let Some(c) = self.caldera.as_mut() {
                    c.queue.toggle_collapsed(g);
                }
            }
            Some((_, t @ Target::Row(List::Caldera, row))) => {
                if let Some(c) = self.caldera.as_mut() {
                    c.queue.select_row(row);
                }
                if self.double_click(t) {
                    self.caldera_jump();
                }
            }
            Some((_, Target::Mode(mode))) => {
                let a = match mode {
                    Mode::Repeat => Action::ToggleRepeat,
                    Mode::Random => Action::ToggleRandom,
                    Mode::Consume => Action::ToggleConsume,
                    Mode::Single => Action::ToggleSingle,
                    Mode::Follow => Action::ToggleFollow,
                };
                self.act(a)?;
            }
            Some((_, Target::Caret(List::Queue, g))) => self.queue.toggle_collapsed(g),
            Some((_, t @ Target::Row(List::Queue, row))) => {
                self.queue.select_row(row);
                if self.double_click(t) {
                    self.play_selected()?;
                } else if self.follow && self.can_follow() {
                    // A click moves the highlight too: that song plays next.
                    self.play_next()?;
                    // That moves the playing song, renumbering the clicked
                    // row's MPD position; re-key the first click to the row
                    // the cursor (kept on the same song) is on now, or the
                    // second click wouldn't match it.
                    if let (Some((at, _)), Some(r)) = (self.last_click, self.queue.selected()) {
                        self.last_click = Some((at, Target::Row(List::Queue, r)));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// Caldera: its tab's keys, the transport keys while it's the active
/// player, and adds. Failures go to the footer.
impl<'nc> App<'nc> {
    /// Switches which player the transport keys, header and adds act on.
    fn toggle_player(&mut self) {
        let Some(c) = &self.caldera else { return };
        c.poller.wake();
        self.player = match self.player {
            Player::Mpd => Player::Caldera,
            Player::Caldera => Player::Mpd,
        };
        let name = self.player.name();
        let saved = crate::config::State::update(|s| s.target = Some(name.to_ascii_lowercase()));
        self.say(format!("keys and adds go to {name}{saved}"));
    }

    /// Replaces Caldera's queue with MPD's, starting where MPD is (same
    /// song, same point in it), then pauses MPD and makes Caldera the
    /// active player.
    fn send_to_caldera(&mut self) -> Result<()> {
        let Some(c) = self.caldera.as_mut() else { return Ok(()) };
        let files: Vec<String> = self.queue.songs.iter().map(|s| s.file.clone()).collect();
        let s = &self.status;
        let elapsed = match s.state {
            State::Play => s.elapsed + self.fetched_at.elapsed(),
            _ => s.elapsed,
        };
        let current = s.song_pos.filter(|_| s.state != State::Stop);
        let elapsed = if s.duration.is_zero() { elapsed } else { elapsed.min(s.duration) };
        let sent = c.handoff(&files, current, elapsed).and_then(|r| c.refetch().map(|()| r));
        let (n, missing) = match sent {
            Ok(r) => r,
            Err(e) => {
                self.say(format!("Caldera: {e:#}"));
                return Ok(());
            }
        };
        if self.status.state == State::Play {
            self.mpd("pause 1")?;
        }
        let mut msg = format!("sent {n} song{} to Caldera", if n == 1 { "" } else { "s" });
        if missing > 0 {
            msg.push_str(&format!(" ({missing} not in Plex)"));
        }
        if self.player != Player::Caldera {
            self.player = Player::Caldera;
            msg.push_str(&crate::config::State::update(|s| s.target = Some("caldera".into())));
            msg.push_str("; keys and adds go to Caldera");
        }
        self.say(msg);
        Ok(())
    }

    /// Runs `f` on Caldera, then re-reads its queue; says `f`'s message,
    /// or what went wrong.
    fn caldera_run(&mut self, f: impl FnOnce(&mut Caldera<'nc>) -> Result<Option<String>>) {
        let Some(c) = self.caldera.as_mut() else { return };
        let done = f(c).and_then(|msg| c.refetch().map(|()| msg));
        match done {
            Ok(Some(msg)) => self.say(msg),
            Ok(None) => {}
            Err(e) => self.say(format!("Caldera: {e:#}")),
        }
    }

    /// A Plex Companion command, unless Caldera is known to be away.
    fn caldera_command(&mut self, cmd: &str, params: &[(&str, String)]) {
        let Some(c) = &self.caldera else { return };
        if let Some(why) = &c.offline {
            let msg = format!("Caldera unreachable ({why})");
            self.say(msg);
            return;
        }
        let sent = c.link.command(cmd, params);
        c.poller.wake();
        if let Err(e) = sent {
            self.say(format!("Caldera: {e:#}"));
        }
    }

    pub(crate) fn caldera_seek(&mut self, to: Duration) {
        self.caldera_command("playback/seekTo", &[("offset", to.as_millis().to_string())]);
    }

    /// Transport keys while Caldera is the active player. False for the
    /// rest.
    fn act_caldera_player(&mut self, action: &Action) -> bool {
        use Action::*;
        let step = Duration::from_secs(self.cfg.seek_step.into());
        let Some(c) = self.active_caldera() else { return false };
        let s = &c.status;
        let flag = |on: bool, value: &str| if on { "0".to_owned() } else { value.to_owned() };
        let (cmd, params) = match action {
            TogglePause => (if s.state == State::Play { "playback/pause" } else { "playback/play" }, vec![]),
            Stop => ("playback/stop", vec![]),
            NextTrack => ("playback/skipNext", vec![]),
            PreviousTrack => ("playback/skipPrevious", vec![]),
            SeekForward | SeekBack => {
                let e = c.elapsed();
                let to = if *action == SeekForward { e + step } else { e.saturating_sub(step) };
                ("playback/seekTo", vec![("offset", to.as_millis().to_string())])
            }
            // MPD's repeat and single map to Caldera's repeat all and one
            ToggleRepeat => ("playback/setParameters", vec![("repeat", flag(s.repeat, "2"))]),
            ToggleSingle => ("playback/setParameters", vec![("repeat", flag(s.single, "1"))]),
            ToggleRandom => ("playback/setParameters", vec![("shuffle", flag(s.random, "1"))]),
            ToggleConsume => {
                self.say("Caldera has no consume mode");
                return true;
            }
            VolumeUp | VolumeDown => {
                self.say("Caldera's volume stays at 100%: turn the amplifier");
                return true;
            }
            ToggleFollow => {
                self.say("following the highlight is for MPD's queue");
                return true;
            }
            _ => return false,
        };
        self.caldera_command(cmd, &params);
        true
    }

    /// Caldera-tab keys (the queue's). False for the rest.
    fn act_caldera_list(&mut self, action: &Action) -> bool {
        use Action::*;
        let page = self.page();
        let Some(c) = self.caldera.as_mut() else { return false };
        if let Some(by) = action.list_step(page) {
            c.queue.move_sel(by);
            return true;
        }
        match action {
            Left => c.queue.collapse_selected(),
            Right => c.queue.expand_selected(),
            CollapseAll => c.queue.set_all_collapsed(true),
            ExpandAll => c.queue.set_all_collapsed(false),
            Select => c.queue.toggle_mark_selected(),
            InvertSelection => c.queue.invert_marks(),
            Close => c.queue.marked.clear(),
            JumpToCurrent => {
                if let Some(p) = c.status.song_id.and_then(|id| c.queue.pos_of_id(id)) {
                    c.queue.sel = c.queue.row_of_song(p);
                }
            }
            Confirm | Play => self.caldera_jump(),
            Delete => self.caldera_delete(),
            DeleteAll => self.prompt = Some(Prompt::ClearCaldera),
            MoveUp | MoveDown => self.caldera_move(*action == MoveUp),
            PlayNext => self.caldera_play_next(),
            Shuffle => self.caldera_run(|c| {
                c.link.shuffle_queue(c.queue_id()?)?;
                Ok(Some("Caldera's queue shuffled".into()))
            }),
            _ => return false,
        }
        true
    }

    /// Plays the song under the Caldera tab's cursor.
    pub(crate) fn caldera_jump(&mut self) {
        self.caldera_run(|c| {
            let Some(id) = c.queue.selected_first_song().and_then(|q| c.queue.songs[q].id) else { return Ok(None) };
            let key = c.rating_key(id).unwrap_or_default().to_owned();
            c.link.jump(c.queue_id()?, id, &key)?;
            Ok(None)
        });
    }

    /// Removes the marked songs, or what's under the cursor; never the
    /// playing one (Caldera would keep playing it anyway).
    fn caldera_delete(&mut self) {
        self.caldera_run(|c| {
            let qid = c.queue_id()?;
            let q = &mut c.queue;
            let mut ids: Vec<u32> = if q.marked.is_empty() {
                q.selected_songs().iter().filter_map(|&i| q.songs[i].id).collect()
            } else {
                q.marked.drain().collect()
            };
            let playing = c.status.song_id;
            let kept = ids.iter().any(|&id| Some(id) == playing);
            ids.retain(|&id| Some(id) != playing);
            c.link.remove(qid, &ids)?;
            Ok(kept.then(|| "the playing song stays: skip it first to remove it".into()))
        });
    }

    /// Swaps the cursor's song with its neighbour.
    fn caldera_move(&mut self, up: bool) {
        self.caldera_run(|c| {
            let qid = c.queue_id()?;
            let q = &c.queue;
            let Some(Row::Song(i)) = q.selected() else { return Ok(None) };
            let Some(id) = q.songs[i].id else { return Ok(None) };
            let after = match (up, i) {
                (true, 0) => return Ok(None),
                (true, 1) => None,
                (true, _) => q.songs[i - 2].id,
                (false, _) => match q.songs.get(i + 1) {
                    Some(s) => s.id,
                    None => return Ok(None),
                },
            };
            c.link.reorder(qid, &[(id, after)])?;
            Ok(None)
        });
    }

    /// Moves the marked songs (or the cursor's) to right after the playing
    /// one, in queue order.
    fn caldera_play_next(&mut self) {
        self.caldera_run(|c| {
            let qid = c.queue_id()?;
            let Some(cur) = c.status.song_id else { anyhow::bail!("nothing is playing") };
            let q = &mut c.queue;
            let picked: Vec<u32> = if q.marked.is_empty() {
                q.selected_songs().iter().filter_map(|&i| q.songs[i].id).collect()
            } else {
                let marked = std::mem::take(&mut q.marked);
                q.songs.iter().filter_map(|s| s.id).filter(|id| marked.contains(id)).collect()
            };
            let mut moves = Vec::new();
            let mut after = cur;
            for id in picked.into_iter().filter(|&id| id != cur) {
                moves.push((id, Some(after)));
                after = id;
            }
            c.link.reorder(qid, &moves)?;
            let n = moves.len();
            Ok(Some(format!("playing next on Caldera: {n} song{}", if n == 1 { "" } else { "s" })))
        });
    }

    /// Empties Caldera's queue but for the playing song.
    fn caldera_clear(&mut self) {
        self.caldera_run(|c| {
            let qid = c.queue_id()?;
            let cur = c.status.song_id;
            let ids: Vec<u32> = c.queue.songs.iter().filter_map(|s| s.id).filter(|&id| Some(id) != cur).collect();
            c.link.remove(qid, &ids)?;
            let n = ids.len();
            let stays = if cur.is_some() { "; the playing song stays" } else { "" };
            Ok(Some(format!("removed {n} song{}{stays}", if n == 1 { "" } else { "s" })))
        });
    }

    /// Adds songs picked in Directories or Search to Caldera's queue.
    fn caldera_enqueue(&mut self, items: &[Item], at: Where, play: bool) {
        // the database URI; a file:// fallback isn't in the library
        let files: Vec<String> =
            items.iter().filter_map(|i| i.first()).filter(|f| !f.starts_with("file://")).cloned().collect();
        let outside = items.len() - files.len();
        self.caldera_run(|c| {
            let (n, missing) = c.add(&files, at, play)?;
            let verb = if at == Where::Next { "playing next on Caldera" } else { "queued on Caldera" };
            let mut msg = format!("{verb}: {n} song{}", if n == 1 { "" } else { "s" });
            if missing + outside > 0 {
                msg.push_str(&format!(" ({} not in Plex)", missing + outside));
            }
            Ok(Some(msg))
        });
    }
}
