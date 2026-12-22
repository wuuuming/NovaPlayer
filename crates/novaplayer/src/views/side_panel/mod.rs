//! The side panel: queue (virtualized rows), lyrics, song info; its pages and motion (spec, "Now-playing face",
//! "Lyrics", "Queue page" and "Song info page").

mod info;
mod lyrics;
pub use lyrics::parse_style;
mod queue;
mod select;
pub use select::Selection;

use crate::app::{Job, NowPlayingTrack};
use crate::library::queue::Queue;
use crate::library::store::Store;
use crate::library::{self, Lyrics, Song};
use novaui::dsl::{BindId, Doc, Val};
use novaui::*;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

#[derive(Clone, Copy)]
struct SidePanelIds {
    queue_pane: Id,
    lyrics_pane: Id,
    info_pane: Id,
    info_rows: Id,
    queue_rail: novaui::widgets::scroll::Parts,
    lyrics_rail: novaui::widgets::scroll::Parts,
    side_panel: Id,
    q_list: Id,
    q_empty: Id,
    q_select: Id,
    panel_back: Id,
    lyrics: Id,
    layers: [Id; library::LAYER_ORDER.len()],
    search: Id,
}

#[derive(Clone, Copy)]
struct SidePanelBinds {
    list_name: BindId,
    queue_caption: BindId,
    search_focused: BindId,
    search_clearable: BindId,
}

pub const ROW_H: f32 = 64.0;
const LYRIC_FOCUS: f32 = 0.35;
const LYRIC_MOTION: f32 = 0.30;
const LYRIC_EDGE: f32 = 96.0;
const BROWSE_SECS: f64 = 3.0;
const PANEL_MOTION: f32 = 0.30;
/// Thumbnails kept for rows (the least recently shown goes past this).
const THUMB_SLOTS: usize = 96;
/// A page of the side panel giving way to another (b7b33f5 lane_page.rs): 0.3 s on the smoothstep,
/// each page travelling 48 dips the way the turn goes.
const TURN_SECS: f32 = 0.30;
const TURN_DIST: f32 = 48.0;
/// A new search's or narrowing's rows rise this far into place over the turn.
const RISE_DIST: f32 = 24.0;
/// Its curve: WinUI's fast-out.
const SHIFT_EASE: Ease = Ease::Bezier(0.1, 0.9, 0.2, 1.0);

/// A page turning in, a level deeper or back out (`deeper`): from 48 dips (`chrome_scale`: the chrome's
/// factor) the way the turn goes, on the smoothstep. The queue's narrowings and the info page
/// turn this way, and so do the settings page's levels.
pub(crate) fn turn_in(ui: &mut Ui, id: Id, deeper: bool, c: f32, now: f64) {
    let sign = if deeper { c } else { -c };
    ui.tree.enter(id, Pose::clear_x(-sign * TURN_DIST), TURN_SECS, Ease::Smooth, now);
}

/// What the side panel shows: open or folded, the page (kept while folded), and the info page
/// over it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Shown {
    pub open: bool,
    pub page: Page,
    pub info_up: bool,
}

impl Shown {
    /// The panel is open with the song's info over its page.
    pub fn shows_info(&self) -> bool {
        self.open && self.info_up
    }

    /// The panel is open on `page`, nothing over it.
    pub fn shows(&self, page: Page) -> bool {
        self.open && !self.info_up && self.page == page
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Page {
    #[default]
    Queue,
    Lyrics,
}

/// What the queue's rows are of: the list's version, its order's version and the narrowing.
pub type Listed = (u64, u64, Option<Narrow>);

/// A search's result, landed from its worker (`SidePanel::found`).
pub struct Found {
    pub of: Listed,
    pub positions: Vec<usize>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Narrow {
    pub text: String,
    pub artist: Option<String>,
    pub album: Option<String>,
}

impl Narrow {
    /// It is a search: words only, no artist or album.
    pub fn is_search(&self) -> bool {
        self.artist.is_none() && self.album.is_none()
    }

    /// Something is typed: the rows are ranked by how well it is found (`Queue::filter`), not in
    /// play order, so they cannot be dragged into another place.
    pub fn ranked(&self) -> bool {
        !self.text.trim().is_empty()
    }
}

struct RowEl {
    root: Id,
    name: Id,
    artist: Id,
    sep: Id,
    album: Id,
    len: Id,
    remove: Id,
    grip: Id,
    /// Multi-select's mark: shown on a chosen row, in the grip's place.
    check: Id,
    thumb: Id,
    rule: Id,
    idx: usize,
    /// Last sync frame generation in which this row was live.
    gen: u64,
}

struct GroupEl {
    root: Id,
    lines: Vec<Id>,
    /// The doc binding handles of its lyric style contract values (`lyrics::STYLE_KEYS` order).
    keys: [BindId; 8],
    /// Its first line has word timing (it sweeps while sung).
    words: bool,
    /// Its time window (`lyrics::TIME_BEFORE`, `TIME_AFTER`), seconds.
    window: (f32, f32),
    /// Its layer lines (a romanisation, a translation).
    layers: Vec<LayerEl>,
    /// In a duet, sung by the second voice (or a later one): its lines stand at the far side.
    far: bool,
}

/// A layer line under a group, and where its fold stands: `x` 0 folded away under the group's
/// line, 1 unfolded, moved by a spring (`v` its speed) once `wait` (its place in the ripple) is
/// over.
struct LayerEl {
    /// Index in `library::LAYER_ORDER`.
    kind: usize,
    /// The clipping box; the line in it.
    wrap: Id,
    line: Id,
    x: f32,
    v: f32,
    wait: f32,
    /// The line's height when last laid out (0: never yet): a layer out of the group (folded)
    /// is not laid out, and opens from this.
    full: f32,
}

/// A middle-button autoscroll in progress.
#[derive(Clone, Copy, Debug)]
pub struct Autoscroll {
    pub anchor: i32,
    pub pointer: i32,
    /// Moved further than the dead zone while the button was held: releasing ends it.
    pub dragged: bool,
    /// Released without moving: the scroll runs on until the next press.
    pub latched: bool,
    pub last: f64,
}

/// Mutually exclusive pointer/list interaction modes for the queue.
#[derive(Default)]
enum QueueInteract {
    #[default]
    Idle,
    /// Middle-button autoscroll (browsers').
    Autoscroll(Autoscroll),
    /// A row being dragged; carries pointer y, list height (dips), and last scroll tick time.
    DragRow { pointer: Option<(f32, f32, f64)> },
    /// Multi-select mode (`select`).
    Select(Selection),
}

/// Chrome, motion, geometry, and cached document handles for the side panel shell.
#[derive(Default)]
struct PanelShell {
    /// The page last shown, as (pane, depth, narrowing): a change is a turn.
    turn_key: Option<(&'static str, u8, Option<Narrow>)>,
    /// The open amount's motion (`SidePanel::open_amount` is its value at the last present).
    open: novaui::anim::Tween,
    /// The lyrics page was showing when the lyrics went (a song without them, or not yet with
    /// them): it comes back with lyrics (`set_lyrics`), unless a page is chosen meanwhile.
    lyrics_wanted: bool,
    /// The kept top row to put the queue at when its list is first shown (`restore`).
    restore_top: Option<f32>,
    /// The list version the kept row is for (the first list shown that has rows).
    restore_for: Option<u64>,
    /// The queue's top row (its whole list's) to keep, rounded to a hundredth of a row.
    kept_top: f32,
    /// The panel was opened (true) or closed since the last present: its slide and fade start.
    panel_turn: Option<bool>,
    /// Geometry (dips).
    rect: Option<(f32, f32, f32, f32)>,
    last_tick: f64,
    ids: Option<SidePanelIds>,
    binds: Option<SidePanelBinds>,
    rail_skin: Option<novaui::widgets::scroll::Skin>,
}

/// Virtualized queue list state, search ranking, scroll motion, and interaction mode.
#[derive(Default)]
struct QueueView {
    rows: HashMap<Id, RowEl>,
    /// The queue's rows: which places are live, the carried one, those giving way.
    list: Option<novaui::widgets::VirtualList>,
    version: u64,
    /// Shared so a present holds it without copying 20 000 entries.
    positions: std::rc::Rc<Vec<usize>>,
    /// What `positions` are of: the list's version and order version, and the narrowing.
    positions_key: Listed,
    /// A search running on a worker for the narrowing typed (`queue::filter`), and what it is
    /// for; dropped (and so called off) when another is typed. The rows shown stay until it
    /// lands (`found`).
    searching: Option<(Listed, novaui::Task)>,
    /// The shown list's songs' signatures (`queue::signatures`) while a search is typed over it,
    /// with the list version they are of: made by the first search's worker, shared by the next.
    signatures: Option<(u64, Arc<OnceLock<Vec<crate::app::query::Signature>>>)>,
    /// The row pitch and list height the scroll was last laid out at: a resize keeps the same
    /// row at the top (the scroll is rescaled with the pitch, not left in dips).
    last_rh: f32,
    last_lh: f32,
    target: f32,
    /// The queue's scroll: its motion toward the list's goal, its rail, and what a wheel, a
    /// finger and the rail do to it.
    scroller: novaui::widgets::scroll::Scroller,
    /// Mutually exclusive interaction mode (idle, autoscroll, row drag, multi-select).
    interact: QueueInteract,
    listed_version: u64,
    row_gen: u64,
    rows_frame_gen: u64,
    /// The narrowing the rows were last listed for: a new one snaps the scroll and the rows rise
    /// into place instead of the list sliding across to them.
    listed_narrow: Option<Option<Narrow>>,
    last_pos: usize,
}

/// LRU thumbnail cache, in-flight requests, album picture sharing, and retry schedule.
#[derive(Default)]
struct ThumbCache {
    thumbs: HashMap<usize, (novaui::ImageHandle, u64)>,
    thumb_tick: u64,
    requested: HashSet<usize>,
    row_version: u64,
    wanted: Arc<Mutex<(u64, u64, HashSet<usize>)>>,
    /// Songs whose file has no picture to make a row cover of (asked once).
    no_thumb: HashSet<usize>,
    /// A local album's row that holds (or is reading) the album's picture, by `album_of`: the
    /// album's other rows show that one instead of each reading the same picture from its file.
    albums: HashMap<(PathBuf, String), usize>,
    /// Rows whose online song's face could not be had (a timeout, a dropped connection): asked
    /// again at the time, a few times (idx → (when, tries)).
    thumb_retry: HashMap<usize, (f64, u8)>,
}

/// Lyrics view state: parsed lyrics, adopted style, group layout, scroll/browse, and layer springs.
struct LyricsView {
    lyrics: Option<Lyrics>,
    groups: Vec<GroupEl>,
    /// The lyric style the lines are drawn with, as adopted: `None` until the lines are next
    /// built (`present_lyrics`).
    style: Option<novaui::dsl::Adopted>,
    /// The chosen style's `.nui` (the setting `lyric-style`); `None`: the built-in one.
    style_src: Option<String>,
    /// The style changed: the adopted one goes once the lines drawn with it are gone.
    restyle: bool,
    /// The lyric style reads `time` (contract v1): visible groups in their window want frames.
    timed: bool,
    heights: Vec<f32>,
    anchors: Vec<f32>,
    layout_dirty: bool,
    pane_w: f32,
    style_key: (i32, i32),
    sung: Option<usize>,
    leaving: Option<usize>,
    scroll: f32,
    scroll_from: f32,
    motion: novaui::anim::Tween,
    /// How far the reader has scrolled the lyrics off the sung line (dips), as shown, and its
    /// glide; it glides back once `browse_until` passes.
    browse: f32,
    browse_scroll: novaui::widgets::scroll::Scroller,
    browse_until: f64,
    started: bool,
    active: bool,
    /// The lyrics page began to show since the last post-layout phase (its scroll jumps).
    entering: bool,
    /// The seek came from a clicked line: the lyrics glide there instead of standing there.
    seek_glides: bool,
    /// The lyrics changed since their elements were made.
    stale: bool,
    /// Each layer of `library::LAYER_ORDER` is on (its lines unfold; off, they fold away): the
    /// player's choice (`now_playing.layers_off`), as this panel shows it.
    layer_on: [bool; library::LAYER_ORDER.len()],
    /// Switched since the last tick: its lines get their places in the ripple.
    layer_kick: [bool; library::LAYER_ORDER.len()],
    /// The layer lines are at rest where `layer_on` puts them (nothing to write).
    layers_placed: bool,
    /// When the layer springs last stepped (while they move).
    layer_clock: f64,
}

impl LyricsView {
    fn new(off: std::collections::BTreeSet<String>) -> Self {
        LyricsView {
            lyrics: None,
            groups: Vec::new(),
            style: None,
            style_src: None,
            restyle: false,
            timed: false,
            heights: Vec::new(),
            anchors: Vec::new(),
            layout_dirty: true,
            pane_w: 0.0,
            style_key: (0, 0),
            sung: None,
            leaving: None,
            scroll: 0.0,
            scroll_from: 0.0,
            motion: novaui::anim::Tween::rest(1.0),
            browse: 0.0,
            browse_scroll: Default::default(),
            browse_until: 0.0,
            started: false,
            active: false,
            entering: false,
            seek_glides: false,
            stale: false,
            layer_on: library::LAYER_ORDER.map(|id| !off.contains(id)),
            layer_kick: Default::default(),
            layers_placed: false,
            layer_clock: 0.0,
        }
    }
}

/// Song info page state: generated element rows, scroll, and prepared label/value groups.
#[derive(Default)]
struct InfoView {
    rows: Vec<Id>,
    /// How far the info page is scrolled (dips from its top) when it does not fit.
    scroll: novaui::widgets::scroll::Scroller,
    /// The info page's rows (group → label, value), made into elements at present.
    groups: Vec<Vec<(&'static str, String)>>,
    stale: bool,
}

pub struct SidePanel {
    /// Its frames and deadlines (`novaui::Clock`).
    pub clock: novaui::Clock,
    /// The wake for the sung lyric's next line: one deadline, replaced as the song plays, seeks
    /// or pauses (`Clock::cancel`), so a stale one never fires.
    pub line_clock: novaui::Clock,
    /// What the panel shows. Changing it notifies whoever follows it (the plugin controls'
    /// context, `Msg::Controls`).
    pub shown: novaui::Model<Shown>,
    /// The song the info page describes when it is not the one that plays (a queue row's
    /// 歌曲信息); `None`: the playing one, followed as it changes.
    pub info_of: Option<Song>,
    pub narrow: Option<Narrow>,
    pub open_amount: f32,
    pub follow_current: bool,
    /// The locate button: ease to the playing song.
    pub locate: bool,
    /// The shown list is the one the loaded song plays from (its row is marked as playing).
    pub shows_playing: bool,
    pub just_seeked: bool,
    /// The layout's text factor.
    pub scale: crate::views::layout::Scale,
    /// Carried row state (kept in step with `QueueInteract::DragRow`).
    pub drag: Option<(usize, f32, f32)>,
    shell: PanelShell,
    queue: QueueView,
    thumbs: ThumbCache,
    lyrics: LyricsView,
    info: InfoView,
}

/// The first time in `(now, end]` at which `seen` holds (it holds from then on: a motion that
/// only goes one way), to a tenth of a millisecond; `end` when it never does before.
fn next_seen(now: f64, end: f64, seen: impl Fn(f64) -> bool) -> f64 {
    if end <= now || !seen(end) {
        return end.max(now);
    }
    let (mut lo, mut hi) = (now, end);
    while hi - lo > 1e-4 {
        let mid = (lo + hi) / 2.0;
        if seen(mid) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    hi
}

impl SidePanel {
    /// Its clocks deliver `Msg::SidePanel`; `off`: the lyric layers switched off (kept).
    pub fn new(ui: &mut novaui::Ui, off: std::collections::BTreeSet<String>) -> Self {
        SidePanel {
            clock: ui.clock(crate::app::Msg::SidePanel),
            line_clock: ui.clock(crate::app::Msg::SidePanel),
            shown: Default::default(),
            info_of: Default::default(),
            narrow: Default::default(),
            open_amount: Default::default(),
            follow_current: Default::default(),
            locate: Default::default(),
            shows_playing: Default::default(),
            just_seeked: Default::default(),
            scale: Default::default(),
            drag: Default::default(),
            shell: PanelShell::default(),
            queue: QueueView::default(),
            thumbs: ThumbCache::default(),
            lyrics: LyricsView::new(off),
            info: InfoView::default(),
        }
    }

    fn ensure_ids(&mut self, ui: &Ui, doc: &Doc) -> SidePanelIds {
        if let Some(ids) = self.shell.ids {
            if ui.tree.alive(ids.side_panel) {
                return ids;
            }
        }
        let ids = SidePanelIds {
            queue_pane: doc.id("queue-pane"),
            lyrics_pane: doc.id("lyrics-pane"),
            info_pane: doc.id("info-pane"),
            info_rows: doc.id("info-rows"),
            queue_rail: novaui::widgets::scroll::Parts {
                root: doc.id("queue-rail"),
                track: doc.id("queue-rail-track"),
                thumb: doc.id("queue-rail-thumb"),
            },
            lyrics_rail: novaui::widgets::scroll::Parts {
                root: doc.id("lyrics-rail"),
                track: doc.id("lyrics-rail-track"),
                thumb: doc.id("lyrics-rail-thumb"),
            },
            side_panel: doc.id("side-panel"),
            q_list: doc.id("q-list"),
            q_empty: doc.id("q-empty"),
            q_select: doc.id("q-select"),
            panel_back: doc.id("panel-back"),
            lyrics: doc.id("lyrics"),
            layers: library::LAYER_ORDER.map(|id| doc.id(&format!("layer-{id}"))),
            search: doc.id("search"),
        };
        self.shell.ids = Some(ids);
        ids
    }

    fn ensure_binds(&mut self, doc: &mut Doc) -> SidePanelBinds {
        *self.shell.binds.get_or_insert_with(|| SidePanelBinds {
            list_name: doc.bind_handle("list-name"),
            queue_caption: doc.bind_handle("queue-caption"),
            search_focused: doc.bind_handle("search-focused"),
            search_clearable: doc.bind_handle("search-clearable"),
        })
    }

    /// Cached handles for the search box and its binding slots.
    pub(crate) fn search_handles(&mut self, ui: &Ui, doc: &mut Doc) -> (Id, BindId, BindId) {
        let ids = self.ensure_ids(ui, doc);
        let binds = self.ensure_binds(doc);
        (ids.search, binds.search_focused, binds.search_clearable)
    }
}

impl SidePanel {
    /// Writes what the panel's state changed since the last present: the lyric groups, the info
    /// rows. Run once a frame before `sync` / `tick`.
    pub fn present(&mut self, ui: &mut Ui, doc: &mut Doc) {
        self.present_lyrics(ui, doc);
        self.present_layer_buttons(ui, doc);
        self.present_info(ui, doc);
    }
}

fn opt(s: &Option<String>) -> String {
    s.clone().unwrap_or_else(|| library::MISSING.to_string())
}

impl SidePanel {
    /// The queue's narrowing changed (a search, an artist or album, none): the queue follows
    /// the current song again.
    pub fn set_narrow(&mut self, narrow: Option<Narrow>) {
        self.narrow = narrow;
        self.follow_current = true;
    }

    pub fn init(&mut self, ui: &mut Ui, doc: &mut Doc) {
        let ids = self.ensure_ids(ui, doc);
        let binds = self.ensure_binds(doc);
        for id in [ids.queue_pane, ids.lyrics_pane, ids.info_pane, ids.queue_rail.root, ids.lyrics_rail.root] {
            ui.tree.set_visible(id, false);
        }
        doc.set_id(ui, binds.list_name, ui.t("list.default", &[]));
        doc.set_id(ui, binds.queue_caption, "");
    }

    /// Opens as the player last ran (`settings::window_state`): folded or open on `page`, with
    /// the queue's top row `queue_top` once its list is shown. No motion: it starts so.
    pub fn restore(&mut self, open: bool, page: Page, queue_top: f32) {
        self.shown.edit().open = open;
        self.shown.edit().page = page;
        self.open_amount = if open { 1.0 } else { 0.0 };
        self.shell.open = novaui::anim::Tween::rest(self.open_amount);
        self.shell.restore_top = Some(queue_top);
        self.shell.kept_top = queue_top;
    }

    /// The page to keep: the lyrics page while it waits for lyrics to come back.
    pub fn kept_page(&self) -> Page {
        if self.shell.lyrics_wanted {
            Page::Lyrics
        } else {
            self.shown.page
        }
    }

    /// The queue's top row to keep: of the whole list (a search or a narrowing shows other
    /// rows; what was kept before it stays).
    pub fn kept_top(&self) -> f32 {
        self.shell.kept_top
    }

    pub fn open_queue_if_empty(&mut self, q: &Queue) {
        if q.is_empty() {
            self.shown.edit().open = true;
            self.shown.edit().page = Page::Queue;
            self.open_amount = 1.0;
            self.shell.open = novaui::anim::Tween::rest(1.0);
        }
    }

    pub fn toggle(&mut self, now: f64, page: Page) {
        self.shell.lyrics_wanted = false;
        if self.shown.shows(page) {
            self.set_open(now, false);
        } else {
            self.shown.edit().page = page;
            self.shown.edit().info_up = false;
            self.narrow = None;
            self.set_open(now, true);
        }
    }

    pub fn toggle_info(&mut self, now: f64) {
        if self.shown.shows_info() {
            self.shown.edit().info_up = false;
        } else {
            self.shown.edit().info_up = true;
            self.set_open(now, true);
        }
    }

    pub fn set_open(&mut self, now: f64, on: bool) {
        if self.shown.open != on {
            self.shown.edit().open = on;
            let to = if on { 1.0 } else { 0.0 };
            // Turned back mid-way, it takes back the time it went (`Tween::retarget`).
            self.shell.open.retarget(to, now, PANEL_MOTION.into(), Ease::OutCubic);
            self.shell.panel_turn = Some(on);
            if on {
                // A folded side panel reveals its final destination directly, whether remembered or
                // explicitly chosen. Never turn through the page that was hidden before it.
                self.shell.turn_key = None;
                if self.shown.page == Page::Queue {
                    self.follow_current = true;
                }
            }
        }
    }

    /// Back from a second-level page (info, narrowed queue).
    pub fn back(&mut self) -> bool {
        if self.shown.info_up {
            self.shown.edit().info_up = false;
        } else if self.narrow.is_some() {
            self.set_narrow(None);
        } else {
            return false;
        }
        true
    }

    pub fn second_level(&self) -> bool {
        self.shown.open && (self.shown.info_up || (self.shown.page == Page::Queue && self.narrow.is_some()))
    }

    pub fn list_changed(&mut self) {
        self.queue.listed_version = u64::MAX;
        self.follow_current = true;
    }

    pub fn row_changed(&mut self, idx: usize) {
        if let Some(r) = self.queue.rows.values_mut().find(|r| r.idx == idx) {
            r.idx = usize::MAX; // re-fill on next sync
        }
    }

    /// Timed lyrics for the current song.
    pub fn has_lyrics(&self) -> bool {
        self.lyrics.lyrics.as_ref().is_some_and(|l| !l.groups.is_empty())
    }

    /// A queue row's pitch in dips: 64 at the layout's text factor.
    pub fn row_h(&self) -> f32 {
        ROW_H * self.scale.text
    }

    /// Where the queue list stands at the last tick (delegates to `scroller`).
    pub fn scroll_pos(&self) -> f32 {
        self.queue.scroller.at(self.shell.last_tick)
    }

    /// Jumps the queue scroll offset immediately to `y`.
    #[cfg(all(feature = "test-support", windows))]
    pub fn jump_scroll(&mut self, y: f32) {
        self.queue.scroller.jump(y);
    }

    /// Reads where the layout put the side panel (the layout is ui/player.nui's).
    pub fn place(&mut self, ui: &mut Ui, doc: &Doc) {
        let r = (doc.num("panel_x"), doc.num("safe_y"), doc.num("panel_w"), doc.num("panel_h"));
        if Some(r) != self.shell.rect {
            self.shell.rect = Some(r);
            self.lyrics.style_key = (0, 0);
            self.lyrics.layout_dirty = true;
        }
        self.scale = crate::views::layout::Scale::of(doc);
        if !self.lyrics.groups.is_empty() && r.2 > 0.0 {
            self.style_lyrics(ui, doc, !doc.flag("two"));
        }
    }

    /// Window x (dips) where the field darkens: the side panel's left edge.
    pub fn shade_from(&self, _ui: &Ui, _doc: &Doc) -> f32 {
        self.shell.rect.map_or(0.0, |r| r.0)
    }

    /// The panel's present (every player turn): motion, page turns, typography. What reads
    /// laid-out boxes waits for `after_layout`.
    pub fn tick(&mut self, ui: &mut Ui, doc: &mut Doc) {
        let ids = self.ensure_ids(ui, doc);
        let now = ui.now();
        let lyric_active = self.shown.shows(Page::Lyrics);
        let lyric_pane = ids.lyrics_pane;
        let lyric_entering = lyric_active
            && !self.lyrics.active
            && (!ui.tree.el(lyric_pane).visual().visible || ui.tree.prop(lyric_pane, Prop::Opacity) <= 0.0);
        self.lyrics.active = lyric_active;
        self.lyrics.entering |= lyric_entering;
        // Prepare typography even while this page is hidden. Revealing a page must not first
        // lay out default-sized text and then resize it during the dissolve.
        if !self.lyrics.groups.is_empty() && doc.num("panel_w") > 0.0 {
            self.style_lyrics(ui, doc, !doc.flag("two"));
        }
        self.fold_layers(ui);
        self.shell.last_tick = now;
        // SidePanel open/close.
        // 7.3: the side panel opens over 0.30 s eased out (cubic); the artwork's column gives it room by
        // the same amount (the layout reads `panel-open`). It slides in 48 dips from the right.
        self.open_amount = self.shell.open.at(now);
        if !self.shell.open.done(now) {
            self.clock.frame();
        }
        let panel = ids.side_panel;
        let c = crate::views::layout::Scale::of(doc).chrome;
        // Coming in (7.3, transition lane_in): 48 dips to 0 on the control knob curve over
        // 333 ms, the opacity on the standard curve over 250 ms. Going out follows the column.
        // The tree runs both motions; at rest the panel stands in or is hidden.
        match self.shell.panel_turn.take() {
            Some(true) => {
                if !ui.tree.el(panel).visual().visible {
                    ui.tree.set_prop(panel, Prop::X, 48.0 * c);
                    ui.tree.set_opacity(panel, 0.0);
                    ui.tree.set_visible(panel, true);
                }
                ui.tree.animate(panel, Prop::X, 0.0, 0.333, Ease::Bezier(0.0, 0.0, 0.0, 1.0), now);
                ui.tree.animate(panel, Prop::Opacity, 1.0, 0.25, Ease::Bezier(0.1, 0.9, 0.2, 1.0), now);
            }
            Some(false) => {
                ui.tree.animate(panel, Prop::X, 48.0 * c, PANEL_MOTION, Ease::OutCubic, now);
                ui.tree.animate(panel, Prop::Opacity, 0.0, PANEL_MOTION, Ease::OutCubic, now);
            }
            // Closed once the column has given its room back (the same motion's end).
            None if !self.shown.open => {
                if self.shell.open.done(now) {
                    ui.tree.stop(panel, Prop::X);
                    ui.tree.stop(panel, Prop::Opacity);
                    ui.tree.set_visible(panel, false);
                }
            }
            None if ui.tree.is_animating(panel, Prop::X) || ui.tree.is_animating(panel, Prop::Opacity) => {}
            // Open without a motion (`open_queue_if_empty` at the start).
            None => {
                ui.tree.set_visible(panel, true);
                ui.tree.set_opacity(panel, 1.0);
                ui.tree.set_prop(panel, Prop::X, 0.0);
            }
        }
        // Page turns (b7b33f5 lane_page.rs; layers: composite only). Going in (a second-level
        // page: the info page, the queue narrowed to an artist or album, a search), the page
        // that was there dissolves toward the right and the new one comes in behind it from
        // the left, both moving right; going back is the same toward the left; between the two
        // first-level pages, a dissolve in place.
        let pane: &'static str = if self.shown.info_up {
            "info-pane"
        } else if self.shown.page == Page::Queue {
            "queue-pane"
        } else {
            "lyrics-pane"
        };
        let pane_id = |name: &str| match name {
            "queue-pane" => ids.queue_pane,
            "lyrics-pane" => ids.lyrics_pane,
            _ => ids.info_pane,
        };
        let narrowing = if pane == "queue-pane" { self.narrow.clone() } else { None };
        let depth = u8::from(self.shown.info_up || narrowing.is_some());
        let key = (pane, depth, narrowing);
        if self.shell.turn_key.as_ref() != Some(&key) {
            let first = self.shell.turn_key.is_none();
            let (old_pane, old_depth) = self.shell.turn_key.as_ref().map(|k| (k.0, k.1)).unwrap_or((pane, depth));
            // A search typed into, or narrowed further, is the same page: no turn.
            let same_search = old_pane == pane
                && old_depth == depth
                && pane == "queue-pane"
                && self.shell.turn_key.as_ref().and_then(|k| k.2.as_ref()).is_some_and(|n| n.is_search())
                && key.2.as_ref().is_some_and(|n| n.is_search());
            self.shell.turn_key = Some(key);
            // One rule for every way back to the whole queue (back button or key, the other
            // first-level page, the info page, a cleared search, the side panel opening): the list
            // comes back at the playing song.
            if pane == "queue-pane" && depth == 0 {
                self.follow_current = true;
                self.clock.frame();
            }
            if first {
                // Initial display or an explicit destination chosen while folded: cancel any
                // interrupted page turn before revealing the target. The side panel's own opening
                // motion and the pages' vertical scroll positions remain untouched.
                for (name, id) in
                    [("queue-pane", ids.queue_pane), ("lyrics-pane", ids.lyrics_pane), ("info-pane", ids.info_pane)]
                {
                    ui.tree.stop(id, Prop::Opacity);
                    ui.tree.stop(id, Prop::X);
                    let active = name == pane;
                    ui.tree.set_visible(id, active);
                    ui.tree.set_opacity(id, if active { 1.0 } else { 0.0 });
                    ui.tree.set_prop(id, Prop::X, 0.0);
                }
                // Queue narrowing/back transitions animate the list rather than its pane.
                let list = ids.q_list;
                ui.tree.stop(list, Prop::Opacity);
                ui.tree.stop(list, Prop::X);
                ui.tree.set_opacity(list, 1.0);
                ui.tree.set_prop(list, Prop::X, 0.0);
            } else if !same_search {
                let sign = (depth as f32 - old_depth as f32).signum() * c;
                let ease = Ease::Smooth;
                if old_pane != pane {
                    let old = pane_id(old_pane);
                    ui.tree.exit(old, Pose::clear_x(sign * TURN_DIST), TURN_SECS, ease, now, Then::Stay);
                }
                // Within the queue (a narrowing, a search, back out): the heading stands and the
                // rows turn (8.7: `rekey`, the rows coming in behind).
                let id = if old_pane == pane { ids.q_list } else { pane_id(pane) };
                let reversing =
                    old_pane != pane && ui.tree.el(id).visual().visible && ui.tree.prop(id, Prop::Opacity) > 0.0;
                ui.tree.set_visible(id, true);
                if reversing {
                    ui.tree.reenter(id, Pose::clear_x(0.0), TURN_SECS, ease, now);
                } else {
                    turn_in(ui, id, depth > old_depth, c, now);
                }
                self.clock.frame();
            }
        }
        for (p, id) in [("queue-pane", ids.queue_pane), ("lyrics-pane", ids.lyrics_pane), ("info-pane", ids.info_pane)]
        {
            let up = p == pane;
            if ui.tree.is_animating(id, Prop::Opacity) {
                continue;
            }
            if up {
                if !ui.tree.el(id).visual().visible || ui.tree.prop(id, Prop::Opacity) < 1.0 {
                    ui.tree.set_visible(id, true);
                    ui.tree.set_opacity(id, 1.0);
                    ui.tree.set_translate(id, 0.0, 0.0);
                }
            } else if ui.tree.el(id).visual().visible {
                ui.tree.set_visible(id, false);
                ui.tree.set_opacity(id, 0.0);
                ui.tree.set_translate(id, 0.0, 0.0);
            }
        }
        let back = ids.panel_back;
        let sl = self.second_level();
        ui.tree.set_layout(back, |l| l.display = if sl { Display::Flex } else { Display::None });
        ui.tree.set_opacity(back, if sl { self.open_amount } else { 0.0 });
    }

    /// The panel's post-layout phase (`App::after_layout`): what reads this turn's laid-out
    /// boxes. The lyric groups' heights and the side panel's height place the sung line; the info
    /// rows centre in their pane. No layout barrier of its own: the host laid out first.
    pub fn after_layout(&mut self, ui: &mut Ui, doc: &mut Doc, pos: Duration, playing: bool) {
        let ids = self.ensure_ids(ui, doc);
        let now = ui.now();
        let lyric_entering = std::mem::take(&mut self.lyrics.entering);
        self.place_info(ui, doc);
        if self.lyrics.active && !self.lyrics.groups.is_empty() {
            let pane = ids.lyrics_pane;
            let (w, h) = ui.tree.size(pane);
            if w > 0.0 {
                self.lyric_layout(ui, w);
            }
            if let Some(ly) = self.lyrics.lyrics.as_ref().filter(|_| w > 0.0) {
                let current = ly.current(pos);
                // b7b33f5's shipped intro (Intro::Clamp): the first group high in the side panel, just
                // under the band the lines fade in (96 dips times the text's factor), and the sung
                // group down to the focus as the song goes on: the side panel is never half empty over
                // the first words.
                let fade = LYRIC_EDGE * self.scale.text;
                let anchor = self.lyrics.anchors.get(current.unwrap_or(0)).copied().unwrap_or(0.0);
                let target = anchor.max(h * LYRIC_FOCUS - fade);
                if !self.lyrics.started || lyric_entering {
                    self.lyrics.started = true;
                    self.lyrics.scroll = target;
                    self.lyrics.scroll_from = target;
                    self.lyrics.sung = current;
                    self.lyrics.leaving = None;
                    self.lyrics.motion = novaui::anim::Tween::rest(1.0);
                    self.lyrics.browse = 0.0;
                    self.lyrics.browse_scroll.jump(0.0);
                    self.lyrics.browse_until = 0.0;
                } else if current != self.lyrics.sung {
                    self.lyrics.leaving = self.lyrics.sung;
                    self.lyrics.sung = current;
                    if self.just_seeked && self.lyrics.seek_glides {
                        // A clicked line: the lines stand on the new one at once, and what is
                        // seen glides there from where it was (the browse offset carries the
                        // difference back to 0 on the scroll motion, below).
                        let seen = self.lyrics.scroll + self.lyrics.browse_scroll.at(now);
                        self.lyrics.browse_scroll.jump(seen - target);
                        self.lyrics.scroll = target;
                    }
                    self.lyrics.scroll_from = self.lyrics.scroll;
                    self.lyrics.motion = if self.just_seeked {
                        novaui::anim::Tween::rest(1.0)
                    } else {
                        novaui::anim::Tween::new(0.0, 1.0, now, LYRIC_MOTION.into(), Ease::OutCubic)
                    };
                }
                if self.just_seeked {
                    self.lyrics.seek_glides = false;
                }
                self.just_seeked = false;
                // How far the motion has gone (the sung line's light, the scroll's share).
                let mut light = self.lyrics.motion.at(now);
                if light < 1.0 {
                    // Arrived once what is left is below what the screen shows: under one 8-bit
                    // step of the light, under half a pixel of the scroll. The ease's last ~15 %
                    // of its time is spent there, in frames that would draw nothing.
                    let left = 1.0 - light;
                    let px = (target - self.lyrics.scroll_from).abs() * left * ui.tree.scale();
                    if left < 1.0 / 255.0 && px < 0.5 {
                        self.lyrics.motion = novaui::anim::Tween::rest(1.0);
                        light = 1.0;
                    }
                }
                if light < 1.0 {
                    self.lyrics.scroll = self.lyrics.scroll_from + (target - self.lyrics.scroll_from) * light;
                    // The next frame that shows something: near its end the motion moves less
                    // than a pixel (and the light less than a step) a refresh, and a frame at
                    // every refresh would draw nothing.
                    let (from, scale) = (self.lyrics.scroll_from, ui.tree.scale());
                    let px = |l: f32| ((from + (target - from) * l) * scale).round();
                    let (now_px, motion) = (px(light), self.lyrics.motion);
                    let seen = |t: f64| {
                        let l = motion.at(t);
                        px(l) != now_px || l - light >= 1.0 / 255.0 || 1.0 - l < 1.0 / 255.0
                    };
                    // A frame then, held as frames are while the window cannot draw (a deadline,
                    // `at`, ran the motion at every refresh of a minimised window).
                    self.clock.frame_at(next_seen(now, now + f64::from(LYRIC_MOTION), seen));
                } else {
                    self.lyrics.scroll = target;
                    self.lyrics.leaving = None;
                    // A paused song's lines do not move: no wake for the next one.
                    self.line_clock.cancel();
                    if let Some(wait) = ly.until_next(pos).filter(|_| playing) {
                        self.line_clock.at(now + wait.as_secs_f64() + 0.005);
                    }
                }
                // A hand on the rail keeps the lyrics where it holds them as the song goes on.
                if self.lyrics.browse_scroll.rail_step(now, self.browse_reach()) {
                    self.lyrics.browse_until = now + BROWSE_SECS;
                }
                // Browsing over, the lyrics glide back to the sung line as any scroll moves.
                if now >= self.lyrics.browse_until {
                    self.lyrics.browse_scroll.to(ui, pane, 0.0);
                }
                self.lyrics.browse = self.lyrics.browse_scroll.at(now);
                if !self.lyrics.browse_scroll.done(now) {
                    self.clock.frame();
                } else if self.lyrics.browse != 0.0 {
                    self.clock.at(self.lyrics.browse_until);
                }
                let focus = h * LYRIC_FOCUS;
                // The window's middle, in the side panel's dips.
                let s = ui.tree.scale().max(0.01);
                let centre = (ui.tree.window_size().1 as f32 * 0.5 - ui.tree.rect(pane).y as f32) / s;
                let scroll = self.lyrics.scroll + self.lyrics.browse;
                let col = ids.lyrics;
                ui.tree.set_translate(col, 0.0, focus - scroll);
                // The sung group's words: how far its first line is sung, at the display's rate
                // while it plays (one line; the rest keep the group's own cadence).
                let sweep =
                    self.lyrics.sung.filter(|&i| self.lyrics.groups.get(i).is_some_and(|g| g.words)).and_then(|i| {
                        let g = &ly.groups[i];
                        let at = g.sung(pos, ly.groups.get(i + 1).map(|n| n.at))?;
                        let total = g.lines.first().map_or(0, |l| l.chars().count()) as f32;
                        if playing && at < total.min(g.words.last().map_or(0.0, |w| w.1.end as f32)) {
                            self.clock.frame();
                        }
                        Some((i, at))
                    });
                let sung_at = self.lyrics.sung.map_or(-1.0, |l| l as f32);
                let secs = pos.as_secs_f32();
                for (i, g) in self.lyrics.groups.iter().enumerate() {
                    let top = focus + self.lyrics.anchors[i] - scroll;
                    let height = self.lyrics.heights[i];
                    if top + height < -10.0 || top > h + 10.0 {
                        continue;
                    }
                    let mid = top + height * 0.5;
                    let edge = (mid / fade).clamp(0.0, 1.0) * ((h - mid) / fade).clamp(0.0, 1.0);
                    let light = if Some(i) == self.lyrics.sung {
                        light
                    } else if Some(i) == self.lyrics.leaving {
                        1.0 - light
                    } else {
                        0.0
                    };
                    let hover = if ui.tree.el(g.root).hovered() { 1.0 } else { 0.0 };
                    let swept = sweep.filter(|s| s.0 == i).map_or(-1.0, |s| s.1);
                    // Held inside the group's window: a group outside it does no work.
                    let time = secs.clamp(g.window.0, g.window.1);
                    if self.lyrics.timed && playing && secs > g.window.0 && secs < g.window.1 {
                        self.clock.frame();
                    }
                    // `lyrics::STYLE_KEYS` order.
                    let vals = [light, i as f32 - sung_at, edge, hover, swept, time, mid - focus, mid - centre];
                    for (&k, v) in g.keys.iter().zip(vals) {
                        doc.set_id(ui, k, v);
                    }
                }
                // The style's expressions follow now, not a frame late.
                if doc.update(ui) {
                    self.clock.frame();
                }
            }
        }
        self.sync_rails(ui, doc);
    }
}

/// Autoscroll's dead zone in dips before the doc is at hand (player.nui autoscroll_dead).
fn doc_dead(scale: f32) -> f32 {
    let _ = scale;
    10.0
}
