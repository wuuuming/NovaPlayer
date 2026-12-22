//! The user's chain of CLAP effects (player-core's host): which effects, in which order,
//! bypassed or not, and each one's own state.
//!
//! Kept in `<data>\effects.txt`, a line per effect in chain order: `on` or `off`, the plugin's
//! id and the file's path, tab-separated; the effect on line n keeps its state in
//! `<data>\effects\<n>.bin`. Kept (`app::kept`) after the chain, a parameter or an effect's state
//! changed (from Settings or its own window), on the store's thread, and at exit.
//!
//! The UI thread never waits on the plugin host thread: effects are made there
//! (`Effects::add_then`, the kept chain at start and one added), their states are asked by the
//! write's task, their parameters and windows answer on it.
//!
//! An effect's parameters are shown on its own level of the settings page (`设置 › 音效 ›
//! <name>`): read on the plugin host thread when it opens and whenever the chain's change count
//! moves ([`EffectsModel::read_params`]), set from there ([`EffectsModel::set_param`]).
//!
//! The effects that can be added are found by scanning: every `.clap` file in the CLAP folders
//! is opened by a child process (`novaplayer --scan-clap <file>`), so that a plugin that crashes
//! fails only its own scan. What a scan found is kept in `<data>\clap-scan.txt`, by the file's
//! path, size and time of change: an unchanged file is not opened again.

use crate::player_core::clap::{self, EffectKey, EffectParam, Effects};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

/// What can be done to an effect from the Effects page (`Command::Effect`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EffectVerb {
    /// Adds the found effect at this place in [`EffectsModel::found`].
    Add,
    Remove,
    Up,
    Down,
    /// Turns bypass on or off.
    Bypass,
    /// Opens the effect's own window.
    Window,
}

impl EffectVerb {
    pub const ALL: [EffectVerb; 6] = [Self::Add, Self::Remove, Self::Up, Self::Down, Self::Bypass, Self::Window];

    pub fn name(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Remove => "remove",
            Self::Up => "up",
            Self::Down => "down",
            Self::Bypass => "bypass",
            Self::Window => "window",
        }
    }

    pub fn of(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.name() == name)
    }
}

/// An effect a scan found in a `.clap` file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub path: PathBuf,
    pub id: String,
    pub name: String,
    pub vendor: String,
}

/// State of asynchronous effect-parameter reading.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ParamRead {
    #[default]
    Idle,
    InFlight {
        key: EffectKey,
        stale: bool,
    },
}

pub struct EffectsModel {
    /// What every session the engine opens plays through.
    pub chain: Effects,
    /// The effects that can be added, once scanned; none before.
    pub found: Option<Vec<Found>>,
    /// The scan running.
    pub scan: Option<novaui::Task>,
    /// Where the chain is kept; none: not kept (tests, no data folder).
    dir: Option<PathBuf>,
    /// The chain's change count as last written.
    written: u64,
    /// Number of kept effects still loading on the plugin host thread.
    load_pending: Arc<AtomicUsize>,
    /// Set once the last kept effect finishes loading so `writer()` can skip saving an untouched
    /// chain without clobbering user edits made during load.
    load_done: Arc<AtomicBool>,
    /// True when the user mutated the chain or a parameter before the initial load was acknowledged.
    dirty_during_load: bool,
    /// The change count as last looked at (`Player::turn`): when it moves, what is shown is read
    /// again and the chain is kept.
    pub seen: u64,
    /// The chain's effects as the Effects page last listed them (`Player::effects_turn`).
    pub listed: Vec<EffectKey>,
    /// The parameters of the effect whose level is shown, as last read: its key and them.
    pub params: Option<(EffectKey, Vec<EffectParam>)>,
    /// Monotonic revision bumped whenever `params` changes (read or locally set).
    pub params_version: u64,
    /// Number of local host `set_param` writes whose synchronous `changes` bumps should be
    /// absorbed without triggering a full `read_effect_params()` loopback reread.
    host_param_writes: u64,
    /// In-flight parameter read state.
    param_read: ParamRead,
}

impl EffectsModel {
    /// The chain kept in `dir` (none: an empty chain kept nowhere). An effect that cannot be
    /// loaded any more (its file gone) is left out.
    pub fn load(dir: Option<PathBuf>) -> Self {
        let chain = Effects::new();
        let load_pending: Arc<AtomicUsize> = Arc::default();
        let load_done: Arc<AtomicBool> = Arc::default();
        if let Some(dir) = &dir {
            let text = crate::files::read_kept(&dir.join("effects.txt"), |t| Some(t.to_owned())).unwrap_or_default();
            for (n, line) in text.lines().enumerate() {
                let Some((on, id, path)) = parse_line(line) else { continue };
                // A file that is gone (an unplugged drive) is not handed to the loader, which
                // may wait on it while holding the process's loader lock.
                if !Path::new(path).is_file() {
                    continue;
                }
                let state = std::fs::read(state_file(dir, n)).ok();
                // Made on the plugin host thread, in order: the UI never waits for a plugin's
                // load (a song opened meanwhile waits for the chain, player-core's `stage`).
                load_pending.fetch_add(1, Ordering::AcqRel);
                let (made, pending, done) = (chain.clone(), load_pending.clone(), load_done.clone());
                chain.add_then(Path::new(path), id, state, move |key| {
                    if let Ok(key) = key {
                        made.set_bypass(key, !on);
                    }
                    if pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                        done.store(true, Ordering::Release);
                    }
                });
            }
        }
        let written = chain.changes();
        EffectsModel {
            chain,
            found: None,
            scan: None,
            dir,
            written,
            load_pending,
            load_done,
            dirty_during_load: false,
            listed: Vec::new(),
            seen: written,
            params: None,
            params_version: 0,
            host_param_writes: 0,
            param_read: ParamRead::Idle,
        }
    }

    pub fn player() -> Self {
        Self::load(crate::data_dir())
    }

    /// Key of the effect currently at index `at` in the chain.
    pub fn key_at(&self, at: usize) -> Option<EffectKey> {
        self.chain.list().get(at).map(|e| e.key)
    }

    /// Current chain index of `key`.
    pub fn index_of(&self, key: EffectKey) -> Option<usize> {
        self.chain.list().iter().position(|e| e.key == key)
    }

    /// Adds the scanned effect at index `at` in [`EffectsModel::found`].
    pub fn add_found(
        &mut self,
        at: usize,
        parent: isize,
        report: impl FnOnce(Result<(), String>) + Send + 'static,
    ) -> Result<(), String> {
        let found = self.found.as_ref().and_then(|f| f.get(at)).ok_or_else(String::new)?;
        self.dirty_during_load = true;
        // Made on the plugin host thread; its window is built there too, hidden, once it is.
        let chain = self.chain.clone();
        self.chain.add_then(&found.path, &found.id, None, move |key| match key {
            Ok(_) => chain.prepare_windows(parent),
            Err(why) => report(Err(why)),
        });
        Ok(())
    }

    /// Does `verb` to the effect identified by `key`, with `parent` the window an effect's window
    /// floats above. Using `EffectKey` avoids index drift while async adds/removals are in flight.
    pub fn apply_key(
        &mut self,
        verb: EffectVerb,
        key: EffectKey,
        parent: isize,
        report: impl FnOnce(Result<(), String>) + Send + 'static,
    ) -> Result<(), String> {
        let list = self.chain.list();
        let Some(at) = list.iter().position(|e| e.key == key) else { return Ok(()) };
        let bypass = list[at].bypass;
        self.dirty_during_load = true;
        match verb {
            EffectVerb::Add => {}
            EffectVerb::Remove => {
                self.chain.remove(key);
            }
            EffectVerb::Up => self.chain.move_to(key, at.saturating_sub(1)),
            EffectVerb::Down => self.chain.move_to(key, at + 1),
            EffectVerb::Bypass => self.chain.set_bypass(key, !bypass),
            EffectVerb::Window => self.chain.open_window_then(key, parent, report),
        }
        Ok(())
    }

    /// Does `verb` to the effect at `at` (its place in the chain; for `Add`, in `found`), with
    /// `parent` the window an effect's window floats above. Compatibility wrapper over
    /// [`EffectsModel::add_found`] and [`EffectsModel::apply_key`].
    pub fn apply(
        &mut self,
        verb: EffectVerb,
        at: usize,
        parent: isize,
        report: impl FnOnce(Result<(), String>) + Send + 'static,
    ) -> Result<(), String> {
        if verb == EffectVerb::Add {
            return self.add_found(at, parent, report);
        }
        let Some(key) = self.key_at(at) else { return Ok(()) };
        self.apply_key(verb, key, parent, report)
    }

    /// Builds the effects' windows, hidden, in the background (a plugin may take most of a
    /// second): done when the Effects page opens, so that its Open buttons answer at once.
    pub fn prepare_windows(&self, parent: isize) {
        self.chain.prepare_windows(parent);
    }

    /// What writes the chain and each effect's state as they are now (the states asked of the
    /// plugin host thread where it runs: the store's thread), unless it is written already.
    pub fn writer(&mut self) -> Option<impl FnOnce() + Send + 'static> {
        if self.load_pending.load(Ordering::Acquire) > 0 {
            return None;
        }
        if self.load_done.swap(false, Ordering::AcqRel) && !self.dirty_during_load {
            self.written = self.chain.changes();
            return None;
        }
        self.dirty_during_load = false;
        let changes = self.chain.changes();
        if changes == self.written {
            return None;
        }
        self.written = changes;
        let dir = self.dir.clone()?;
        let (chain, list) = (self.chain.clone(), self.chain.list());
        Some(move || write(&dir, &chain, &list))
    }

    /// Reads the parameters of `key` without waiting: `done` gets its key and parameters on
    /// another thread. One read at a time: asked during one, it is repeated after.
    pub fn read_params_for(
        &mut self,
        key: EffectKey,
        done: impl FnOnce(EffectKey, Result<Vec<EffectParam>, String>) + Send + 'static,
    ) -> bool {
        if self.index_of(key).is_none() {
            return false;
        }
        if let ParamRead::InFlight { stale, .. } = &mut self.param_read {
            *stale = true;
            return true;
        }
        self.param_read = ParamRead::InFlight { key, stale: false };
        self.chain.params_then(key, move |params| done(key, params));
        true
    }

    /// Reads the parameters of the effect at `at` without waiting. Compatibility wrapper over
    /// [`EffectsModel::read_params_for`].
    pub fn read_params(
        &mut self,
        at: usize,
        done: impl FnOnce(EffectKey, Result<Vec<EffectParam>, String>) + Send + 'static,
    ) -> bool {
        let Some(key) = self.key_at(at) else { return false };
        self.read_params_for(key, done)
    }

    /// Records the result of a parameter read for `target`. Returns `true` when another read was
    /// requested while this one was in flight.
    pub fn params_read_for(
        &mut self,
        target: EffectKey,
        key: EffectKey,
        params: Result<Vec<EffectParam>, String>,
    ) -> bool {
        let stale = match std::mem::take(&mut self.param_read) {
            ParamRead::InFlight { stale, .. } => stale,
            ParamRead::Idle => false,
        };
        if target == key && self.index_of(key).is_some() {
            self.params = Some((key, params.unwrap_or_default()));
            self.params_version += 1;
        }
        stale
    }

    /// A read's result: kept when it is of the effect at `at` (none: it is gone). Compatibility
    /// wrapper over [`EffectsModel::params_read_for`].
    pub fn params_read(&mut self, at: usize, key: EffectKey, params: Result<Vec<EffectParam>, String>) -> bool {
        let Some(target) = self.key_at(at) else {
            return match std::mem::take(&mut self.param_read) {
                ParamRead::InFlight { stale, .. } => stale,
                ParamRead::Idle => false,
            };
        };
        self.params_read_for(target, key, params)
    }

    /// Sets parameter `id` of `key` without allocating a chain snapshot or triggering a
    /// redundant full parameter reread when `effects_turn` observes the resulting change bump.
    pub fn set_param_for(&mut self, key: EffectKey, id: u32, value: f64) {
        if self.chain.set_param(key, id, value).is_err() {
            return;
        }
        self.dirty_during_load = true;
        self.host_param_writes = self.host_param_writes.wrapping_add(1);
        // Shown at once; plugin-initiated changes still trigger a read in `effects_turn`.
        if let Some((shown, params)) = &mut self.params {
            if *shown == key {
                if let Some(p) = params.iter_mut().find(|p| p.id == id) {
                    p.value = value;
                    self.params_version += 1;
                }
            }
        }
    }

    /// Sets parameter `id` of the effect at `at`. Compatibility wrapper over
    /// [`EffectsModel::set_param_for`].
    pub fn set_param(&mut self, at: usize, id: u32, value: f64) {
        let Some(key) = self.key_at(at) else { return };
        self.set_param_for(key, id, value);
    }

    /// Consumes up to `delta` chain change bumps caused by local host `set_param` writes so
    /// callers can distinguish plugin-initiated changes from host echoes.
    pub(crate) fn take_host_param_writes(&mut self, delta: u64) -> u64 {
        let absorbed = delta.min(self.host_param_writes);
        self.host_param_writes -= absorbed;
        absorbed
    }

    /// Finds the effects that can be added, as a task (a child process per file it has not
    /// seen): they land as `Job::EffectsScanned`.
    pub fn scan(&mut self, ui: &mut novaui::Ui) {
        if self.scan.as_ref().is_some_and(novaui::Task::pending) {
            return;
        }
        let cache = self.dir.as_ref().map(|d| d.join("clap-scan.txt"));
        self.scan = Some(ui.spawn_waiting(
            move |_| scan(cache.as_deref(), &clap::find_plugins(), &scan_in_child),
            |found| crate::app::Landed(crate::app::Job::EffectsScanned(found)),
        ));
    }

    /// A scan's result.
    pub fn scanned(&mut self, found: Vec<Found>) {
        self.scan = None;
        self.found = Some(found);
    }
}

fn state_file(dir: &Path, n: usize) -> PathBuf {
    dir.join("effects").join(format!("{n}.bin"))
}

/// A line of `effects.txt`: whether it is on, the plugin's id, the file.
fn parse_line(line: &str) -> Option<(bool, &str, &str)> {
    let mut parts = line.splitn(3, '\t');
    let on = match parts.next()? {
        "on" => true,
        "off" => false,
        _ => return None,
    };
    let (id, path) = (parts.next()?, parts.next()?);
    (!id.is_empty() && !path.is_empty()).then_some((on, id, path))
}

/// What a `.clap` file holds: each plugin's id, name, vendor and whether it is an effect.
pub type Described = Vec<(String, String, String, bool)>;

/// A file's size and time of change, as the scan cache names them.
fn stamp(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let time = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some((meta.len(), time))
}

/// The effects in `files`: each file's from the cache in `cache` when its size and time match,
/// otherwise from `open` (what the file holds: id, name, vendor, whether an effect; or why it
/// could not be opened). The cache is written again with what was found.
pub fn scan(cache: Option<&Path>, files: &[PathBuf], open: &dyn Fn(&Path) -> Result<Described, String>) -> Vec<Found> {
    // Cache lines: `path \t size \t time \t id \t name \t vendor \t effect`; a file that held
    // nothing (or could not be opened) has one line with an empty id.
    let old = cache.and_then(|c| std::fs::read_to_string(c).ok()).unwrap_or_default();
    let mut found = Vec::new();
    let mut text = String::new();
    for file in files {
        let Some((size, time)) = stamp(file) else { continue };
        let key = format!("{}\t{size}\t{time}\t", file.display());
        let cached: Vec<&str> = old.lines().filter_map(|l| l.strip_prefix(key.as_str())).collect();
        let plugins: Described = if cached.is_empty() {
            open(file).unwrap_or_default()
        } else {
            cached
                .iter()
                .filter_map(|rest| {
                    let mut f = rest.split('\t');
                    let (id, name, vendor, effect) = (f.next()?, f.next()?, f.next()?, f.next()?);
                    (!id.is_empty()).then(|| (id.into(), name.into(), vendor.into(), effect == "1"))
                })
                .collect()
        };
        if plugins.is_empty() {
            text.push_str(&format!("{key}\t\t\t0\n"));
        }
        for (id, name, vendor, effect) in plugins {
            text.push_str(&format!("{key}{id}\t{name}\t{vendor}\t{}\n", u8::from(effect)));
            if effect {
                found.push(Found { path: file.clone(), id, name, vendor });
            }
        }
    }
    if let Some(cache) = cache {
        let _ = crate::files::write_atomic(cache, text.as_bytes());
    }
    found.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.id.cmp(&b.id)));
    found
}

/// Opens `file` in a child process (`--scan-clap`): a plugin that crashes or hangs there fails
/// only its own scan.
fn scan_in_child(file: &Path) -> Result<Described, String> {
    use std::io::Read;
    use std::time::{Duration, Instant};

    const SCAN_TIMEOUT: Duration = Duration::from_secs(10);

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut child = std::process::Command::new(exe)
        .arg("--scan-clap")
        .arg(file)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("the scan of {} failed", file.display()));
    };
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + SCAN_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(format!("the scan of {} timed out", file.display()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(e.to_string());
            }
        }
    };
    let out = reader.join().unwrap_or_default();
    if !status.success() {
        return Err(format!("the scan of {} failed", file.display()));
    }
    Ok(String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            let (id, name, vendor, effect) = (f.next()?, f.next()?, f.next()?, f.next()?);
            Some((id.to_owned(), name.to_owned(), vendor.to_owned(), effect == "1"))
        })
        .collect())
}

/// `novaplayer --scan-clap <file>`: prints each plugin in `file` as `id \t name \t vendor \t
/// effect` and exits; 1 when it cannot be opened.
pub fn scan_clap_main(file: &Path) -> ! {
    let clean = |s: &str| s.replace(['\t', '\n', '\r'], " ");
    match clap::describe(file) {
        Ok(plugins) => {
            for p in plugins {
                println!("{}\t{}\t{}\t{}", clean(&p.id), clean(&p.name), clean(&p.vendor), u8::from(p.is_effect()));
            }
            std::process::exit(0)
        }
        Err(_) => std::process::exit(1),
    }
}

/// Writes `list`, the chain's effects in order, and each one's state into `dir`.
fn write(dir: &Path, chain: &Effects, list: &[crate::player_core::clap::EffectInfo]) {
    let states = dir.join("effects");
    let _ = std::fs::create_dir_all(&states);
    let mut text = String::new();
    for (n, effect) in list.iter().enumerate() {
        let on = if effect.bypass { "off" } else { "on" };
        text.push_str(&format!("{on}\t{}\t{}\n", effect.plugin.id, effect.path.display()));
        match chain.state(effect.key) {
            Ok(state) => {
                let _ = crate::files::write_atomic(&state_file(dir, n), &state);
            }
            Err(_) => {
                let _ = std::fs::remove_file(state_file(dir, n));
            }
        }
    }
    // The states of places no longer in the chain.
    for n in list.len().. {
        if std::fs::remove_file(state_file(dir, n)).is_err() {
            break;
        }
    }
    let _ = crate::files::write_atomic(&dir.join("effects.txt"), text.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("novaplayer-effects-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn effects_lines_name_on_id_and_path() {
        assert_eq!(
            parse_line("off\tnova.test.gain\tC:\\a b\\x.clap"),
            Some((false, "nova.test.gain", "C:\\a b\\x.clap"))
        );
        assert_eq!(parse_line("on\tid\t/x.clap"), Some((true, "id", "/x.clap")));
        assert_eq!(parse_line("maybe\tid\t/x.clap"), None);
        assert_eq!(parse_line("on\t\t/x.clap"), None);
    }

    /// A file is opened once; an unchanged one comes from the cache after, a changed one is
    /// opened again; one that failed is not listed and not retried while unchanged.
    #[test]
    fn a_scan_opens_each_file_once_until_it_changes() {
        let dir = temp("scan");
        let (good, bad) = (dir.join("good.clap"), dir.join("bad.clap"));
        std::fs::write(&good, b"one").unwrap();
        std::fs::write(&bad, b"bad").unwrap();
        let cache = dir.join("clap-scan.txt");
        let opened = std::cell::RefCell::new(Vec::new());
        let open = |f: &Path| {
            opened.borrow_mut().push(f.to_path_buf());
            if f.ends_with("bad.clap") {
                return Err("crashed".to_string());
            }
            Ok(vec![
                ("b.fx".into(), "Beta".into(), "V".into(), true),
                ("a.synth".into(), "Alpha".into(), "V".into(), false),
                ("a.fx".into(), "alpha fx".into(), "V".into(), true),
            ])
        };
        let files = [good.clone(), bad.clone()];
        let first = scan(Some(&cache), &files, &open);
        let names: Vec<&str> = first.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["alpha fx", "Beta"], "effects only, by name");
        assert_eq!(opened.borrow().len(), 2);
        assert_eq!(scan(Some(&cache), &files, &open), first, "from the cache");
        assert_eq!(opened.borrow().len(), 2, "nothing opened again");
        std::fs::write(&good, b"changed").unwrap();
        assert_eq!(scan(Some(&cache), &files, &open), first);
        assert_eq!(opened.borrow().last(), Some(&good), "the changed file only");
        assert_eq!(opened.borrow().len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verbs_round_trip_their_names() {
        for v in EffectVerb::ALL {
            assert_eq!(EffectVerb::of(v.name()), Some(v));
        }
    }

    /// A chain kept in a folder with an effect whose file is gone loads empty, and an empty
    /// chain writes nothing until it changes.
    #[test]
    fn a_missing_effect_file_is_left_out() {
        let dir = temp("load");
        let line = format!("on\tnova.test.gain\t{}\n", dir.join("gone.clap").display());
        std::fs::write(dir.join("effects.txt"), line).unwrap();
        let mut m = EffectsModel::load(Some(dir.clone()));
        assert!(m.chain.list().is_empty());
        if let Some(write) = m.writer() {
            write();
        }
        assert!(std::fs::read_to_string(dir.join("effects.txt")).unwrap().contains("gone"), "untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn take_host_param_writes_distinguishes_host_echo_from_plugin_changes() {
        let mut m = EffectsModel::load(None);
        m.host_param_writes = 2;
        assert_eq!(m.take_host_param_writes(1), 1);
        assert_eq!(m.host_param_writes, 1);
        assert_eq!(m.take_host_param_writes(3), 1);
        assert_eq!(m.host_param_writes, 0);
        assert_eq!(m.take_host_param_writes(1), 0);
    }
}
