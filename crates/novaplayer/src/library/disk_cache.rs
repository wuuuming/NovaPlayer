//! Files kept on disk by a key, under a budget: the library index's records and pictures
//! (`index`) and the plugins' faces (`plugins::client`). An entry is a few files of one key in
//! its group's folder (a song's folder, a plugin, the pictures).
//!
//! What is kept, by key, with each file's size and when it was last used, is held in memory,
//! read from the folder's listing once (`open`): a file's name says its key, so no record is read
//! to know it. Eviction (the least recently used entries first,
//! once the budget or the count is passed, down to nine tenths of them) and forgetting a group
//! work from it alone. Reads and writes of the files are the callers', outside the lock.

use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;
use std::time::UNIX_EPOCH;

const MAX_GEN_KEYS: usize = 4096;
const MAX_GEN_GROUPS: usize = 256;
const INLINE_EXTS: usize = 4;

type KeyBytes = [u8; 16];

/// One entry's files: up to 4 interned extension slots stored inline with zero heap allocation.
struct Entry {
    /// When it was last used (a count; a file's time at `open`).
    used: AtomicU64,
    /// File sizes indexed by interned extension slot (`0..INLINE_EXTS`).
    sizes: [u64; INLINE_EXTS],
    /// Interned group identifier into `Index::groups`.
    group: u32,
    /// Bitflag of present inline extension slots (`1 << slot`).
    mask: u8,
}

impl Entry {
    fn new(group: u32, used: u64) -> Self {
        Self { used: AtomicU64::new(used), sizes: [0; INLINE_EXTS], group, mask: 0 }
    }

    fn has_inline(&self, slot: usize) -> bool {
        self.mask & (1u8 << slot) != 0
    }

    fn set_inline(&mut self, slot: usize, len: u64) -> u64 {
        let bit = 1u8 << slot;
        let prev = if self.mask & bit != 0 { self.sizes[slot] } else { 0 };
        self.sizes[slot] = len;
        self.mask |= bit;
        prev
    }

    fn remove_inline(&mut self, slot: usize) -> Option<u64> {
        let bit = 1u8 << slot;
        if self.mask & bit == 0 {
            return None;
        }
        self.mask &= !bit;
        let len = self.sizes[slot];
        self.sizes[slot] = 0;
        Some(len)
    }
}

#[derive(Default)]
struct Index {
    /// Primary zero-heap index for standard 32-char hex keys.
    entries: HashMap<KeyBytes, Entry>,
    /// Fallback index for non-standard keys that are not 32-char hex strings.
    fallback_entries: HashMap<String, Entry>,
    /// Overflow file sizes when a cache instance tracks more than `INLINE_EXTS` extensions.
    extra_files: HashMap<(KeyBytes, u8), u64>,
    fallback_extra_files: HashMap<(String, u8), u64>,
    /// Interned group folder names indexed by `Entry::group`.
    groups: Vec<String>,
    group_ids: HashMap<String, u32>,
    /// Interned extension names; indices `0..INLINE_EXTS` are stored inline in `Entry`.
    exts: Vec<String>,
    /// Every file's size, together.
    total: u64,
    /// Incremented on `clear()` so a concurrent `put` drops its stale file.
    clear_gen: u64,
    /// Per-key invalidation generation so forgetting one key does not discard unrelated writes.
    key_gen: HashMap<KeyBytes, u64>,
    fallback_key_gen: HashMap<String, u64>,
    /// Per-group invalidation generation so forgetting one group does not discard unrelated writes.
    group_gen: HashMap<String, u64>,
}

impl Index {
    fn total_entries(&self) -> usize {
        self.entries.len() + self.fallback_entries.len()
    }

    fn intern_group(&mut self, group: &str) -> u32 {
        if let Some(&id) = self.group_ids.get(group) {
            return id;
        }
        let id = self.groups.len() as u32;
        self.groups.push(group.to_owned());
        self.group_ids.insert(group.to_owned(), id);
        id
    }

    fn group_name(&self, id: u32) -> &str {
        self.groups[id as usize].as_str()
    }

    fn ext_id(&self, ext: &str) -> Option<u8> {
        self.exts.iter().position(|e| e == ext).and_then(|i| u8::try_from(i).ok())
    }

    fn intern_ext(&mut self, ext: &str) -> Option<u8> {
        if let Some(id) = self.ext_id(ext) {
            return Some(id);
        }
        let id = u8::try_from(self.exts.len()).ok()?;
        self.exts.push(ext.to_owned());
        Some(id)
    }

    fn key_gen_of(&self, key: &str) -> u64 {
        match parse_key(key) {
            Some(k) => self.key_gen.get(&k).copied().unwrap_or(0),
            None => self.fallback_key_gen.get(key).copied().unwrap_or(0),
        }
    }

    fn bump_key_gen(&mut self, key: &str) {
        if let Some(k) = parse_key(key) {
            if self.key_gen.len() >= MAX_GEN_KEYS && !self.key_gen.contains_key(&k) {
                self.clear_gen = self.clear_gen.wrapping_add(1);
                self.key_gen.clear();
                self.fallback_key_gen.clear();
            }
            let g = self.key_gen.entry(k).or_default();
            *g = g.wrapping_add(1);
        } else {
            if self.fallback_key_gen.len() >= MAX_GEN_KEYS && !self.fallback_key_gen.contains_key(key) {
                self.clear_gen = self.clear_gen.wrapping_add(1);
                self.key_gen.clear();
                self.fallback_key_gen.clear();
            }
            let g = self.fallback_key_gen.entry(key.to_owned()).or_default();
            *g = g.wrapping_add(1);
        }
    }

    fn bump_group_gen(&mut self, group: &str) {
        if self.group_gen.len() >= MAX_GEN_GROUPS && !self.group_gen.contains_key(group) {
            self.clear_gen = self.clear_gen.wrapping_add(1);
            self.group_gen.clear();
        }
        let g = self.group_gen.entry(group.to_owned()).or_default();
        *g = g.wrapping_add(1);
    }

    fn drop_hex_entry(&mut self, root: &Path, key: &KeyBytes, doomed: &mut Vec<PathBuf>) {
        let Some(e) = self.entries.remove(key) else { return };
        let group = self.groups[e.group as usize].as_str();
        let hex = key_to_hex(key);
        let key_str = std::str::from_utf8(&hex).unwrap_or("");
        for slot in 0..INLINE_EXTS {
            if e.has_inline(slot) {
                doomed.push(entry_path(root, group, key_str, &self.exts[slot]));
                self.total = self.total.saturating_sub(e.sizes[slot]);
            }
        }
        if !self.extra_files.is_empty() {
            let extra_exts: Vec<(u8, u64)> = self
                .extra_files
                .iter()
                .filter(|((k, _), _)| k == key)
                .map(|(&(_, ext_id), &len)| (ext_id, len))
                .collect();
            for (ext_id, len) in extra_exts {
                self.extra_files.remove(&(*key, ext_id));
                doomed.push(entry_path(root, group, key_str, &self.exts[ext_id as usize]));
                self.total = self.total.saturating_sub(len);
            }
        }
    }

    fn drop_fallback_entry(&mut self, root: &Path, key: &str, doomed: &mut Vec<PathBuf>) {
        let Some(e) = self.fallback_entries.remove(key) else { return };
        let group = self.groups[e.group as usize].as_str();
        for slot in 0..INLINE_EXTS {
            if e.has_inline(slot) {
                doomed.push(entry_path(root, group, key, &self.exts[slot]));
                self.total = self.total.saturating_sub(e.sizes[slot]);
            }
        }
        if !self.fallback_extra_files.is_empty() {
            let extra_exts: Vec<(u8, u64)> = self
                .fallback_extra_files
                .iter()
                .filter(|((k, _), _)| k == key)
                .map(|(&(_, ext_id), &len)| (ext_id, len))
                .collect();
            for (ext_id, len) in extra_exts {
                self.fallback_extra_files.remove(&(key.to_owned(), ext_id));
                doomed.push(entry_path(root, group, key, &self.exts[ext_id as usize]));
                self.total = self.total.saturating_sub(len);
            }
        }
    }
}

pub struct DiskCache {
    root: PathBuf,
    budget: u64,
    max_entries: usize,
    clock: AtomicU64,
    index: RwLock<Index>,
}

/// The key of `bytes` (a path's, a folder's, a picture's): the first half of their SHA-256, in
/// hex. Half keeps a kept file's path well inside Windows' 260 characters (a group and a key in
/// one name) with no collision in sight.
pub fn key(bytes: &[u8]) -> String {
    let mut raw = [0u8; 16];
    raw.copy_from_slice(&Sha256::digest(bytes)[..16]);
    let hex = key_to_hex(&raw);
    String::from_utf8(hex.to_vec()).unwrap_or_default()
}

/// The key of a path, as the system spells it.
pub fn path_key(path: &Path) -> String {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        key(&path.as_os_str().encode_wide().flat_map(u16::to_le_bytes).collect::<Vec<_>>())
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::ffi::OsStrExt;
        key(path.as_os_str().as_bytes())
    }
}

/// Where entry `key`'s `ext` file is kept in `group`.
fn entry_path(root: &Path, group: &str, key: &str, ext: &str) -> PathBuf {
    let mut name = String::with_capacity(key.len() + 1 + ext.len());
    name.push_str(key);
    name.push('.');
    name.push_str(ext);
    root.join(group).join(name)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_key(s: &str) -> Option<KeyBytes> {
    let b = s.as_bytes();
    if b.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(b[i * 2])?;
        let lo = hex_nibble(b[i * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn key_to_hex(key: &KeyBytes) -> [u8; 32] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; 32];
    for (i, &b) in key.iter().enumerate() {
        out[i * 2] = HEX[(b >> 4) as usize];
        out[i * 2 + 1] = HEX[(b & 0x0f) as usize];
    }
    out
}

impl DiskCache {
    fn read_ix(&self) -> std::sync::RwLockReadGuard<'_, Index> {
        self.index.read().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_ix(&self) -> std::sync::RwLockWriteGuard<'_, Index> {
        self.index.write().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// The cache kept in `root`: its listing read now (a worker's: a few thousand names).
    pub fn open(root: PathBuf, budget: u64, max_entries: usize) -> Self {
        let mut index = Index::default();
        let mut max_time = 0u64;
        let time = |m: &std::fs::Metadata| {
            m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |t| t.as_secs())
        };
        for group in std::fs::read_dir(&root).into_iter().flatten().flatten() {
            let gname = group.file_name().to_string_lossy().into_owned();
            let mut group_id = None;
            for f in std::fs::read_dir(group.path()).into_iter().flatten().flatten() {
                let Ok(m) = f.metadata() else { continue };
                let name = f.file_name().to_string_lossy().into_owned();
                if name.ends_with(".tmp") {
                    let _ = std::fs::remove_file(f.path());
                    continue;
                }
                let Some((k, ext)) = name.split_once('.') else { continue };
                if ext.contains('.') {
                    continue;
                }
                let Some(k_bytes) = parse_key(k) else { continue };
                let Some(ext_id) = index.intern_ext(ext) else { continue };
                let gid = *group_id.get_or_insert_with(|| index.intern_group(&gname));
                let t = time(&m);
                let len = m.len();
                index.total += len;
                max_time = max_time.max(t);
                let e = index.entries.entry(k_bytes).or_insert_with(|| Entry::new(gid, 0));
                if (ext_id as usize) < INLINE_EXTS {
                    e.set_inline(ext_id as usize, len);
                } else {
                    index.extra_files.insert((k_bytes, ext_id), len);
                }
                let prev = e.used.load(Ordering::Relaxed);
                if t > prev {
                    e.used.store(t, Ordering::Relaxed);
                }
            }
        }
        let cache = DiskCache { root, budget, max_entries, clock: AtomicU64::new(max_time), index: RwLock::new(index) };
        let doomed = cache.trim_locked(&mut cache.write_ix());
        remove_files(doomed);
        cache
    }

    /// Where entry `key`'s `ext` file is, if it is kept; reading it is use.
    pub fn find(&self, key: &str, ext: &str) -> Option<PathBuf> {
        let ix = self.read_ix();
        let ext_id = ix.ext_id(ext)?;
        if let Some(k) = parse_key(key) {
            let e = ix.entries.get(&k)?;
            let present = if (ext_id as usize) < INLINE_EXTS {
                e.has_inline(ext_id as usize)
            } else {
                ix.extra_files.contains_key(&(k, ext_id))
            };
            present.then_some(())?;
            e.used.store(self.tick(), Ordering::Relaxed);
            return Some(entry_path(&self.root, ix.group_name(e.group), key, ext));
        }
        let e = ix.fallback_entries.get(key)?;
        let present = if (ext_id as usize) < INLINE_EXTS {
            e.has_inline(ext_id as usize)
        } else {
            ix.fallback_extra_files.contains_key(&(key.to_owned(), ext_id))
        };
        present.then_some(())?;
        e.used.store(self.tick(), Ordering::Relaxed);
        Some(entry_path(&self.root, ix.group_name(e.group), key, ext))
    }

    /// Keeps entry `key`'s `ext` file in `group`: written whole or not at all. An entry kept in
    /// another group moves (its old files go).
    pub fn put(&self, group: &str, key: &str, ext: &str, bytes: &[u8]) -> std::io::Result<()> {
        let (clear_gen, group_gen, key_gen) = {
            let ix = self.read_ix();
            (ix.clear_gen, ix.group_gen.get(group).copied().unwrap_or(0), ix.key_gen_of(key))
        };
        std::fs::create_dir_all(self.root.join(group))?;
        let path = entry_path(&self.root, group, key, ext);
        crate::files::write_atomic(&path, bytes)?;
        let doomed = {
            let mut ix = self.write_ix();
            let cur_group_gen = ix.group_gen.get(group).copied().unwrap_or(0);
            let cur_key_gen = ix.key_gen_of(key);
            if ix.clear_gen != clear_gen || cur_group_gen != group_gen || cur_key_gen != key_gen {
                let _ = std::fs::remove_file(&path);
                return Ok(());
            }
            let Some(ext_id) = ix.intern_ext(ext) else {
                let _ = std::fs::remove_file(&path);
                return Ok(());
            };
            let gid = ix.intern_group(group);
            let clock = self.tick();
            let len = bytes.len() as u64;
            let mut doomed = Vec::new();
            if let Some(k) = parse_key(key) {
                if ix.entries.get(&k).is_some_and(|e| e.group != gid) {
                    ix.drop_hex_entry(&self.root, &k, &mut doomed);
                }
                let was = {
                    let e = ix.entries.entry(k).or_insert_with(|| Entry::new(gid, clock));
                    e.used.store(clock, Ordering::Relaxed);
                    if (ext_id as usize) < INLINE_EXTS {
                        e.set_inline(ext_id as usize, len)
                    } else {
                        ix.extra_files.insert((k, ext_id), len).unwrap_or(0)
                    }
                };
                ix.total = ix.total.saturating_sub(was).saturating_add(len);
            } else {
                if ix.fallback_entries.get(key).is_some_and(|e| e.group != gid) {
                    ix.drop_fallback_entry(&self.root, key, &mut doomed);
                }
                let was = {
                    let e = ix.fallback_entries.entry(key.to_owned()).or_insert_with(|| Entry::new(gid, clock));
                    e.used.store(clock, Ordering::Relaxed);
                    if (ext_id as usize) < INLINE_EXTS {
                        e.set_inline(ext_id as usize, len)
                    } else {
                        ix.fallback_extra_files.insert((key.to_owned(), ext_id), len).unwrap_or(0)
                    }
                };
                ix.total = ix.total.saturating_sub(was).saturating_add(len);
            }
            doomed.extend(self.trim_locked(&mut ix));
            doomed
        };
        remove_files(doomed);
        Ok(())
    }

    /// Entry `key`'s files go.
    pub fn forget(&self, key: &str) {
        let mut doomed = Vec::new();
        {
            let mut ix = self.write_ix();
            ix.bump_key_gen(key);
            if let Some(k) = parse_key(key) {
                ix.drop_hex_entry(&self.root, &k, &mut doomed);
            } else {
                ix.drop_fallback_entry(&self.root, key, &mut doomed);
            }
        }
        remove_files(doomed);
    }

    /// One file of entry `key` goes (the others stay).
    pub fn forget_file(&self, key: &str, ext: &str) {
        let mut doomed = Vec::new();
        {
            let mut ix = self.write_ix();
            let ix = &mut *ix;
            ix.bump_key_gen(key);
            let Some(ext_id) = ix.ext_id(ext) else { return };
            if let Some(k) = parse_key(key) {
                let (removed_len, group_id, is_empty) = {
                    let Some(e) = ix.entries.get_mut(&k) else { return };
                    let len = if (ext_id as usize) < INLINE_EXTS {
                        e.remove_inline(ext_id as usize)
                    } else {
                        ix.extra_files.remove(&(k, ext_id))
                    };
                    let Some(len) = len else { return };
                    let empty = e.mask == 0 && !ix.extra_files.keys().any(|(ek, _)| ek == &k);
                    (len, e.group, empty)
                };
                doomed.push(entry_path(&self.root, ix.group_name(group_id), key, ext));
                ix.total = ix.total.saturating_sub(removed_len);
                if is_empty {
                    ix.entries.remove(&k);
                }
            } else {
                let (removed_len, group_id, is_empty) = {
                    let Some(e) = ix.fallback_entries.get_mut(key) else { return };
                    let len = if (ext_id as usize) < INLINE_EXTS {
                        e.remove_inline(ext_id as usize)
                    } else {
                        ix.fallback_extra_files.remove(&(key.to_owned(), ext_id))
                    };
                    let Some(len) = len else { return };
                    let empty = e.mask == 0 && !ix.fallback_extra_files.keys().any(|(ek, _)| ek == key);
                    (len, e.group, empty)
                };
                doomed.push(entry_path(&self.root, ix.group_name(group_id), key, ext));
                ix.total = ix.total.saturating_sub(removed_len);
                if is_empty {
                    ix.fallback_entries.remove(key);
                }
            }
        }
        remove_files(doomed);
    }

    /// Every entry of `group` goes.
    pub fn forget_group(&self, group: &str) {
        let mut doomed = Vec::new();
        {
            let mut ix = self.write_ix();
            ix.bump_group_gen(group);
            let Some(&gid) = ix.group_ids.get(group) else { return };
            let keys: Vec<KeyBytes> = ix.entries.iter().filter(|(_, e)| e.group == gid).map(|(&k, _)| k).collect();
            for k in keys {
                ix.drop_hex_entry(&self.root, &k, &mut doomed);
            }
            if !ix.fallback_entries.is_empty() {
                let fkeys: Vec<String> =
                    ix.fallback_entries.iter().filter(|(_, e)| e.group == gid).map(|(k, _)| k.clone()).collect();
                for k in fkeys {
                    ix.drop_fallback_entry(&self.root, &k, &mut doomed);
                }
            }
        }
        remove_files(doomed);
    }

    /// Everything goes: renames the folder under the lock and removes it outside.
    pub fn clear(&self) {
        let (old, trash) = {
            let mut ix = self.write_ix();
            let next_clear = ix.clear_gen.wrapping_add(1);
            let old = std::mem::replace(&mut *ix, Index { clear_gen: next_clear, ..Default::default() });
            let trash = if self.root.exists() {
                let name = self.root.file_name().unwrap_or_default().to_string_lossy();
                let stamp = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
                let renamed = self.root.with_file_name(format!("{name}.clearing-{next_clear}-{stamp}"));
                match std::fs::rename(&self.root, &renamed) {
                    Ok(()) => Some(renamed),
                    Err(_) => Some(self.root.clone()),
                }
            } else {
                None
            };
            (old, trash)
        };
        drop(old);
        if let Some(dir) = trash {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Over the budget or the count: the least recently used entries go, down to nine tenths
    /// of both (a cache at its edge does not trim at every write). Files are returned so callers
    /// remove them outside the lock.
    fn trim_locked(&self, ix: &mut Index) -> Vec<PathBuf> {
        let mut doomed = Vec::new();
        if ix.total <= self.budget && ix.total_entries() <= self.max_entries {
            return doomed;
        }
        let (budget, count) = (self.budget / 10 * 9, self.max_entries / 10 * 9);
        if ix.fallback_entries.is_empty() {
            let mut order: Vec<(u64, KeyBytes)> =
                ix.entries.iter().map(|(&k, e)| (e.used.load(Ordering::Relaxed), k)).collect();
            order.sort_unstable();
            for (_, k) in order {
                if ix.total <= budget && ix.total_entries() <= count {
                    break;
                }
                ix.drop_hex_entry(&self.root, &k, &mut doomed);
            }
            return doomed;
        }
        enum OrderKey {
            Hex(KeyBytes),
            Text(String),
        }
        let mut order: Vec<(u64, OrderKey)> = ix
            .entries
            .iter()
            .map(|(&k, e)| (e.used.load(Ordering::Relaxed), OrderKey::Hex(k)))
            .chain(ix.fallback_entries.iter().map(|(k, e)| (e.used.load(Ordering::Relaxed), OrderKey::Text(k.clone()))))
            .collect();
        order.sort_unstable_by_key(|(t, _)| *t);
        for (_, k) in order {
            if ix.total <= budget && ix.total_entries() <= count {
                break;
            }
            match k {
                OrderKey::Hex(h) => ix.drop_hex_entry(&self.root, &h, &mut doomed),
                OrderKey::Text(t) => ix.drop_fallback_entry(&self.root, &t, &mut doomed),
            }
        }
        doomed
    }
}

fn remove_files(paths: Vec<PathBuf>) {
    for p in paths {
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is kept is found again after a restart (from the listing alone); over the budget
    /// the least recently used goes first; a group goes together.
    #[test]
    fn kept_files_survive_a_restart_and_the_budget_takes_the_least_used() {
        let root = std::env::temp_dir().join(format!("np-disk-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let keys: Vec<String> = (0..4).map(|k| key(&[k])).collect();
        {
            let c = DiskCache::open(root.clone(), 1000, 100);
            for (k, g) in keys.iter().zip(["a", "a", "b", "b"]) {
                c.put(g, k, "rec", &[1; 300]).unwrap();
            }
            // Three fit; the fourth put trims to nine tenths: the least recently used goes.
            assert!(c.find(&keys[0], "rec").is_none(), "the oldest went");
            assert!(keys[1..].iter().all(|k| c.find(k, "rec").is_some()));
        }
        let c = DiskCache::open(root.clone(), 1000, 100);
        assert!(keys[1..].iter().all(|k| c.find(k, "rec").is_some()), "found again after a restart");
        assert_eq!(std::fs::read(c.find(&keys[2], "rec").unwrap()).unwrap(), vec![1; 300]);
        c.forget_group("b");
        assert!(c.find(&keys[2], "rec").is_none() && c.find(&keys[3], "rec").is_none());
        assert!(c.find(&keys[1], "rec").is_some(), "another group stays");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn open_removes_leftover_tmp_files() {
        let root = std::env::temp_dir().join(format!("np-disk-cache-tmp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let group = root.join("a");
        std::fs::create_dir_all(&group).unwrap();
        let tmp = group.join(".leftover.tmp");
        std::fs::write(&tmp, b"partial").unwrap();
        let _c = DiskCache::open(root.clone(), 1000, 100);
        assert!(!tmp.exists(), "open must sweep leftover .tmp files");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clear_empties_index_and_files() {
        let root = std::env::temp_dir().join(format!("np-disk-cache-clear-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let k = key(b"item");
        let c = DiskCache::open(root.clone(), 10_000, 100);
        c.put("g", &k, "rec", &[42; 16]).unwrap();
        assert!(c.find(&k, "rec").is_some());
        c.clear();
        assert!(c.find(&k, "rec").is_none());
        assert!(!root.exists());
        c.put("g", &k, "rec", &[7; 8]).unwrap();
        assert!(c.find(&k, "rec").is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn entry_is_compact_and_handles_fallback_keys_and_extra_exts() {
        assert_eq!(std::mem::size_of::<KeyBytes>(), 16);
        assert!(std::mem::size_of::<Entry>() <= 48, "Entry size = {}", std::mem::size_of::<Entry>());
        let root = std::env::temp_dir().join(format!("np-disk-cache-compact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let c = DiskCache::open(root.clone(), 100_000, 100);
        let k = key(b"song");
        for ext in ["song", "album", "thumb", "face", "extra"] {
            c.put("g1", &k, ext, ext.as_bytes()).unwrap();
        }
        assert_eq!(std::fs::read(c.find(&k, "extra").unwrap()).unwrap(), b"extra");
        c.forget_file(&k, "extra");
        assert!(c.find(&k, "extra").is_none());
        assert!(c.find(&k, "song").is_some());
        // Moving between groups removes the old group's files.
        c.put("g2", &k, "song", b"moved").unwrap();
        assert!(c.find(&k, "album").is_none());
        assert_eq!(std::fs::read(c.find(&k, "song").unwrap()).unwrap(), b"moved");
        // Non-hex key uses the fallback map safely.
        c.put("g1", "plain-key", "song", b"fb").unwrap();
        assert_eq!(std::fs::read(c.find("plain-key", "song").unwrap()).unwrap(), b"fb");
        c.forget("plain-key");
        assert!(c.find("plain-key", "song").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
