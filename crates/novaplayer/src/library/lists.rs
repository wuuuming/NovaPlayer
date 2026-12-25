//! The shown and playing lists: sort, tags, add, import, link, save, switch, sync.
use crate::app::*;
use crate::library::queue::Queue;
use crate::library::store::Origin;
use crate::library::{self, Song};
use novaui::*;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// How long one batch of a list's tag reading runs before its words land.
const TAG_BATCH: Duration = Duration::from_millis(250);

/// What a batch of tag reading starts from: the list's songs (its first batch looks through
/// them off the UI thread), or the paths the batch before left.
enum Unread {
    Songs(Arc<Vec<Arc<Song>>>),
    Paths(Vec<(usize, PathBuf)>),
}

impl Player {
    /// Puts `songs` at the end of kept playlist `id`, in their order (in its play order as
    /// `Queue::append` does), wherever the list is now: shown, playing, or only in the store (a
    /// list never saved yet is empty). Many go in one read and one save: one by one, a second
    /// read could land before the first one's save and the first song would be lost. Its name;
    /// `None` when there is no such list.
    pub fn add_songs_to(&mut self, songs: Vec<Song>, id: u32) -> Option<String> {
        let shared = |songs: Vec<Song>| songs.into_iter().map(Arc::new).collect::<Vec<_>>();
        if self.lists.shown_list.id == Some(id) {
            self.lists.shown_list.append(shared(songs));
            self.shown_list_moved();
            self.schedule_save();
            return Some(self.lists.shown_list.list.name.clone());
        }
        if let Some(q) = self.lists.playing_list.as_mut().filter(|q| q.id == Some(id)) {
            q.append(shared(songs));
            let name = q.list.name.clone();
            self.schedule_save();
            return Some(name);
        }
        let name = self.lists.store.entry(id)?.name.clone();
        // Append atomically on the store's thread so consecutive adds cannot overwrite each other.
        self.lists.store.append_songs(id, shared(songs));
        Some(name)
    }

    /// Asks the store for list `id`, for `then` (`Job::ListRead`).
    fn read_list(&mut self, id: u32, then: ListFor) {
        let inbox = self.inbox.clone();
        self.lists.store.read(id, move |list| {
            inbox.send(Job::ListRead { list: list.map(Box::new), then: Box::new(then) });
        });
    }

    /// A list read from the store lands: what it was read for goes on.
    pub(crate) fn list_read(&mut self, ui: &mut Ui, list: Option<crate::library::store::List>, then: ListFor) {
        match then {
            ListFor::Restore(id) => self.restored(ui, list.map(|l| (id, l))),
            ListFor::Show { id, sync_told } => {
                if self.lists.switching != Some(id) {
                    return;
                }
                self.lists.switching = None;
                let Some(list) =
                    list.or_else(|| self.lists.store.entry(id).map(crate::library::store::Entry::empty_list))
                else {
                    return;
                };
                let at = list.position;
                self.show_list(ui, list, id, at, false);
                self.sync_link(ui, sync_told);
            }
            ListFor::Refresh(r) => self.refreshed(ui, *r, list),
            ListFor::Reload(id) => self.reloaded(ui, id, list),
        }
    }

    /// 添加到 / 移动到 (the row menu, a row carried onto a playlist): the shown list's song at
    /// `pos` joins playlist `to`, a new one for `None`; moved, it leaves the shown list. The song
    /// that plays stays where it is; the shown list is not a target (the song is in it).
    pub fn put_row(&mut self, ui: &mut Ui, pos: usize, to: Option<u32>, mv: bool) {
        let Some(song) = self.lists.shown_list.song_at(pos).cloned() else { return };
        if (mv && pos == self.lists.shown_list.pos) || (to.is_some() && to == self.lists.shown_list.id) {
            return;
        }
        let move_from = mv.then(|| MoveFrom {
            source_id: self.lists.shown_list.id,
            paths: vec![song.path.clone()],
            clear_selection: false,
        });
        self.put_songs(ui, vec![song], to, move_from, PutToast::One { mv });
    }

    /// 添加到 / 移动到 for the chosen rows (multi-select): the shown list's chosen songs join
    /// playlist `to` (a new one for `None`) in play order; moved, they leave the shown list and
    /// the choice goes. The list's current song does not move (`put_row`): it is neither put nor
    /// taken out by a move.
    pub fn put_selected(&mut self, ui: &mut Ui, to: Option<u32>, mv: bool) {
        let cur = self.lists.shown_list.pos;
        let mut at = self.side_panel.selected_positions(&self.lists.shown_list);
        if mv {
            at.retain(|&p| p != cur);
        }
        if at.is_empty() || (to.is_some() && to == self.lists.shown_list.id) {
            return;
        }
        let songs: Vec<Song> = at.iter().filter_map(|&p| self.lists.shown_list.song_at(p).cloned()).collect();
        let move_from = mv.then(|| MoveFrom {
            source_id: self.lists.shown_list.id,
            paths: songs.iter().map(|s| s.path.clone()).collect(),
            clear_selection: true,
        });
        self.put_songs(ui, songs, to, move_from, PutToast::Many { mv });
    }

    /// Removes the single song at play position `pos` from the shown list, syncing with the
    /// service first when the list is an editable online playlist.
    pub fn remove_row(&mut self, ui: &mut Ui, pos: usize) {
        if pos >= self.lists.shown_list.len() || pos == self.lists.shown_list.pos {
            return;
        }
        let Some(song) = self.lists.shown_list.song_at(pos).cloned() else { return };
        if let Some(list_id) = self.lists.shown_list.id {
            if let Some((plugin, url)) =
                crate::plugins::client::editable_playlist(&self.plugin.registry, &self.lists.shown_list.list.origin)
            {
                if let Some((song_plugin, uri)) = crate::plugins::client::parse(&song.path) {
                    if song_plugin == plugin {
                        let then = RemoteEditThen::Remove {
                            list_id,
                            paths: vec![song.path],
                            clear_selection: false,
                            toast_count: false,
                        };
                        self.spawn_remote_edit(ui, plugin, url, false, vec![uri], then);
                        return;
                    }
                }
            }
        }
        self.lists.shown_list.remove(pos);
        self.schedule_save();
    }

    /// 删除 for the chosen rows (its second press): they leave the shown list, but its current
    /// song (`Queue::remove`); the choice goes. Editable online playlists confirm with the service
    /// before removing locally.
    pub fn remove_selected(&mut self, ui: &mut Ui) {
        let cur = self.lists.shown_list.pos;
        let mut at = self.side_panel.selected_positions(&self.lists.shown_list);
        at.retain(|&p| p != cur);
        let n = at.len();
        if n == 0 {
            return;
        }
        if let Some(list_id) = self.lists.shown_list.id {
            if let Some((plugin, url)) =
                crate::plugins::client::editable_playlist(&self.plugin.registry, &self.lists.shown_list.list.origin)
            {
                let mut paths = Vec::with_capacity(n);
                let mut uris = Vec::new();
                for &p in &at {
                    if let Some(s) = self.lists.shown_list.song_at(p) {
                        paths.push(s.path.clone());
                        if let Some((sp, uri)) = crate::plugins::client::parse(&s.path) {
                            if sp == plugin {
                                uris.push(uri);
                            }
                        }
                    }
                }
                if !uris.is_empty() {
                    let then = RemoteEditThen::Remove { list_id, paths, clear_selection: true, toast_count: true };
                    self.spawn_remote_edit(ui, plugin, url, false, uris, then);
                    return;
                }
            }
        }
        self.remove_positions(&at);
        self.side_panel.select_none();
        self.toast(ui, ui.t("toast.removed-n", &[("n", &n.to_string())]));
    }

    /// Parses a song link or share text through the matching enabled plugin and adds the song to
    /// the currently shown playlist (syncing `playlist.add` if it is an editable online playlist).
    pub fn add_online_song(&mut self, ui: &mut Ui, input: String) {
        let Some((plugin, url)) = crate::plugins::client::song_plugin_for(&self.plugin.registry, &input) else {
            self.toast(ui, ui.t("toast.no-song-plugin", &[]));
            return;
        };
        let list_id = self.lists.shown_list.id;
        let acc = self.plugin.accounts.clone();
        let task = ui.spawn_waiting(
            move |_| crate::plugins::client::fetch_song(&acc, &plugin, &url),
            move |result| Landed(Job::OnlineSongFetched { list_id, result }),
        );
        self.tasks.hold(Some(task));
    }

    pub(crate) fn on_online_song_fetched(&mut self, ui: &mut Ui, list_id: Option<u32>, result: Result<Song, String>) {
        let song = match result {
            Ok(s) => s,
            Err(e) => return self.toast_error(ui, ui.t("toast.online-song-failed", &[("e", &e)])),
        };
        match list_id {
            Some(id) => self.put_songs(ui, vec![song], Some(id), None, PutToast::OnlineSong),
            None => {
                let name = song.title().to_owned();
                let was_empty = self.lists.shown_list.is_empty();
                self.lists.shown_list.append(vec![Arc::new(song)]);
                self.added(ui, 0);
                if was_empty && !self.lists.shown_list.is_empty() && !self.playback.opened {
                    self.lists.shown_list.set_pos(0);
                    self.open_current(ui, Duration::ZERO, false);
                }
                self.toast(ui, ui.t("toast.online-song-added", &[("name", &name)]));
            }
        }
    }

    fn origin_of(&self, id: u32) -> Option<Origin> {
        if self.lists.shown_list.id == Some(id) {
            return Some(self.lists.shown_list.list.origin.clone());
        }
        if let Some(p) = self.lists.playing_list.as_ref().filter(|q| q.id == Some(id)) {
            return Some(p.list.origin.clone());
        }
        self.lists.store.entry(id).map(|e| e.origin.clone())
    }

    fn spawn_remote_edit(
        &mut self,
        ui: &mut Ui,
        plugin: String,
        url: String,
        add: bool,
        uris: Vec<String>,
        then: RemoteEditThen,
    ) {
        let acc = self.plugin.accounts.clone();
        let then = Box::new(then);
        let task = ui.spawn_waiting(
            move |_| crate::plugins::client::edit_playlist(&acc, &plugin, &url, add, &uris),
            move |result| Landed(Job::RemotePlaylistEdited { then, result }),
        );
        self.tasks.hold(Some(task));
    }

    fn put_songs(
        &mut self,
        ui: &mut Ui,
        songs: Vec<Song>,
        to: Option<u32>,
        move_from: Option<MoveFrom>,
        toast: PutToast,
    ) {
        if songs.is_empty() {
            return;
        }
        // Check if target is an editable online playlist.
        if let Some(target_id) = to {
            if let Some(origin) = self.origin_of(target_id) {
                if let Some((target_plugin, target_url)) =
                    crate::plugins::client::editable_playlist(&self.plugin.registry, &origin)
                {
                    let mut matched = Vec::new();
                    let mut uris = Vec::new();
                    for s in songs {
                        if let Some((sp, uri)) = crate::plugins::client::parse(&s.path) {
                            if sp == target_plugin {
                                matched.push(s);
                                uris.push(uri);
                            }
                        }
                    }
                    if matched.is_empty() {
                        self.toast_error(ui, ui.t("toast.online-list-same-service", &[]));
                        return;
                    }
                    let move_from = move_from.map(|mf| MoveFrom {
                        source_id: mf.source_id,
                        paths: matched.iter().map(|s| s.path.clone()).collect(),
                        clear_selection: mf.clear_selection,
                    });
                    let then = RemoteEditThen::Add { target_id, songs: matched, move_from, toast };
                    self.spawn_remote_edit(ui, target_plugin, target_url, true, uris, then);
                    return;
                }
            }
        }
        // Target is local or non-editable: if moving out of an editable online playlist, remove
        // remotely first before adding locally and dropping from the source.
        if let Some(mf) = &move_from {
            if let Some(source_id) = mf.source_id {
                if let Some(origin) = self.origin_of(source_id) {
                    if let Some((src_plugin, src_url)) =
                        crate::plugins::client::editable_playlist(&self.plugin.registry, &origin)
                    {
                        let mut uris = Vec::new();
                        for s in &songs {
                            if let Some((sp, uri)) = crate::plugins::client::parse(&s.path) {
                                if sp == src_plugin {
                                    uris.push(uri);
                                }
                            }
                        }
                        if !uris.is_empty() {
                            let then = RemoteEditThen::MoveOut {
                                source_id,
                                target: to,
                                songs,
                                paths: mf.paths.clone(),
                                clear_selection: mf.clear_selection,
                                toast,
                            };
                            self.spawn_remote_edit(ui, src_plugin, src_url, false, uris, then);
                            return;
                        }
                    }
                }
            }
        }
        let target_id = to.unwrap_or_else(|| self.lists.store.create(&ui.t("list.new", &[]), Origin::Made));
        self.apply_put_local(ui, target_id, songs, move_from, toast);
    }

    fn apply_put_local(
        &mut self,
        ui: &mut Ui,
        target_id: u32,
        songs: Vec<Song>,
        move_from: Option<MoveFrom>,
        toast: PutToast,
    ) {
        let count = songs.len();
        let first_title = songs.first().map(|s| s.title().to_owned()).unwrap_or_default();
        let was_empty = self.lists.shown_list.id == Some(target_id) && self.lists.shown_list.is_empty();
        let Some(name) = self.add_songs_to(songs, target_id) else { return };
        if matches!(toast, PutToast::OnlineSong)
            && was_empty
            && self.lists.shown_list.id == Some(target_id)
            && !self.lists.shown_list.is_empty()
            && !self.playback.opened
        {
            self.lists.shown_list.set_pos(0);
            self.open_current(ui, Duration::ZERO, false);
        }
        self.show_put_toast(ui, toast, count, &first_title, &name);
        if let Some(mf) = move_from {
            self.remove_source_after_move(ui, mf);
        }
    }

    fn remove_source_after_move(&mut self, ui: &mut Ui, mf: MoveFrom) {
        if let Some(source_id) = mf.source_id {
            if let Some(origin) = self.origin_of(source_id) {
                if let Some((src_plugin, src_url)) =
                    crate::plugins::client::editable_playlist(&self.plugin.registry, &origin)
                {
                    let mut uris = Vec::new();
                    for p in &mf.paths {
                        if let Some((sp, uri)) = crate::plugins::client::parse(p) {
                            if sp == src_plugin {
                                uris.push(uri);
                            }
                        }
                    }
                    if !uris.is_empty() {
                        let then = RemoteEditThen::Remove {
                            list_id: source_id,
                            paths: mf.paths,
                            clear_selection: mf.clear_selection,
                            toast_count: false,
                        };
                        self.spawn_remote_edit(ui, src_plugin, src_url, false, uris, then);
                        return;
                    }
                }
            }
            self.remove_paths_from_list(source_id, &mf.paths);
            if mf.clear_selection && self.lists.shown_list.id == Some(source_id) {
                self.side_panel.select_none();
            }
        } else if self.lists.shown_list.id.is_none() {
            let cur = self.lists.shown_list.pos;
            let at: Vec<usize> = (0..self.lists.shown_list.len())
                .filter(|&p| p != cur)
                .filter(|&p| self.lists.shown_list.song_at(p).is_some_and(|s| mf.paths.contains(&s.path)))
                .collect();
            if !at.is_empty() {
                self.remove_positions(&at);
            }
            if mf.clear_selection {
                self.side_panel.select_none();
            }
        }
    }

    fn remove_paths_from_list(&mut self, id: u32, paths: &[PathBuf]) -> usize {
        let q = if self.lists.shown_list.id == Some(id) {
            &mut self.lists.shown_list
        } else if let Some(p) = self.lists.playing_list.as_mut().filter(|q| q.id == Some(id)) {
            p
        } else {
            // The user switched away while remote removal was in flight: remove from the stored
            // list file directly so the deleted songs do not linger on the next open.
            self.lists.store.remove_paths(id, paths.to_vec());
            self.lists.synced.remove(&id);
            return 0;
        };
        let cur = q.pos;
        let at: Vec<usize> = (0..q.len())
            .filter(|&p| p != cur)
            .filter(|&p| q.song_at(p).is_some_and(|s| paths.contains(&s.path)))
            .collect();
        let n = at.len();
        if n > 0 {
            let before = q.list.songs.len();
            q.remove_many(&at);
            if self.lists.shown_list.id == Some(id) && self.lists.shown_list.list.songs.len() != before {
                self.lists.moved();
            }
            self.schedule_save();
        }
        n
    }

    fn show_put_toast(&mut self, ui: &mut Ui, toast: PutToast, count: usize, first_title: &str, name: &str) {
        let msg = match toast {
            PutToast::One { mv } => ui.t(if mv { "toast.moved-to" } else { "toast.added-to" }, &[("name", name)]),
            PutToast::Many { mv } => {
                let key = if mv { "toast.moved-n-to" } else { "toast.added-n-to" };
                ui.t(key, &[("n", &count.to_string()), ("name", name)])
            }
            PutToast::OnlineSong => ui.t("toast.online-song-added", &[("name", first_title)]),
        };
        self.toast(ui, msg);
    }

    pub(crate) fn on_remote_playlist_edited(&mut self, ui: &mut Ui, then: RemoteEditThen, result: Result<(), String>) {
        if let Err(e) = result {
            self.toast_error(ui, ui.t("toast.online-edit-failed", &[("e", &e)]));
            return;
        }
        match then {
            RemoteEditThen::Remove { list_id, paths, clear_selection, toast_count } => {
                let n = self.remove_paths_from_list(list_id, &paths);
                if clear_selection && self.lists.shown_list.id == Some(list_id) {
                    self.side_panel.select_none();
                }
                if toast_count && n > 0 {
                    self.toast(ui, ui.t("toast.removed-n", &[("n", &n.to_string())]));
                }
            }
            RemoteEditThen::Add { target_id, songs, move_from, toast } => {
                self.apply_put_local(ui, target_id, songs, move_from, toast);
            }
            RemoteEditThen::MoveOut { source_id, target, songs, paths, clear_selection, toast } => {
                let target_id = target.unwrap_or_else(|| self.lists.store.create(&ui.t("list.new", &[]), Origin::Made));
                let count = songs.len();
                let first_title = songs.first().map(|s| s.title().to_owned()).unwrap_or_default();
                let Some(name) = self.add_songs_to(songs, target_id) else { return };
                self.remove_paths_from_list(source_id, &paths);
                if clear_selection && self.lists.shown_list.id == Some(source_id) {
                    self.side_panel.select_none();
                }
                self.show_put_toast(ui, toast, count, &first_title, &name);
            }
        }
    }

    /// The shown list's songs at play positions `at` go in one pass.
    fn remove_positions(&mut self, at: &[usize]) {
        let before = self.lists.shown_list.list.songs.len();
        self.lists.shown_list.remove_many(at);
        if self.lists.shown_list.list.songs.len() != before {
            // Compaction remapped `list.songs` indices: cancel tasks holding old indices.
            self.lists.moved();
        }
        self.schedule_save();
    }

    /// The shown list moved on since its albums were asked for (`Lists::warmed`): the library
    /// index reads one song of each of its albums with no record, from the song that plays on in
    /// play order. A turn's, cheap (no file is read here).
    pub(crate) fn warm_index(&mut self) {
        if self.lists.warmed == self.lists.list_version {
            return;
        }
        self.lists.warmed = self.lists.list_version;
        let q = &self.lists.shown_list;
        let n = q.list.order.len();
        // Every song unread means none is probed yet: clear the previous list's queue in O(1).
        if self.lists.tag_fill == Some((self.lists.list_version, q.list.songs.len())) && !q.list.songs.is_empty() {
            crate::library::index::warm(Vec::new());
            return;
        }
        let from = q.pos.min(n);
        let songs = (0..n)
            .map(|k| (from + k) % n)
            .filter_map(|p| q.song_at(p))
            .filter(|s| s.probed)
            .filter_map(|s| Some((s.path.clone(), s.tags.album.clone()?)))
            .collect();
        crate::library::index::warm(songs);
    }

    /// Sorts the queue by `key`. A sort by a tag needs every song's tags, while only the rows in
    /// view are read lazily: the rest are read first (from the row cache, else the file) off the
    /// UI thread, and the sort lands when they are in. Until then the order stays as it was.
    pub fn sort_by(&mut self, ui: &mut Ui, key: crate::library::queue::Sort, desc: bool) {
        // Shuffle owns the play order: a sort would end it (and the button is disabled for it).
        if !self.lists.shown_list.sortable() {
            return;
        }
        // What is known sorts now; songs still being read take their place when they land.
        self.lists.shown_list.sort(key, desc);
        self.side_panel.locate = true;
        self.schedule_save();
        if !self.lists.shown_list.unprobed(key).is_empty() {
            self.fill_tags(ui);
            if self.lists.tag_fill.is_some() {
                self.lists.sort_waiting = Some((key, desc));
                if let Some((_, left)) = self.lists.tag_fill {
                    self.toast(ui, ui.t("toast.reading-tags", &[("n", &left.to_string())]));
                }
            }
        }
    }

    /// Reads, in the background and several at a time, the tags of every song of the open list
    /// not read yet (tags only, no pictures), as foobar2000 and its kind keep a list's metadata:
    /// read once when the songs come in, kept with the list, so a sort never waits on files.
    pub fn fill_tags(&mut self, ui: &mut Ui) {
        let list = self.lists.list_version;
        if self.lists.tag_fill.is_some_and(|(l, _)| l == list) {
            return;
        }
        // Counted here, collected on the reader: a path copy per song of a 20 000-song list
        // took ~2.5 ms of the turn that landed it. The reader sees these same songs (shared).
        let songs = self.lists.shown_list.list.songs.clone();
        let total = songs.iter().filter(|s| s.unread() && crate::plugins::client::parse_ref(&s.path).is_none()).count();
        if total == 0 {
            self.lists.tag_fill = None;
            return;
        }
        self.lists.tag_fill = Some((list, total));
        self.read_tags(ui, Unread::Songs(songs), total);
    }

    /// Reads the next batch of a list's unread tags: what can be read in [`TAG_BATCH`] (a few
    /// files at once), so the rows take their words as they come; the rest is the next batch's.
    fn read_tags(&mut self, ui: &mut Ui, unread_songs: Unread, total: usize) {
        let task = ui.spawn_waiting(
            move |cancel| {
                let need: Vec<(usize, PathBuf)> = match unread_songs {
                    Unread::Songs(songs) => songs
                        .iter()
                        .enumerate()
                        .filter(|(_, s)| s.unread() && crate::plugins::client::parse_ref(&s.path).is_none())
                        .map(|(i, s)| (i, s.path.clone()))
                        .collect(),
                    Unread::Paths(paths) => paths,
                };
                let t0 = std::time::Instant::now();
                let stop = || cancel.cancelled() || t0.elapsed() >= TAG_BATCH;
                let tags = library::read_tags(&need, &stop);
                let read: std::collections::HashSet<usize> = tags.iter().map(|(i, _)| *i).collect();
                let rest = need.into_iter().filter(|(i, _)| !read.contains(i)).collect();
                Job::Tags { tags, rest, total }
            },
            Landed,
        );
        self.lists.tasks.hold(Some(task));
    }

    pub(crate) fn land_tags(
        &mut self,
        ui: &mut Ui,
        tags: Vec<(usize, Option<library::Tags>)>,
        rest: Vec<(usize, PathBuf)>,
        total: usize,
    ) {
        let list = self.lists.list_version;
        let mut names_changed = false;
        for (i, t) in tags {
            if let Some(s) = self.lists.shown_list.list.song_mut(i) {
                if s.span.is_none() {
                    if let Some(ref nt) = t {
                        if nt.title != s.tags.title || nt.artist != s.tags.artist || nt.album != s.tags.album {
                            names_changed = true;
                        }
                    }
                }
                s.took_tags(t);
            }
        }
        let left = rest.len();
        self.lists.tag_fill = (left > 0).then_some((list, left));
        if left > 0 {
            self.read_tags(ui, Unread::Paths(rest), total);
        }
        // The rows in view take the new words (an edit re-fills them).
        self.lists.shown_list.version += 1;
        if names_changed {
            self.lists.shown_list.content_version += 1;
        }
        // A sorted list keeps its sort as the words come in.
        if let Some((k, d)) = self.lists.shown_list.sorted_by() {
            self.lists.shown_list.resort(k, d);
        }
        if self.lists.sort_waiting.is_some() {
            if left > 0 {
                // Progress: the text changes, the toast stays while reading goes on.
                let msg = ui.t("toast.reading-tags", &[("n", &left.to_string())]);
                self.toast.toast_text.clear();
                self.toast_for(ui, msg, TOAST_INFO);
            } else {
                self.lists.sort_waiting = None;
                self.side_panel.locate = true;
                self.hide_toast();
            }
        }
        self.schedule_save();
    }

    /// Adds what `paths` hold, scanned off the UI thread; a new add calls off one still
    /// scanning.
    pub fn add_paths(&mut self, ui: &mut Ui, paths: Vec<PathBuf>, replace: bool) {
        let origin =
            if paths.len() == 1 && (paths[0].is_dir() || library::is_list(&paths[0]) || library::is_cue(&paths[0])) {
                Some(if paths[0].is_dir() { Origin::Folder(paths[0].clone()) } else { Origin::File(paths[0].clone()) })
            } else {
                None
            };
        let task = ui.spawn_waiting(
            move |cancel| {
                let stop = || cancel.cancelled();
                let (mut songs, mut missing) = (Vec::new(), 0);
                for p in &paths {
                    let (s, m) = library::songs_for(p, &stop);
                    songs.extend(s.into_iter().map(Arc::new));
                    missing += m;
                }
                Job::Added { songs, missing, origin, replace }
            },
            Landed,
        );
        self.lists.adding.clear();
        self.lists.adding.hold(Some(task));
    }

    pub(crate) fn on_added(
        &mut self,
        ui: &mut Ui,
        songs: Vec<Arc<Song>>,
        missing: usize,
        origin: Option<Origin>,
        replace: bool,
    ) {
        if songs.is_empty() {
            self.toast(
                ui,
                if missing > 0 {
                    ui.t("toast.missing-skipped", &[("n", &missing.to_string())])
                } else {
                    ui.t("toast.nothing-playable", &[])
                },
            );
            return;
        }
        if replace {
            // An imported list / rescanned folder becomes (or refreshes) its own playlist.
            let origin = origin.unwrap_or_default();
            let name = origin.name().unwrap_or_else(|| ui.t("list.default", &[]));
            let after = After::Added { missing };
            return self.refresh_list(ui, Refresh { name, origin, songs, after });
        }
        let was_empty = self.lists.shown_list.is_empty();
        self.lists.shown_list.append(songs);
        self.added(ui, missing);
        if was_empty && !self.lists.shown_list.is_empty() && !self.playback.opened {
            // Selected, not played (spec, "Scope and start").
            self.lists.shown_list.set_pos(0);
            let auto = false;
            self.open_current(ui, Duration::ZERO, auto);
        }
    }

    /// The shown list took songs that were added: its rows, its tags, what was left out.
    fn added(&mut self, ui: &mut Ui, missing: usize) {
        self.shown_list_moved();
        self.fill_tags(ui);
        if missing > 0 {
            self.toast(ui, ui.t("toast.missing-skipped", &[("n", &missing.to_string())]));
        }
        self.schedule_save();
    }

    /// A list made from a source (a folder, a list file, a link) takes the source's songs as
    /// they are now: kept as its own playlist, found by its origin. The old list, shown or
    /// read from the store first, gives the sort it was in and a round of shuffle in progress.
    fn refresh_list(&mut self, ui: &mut Ui, r: Refresh) {
        let id = self.lists.store.find(&r.origin).unwrap_or_else(|| self.lists.store.create(&r.name, r.origin.clone()));
        self.save_now();
        if self.lists.shown_list.id == Some(id) {
            let old = self.lists.shown_list.to_list();
            self.refreshed(ui, r, Some(old));
        } else {
            self.read_list(id, ListFor::Refresh(Box::new(r)));
        }
    }

    /// `refresh_list` goes on with the old list (none: there was none).
    fn refreshed(&mut self, ui: &mut Ui, r: Refresh, old: Option<crate::library::store::List>) {
        let Refresh { name, origin, songs, after } = r;
        let Some(id) = self.lists.store.find(&origin) else {
            if matches!(after, After::Imported { .. }) {
                if let Some(b) = &mut self.lists.import {
                    b.failed += 1;
                }
                self.import_landed(ui, None);
            }
            return;
        };
        let mut list = Queue::new_empty(&name);
        list.origin = origin;
        list.sort = old.as_ref().and_then(|l| l.sort);
        let mode = self.lists.shown_list.order_mode;
        let mut staged = Queue { order_mode: mode, ..Default::default() };
        staged.adopt(list, Some(id));
        staged.append(songs);
        staged.carry_round(old.as_ref(), mode);
        let mut l = staged.list;
        l.keep_mode(staged.order_mode);
        l.current = l.order.first().copied().unwrap_or(0);
        match after {
            After::Added { missing } => {
                self.show_list(ui, l, id, Duration::ZERO, true);
                if missing > 0 {
                    self.toast(ui, ui.t("toast.missing-skipped", &[("n", &missing.to_string())]));
                }
                self.schedule_save();
            }
            After::Imported { unavailable } => {
                self.lists.store.rename(id, &name);
                self.show_list(ui, l, id, Duration::ZERO, true);
                if let Some(b) = &mut self.lists.import {
                    b.done += 1;
                    b.skipped += unavailable;
                    b.names.push(name);
                }
                self.import_landed(ui, None);
                self.schedule_save();
            }
        }
    }

    /// Imports the playlist at `url` through the plugin that takes such links: a list of its own
    /// (imported again when the list is rescanned).
    /// A list of the running import landed (or failed): when it was the last, one toast says
    /// what came in.
    pub(crate) fn import_landed(&mut self, ui: &mut Ui, err: Option<String>) {
        let Some(job) = &mut self.lists.import else {
            if let Some(e) = err {
                self.toast_error(ui, ui.t("toast.import-failed", &[("e", &e)]));
            }
            return;
        };
        job.errs.extend(err);
        if job.done + job.failed < job.asked {
            return;
        }
        let Some(ImportJob { done: ok, failed: bad, names, skipped, errs, .. }) = self.lists.import.take() else {
            return;
        };
        let mut msg = match (ok, names.as_slice()) {
            (0, _) => ui.t("toast.import-failed", &[("e", errs.first().map_or("", String::as_str))]),
            (1, [n]) => ui.t("toast.imported-one", &[("name", n)]),
            (k, _) => ui.t("toast.imported-many", &[("n", &k.to_string())]),
        };
        if ok > 0 && bad > 0 {
            msg.push_str(&ui.t("toast.import-some-failed", &[("n", &bad.to_string())]));
        }
        if ok > 0 && skipped > 0 {
            msg.push_str(&ui.t("toast.import-skipped", &[("n", &skipped.to_string())]));
        }
        if ok == 0 || bad > 0 {
            self.toast_error(ui, msg);
        } else {
            self.toast(ui, msg);
        }
    }

    /// Asks a signed-in account for its own playlists; the import dialog opens on the answer.
    pub fn pick_lists(&mut self, ui: &mut Ui, plugin: &str) {
        let (id, acc) = (plugin.to_owned(), self.plugin.accounts.clone());
        let task = ui.spawn_waiting(
            move |_| {
                let lists = crate::plugins::client::user_lists(&acc, &id);
                Job::UserLists { plugin: id, lists }
            },
            Landed,
        );
        self.plugin.account_tasks.hold(Some(task));
    }

    /// Whether a link is already one of the playlists (or on its way in): a link is imported
    /// once, and 重新扫描 brings it up to date.
    pub fn link_known(&self, url: &str) -> bool {
        self.lists.store.find(&Origin::Link(url.to_owned())).is_some() || self.lists.importing.contains(url.trim())
    }

    pub fn import_link(&mut self, ui: &mut Ui, url: String) {
        let Some(plugin) = crate::plugins::client::plugin_for(&self.plugin.registry, &url) else {
            self.toast(ui, ui.t("toast.no-link-plugin", &[]));
            return;
        };
        if let Some(id) = self.lists.store.find(&Origin::Link(url.clone())) {
            // Already a playlist: open it and bring it up to date instead of a second copy.
            self.toast(ui, ui.t("toast.list-known", &[]));
            if self.lists.shown_list.id != Some(id) {
                self.lists.switching = Some(id);
                self.read_list(id, ListFor::Show { id, sync_told: true });
            } else {
                self.sync_link(ui, true);
            }
            return;
        }
        if !self.lists.importing.insert(url.trim().to_owned()) {
            return;
        }
        let job = self.lists.import.get_or_insert_with(Default::default);
        job.asked += 1;
        if job.asked == 1 {
            self.toast(ui, ui.t("toast.importing-online", &[]));
        }
        let acc = self.plugin.accounts.clone();
        let task = ui.spawn_waiting(
            move |_| match crate::plugins::client::fetch(&acc, &plugin, &url) {
                Ok(f) => Job::LinkFetched {
                    url,
                    name: f.name,
                    songs: f.songs.into_iter().map(Arc::new).collect(),
                    unavailable: f.unavailable,
                },
                Err(e) => Job::LinkFailed(url, e),
            },
            Landed,
        );
        self.tasks.hold(Some(task));
    }

    pub(crate) fn on_link(
        &mut self,
        ui: &mut Ui,
        url: String,
        name: String,
        songs: Vec<Arc<Song>>,
        unavailable: usize,
    ) {
        self.lists.importing.remove(url.trim());
        if songs.is_empty() {
            if let Some(b) = &mut self.lists.import {
                b.failed += 1;
            }
            self.import_landed(ui, Some(ui.t("toast.list-empty", &[("name", &name)])));
            return;
        }
        let after = After::Imported { unavailable };
        self.refresh_list(ui, Refresh { name, origin: Origin::Link(url), songs, after });
    }

    /// `rescan` only looks at active songs in `order`, keeps their `list.songs` indices sorted
    /// for `Rescanned`, and uses a set so lookups are O(N+M).
    pub fn rescan(&mut self, ui: &mut Ui, path: PathBuf) {
        let mut known: Vec<(usize, PathBuf, Option<crate::playback::engine::Span>)> = self
            .lists
            .shown_list
            .list
            .order
            .iter()
            .filter_map(|&i| self.lists.shown_list.list.songs.get(i).map(|s| (i, s.path.clone(), s.span)))
            .collect();
        known.sort_by_key(|(i, _, _)| *i);
        known.dedup_by_key(|(i, _, _)| *i);
        let known_set: std::collections::HashSet<(String, Option<Duration>)> =
            known.iter().map(|(_, p, sp)| (p.to_string_lossy().to_lowercase(), sp.map(|s| s.start))).collect();
        // Incremental: a known song is read again only when its file changed after the list was
        // last saved; new files are read as any added song; the rest keep what is known.
        let saved = self.lists.shown_list.id.and_then(|id| self.lists.store.saved_at(id));
        // Every file is looked at here, never on the UI thread: on a network drive each look is a
        // round trip, and a list of thousands froze the app.
        let task = ui.spawn_waiting(
            move |cancel| {
                // A source that does not answer (a network drive offline) changes nothing: its
                // songs are not taken for gone.
                if std::fs::metadata(&path).is_err() {
                    return Job::Rescanned(None);
                }
                let (changed_k, gone_k) = library::changed_since(known.iter().map(|(_, p, _)| p.as_path()), saved);
                let changed: Vec<usize> = changed_k.into_iter().map(|k| known[k].0).collect();
                let gone: Vec<usize> = gone_k.into_iter().map(|k| known[k].0).collect();
                for (_, p, _) in known.iter().filter(|(i, _, _)| changed.binary_search(i).is_ok()) {
                    crate::library::index::invalidate(p);
                }
                let (found, _) = library::songs_for(&path, &|| cancel.cancelled());
                let fresh = found
                    .into_iter()
                    .filter(|s| {
                        !known_set.contains(&(s.path.to_string_lossy().to_lowercase(), s.span.map(|sp| sp.start)))
                    })
                    .map(Arc::new)
                    .collect();
                Job::Rescanned(Some(Rescan { changed, gone, fresh }))
            },
            Landed,
        );
        self.lists.tasks.hold(Some(task));
    }

    pub fn schedule_save(&mut self) {
        self.keeping.changed(crate::app::kept::Kept::Lists);
    }

    pub fn save_now(&mut self) {
        let at = (self.playback.opened && !self.playback.snap.opening).then(|| self.position());
        fn stamp(q: &mut Queue, at: Option<Duration>) {
            if let Some(a) = at {
                q.list.position = a;
            }
            q.current_from_pos();
            q.list.keep_mode(q.order_mode);
        }
        let detached = self.lists.playing_list.is_some();
        if let Some(p) = self.lists.playing_list.as_mut() {
            stamp(p, at);
            if let Some(id) = p.id {
                self.lists.store.save(id, p.list.clone());
                // Restarting resumes the song that played (and shows its list).
                self.lists.store.set_active(Some(id));
            }
        }
        if let Some(id) = self.lists.shown_list.id {
            stamp(&mut self.lists.shown_list, if detached { None } else { at });
            self.lists.store.save(id, self.lists.shown_list.list.clone());
            if !detached {
                self.lists.store.set_active(Some(id));
            }
        }
    }

    /// Saves the active and shown lists directly on the calling thread for emergency saves.
    pub fn save_sync(&mut self) {
        let at = (self.playback.opened && !self.playback.snap.opening).then(|| self.position());
        fn stamp(q: &mut Queue, at: Option<Duration>) {
            if let Some(a) = at {
                q.list.position = a;
            }
            q.current_from_pos();
            q.list.keep_mode(q.order_mode);
        }
        fn update_entry(store: &mut crate::library::store::Store, id: u32, l: &crate::library::store::List) {
            if let Some(e) = store.entries.iter_mut().find(|e| e.id == id) {
                e.count = l.order.len();
                e.name = l.name.clone();
                e.origin = l.origin.clone();
            }
        }
        let detached = self.lists.playing_list.is_some();
        let mut index_dirty = false;
        if let Some(p) = self.lists.playing_list.as_mut() {
            stamp(p, at);
            if let Some(id) = p.id {
                update_entry(&mut self.lists.store, id, &p.list);
                self.lists.store.active = Some(id);
                self.lists.store.write_list_sync(id, &p.list);
                index_dirty = true;
            }
        }
        if let Some(id) = self.lists.shown_list.id {
            stamp(&mut self.lists.shown_list, if detached { None } else { at });
            update_entry(&mut self.lists.store, id, &self.lists.shown_list.list);
            if !detached {
                self.lists.store.active = Some(id);
            }
            self.lists.store.write_list_sync(id, &self.lists.shown_list.list);
            index_dirty = true;
        }
        if index_dirty {
            self.lists.store.write_index_sync();
        }
    }

    /// The shown list changed under its rows (another list, songs added or read again, a new
    /// default one): what was asked of the old one is called off, and the side panel lists it
    /// again, following its current song. The one way every change of the shown list ends.
    pub fn shown_list_moved(&mut self) {
        self.lists.moved();
        self.side_panel.list_changed();
    }

    /// 新建播放列表: shown empty; the song that plays goes on playing.
    pub fn show_new_list(&mut self, ui: &mut Ui, id: u32) {
        self.lists.switching = None;
        self.show_list(ui, Queue::new_empty(&ui.t("list.new", &[])), id, Duration::ZERO, false);
    }

    /// Shows playlist `id`. The song that plays goes on playing (from its own list); back on
    /// the list it plays from, the page shows it again as it is.
    pub fn switch_list(&mut self, ui: &mut Ui, id: u32) {
        if self.lists.shown_list.id == Some(id) {
            self.lists.switching = None;
            return;
        }
        if self.lists.playing_list.as_ref().is_some_and(|p| p.id == Some(id)) {
            self.lists.switching = None;
            self.save_now();
            let Some(back) = self.lists.playing_list.take() else { return };
            let version = self.lists.shown_list.version.max(back.version);
            self.lists.shown_list = back;
            self.lists.shown_list.version = version + 1;
            self.lists.store.set_active(Some(id));
            self.shown_list_moved();
            self.fill_tags(ui);
            return;
        }
        if self.lists.store.entry(id).is_none() {
            self.lists.switching = None;
            return;
        }
        // Shown once the store has read it (`list_read`); the last list asked for wins.
        self.lists.switching = Some(id);
        self.read_list(id, ListFor::Show { id, sync_told: false });
    }

    /// A list made from a link is read again from its service the first time it is opened in a
    /// session (quietly), and on 重新扫描 (told): songs added there join, songs removed leave, the
    /// playing one stays where it plays.
    pub fn sync_link(&mut self, ui: &mut Ui, told: bool) {
        let (Some(id), Origin::Link(url)) = (self.lists.shown_list.id, self.lists.shown_list.list.origin.clone())
        else {
            return;
        };
        if !told && !self.lists.synced.insert(id) {
            return;
        }
        self.fetch_link(ui, id, url, told, false);
    }

    pub(crate) fn fetch_link(&mut self, ui: &mut Ui, id: u32, url: String, told: bool, retried: bool) {
        let Some(plugin) = crate::plugins::client::plugin_for(&self.plugin.registry, &url) else { return };
        let (version, acc) = (self.lists.shown_list.version, self.plugin.accounts.clone());
        // Kept by the app: the answer is checked against the list shown when it lands.
        let task = ui.spawn_waiting(
            move |_| match crate::plugins::client::fetch(&acc, &plugin, &url) {
                Ok(f) => Job::LinkSynced { id, version, retried, songs: f.songs, unavailable: f.unavailable, told },
                Err(_) if told => Job::LinkFailed(String::new(), novaui::i18n::t("err.list-read", &[])),
                // A quiet sync that failed changes nothing (no songs: nothing is laid over).
                Err(_) => Job::LinkSynced { id, version, retried, songs: Vec::new(), unavailable: 0, told },
            },
            Landed,
        );
        self.tasks.hold(Some(task));
    }

    /// Lays a link's fresh songs over the open list: the service's order, the words already
    /// known kept, the playing song kept (and where it plays).
    pub(crate) fn on_link_synced(
        &mut self,
        ui: &mut Ui,
        id: u32,
        (version, retried): (u64, bool),
        songs: Vec<Song>,
        unavailable: usize,
        told: bool,
    ) {
        if self.lists.shown_list.id != Some(id) || songs.is_empty() {
            return;
        }
        // The list changed while the service was read (a move, a removal, a sort): laying the
        // old answer over it would undo that. Ask again, once, against the list as it is now;
        // still moving, it waits for the next open or 重新扫描.
        if self.lists.shown_list.version != version {
            if let (false, Origin::Link(url)) = (retried, self.lists.shown_list.list.origin.clone()) {
                self.fetch_link(ui, id, url, told, true);
            }
            return;
        }
        let old = self.lists.shown_list.list.songs.clone();
        let cur = self.lists.shown_list.current().map(|s| s.path.clone());
        let mut old_by_path: std::collections::HashMap<&std::path::Path, usize> =
            std::collections::HashMap::with_capacity(old.len());
        for (i, s) in old.iter().enumerate() {
            old_by_path.entry(s.path.as_path()).or_insert(i);
        }
        let mut fresh: Vec<std::sync::Arc<Song>> = songs
            .into_iter()
            .map(|s| match old_by_path.get(s.path.as_path()) {
                Some(&i) => old[i].clone(),
                None => std::sync::Arc::new(s),
            })
            .collect();
        let same = fresh.len() == old.len() && fresh.iter().zip(old.iter()).all(|(a, b)| a.path == b.path);
        if same {
            if told {
                self.toast(ui, ui.t("toast.list-current", &[]));
            }
            return;
        }
        let keep_cur = cur.as_ref().and_then(|c| {
            if fresh.iter().any(|s| &s.path == c) {
                None
            } else {
                old_by_path.get(c.as_path()).copied()
            }
        });
        if let Some(i) = keep_cur {
            fresh.insert(0, old[i].clone());
        }
        let (added, removed) = {
            let fresh_paths: std::collections::HashSet<&std::path::Path> =
                fresh.iter().map(|s| s.path.as_path()).collect();
            let added = fresh.iter().filter(|s| !old_by_path.contains_key(s.path.as_path())).count();
            let removed = old.iter().filter(|o| !fresh_paths.contains(o.path.as_path())).count();
            (added, removed)
        };
        let mut list = self.lists.shown_list.list.clone();
        let current = cur.as_ref().and_then(|c| fresh.iter().position(|s| &s.path == c)).unwrap_or(0);
        list.songs = std::sync::Arc::new(fresh);
        list.order = Vec::new();
        list.own = Vec::new();
        list.current = current;
        let old_list = self.lists.shown_list.to_list();
        let mode = self.lists.shown_list.order_mode;
        list.shuffled = false;
        self.lists.shown_list.adopt(list, Some(id));
        self.lists.shown_list.carry_round(Some(&old_list), mode);
        self.shown_list_moved();
        self.schedule_save();
        let mut note = Vec::new();
        if added > 0 {
            note.push(ui.t("sync.added", &[("n", &added.to_string())]));
        }
        if removed > 0 {
            note.push(ui.t("sync.removed", &[("n", &removed.to_string())]));
        }
        if unavailable > 0 && told {
            note.push(ui.t("sync.unavailable", &[("n", &unavailable.to_string())]));
        }
        if !note.is_empty() {
            self.toast(
                ui,
                ui.t(
                    "toast.synced",
                    &[(
                        "note",
                        &note.into_iter().reduce(|a, b| ui.t("list.join", &[("a", &a), ("b", &b)])).unwrap_or_default(),
                    )],
                ),
            );
        }
    }

    /// The playlists folder was edited outside this process: its index and the open list are
    /// read again on the store's thread (the open list only while it has no unsaved change of
    /// its own).
    pub(crate) fn on_store_changed(&mut self, _ui: &mut Ui, files: Vec<PathBuf>) {
        if files.iter().any(|f| self.lists.store.is_index(f)) {
            let inbox = self.inbox.clone();
            self.lists.store.read_index(move |entries| {
                if let Some(entries) = entries {
                    inbox.send(Job::IndexRead(entries));
                }
            });
        }
        if let Some(id) =
            self.lists.shown_list.id.filter(|id| files.iter().any(|f| self.lists.store.id_of(f) == Some(*id)))
        {
            self.read_list(id, ListFor::Reload(id));
        }
    }

    /// The index as read again (an outside edit).
    pub(crate) fn index_read(&mut self, entries: Vec<crate::library::store::Entry>) {
        self.lists.store.set_entries(entries);
        if self.lists.shown_list.id.is_some_and(|id| self.lists.store.entry(id).is_none()) {
            // The open list was removed elsewhere: it stays open, and is saved back.
            let name = self.lists.shown_list.list.name.clone();
            let origin = self.lists.shown_list.list.origin.clone();
            let nid = self.lists.store.create(&name, origin);
            self.lists.shown_list.id = Some(nid);
            self.schedule_save();
        }
    }

    /// The open list as read again (an outside edit): taken unless it changed here meanwhile.
    fn reloaded(&mut self, ui: &mut Ui, id: u32, list: Option<crate::library::store::List>) {
        if self.lists.shown_list.id != Some(id) || self.keeping.pending(crate::app::kept::Kept::Lists) {
            return;
        }
        let Some(mut list) = list else { return };
        list.keep_current(self.lists.shown_list.current());
        self.lists.shown_list.adopt(list, Some(id));
        self.shown_list_moved();
        self.fill_tags(ui);
        self.toast(ui, ui.t("toast.list-reloaded", &[]));
    }
}

/// What follows a confirmed remote `playlist.add` or `playlist.remove` call.
pub enum RemoteEditThen {
    /// Remove matching `paths` from `list_id` (skipping the current song).
    Remove { list_id: u32, paths: Vec<PathBuf>, clear_selection: bool, toast_count: bool },
    /// Add `songs` to `target_id`; if moving, remove from `move_from` afterward (syncing if online).
    Add { target_id: u32, songs: Vec<Song>, move_from: Option<MoveFrom>, toast: PutToast },
    /// Remote removal from `source_id` succeeded; now add to `target` (creating a new list when
    /// `None`) and drop `paths` locally from `source_id`.
    MoveOut {
        source_id: u32,
        target: Option<u32>,
        songs: Vec<Song>,
        paths: Vec<PathBuf>,
        clear_selection: bool,
        toast: PutToast,
    },
}

pub struct MoveFrom {
    pub source_id: Option<u32>,
    pub paths: Vec<PathBuf>,
    pub clear_selection: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum PutToast {
    One { mv: bool },
    Many { mv: bool },
    OnlineSong,
}

/// What a list read from the store is for (`Player::list_read`).
pub enum ListFor {
    /// The list kept active, at the start.
    Restore(u32),
    /// A playlist switched to.
    Show { id: u32, sync_told: bool },
    /// A list refreshed from its source (`refresh_list`).
    Refresh(Box<Refresh>),
    /// The open list edited outside this process.
    Reload(u32),
}

/// A list made from a source, taking the source's songs (`refresh_list`).
pub struct Refresh {
    name: String,
    origin: Origin,
    songs: Vec<Arc<Song>>,
    after: After,
}

/// What a refresh was for.
enum After {
    /// Added paths (a folder, a list file): `missing` of them left out.
    Added { missing: usize },
    /// A link imported: `unavailable` of its songs left out.
    Imported { unavailable: usize },
}

/// `Player` state owned by this area.
pub struct Lists {
    pub store: crate::library::store::Store,
    /// The list the queue page shows (and edits act on).
    pub shown_list: Queue,
    /// The list the loaded song plays from, while the page shows another (a playlist switched
    /// to while a song played). None: the shown list is the one that plays.
    pub playing_list: Option<Queue>,
    /// The open song's list-edit version it belongs to (row tag reads).
    pub list_version: u64,
    /// The `list_version` whose albums the library index was asked to read ahead (`index::warm`).
    pub warmed: u64,
    /// A sort asked for while tags were still being read: it lands when they are in.
    pub sort_waiting: Option<(crate::library::queue::Sort, bool)>,
    /// The list whose tags are being read, and how many are left (the sort waits on them).
    pub tag_fill: Option<(u64, usize)>,
    /// The shown list's requests (its tags, a rescan, its thumbnails): the list moving on
    /// (`moved`) drops them.
    pub tasks: crate::app::Tasks,
    /// The playlist asked for (`switch_list`), while the store reads it.
    pub switching: Option<u32>,
    /// An add being scanned: a new add calls it off.
    pub adding: crate::app::Tasks,
    /// Lists made from links already read again from their service this session.
    pub synced: std::collections::HashSet<u32>,
    /// The links of one press of 导入 / one link being imported (the first toast says it
    /// started, the last that it is done).
    pub import: Option<ImportJob>,
    /// Links being imported now (a second press of 导入 waits for the first).
    pub importing: std::collections::HashSet<String>,
}

impl Lists {
    /// The list the loaded song plays from: the detached playing list, else the shown one.
    pub fn playing(&self) -> &Queue {
        self.playing_list.as_ref().unwrap_or(&self.shown_list)
    }

    /// `playing`, to change.
    pub fn playing_mut(&mut self) -> &mut Queue {
        match self.playing_list.as_mut() {
            Some(p) => p,
            None => &mut self.shown_list,
        }
    }

    /// With no list left: a new empty one named as the default, kept active and shown. Its id.
    pub fn show_default(&mut self, ui: &Ui) -> u32 {
        let name = ui.t("list.default", &[]);
        let id = self.store.create(&name, crate::library::store::Origin::Made);
        self.store.set_active(Some(id));
        self.shown_list.adopt(Queue::new_empty(&name), Some(id));
        id
    }

    /// The shown list changed under its rows (another list, songs added, removed or read
    /// again): what was asked of the old one is called off, and what lands is asked again.
    pub fn moved(&mut self) {
        self.list_version += 1;
        self.tasks.clear();
    }
}

/// One import of links: how many were asked, how many came in and failed, and what the last
/// toast says of them.
#[derive(Default)]
pub struct ImportJob {
    pub asked: usize,
    pub done: usize,
    pub failed: usize,
    /// The lists that came in.
    pub names: Vec<String>,
    /// Their songs that cannot play now (left out).
    pub skipped: usize,
    pub errs: Vec<String>,
}
