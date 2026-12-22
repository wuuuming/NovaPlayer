//! Dragging a queue row onto a playlist.
use crate::app::Player;
use crate::views::menus::*;
use novaui::*;

/// A carried row's drop target (8.5, b7b33f5 playlist_menu.rs): the row carried onto the
/// heading's name brings up the playlists, the open one standing aside, the one under the
/// pointer lit and saying 加入. It comes and goes as the way in beside the artwork does: up at
/// once over 167 ms, held while the row is over the name or the playlists, gone 2 s after the
/// last move on the name or shortly after the row leaves both, out over 333 ms. The way from the
/// name down to the playlists (the box spanning both, between them) counts as the name: a row
/// carried from a short name to a wider list does not leave on the way.
#[derive(Default)]
pub struct RowDrag {
    pub shown: bool,
    /// The target came up during this drag.
    pub came: bool,
    /// The playlist under the pointer.
    pub over: Option<u32>,
    hide_at: f64,
    last: (i32, i32),
}

pub(crate) const DRAG_IDLE: f64 = 2.0;
/// How long the target stays once the row has left both the name and the playlists: a hand
/// overshooting the edge comes back without the list going.
pub(crate) const DRAG_LEAVE: f64 = 0.3;

pub(crate) fn drag_over(p: &mut Player, ui: &mut Ui, x: i32, y: i32) {
    let s = ui.scale();
    let (mx, my) = ((8.0 * s).round() as i32, (4.0 * s).round() as i32);
    let name = ui.tree.rect(p.id("pl-name"));
    let menu = p.id("flyout");
    let mr = ui.tree.rect(menu);
    let on_menu = p.menus.drag.shown && mr.w > 0 && x >= mr.x && x < mr.x + mr.w && y >= mr.y && y < mr.y + mr.h;
    let mut on_name =
        name.w > 0 && x >= name.x - mx && x < name.x + name.w + mx && y >= name.y - my && y < name.y + name.h + my;
    if p.menus.drag.shown && mr.w > 0 && name.w > 0 && !on_menu {
        // Between the name and the list, across the width of both.
        let (l, r) = (name.x.min(mr.x) - mx, (name.x + name.w).max(mr.x + mr.w) + mx);
        let (t, b) = if mr.y >= name.y { (name.y, mr.y + my) } else { (mr.y + mr.h - my, name.y + name.h) };
        on_name |= x >= l && x < r && y >= t && y < b;
    }
    let moved = (x, y) != p.menus.drag.last;
    p.menus.drag.last = (x, y);
    if on_name && !p.menus.drag.shown {
        open_drag_menu(p, ui);
    }
    if on_name && moved {
        p.menus.drag.hide_at = ui.now() + DRAG_IDLE;
        p.menus.clock.at(p.menus.drag.hide_at);
    }
    if on_menu {
        p.menus.drag.hide_at = f64::INFINITY;
    } else if !on_name && p.menus.drag.shown {
        p.menus.drag.hide_at = p.menus.drag.hide_at.min(ui.now() + DRAG_LEAVE);
        p.menus.clock.at(p.menus.drag.hide_at);
    }
    // The playlist under the pointer, lit.
    let mut over = None;
    if on_menu {
        if let Some(t) = ui.tree.hit(x, y, |e| e.action().and_then(drag_target).is_some()) {
            over = ui.tree.el(t).action().and_then(drag_target);
        }
    }
    if over != p.menus.drag.over {
        for (k, e) in p.lists.store.entries.clone().iter().enumerate() {
            if let Some(it) = p.doc.get(&format!("c-e{k}.item")) {
                let lit = over == Some(e.id);
                ui.tree.set_lit(it, lit);
                if let Some(n) = p.doc.get(&format!("c-e{k}.note")) {
                    ui.tree.set_text(n, &if lit { ui.t("drag.add", &[]) } else { super::count_note(ui, e) });
                }
            }
        }
        p.menus.drag.over = over;
    }
    drag_tick(p, ui);
}

pub(crate) fn open_drag_menu(p: &mut Player, ui: &mut Ui) {
    p.views(|v, m| {
        let menu = begin(v, ui, Kind::Drag);
        for (k, e) in m.lists.store.entries.iter().enumerate() {
            let open = m.lists.shown_list.id == Some(e.id);
            // The open one stands aside: the row is in it already.
            let action = Some(Command::AddTo(e.id));
            let _ =
                check_item(v, ui, menu, false, &e.name, &super::count_note(ui, e), action, !open, &format!("c-e{k}"));
        }
        let name = v.id("pl-name");
        show(v, ui, Place::on(name, Side::Below, Along::Start, 4.0).shift(-8.0).fixed(), None);
        // The reveal's own timing: in over 167 ms on the standard curve, no travel.
        v.menus.main.enter_as(Pose::CLEAR_PLACED, 0.167, Ease::Standard);
        // The drag still controls the pointer: dismiss popup tracking without bypassing Flyout.
        ui.remove_popup(menu);
    });
    p.menus.drag.shown = true;
    p.menus.drag.came = true;
    p.menus.drag.over = None;
}

pub(crate) fn hide_drag_menu(p: &mut Player, ui: &mut Ui) {
    if !p.menus.drag.shown {
        return;
    }
    p.menus.drag.shown = false;
    p.menus.drag.over = None;
    p.views(|v, _| {
        let menu = v.menus.ids(ui, v.doc).flyout;
        // Run Flyout's normal close path so pending placement, scroll glide, focus and popup
        // bookkeeping are all cleaned up in one place.
        let closed_at = v.menus.main.close(ui, menu);
        v.menus.open = None;
        if closed_at.is_some() {
            // Out over 333 ms, accelerating away.
            let end = ui.tree.exit(menu, Pose::CLEAR, 0.333, Ease::Accelerate, ui.now(), Then::Hide);
            v.menus.clock.at(end);
        }
    });
}

/// Every turn: the target goes once its time is up.
pub fn drag_tick(p: &mut Player, ui: &mut Ui) {
    if p.menus.drag.shown && ui.now() >= p.menus.drag.hide_at {
        hide_drag_menu(p, ui);
    } else if p.menus.drag.shown && p.menus.drag.hide_at.is_finite() {
        p.menus.clock.at(p.menus.drag.hide_at);
    }
}

pub(crate) fn drag_end(p: &mut Player, ui: &mut Ui) {
    hide_drag_menu(p, ui);
    p.menus.drag = RowDrag::default();
}

/// The song at play position `from` joins the kept playlist `list`.
pub(crate) fn add_to_list(p: &mut Player, ui: &mut Ui, from: usize, list: u32) {
    p.put_row(ui, from, Some(list), false);
}

/// The playlist a drag target row adds to (`Command::AddTo`).
fn drag_target(a: &Action) -> Option<u32> {
    match Command::of(a, || None) {
        Some(Command::AddTo(id)) => Some(id),
        _ => None,
    }
}
