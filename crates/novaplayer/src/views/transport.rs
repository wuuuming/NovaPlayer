//! The control bar and the volume tip.
//!
//! The bar writes only when its frame input changes. Pointer reveals and clock deadlines run independently.
use crate::app::*;
use crate::library;
use crate::library::queue::Order;
use crate::views::side_panel::Page;
use novaui::dsl::BindId;
use novaui::*;
use std::time::Duration;

#[derive(Clone, Copy)]
struct TransportIds {
    track_sweep: Id,
    track_bar: Id,
    track_fill: Id,
    track: Id,
    gain: Id,
    gain_fill: Id,
    vol: Id,
    play: Id,
    prev: Id,
    next: Id,
    order: Id,
    q_sort: Id,
    words: Id,
    queue: Id,
    info: Id,
    max: Id,
    cover: Id,
    way_in: Id,
    vol_tip: Id,
}

#[derive(Clone, Copy)]
struct TransportBinds {
    elapsed: BindId,
    remaining: BindId,
    vol_tip: BindId,
}

#[derive(Clone, Copy)]
struct TransportSkin {
    sweep_share: f32,
    sweep_period: f64,
    way_in_linger: f64,
    way_in_show: f32,
    way_in_show_ease: Ease,
    way_in_hide: f32,
    way_in_hide_ease: Ease,
    vol_tip_gap: f32,
    vol_tip_margin: f32,
    vol_tip_time: f64,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct TimeIn {
    pub elapsed_secs: u64,
    pub remaining_secs: Option<u64>,
    pub fill_permille: u32,
    pub has_dur: bool,
    pub dur_secs: u64,
    pub opening: bool,
    pub sweep_at: Option<f64>,
    pub empty: bool,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct CtrlIn {
    pub volume: f32,
    pub playing: bool,
    pub empty: bool,
    pub opening: bool,
    pub has_dur: bool,
    pub next: bool,
    pub order: Order,
    pub sortable: bool,
    pub words: bool,
    pub info: bool,
    pub panel: crate::views::side_panel::Shown,
    pub maximized: bool,
    pub locale: u64,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct FrameIn {
    pub pos: Duration,
    pub dur: Option<Duration>,
    pub scrub: Option<f32>,
    pub opening: bool,
    pub sweep_at: Option<f64>,
    pub running: bool,
    pub empty: bool,
    pub volume: f32,
    pub playing: bool,
    pub next: bool,
    pub order: Order,
    pub sortable: bool,
    pub words: bool,
    pub info: bool,
    pub panel: crate::views::side_panel::Shown,
    pub maximized: bool,
    pub locale: u64,
}

pub(crate) fn update_transport(v: &mut Views, ui: &mut Ui, f: FrameIn) {
    let FrameIn { pos, dur, empty, .. } = f;
    let loading = f.sweep_at.is_some();
    // Wake obligations: the sweep moves every refresh, the clock on each second.
    if loading {
        v.transport.clock.frame();
    }
    if f.running {
        // The label turns within 50 ms of the second: late enough to share the backdrop's
        // 10 Hz step most of the time, too early for anyone to see.
        let into = pos.as_millis() % 1000;
        let at = ui.now() + (1000 - into) as f64 / 1000.0 + 0.002;
        v.transport.clock.within(at, at + 0.05);
    }

    let (ids, binds, skin) = v.transport.handles(ui, v.doc);

    let shown = f.scrub.unwrap_or_else(|| dur.map_or(0.0, |d| (pos.as_secs_f32() / d.as_secs_f32()).clamp(0.0, 1.0)));
    let elapsed = dur.map_or(pos, |d| d.mul_f32(shown));
    let elapsed_secs = elapsed.as_secs();
    let remaining_secs = if empty {
        None
    } else if f.opening {
        Some(0)
    } else {
        dur.map(|d| d.saturating_sub(elapsed).as_secs())
    };
    let fill_permille = if dur.is_some() && shown > 0.0 && !loading { (shown * 1000.0).round() as u32 } else { 0 };
    let time = TimeIn {
        elapsed_secs,
        remaining_secs,
        fill_permille,
        has_dur: dur.is_some(),
        dur_secs: dur.map_or(0, |d| d.as_secs()),
        opening: f.opening,
        sweep_at: f.sweep_at,
        empty,
    };
    if v.transport.last_time != Some(time) {
        v.transport.last_time = Some(time);
        let (elapsed_text, remaining_text) = if empty {
            (String::new(), String::new())
        } else {
            let rem = if f.opening {
                library::clock(Duration::ZERO)
            } else {
                remaining_secs.map(|s| format!("-{}", library::clock(Duration::from_secs(s)))).unwrap_or_default()
            };
            (library::clock(Duration::from_secs(elapsed_secs)), rem)
        };
        v.doc.set_id(ui, binds.elapsed, elapsed_text);
        v.doc.set_id(ui, binds.remaining, remaining_text);

        // Opening or waiting for audio: the same segment crossing the bar on the ease-in-out cubic.
        if let Some(now) = f.sweep_at {
            // Placed once, just left of the bar; each frame moves it (a move, not a relayout) across
            // the bar's width, one sweep per period from the period's start (`sweep_*`).
            let (share, period) = (skin.sweep_share, skin.sweep_period);
            ui.tree.set_layout(ids.track_sweep, |l| {
                l.display = Display::Flex;
                l.width = Len::Pct(share * 100.0);
                l.inset[3] = Len::Pct(-share * 100.0);
            });
            let t0 = now - now % period;
            let e = novaui::anim::Tween::new(0.0, 1.0, t0, period, Ease::InOutCubic).at(now);
            let (w, _) = ui.tree.size(ids.track_bar);
            ui.tree.set_translate(ids.track_sweep, (1.0 + share) * e * w, 0.0);
        } else {
            ui.tree.set_layout(ids.track_sweep, |l| l.display = Display::None);
        }
        let active = fill_permille > 0;
        let share = fill_permille as f32 / 10.0;
        ui.tree.set_layout(ids.track_fill, |l| {
            l.width = Len::Pct(if active { share } else { 0.0 });
            l.min_width = Len::Px(if active { 8.0 } else { 0.0 });
        });
        ui.tree.set_visual(ids.track_fill, |v| {
            v.bg = Some(if dur.is_some() && !loading { argb(0xE6FFFFFF) } else { argb(0x5CFFFFFF) })
        });
        // The track slider's a11y range in seconds.
        let secs = dur.map_or(0.0, |d| d.as_secs_f64());
        let at = (elapsed_secs as f64).min(secs);
        ui.tree.set_semantics(ids.track, |a| a.range = Some(Range { value: at, min: 0.0, max: secs, step: 5.0 }));
    }

    let ctrl = CtrlIn {
        volume: f.volume,
        playing: f.playing,
        empty,
        opening: f.opening,
        has_dur: dur.is_some(),
        next: f.next,
        order: f.order,
        sortable: f.sortable,
        words: f.words,
        info: f.info,
        panel: f.panel,
        maximized: f.maximized,
        locale: f.locale,
    };
    if v.transport.last_ctrl == Some(ctrl) {
        return;
    }
    v.transport.last_ctrl = Some(ctrl);

    let vol = f.volume;
    let pct = f64::from((vol * 100.0).round());
    ui.tree.set_semantics(ids.gain, |a| a.range = Some(Range { value: pct, min: 0.0, max: 100.0, step: 5.0 }));
    ui.tree.set_layout(ids.gain_fill, |l| {
        l.width = Len::Pct((vol * 1000.0).round() / 10.0);
        l.min_width = Len::Px(if vol > 0.0 { 6.0 } else { 0.0 });
    });
    ui.tree.set_icon(
        ids.vol,
        match vol {
            x if x <= 0.0 => Icon::SpeakerMuteFilled,
            x if x < 0.34 => Icon::Speaker0Filled,
            x if x < 0.67 => Icon::Speaker1Filled,
            _ => Icon::Speaker2Filled,
        },
    );

    label(ui, ids.vol, if vol <= 0.0 { "a11y.unmute" } else { "a11y.mute" });

    let playing = f.playing;
    ui.tree.set_icon(ids.play, if playing { Icon::PauseFilled } else { Icon::PlayFilled });
    label(ui, ids.play, if playing { "a11y.pause" } else { "a11y.play" });
    ui.tree.set_disabled(ids.play, empty || f.opening);
    ui.tree.set_disabled(ids.prev, empty);
    ui.tree.set_disabled(ids.next, !f.next);
    ui.tree.set_disabled(ids.track, dur.is_none() || f.opening);
    let (order, order_off, said) = match f.order {
        Order::RepeatOne => (Icon::ArrowRepeat1Filled, false, "a11y.order.one"),
        Order::RepeatAll => (Icon::ArrowRepeatAllFilled, false, "a11y.order.all"),
        Order::Off => (Icon::ArrowRepeatAllFilled, true, "a11y.order.off"),
        Order::Shuffle => (Icon::ArrowShuffleFilled, false, "a11y.order.shuffle"),
    };
    ui.tree.set_icon(ids.order, order);
    label(ui, ids.order, said);
    ui.tree.set_off(ids.order, order_off);
    ui.tree.set_disabled(ids.q_sort, !f.sortable);
    let words = f.words;
    ui.tree.set_layout(ids.words, |l| l.display = if words { Display::Flex } else { Display::None });
    ui.tree.set_lit(ids.words, f.panel.page == Page::Lyrics && f.panel.open);
    ui.tree.set_lit(ids.queue, f.panel.page == Page::Queue && f.panel.open);
    ui.tree.set_lit(ids.info, f.panel.shows_info());
    let info = f.info;
    ui.tree.set_layout(ids.info, |l| l.display = if info { Display::Flex } else { Display::None });
    let max = f.maximized;
    ui.tree.set_icon(ids.max, if max { Icon::CaptionRestore } else { Icon::CaptionMaximize });
    label(ui, ids.max, if max { "a11y.restore" } else { "a11y.maximize" });
}

/// What a screen reader calls a button whose icon says its state: the string `key`.
fn label(ui: &mut Ui, id: Id, key: &str) {
    let text = ui.t(key, &[]);
    ui.tree.set_semantics(id, |a| a.label = Some(text));
}

/// The pointer reveal is time-driven: it follows the pointer and a deadline, not the model.
pub(crate) fn present_way_in(v: &mut Views, ui: &mut Ui, offered: bool) {
    let (ids, _, skin) = v.transport.handles(ui, v.doc);
    let (cover_id, way) = (ids.cover, ids.way_in);
    let over = ui.tree.el(cover_id).hovered() || ui.tree.el(way).hovered();
    let linger = skin.way_in_linger;
    if over && (v.transport.way_in_until < ui.now() + linger - 0.1 || ui.pointer() != v.transport.last_pointer) {
        v.transport.way_in_until = ui.now() + linger;
    }
    v.transport.last_pointer = ui.pointer();
    let want = if offered
        && !v.side_panel.shown.open
        && (ui.tree.el(way).hovered() || ((over || ui.is_touch()) && ui.now() < v.transport.way_in_until))
    {
        1.0
    } else {
        0.0
    };
    let cur = ui.tree.prop(way, Prop::Opacity);
    let heading = ui.tree.is_animating(way, Prop::Opacity);
    if (cur - want).abs() > 1e-3 && (!heading || v.transport.way_in_to != want) {
        // In or out (`way_in_show`, `way_in_hide`): its time and curve.
        let (d, e) = if want > 0.0 {
            (skin.way_in_show, skin.way_in_show_ease)
        } else {
            (skin.way_in_hide, skin.way_in_hide_ease)
        };
        ui.tree.animate(way, Prop::Opacity, want, d, e, ui.now());
        v.transport.way_in_to = want;
    }
    ui.tree.set_disabled(way, want == 0.0);
    if want > 0.0 && !ui.tree.el(way).hovered() {
        v.transport.clock.at(v.transport.way_in_until);
    }
}

/// Shows the volume number when asked, and takes it away when its second is up (present:
/// no geometry is read here).
pub(crate) fn present_vol_tip(v: &mut Views, ui: &mut Ui) {
    let (ids, binds, _) = v.transport.handles(ui, v.doc);
    let t = ids.vol_tip;
    if let Some(text) = v.transport.vol_tip.take() {
        v.doc.set_id(ui, binds.vol_tip, text);
        ui.tree.set_layout(t, |l| l.display = Display::Flex);
        v.transport.clock.at(v.transport.vol_tip_until);
    }
    if ui.tree.el(t).layout().display != Display::None && ui.now() >= v.transport.vol_tip_until {
        v.transport.vol_tip_until = 0.0;
        ui.tree.set_layout(t, |l| l.display = Display::None);
    }
}

/// Keeps the volume number centred over the button (post-layout phase: the button's box and
/// the tip's size are this turn's). Runs only while the tip is up.
pub(crate) fn place_vol_tip(v: &mut Views, ui: &mut Ui) {
    let (ids, _, skin) = v.transport.handles(ui, v.doc);
    let t = ids.vol_tip;
    if ui.tree.el(t).layout().display == Display::None {
        return;
    }
    let s = ui.scale();
    let r = ui.tree.rect(ids.vol);
    let (tw, th) = ui.tree.size(t);
    let x = (r.x as f32 + r.w as f32 / 2.0) / s - tw / 2.0;
    let y = r.y as f32 / s - th - skin.vol_tip_gap;
    ui.tree
        .set_layout(t, |l| l.inset = [Len::Px(y.max(0.0)), Len::Auto, Len::Auto, Len::Px(x.max(skin.vol_tip_margin))]);
}

impl Player {
    /// The wheel turned the volume: state only; the tip is presented in the same host turn.
    pub fn show_vol_tip(&mut self, ui: &Ui) {
        self.transport.vol_tip = Some(format!("{}", (self.playback.kept_gain.gain.level * 100.0).round() as u32));
        let wait = self.transport.skin(&self.doc).vol_tip_time;
        self.transport.vol_tip_until = ui.now() + wait;
    }
}

pub struct Transport {
    last_time: Option<TimeIn>,
    last_ctrl: Option<CtrlIn>,
    /// Its frames and deadlines (`novaui::Clock`).
    pub clock: novaui::Clock,
    /// Active seekbar drag bound to the song version it began on.
    pub scrub: Option<(u64, f32)>,
    pub way_in_until: f64,
    pub way_in_to: f32,
    pub last_pointer: Option<(i32, i32)>,
    vol_tip: Option<String>,
    /// The volume number over its button shows until then (the wheel turned it).
    pub vol_tip_until: f64,
    ids: Option<TransportIds>,
    binds: Option<TransportBinds>,
    skin: Option<TransportSkin>,
}

impl Transport {
    /// Its clock delivers `Msg::Transport`.
    pub fn new(ui: &mut novaui::Ui) -> Self {
        Transport {
            last_time: None,
            last_ctrl: None,
            clock: ui.clock(crate::app::Msg::Transport),
            scrub: Default::default(),
            way_in_until: Default::default(),
            way_in_to: Default::default(),
            last_pointer: Default::default(),
            vol_tip: Default::default(),
            vol_tip_until: Default::default(),
            ids: None,
            binds: None,
            skin: None,
        }
    }

    fn skin(&mut self, doc: &novaui::dsl::Doc) -> TransportSkin {
        crate::views::cached_skin(&mut self.skin, || TransportSkin {
            sweep_share: doc.num("sweep_share"),
            sweep_period: f64::from(doc.num("sweep_period")),
            way_in_linger: f64::from(doc.num("way_in_linger")),
            way_in_show: doc.num("way_in_show"),
            way_in_show_ease: crate::views::sheet_ease4(
                doc,
                "way_in_show_x1",
                "way_in_show_y1",
                "way_in_show_x2",
                "way_in_show_y2",
            ),
            way_in_hide: doc.num("way_in_hide"),
            way_in_hide_ease: crate::views::sheet_ease4(
                doc,
                "way_in_hide_x1",
                "way_in_hide_y1",
                "way_in_hide_x2",
                "way_in_hide_y2",
            ),
            vol_tip_gap: doc.num("vol_tip_gap"),
            vol_tip_margin: doc.num("vol_tip_margin"),
            vol_tip_time: f64::from(doc.num("vol_tip_time")),
        })
    }

    fn handles(&mut self, ui: &Ui, doc: &mut novaui::dsl::Doc) -> (TransportIds, TransportBinds, TransportSkin) {
        let ids = match self.ids {
            Some(ids) if ui.tree.alive(ids.track) => ids,
            _ => {
                let ids = TransportIds {
                    track_sweep: doc.id("track-sweep"),
                    track_bar: doc.id("track-bar"),
                    track_fill: doc.id("track-fill"),
                    track: doc.id("track"),
                    gain: doc.id("gain"),
                    gain_fill: doc.id("gain-fill"),
                    vol: doc.id("vol"),
                    play: doc.id("play"),
                    prev: doc.id("prev"),
                    next: doc.id("next"),
                    order: doc.id("order"),
                    q_sort: doc.id("q-sort"),
                    words: doc.id("words"),
                    queue: doc.id("queue"),
                    info: doc.id("info"),
                    max: doc.id("max"),
                    cover: doc.id("cover"),
                    way_in: doc.id("way-in"),
                    vol_tip: doc.id("vol-tip"),
                };
                self.ids = Some(ids);
                ids
            }
        };
        let binds = *self.binds.get_or_insert_with(|| TransportBinds {
            elapsed: doc.bind_handle("elapsed"),
            remaining: doc.bind_handle("remaining"),
            vol_tip: doc.bind_handle("vol-tip"),
        });
        let skin = self.skin(doc);
        (ids, binds, skin)
    }
}
