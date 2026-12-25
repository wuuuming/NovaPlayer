//! Side panel: queue rows, thumbs, autoscroll, drag and rails.
use super::*;
use crate::sync::Locked;

/// A row not chosen while multi-select is on.
const DIMMED: f32 = 0.45;

impl SidePanel {
    // ---- queue ----------------------------------------------------------------------------

    /// The play positions the rows show. Typed words are looked for on a worker (a long list
    /// takes longer than a turn): until the ranking lands the rows shown stay.
    pub(super) fn positions(&mut self, ui: &mut Ui, q: &Queue) -> &std::rc::Rc<Vec<usize>> {
        let key: Listed = (q.version, q.order_version, self.narrow.clone());
        if self.queue.positions_key == key || self.queue.searching.as_ref().is_some_and(|s| s.0 == key) {
            return &self.queue.positions;
        }
        self.queue.searching = None;
        let task = match &self.narrow {
            Some(n) if n.ranked() => {
                if self.queue.signatures.as_ref().is_none_or(|s| s.0 != q.content_version) {
                    self.queue.signatures = Some((q.content_version, Default::default()));
                }
                let signed = self.queue.signatures.as_ref().map(|s| s.1.clone()).unwrap_or_default();
                // Typed on from the search shown (the same list, order and narrowing): only what
                // it found can be found.
                let shown = self.queue.positions_key.2.as_ref().filter(|s| {
                    (self.queue.positions_key.0, self.queue.positions_key.1) == (q.version, q.order_version)
                        && s.ranked()
                        && (&s.artist, &s.album) == (&n.artist, &n.album)
                        && crate::app::query::Query::new(&n.text).narrows(&crate::app::query::Query::new(&s.text))
                });
                let within = shown.map(|_| self.queue.positions.to_vec());
                let (songs, order, n, of) = (q.list.songs.clone(), q.list.order.clone(), n.clone(), key.clone());
                ui.spawn(
                    novaui::Priority::Visible,
                    move |cancel| {
                        let stop = || cancel.cancelled();
                        let signed = signed.get_or_init(|| library::queue::signatures(&songs));
                        let (text, artist, album) = (&n.text, n.artist.as_deref(), n.album.as_deref());
                        let within = within.as_deref();
                        library::queue::filter(&songs, Some(signed), &order, within, text, artist, album, &stop)
                    },
                    move |positions| crate::app::Landed(crate::app::Job::Found(Found { of, positions })),
                )
            }
            _ => None,
        };
        match task {
            Some(task) => self.queue.searching = Some((key, task)),
            // Nothing typed (the whole list, an artist, an album): an exact look, here. A search
            // no worker took runs here too.
            None => {
                if !self.narrow.as_ref().is_some_and(Narrow::ranked) {
                    // The search is over: its signatures go.
                    self.queue.signatures = None;
                }
                self.queue.positions = std::rc::Rc::new(match &self.narrow {
                    None => (0..q.len()).collect(),
                    Some(n) => q.filter(&n.text, n.artist.as_deref(), n.album.as_deref()),
                });
                self.queue.positions_key = key;
            }
        }
        &self.queue.positions
    }

    /// A search landed: its ranking is shown if it is still the one asked for.
    pub fn found(&mut self, found: Found) {
        if self.queue.searching.as_ref().is_some_and(|s| s.0 == found.of) {
            self.queue.searching = None;
            self.queue.positions = std::rc::Rc::new(found.positions);
            self.queue.positions_key = found.of;
        }
    }

    /// Every live row is written again (another list, or its songs changed under it).
    fn refill_rows(&mut self) {
        for r in self.queue.rows.values_mut() {
            r.idx = usize::MAX;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sync(
        &mut self,
        ui: &mut Ui,
        doc: &mut Doc,
        q: &Queue,
        list_version: u64,
        store: &Store,
        inbox: &crate::app::JobSender,
        assets: &novaui::Queue,
        force: bool,
    ) {
        self.sync_inner(ui, doc, q, list_version, store, inbox, assets, force, false);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sync_laid_out(
        &mut self,
        ui: &mut Ui,
        doc: &mut Doc,
        q: &Queue,
        list_version: u64,
        store: &Store,
        inbox: &crate::app::JobSender,
        assets: &novaui::Queue,
        force: bool,
    ) {
        self.sync_inner(ui, doc, q, list_version, store, inbox, assets, force, true);
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_inner(
        &mut self,
        ui: &mut Ui,
        doc: &mut Doc,
        q: &Queue,
        list_version: u64,
        store: &Store,
        inbox: &crate::app::JobSender,
        assets: &novaui::Queue,
        force: bool,
        laid_out: bool,
    ) {
        let ids = self.ensure_ids(ui, doc);
        let binds = self.ensure_binds(doc);
        let rh = self.row_h();
        let show_queue = self.shown.shows(Page::Queue);
        // Heading and caption.
        let name = q.id.and_then(|id| store.entry(id)).map(|e| e.name.clone()).unwrap_or_else(|| q.list.name.clone());
        doc.set_id(ui, binds.list_name, if name.is_empty() { ui.t("list.default", &[]) } else { name });
        if show_queue {
            let n_pos = self.positions(ui, q).len();
            // Of the rows shown: a search's count changes when its ranking lands.
            let caption = match &self.queue.positions_key.2 {
                None if q.is_empty() => String::new(),
                None if !self.shows_playing => ui.t("queue.count", &[("n", &q.len().to_string())]),
                None => ui.t("queue.at", &[("at", &(q.pos + 1).to_string()), ("n", &q.len().to_string())]),
                Some(n) if n.is_search() => ui.t("queue.found", &[("n", &n_pos.to_string())]),
                Some(n) => match (&n.artist, &n.album) {
                    (Some(a), _) => ui.t("queue.of", &[("of", a), ("n", &n_pos.to_string())]),
                    (_, Some(a)) => ui.t("queue.of", &[("of", a), ("n", &n_pos.to_string())]),
                    _ => ui.t("songs.n", &[("n", &n_pos.to_string())]),
                },
            };
            doc.set_id(ui, binds.queue_caption, caption);
        }
        let empty = ids.q_empty;
        let list = ids.q_list;
        ui.tree.set_layout(empty, |l| l.display = if q.is_empty() { Display::Flex } else { Display::None });
        ui.tree.set_layout(list, |l| l.display = if q.is_empty() { Display::None } else { Display::Flex });
        // Another list (or the list read again): the choice was of its songs.
        if self.queue.version != list_version {
            self.select_none();
        }
        let selecting = self.selecting();
        ui.tree.set_lit(ids.q_select, selecting);
        if self.queue.version != list_version || force {
            if self.drag.is_some() {
                ui.cancel_drag();
                self.end_drag();
            }
            self.invalidate_rows();
            self.queue.version = list_version;
            self.queue.scroller.jump(0.0);
            self.queue.target = 0.0;
            self.follow_current = true;
            // The list the player last ran with, put at the row it stood at once it is laid
            // out (`restore`, below); the playing song is not followed into view over it.
            // Only the first list shown: another before it is laid out drops the kept row.
            if self.shell.restore_top.is_some() && !q.is_empty() {
                if self.shell.restore_for.is_none() {
                    self.shell.restore_for = Some(list_version);
                    self.follow_current = false;
                    self.queue.last_pos = q.pos;
                } else {
                    self.shell.restore_top = None;
                }
            }
        }
        if self.queue.listed_version != q.version {
            self.queue.listed_version = q.version;
            // Rows are re-filled (order or content changed).
            self.refill_rows();
        }
        if !show_queue {
            self.thumbs.wanted.locked().2.clear();
            return;
        }
        let (_, lh) = ui.tree.size(list);
        let positions = self.positions(ui, q).clone();
        let reach = (positions.len() as f32 * rh - lh).max(0.0);
        // A resize is not a scroll: the row at the top stays the row at the top. The pitch
        // scales with the window (the layout's text_scale), so the offset is carried in rows; the reach
        // clamp is applied to what is shown only, so a shrink and a grow back return the list to
        // where it was. During it the list does not ease: it stands.
        let resized = (self.queue.last_rh > 0.0 && (rh - self.queue.last_rh).abs() > 1e-4)
            || (self.queue.last_lh > 0.0 && (lh - self.queue.last_lh).abs() > 0.5);
        if self.queue.last_rh > 0.0 && (rh - self.queue.last_rh).abs() > 1e-4 {
            let k = rh / self.queue.last_rh;
            self.queue.scroller.jump(self.scroll_pos() * k);
            self.queue.target *= k;
        }
        self.queue.last_rh = rh;
        self.queue.last_lh = lh;
        if lh > 0.0 && self.shell.restore_for == Some(list_version) {
            if let Some(top) = self.shell.restore_top.take() {
                let y = top * rh;
                self.queue.target = y;
                self.queue.scroller.jump(y);
            }
        }
        // A hand on the rail has the list: it stands where the rail holds it.
        if self.queue.scroller.rail_step(ui.now(), (0.0, reach)) {
            self.took_scroll(ui.now());
            self.follow_current = false;
            self.queue.last_pos = q.pos;
        }
        // Follow the playing song: into view when opened / the song changed; the locate button
        // eases it to the same place even when it is in view already.
        let locate = std::mem::take(&mut self.locate);
        if (self.follow_current || locate || self.queue.last_pos != q.pos) && lh > 0.0 {
            // Ranked rows are not in play order: the playing song is looked for, not bisected.
            if let Some(place) = positions.iter().position(|&p| p == q.pos) {
                let top = place as f32 * rh;
                let shown_t = self.queue.target.clamp(0.0, reach);
                let t = if locate || top < shown_t || top + rh > shown_t + lh {
                    (top - lh * 0.3).clamp(0.0, reach)
                } else {
                    self.queue.target
                };
                // The asked offset may lie past this list's reach (kept from a longer list or a
                // larger window): the list is put where it is shown, never past its end, or a
                // click on a row in view would sweep every row in from far away.
                if self.follow_current {
                    self.queue.scroller.jump(t.min(reach));
                }
                self.queue.target = t;
            }
            self.follow_current = false;
            self.queue.last_pos = q.pos;
        }
        // The wanted offset stays as asked; what is shown is held inside the list's reach.
        self.queue.target = self.queue.target.max(0.0);
        let mut goal = self.queue.target.min(reach);
        // A new search or narrowing: the list is a different list, not a scroll of the old one.
        // The narrowing the rows show (a search's lands a little after it is typed).
        let shown = self.queue.positions_key.2.clone();
        if self.queue.listed_narrow.as_ref() != Some(&shown) {
            if self.queue.listed_narrow.is_some() {
                self.queue.target = goal;
                self.queue.scroller.jump(goal);

                let searching = shown.as_ref().is_some_and(|n| n.ranked() && n.is_search());

                ui.tree.stop(list, Prop::Y);
                ui.tree.set_prop(list, Prop::Y, if searching { RISE_DIST * self.scale.text } else { 0.0 });

                if searching {
                    ui.tree.animate(list, Prop::Y, 0.0, TURN_SECS, SHIFT_EASE, ui.now());
                }

                self.clock.frame();
            }
            self.queue.listed_narrow = Some(shown);
        }
        let now = ui.now();
        self.shell.last_tick = now;
        self.due_thumb_retries(now);
        if self.drag_tick(now) {
            goal = self.queue.target.min(reach);
            self.clock.frame();
        }
        let cur_scroll = self.queue.scroller.at(now);
        let easing = if self.autoscrolling() {
            self.autoscroll_tick(ui, doc, reach);
            false
        } else if resized && self.queue.scroller.done(now) {
            // No motion is started by the window's size: the list stands at the same rows.
            self.queue.scroller.jump(goal);
            false
        } else if (cur_scroll - goal).abs() > 0.5 {
            // The scroll every list has (`Glide`, WinUI's offset change): a new end is taken on
            // from where the glide is now, at the speed it moves (quick notches, one motion; the
            // frame of the notch moves too).
            if (self.queue.scroller.target() - goal).abs() > 0.5 || self.queue.scroller.done(now) {
                self.queue.scroller.to(ui, list, goal);
            }
            let moving = !self.queue.scroller.done(now);
            if !moving {
                self.queue.scroller.jump(goal);
            }
            self.clock.frame();
            moving
        } else {
            self.queue.scroller.jump(goal);
            false
        };
        // Kept (`kept_top`): where the whole list stands once it rests, not a search's rows.
        if self.narrow.is_none() && !easing && !q.is_empty() && rh > 0.0 {
            self.shell.kept_top = ((goal / rh) * 100.0).round() / 100.0;
        }
        // The rows in view (+1 either side), on the framework's virtual list: rows leaving are
        // parked and come back for places entering; a carried row stays live wherever it is,
        // and the rows it passes give way.
        let list_el = list;
        let mut vl = self.queue.list.take().unwrap_or_else(|| novaui::widgets::VirtualList::new(list_el, rh));
        vl.pitch = rh;
        vl.lead = 2.0 * self.scale.text;
        vl.offset = self.queue.scroller.at(now);
        match self.drag {
            Some((from, y, _)) => vl.carry(from, y),
            None if vl.carried().is_some() => vl.end_carry(),
            None => {}
        }
        let (els, row_gen) = (&mut self.queue.rows, &mut self.queue.row_gen);
        let make = |ui: &mut Ui| {
            *row_gen += 1;
            let prefix = format!("qr{row_gen}");
            let args = [Val::Str(String::new()), Val::Str(String::new())];
            let made = doc.instantiate(ui, list_el, None, "QueueRow", &args, &prefix);
            let g = |n: &str| doc.id(&format!("{prefix}.{n}"));
            let r = RowEl {
                root: g("row"),
                name: g("name"),
                artist: g("artist"),
                sep: g("sep"),
                album: g("album"),
                len: g("len"),
                remove: g("remove"),
                grip: g("grip"),
                check: g("check"),
                thumb: g("thumb"),
                rule: g("rule"),
                idx: usize::MAX,
                gen: 0,
            };
            if made.is_ok() {
                for (id, a) in [
                    (r.root, "row"),
                    (r.artist, "row-artist"),
                    (r.album, "row-album"),
                    (r.remove, "row-remove"),
                    (r.grip, "row-grip"),
                ] {
                    ui.tree.set_action(id, Some(a));
                }
            }
            let root = r.root;
            els.insert(root, r);
            root
        };
        if laid_out {
            vl.sync_laid_out(ui, positions.len(), make, |_, _, _| {});
        } else {
            vl.sync(ui, positions.len(), make, |_, _, _| {});
        }
        if vl.moving(ui.now()) {
            self.clock.frame();
        }
        let fg = self.queue.rows_frame_gen.wrapping_add(1).max(1);
        self.queue.rows_frame_gen = fg;
        // Mark live rows by generation and refresh the wanted set in place without allocating.
        {
            let mut w = self.thumbs.wanted.locked();
            w.0 = list_version;
            w.1 = self.thumbs.row_version;
            w.2.clear();
            for (place, root) in vl.rows() {
                if let Some(r) = self.queue.rows.get_mut(&root) {
                    r.gen = fg;
                }
                if let Some(&idx) = positions.get(place).and_then(|&p| q.list.order.get(p)) {
                    w.2.insert(idx);
                }
            }
        }
        // A parked row shows nothing: the next place it serves is written whole, and a song's
        // news (`row_tags`, `forget_thumb`) finds only the row in view.
        for r in self.queue.rows.values_mut() {
            if r.gen != fg {
                r.idx = usize::MAX;
            }
        }
        let ranked = self.queue.positions_key.2.as_ref().is_some_and(Narrow::ranked);
        for (place, root) in vl.rows() {
            let pos = positions[place];
            let Some(&idx) = q.list.order.get(pos) else { continue };
            let song = &q.list.songs[idx];
            self.share_album_picture(song, idx);
            if let Some((_, stamp)) = self.thumbs.thumbs.get_mut(&idx) {
                self.thumbs.thumb_tick = self.thumbs.thumb_tick.wrapping_add(1);
                *stamp = self.thumbs.thumb_tick;
            }
            let Some(r) = self.queue.rows.get_mut(&root) else { continue };
            let playing = self.shows_playing && pos == q.pos;
            let dragged = self.drag.map(|d| d.0) == Some(place);
            let name = r.name;
            for &id in &[r.root, r.artist, r.album, r.remove, r.grip] {
                ui.tree.set_tag(id, place as u64);
            }
            // Multi-select: the row is one target (its links and buttons off), a press swept
            // across rows chooses them; a chosen row is marked and whole, the rest dimmed.
            let chosen = match &self.queue.interact {
                QueueInteract::Select(s) => Some(s.has(idx)),
                _ => None,
            };
            ui.tree.set_layout(r.grip, |l| l.display = if ranked || selecting { Display::None } else { Display::Flex });
            ui.tree
                .set_layout(r.check, |l| l.display = if chosen == Some(true) { Display::Flex } else { Display::None });
            ui.tree.set_listen(r.root, novaui::Listen::Drag, selecting);
            for (id, a) in [(r.artist, "row-artist"), (r.album, "row-album")] {
                ui.tree.set_action(id, (!selecting).then_some(a));
                ui.tree.set_visual(id, |v| v.hit = !selecting);
            }
            ui.tree.set_opacity(root, if chosen == Some(false) { DIMMED } else { 1.0 });
            if r.idx != idx {
                r.idx = idx;
                ui.tree.set_text(name, song.title());
                let artist = song.tags.artist.clone().filter(|a| !a.is_empty());
                let album = song.tags.album.clone().filter(|a| !a.is_empty());
                ui.tree.set_text(r.artist, artist.as_deref().unwrap_or(""));
                ui.tree.set_text(r.album, album.as_deref().unwrap_or(""));
                for (id, on) in [
                    (r.artist, artist.is_some()),
                    (r.album, album.is_some()),
                    (r.sep, artist.is_some() && album.is_some()),
                ] {
                    ui.tree.set_layout(id, |l| l.display = if on { Display::Flex } else { Display::None });
                }
                ui.tree.set_text(r.len, &song.tags.duration.map(library::clock).unwrap_or_default());
                let thumb = self.thumbs.thumbs.get(&idx).map(|(img, _)| img.clone());
                ui.tree.set_content(
                    r.thumb,
                    match thumb {
                        Some(t) => {
                            Content::Image(ImageContent { image: t, opacity: 1.0, fit_square: true, hdr: false })
                        }
                        None => Content::Icon(IconContent {
                            icon: Icon::MusicNote1,
                            size: 20.0 * self.scale.text,
                            cut: None,
                            named: true,
                        }),
                    },
                );
                ui.tree.set_visual(r.thumb, |v| v.fg = argb(0x87FFFFFF));
            }
            // Playing / hover state. The title's size is the sheet's; its weight says
            // which one plays.
            if let Content::Text(t) = &ui.tree.el(name).content() {
                let weight = if playing { 700 } else { 400 };
                if t.weight != weight || t.text != song.title() {
                    let st = TextContent { text: song.title().to_string(), weight, ..t.clone() };
                    ui.tree.set_content(name, Content::Text(st));
                }
            }
            ui.tree.set_lit(root, playing || dragged);
            ui.tree.set_visual(root, |v| {
                v.shadow = if dragged { Some(Shadow { sigma: 12.0, dy: 8.0, color: argb(0x47000000) }) } else { None };
            });
            let hovered = ui.tree.el(root).hovered();
            // The list's current song neither moves nor goes, playing or not (`Queue::remove`).
            let show_remove = hovered && pos != q.pos && self.drag.is_none() && !selecting;
            ui.tree.set_layout(r.remove, |l| l.display = if show_remove { Display::Flex } else { Display::None });
            ui.tree.set_layout(r.len, |l| l.display = if show_remove { Display::None } else { Display::Flex });
            ui.tree.set_visible(r.rule, !dragged);
            // Tags / thumbnail wanted for rows in view.
            let needs_tags = song.unread();
            let needs_thumb = !self.thumbs.thumbs.contains_key(&idx)
                && !self.thumbs.no_thumb.contains(&idx)
                && self.claim_album_picture(song, idx);
            if (needs_tags || needs_thumb) && self.thumbs.requested.insert(idx) {
                let (path, list, inbox) = (song.path.clone(), list_version, inbox.clone());
                // Its words read already: its album's picture can stand for its own (`index`).
                let album = if needs_tags { None } else { song.tags.album.clone() };
                let wanted = self.thumbs.wanted.clone();
                let version = self.thumbs.row_version;
                let admitted = assets.try_background(move || {
                    let wanted_now = || {
                        let w = wanted.locked();
                        w.0 == list && w.1 == version && w.2.contains(&idx)
                    };
                    if !wanted_now() {
                        #[cfg(any(test, feature = "test-support"))]
                        crate::library::index::skipped();
                        inbox.send(Job::RowSkipped { list, idx, version });
                    } else {
                        let (tags, thumb) = crate::library::index::row_for(&path, album.as_deref(), needs_tags);
                        if wanted_now() {
                            inbox.send(Job::RowTags {
                                list,
                                idx,
                                version,
                                tags: if needs_tags { tags } else { None },
                                thumb,
                            });
                        } else {
                            // Retain the useful local result, not an offscreen GPU upload.
                            #[cfg(any(test, feature = "test-support"))]
                            crate::library::index::skipped();
                            inbox.send(Job::RowSkipped { list, idx, version });
                        }
                    }
                });
                if !admitted {
                    self.thumbs.requested.remove(&idx);
                }
            }
        }
        // Dragged row on top.
        if let Some(r) = self.drag.and_then(|(from, ..)| vl.row(from)) {
            let kids = ui.tree.children(list);
            if kids.last() != Some(&r) {
                ui.tree.reorder(r, kids.len());
            }
        }
        self.queue.list = Some(vl);
    }

    pub fn row_version(&self) -> u64 {
        self.thumbs.row_version
    }
    pub fn row_skipped(&mut self, idx: usize) {
        self.thumbs.requested.remove(&idx);
        // Rows of its album in view were waiting for its picture (`claim_album_picture`): one
        // of them asks now.
    }
    /// A song's picture became known after its row asked (an online song's face landed when it
    /// played, its row having asked first and come back empty): the row asks again, now from
    /// the cache. Before, the row kept its note until the list was switched away and back.
    pub fn forget_thumb(&mut self, idx: usize) {
        if self.thumbs.no_thumb.remove(&idx) || !self.thumbs.thumbs.contains_key(&idx) {
            self.thumbs.requested.remove(&idx);
            self.row_changed(idx);
        }
    }

    /// An online row came back without a picture and without a kept face: the fetch failed, not
    /// the song's lack of a cover. It asks again in a few seconds (three tries, 3 / 9 / 27 s).
    pub fn retry_thumb(&mut self, now: f64, idx: usize) {
        let tries = self.thumbs.thumb_retry.get(&idx).map_or(0, |t| t.1);
        if tries >= 3 {
            return;
        }
        let at = now + 3f64.powi(tries as i32 + 1);
        self.thumbs.thumb_retry.insert(idx, (at, tries + 1));
        self.clock.at(at);
    }

    /// Due retries go back to asking (from `sync`).
    pub(super) fn due_thumb_retries(&mut self, now: f64) {
        let due: Vec<usize> = self.thumbs.thumb_retry.iter().filter(|(_, (t, _))| *t <= now).map(|(i, _)| *i).collect();
        for i in due {
            if let Some(e) = self.thumbs.thumb_retry.get_mut(&i) {
                e.0 = f64::INFINITY;
            }
            self.forget_thumb(i);
        }
    }

    /// Every row asks again (its thumbnail too).
    pub fn invalidate_rows(&mut self) {
        self.thumbs.row_version = self.thumbs.row_version.wrapping_add(1);
        self.thumbs.wanted.locked().2.clear();
        self.thumbs.requested.clear();
        self.thumbs.no_thumb.clear();
        self.thumbs.thumb_retry.clear();
        self.thumbs.thumbs.clear();
        self.thumbs.albums.clear();
        self.refill_rows();
    }

    /// A row with no picture yet whose album has one shows it (`albums`): rewritten now.
    fn share_album_picture(&mut self, song: &crate::library::Song, idx: usize) {
        if self.thumbs.thumbs.contains_key(&idx) || self.thumbs.no_thumb.contains(&idx) {
            return;
        }
        let Some(owner) = album_of(song).and_then(|k| self.thumbs.albums.get(&k).copied()).filter(|&o| o != idx) else {
            return;
        };
        if let Some((image, _)) = self.thumbs.thumbs.get(&owner).cloned() {
            self.thumbs.requested.remove(&idx);
            self.keep_thumb(idx, image);
            self.row_changed(idx);
        }
    }

    /// Whether row `idx` reads its own picture: not while another row of its album is reading
    /// it (the album's picture comes with that one, `share_album_picture`). One that does is
    /// the album's (a row that went out of view, came back without one or lost its picture to
    /// the slots gives it up).
    fn claim_album_picture(&mut self, song: &crate::library::Song, idx: usize) -> bool {
        let Some(key) = album_of(song) else { return true };
        match self.thumbs.albums.get(&key) {
            Some(&o) if o != idx && self.thumbs.requested.contains(&o) => false,
            _ => {
                self.thumbs.albums.insert(key, idx);
                true
            }
        }
    }

    /// A row's tags (and thumbnail) landed; its row is written again at the next sync.
    pub fn row_tags(&mut self, idx: usize, thumb: Option<novaui::ImageHandle>) {
        self.thumbs.requested.remove(&idx);
        if thumb.is_none() {
            self.thumbs.no_thumb.insert(idx);
        }
        if let Some(image) = thumb {
            self.keep_thumb(idx, image);
        }
        self.row_changed(idx);
    }

    /// Row `idx`'s picture, in the slots (`THUMB_SLOTS`).
    fn keep_thumb(&mut self, idx: usize, image: novaui::ImageHandle) {
        self.thumbs.no_thumb.remove(&idx);
        if !self.thumbs.thumbs.contains_key(&idx) && self.thumbs.thumbs.len() >= THUMB_SLOTS {
            // The least recently shown goes; its row (if one shows it) goes back to the note
            // and asks again when it is in view.
            if let Some(old) = self.thumbs.thumbs.iter().min_by_key(|(_, (_, s))| *s).map(|(&k, _)| k) {
                self.row_changed(old);
                self.thumbs.thumbs.remove(&old);
            }
        }
        self.thumbs.thumb_tick = self.thumbs.thumb_tick.wrapping_add(1);
        self.thumbs.thumbs.insert(idx, (image, self.thumbs.thumb_tick));
    }

    /// How far the queue list scrolls with `n` rows in a list `lh` high: never below 0.
    fn reach(&self, n: usize, lh: f32) -> f32 {
        (n as f32 * self.row_h() - lh).max(0.0)
    }

    /// The queue list's height and how far it scrolls: its rows (all of them while it is not
    /// narrowed, the found ones when it is).
    fn queue_extent(&self, q: &Queue, ui: &Ui, doc: &Doc) -> (f32, f32) {
        let (_, lh) = ui.tree.size(doc.id("q-list"));
        let n = self.queue.positions.len().max(if self.narrow.is_none() { q.len() } else { 0 });
        (lh, self.reach(n, lh))
    }

    /// PgUp / PgDn: a page less one row (WinUI ScrollViewer's page step leaves the edge row in
    /// view); Home / End: the ends. Animated as a wheel notch is.
    pub fn page_queue(&mut self, down: bool, to_end: bool, q: &Queue, ui: &Ui, doc: &Doc) {
        let (lh, reach) = self.queue_extent(q, ui, doc);
        let at = self.queue.target.min(reach);
        self.queue.target = if to_end {
            if down {
                reach
            } else {
                0.0
            }
        } else {
            let page = (lh - self.row_h()).max(self.row_h());
            (at + if down { page } else { -page }).clamp(0.0, reach)
        };
        self.follow_current = false;
    }

    pub fn autoscrolling(&self) -> bool {
        matches!(self.queue.interact, QueueInteract::Autoscroll(_))
    }

    /// A middle press over the list: the list scrolls toward the pointer, faster the further
    /// it is from where the press began (player.nui autoscroll_*).
    pub fn autoscroll_start(&mut self, ui: &mut Ui, doc: &Doc, y: i32) {
        if matches!(self.queue.interact, QueueInteract::Autoscroll(a) if a.latched) {
            // A latched autoscroll ends on the next press (browsers').
            self.autoscroll_stop(ui);
            return;
        }
        let _ = doc;
        self.drag = None;
        self.queue.interact = QueueInteract::Autoscroll(Autoscroll {
            anchor: y,
            pointer: y,
            dragged: false,
            latched: false,
            last: ui.now(),
        });
        self.queue.scroller.jump(self.queue.scroller.at(ui.now()));
        self.follow_current = false;
        ui.set_cursor_override(Some(novaui::Cursor::ScrollNS));
        self.clock.frame();
    }

    pub fn autoscroll_steer(&mut self, ui: &mut Ui, y: i32) {
        let dead = (doc_dead(self.scale.text) * ui.scale()) as i32;
        if let QueueInteract::Autoscroll(a) = &mut self.queue.interact {
            a.pointer = y;
            if (y - a.anchor).abs() > dead {
                a.dragged = true;
            }
            self.clock.frame();
        }
    }

    /// The middle button let go: a held, moved autoscroll ends; a click without a move latches
    /// it on (until the next press, Esc or a wheel notch).
    pub fn autoscroll_release(&mut self, ui: &mut Ui) {
        match self.queue.interact {
            QueueInteract::Autoscroll(a) if a.dragged => self.autoscroll_stop(ui),
            QueueInteract::Autoscroll(mut a) => {
                a.latched = true;
                self.queue.interact = QueueInteract::Autoscroll(a);
            }
            _ => {}
        }
    }

    pub fn autoscroll_stop(&mut self, ui: &mut Ui) {
        if matches!(self.queue.interact, QueueInteract::Autoscroll(_)) {
            self.queue.interact = QueueInteract::Idle;
            ui.set_cursor_override(None);
            ui.refresh_hover();
            self.queue.target = self.queue.scroller.at(ui.now());
        }
    }

    /// One turn of autoscroll: speed grows with the pointer's distance past the dead zone.
    pub(super) fn autoscroll_tick(&mut self, ui: &mut Ui, doc: &Doc, reach: f32) {
        let QueueInteract::Autoscroll(mut a) = self.queue.interact else { return };
        let s = ui.scale();
        let dt = ((ui.now() - a.last) as f32).clamp(0.0, 0.1);
        a.last = ui.now();
        self.queue.interact = QueueInteract::Autoscroll(a);
        let dead = doc.num("autoscroll_dead");
        let off = (a.pointer - a.anchor) as f32 / s;
        let past = (off.abs() - dead).max(0.0);
        // dips per second: gain × distance, capped.
        let speed = (past * doc.num("autoscroll_gain")).min(doc.num("autoscroll_max")) * off.signum();
        if speed != 0.0 {
            let next = (self.queue.scroller.at(ui.now()) + speed * dt).clamp(0.0, reach);
            self.queue.scroller.jump(next);
            self.queue.target = next;
        }
        self.clock.frame();
    }

    #[cfg(all(feature = "test-support", windows))] // the screenshot suites (Windows only)
    pub fn last_tick(&self) -> f64 {
        self.shell.last_tick
    }

    /// A wheel or a finger over the queue, or a hand on its rail: the list scrolls
    /// (`Scroller`). It ends an autoscroll first, as a press does. False when the event is not
    /// the queue's scroll.
    pub fn queue_event(&mut self, ui: &mut Ui, doc: &Doc, q: &Queue, ev: &Event) -> bool {
        let (list, rail) = (doc.id("q-list"), Some(doc.id("queue-rail")));
        if !novaui::widgets::scroll::concerns(ev, list, rail) {
            return false;
        }
        self.autoscroll_stop(ui);
        let (_, reach) = self.queue_extent(q, ui, doc);
        let goal = self.queue.target.clamp(0.0, reach);
        if (self.queue.scroller.target() - goal).abs() > 0.5 && self.queue.scroller.done(ui.now()) {
            self.queue.scroller.to(ui, list, goal);
        }
        self.queue.scroller.event(ui, list, rail, (0.0, reach), ev);
        self.took_scroll(ui.now());
        // A finger only resting on the list, a press on the rail not yet moved: the list still
        // follows the playing song.
        let rests = matches!(
            ev,
            Event::Scroll { phase: novaui::Scroll::Hold, .. } | Event::Press { .. } | Event::DragCancel { .. }
        );
        if !rests {
            self.follow_current = false;
        }
        self.clock.frame();
        true
    }

    /// The list stands and heads where its scroller does at `now` (after an event of its own,
    /// or a hand on its rail).
    fn took_scroll(&mut self, now: f64) {
        self.shell.last_tick = now;
        self.queue.target = self.queue.scroller.target();
    }

    /// Scrolls the list so the row at `place` is whole in view (the keyboard focus came to it), as
    /// a wheel notch scrolls.
    pub fn reveal_row(&mut self, place: usize, q: &Queue, ui: &Ui, doc: &Doc) {
        let (lh, reach) = self.queue_extent(q, ui, doc);
        let (top, h) = (place as f32 * self.row_h(), self.row_h());
        let at = self.queue.target.min(reach);
        let to = if top < at {
            top
        } else if top + h > at + lh {
            top + h - lh
        } else {
            return;
        };
        self.queue.target = to.clamp(0.0, reach);
        self.follow_current = false;
    }

    /// Play position of the row at list place `place`.
    pub fn pos_of(&self, place: usize) -> Option<usize> {
        self.queue.positions.get(place).copied()
    }

    pub fn drag_start(&mut self, place: usize, grab_y: f32) {
        self.drag = Some((place, place as f32 * self.row_h(), grab_y));
        self.queue.interact = QueueInteract::DragRow { pointer: None };
    }

    /// A drag that ended without a move: the rows go back to their places on the next sync.
    pub fn end_drag(&mut self) {
        self.drag = None;
        if matches!(self.queue.interact, QueueInteract::DragRow { .. }) {
            self.queue.interact = QueueInteract::Idle;
        }
    }

    /// Pointer at `y` dips from the list top (`lh` tall), at `now`: the carried row follows it.
    /// Within 48 dips of either end the list scrolls under it (`drag_tick`, frame by frame):
    /// returns true then, a frame wanted.
    pub fn drag_to(&mut self, y: f32, lh: f32, now: f64) -> bool {
        if self.drag.is_none() {
            return false;
        }
        let pointer = match &mut self.queue.interact {
            QueueInteract::DragRow { pointer } => pointer,
            _ => {
                self.queue.interact = QueueInteract::DragRow { pointer: None };
                match &mut self.queue.interact {
                    QueueInteract::DragRow { pointer } => pointer,
                    _ => return false,
                }
            }
        };
        // Its time runs from when it came near an end: the time held between them scrolls nothing.
        let held = pointer.filter(|p| drag_pull(p.0, p.1) != 0.0).map(|p| p.2);
        *pointer = Some((y, lh, held.unwrap_or(now)));
        self.carry_row();
        drag_pull(y, lh) != 0.0
    }

    /// One frame of a carried row held near an end: the list scrolls by the time gone, 12 rows
    /// a second at the very end (by the pointer's moves it went a sixtieth of a second each,
    /// as fast as the mouse reported and not at all held still). True while it goes on.
    pub(super) fn drag_tick(&mut self, now: f64) -> bool {
        if self.drag.is_none() {
            return false;
        }
        let (y, lh, last) = match &self.queue.interact {
            QueueInteract::DragRow { pointer: Some(p) } => *p,
            _ => return false,
        };
        let dt = ((now - last) as f32).clamp(0.0, 0.1);
        if let QueueInteract::DragRow { pointer } = &mut self.queue.interact {
            *pointer = Some((y, lh, now));
        }
        let pull = drag_pull(y, lh);
        if pull == 0.0 {
            return false;
        }
        let reach = self.reach(self.queue.positions.len(), lh);
        self.queue.target = (self.queue.target.min(reach) + pull * 12.0 * self.row_h() * dt).clamp(0.0, reach);
        self.queue.scroller.jump(self.queue.target);
        self.carry_row();
        true
    }

    /// The carried row where the pointer holds it, in the list's view (it follows the pointer
    /// within it; past either end the list scrolls under it instead).
    fn carry_row(&mut self) {
        let pointer = match &self.queue.interact {
            QueueInteract::DragRow { pointer: Some(p) } => *p,
            _ => return,
        };
        let Some((from, _, grab)) = self.drag else { return };
        let (y, lh, _) = pointer;
        let last = self.queue.positions.len().saturating_sub(1) as f32 * self.row_h();
        let scroll = self.scroll_pos();
        let ry = (y + scroll - grab).clamp(scroll, (scroll + lh - self.row_h()).max(scroll)).clamp(0.0, last);
        self.drag = Some((from, ry, grab));
    }

    /// Drop: (from, to) in play positions.
    pub fn drag_end(&mut self) -> Option<(usize, usize)> {
        let (from, y, _) = self.drag.take()?;
        if matches!(self.queue.interact, QueueInteract::DragRow { .. }) {
            self.queue.interact = QueueInteract::Idle;
        }
        let n = self.queue.positions.len();
        let to = ((y + self.row_h() * 0.5) / self.row_h()).floor().clamp(0.0, n.saturating_sub(1) as f32) as usize;
        if to == from {
            None
        } else {
            Some((*self.queue.positions.get(from)?, *self.queue.positions.get(to)?))
        }
    }

    /// The side panel's scrolls (the queue, the lyrics, the song's details): true when `ev` was
    /// one of theirs.
    pub fn scroll_event(&mut self, ui: &mut Ui, doc: &Doc, q: &Queue, ev: &Event) -> bool {
        self.queue_event(ui, doc, q, ev) || self.lyrics_event(ui, doc, ev) || self.info_event(ui, doc, ev)
    }

    pub(super) fn sync_rails(&mut self, ui: &mut Ui, doc: &Doc) {
        let ids = self.ensure_ids(ui, doc);
        let skin = crate::views::rail_skin_cached(&mut self.shell.rail_skin, doc);
        let showing = self.shown.open && !self.shown.info_up;
        let h = doc.num("queue_view_h");
        let content = self.queue.positions.len() as f32 * self.row_h();
        let wake = self.queue.scroller.sync_rail(
            ui,
            ids.queue_rail,
            h,
            (0.0, (content - h).max(0.0)),
            skin,
            showing && self.shown.page == Page::Queue,
            self.open_amount,
        );
        self.rail_wake(ui, wake);
        let h = doc.num("panel_h");
        let last = self.lyrics.anchors.last().copied().unwrap_or(0.0);
        let wake = self.lyrics.browse_scroll.sync_rail(
            ui,
            ids.lyrics_rail,
            h,
            (-self.lyrics.scroll, last - self.lyrics.scroll),
            skin,
            showing && self.shown.page == Page::Lyrics && self.lyrics.heights.iter().sum::<f32>() > h,
            self.open_amount,
        );
        self.rail_wake(ui, wake);
    }

    /// A rail moving asks for frames, a rail waiting on its hover delay for that time.
    fn rail_wake(&mut self, ui: &Ui, wake: Option<f64>) {
        crate::views::rail_wake(&self.clock, ui, wake);
    }
}

/// How hard a carried row at `y` pulls the list (`lh` tall): -1 at the top end to 1 at the
/// bottom, within 48 dips of either; 0 between.
fn drag_pull(y: f32, lh: f32) -> f32 {
    const EDGE: f32 = 48.0;
    if y < EDGE {
        -(1.0 - y / EDGE).clamp(0.0, 1.0)
    } else if y > lh - EDGE {
        (1.0 - (lh - y) / EDGE).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// The album a local song's row shares its picture with (`SidePanel::albums`): its folder and
/// its album's name. None for an online song (its plugin keeps each song's picture), a song with
/// no album, or one whose tags are not read yet.
fn album_of(song: &crate::library::Song) -> Option<(std::path::PathBuf, String)> {
    if crate::plugins::client::parse(&song.path).is_some() {
        return None;
    }
    let album = song.tags.album.as_deref().map(str::trim).filter(|a| !a.is_empty())?;
    Some((song.path.parent()?.to_path_buf(), album.to_lowercase()))
}
