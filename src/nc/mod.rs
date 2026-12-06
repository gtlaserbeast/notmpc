//! A thin safe layer over the notcurses calls notmpc uses.
//!
//! Only what the app needs lives here; reach into `sys` for anything else
//! and wrap it once it's used in more than one place.
//!
//! [`Nc`] methods take `&self` so planes can borrow the context: the borrow
//! checker then guarantees every [`OwnedPlane`] is destroyed before
//! `notcurses_stop`. notcurses isn't thread-safe, and the raw pointers keep
//! these types `!Send`/`!Sync`.

pub mod sys;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::CString;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, bail};

/// Synthesized key codes. notcurses defines these with the function-like
/// `preterunicode()` macro, which bindgen can't evaluate.
pub mod key {
    const BASE: u32 = 1_115_000;
    pub const UP: u32 = BASE + 2;
    pub const RIGHT: u32 = BASE + 3;
    pub const DOWN: u32 = BASE + 4;
    pub const LEFT: u32 = BASE + 5;
    pub const DEL: u32 = BASE + 7;
    pub const BACKSPACE: u32 = BASE + 8;
    pub const PGDOWN: u32 = BASE + 9;
    pub const PGUP: u32 = BASE + 10;
    pub const HOME: u32 = BASE + 11;
    pub const END: u32 = BASE + 12;
    pub const ENTER: u32 = BASE + 121;
    pub const BUTTON1: u32 = BASE + 201;
    pub const BUTTON11: u32 = BASE + 211;
    pub const ESC: u32 = super::sys::NCKEY_ESC;
    pub const TAB: u32 = super::sys::NCKEY_TAB;
    pub const SPACE: u32 = super::sys::NCKEY_SPACE;

    /// Whether `id` is a printable character rather than a synthesized key.
    pub fn is_printable(id: u32) -> bool {
        (0x20..BASE).contains(&id) && id != 0x7f
    }
}

/// A colour: truecolor, an index into the terminal's palette (so `yellow`
/// matches the terminal theme), or the terminal default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Color {
    Default,
    Rgb(u32),
    Palette(u8),
}

/// xterm's standard value for palette entry `i`.
fn xterm_rgb(i: u8) -> u32 {
    const BASE: [u32; 16] = [
        0x000000, 0xcd0000, 0x00cd00, 0xcdcd00, 0x0000ee, 0xcd00cd, 0x00cdcd, 0xe5e5e5, //
        0x7f7f7f, 0xff0000, 0x00ff00, 0xffff00, 0x5c5cff, 0xff00ff, 0x00ffff, 0xffffff,
    ];
    let level = |v: u32| if v == 0 { 0 } else { 55 + 40 * v };
    match i {
        0..16 => BASE[i as usize],
        16..232 => {
            let i = u32::from(i) - 16;
            level(i / 36) << 16 | level(i / 6 % 6) << 8 | level(i % 6)
        }
        _ => {
            let g = 8 + 10 * (u32::from(i) - 232);
            g << 16 | g << 8 | g
        }
    }
}

pub use sys::{NCSTYLE_BOLD as BOLD, NCSTYLE_ITALIC as ITALIC};

/// What [`Nc::get`] delivers.
#[derive(Clone, Copy, Debug)]
pub enum Event {
    Key(Input),
    Mouse(Mouse),
}

/// A mouse button press at a cell. Buttons: 1 left, 2 middle, 3 right,
/// 4/5 wheel up/down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mouse {
    pub button: u32,
    pub y: u32,
    pub x: u32,
}

/// A key press (releases are filtered out by [`Nc::get`]).
///
/// Normalized so legacy and kitty-protocol terminals agree: Ctrl+letter is
/// lowercase with `ctrl`, Shift+letter is the uppercase letter, Shift+`/`
/// is `?` (and so on), and Enter/Backspace are always
/// `key::ENTER`/`key::BACKSPACE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Input {
    pub id: u32,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Input {
    fn normalize(mut self) -> Self {
        match self.id {
            0x0a | 0x0d => self.id = key::ENTER,
            0x08 | 0x7f => self.id = key::BACKSPACE,
            _ => {}
        }
        if let Some(c) = char::from_u32(self.id).filter(char::is_ascii_alphabetic) {
            if self.ctrl {
                self.id = c.to_ascii_lowercase() as u32;
            } else if self.shift {
                self.id = c.to_ascii_uppercase() as u32;
            }
        } else if self.shift
            && let Some(c) = char::from_u32(self.id).and_then(shifted)
        {
            self.id = c as u32;
        }
        // Shift is already part of a printable character.
        if key::is_printable(self.id) && !self.ctrl {
            self.shift = false;
        }
        self
    }
}

/// The character Shift makes of an unshifted key, on a US layout. kitty's
/// keyboard protocol, as notcurses sets it up, reports Shift+`/` as `/`
/// with Shift rather than as `?`; legacy terminals send `?` itself.
fn shifted(c: char) -> Option<char> {
    const PAIRS: &str = "1!2@3#4$5%6^7&8*9(0)-_=+[{]}\\|;:'\",<.>/?`~";
    let pairs: Vec<char> = PAIRS.chars().collect();
    pairs.chunks(2).find(|p| p[0] == c).map(|p| p[1])
}

static RESIZED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_resize(_: libc::c_int) {
    RESIZED.store(true, Ordering::Relaxed);
}

pub struct Nc {
    raw: *mut sys::notcurses,
    /// The terminal's default foreground. Glyphs in the "default" colour
    /// are see-through when composited over another plane, so planes draw
    /// default-coloured text in this instead.
    default_fg: Color,
    /// The terminal's palette as it answered notcurses' startup queries;
    /// None if it didn't.
    palette: Option<Box<[u32; 256]>>,
    /// Input read ahead while checking for a leaked mouse report.
    pending: RefCell<VecDeque<(u32, sys::ncinput)>>,
}

impl Nc {
    pub fn new() -> Result<Self> {
        let opts = sys::notcurses_options {
            // See `take_resize`.
            flags: (sys::NCOPTION_SUPPRESS_BANNERS | sys::NCOPTION_NO_WINCH_SIGHANDLER) as u64,
            ..Default::default()
        };
        // SAFETY: opts is valid for the call; a null FILE* means stdout.
        let raw = unsafe { sys::notcurses_init(&opts, ptr::null_mut()) };
        if raw.is_null() {
            bail!("notcurses_init failed");
        }
        // Ctrl-Z, Ctrl-C and Ctrl-\ are keys, not signals: with kitty's
        // keyboard protocol notcurses would otherwise turn Ctrl-Z into
        // SIGSTOP, freezing a window that has no shell to resume it.
        // SAFETY: raw is live.
        unsafe { sys::notcurses_linesigs_disable(raw) };
        let mut rgb = 0;
        // SAFETY: raw is live; rgb is a valid out-param.
        let default_fg = if unsafe { sys::notcurses_default_foreground(raw, &mut rgb) } == 0 {
            Color::Rgb(rgb)
        } else {
            Color::Palette(7)
        };
        // SAFETY: raw is live; the copy is freed right after reading.
        let palette = unsafe {
            let p = sys::ncpalette_new(raw);
            let chans = (!p.is_null()).then(|| Box::new((*p).chans.map(|c| c & 0xff_ffff)));
            sys::ncpalette_free(p);
            // unanswered entries stay zero
            chans.filter(|c| c.iter().any(|&rgb| rgb != 0))
        };
        // SAFETY: the handler only stores to an atomic.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_resize as extern "C" fn(libc::c_int) as libc::sighandler_t;
            sa.sa_flags = libc::SA_RESTART;
            libc::sigaction(libc::SIGWINCH, &sa, ptr::null_mut());
            libc::sigaction(libc::SIGCONT, &sa, ptr::null_mut());
        }
        Ok(Self { raw, default_fg, palette, pending: RefCell::default() })
    }

    /// Whether the terminal was resized (or we were resumed) since the last
    /// call; then call `refresh` and re-blit pixel planes before drawing.
    /// notcurses' own handling clears the screen after the next render,
    /// which in kitty frees the images, and then only re-places them; and
    /// its NCKEY_RESIZE waits for the next keypress when the signal lands
    /// on another thread (our MPD idle thread predates `notcurses_init`).
    /// See upstream/ for the reports.
    pub fn take_resize(&self) -> bool {
        RESIZED.swap(false, Ordering::Relaxed)
    }

    pub fn stdplane(&self) -> Plane<'_> {
        // SAFETY: raw is a live notcurses context; the plane is owned by it.
        let raw = unsafe { sys::notcurses_stdplane(self.raw) };
        Plane { raw, default_fg: self.default_fg, _nc: PhantomData }
    }

    /// Creates a plane at (y, x) relative to the standard plane.
    pub fn new_plane(&self, y: u32, x: u32, rows: u32, cols: u32) -> Result<OwnedPlane<'_>> {
        let opts = sys::ncplane_options { y: y as i32, x: x as i32, rows, cols, ..Default::default() };
        // SAFETY: the standard plane is live; opts is valid for the call.
        let raw = unsafe { sys::ncplane_create(self.stdplane().raw, &opts) };
        if raw.is_null() {
            bail!("ncplane_create failed");
        }
        Ok(OwnedPlane(Plane { raw, default_fg: self.default_fg, _nc: PhantomData }))
    }

    /// Reports button presses and the wheel as [`Event::Mouse`].
    pub fn enable_mouse(&self) {
        // SAFETY: raw is a live notcurses context. Failure just means no mouse.
        unsafe { sys::notcurses_mice_enable(self.raw, sys::NCMICE_BUTTON_EVENT) };
    }

    /// A cell's size in pixels (height, width), when the terminal says.
    pub fn cell_px(&self) -> Option<(u32, u32)> {
        let (mut cy, mut cx) = (0, 0);
        // SAFETY: the standard plane is live; null out-params are allowed.
        unsafe {
            sys::ncplane_pixel_geom(
                self.stdplane().raw,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut cy,
                &mut cx,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        (cy > 0 && cx > 0).then_some((cy, cx))
    }

    /// Draws `v` onto `plane` itself, pixel for pixel, unscaled. A later
    /// blit onto the same plane replaces it.
    pub fn blit_onto(&self, v: &Visual, plane: &mut Plane) -> Result<()> {
        let opts = sys::ncvisual_options {
            n: plane.raw,
            scaling: sys::ncscale_e_NCSCALE_NONE,
            blitter: sys::ncblitter_e_NCBLIT_PIXEL,
            ..Default::default()
        };
        // SAFETY: raw, v and plane are live; opts is valid for the call.
        if unsafe { sys::ncvisual_blit(self.raw, v.raw, &opts) }.is_null() {
            bail!("ncvisual_blit failed");
        }
        Ok(())
    }

    /// What `c` looks like, for drawing it in pixels. Palette entries the
    /// terminal didn't report fall back to xterm's values.
    pub fn rgb(&self, c: Color) -> Option<u32> {
        match c {
            Color::Default => None,
            Color::Rgb(rgb) => Some(rgb),
            Color::Palette(i) => Some(self.palette.as_ref().map_or_else(|| xterm_rgb(i), |p| p[usize::from(i)])),
        }
    }

    /// Whether the terminal supports pixel graphics (kitty, sixel, ...).
    pub fn can_pixel(&self) -> bool {
        // SAFETY: raw is a live notcurses context.
        unsafe { sys::notcurses_check_pixel_support(self.raw) != sys::ncpixelimpl_e_NCPIXEL_NONE }
    }

    /// Whether the terminal is kitty, running here (not over ssh), so it
    /// can read images from shared memory.
    pub fn is_local_kitty(&self) -> bool {
        // SAFETY: raw is a live notcurses context.
        let px = unsafe { sys::notcurses_check_pixel_support(self.raw) };
        let kitty = (sys::ncpixelimpl_e_NCPIXEL_KITTY_STATIC..=sys::ncpixelimpl_e_NCPIXEL_KITTY_SELFREF).contains(&px);
        kitty && std::env::var_os("SSH_CONNECTION").is_none() && std::env::var_os("SSH_TTY").is_none()
    }

    /// Draws `v` stretched over the whole of `plane`, in character cells.
    /// A later blit onto the same plane replaces it.
    pub fn blit_stretched(&self, v: &Visual, plane: &mut Plane) -> Result<()> {
        let opts = sys::ncvisual_options {
            n: plane.raw,
            scaling: sys::ncscale_e_NCSCALE_STRETCH,
            blitter: sys::ncblitter_e_NCBLIT_DEFAULT,
            ..Default::default()
        };
        // SAFETY: raw, v and plane are live; opts is valid for the call.
        if unsafe { sys::ncvisual_blit(self.raw, v.raw, &opts) }.is_null() {
            bail!("ncvisual_blit failed");
        }
        Ok(())
    }

    /// Scales `v` to fit `parent`, centred, in a new child plane: in
    /// pixels, or `half_blocks`, or notcurses' best character cells.
    pub fn blit_into<'a>(&'a self, v: &Visual, parent: &Plane<'a>, blitter: Blitter) -> Result<OwnedPlane<'a>> {
        let opts = sys::ncvisual_options {
            n: parent.raw,
            scaling: sys::ncscale_e_NCSCALE_SCALE,
            y: sys::ncalign_e_NCALIGN_CENTER as i32,
            x: sys::ncalign_e_NCALIGN_CENTER as i32,
            blitter: match blitter {
                Blitter::Pixel => sys::ncblitter_e_NCBLIT_PIXEL,
                Blitter::HalfBlocks => sys::ncblitter_e_NCBLIT_2x1,
                Blitter::Cells => sys::ncblitter_e_NCBLIT_DEFAULT,
            },
            flags: (sys::NCVISUAL_OPTION_CHILDPLANE | sys::NCVISUAL_OPTION_HORALIGNED | sys::NCVISUAL_OPTION_VERALIGNED)
                as u64,
            ..Default::default()
        };
        // SAFETY: raw, v and parent are live; opts is valid for the call.
        let raw = unsafe { sys::ncvisual_blit(self.raw, v.raw, &opts) };
        if raw.is_null() {
            bail!("ncvisual_blit failed");
        }
        Ok(OwnedPlane(Plane { raw, default_fg: self.default_fg, _nc: PhantomData }))
    }

    pub fn render(&self) -> Result<()> {
        // SAFETY: raw is a live notcurses context.
        if unsafe { sys::notcurses_render(self.raw) } != 0 {
            bail!("notcurses_render failed");
        }
        Ok(())
    }

    /// Picks up a new terminal size and repaints from scratch.
    pub fn refresh(&self) -> Result<()> {
        // SAFETY: raw is live; null out-params are allowed.
        if unsafe { sys::notcurses_refresh(self.raw, ptr::null_mut(), ptr::null_mut()) } != 0 {
            bail!("notcurses_refresh failed");
        }
        Ok(())
    }

    /// Waits up to `timeout` for a key press or mouse click.
    ///
    /// notcurses' SGR mouse parser takes digits only, but kitty's pixel
    /// reports go negative when the pointer is above or left of the window
    /// (leaving it, say). Such a report comes through as typed characters
    /// (`Esc [ < 2 8 8 ; 5 1 2 ; - 7 M`), which would run `<`, `2` and so on
    /// as commands. So an Esc is held until what follows shows it isn't one.
    pub fn get(&self, timeout: Duration) -> Result<Option<Event>> {
        // the rest of one write to the terminal: an Esc key waits this long
        const REPORT_GAP: Duration = Duration::from_millis(10);
        let queued = self.pending.borrow_mut().pop_front();
        let (id, ni) = match queued {
            Some(next) => next,
            None => self.read(timeout)?,
        };
        if id == key::ESC && self.pending.borrow().is_empty() {
            let mut held = VecDeque::new();
            let mut text = vec![id];
            loop {
                let (next, next_ni) = self.read(REPORT_GAP)?;
                if next == 0 {
                    break;
                }
                held.push_back((next, next_ni));
                text.push(next);
                match mouse_report(&text) {
                    Report::Complete => return Ok(None),
                    Report::Partial => {}
                    Report::No => break,
                }
            }
            *self.pending.borrow_mut() = held;
        }
        self.event(id, &ni)
    }

    /// The next input, or id 0 after `timeout`.
    fn read(&self, timeout: Duration) -> Result<(u32, sys::ncinput)> {
        // notcurses wants an absolute CLOCK_MONOTONIC deadline, not a duration.
        let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: now is a valid out-param.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
        let nsec = now.tv_nsec as u64 + u64::from(timeout.subsec_nanos());
        let ts = sys::timespec {
            tv_sec: (now.tv_sec as u64 + timeout.as_secs() + nsec / 1_000_000_000) as _,
            tv_nsec: (nsec % 1_000_000_000) as _,
        };
        let mut ni = sys::ncinput::default();
        // SAFETY: raw is live; ts and ni outlive the call.
        match unsafe { sys::notcurses_get(self.raw, &ts, &mut ni) } {
            u32::MAX => bail!("notcurses_get failed"),
            id => Ok((id, ni)),
        }
    }

    fn event(&self, id: u32, ni: &sys::ncinput) -> Result<Option<Event>> {
        match id {
            0 => Ok(None),
            // Terminals speaking the kitty keyboard protocol report releases too.
            _ if ni.evtype == sys::ncintype_e_NCTYPE_RELEASE => Ok(None),
            key::BUTTON1..=key::BUTTON11 => Ok((ni.y >= 0 && ni.x >= 0).then_some(Event::Mouse(Mouse {
                button: id - key::BUTTON1 + 1,
                y: ni.y as u32,
                x: ni.x as u32,
            }))),
            _ => Ok(Some(Event::Key(
                Input {
                    id,
                    ctrl: ni.modifiers & sys::NCKEY_MOD_CTRL != 0,
                    alt: ni.modifiers & sys::NCKEY_MOD_ALT != 0,
                    shift: ni.modifiers & sys::NCKEY_MOD_SHIFT != 0,
                }
                .normalize(),
            ))),
        }
    }
}

impl Drop for Nc {
    fn drop(&mut self) {
        // SAFETY: raw came from notcurses_init and is stopped exactly once.
        unsafe { sys::notcurses_stop(self.raw) };
    }
}

/// How far `text` matches a mouse report that reached us as keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Report {
    /// It can't be one.
    No,
    /// So far it could be.
    Partial,
    Complete,
}

/// Matches `Esc [ < button ; x ; y M` (or `m`), where x and y may be
/// negative: the reports notcurses can't parse.
fn mouse_report(text: &[u32]) -> Report {
    let ch = |c: char| c as u32;
    let digit = |c: u32| (ch('0')..=ch('9')).contains(&c);
    match text {
        [] => return Report::Partial,
        [esc, ..] if *esc != key::ESC => return Report::No,
        [_] => return Report::Partial,
        [_, b, ..] if *b != ch('[') => return Report::No,
        [_, _] => return Report::Partial,
        [_, _, l, ..] if *l != ch('<') => return Report::No,
        _ => {}
    }
    // the three numbers, then the final letter
    let (mut field, mut digits) = (0, 0);
    for (i, &c) in text.iter().enumerate().skip(3) {
        if digit(c) {
            digits += 1;
        } else if c == ch('-') && field > 0 && digits == 0 && text[i - 1] == ch(';') {
            // a sign, on x or y only
        } else if c == ch(';') && field < 2 && digits > 0 {
            (field, digits) = (field + 1, 0);
        } else if (c == ch('M') || c == ch('m')) && field == 2 && digits > 0 {
            return if i + 1 == text.len() { Report::Complete } else { Report::No };
        } else {
            return Report::No;
        }
    }
    Report::Partial
}

/// A plane borrowed from its notcurses context.
pub struct Plane<'a> {
    raw: *mut sys::ncplane,
    default_fg: Color,
    _nc: PhantomData<&'a Nc>,
}

impl Plane<'_> {
    /// Returns (rows, cols).
    pub fn dim_yx(&self) -> (u32, u32) {
        let (mut y, mut x) = (0, 0);
        // SAFETY: raw is a live plane; out-params are valid.
        unsafe { sys::ncplane_dim_yx(self.raw, &mut y, &mut x) };
        (y, x)
    }

    pub fn erase(&mut self) {
        // SAFETY: raw is a live plane.
        unsafe { sys::ncplane_erase(self.raw) };
    }

    /// Sets an opaque foreground; `Default` means the terminal's actual
    /// default colour (see `Nc::default_fg`). Setting a colour alone keeps
    /// the alpha, and `erase` resets it to the base cell's.
    pub fn set_fg(&mut self, c: Color) {
        // SAFETY: raw is a live plane.
        unsafe {
            sys::ncplane_set_fg_alpha(self.raw, sys::NCALPHA_OPAQUE as i32);
            let c = if c == Color::Default { self.default_fg } else { c };
            match c {
                Color::Default => sys::ncplane_set_fg_default(self.raw),
                Color::Rgb(rgb) => _ = sys::ncplane_set_fg_rgb(self.raw, rgb),
                Color::Palette(i) => _ = sys::ncplane_set_fg_palindex(self.raw, i.into()),
            }
        }
    }

    /// Sets an opaque background (see `set_fg`).
    pub fn set_bg(&mut self, c: Color) {
        // SAFETY: raw is a live plane.
        unsafe {
            sys::ncplane_set_bg_alpha(self.raw, sys::NCALPHA_OPAQUE as i32);
            match c {
                Color::Default => sys::ncplane_set_bg_default(self.raw),
                Color::Rgb(rgb) => _ = sys::ncplane_set_bg_rgb(self.raw, rgb),
                Color::Palette(i) => _ = sys::ncplane_set_bg_palindex(self.raw, i.into()),
            }
        }
    }

    /// Raises the plane above every other.
    pub fn move_top(&mut self) {
        // SAFETY: raw is a live plane.
        unsafe { sys::ncplane_move_top(self.raw) };
    }

    /// Makes the plane see-through wherever nothing is drawn, so planes
    /// below show (glyph and background).
    pub fn set_base_transparent(&mut self) {
        const T: u64 = sys::NCALPHA_TRANSPARENT as u64;
        // SAFETY: raw is a live plane; the EGC is a valid empty C string.
        unsafe { sys::ncplane_set_base(self.raw, c"".as_ptr(), 0, (T << 32) | T) };
    }

    /// Makes empty cells blend with `rgb` over whatever is below: a
    /// translucent backdrop (black dims everything under it).
    pub fn set_base_blend(&mut self, rgb: u32) {
        const NOT_DEFAULT: u64 = 0x4000_0000;
        let ch = NOT_DEFAULT | sys::NCALPHA_BLEND as u64 | u64::from(rgb & 0xff_ffff);
        // SAFETY: raw is a live plane; the EGC is a valid empty C string.
        unsafe { sys::ncplane_set_base(self.raw, c"".as_ptr(), 0, (ch << 32) | ch) };
    }

    /// Text drawn next keeps whatever background the planes below have.
    pub fn set_bg_transparent(&mut self) {
        // SAFETY: raw is a live plane.
        unsafe { sys::ncplane_set_bg_alpha(self.raw, sys::NCALPHA_TRANSPARENT as i32) };
    }

    pub fn set_styles(&mut self, styles: u32) {
        // SAFETY: raw is a live plane.
        unsafe { sys::ncplane_set_styles(self.raw, styles) };
    }

    /// Writes `s` at (y, x). Text past the right edge is dropped.
    pub fn putstr_yx(&mut self, y: u32, x: u32, s: &str) {
        let Ok(s) = CString::new(s) else { return };
        // SAFETY: raw is a live plane; s is NUL-terminated and outlives the call.
        unsafe { sys::ncplane_putstr_yx(self.raw, y as i32, x as i32, s.as_ptr()) };
    }
}

/// How `Nc::blit_into` draws an image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blitter {
    Pixel,
    /// ▀ and ▄: two pixels per cell, top and bottom.
    HalfBlocks,
    /// Whatever character cells the terminal draws best.
    Cells,
}

/// A plane notmpc created, destroyed on drop.
///
/// `ncplane_destroy` reparents a plane's children rather than freeing them,
/// so a child plane is an `OwnedPlane` of its own. Drop children before
/// their parent (declare them first in a struct) so they never move.
/// (`ncplane_family_destroy`, notcurses ≥ 3.0.14, would free them twice.)
pub struct OwnedPlane<'a>(Plane<'a>);

impl<'a> Deref for OwnedPlane<'a> {
    type Target = Plane<'a>;
    fn deref(&self) -> &Plane<'a> {
        &self.0
    }
}

impl DerefMut for OwnedPlane<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for OwnedPlane<'_> {
    fn drop(&mut self) {
        // SAFETY: the plane is live (its context outlives 'a) and destroyed once.
        unsafe { sys::ncplane_destroy(self.0.raw) };
    }
}

/// A decoded image. Independent of any notcurses context.
pub struct Visual {
    raw: *mut sys::ncvisual,
}

impl Visual {
    /// Decodes any format notcurses' ffmpeg backend understands.
    pub fn from_file(path: &Path) -> Result<Self> {
        let Some(p) = path.to_str().and_then(|p| CString::new(p).ok()) else {
            bail!("unusable path {}", path.display());
        };
        // SAFETY: p is NUL-terminated and outlives the call.
        let raw = unsafe { sys::ncvisual_from_file(p.as_ptr()) };
        if raw.is_null() {
            bail!("couldn't decode {}", path.display());
        }
        Ok(Self { raw })
    }
}

impl Visual {
    /// An image from RGBA bytes, `h` rows of `w` pixels.
    pub fn from_rgba(rgba: &[u8], h: u32, w: u32) -> Result<Self> {
        assert_eq!(rgba.len(), (h * w * 4) as usize);
        // SAFETY: rgba holds h rows of w*4 bytes; notcurses copies it.
        let raw = unsafe { sys::ncvisual_from_rgba(rgba.as_ptr().cast(), h as i32, (w * 4) as i32, w as i32) };
        if raw.is_null() {
            bail!("ncvisual_from_rgba failed");
        }
        Ok(Self { raw })
    }

    /// Pixel size (height, width).
    pub fn size(&self) -> Option<(u32, u32)> {
        let mut g = sys::ncvgeom::default();
        // SAFETY: raw is live; a null context asks only for pixel geometry.
        let ok = unsafe { sys::ncvisual_geom(ptr::null(), self.raw, ptr::null(), &mut g) } == 0;
        ok.then_some((g.pixy, g.pixx))
    }

    /// The pixels, for drawing the image ourselves.
    pub fn image(&self) -> Option<crate::textart::Image> {
        let (h, w) = self.size()?;
        let mut px = Vec::with_capacity((h * w) as usize);
        for y in 0..h {
            for x in 0..w {
                let mut p = 0u32;
                // SAFETY: raw is live and (y, x) is inside the image.
                if unsafe { sys::ncvisual_at_yx(self.raw, y, x, &mut p) } != 0 {
                    return None;
                }
                // notcurses keeps pixels as RGBA bytes
                px.push(p.to_le_bytes());
            }
        }
        Some(crate::textart::Image { w, h, px })
    }

    /// Shrinks the image so neither side exceeds `max` pixels (keeping its
    /// shape). Covers are often 1400px+; this keeps memory down.
    pub fn downscale(&mut self, max: u32) {
        let Some((h, w)) = self.size() else { return };
        if h <= max && w <= max {
            return;
        }
        let k = max as f64 / h.max(w) as f64;
        let (nh, nw) = (((h as f64 * k).round() as i32).max(1), ((w as f64 * k).round() as i32).max(1));
        // SAFETY: raw is live.
        unsafe { sys::ncvisual_resize(self.raw, nh, nw) };
    }
}

impl Drop for Visual {
    fn drop(&mut self) {
        // SAFETY: raw came from ncvisual_from_file and is destroyed once.
        unsafe { sys::ncvisual_destroy(self.raw) };
    }
}

/// Display width of `s` in cells, as notcurses will lay it out.
pub fn width(s: &str) -> usize {
    if s.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        return s.len();
    }
    let Ok(c) = CString::new(s) else { return 0 };
    // SAFETY: c is NUL-terminated; the out-params may be null.
    let w = unsafe { sys::ncstrwidth(c.as_ptr(), ptr::null_mut(), ptr::null_mut()) };
    w.max(0) as usize
}

/// Truncates `s` to at most `cols` cells, marking the cut with `…`.
pub fn fit(s: &str, cols: usize) -> String {
    if width(s) <= cols {
        return s.to_owned();
    }
    let mut out = String::new();
    let mut used = 0;
    let mut buf = [0; 4];
    for ch in s.chars() {
        let w = width(ch.encode_utf8(&mut buf));
        if used + w + 1 > cols {
            break;
        }
        out.push(ch);
        used += w;
    }
    if cols > 0 {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{Input, Report, Visual, mouse_report, xterm_rgb};

    #[test]
    fn leaked_mouse_reports_are_recognised() {
        let check = |s: &str| {
            let text: Vec<u32> = s.chars().map(|c| if c == '^' { super::key::ESC } else { c as u32 }).collect();
            mouse_report(&text)
        };
        for whole in ["^[<288;512;-7M", "^[<288;-3;100M", "^[<32;-1;-1m", "^[<0;5;6M"] {
            assert_eq!(check(whole), Report::Complete, "{whole}");
            for end in 1..whole.len() {
                assert_eq!(check(&whole[..end]), Report::Partial, "{whole} up to {end}");
            }
        }
        // keys that merely start the same way stay keys
        for keys in ["^q", "^[q", "^[<q", "^[<2q", "^[<;1;1M", "^[<-1;1;1M", "^[<1;1M", "^[<1;2;3;4M", "^[<1;2;3Mx"] {
            assert_eq!(check(keys), Report::No, "{keys}");
        }
    }

    #[test]
    fn pixels_read_back_as_rgba() {
        let v = Visual::from_rgba(&[10, 20, 30, 255, 200, 100, 50, 0], 1, 2).unwrap();
        let img = v.image().unwrap();
        assert_eq!((img.w, img.h), (2, 1));
        assert_eq!(img.px, [[10, 20, 30, 255], [200, 100, 50, 0]]);
    }

    #[test]
    fn shift_makes_the_symbol() {
        let key = |id: char, shift: bool| Input { id: id as u32, ctrl: false, alt: false, shift }.normalize();
        for (base, sym) in [('/', '?'), ('.', '>'), (',', '<'), (';', ':'), ('\'', '"'), ('1', '!'), ('\\', '|')] {
            assert_eq!(key(base, true), key(sym, false), "Shift+{base}");
            assert_eq!(key(sym, false).id, sym as u32, "{sym} as sent by legacy terminals");
        }
        assert_eq!(key('g', true).id, 'G' as u32);
        assert_eq!(key('/', false).id, '/' as u32);
    }

    #[test]
    fn xterm_palette() {
        assert_eq!(xterm_rgb(4), 0x0000ee);
        assert_eq!(xterm_rgb(16), 0x000000);
        assert_eq!(xterm_rgb(208), 0xff8700);
        assert_eq!(xterm_rgb(236), 0x303030);
        assert_eq!(xterm_rgb(255), 0xeeeeee);
    }
}
