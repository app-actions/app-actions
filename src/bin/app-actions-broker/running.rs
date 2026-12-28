//! The invocations in progress and who may follow or cancel them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::{Notify, watch};
use zbus::names::OwnedUniqueName;

use crate::registry::App;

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
    asking: Option<Arc<Asking>>,
    cancel: Arc<Notify>,
    /// Closed when the invocation ends.
    cancelled: watch::Sender<bool>,
}

/// On whose behalf an app runs an action.
#[derive(Debug)]
pub(crate) struct Asking {
    pub(crate) app: App,
    pub(crate) client_id: String,
    pub(crate) client_name: String,
    pub(crate) process: String,
}

/// An invocation as the app that runs it sees it.
#[derive(Debug)]
pub(crate) struct Ongoing {
    pub(crate) asking: Arc<Asking>,
    cancelled: watch::Receiver<bool>,
}

impl Ongoing {
    /// Waits until the invocation ends or its client cancels it.
    pub(crate) async fn over(&mut self) {
        // An error says that the invocation is gone.
        let _ended = self.cancelled.wait_for(|cancelled| *cancelled).await;
    }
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
                asking: None,
                cancel: Arc::clone(&cancel),
                cancelled: watch::Sender::new(false),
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
            .find(|(_, call)| call.runs_in(provider, id))
            .map(|(key, _)| key.clone())
    }

    /// The invocation, if `provider` is the one running it.
    pub(crate) fn ongoing(&self, provider: &str, id: &str) -> Option<Ongoing> {
        let state = self.state();
        let call = state
            .calls
            .values()
            .find(|call| call.runs_in(provider, id))?;
        Some(Ongoing {
            asking: Arc::clone(call.asking.as_ref()?),
            cancelled: call.cancelled.subscribe(),
        })
    }

    fn cancel_where(&self, chosen: impl Fn(&Key) -> bool) -> bool {
        let mut any = false;
        for (key, call) in &self.state().calls {
            if chosen(key) {
                call.cancel.notify_one();
                call.cancelled.send_replace(true);
                any = true;
            }
        }
        any
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Call {
    fn runs_in(&self, provider: &str, id: &str) -> bool {
        self.id == id
            && self
                .provider
                .as_ref()
                .is_some_and(|running| running.as_str() == provider)
    }
}

impl Started {
    pub(crate) fn runs_in(&self, provider: OwnedUniqueName, asking: Asking) {
        if let Some(call) = self.running.state().calls.get_mut(&self.key) {
            call.provider = Some(provider);
            call.asking = Some(Arc::new(asking));
        }
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        self.running.state().calls.remove(&self.key);
    }
}
