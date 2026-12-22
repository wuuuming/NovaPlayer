pub mod desktop_lyrics;
pub mod import_dialog;
pub mod input;
pub mod layout;
pub mod menus;
pub mod now_playing;
pub mod plugin_controls;
pub mod plugin_view;
mod present;
pub mod settings_page;
pub mod side_panel;
pub mod toast;
pub mod transport;

/// A rail's wake (`sync_rail`): frames while it moves, its hover delay's time while it waits.
pub(crate) fn rail_wake(clock: &novaui::Clock, ui: &novaui::Ui, wake: Option<f64>) {
    match wake {
        Some(t) if t <= ui.now() => clock.frame(),
        Some(t) => clock.at(t),
        None => {}
    }
}

/// A curve the sheet names by its four coordinate keys (no `format!`).
pub(crate) fn sheet_ease4(doc: &novaui::dsl::Doc, x1: &str, y1: &str, x2: &str, y2: &str) -> novaui::Ease {
    novaui::Ease::Bezier(doc.num(x1), doc.num(y1), doc.num(x2), doc.num(y2))
}

/// Caches constant sheet-derived values in release builds; debug builds recompute so live `.nui`
/// edits apply immediately.
pub(crate) fn cached_skin<T: Copy>(slot: &mut Option<T>, make: impl FnOnce() -> T) -> T {
    #[cfg(debug_assertions)]
    {
        let _ = slot;
        make()
    }
    #[cfg(not(debug_assertions))]
    {
        if let Some(v) = *slot {
            return v;
        }
        let v = make();
        *slot = Some(v);
        v
    }
}

/// Bindings written reach their expressions: a frame on the doc's clock when one moved.
pub(crate) fn update_doc(doc: &mut novaui::dsl::Doc, clock: &novaui::Clock, ui: &mut novaui::Ui) {
    if doc.update(ui) {
        clock.frame();
    }
}

/// The scroll rail's skin (`rail_*` in `player.nui`): the queue's, the lyrics' and a scrolling
/// flyout's are the one rail.
pub(crate) fn rail_skin(doc: &novaui::dsl::Doc) -> novaui::widgets::scroll::Skin {
    novaui::widgets::scroll::Skin {
        thin: doc.num("rail_thin"),
        width: doc.num("rail_width"),
        thumb_width: doc.num("rail_thumb_width"),
        minimum: doc.num("rail_minimum"),
        enter_delay: doc.num("rail_enter") as f64,
        leave_delay: doc.num("rail_leave") as f64,
        duration: doc.num("rail_motion") as f64,
        ease: sheet_ease4(doc, "rail_ease_x1", "rail_ease_y1", "rail_ease_x2", "rail_ease_y2"),
    }
}

pub(crate) fn rail_skin_cached(
    slot: &mut Option<novaui::widgets::scroll::Skin>,
    doc: &novaui::dsl::Doc,
) -> novaui::widgets::scroll::Skin {
    cached_skin(slot, || rail_skin(doc))
}
