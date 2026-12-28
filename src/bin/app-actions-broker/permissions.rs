//! What the person allows, in the desktop's permission store: which apps may offer their
//! actions, and which actions run without another question.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::{fs, io};

use zbus::Connection;
use zbus::zvariant::OwnedVariant;

const TABLE: &str = "app-actions";
/// The entry with the choice about each app.
const OFFER: &str = "offer";
/// The entry of an app with what each client may use.
const ACCESS: &str = ":access";
const ALLOWED: &str = "yes";
const REFUSED: &str = "no";

#[zbus::proxy(
    interface = "org.freedesktop.impl.portal.PermissionStore",
    default_service = "org.freedesktop.impl.portal.PermissionStore",
    default_path = "/org/freedesktop/impl/portal/PermissionStore"
)]
trait PermissionStore {
    fn lookup(
        &self,
        table: &str,
        id: &str,
    ) -> zbus::Result<(HashMap<String, Vec<String>>, OwnedVariant)>;
    fn get_permission(&self, table: &str, id: &str, app: &str) -> zbus::Result<Vec<String>>;
    fn set_permission(
        &self,
        table: &str,
        create: bool,
        id: &str,
        app: &str,
        permissions: &[&str],
    ) -> zbus::Result<()>;
    fn list(&self, table: &str) -> zbus::Result<Vec<String>>;
    fn delete(&self, table: &str, id: &str) -> zbus::Result<()>;
}

/// Which apps may offer their actions.
#[derive(Debug)]
pub(crate) struct Permissions {
    /// The lists of apps that the system allows from the start.
    defaults: Vec<PathBuf>,
    /// Where there is no store, for as long as this process lives.
    unsaved: Mutex<BTreeMap<String, bool>>,
}

/// The permissions at one moment.
#[derive(Debug)]
pub(crate) struct Choices {
    chosen: BTreeMap<String, bool>,
    defaults: BTreeSet<String>,
}

impl Choices {
    pub(crate) fn allows(&self, app: &str) -> bool {
        let chosen = self.chosen.get(app).copied();
        chosen.unwrap_or_else(|| self.defaults.contains(app))
    }

    /// The person said no or turned the app off.
    pub(crate) fn refuses(&self, app: &str) -> bool {
        self.chosen.get(app) == Some(&false)
    }
}

impl Permissions {
    pub(crate) fn new(config_dirs: impl IntoIterator<Item = PathBuf>) -> Self {
        let list = |dir: PathBuf| dir.join("app-actions/allowed");
        Self {
            defaults: config_dirs.into_iter().map(list).collect(),
            unsaved: Mutex::default(),
        }
    }

    pub(crate) async fn read(&self, connection: &Connection) -> zbus::Result<Choices> {
        let store = PermissionStoreProxy::new(connection).await?;
        let chosen = match store.lookup(TABLE, OFFER).await {
            Ok((apps, _)) => apps
                .into_iter()
                .filter_map(|(app, choice)| match choice.as_slice() {
                    [choice] if choice == ALLOWED => Some((app, true)),
                    [choice] if choice == REFUSED => Some((app, false)),
                    _ => None,
                })
                .collect(),
            Err(error) if is_empty(&error) => BTreeMap::new(),
            Err(error) if is_missing(&error) => self.unsaved().clone(),
            Err(error) => return Err(error),
        };
        Ok(Choices {
            chosen,
            defaults: self.defaults()?,
        })
    }

    /// Says whether the choice was saved. Without a store it is not, and only this process
    /// knows it.
    pub(crate) async fn choose(
        &self,
        connection: &Connection,
        app: &str,
        allow: bool,
    ) -> zbus::Result<bool> {
        let store = PermissionStoreProxy::new(connection).await?;
        let choice = if allow { ALLOWED } else { REFUSED };
        match store
            .set_permission(TABLE, true, OFFER, app, &[choice])
            .await
        {
            Ok(()) => Ok(true),
            Err(error) if is_missing(&error) => {
                self.unsaved().insert(app.to_owned(), allow);
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    fn defaults(&self) -> io::Result<BTreeSet<String>> {
        let mut apps = BTreeSet::new();
        for list in &self.defaults {
            match fs::read_to_string(list) {
                Ok(text) => apps.extend(text.lines().map(|line| line.trim().to_owned())),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(apps)
    }

    fn unsaved(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, bool>> {
        self.unsaved.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Memory {
    Allowed,
    Nothing,
    /// There is no store, so nothing can be remembered.
    Missing,
}

/// One action of one app, as run by one client.
#[derive(Debug)]
pub(crate) struct Remembered {
    store: PermissionStoreProxy<'static>,
    action: String,
    client: String,
}

impl Remembered {
    pub(crate) async fn new(
        connection: &Connection,
        app: &str,
        action: &str,
        client: String,
    ) -> zbus::Result<Self> {
        Ok(Self {
            store: PermissionStoreProxy::new(connection).await?,
            action: format!("{app}/{action}"),
            client,
        })
    }

    pub(crate) async fn read(&self) -> Memory {
        let found = self
            .store
            .get_permission(TABLE, &self.action, &self.client)
            .await;
        match found {
            Ok(found) if found == [ALLOWED] => Memory::Allowed,
            Err(error) if is_missing(&error) => Memory::Missing,
            // The store answers with an error when it has nothing.
            Ok(_) | Err(_) => Memory::Nothing,
        }
    }

    pub(crate) async fn allow(&self) -> zbus::Result<()> {
        self.store
            .set_permission(TABLE, true, &self.action, &self.client, &[ALLOWED])
            .await
    }
}

/// Where the resources one client may use of one app are kept.
#[derive(Debug)]
pub(crate) struct GrantStore {
    store: PermissionStoreProxy<'static>,
    entry: String,
    client: String,
    exists: bool,
}

impl GrantStore {
    /// The store and what it holds.
    pub(crate) async fn open(
        connection: &Connection,
        app: &str,
        client: &str,
    ) -> zbus::Result<(Self, Vec<String>)> {
        let store = PermissionStoreProxy::new(connection).await?;
        // No action can have this name.
        let entry = format!("{app}/{ACCESS}");
        let (saved, exists) = match store.get_permission(TABLE, &entry, client).await {
            Ok(saved) => (saved, true),
            Err(error) if is_missing(&error) => (Vec::new(), false),
            Err(error) if is_empty(&error) => (Vec::new(), true),
            Err(error) => return Err(error),
        };
        let client = client.to_owned();
        Ok((
            Self {
                store,
                entry,
                client,
                exists,
            },
            saved,
        ))
    }

    pub(crate) fn exists(&self) -> bool {
        self.exists
    }

    /// Does nothing without a store: the app asks again the next time.
    pub(crate) async fn save(&self, kept: &[String]) -> zbus::Result<()> {
        if !self.exists {
            return Ok(());
        }
        let kept: Vec<&str> = kept.iter().map(String::as_str).collect();
        self.store
            .set_permission(TABLE, true, &self.entry, &self.client, &kept)
            .await
    }
}

/// Forgets every answer about the actions of an app and what it holds.
pub(crate) async fn forget(connection: &Connection, app: &str) -> zbus::Result<()> {
    let store = PermissionStoreProxy::new(connection).await?;
    let actions = match store.list(TABLE).await {
        Ok(actions) => actions,
        Err(error) if is_missing(&error) || is_empty(&error) => {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let of_app = |action: &&String| action.split_once('/').is_some_and(|(id, _)| id == app);
    for action in actions.iter().filter(of_app) {
        store.delete(TABLE, action).await?;
    }
    Ok(())
}

/// The store answers with an error when it has nothing.
fn is_empty(error: &zbus::Error) -> bool {
    error
        .to_string()
        .contains("org.freedesktop.portal.Error.NotFound")
}

fn is_missing(error: &zbus::Error) -> bool {
    error
        .to_string()
        .contains("org.freedesktop.DBus.Error.ServiceUnknown")
}
