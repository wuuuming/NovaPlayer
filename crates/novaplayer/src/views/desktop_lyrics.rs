//! Desktop lyrics (novaplayer-spec.md, "Desktop lyrics"): the sung line and the one under it on a
//! plate over every window, in a NovaUI overlay on a thread of its own (`spawn_overlay`).
//!
//! The player's side (`DesktopLyrics`) derives what the overlay shows from its owners (the
//! settings, the face's lyrics and the layers shown, the engine's clock) and hands it over when
//! it changed: a `Feed` behind a lock, and the overlay's waker. The overlay (`Overlay`) draws it,
//! keeps the song's time between feeds itself, and sends its presses back as the player's
//! commands (`Command`'s text) by the player's waker (`Msg::DesktopLyrics`).

use crate::app::{Msg, NowPlayingTrack};
use crate::library::Lyrics;
use crate::sync::Locked;
use novaui::dsl::{BindId, Doc};
use novaui::platform::{OverlayOptions, Place};
use novaui::*;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The overlay's sheet.
const SHEET: &str = include_str!("../../ui/desktop-lyrics.nui");

/// The settings it reads (`settings.txt`), each offered on `设置 › 桌面歌词`.
pub const SHOWN: &str = "desktop-lyrics";
pub const LOCKED: &str = "desktop-lyrics-lock";
pub const SIZE: &str = "desktop-lyrics-size";
/// The lyrics' colour (kept under the key the sung part's colour had).
pub const COLOUR: &str = "desktop-lyrics-sung";
pub const PLATE: &str = "desktop-lyrics-plate";
/// Where it stands once moved (`Place`: `x y`); empty, the default.
pub const PLACE: &str = "desktop-lyrics-place";

/// The font sizes offered (dips), the default first; − and + step through them in order. A size
/// typed in `SIZE_RANGE` is kept too.
pub const SIZES: [u32; 7] = [32, 24, 28, 36, 40, 48, 56];
pub const SIZE_RANGE: std::ops::RangeInclusive<u32> = 12..=120;
/// The lyrics' colours offered, the default first: the part sung of lyrics stamped word by word,
/// the whole line of others; the rest is white. A colour typed as `#RRGGBB` (or `#RGB`) is kept
/// too.
pub const COLOURS: [(&str, u32); 5] =
    [("blue", 0xFF60CDFF), ("pink", 0xFFFF8FC8), ("green", 0xFF7EE08A), ("gold", 0xFFFFC83D), ("white", 0xFFFFFFFF)];
/// The plate's opacities offered (percent of black), the default first.
pub const PLATES: [u32; 5] = [0, 20, 40, 60, 80];

/// A line change: the old lines fade out, the new fade in, half of it each.
const LINE_FADE: f32 = 0.25;
/// Hovering: the bar shows, and the plate is at least `HOVER_WASH` black (unlocked) or fades to
/// `LOCKED_HOVER` (locked: presses pass through it).
const HOVER_FADE: f32 = 0.15;
const HOVER_WASH: f32 = 0.4;
const LOCKED_HOVER: f32 = 0.7;
/// How far above the bottom of the main display's work area it opens: an eighth of its height.
const LIFT: f32 = 0.125;
/// The second line's ink: a translation or reading under the line, or the next line.
const LAYER_ALPHA: f32 = 0.85;
const NEXT_ALPHA: f32 = 0.55;

/// How it looks, as the settings say.
#[derive(Clone, Debug, PartialEq)]
pub struct Look {
    pub size: f32,
    pub colour: Color,
    /// The plate's black, 0 to 1.
    pub plate: f32,
    pub locked: bool,
    /// The settings' font family (`None`: the default).
    pub font: Option<String>,
}

impl Look {
    /// The look the settings name; a value not offered is the default.
    pub fn of(get: impl Fn(&str) -> Option<String>) -> Look {
        let pick = |key: &str| get(key).filter(|v| !v.is_empty());
        let size = pick(SIZE).as_deref().and_then(size_of).unwrap_or(SIZES[0]);
        let colour = pick(COLOUR).as_deref().and_then(colour_of).unwrap_or(COLOURS[0].1);
        let plate = pick(PLATE).and_then(|v| v.parse().ok()).filter(|p| PLATES.contains(p)).unwrap_or(PLATES[0]);
        Look {
            size: size as f32,
            colour: argb(colour),
            plate: plate as f32 / 100.0,
            locked: pick(LOCKED).as_deref() == Some("on"),
            font: pick("font"),
        }
    }
}

/// The size `v` names: a whole number of dips in `SIZE_RANGE`.
pub fn size_of(v: &str) -> Option<u32> {
    v.trim().parse().ok().filter(|s| SIZE_RANGE.contains(s))
}

/// The colour `v` names (ARGB): one offered by its name, or `#RRGGBB` / `#RGB` (the `#` may be
/// left out).
pub fn colour_of(v: &str) -> Option<u32> {
    let v = v.trim();
    if let Some((_, c)) = COLOURS.iter().find(|(n, _)| *n == v) {
        return Some(*c);
    }
    let hex = v.strip_prefix('#').unwrap_or(v);
    if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let rgb = match hex.len() {
        6 => u32::from_str_radix(hex, 16).ok()?,
        3 => hex.chars().fold(0, |a, c| (a << 8) | (c.to_digit(16).unwrap_or(0) * 0x11)),
        _ => return None,
    };
    Some(0xFF00_0000 | rgb)
}

/// A typed colour as kept: `#RRGGBB`, upper case (`None`: not one; a name is one of the rows).
pub fn typed_colour(v: &str) -> Option<String> {
    let named = COLOURS.iter().any(|(n, _)| *n == v.trim());
    colour_of(v).filter(|_| !named).map(|c| format!("#{:06X}", c & 0xFF_FFFF))
}

/// A typed size as kept (`None`: not one in `SIZE_RANGE`).
pub fn typed_size(v: &str) -> Option<String> {
    size_of(v).map(|s| s.to_string())
}

/// The next size offered after `size` toward larger (`up`) or smaller ones, if there is one.
pub fn step_size(size: f32, up: bool) -> Option<u32> {
    let mut sizes = SIZES;
    sizes.sort_unstable();
    let size = size.round() as u32;
    if up {
        sizes.into_iter().find(|s| *s > size)
    } else {
        sizes.into_iter().rev().find(|s| *s < size)
    }
}

/// The song's time as the engine last said: `position` at `at`, going on while it plays.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SongClock {
    pub position: Duration,
    pub at: Option<Instant>,
    pub playing: bool,
}

impl SongClock {
    fn now(&self, now: Instant) -> Duration {
        match (self.playing, self.at) {
            (true, Some(at)) => self.position + now.saturating_duration_since(at),
            _ => self.position,
        }
    }
}

/// Maximum clock drift tolerated before waking the overlay thread during active playback.
const CLOCK_DRIFT_WAKE: Duration = Duration::from_millis(50);

/// Immutable lyric content shared between the player and overlay threads.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LyricsPayload {
    /// The lyrics with the layers the player knows laid under their lines.
    pub lyrics: Option<Arc<Lyrics>>,
    /// Every line of them is stamped word by word (`Lyrics::word_timed`): only then is the sung
    /// part swept.
    pub word_timed: bool,
    /// The face's words, shown while there are no lyrics.
    pub title: String,
    pub artist: String,
    /// The layer shown under the lines (a translation, else a reading) when the lyrics carry
    /// one and the lyrics page shows it; `None`: the group's own second line, else the next.
    pub layer: Option<String>,
}

/// Layered state handed across threads via cheap `Arc` clones and a `Copy` clock.
#[derive(Clone, Debug, Default)]
struct WireFeed {
    payload: Arc<LyricsPayload>,
    look: Option<Arc<Look>>,
    clock: SongClock,
    open: bool,
}

/// What the overlay shows, handed over whole when any of it changed.
#[derive(Clone, Debug, Default)]
pub struct Feed {
    /// The lyrics with the layers the player knows laid under their lines.
    pub lyrics: Option<Arc<Lyrics>>,
    /// Every line of them is stamped word by word (`Lyrics::word_timed`): only then is the sung
    /// part swept.
    pub word_timed: bool,
    /// The face's words, shown while there are no lyrics.
    pub title: String,
    pub artist: String,
    /// The layer shown under the lines (a translation, else a reading) when the lyrics carry
    /// one and the lyrics page shows it; `None`: the group's own second line, else the next.
    pub layer: Option<String>,
    pub clock: SongClock,
    pub look: Option<Look>,
    /// The overlay stays up; false: it closes.
    pub open: bool,
}

impl From<Feed> for WireFeed {
    fn from(f: Feed) -> Self {
        WireFeed {
            payload: Arc::new(LyricsPayload {
                lyrics: f.lyrics,
                word_timed: f.word_timed,
                title: f.title,
                artist: f.artist,
                layer: f.layer,
            }),
            look: f.look.map(Arc::new),
            clock: f.clock,
            open: f.open,
        }
    }
}

/// What the overlay tells the player.
pub enum FromOverlay {
    /// A press: the command's text (`Command`).
    Command(String),
    /// It could not open (no transparent window on this system).
    Failed(String),
}

/// A running overlay: what it is fed and its waker, once it has made one.
struct Link {
    feed: Arc<Mutex<WireFeed>>,
    waker: Arc<OnceLock<Waker>>,
}

impl Link {
    fn send(&self, feed: WireFeed) {
        *self.feed.locked() = feed;
        if let Some(w) = self.waker.get() {
            w.wake();
        }
    }
}

/// The player's side.
pub struct DesktopLyrics {
    link: Option<Link>,
    sent: WireFeed,
    /// Revisions of the track and layer selection in the last feed.
    versions: (u64, u64),
    /// Cached look derived from `SettingsFile::version()`.
    look_cache: Option<(u64, Arc<Look>)>,
    /// Cached `#desk` button element id.
    button_id: Option<Id>,
    to_player: Sender<FromOverlay>,
    pub from_overlay: Receiver<FromOverlay>,
    wake: Waker,
}

impl DesktopLyrics {
    /// Its presses come as `Msg::DesktopLyrics`.
    pub fn new(ui: &mut Ui) -> Self {
        let (to_player, from_overlay) = channel();
        DesktopLyrics {
            link: None,
            sent: WireFeed::default(),
            versions: (0, 0),
            look_cache: None,
            button_id: None,
            to_player,
            from_overlay,
            wake: ui.waker(Msg::DesktopLyrics),
        }
    }

    pub(crate) fn button_id(&mut self, ui: &Ui, doc: &Doc) -> Id {
        if let Some(id) = self.button_id {
            if ui.tree.alive(id) {
                return id;
            }
        }
        let id = doc.id("desk");
        self.button_id = Some(id);
        id
    }

    /// Returns the cached `Arc<Look>`, recomputing only when `settings.version()` moves.
    pub(crate) fn look_for(&mut self, settings: &crate::app::settings::SettingsFile) -> &Arc<Look> {
        let v = settings.version();
        if self.look_cache.as_ref().is_none_or(|(cv, _)| *cv != v) {
            let look = Arc::new(Look::of(|k| settings.get(k).map(str::to_owned)));
            self.look_cache = Some((v, look));
        }
        let (_, look) =
            self.look_cache.get_or_insert_with(|| (v, Arc::new(Look::of(|k| settings.get(k).map(str::to_owned)))));
        look
    }
}

/// Returns whether `next` advances normally from `prev` within [`CLOCK_DRIFT_WAKE`].
fn clock_within_drift(prev: SongClock, next: SongClock) -> bool {
    if prev == next {
        return true;
    }
    if !(prev.playing && next.playing) {
        return false;
    }
    let (Some(pa), Some(na)) = (prev.at, next.at) else {
        return false;
    };
    let at = pa.max(na);
    prev.now(at).abs_diff(next.now(at)) < CLOCK_DRIFT_WAKE
}

/// The kept place (`PLACE`: `x y`), if one is.
fn kept_place(v: Option<&str>) -> Option<Place> {
    let (x, y) = v?.split_once(' ')?;
    Some(Place { x: x.trim().parse().ok()?, y: y.trim().parse().ok()? })
}

/// The text of a place, as `PLACE` keeps it.
pub fn place_text(p: Place) -> String {
    format!("{} {}", p.x, p.y)
}

/// Inputs to an open overlay. A closed overlay has no frame input.
pub(crate) struct FrameIn<'a> {
    pub track: &'a novaui::Model<Option<NowPlayingTrack>>,
    pub layers_off: &'a novaui::Model<std::collections::BTreeSet<String>>,
    pub title: &'a str,
    pub artist: &'a str,
    pub clock: SongClock,
    pub look: Arc<Look>,
    pub place: Option<&'a str>,
}

pub(crate) fn present(d: &mut DesktopLyrics, ui: &mut Ui, button: Id, frame: Option<FrameIn<'_>>) {
    let Some(f) = frame else {
        if let Some(link) = d.link.take() {
            d.sent = WireFeed::default();
            d.versions = (0, 0);
            link.send(WireFeed::default());
            ui.tree.set_lit(button, false);
        }
        return;
    };
    let versions = (f.track.version(), f.layers_off.version());
    let payload_same =
        d.sent.open && d.versions == versions && d.sent.payload.title == f.title && d.sent.payload.artist == f.artist;
    let look_same = d.sent.look.as_ref().is_some_and(|l| Arc::ptr_eq(l, &f.look) || **l == *f.look);
    let clock_same = clock_within_drift(d.sent.clock, f.clock);
    if payload_same && look_same && clock_same {
        return;
    }
    // Place is an opening input only; while the window is up it owns its position.
    let link = d.link.get_or_insert_with(|| {
        ui.tree.set_lit(button, true);
        open(&d.to_player, &d.wake, &f.look, kept_place(f.place))
    });
    if !payload_same {
        let (lyrics, word_timed) = if !d.sent.open || d.versions.0 != versions.0 {
            let lyrics =
                f.track.as_ref().and_then(|t| t.lyrics.clone().map(|l| Arc::new(l.with_layers(&t.layers.layers))));
            let word_timed = lyrics.as_ref().is_some_and(|l| l.word_timed());
            (lyrics, word_timed)
        } else {
            (d.sent.payload.lyrics.clone(), d.sent.payload.word_timed)
        };
        let layer = if !d.sent.open || d.versions != versions {
            let carried = lyrics.as_ref().map(|l| l.layer_ids()).unwrap_or_default();
            ["trans", "roma"]
                .into_iter()
                .find(|id| carried.contains(id) && !f.layers_off.contains(*id))
                .map(str::to_owned)
        } else {
            d.sent.payload.layer.clone()
        };
        d.sent.payload = Arc::new(LyricsPayload {
            lyrics,
            word_timed,
            title: f.title.to_owned(),
            artist: f.artist.to_owned(),
            layer,
        });
    }
    if !look_same {
        d.sent.look = Some(f.look);
    }
    d.versions = versions;
    d.sent.clock = f.clock;
    d.sent.open = true;
    link.send(d.sent.clone());
}

/// The song's time as the engine last said (a test's pinned position stands still).
pub(crate) fn song_clock(p: &crate::playback::Playback) -> SongClock {
    let snap = &p.snap;
    #[cfg(any(test, feature = "test-support"))]
    if let Some(position) = p.pinned_position.filter(|_| p.opened) {
        return SongClock { position, at: None, playing: false };
    }
    SongClock { position: snap.position, at: snap.at, playing: snap.playing && !snap.buffering && p.snap_is_open() }
}

/// Starts the overlay at `place` (or the default), locked as the look says.
fn open(to_player: &Sender<FromOverlay>, wake: &Waker, look: &Look, place: Option<Place>) -> Link {
    let feed = Arc::new(Mutex::new(WireFeed::default()));
    let waker: Arc<OnceLock<Waker>> = Arc::new(OnceLock::new());
    let opts = OverlayOptions {
        title: "NovaPlayer".into(),
        width: 600.0,
        height: 140.0,
        place,
        lift: LIFT,
        click_through: look.locked,
        backend: Default::default(),
    };
    let (fail, fail_wake) = (to_player.clone(), wake.clone());
    let (f, w, out, wake) = (feed.clone(), waker.clone(), to_player.clone(), wake.clone());
    let started = novaui::platform::spawn_overlay(opts, move |ui| {
        let fed = ui.waker(Fed);
        let _ = w.set(fed.clone());
        let mut o = Overlay::new(ui, f, out, wake);
        o.fed = Some(fed);
        Box::new(o)
    });
    // It could not open: the player hears why (it turns the setting off).
    let tell = move |why: String| {
        let _ = fail.send(FromOverlay::Failed(why));
        fail_wake.wake();
    };
    match started {
        Ok(thread) => {
            let _ = std::thread::Builder::new().name("novaplayer-desktop-lyrics".into()).spawn(move || {
                if let Ok(Err(e)) = thread.join() {
                    tell(e.to_string());
                }
            });
        }
        Err(e) => tell(e.to_string()),
    }
    Link { feed, waker }
}

// ---- the overlay (its own thread) -----------------------------------------------------------

/// The overlay's waker: a feed came.
struct Fed;
/// The overlay's clock: the sweep's frames, the next line, the fades.
struct Tick;

/// What the lines show: the group they are of (`None`: no lyrics, or before the first), and
/// their texts.
#[derive(Clone, Debug, PartialEq)]
struct Lines {
    group: Option<usize>,
    first: String,
    second: String,
    second_alpha: f32,
}

enum LineFade {
    Idle(Lines),
    FadingOut { current: Lines, at: f64 },
}

#[derive(Clone, Copy)]
struct OverlayIds {
    content: Id,
    bar: Id,
    plate: Id,
    wash: Id,
    lines: Id,
    lock: Id,
    play: Id,
}

#[derive(Clone, Copy)]
struct OverlayBinds {
    line: BindId,
    second: BindId,
    has_second: BindId,
    second_alpha: BindId,
    sweep: BindId,
    size: BindId,
    colour: BindId,
    plate: BindId,
    wash: BindId,
    stage: BindId,
}

struct Overlay {
    doc: Doc,
    ids: Option<OverlayIds>,
    binds: Option<OverlayBinds>,
    /// Its own waker's registration, held while it runs: the player's copy goes with the
    /// player's link the moment it closes, and the last feed (close) must still arrive.
    fed: Option<Waker>,
    feed: Arc<Mutex<WireFeed>>,
    /// The feed as last taken.
    now: WireFeed,
    to_player: Sender<FromOverlay>,
    player: Waker,
    clock: novaui::Clock,
    /// The line crossfade state.
    fade: Option<LineFade>,
    /// The pointer is over the lines or the bar (`hovered`), over the bar itself (`over_bar`).
    hovered: bool,
    over_bar: bool,
    /// Touch linger deadline (s) keeping the unlocked control bar visible after a tap.
    touch_until: f64,
    /// What the window was last told: its click-through, and whether the look and hover stood
    /// so (`look`).
    through: Option<bool>,
    look: Option<(Arc<Look>, bool)>,
}

impl Overlay {
    fn new(ui: &mut Ui, feed: Arc<Mutex<WireFeed>>, to_player: Sender<FromOverlay>, player: Waker) -> Overlay {
        let sheet = novaui::dsl::parse(SHEET).unwrap_or_else(|e| panic!("desktop-lyrics.nui: {e}"));
        Overlay {
            doc: Doc::new(sheet),
            ids: None,
            binds: None,
            fed: None,
            feed,
            now: WireFeed::default(),
            to_player,
            player,
            clock: ui.clock(Tick),
            fade: None,
            hovered: false,
            over_bar: false,
            touch_until: 0.0,
            through: None,
            look: None,
        }
    }

    fn handles(&mut self) -> (OverlayIds, OverlayBinds) {
        let ids = *self.ids.get_or_insert_with(|| OverlayIds {
            content: self.doc.id("content"),
            bar: self.doc.id("bar"),
            plate: self.doc.id("plate"),
            wash: self.doc.id("wash"),
            lines: self.doc.id("lines"),
            lock: self.doc.id("lock"),
            play: self.doc.id("play"),
        });
        let binds = *self.binds.get_or_insert_with(|| OverlayBinds {
            line: self.doc.bind_handle("line"),
            second: self.doc.bind_handle("second"),
            has_second: self.doc.bind_handle("has-second"),
            second_alpha: self.doc.bind_handle("second-alpha"),
            sweep: self.doc.bind_handle("sweep"),
            size: self.doc.bind_handle("size"),
            colour: self.doc.bind_handle("colour"),
            plate: self.doc.bind_handle("plate"),
            wash: self.doc.bind_handle("wash"),
            stage: self.doc.bind_handle("stage"),
        });
        (ids, binds)
    }

    fn tell(&self, c: String) {
        let _ = self.to_player.send(FromOverlay::Command(c));
        self.player.wake();
    }

    /// Everything shown follows the feed and the time: the look, the lines, the sweep.
    fn present(&mut self, ui: &mut Ui) {
        if !self.now.open {
            ui.window.close();
            return;
        }
        let Some(look) = self.now.look.clone() else { return };
        let (ids, binds) = self.handles();
        self.apply_look(ui, ids, binds, &look);
        let pos = self.now.clock.now(Instant::now());
        let (lines, sweep, next) = lines_at_payload(&self.now.payload, pos);
        let t = ui.now();
        // A change of lines fades the old out, then the new in (each half of the fade).
        // Returning to the currently shown line mid-fade restores opacity to 1.0.
        let lines_el = ids.lines;
        let half = f64::from(LINE_FADE / 2.0);
        match self.fade.take() {
            None => self.show_lines(ui, &lines),
            Some(LineFade::Idle(current)) if current == lines => {
                self.fade = Some(LineFade::Idle(current));
            }
            Some(LineFade::Idle(current)) => {
                ui.tree.animate(lines_el, Prop::Opacity, 0.0, LINE_FADE / 2.0, Ease::Linear, t);
                self.clock.at(t + half);
                self.fade = Some(LineFade::FadingOut { current, at: t });
            }
            Some(LineFade::FadingOut { current, .. }) if current == lines => {
                ui.tree.animate(lines_el, Prop::Opacity, 1.0, LINE_FADE / 2.0, Ease::Linear, t);
                self.fade = Some(LineFade::Idle(current));
            }
            Some(LineFade::FadingOut { current, at }) => {
                if t >= at + half {
                    self.show_lines(ui, &lines);
                    ui.tree.animate(lines_el, Prop::Opacity, 1.0, LINE_FADE / 2.0, Ease::Linear, t);
                } else {
                    self.clock.at(at + half);
                    self.fade = Some(LineFade::FadingOut { current, at });
                }
            }
        }
        let shown_group = match &self.fade {
            Some(LineFade::Idle(s)) | Some(LineFade::FadingOut { current: s, .. }) => s.group,
            None => None,
        };
        let sweep = if shown_group == lines.group { sweep } else { -1.0 };
        self.doc.set_id(ui, binds.sweep, sweep);
        // Frames while the line is being sung; then nothing until the next line.
        if self.now.clock.playing {
            if sweep >= 0.0 && sweep < lines.first.chars().count() as f32 {
                self.clock.frame();
            } else if let Some(next) = next {
                let wait = next.saturating_sub(pos).as_secs_f64();
                self.clock.at(t + wait + 0.005);
            }
        }
        self.doc.update(ui);
    }

    fn show_lines(&mut self, ui: &mut Ui, l: &Lines) {
        let (_, binds) = self.handles();
        self.doc.set_id(ui, binds.line, l.first.as_str());
        self.doc.set_id(ui, binds.second, l.second.as_str());
        self.doc.set_id(ui, binds.has_second, !l.second.is_empty());
        self.doc.set_id(ui, binds.second_alpha, l.second_alpha);
        self.fade = Some(LineFade::Idle(l.clone()));
    }

    /// The look, the click-through and the hover's motion, when they changed.
    fn apply_look(&mut self, ui: &mut Ui, ids: OverlayIds, binds: OverlayBinds, look: &Arc<Look>) {
        // Locked, presses go through to what is under it, but not on the bar under the pointer.
        let through = look.locked && !self.over_bar;
        if self.through != Some(through) {
            self.through = Some(through);
            ui.window.set_click_through(through);
        }
        let shown_bar = self.hovered || (!look.locked && ui.now() < self.touch_until);
        if !look.locked && ui.now() < self.touch_until {
            self.clock.at(self.touch_until);
        }
        if self.look.as_ref().is_some_and(|(l, s)| *s == shown_bar && (Arc::ptr_eq(l, look) || **l == **look)) {
            return;
        }
        let was = self.look.replace((Arc::clone(look), shown_bar));
        let look_changed = was.as_ref().is_none_or(|(l, _)| !Arc::ptr_eq(l, look) && **l != **look);
        if look_changed {
            self.doc.set_id(ui, binds.size, look.size);
            self.doc.set_id(ui, binds.colour, look.colour);
            self.doc.set_id(ui, binds.plate, [0.0, 0.0, 0.0, look.plate]);
            // Over the plate's own black, the wash makes `HOVER_WASH` of it.
            let wash = if look.plate < HOVER_WASH { 1.0 - (1.0 - HOVER_WASH) / (1.0 - look.plate) } else { 0.0 };
            self.doc.set_id(ui, binds.wash, [0.0, 0.0, 0.0, wash]);
            let icon = if look.locked { Icon::LockOpen } else { Icon::LockClosed };
            ui.tree.set_icon(ids.lock, icon);
            let stage = ui.window.work_area().map_or(1600.0, |(w, _)| w * 0.9);
            self.doc.set_id(ui, binds.stage, stage);
            if was.as_ref().is_none_or(|(l, _)| l.font != look.font) {
                ui.tree.set_font(look.font.as_deref());
            }
        }
        let t = ui.now();
        let on = |b: bool| if b { 1.0 } else { 0.0 };
        let plate = if shown_bar && look.locked { LOCKED_HOVER } else { 1.0 };
        ui.tree.animate(ids.bar, Prop::Opacity, on(shown_bar), HOVER_FADE, Ease::Linear, t);
        ui.tree.animate(ids.plate, Prop::Opacity, plate, HOVER_FADE, Ease::Linear, t);
        ui.tree.animate(ids.wash, Prop::Opacity, on(shown_bar && !look.locked), HOVER_FADE, Ease::Linear, t);
    }

    /// The play button shows what a press does.
    fn play_icon(&mut self, ui: &mut Ui) {
        let icon = if self.now.clock.playing { Icon::PauseFilled } else { Icon::PlayFilled };
        let play = self.handles().0.play;
        ui.tree.set_icon(play, icon);
    }
}

/// The lines at `pos`, how far the first is sung (chars; -1: none, as before it starts; lyrics
/// not stamped word by word have the line sung whole), and when the next line starts.
fn lines_at_payload(payload: &LyricsPayload, pos: Duration) -> (Lines, f32, Option<Duration>) {
    let none = |first: &str, second: &str| Lines {
        group: None,
        first: first.to_owned(),
        second: second.to_owned(),
        second_alpha: LAYER_ALPHA,
    };
    let Some(lyrics) = payload.lyrics.as_ref().filter(|l| !l.groups.is_empty()) else {
        return (none(&payload.title, &payload.artist), -1.0, None);
    };
    let groups = &lyrics.groups;
    // Before the first line: it stands, not yet sung, until it starts.
    let started = lyrics.current(pos);
    let i = started.unwrap_or(0);
    let g = &groups[i];
    let next = groups.get(i + 1);
    let first = g.lines.first().cloned().unwrap_or_else(|| "\u{266A}".to_owned());
    let (second, alpha) = match payload.layer.as_deref().and_then(|id| g.layers.iter().find(|(l, _)| l == id)) {
        Some((_, text)) => (text.clone(), LAYER_ALPHA),
        None => match g.lines.get(1) {
            Some(text) => (text.clone(), LAYER_ALPHA),
            None => (next.and_then(|n| n.lines.first()).cloned().unwrap_or_default(), NEXT_ALPHA),
        },
    };
    let lines_from = |sung: f32, next: Option<Duration>| {
        (Lines { group: Some(i), first: first.clone(), second: second.clone(), second_alpha: alpha }, sung, next)
    };
    if started.is_none() {
        return lines_from(-1.0, Some(g.at));
    }
    // Swept by its words only where every line is stamped so; else the line is lit whole.
    let end = next.map(|n| n.at);
    let whole = first.chars().count() as f32;
    let sung = if payload.word_timed { g.sung(pos, end).unwrap_or(whole) } else { whole };
    lines_from(sung, end.filter(|at| *at > pos))
}

#[cfg(test)]
fn lines_at(feed: &Feed, pos: Duration) -> (Lines, f32, Option<Duration>) {
    let payload = LyricsPayload {
        lyrics: feed.lyrics.clone(),
        word_timed: feed.word_timed,
        title: feed.title.clone(),
        artist: feed.artist.clone(),
        layer: feed.layer.clone(),
    };
    lines_at_payload(&payload, pos)
}

impl App for Overlay {
    fn init(&mut self, ui: &mut Ui) {
        ui.tree.set_clear([0.0; 4]);
        let root = ui.tree.root();
        self.doc.build(ui, root).unwrap_or_else(|e| panic!("desktop-lyrics.nui: {e}"));
        let (_, binds) = self.handles();
        self.doc.set_id(ui, binds.line, "");
        self.doc.set_id(ui, binds.second, "");
        self.doc.set_id(ui, binds.has_second, false);
        self.doc.set_id(ui, binds.second_alpha, 1.0);
        self.doc.set_id(ui, binds.sweep, -1.0);
        self.now = self.feed.locked().clone();
        self.present(ui);
        self.play_icon(ui);
    }

    fn event(&mut self, ui: &mut Ui, ev: Event) {
        let ids = self.handles().0;
        match ev {
            Event::Message(m) if m.is::<Fed>() => {
                self.now = self.feed.locked().clone();
                self.play_icon(ui);
            }
            Event::Click { action: Some(a), .. } => {
                let size = self.now.look.as_ref().map_or(SIZES[0] as f32, |l| l.size);
                if ui.is_touch() {
                    self.touch_until = if a.name == "lock" || a.name == "set" { 0.0 } else { ui.now() + 3.0 };
                }
                match a.name.as_str() {
                    "lock" => {
                        let locked = self.now.look.as_ref().is_some_and(|l| l.locked);
                        self.tell(format!("set:{LOCKED}:{}", if locked { "off" } else { "on" }));
                    }
                    "smaller" | "larger" => {
                        if let Some(s) = step_size(size, a.name == "larger") {
                            self.tell(format!("set:{SIZE}:{s}"));
                        }
                    }
                    _ => self.tell(a.to_string()),
                }
            }
            Event::Click { action: None, .. } if ui.is_touch() => {
                if self.now.look.as_ref().is_some_and(|l| !l.locked) {
                    self.touch_until = if ui.now() < self.touch_until { 0.0 } else { ui.now() + 3.0 };
                }
            }
            Event::Hover { id, on } if id == ids.content => self.hovered = on,
            Event::Hover { id, on } if id == ids.bar => self.over_bar = on,
            Event::Moved => {
                if let Some(p) = ui.window.place() {
                    self.tell(format!("set:{PLACE}:{}", place_text(p)));
                }
            }
            _ => {}
        }
        // Every turn it is woken, whatever woke it (its own resize too), asks again for what
        // comes next: a turn that asks for no frame stops the sweep's clock.
        self.present(ui);
    }

    /// The window follows its content's laid-out size.
    fn after_layout(&mut self, ui: &mut Ui) {
        self.doc.update(ui);
        let content = self.handles().0.content;
        let r = ui.tree.rect(content);
        let k = ui.scale();
        ui.window.set_size(r.w as f32 / k, r.h as f32 / k);
    }

    /// The plate moves it, unless it is locked; the bar's buttons are buttons.
    fn nc_hit(&self, ui: &Ui, x: i32, y: i32) -> NcHit {
        let locked = self.now.look.as_ref().is_some_and(|l| l.locked);
        let plate = self.ids.map_or_else(|| self.doc.id("plate"), |ids| ids.plate);
        if !locked && ui.tree.rect(plate).contains(x, y) {
            NcHit::Caption
        } else {
            NcHit::Client
        }
    }
}

/// The overlay as it draws `feed` at `pos`, headless: for tests and screenshots.
#[cfg(any(test, feature = "test-support"))]
pub mod headless {
    use super::*;

    /// An overlay in `ui` fed `feed`, its first turn run and laid out: what its window shows.
    pub fn overlay(ui: &mut Ui, feed: Feed) -> Box<dyn App> {
        let (tx, _rx) = channel();
        let player = ui.waker(Fed);
        let mut o = Overlay::new(ui, Arc::new(Mutex::new(feed.into())), tx, player);
        o.init(ui);
        novaui::app::settle(&mut o, ui, 0);
        Box::new(o)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lrc(text: &str) -> Option<Arc<Lyrics>> {
        Lyrics::parse(text).map(Arc::new)
    }

    /// The second line is the layer shown (a line stamped under the line is one), else the next
    /// line; before the first line, the first stands unsung.
    #[test]
    fn the_second_line_is_the_translation_else_the_next_line() {
        let s = Duration::from_secs;
        let mut feed =
            Feed { lyrics: lrc("[00:01.00]one\n[00:03.00]two\n[00:03.00]deux\n[00:05.00]three"), ..Feed::default() };
        let (l, sweep, next) = lines_at(&feed, Duration::from_millis(500));
        assert_eq!((l.first.as_str(), l.second.as_str(), sweep, next), ("one", "two", -1.0, Some(s(1))));
        let (l, ..) = lines_at(&feed, s(1));
        assert_eq!((l.first.as_str(), l.second.as_str(), l.second_alpha), ("one", "two", NEXT_ALPHA));
        let (l, ..) = lines_at(&feed, s(4));
        assert_eq!(
            (l.first.as_str(), l.second.as_str(), l.second_alpha),
            ("two", "three", NEXT_ALPHA),
            "its layer not shown"
        );
        feed.layer = Some("trans".into());
        let (l, ..) = lines_at(&feed, s(4));
        assert_eq!((l.first.as_str(), l.second.as_str(), l.second_alpha), ("two", "deux", LAYER_ALPHA));
        let layers = [crate::library::Layer { id: "trans".into(), name: "t".into(), lrc: "[00:01.00]un".into() }];
        feed.lyrics = feed.lyrics.map(|l| Arc::new((*l).clone().with_layers(&layers)));
        feed.layer = Some("trans".into());
        let (l, ..) = lines_at(&feed, s(2));
        assert_eq!((l.first.as_str(), l.second.as_str()), ("one", "un"));
        let (l, _, next) = lines_at(&feed, s(6));
        assert_eq!((l.first.as_str(), l.second.as_str(), next), ("three", "", None));
    }

    /// Lyrics stamped word by word are swept by their words; lyrics with a line not stamped so
    /// are not swept (the line is lit whole), nor woken for frames.
    #[test]
    fn only_lyrics_stamped_word_by_word_are_swept() {
        let timed = |text: &str| {
            let lyrics = lrc(text);
            Feed { word_timed: lyrics.as_ref().is_some_and(|l| l.word_timed()), lyrics, ..Feed::default() }
        };
        let feed = timed(
            "[00:00.00]<00:00.00>ab<00:01.00>cd<00:03.00>
[00:04.00]
[00:05.00]<00:05.00>x",
        );
        let (_, sweep, _) = lines_at(&feed, Duration::from_millis(2000));
        assert!((sweep - 3.0).abs() < 1e-4, "{sweep}");
        for text in [
            "[00:00.00]abcd
[00:04.00]x",
            "[00:00.00]<00:00.00>ab<00:01.00>cd<00:03.00>
[00:04.00]x",
        ] {
            let feed = timed(text);
            assert!(!feed.word_timed, "{text}");
            let (_, sweep, next) = lines_at(&feed, Duration::from_secs(1));
            assert_eq!((sweep, next), (4.0, Some(Duration::from_secs(4))), "{text}");
        }
    }

    /// The overlay's own resize (its window follows the lines' size) does not stop the sweep:
    /// every turn it is woken asks for the next frame again. It used to return early, its clock
    /// asked nothing that turn and stopped, and the line stood still at its first word until
    /// the pointer came over it.
    #[test]
    fn its_own_resize_does_not_stop_the_sweep() {
        let mut ui = Ui::new(600, 160, 1.0);
        let lyrics = lrc("[00:00.00]<00:00.00>ab<00:10.00>cd<00:20.00>
[00:30.00]<00:30.00>x");
        let feed = Feed {
            word_timed: true,
            lyrics,
            clock: SongClock { position: Duration::from_secs(5), at: Some(Instant::now()), playing: true },
            look: Some(Look::of(|_| None)),
            open: true,
            ..Feed::default()
        };
        let (tx, _rx) = channel();
        let player = ui.waker(Fed);
        let mut o = Overlay::new(&mut ui, Arc::new(Mutex::new(feed.into())), tx, player);
        o.init(&mut ui);
        novaui::app::settle(&mut o, &mut ui, 0);
        assert!(o.clock.ticking(), "sung: frames");
        o.event(&mut ui, Event::Resized);
        novaui::app::settle(&mut o, &mut ui, 0);
        assert!(o.clock.ticking(), "still sung after its resize");
    }

    /// − and + step through the sizes offered, and stop at the ends.
    #[test]
    fn the_size_steps_through_the_sizes_offered() {
        assert_eq!(step_size(32.0, true), Some(36));
        assert_eq!(step_size(32.0, false), Some(28));
        assert_eq!(step_size(56.0, true), None);
        assert_eq!(step_size(24.0, false), None);
        assert_eq!(step_size(31.0, true), Some(32), "from a typed size, the next offered");
        let size = |v: &str| Look::of(|k| (k == SIZE).then(|| v.to_owned())).size;
        assert_eq!(size("31"), 31.0, "a typed size in range is kept");
        for bad in ["8", "500", "big", ""] {
            assert_eq!(size(bad), SIZES[0] as f32, "{bad:?}: the default");
        }
    }

    /// A colour by its name or typed as hex (with or without `#`, six or three digits); anything
    /// else is the default.
    #[test]
    fn a_colour_is_named_or_typed() {
        let colour = |v: &str| Look::of(|k| (k == COLOUR).then(|| v.to_owned())).colour;
        assert_eq!(colour("pink"), argb(0xFFFF8FC8));
        assert_eq!(colour("#FF8800"), argb(0xFFFF8800));
        assert_eq!(colour("ff8800"), argb(0xFFFF8800));
        assert_eq!(colour("#f80"), argb(0xFFFF8800));
        assert_eq!(colour("#12345"), argb(COLOURS[0].1), "five digits: the default");
        assert_eq!(colour("purple-ish"), argb(COLOURS[0].1));
        assert_eq!(typed_colour("#f80").as_deref(), Some("#FF8800"));
        assert_eq!(typed_colour("pink"), None, "a name is a row, not a typed colour");
    }

    /// The overlay paints its plate and nothing around it: the window is transparent past the
    /// plate's corners, the plate the settings' black where no text is (60% here; none by
    /// default).
    #[test]
    fn the_overlay_paints_only_its_plate() {
        let (w, h) = (600, 160);
        let mut ui = Ui::new(w, h, 1.0);
        let feed = Feed {
            title: "Title".into(),
            artist: "Artist".into(),
            look: Some(Look::of(|k| (k == PLATE).then(|| "60".to_owned()))),
            open: true,
            ..Feed::default()
        };
        let _app = headless::overlay(&mut ui, feed);
        let mut be = novaui::backend::Software::new(w, h);
        novaui::backend::frame(&mut ui.tree, &mut be, 0.0);
        let px = novaui::backend::Backend::readback(&mut be);
        let at = |x: i32, y: i32| px[(y * w + x) as usize];
        assert_eq!(at(0, 0) >> 24, 0, "transparent where nothing paints");
        // The plate's left edge, half way down its lines: 60% black.
        let row = h - 30;
        let first = (0..w).find(|x| at(*x, row) >> 24 != 0).expect("a plate");
        let a = at(first + 4, row) >> 24;
        assert!((150..=156).contains(&a), "the plate's alpha {a}");
    }

    /// The kept place reads back as it was written.
    #[test]
    fn the_place_is_kept_as_written() {
        let p = Place { x: -1280, y: 1225 };
        assert_eq!(kept_place(Some(&place_text(p))), Some(p));
        assert_eq!(kept_place(Some("")), None);
        assert_eq!(kept_place(None), None);
    }

    #[test]
    fn returning_to_current_line_mid_fade_restores_opacity() {
        let mut ui = Ui::new(400, 120, 1.0);
        let (tx, _) = std::sync::mpsc::channel();
        let feed = Arc::new(Mutex::new(WireFeed::from(Feed {
            open: true,
            look: Some(Look::of(|_| None)),
            ..Default::default()
        })));
        let waker = ui.waker(Tick);
        let mut ov = Overlay::new(&mut ui, feed, tx, waker);
        let root = ui.tree.root();
        ov.doc.build(&mut ui, root).unwrap();
        let lines_el = ov.doc.id("lines");
        let a = Lines { group: Some(0), first: "first".into(), second: String::new(), second_alpha: 1.0 };
        ov.show_lines(&mut ui, &a);
        ov.fade = Some(LineFade::FadingOut { current: a.clone(), at: 0.0 });
        ui.tree.set_opacity(lines_el, 0.2);
        let t = 0.05;
        let half = f64::from(LINE_FADE / 2.0);
        if let Some(LineFade::FadingOut { current, .. }) = ov.fade.take() {
            if current == a {
                ui.tree.animate(lines_el, Prop::Opacity, 1.0, LINE_FADE / 2.0, Ease::Linear, t);
                ov.fade = Some(LineFade::Idle(current));
            }
        }
        assert!(matches!(ov.fade, Some(LineFade::Idle(ref l)) if *l == a));
        ui.tree.tick(t + half + 0.05);
        assert!(ui.tree.prop(lines_el, Prop::Opacity) > 0.99);
    }
}
