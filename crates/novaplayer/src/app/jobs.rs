//! Work done off the UI thread and how its results land. A request is a novaui `Task` held by
//! the scope it serves (`Tasks`: the open song's, the shown list's, an account's, a
//! connection's, the app's): when the scope moves on it drops them, the work is cancelled and
//! its result never lands, so a result that lands is about what is shown. What another thread
//! reports on its own (a row read on the assets queue, the effects' host thread, the
//! playlists folder's watcher) comes through the inbox (`JobSender`, `Msg::Jobs`).
use crate::app::*;
use crate::library::store::Origin;
use crate::library::{self, Lyrics, Song};
use crate::player_core::MediaTags;
use novaui::Waker;
use std::path::PathBuf;
use std::sync::mpsc::Sender;

/// The tasks one scope holds. Dropped with it, or by `clear` when it moves on (another song,
/// another list, an account signed in or out), their work is cancelled and never lands.
///
/// Independent tasks are appended via [`Tasks::hold`]. Single-flight latest-wins tasks use
/// [`Tasks::slot`], which drops (cancels) any prior task sharing the same slot key so stale
/// completions cannot overwrite newer state.
#[derive(Default)]
pub struct Tasks {
    tasks: Vec<novaui::Task>,
    slots: std::collections::HashMap<&'static str, (u64, novaui::Task)>,
    next_gen: u64,
}

impl Tasks {
    /// Holds `task` (none: the work was not admitted) beside those still running.
    pub fn hold(&mut self, task: Option<novaui::Task>) {
        self.tasks.retain(novaui::Task::pending);
        self.tasks.extend(task);
    }

    /// Replaces the task in named slot `key`, cancelling the previous one in that slot.
    /// Returns the new generation token assigned to this slot.
    pub fn slot(&mut self, key: &'static str, task: Option<novaui::Task>) -> u64 {
        self.slots.retain(|k, (_, t)| *k == key || t.pending());
        self.next_gen = self.next_gen.wrapping_add(1).max(1);
        let generation = self.next_gen;
        match task {
            Some(t) => {
                self.slots.insert(key, (generation, t));
            }
            None => {
                self.slots.remove(key);
            }
        }
        generation
    }

    /// Whether `generation` is still the latest task installed in slot `key`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn slot_current(&self, key: &'static str, generation: u64) -> bool {
        self.slots.get(key).is_some_and(|(g, _)| *g == generation)
    }

    /// The scope moved on: its work is called off.
    pub fn clear(&mut self) {
        self.tasks.clear();
        self.slots.clear();
    }
}

pub(crate) const SLOT_PLUGINS_RESCAN: &str = "plugins.rescan";
pub(crate) const SLOT_OUTPUTS_LIST: &str = "outputs.list";
pub(crate) const SLOT_ACCOUNTS_READ: &str = "accounts.read";
pub(crate) const SLOT_ONLINE_COVER: &str = "online.cover";

/// A task's result, delivered as its message (`Player::event` → `Player::land`).
pub struct Landed(pub Job);

/// The inbox: another thread's report sent to the UI thread (`Msg::Jobs`).
#[derive(Clone)]
pub struct JobSender {
    tx: Sender<Job>,
    waker: Waker,
    woken: Arc<std::sync::atomic::AtomicBool>,
}

impl JobSender {
    pub fn new(tx: Sender<Job>, waker: Waker) -> Self {
        JobSender { tx, waker, woken: Arc::new(std::sync::atomic::AtomicBool::new(false)) }
    }

    /// Sends `j` and wakes the UI thread (coalescing bursts until `ack_wake`). `false`: the app
    /// is gone (closing); `j` is dropped.
    pub fn send(&self, j: Job) -> bool {
        let sent = self.tx.send(j).is_ok();
        if sent && !self.woken.swap(true, std::sync::atomic::Ordering::SeqCst) {
            self.waker.wake();
        }
        sent
    }

    /// Clears the coalesced wake flag before draining the inbox so a subsequent send wakes the
    /// UI thread again.
    pub fn ack_wake(&self) {
        self.woken.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The artwork a face job brings: the picture itself (none: the song has no picture), or
/// nothing yet (an online song's words and lyrics land first; its picture follows as
/// `Job::OnlineCover`).
pub enum Art {
    Later,
    Now(Option<library::Cover>),
}

/// An online song's face, from its plugin (words filled, lyrics, and the cover unless it is
/// still being fetched).
pub struct OnlineFace {
    pub path: PathBuf,
    pub tags: Option<library::Tags>,
    pub art: Art,
    pub lyrics: Option<Lyrics>,
    pub layers: crate::library::LyricLayers,
    /// The picture still to fetch (`Art::Later`): the words as asked and where it is.
    pub fetch: Option<(crate::plugins::client::TrackInfo, Option<String>)>,
}

/// Work done off the UI thread, reported back.
pub enum Job {
    /// An online song's face (boxed: it is the largest job by far).
    OnlineTrack(Box<OnlineFace>),
    /// An online song's picture, fetched after its words (`Art::Later`); none: it did not come.
    OnlineCover {
        path: PathBuf,
        cover: Option<library::Cover>,
    },
    /// A connection's `connect.begin` answered (`plugins::connect`).
    ConnectBegun(Result<crate::plugins::connect::Begun, String>),
    /// A connection's `connect.poll` answered.
    ConnectPolled(Result<crate::plugins::connect::Polled, String>),
    /// The plugin folders as read (`Player::rescan_plugins`).
    Plugins(Vec<crate::plugins::registry::Plugin>),
    /// What a reload read: what is enabled, the folders (`Registry::reloader`).
    PluginsReloaded(std::collections::BTreeMap<String, String>, Vec<crate::plugins::registry::Plugin>),
    /// A plugin to enable, its files' fingerprint as they are now.
    PluginHashed {
        id: String,
        print: String,
    },
    /// A plugin deleted (its id), or why not; `name`: as it was shown.
    PluginRemoved {
        name: String,
        result: Result<String, String>,
    },
    /// A plugin package installed: its id and name, or why not.
    PluginInstalled(Result<(String, String), String>),
    /// A lyric style installed: its id and name, or why not.
    LyricStyleInstalled(Result<(String, String), String>),
    /// A lyric style deleted (its id), or why not.
    LyricStyleRemoved(Result<String, String>),
    /// A kept file could not be written (`kept`): what to say.
    NotKept(String),
    /// A list written as M3U8 (`Answer::Export`): how many songs, or why not.
    Exported(Result<usize, String>),
    /// A list the store read (`Store::read`), and what for.
    ListRead {
        list: Option<Box<crate::library::store::List>>,
        then: Box<crate::library::lists::ListFor>,
    },
    /// The playlists' index as read again (an outside edit).
    IndexRead(Vec<crate::library::store::Entry>),
    /// The output systems and their devices, as listed (`Player::list_outputs`).
    Outputs(Vec<crate::player_core::AudioOutputSystem>),
    /// The installed plugins' accounts were read from the system's store (`Player::read_accounts`).
    AccountsRead,
    /// The effects that can be added (`playback::effects`'s scan).
    EffectsScanned(Vec<crate::playback::effects::Found>),
    /// An effect could not be added, or its window opened (`Command::Effect`, `Add`, `Window`):
    /// why.
    EffectFailed {
        window: bool,
        why: String,
    },
    /// The parameters of the effect at a place in the chain, as read (`EffectsModel::read_params`).
    EffectParams {
        at: usize,
        key: crate::player_core::clap::EffectKey,
        params: Result<Vec<crate::player_core::clap::EffectParam>, String>,
    },
    /// A playlist a plugin read from a link.
    LinkFetched {
        url: String,
        name: String,
        songs: Vec<std::sync::Arc<Song>>,
        unavailable: usize,
    },
    LinkFailed(String, String),
    /// The queue's search, ranked on a worker.
    Found(crate::views::side_panel::Found),
    /// A plugin command's answer: a toast to show, and whether the song's face is to be asked again.
    /// `path`: the song the command was given for; `song`: the open song's version then.
    PluginCommandDone {
        path: PathBuf,
        song: u64,
        result: Result<(Option<String>, bool), String>,
    },
    /// Files of the playlists folder edited outside this process.
    StoreChanged(Vec<PathBuf>),
    /// Prefetched thumbnails (and optional batch tags) landed (the songs' indexes): their rows
    /// ask again. `rest`: what is left to fetch.
    Thumbs {
        idxs: Vec<usize>,
        tags: Vec<(usize, library::Tags)>,
        rest: crate::plugins::prefetch::Rest,
    },
    /// A link's list read again from its service (opened this session, or 重新扫描).
    /// `version`: the list's version when it was asked for (a list edited since is asked again).
    LinkSynced {
        id: u32,
        version: u64,
        retried: bool,
        songs: Vec<Song>,
        unavailable: usize,
        told: bool,
    },
    /// A shareable link returned by a song's plugin (`share`).
    Shared(Result<String, String>),
    /// A single online song fetched from a link or share text (`song`).
    OnlineSongFetched {
        list_id: Option<u32>,
        result: Result<Song, String>,
    },
    /// A remote `playlist.add` or `playlist.remove` call finished.
    RemotePlaylistEdited {
        then: Box<crate::library::lists::RemoteEditThen>,
        result: Result<(), String>,
    },
    /// The values of its plugin's option the playing song comes in (the option flyout).
    Options {
        list: Result<Vec<crate::plugins::client::OptionValue>, String>,
    },
    /// A connected plugin account's own playlists for the import dialog (docs/plugins.md
    /// §lists).
    UserLists {
        plugin: String,
        lists: Result<Vec<crate::plugins::client::UserList>, String>,
    },
    /// Tags + cover + lyrics of the song opened.
    /// `cover_editable`: the file is on disk and carries no picture of its own, so a cover can
    /// be chosen for it (the cover menu).
    Track {
        tags: Option<MediaTags>,
        cover: Option<library::Cover>,
        lyrics: Option<Lyrics>,
        cover_editable: bool,
    },
    /// A queue row's song's file read for the info page (`SidePanel::info_of`).
    SongInfo {
        song: Song,
        tags: Option<Box<MediaTags>>,
    },
    /// The picture the library index knows the local song open at version `song` shows,
    /// standing while its file is read (`index::known_cover`).
    KnownCover {
        song: u64,
        cover: Option<library::Cover>,
    },
    /// A cover chosen (or restored) for the folder of the song open at version `song`.
    Cover {
        song: u64,
        cover: Option<library::Cover>,
    },
    /// Songs found for an add (append to the open list).
    Added {
        songs: Vec<std::sync::Arc<Song>>,
        missing: usize,
        origin: Option<Origin>,
        replace: bool,
    },
    /// A rescan's look at the list's files (song indexes): `changed` since the list was saved
    /// (their tags are read again), `gone` no longer there (they leave the list), `fresh` new
    /// files (they join it). `None`: the source did not answer, nothing changes.
    Rescanned(Option<Rescan>),
    /// Tags read for a queue row (song index, tags, thumb), on the assets queue: `list` and
    /// `version` say which list and which rows asked.
    RowTags {
        list: u64,
        idx: usize,
        version: u64,
        tags: Option<library::Tags>,
        thumb: Option<novaui::ImageHandle>,
    },
    RowSkipped {
        list: u64,
        idx: usize,
        version: u64,
    },
    /// Tags read in the background for the open list (a batch); `rest` still to read, of
    /// `total`.
    Tags {
        tags: Vec<(usize, Option<library::Tags>)>,
        rest: Vec<(usize, PathBuf)>,
        total: usize,
    },
}

/// What a rescan found (`Job::Rescanned`).
pub struct Rescan {
    pub changed: Vec<usize>,
    pub gone: Vec<usize>,
    pub fresh: Vec<std::sync::Arc<Song>>,
}

impl Player {
    /// Scans for the effects that can be added, unless that is done or under way.
    pub fn scan_effects(&mut self, ui: &mut Ui) {
        if self.playback.effects.found.is_none() {
            self.playback.effects.scan(ui);
        }
    }

    /// Reads the plugin folders again, as a task; what changed follows when it lands
    /// (`Registry::adopt`, `plugins_changed`).
    pub fn rescan_plugins(&mut self, ui: &mut Ui) {
        let scanner = self.plugin.registry.scanner();
        let task = ui.spawn_waiting(move |_| scanner.read(), |list| Landed(Job::Plugins(list)));
        self.tasks.slot(SLOT_PLUGINS_RESCAN, Some(task));
    }

    /// Lists the output devices again, as a task (on Linux the core asks the sound server, a
    /// process); the output flyout, when up, shows them once they land, and those listed last
    /// until then.
    pub fn list_outputs(&mut self, ui: &mut Ui) {
        let task = ui.spawn_waiting(|_| crate::player_core::enumerate_output_systems(), |s| Landed(Job::Outputs(s)));
        self.tasks.slot(SLOT_OUTPUTS_LIST, Some(task));
    }

    /// Reads the installed plugins' accounts from the system's store, those not read yet, as a
    /// task: the store may wait on the user (a locked keyring), the views never do.
    pub fn read_accounts(&mut self, ui: &mut Ui) {
        let ids: Vec<String> = self.plugin.registry.list.iter().map(|p| p.id()).collect();
        let acc = self.plugin.accounts.clone();
        let task = ui.spawn_waiting(move |_| acc.read(&ids), |()| Landed(Job::AccountsRead));
        self.tasks.slot(SLOT_ACCOUNTS_READ, Some(task));
    }

    /// Reads the parameters of the effect whose level the settings page shows, if it does
    /// (`Job::EffectParams`).
    pub fn read_effect_params(&mut self) {
        let crate::views::settings_page::Level::Effect(at) = self.settings_page.level else { return };
        if !self.settings_page.open {
            return;
        }
        let inbox = self.inbox.clone();
        self.playback.effects.read_params(at, move |key, params| {
            inbox.send(Job::EffectParams { at, key, params });
        });
    }

    /// An online song's picture, named by its plugin with the words (`Job::OnlineTrack`), fetched
    /// and kept with them; it lands as `Job::OnlineCover`. The song's.
    fn fetch_online_cover(
        &mut self,
        ui: &mut Ui,
        path: PathBuf,
        info: crate::plugins::client::TrackInfo,
        at: Option<String>,
    ) {
        let task = ui.spawn_waiting(
            move |_| {
                let f = crate::plugins::client::face_cover(&path, info, at);
                let cover = f.cover.as_deref().and_then(|b| library::decode_cover(b, 1040));
                Job::OnlineCover { path, cover }
            },
            Landed,
        );
        self.playback.tasks.slot(SLOT_ONLINE_COVER, Some(task));
    }

    /// The rows of the shown list that are `path` ask for their thumbnail again (its face is in
    /// the cache now).
    fn forget_row_thumbs(&mut self, path: &std::path::Path) {
        let rows: Vec<usize> = self
            .lists
            .shown_list
            .list
            .songs
            .iter()
            .enumerate()
            .filter(|(_, s)| s.path == path)
            .map(|(i, _)| i)
            .collect();
        for i in rows {
            self.side_panel.forget_thumb(i);
        }
    }

    /// What other threads reported (the inbox).
    pub(crate) fn drain_jobs(&mut self, ui: &mut Ui) {
        self.inbox.ack_wake();
        while let Ok(j) = self.jobs_rx.try_recv() {
            self.land(ui, j);
        }
    }

    /// A job's result lands: a task's (its scope still holds it, so it is about what is shown)
    /// or the inbox's.
    /// A row read is for the rows shown now: the same list, and the same rows of it.
    fn rows_current(&self, list: u64, version: u64) -> bool {
        list == self.lists.list_version && version == self.side_panel.row_version()
    }

    pub fn land(&mut self, ui: &mut Ui, j: Job) {
        {
            match j {
                Job::Track { tags, cover, lyrics, cover_editable } => {
                    self.now_playing.cover_editable = cover_editable;
                    self.apply_now_playing(tags, Art::Now(cover), lyrics, Default::default());
                }
                Job::Found(found) => self.side_panel.found(found),
                Job::OnlineCover { path, cover } => {
                    if cover.is_some() {
                        self.forget_row_thumbs(&path);
                    }
                    // A picture that did not come after the stand-in is up changes nothing.
                    if cover.is_some() || self.now_playing.cover_version != self.playback.song_version {
                        self.show_open_cover(cover);
                    }
                }
                Job::OnlineTrack(face) => {
                    let OnlineFace { path, tags, art, lyrics, layers, fetch } = *face;
                    // The picture follows the words, a fetch of its own.
                    if let Some((info, at)) = fetch {
                        self.fetch_online_cover(ui, path.clone(), info, at);
                    }
                    // The plugin's words fill the list's song too (kept with the list).
                    // Its row's thumbnail: asked again (the face is in the cache now).
                    if matches!(art, Art::Now(Some(_))) {
                        self.forget_row_thumbs(&path);
                    }
                    if let Some(tg) = &tags {
                        for s in self
                            .lists
                            .shown_list
                            .list
                            .songs_mut()
                            .iter_mut()
                            .filter(|s| s.path == path)
                            .map(std::sync::Arc::make_mut)
                        {
                            s.tags = tg.clone();
                            s.probed = true;
                        }
                        self.lists.shown_list.version += 1;
                        self.lists.shown_list.content_version += 1;
                        self.schedule_save();
                        if let Some(p) = self.lists.playing_list.as_mut() {
                            for s in
                                p.list.songs_mut().iter_mut().filter(|s| s.path == path).map(std::sync::Arc::make_mut)
                            {
                                s.tags = tg.clone();
                                s.probed = true;
                            }
                        }
                    }
                    {
                        let mt = tags.as_ref().map(MediaTags::from);
                        self.apply_now_playing(mt, art, lyrics, layers);
                    }
                }
                Job::KnownCover { song, cover } => {
                    // Only before the song's own face: what the file says comes after it.
                    if song == self.playback.song_version && self.now_playing.cover_version != song && cover.is_some() {
                        self.show_open_cover(cover);
                    }
                }
                Job::Cover { song, cover } => {
                    if song == self.playback.song_version {
                        self.side_panel.invalidate_rows();
                        if cover.is_some() {
                            self.show_cover(cover);
                        }
                    }
                }
                Job::SongInfo { song, tags } => {
                    if self.side_panel.info_of.as_ref() == Some(&song) {
                        self.side_panel.show_song_info(&song, tags.map(|t| *t));
                    }
                }
                Job::Added { songs, missing, origin, replace } => self.on_added(ui, songs, missing, origin, replace),
                Job::LinkFetched { url, name, songs, unavailable } => self.on_link(ui, url, name, songs, unavailable),
                Job::EffectsScanned(found) => {
                    self.playback.effects.scanned(found);
                    self.views(|v, md| crate::views::settings_page::refresh(v, ui, md));
                }
                Job::EffectFailed { window, why } => {
                    let text = ui.t(if window { "effects.window.failed" } else { "effects.failed" }, &[("why", &why)]);
                    self.toast(ui, text);
                }
                Job::EffectParams { at, key, params } => {
                    if self.playback.effects.params_read(at, key, params) {
                        self.read_effect_params();
                    }
                    self.views(|v, md| crate::views::settings_page::params_read(v, ui, md));
                }
                Job::LinkSynced { id, version, retried, songs, unavailable, told } => {
                    self.on_link_synced(ui, id, (version, retried), songs, unavailable, told)
                }
                Job::Shared(result) => match result {
                    Ok(url) => {
                        ui.write_clipboard(url);
                        self.toast(ui, ui.t("toast.shared", &[]));
                    }
                    Err(e) => self.toast_error(ui, ui.t("toast.share-failed", &[("e", &e)])),
                },
                Job::OnlineSongFetched { list_id, result } => self.on_online_song_fetched(ui, list_id, result),
                Job::RemotePlaylistEdited { then, result } => self.on_remote_playlist_edited(ui, *then, result),
                Job::StoreChanged(files) => self.on_store_changed(ui, files),
                Job::PluginCommandDone { path, song, result } => match result {
                    Ok((toast, refresh)) => {
                        if let Some(msg) = toast {
                            self.toast(ui, msg);
                        }
                        if refresh {
                            // The face changed for the song the command was given for; only
                            // when that song is still the open one does it open again.
                            crate::plugins::client::forget_face(&path);
                        }
                        if refresh && song == self.playback.song_version {
                            self.reopen(ui);
                        }
                    }
                    Err(e) => self.toast_error(ui, e),
                },
                Job::Thumbs { idxs, tags, rest } => {
                    for i in idxs {
                        self.side_panel.forget_thumb(i);
                    }
                    if !tags.is_empty() {
                        let mut names_changed = false;
                        for (i, t) in tags {
                            if let Some(s) = self.lists.shown_list.list.song_mut(i) {
                                let (title, artist, album) =
                                    (s.tags.title.clone(), s.tags.artist.clone(), s.tags.album.clone());
                                s.tags.fill_from(&t);
                                s.probed = true;
                                if s.tags.title != title || s.tags.artist != artist || s.tags.album != album {
                                    names_changed = true;
                                }
                            }
                        }
                        self.lists.shown_list.version += 1;
                        if names_changed {
                            self.lists.shown_list.content_version += 1;
                        }
                        if let Some((k, d)) = self.lists.shown_list.sorted_by() {
                            self.lists.shown_list.resort(k, d);
                        }
                        self.schedule_save();
                    }
                    self.prefetch_more(ui, rest);
                }
                Job::LinkFailed(url, e) => {
                    let ours = self.lists.importing.remove(url.trim());
                    if ours {
                        if let Some(b) = &mut self.lists.import {
                            b.failed += 1;
                        }
                        self.import_landed(ui, Some(e));
                    } else {
                        self.toast_error(ui, ui.t("toast.import-failed", &[("e", &e)]));
                    }
                }
                Job::AccountsRead => self.refresh_plugins = true,
                Job::ListRead { list, then } => self.list_read(ui, list.map(|l| *l), *then),
                Job::IndexRead(entries) => self.index_read(entries),
                Job::NotKept(note) => self.toast(ui, note),
                Job::Exported(result) => match result {
                    Ok(n) => self.toast(ui, ui.t("toast.exported", &[("n", &n.to_string())])),
                    Err(e) => self.toast_error(ui, ui.t("toast.export-failed", &[("e", &e)])),
                },
                Job::Plugins(list) => {
                    if self.plugin.registry.adopt(list) {
                        self.plugins_changed(ui);
                    }
                }
                Job::PluginsReloaded(enabled, list) => {
                    self.plugin.registry.reloaded(enabled, list);
                    let on = self.plugin.registry.on_count();
                    self.toast(ui, ui.t("toast.reloaded", &[("on", &on.to_string())]));
                    self.plugins_changed(ui);
                }
                Job::PluginHashed { id, print } => {
                    self.plugin.registry.enable(&id, print);
                    let name = self.plugin.registry.name_of(&id);
                    self.toast(ui, ui.t("toast.enabled", &[("name", &name)]));
                    self.rescan_plugins(ui);
                }
                Job::PluginRemoved { name, result } => {
                    match result {
                        Ok(id) => {
                            self.plugin.registry.disable(&id);
                            self.toast(ui, ui.t("toast.deleted", &[("name", &name)]));
                        }
                        Err(e) => self.toast_error(ui, e),
                    }
                    self.rescan_plugins(ui);
                }
                Job::PluginInstalled(result) => {
                    match result {
                        Ok((id, name)) => {
                            // A reinstall is a change: confirm again.
                            self.plugin.registry.disable(&id);
                            self.toast(ui, ui.t("toast.installed", &[("name", &name)]));
                        }
                        Err(e) => self.toast_install_failed(ui, &e),
                    }
                    self.rescan_plugins(ui);
                }
                Job::LyricStyleInstalled(result) => match result {
                    Ok((id, name)) => {
                        // Chosen at once: what was installed is what is wanted.
                        self.choose_setting(ui, "lyric-style", Some(&id));
                        self.toast(ui, ui.t("toast.installed", &[("name", &name)]));
                    }
                    Err(e) => self.toast_install_failed(ui, &e),
                },
                Job::LyricStyleRemoved(result) => match result {
                    Ok(id) => self.toast(ui, ui.t("toast.deleted", &[("name", &id)])),
                    Err(e) => self.toast_error(ui, e),
                },
                Job::Outputs(systems) => {
                    let output = &mut self.playback.output;
                    output.systems = systems;
                    output.listed = true;
                    output.version += 1;
                    use crate::playback::output::Asked;
                    let asked = output.asked.take();
                    if asked == Some(Asked::Flyout) || self.views(|v, _| crate::views::menus::output::is_up(v)) {
                        self.views(|v, m| crate::views::menus::output::open_output_menu(v, ui, m));
                    }
                    // A settings dropdown asked for, or open: its list as the outputs are now.
                    let open = self.views(|v, _| crate::views::menus::output::drop_up(v));
                    if let Some(key) = open.or(match asked {
                        Some(Asked::Drop(k)) => Some(k),
                        _ => None,
                    }) {
                        self.views(|v, m| crate::views::menus::dropdown::open(v, ui, m, key, ""));
                    }
                }
                Job::ConnectBegun(result) => crate::plugins::connect::begun(self, ui, result),
                Job::ConnectPolled(result) => crate::plugins::connect::polled(self, ui, result),
                Job::Options { list } => {
                    let what = self.option_plugin().map(|(_, _, n)| n).unwrap_or_default();
                    match list {
                        Ok(l) if !l.is_empty() => {
                            self.view_asks.push(ViewAsk::OptionMenu { song: self.playback.song_version, values: l })
                        }
                        Ok(_) => self.toast(ui, ui.t("toast.no-options", &[("what", &what)])),
                        Err(e) => self.toast_error(ui, ui.t("toast.options-failed", &[("what", &what), ("e", &e)])),
                    }
                }
                Job::UserLists { plugin, lists, .. } => match lists {
                    Ok(l) if !l.is_empty() => {
                        let items = l
                            .into_iter()
                            .map(|u| {
                                let done = self.link_known(&u.url);
                                PickItem { on: !done, done, url: u.url, name: u.name, count: u.count, group: u.group }
                            })
                            .collect();
                        self.view_asks.push(ViewAsk::ImportDialog {
                            account: self.plugin.account_version,
                            pick: crate::views::import_dialog::ImportPick { plugin, items },
                        });
                    }
                    Ok(_) => self.toast(ui, ui.t("toast.no-lists", &[])),
                    Err(e) => self.toast_error(ui, ui.t("toast.lists-failed", &[("e", &e)])),
                },
                Job::Rescanned(found) => {
                    let fresh = match found {
                        Some(Rescan { changed, gone, fresh }) => {
                            if !changed.is_empty() {
                                self.side_panel.invalidate_rows();
                                for i in changed {
                                    if let Some(song) = self.lists.shown_list.list.song_mut(i) {
                                        song.probed = false;
                                    }
                                }
                                self.lists.tag_fill = None;
                                self.fill_tags(ui);
                            }
                            // Missing files leave; the playing one stays (`remove_many` keeps it).
                            if !gone.is_empty() {
                                let q = &mut self.lists.shown_list;
                                let at: Vec<usize> =
                                    (0..q.len()).filter(|&p| gone.binary_search(&q.list.order[p]).is_ok()).collect();
                                q.remove_many(&at);
                                self.schedule_save();
                            }
                            fresh
                        }
                        // A source that does not answer (a network drive offline) changes
                        // nothing: the toast says nothing came.
                        None => Vec::new(),
                    };
                    self.on_added(ui, fresh, 0, None, false);
                }
                Job::Tags { tags, rest, total } => self.land_tags(ui, tags, rest, total),
                Job::RowSkipped { list, idx, version } => {
                    if self.rows_current(list, version) {
                        self.side_panel.row_skipped(idx);
                    }
                }
                Job::RowTags { list, idx, version, tags, thumb } => {
                    if self.rows_current(list, version) {
                        if let Some(s) = self.lists.shown_list.list.song_mut(idx) {
                            if crate::plugins::client::parse_ref(&s.path).is_some() {
                                if let Some(t) = tags {
                                    s.tags.fill_from(&t);
                                    s.probed = true;
                                    self.lists.shown_list.content_version += 1;
                                }
                            } else {
                                s.took_tags(tags);
                                self.lists.shown_list.content_version += 1;
                            }
                        }
                        let failed = thumb.is_none()
                            && self.lists.shown_list.list.songs.get(idx).is_some_and(|s| {
                                crate::plugins::client::parse(&s.path).is_some()
                                    && !crate::plugins::client::track_kept(&s.path)
                            });
                        self.side_panel.row_tags(idx, thumb);
                        if failed {
                            self.side_panel.retry_thumb(ui.now(), idx);
                        }
                        self.schedule_save();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_slot_cancels_previous_task_and_tracks_generation() {
        let mut ui = novaui::Ui::new(64, 64, 1.0);
        let mut tasks = Tasks::default();
        let (tx1, rx1) = std::sync::mpsc::channel();
        let (tx2, rx2) = std::sync::mpsc::channel();
        let t1 = ui.spawn_waiting(
            move |cancel| {
                let _ = tx1.send(());
                while !cancel.cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                true
            },
            |_| (),
        );
        let g1 = tasks.slot("test.slot", Some(t1));
        assert!(tasks.slot_current("test.slot", g1));
        let _ = rx1.recv_timeout(std::time::Duration::from_secs(2));

        let t2 = ui.spawn_waiting(
            move |_| {
                let _ = tx2.send(());
            },
            |()| (),
        );
        let g2 = tasks.slot("test.slot", Some(t2));
        assert_ne!(g1, g2);
        assert!(!tasks.slot_current("test.slot", g1));
        assert!(tasks.slot_current("test.slot", g2));
        let _ = rx2.recv_timeout(std::time::Duration::from_secs(2));
        tasks.clear();
        assert!(!tasks.slot_current("test.slot", g2));
    }
}
