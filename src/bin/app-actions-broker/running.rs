//! The invocations in progress and who may follow or cancel them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::Notify;
use zbus::names::OwnedUniqueName;

type Key = (OwnedUniqueName, String);

#[derive(Debug, Default)]
pub(crate) struct Running {
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    calls: HashMap<Key, Call>,
    started: u64,
}

#[derive(Debug)]
struct Call {
    /// The invocation as the provider knows it.
    id: String,
    provider: Option<OwnedUniqueName>,
    cancel: Arc<Notify>,
}

/// Forgets the invocation when dropped.
#[derive(Debug)]
pub(crate) struct Started {
    running: Arc<Running>,
    key: Key,
    pub(crate) id: String,
    pub(crate) cancel: Arc<Notify>,
}

impl Running {
    /// `None` when the client already has a running invocation with that name.
    pub(crate) fn start(
        self: &Arc<Self>,
        client: OwnedUniqueName,
        invocation: &str,
    ) -> Option<Started> {
        let key = (client, invocation.to_owned());
        let mut state = self.state();
        if state.calls.contains_key(&key) {
            return None;
        }
        state.started += 1;
        let id = state.started.to_string();
        let cancel = Arc::new(Notify::new());
        state.calls.insert(
            key.clone(),
            Call {
                id: id.clone(),
                provider: None,
                cancel: Arc::clone(&cancel),
            },
        );
        Some(Started {
            running: Arc::clone(self),
            key,
            id,
            cancel,
        })
    }

    /// Whether the client had such an invocation.
    pub(crate) fn cancel(&self, client: &str, invocation: &str) -> bool {
        self.cancel_where(|(owner, name)| owner.as_str() == client && name == invocation)
    }

    pub(crate) fn cancel_all_of(&self, client: &str) {
        self.cancel_where(|(owner, _)| owner.as_str() == client);
    }

    /// The client and its name for the invocation, if `provider` is the one running it.
    pub(crate) fn follower(&self, provider: &str, id: &str) -> Option<Key> {
        self.state()
            .calls
            .iter()
            .find(|(_, call)| {
                call.id == id
                    && call
                        .provider
                        .as_ref()
                        .is_some_and(|p| p.as_str() == provider)
            })
            .map(|(key, _)| key.clone())
    }

    fn cancel_where(&self, chosen: impl Fn(&Key) -> bool) -> bool {
        let mut any = false;
        for (key, call) in &self.state().calls {
            if chosen(key) {
                call.cancel.notify_one();
                any = true;
            }
        }
        any
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Started {
    pub(crate) fn runs_in(&self, provider: OwnedUniqueName) {
        if let Some(call) = self.running.state().calls.get_mut(&self.key) {
            call.provider = Some(provider);
        }
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        self.running.state().calls.remove(&self.key);
    }
}
