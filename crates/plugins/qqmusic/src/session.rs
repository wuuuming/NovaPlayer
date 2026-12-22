//! Retain refresh results while the host keeps sending the original opaque token, and return
//! refreshed serialized credentials so the host can persist them.
use crate::api::{Client, Credential};
use kit::json;
use std::sync::Mutex;

/// Active credential resolution result, carrying `updated` when a refresh just succeeded.
pub struct Resolved {
    pub credential: Credential,
    pub updated: Option<String>,
}

#[derive(Default)]
struct State {
    source_token: Option<String>,
    credential: Option<Credential>,
}

#[derive(Default)]
pub struct Session {
    state: Mutex<State>,
}

impl Session {
    pub fn clear(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.source_token = None;
        s.credential = None;
    }

    pub fn credential(&self, client: &Client, token: Option<&str>) -> Result<Option<Resolved>, String> {
        self.get_with(token, |c| client.refresh(c))
    }

    fn get_with(
        &self,
        token: Option<&str>,
        refresh: impl FnOnce(&Credential) -> Option<Credential>,
    ) -> Result<Option<Resolved>, String> {
        let Some(token) = token else {
            self.clear();
            return Ok(None);
        };
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.source_token.as_deref() != Some(token) {
            let c = Credential::from_json(
                &json::parse(token).map_err(|_| kit::pipe::tr("凭据损坏", "The credentials are damaged"))?,
            );
            if !c.usable() {
                s.source_token = None;
                s.credential = None;
                return Err(kit::pipe::tr("凭据损坏", "The credentials are damaged").into());
            }
            s.source_token = Some(token.to_owned());
            s.credential = Some(c);
        }
        let c = s.credential.clone().ok_or(kit::pipe::tr("凭据损坏", "The credentials are damaged"))?;
        if c.expired() {
            let new = refresh(&c)
                .filter(|c| c.usable() && !c.expired())
                .ok_or(kit::pipe::tr("登录已过期，请重新登录", "The sign-in has expired; connect again"))?;
            let serialized = json::write(&new.to_json());
            s.credential = Some(new.clone());
            return Ok(Some(Resolved { credential: new, updated: Some(serialized) }));
        }
        Ok(Some(Resolved { credential: c, updated: None }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cred_json(musickey: &str, created: u64, expires_in: u64) -> String {
        let c = Credential {
            musicid: 12345,
            musickey: musickey.into(),
            musickey_create_time: created,
            key_expires_in: expires_in,
            ..Default::default()
        };
        json::write(&c.to_json())
    }

    #[test]
    fn expired_credential_returns_updated_payload() {
        let session = Session::default();
        let old = cred_json("expired-key", 1, 1);
        let now = kit::util::now_s();
        let fresh = Credential {
            musicid: 12345,
            musickey: "fresh-key".into(),
            musickey_create_time: now,
            key_expires_in: 3600,
            ..Default::default()
        };
        let resolved = session.get_with(Some(&old), |_| Some(fresh.clone())).unwrap().unwrap();
        assert_eq!(resolved.credential.musickey, "fresh-key");
        let updated = resolved.updated.expect("refresh must return updated_credential");
        assert!(updated.contains("fresh-key"));
        // Subsequent call with the same old token reuses the cached fresh credential without
        // emitting redundant refreshes.
        let again = session.get_with(Some(&old), |_| panic!("should not refresh twice")).unwrap().unwrap();
        assert_eq!(again.credential.musickey, "fresh-key");
        assert!(again.updated.is_none());
    }
}
