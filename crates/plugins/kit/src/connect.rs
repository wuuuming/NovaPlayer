//! Single active sign-in session slot shared by service plugins.

/// Holds at most one active connection session keyed by its protocol session id.
pub struct ConnectSlot<S> {
    active: Option<(String, S)>,
}

impl<S> Default for ConnectSlot<S> {
    fn default() -> Self {
        Self { active: None }
    }
}

impl<S> ConnectSlot<S> {
    pub fn begin(&mut self, id: String, state: S) {
        self.active = Some((id, state));
    }

    pub fn get(&self, id: Option<&str>) -> Option<&S> {
        let (active_id, state) = self.active.as_ref()?;
        (id == Some(active_id.as_str())).then_some(state)
    }

    pub fn cancel(&mut self, id: Option<&str>) -> bool {
        if self.active.as_ref().is_some_and(|(active_id, _)| id == Some(active_id.as_str())) {
            self.active = None;
            true
        } else {
            false
        }
    }

    pub fn clear(&mut self) {
        self.active = None;
    }
}
