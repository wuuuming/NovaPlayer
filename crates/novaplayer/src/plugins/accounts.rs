//! The vault: the credentials a plugin's sign-in returned, opaque to the player, kept in the system's store under
//! `NovaPlayer/<plugin id>`: Windows Credential Manager, or the Secret Service on Linux (over
//! D-Bus). A credential is handed only to the plugin it belongs to.
//!
//! The account name shown in the app menu is kept beside the credential (not secret).

use crate::sync::Locked;
use std::collections::HashMap;
use std::sync::Mutex;

/// What is known of each plugin's account this run, read from the store once.
#[derive(Default)]
enum AccountState {
    #[default]
    Unknown,
    SignedOut,
    SignedIn {
        credential: String,
        name: Option<String>,
    },
}

#[derive(Default)]
struct Known {
    state: AccountState,
    /// Incremented on every `forget` or `save` so an older async `erase` cannot delete a newer login.
    epoch: u64,
}

/// The accounts, one per plugin. One cache for credentials and names, so a sign-out cannot leave
/// a name behind its credential.
///
/// The system's store may wait on the user (a locked keyring's password prompt), so it is read
/// and written only off the UI thread: the views read what is known (`name`), and the store is
/// read at the start (`read`, a task) and written by a sign-in's or a sign-out's task.
#[derive(Default)]
pub struct Accounts {
    known: Mutex<HashMap<String, Known>>,
    /// Serializes OS credential store mutations (`save`, `erase`, `update_credential`) off the
    /// UI thread so a stale write cannot race past a later `delete`.
    store_lock: Mutex<()>,
}

fn target(plugin: &str) -> String {
    format!("NovaPlayer/{plugin}")
}

impl Accounts {
    /// The plugin's credential, if its account is signed in: read from the store the first
    /// time (off the UI thread: a plugin call's task).
    pub fn credential(&self, plugin: &str) -> Option<String> {
        let start_epoch = {
            let map = self.known.locked();
            match map.get(plugin) {
                Some(k) => match &k.state {
                    AccountState::SignedIn { credential, .. } => return Some(credential.clone()),
                    AccountState::SignedOut => return None,
                    AccountState::Unknown => k.epoch,
                },
                None => 0,
            }
        };
        let pair = store::read_pair(&target(plugin));
        let mut map = self.known.locked();
        let entry = map.entry(plugin.to_owned()).or_default();
        if entry.epoch == start_epoch && matches!(entry.state, AccountState::Unknown) {
            entry.state = match pair {
                Some((credential, name)) => AccountState::SignedIn { credential, name },
                None => AccountState::SignedOut,
            };
        }
        match &entry.state {
            AccountState::SignedIn { credential, .. } => Some(credential.clone()),
            _ => None,
        }
    }

    /// Reads the accounts of `plugins` not read yet, credential and name in a single store
    /// lookup per plugin (a task's: the store may wait on the user).
    pub fn read(&self, plugins: &[String]) {
        for p in plugins {
            let start_epoch = {
                let map = self.known.locked();
                match map.get(p) {
                    Some(k) => match &k.state {
                        AccountState::SignedOut => continue,
                        AccountState::SignedIn { name: Some(_), .. } => continue,
                        AccountState::Unknown | AccountState::SignedIn { name: None, .. } => k.epoch,
                    },
                    None => 0,
                }
            };
            let pair = store::read_pair(&target(p));
            let mut map = self.known.locked();
            let entry = map.entry(p.to_owned()).or_default();
            if entry.epoch != start_epoch {
                continue;
            }
            match (&mut entry.state, pair) {
                (AccountState::Unknown, Some((credential, name))) => {
                    entry.state = AccountState::SignedIn { credential, name };
                }
                (AccountState::Unknown, None) => {
                    entry.state = AccountState::SignedOut;
                }
                (AccountState::SignedIn { name: slot @ None, .. }, Some((_, name))) => {
                    *slot = name;
                }
                _ => {}
            }
        }
    }

    /// Keeps `credential` for `plugin` (and the account's display name). A sign-in's task.
    /// If `forget` runs concurrently while the store write is in flight, the stale write is
    /// removed immediately and cached state stays signed out.
    pub fn save(&self, plugin: &str, credential: &str, account: &str) -> Result<(), String> {
        let start_epoch = self.known.locked().get(plugin).map_or(0, |k| k.epoch);
        let _io = self.store_lock.locked();
        if self.known.locked().get(plugin).is_some_and(|k| k.epoch != start_epoch) {
            return Ok(());
        }
        let target = target(plugin);
        store::write(&target, account, credential)?;
        let mut map = self.known.locked();
        if map.get(plugin).is_some_and(|k| k.epoch != start_epoch) {
            drop(map);
            store::delete(&target);
            return Ok(());
        }
        let next_epoch = start_epoch.wrapping_add(1);
        let known = Known {
            state: AccountState::SignedIn { credential: credential.to_owned(), name: Some(account.to_owned()) },
            epoch: next_epoch,
        };
        map.insert(plugin.to_owned(), known);
        Ok(())
    }

    /// Persists a refreshed credential returned by a plugin only when `expected_old` still
    /// matches the current signed-in credential and no sign-out/sign-in superseded it.
    pub fn update_credential(&self, plugin: &str, expected_old: &str, new_credential: &str) -> Result<bool, String> {
        if new_credential.is_empty() || new_credential == expected_old {
            return Ok(false);
        }
        let (start_epoch, account) = {
            let map = self.known.locked();
            match map.get(plugin) {
                Some(Known { state: AccountState::SignedIn { credential, name }, epoch })
                    if credential == expected_old =>
                {
                    (*epoch, name.clone().unwrap_or_default())
                }
                _ => return Ok(false),
            }
        };
        let _io = self.store_lock.locked();
        {
            let map = self.known.locked();
            match map.get(plugin) {
                Some(Known { state: AccountState::SignedIn { credential, .. }, epoch })
                    if *epoch == start_epoch && credential == expected_old => {}
                _ => return Ok(false),
            }
        }
        let target = target(plugin);
        store::write(&target, &account, new_credential)?;
        let mut map = self.known.locked();
        if map.get(plugin).is_some_and(|k| k.epoch != start_epoch) {
            drop(map);
            store::delete(&target);
            return Ok(false);
        }
        let known = Known {
            state: AccountState::SignedIn { credential: new_credential.to_owned(), name: Some(account) },
            epoch: start_epoch.wrapping_add(1),
        };
        map.insert(plugin.to_owned(), known);
        Ok(true)
    }

    /// The plugin's account is gone for everyone at once (a sign-out); `erase` takes it out of
    /// the store after. Returns `(epoch, known)` where `known` is the credential as known (`None`
    /// when it was never read).
    pub fn forget(&self, plugin: &str) -> (u64, Option<Option<String>>) {
        let mut map = self.known.locked();
        let next_epoch = map.get(plugin).map_or(1, |k| k.epoch.wrapping_add(1));
        let gone = Known { state: AccountState::SignedOut, epoch: next_epoch };
        let prev = map.insert(plugin.to_owned(), gone).and_then(|k| match k.state {
            AccountState::Unknown => None,
            AccountState::SignedOut => Some(None),
            AccountState::SignedIn { credential, .. } => Some(Some(credential)),
        });
        (next_epoch, prev)
    }

    /// Takes `plugin`'s account out of the store (a sign-out's task) only if no newer sign-in has
    /// replaced `epoch`: returns the credential it held for the plugin's `connect.end`.
    pub fn erase(&self, plugin: &str, epoch: u64, known: Option<Option<String>>) -> Option<String> {
        let target = target(plugin);
        let _io = self.store_lock.locked();
        let credential = known.unwrap_or_else(|| store::read(&target));
        let still_current = self.known.locked().get(plugin).is_none_or(|k| k.epoch == epoch);
        if still_current {
            store::delete(&target);
        }
        credential
    }

    /// The signed-in account's name, for display, as read so far: never the store.
    pub fn name(&self, plugin: &str) -> Option<String> {
        let map = self.known.locked();
        match &map.get(plugin)?.state {
            AccountState::SignedIn { name, .. } => name.clone(),
            AccountState::Unknown | AccountState::SignedOut => None,
        }
    }
}

/// The system's store. Tests never reach it: under `cfg(test)` or `test-support`, `store` is an in-memory map.
#[cfg(windows)]
#[cfg_attr(any(test, feature = "test-support"), allow(dead_code))]
mod os_store {
    use windows::core::{HSTRING, PWSTR};
    use windows::Win32::Security::Credentials::*;

    /// Reads both the credential blob and the user name in a single `CredReadW` call.
    pub fn read_pair(target: &str) -> Option<(String, Option<String>)> {
        // SAFETY: on success CredReadW points `p` at a credential it allocated, read here and
        // freed once; its blob holds `CredentialBlobSize` bytes (an empty one may be null, so it
        // is not read) and UserName is a NUL-terminated string inside the credential. The target
        // is a live HSTRING for the call.
        unsafe {
            let mut p: *mut CREDENTIALW = std::ptr::null_mut();
            CredReadW(&HSTRING::from(target), CRED_TYPE_GENERIC, 0, &mut p).ok()?;
            let c = &*p;
            let b = match c.CredentialBlobSize as usize {
                0 => &[][..],
                n => std::slice::from_raw_parts(c.CredentialBlob, n),
            };
            let token = String::from_utf8(b.to_vec()).ok();
            let user = c.UserName.to_string().ok().filter(|u| !u.is_empty());
            CredFree(p as *const _);
            token.map(|t| (t, user))
        }
    }

    pub fn read(target: &str) -> Option<String> {
        read_pair(target).map(|(t, _)| t)
    }

    pub fn write(target: &str, user: &str, credential: &str) -> Result<(), String> {
        let mut t: Vec<u16> = target.encode_utf16().chain([0]).collect();
        let mut u: Vec<u16> = user.encode_utf16().chain([0]).collect();
        let mut blob = credential.as_bytes().to_vec();
        let c = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(t.as_mut_ptr()),
            UserName: PWSTR(u.as_mut_ptr()),
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..Default::default()
        };
        // SAFETY: `t` and `u` are NUL-terminated and `blob` holds `CredentialBlobSize` bytes; all
        // outlive the call, which copies them.
        unsafe { CredWriteW(&c, 0) }.map_err(|e| novaui::i18n::t("err.sign-in-save", &[("e", &e.to_string())]))
    }

    pub fn delete(target: &str) {
        // SAFETY: the target is a live HSTRING for the call.
        unsafe {
            let _ = CredDeleteW(&HSTRING::from(target), CRED_TYPE_GENERIC, 0);
        }
    }
}

/// The freedesktop Secret Service, spoken to over D-Bus (KWallet, GNOME Keyring, KeePassXC all
/// offer it): no helper program needed. Items carry the attributes `service` and `kind`, as
/// `secret-tool` wrote them before.
#[cfg(not(windows))]
#[cfg_attr(any(test, feature = "test-support"), allow(dead_code))]
mod os_store {
    use secret_service::blocking::SecretService;
    use secret_service::EncryptionType;
    use std::collections::HashMap;

    fn attrs<'a>(target: &'a str, kind: &'a str) -> HashMap<&'a str, &'a str> {
        HashMap::from([("service", target), ("kind", kind)])
    }

    fn connect() -> Result<SecretService<'static>, String> {
        SecretService::connect(EncryptionType::Dh)
            .map_err(|e| novaui::i18n::t("err.no-secret-service", &[("e", &e.to_string())]))
    }

    fn lookup(target: &str, kind: &str) -> Option<String> {
        let ss = connect().ok()?;
        let found = ss.search_items(attrs(target, kind)).ok()?;
        let item = match found.unlocked.into_iter().next() {
            Some(i) => i,
            None => {
                let i = found.locked.into_iter().next()?;
                i.unlock().ok()?;
                i
            }
        };
        String::from_utf8(item.get_secret().ok()?).ok().filter(|s| !s.is_empty())
    }

    pub fn read(target: &str) -> Option<String> {
        lookup(target, "token")
    }

    pub fn user(target: &str) -> Option<String> {
        lookup(target, "account")
    }

    pub fn read_pair(target: &str) -> Option<(String, Option<String>)> {
        let token = read(target)?;
        let account = user(target);
        Some((token, account))
    }

    fn store(target: &str, kind: &str, value: &str) -> Result<(), String> {
        let ss = connect()?;
        // A desktop whose keyring was never set up has no collection at all (KWallet before its
        // first wallet): one is created, and the keyring asks the user for its password once.
        let c = ss
            .get_default_collection()
            .or_else(|_| ss.get_any_collection())
            .or_else(|_| ss.create_collection("Default", "default"))
            .map_err(|e| novaui::i18n::t("err.no-keyring", &[("e", &e.to_string())]))?;
        c.ensure_unlocked().map_err(|e| novaui::i18n::t("err.keyring-locked", &[("e", &e.to_string())]))?;
        c.create_item(&format!("{target} ({kind})"), attrs(target, kind), value.as_bytes(), true, "text/plain")
            .map(|_| ())
            .map_err(|e| novaui::i18n::t("err.sign-in-save", &[("e", &e.to_string())]))
    }

    pub fn write(target: &str, user: &str, credential: &str) -> Result<(), String> {
        // The keyring may put up its own prompt (a first wallet's password, an unlock) and wait on
        // the user: the sign-in is not held past two minutes for it.
        let (t, u, k) = (target.to_owned(), user.to_owned(), credential.to_owned());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(store(&t, "token", &k).and_then(|_| store(&t, "account", &u)));
        });
        rx.recv_timeout(std::time::Duration::from_secs(120))
            .unwrap_or_else(|_| Err(novaui::i18n::t("err.keyring-silent", &[])))
    }

    pub fn delete(target: &str) {
        let Ok(ss) = connect() else { return };
        for kind in ["token", "account"] {
            if let Ok(found) = ss.search_items(attrs(target, kind)) {
                for i in found.unlocked.into_iter().chain(found.locked) {
                    let _ = i.delete();
                }
            }
        }
    }

    /// Saves, reads and forgets a throwaway entry (run on a Linux desktop by hand).
    #[cfg(test)]
    #[test]
    #[ignore = "L5 manual: a Linux desktop's secret service"]
    fn secret_service_round_trip() {
        let t = "NovaPlayer/test-probe";
        write(t, "测试账号", "credential-123").expect("saved");
        assert_eq!(read(t).as_deref(), Some("credential-123"));
        assert_eq!(user(t).as_deref(), Some("测试账号"));
        delete(t);
        assert_eq!(read(t), None);
    }
}

#[cfg(not(any(test, feature = "test-support")))]
use os_store as store;

/// Every test, the screenshot harness included, gets a vault of its own process: no account
/// left by one run is seen by the next, and no test writes the user's keyring.
#[cfg(any(test, feature = "test-support"))]
mod store {
    use crate::sync::Locked;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// target → (account, credential)
    static VAULT: Mutex<Option<HashMap<String, (String, String)>>> = Mutex::new(None);

    fn with<T>(f: impl FnOnce(&mut HashMap<String, (String, String)>) -> T) -> T {
        f(VAULT.locked().get_or_insert_with(HashMap::new))
    }

    pub fn read_pair(target: &str) -> Option<(String, Option<String>)> {
        with(|v| v.get(target).map(|(u, c)| (c.clone(), (!u.is_empty()).then(|| u.clone()))))
    }

    pub fn read(target: &str) -> Option<String> {
        with(|v| v.get(target).map(|(_, c)| c.clone()))
    }

    #[allow(dead_code)]
    pub fn user(target: &str) -> Option<String> {
        with(|v| v.get(target).map(|(u, _)| u.clone()))
    }

    pub fn write(target: &str, user: &str, credential: &str) -> Result<(), String> {
        with(|v| v.insert(target.to_owned(), (user.to_owned(), credential.to_owned())));
        Ok(())
    }

    pub fn delete(target: &str) {
        with(|v| v.remove(target));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_credential_respects_expected_old_and_forget() {
        let acc = Accounts::default();
        let id = format!("acct-test-{}", std::process::id());
        acc.save(&id, "old-tok", "Alice").unwrap();
        assert_eq!(acc.credential(&id).as_deref(), Some("old-tok"));
        assert!(!acc.update_credential(&id, "wrong-tok", "new-tok").unwrap());
        assert!(acc.update_credential(&id, "old-tok", "new-tok").unwrap());
        assert_eq!(acc.credential(&id).as_deref(), Some("new-tok"));
        assert_eq!(acc.name(&id).as_deref(), Some("Alice"));
        let (epoch, prev) = acc.forget(&id);
        assert_eq!(prev, Some(Some("new-tok".into())));
        assert!(!acc.update_credential(&id, "new-tok", "newer-tok").unwrap());
        assert_eq!(acc.erase(&id, epoch, prev).as_deref(), Some("new-tok"));
        assert_eq!(store::read(&target(&id)), None);
    }

    #[test]
    fn read_loads_credential_and_name_together() {
        let id = format!("acct-pair-{}", std::process::id());
        store::write(&target(&id), "Bob", "tok-bob").unwrap();
        let acc = Accounts::default();
        acc.read(std::slice::from_ref(&id));
        assert_eq!(acc.credential(&id).as_deref(), Some("tok-bob"));
        assert_eq!(acc.name(&id).as_deref(), Some("Bob"));
        store::delete(&target(&id));
    }
}
