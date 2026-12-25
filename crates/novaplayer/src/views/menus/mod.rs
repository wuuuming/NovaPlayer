//! Flyouts: which one is up and its rows. How a flyout opens, stands and scrolls is novaui's
//! `widgets::Flyout`.
pub mod app_menu;
pub mod copy;
pub mod cover;
pub mod drag;
pub mod dropdown;
pub mod option;
pub mod output;
pub mod playlist;
pub mod plugin_flyout;
pub mod row;
pub mod sort;

pub(crate) use crate::app::command::Command;
use crate::app::{Models, Views};
use novaui::dsl::Val;
pub(crate) use novaui::widgets::flyout::{Along, Place, Side};
use novaui::widgets::Flyout;
use novaui::*;

/// Which flyout is up in `#flyout` (one at a time; the plugin flyout stands beside the app one).
#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Playlist {
        /// The playlist being renamed in the playlist flyout (its name box is up).
        rename_id: Option<u32>,
        /// The inline add-online-song box is up (mutually exclusive with `rename_id`).
        add_song: bool,
    },
    App,
    Drag,
    Row,
    /// The chosen rows' menu (multi-select): as wide as its rows (its 删除 asks with a count).
    Selection,
    Sort,
    Cover,
    /// The song's words under the artwork (`copy::open_words_menu`).
    Words,
    /// The song info page's location row (`copy::open_location_menu`).
    Location,
    /// A lyric line's (`copy::open_lyric_menu`).
    Lyric,
    /// The song's option values, for the song opened `song`th (`Playback::song_version`).
    Option {
        song: u64,
    },
    Output,
    /// A settings dropdown's list.
    Drop(DropList),
}

#[derive(Clone, Debug, PartialEq)]
pub struct DropList {
    /// Whose list it is: the setting it chooses, or the box of an effect's parameter.
    pub key: String,
    /// What each row does when picked (a setting's choice, an effect parameter's value), and the
    /// row the keys are on.
    pub picks: Vec<Command>,
    pub lit: Option<usize>,
}

/// What `#plugin-flyout` currently holds beside `#flyout`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SideKind {
    /// A plugin's flyout beside the app menu.
    Plugin(String),
    /// The playlist picker beside the row/selection menu: for a single row (`Some(pos)`) or
    /// chosen rows (`None`); `mv` moves rather than copies.
    Pick { pos: Option<usize>, mv: bool },
    /// The words menu's 复制 › choices.
    Copy,
}

impl Kind {
    /// Its width, a sheet `let`; `None`: as wide as its widest row, between the sheet's
    /// `flyout_w_min` (the output flyout's own) and `flyout_w_max`.
    fn width(&self) -> Option<&'static str> {
        match self {
            Kind::Playlist { .. } | Kind::App => Some("flyout_w"),
            Kind::Drag => Some("flyout_w_drag"),
            Kind::Row | Kind::Sort => Some("flyout_w_narrow"),
            Kind::Cover => Some("flyout_w_cover"),
            Kind::Words | Kind::Location | Kind::Lyric => Some("flyout_w_narrow"),
            Kind::Option { .. } | Kind::Output | Kind::Drop(_) | Kind::Selection => None,
        }
    }
}

pub(crate) fn is_open(v: &Views, f: impl Fn(&Kind) -> bool) -> bool {
    v.menus.open.as_ref().is_some_and(f)
}

#[derive(Clone, Copy)]
struct MenusIds {
    flyout: Id,
    plugin_flyout: Id,
    titlebar: Id,
    flyout_rail: novaui::widgets::scroll::Parts,
    plugin_flyout_rail: novaui::widgets::scroll::Parts,
}

/// Every flyout goes.
pub fn close_menus(v: &mut Views, ui: &mut Ui) {
    let host = v.menus.ids(ui, v.doc).flyout;
    if let Some(t) = v.menus.main.close(ui, host) {
        v.menus.clock.at(t);
    }
    if matches!(v.menus.open, Some(Kind::Drag)) {
        v.menus.drag.shown = false;
        v.menus.drag.over = None;
    }
    v.menus.open = None;
    close_plugin_flyout(v, ui);
}

/// Only the side flyout goes — a plugin's, or the row menu's playlist picker (Esc, or its row
/// pressed again); the one it stands beside stays.
pub fn close_plugin_flyout(v: &mut Views, ui: &mut Ui) {
    v.menus.side_open = None;
    let host = v.menus.ids(ui, v.doc).plugin_flyout;
    if let Some(t) = v.menus.side.close(ui, host) {
        v.menus.clock.at(t);
    }
}

/// A flyout of `kind` starts in `#flyout`: another one up goes (the same kind is rebuilt in
/// place), its rows go, its width is the sheet's. Returns the host to fill.
pub(crate) fn begin(v: &mut Views, ui: &mut Ui, kind: Kind) -> Id {
    let same = v.menus.open.as_ref().is_some_and(|k| std::mem::discriminant(k) == std::mem::discriminant(&kind));
    if !same {
        close_menus(v, ui);
    }
    let host = v.menus.ids(ui, v.doc).flyout;
    v.menus.main.reset(ui, host);
    v.doc.prune(ui);
    let (w, min, max) = match kind.width() {
        Some(n) => (Len::Px(v.doc.num(n)), Len::Auto, Len::Auto),
        None => {
            let min = if kind == Kind::Output { "flyout_w_min_output" } else { "flyout_w_min" };
            (Len::Auto, Len::Px(v.doc.num(min)), Len::Px(v.doc.num("flyout_w_max")))
        }
    };
    ui.tree.set_layout(host, |l| {
        l.width = w;
        l.min_width = min;
        l.max_width = max;
    });
    v.menus.open = Some(kind);
    host
}

/// Context-menu placement at `(x, y)` (physical px): exact pointer point on mouse, or above a
/// 24×24 dip finger pad on touch so the finger does not cover the first menu item.
pub(crate) fn context_place(ui: &Ui, x: i32, y: i32) -> Place {
    let s = ui.scale();
    let (dx, dy) = (x as f32 / s, y as f32 / s);
    if ui.is_touch() {
        Place {
            anchor: novaui::widgets::flyout::Anchor::Rect {
                x: (dx - 12.0).max(0.0),
                y: (dy - 12.0).max(0.0),
                w: 24.0,
                h: 24.0,
            },
            side: Side::Above,
            along: Along::Start,
            gap: 4.0,
            shift: 0.0,
            flip: true,
        }
    } else {
        Place::at(dx, dy)
    }
}

/// Shows `#flyout` with the rows `begin` was given, placed at `place` once laid out. `anchor`:
/// the button that opened it (pressed again, it only closes it).
pub(crate) fn show(v: &mut Views, ui: &mut Ui, place: Place, anchor: Option<Id>) {
    let ids = v.menus.ids(ui, v.doc);
    v.menus.main.top = ui.tree.rect(ids.titlebar).b() as f32 / ui.scale();
    v.menus.main.open(ui, ids.flyout, place, anchor);
}

/// The side flyout (`#plugin-flyout`), filled, beside `row` of the main one.
pub(crate) fn show_side(v: &mut Views, ui: &mut Ui, row: Id) {
    let ids = v.menus.ids(ui, v.doc);
    v.menus.side.top = ui.tree.rect(ids.titlebar).b() as f32 / ui.scale();
    let place = Place::on(row, Side::Right, Along::Start, v.doc.num("flyout_side_gap"));
    v.menus.side.open(ui, ids.plugin_flyout, place, None);
}

/// After layout: flyouts opened this turn take their place; every flyout's rail follows it.
pub(crate) fn after_layout(v: &mut Views, ui: &mut Ui) {
    let ids = v.menus.ids(ui, v.doc);
    let (main, side) = (ids.flyout, ids.plugin_flyout);
    let placed = v.menus.main.place(ui, main);
    if let Some((row, center)) = v.menus.reveal.take().filter(|&(r, _)| ui.tree.alive(r)) {
        if placed {
            ui.tree.resolve_layout();
        }
        v.menus.main.reveal(ui, main, row, center);
    }
    // The plugin flyout stands against a row of the app one: that row where it was just placed.
    if v.menus.side.pending() {
        ui.tree.resolve_layout();
        v.menus.side.place(ui, side);
    }
    let skin = crate::views::rail_skin_cached(&mut v.menus.rail_skin, v.doc);
    let wake = v.menus.main.sync_rail(ui, main, ids.flyout_rail, skin);
    crate::views::rail_wake(&v.menus.clock, ui, wake);
    let wake = v.menus.side.sync_rail(ui, side, ids.plugin_flyout_rail, skin);
    crate::views::rail_wake(&v.menus.clock, ui, wake);
}

/// A wheel or a finger over a flyout, or a hand on its rail: its rows scroll.
pub(crate) fn flyout_event(v: &mut Views, ui: &mut Ui, ev: &Event) -> bool {
    if v.menus.open.is_none() && v.menus.side_open.is_none() {
        return false;
    }
    let ids = v.menus.ids(ui, v.doc);
    let hit = v.menus.main.event(ui, ids.flyout, ids.flyout_rail.root, ev)
        || v.menus.side.event(ui, ids.plugin_flyout, ids.plugin_flyout_rail.root, ev);
    if hit {
        v.menus.clock.frame();
    }
    hit
}

#[allow(clippy::too_many_arguments)] // Flat menu-row description; a struct would only rename the arguments.
pub(crate) fn item(
    v: &mut Views,
    ui: &mut Ui,
    menu: Id,
    icon: Icon,
    label: &str,
    note: &str,
    command: Option<Command>,
    enabled: bool,
    prefix: &str,
) -> Option<Id> {
    let id = v.doc.instantiate(ui, menu, None, "MenuItem", &[Val::from(icon), Val::Str(label.into())], prefix).ok()?;
    ui.tree.set_action(id, command.map(|c| c.to_string()).as_deref());
    let note_id = v.doc.id(&format!("{prefix}.note"));
    ui.tree.set_text(note_id, note);
    ui.tree.set_disabled(id, !enabled);
    Some(id)
}

/// A choice row: the checkmark only on the chosen one (the others keep its column).
#[allow(clippy::too_many_arguments)] // Flat menu-row description; a struct would only rename the arguments.
pub(crate) fn check_item(
    v: &mut Views,
    ui: &mut Ui,
    menu: Id,
    on: bool,
    label: &str,
    note: &str,
    command: Option<Command>,
    enabled: bool,
    prefix: &str,
) -> Option<Id> {
    let id = item(v, ui, menu, Icon::Checkmark, label, note, command, enabled, prefix)?;
    ui.tree.set_off(v.doc.id(&format!("{prefix}.icon")), !on);
    // The mark is its look; a screen reader hears which one is checked.
    ui.tree.set_semantics(id, |s| {
        s.role = Some(novaui::semantics::Role::MenuItem);
        s.checked = Some(on);
    });
    Some(id)
}

/// Context flyouts follow the song and list they were opened for: once either changed, close them.
pub fn close_stale(v: &mut Views, ui: &mut Ui, m: &Models) {
    let song = m.playback.song_version;
    let stale = is_open(v, |k| matches!(k, Kind::Option { song: s } if *s != song));
    if stale {
        close_menus(v, ui);
    }
}

/// `Player` state owned by this area.
pub struct Menus {
    /// Its frames and deadlines (`novaui::Clock`).
    pub clock: novaui::Clock,
    /// `#flyout` and `#plugin-flyout`.
    pub main: Flyout,
    pub side: Flyout,
    /// What `#flyout` holds while it is up.
    pub open: Option<Kind>,
    /// A row of it to scroll into view once it is placed (centred: true).
    pub reveal: Option<(Id, bool)>,
    /// What `#plugin-flyout` holds while it is up.
    pub side_open: Option<SideKind>,
    /// A carried row's drop target on the heading (8.5).
    pub drag: crate::views::menus::drag::RowDrag,
    ids: Option<MenusIds>,
    rail_skin: Option<novaui::widgets::scroll::Skin>,
    pub(crate) combo_ids: Option<[dropdown::ComboBoxIds; dropdown::COMBO_KEYS.len()]>,
}

impl Menus {
    /// Its clock delivers `Msg::Menus`.
    pub fn new(ui: &mut novaui::Ui) -> Self {
        Menus {
            clock: ui.clock(crate::app::Msg::Menus),
            main: Default::default(),
            side: Default::default(),
            open: Default::default(),
            reveal: Default::default(),
            side_open: Default::default(),
            drag: Default::default(),
            ids: None,
            rail_skin: None,
            combo_ids: None,
        }
    }

    fn ids(&mut self, ui: &Ui, doc: &novaui::dsl::Doc) -> MenusIds {
        if let Some(ids) = self.ids {
            if ui.tree.alive(ids.flyout) {
                return ids;
            }
        }
        let ids = MenusIds {
            flyout: doc.id("flyout"),
            plugin_flyout: doc.id("plugin-flyout"),
            titlebar: doc.id("titlebar"),
            flyout_rail: novaui::widgets::scroll::Parts {
                root: doc.id("flyout-rail"),
                track: doc.id("flyout-rail-track"),
                thumb: doc.id("flyout-rail-thumb"),
            },
            plugin_flyout_rail: novaui::widgets::scroll::Parts {
                root: doc.id("plugin-flyout-rail"),
                track: doc.id("plugin-flyout-rail-track"),
                thumb: doc.id("plugin-flyout-rail-thumb"),
            },
        };
        self.ids = Some(ids);
        ids
    }
}

/// A kept playlist's note in a menu: how many songs it holds.
pub(crate) fn count_note(ui: &novaui::Ui, e: &crate::library::store::Entry) -> String {
    ui.t("songs.n", &[("n", &e.count.to_string())])
}
