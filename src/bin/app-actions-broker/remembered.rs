//! The answers the person does not want to give again, in the desktop's permission store.

use zbus::Connection;

const TABLE: &str = "app-actions";
const ALLOWED: &str = "yes";

#[zbus::proxy(
    interface = "org.freedesktop.impl.portal.PermissionStore",
    default_service = "org.freedesktop.impl.portal.PermissionStore",
    default_path = "/org/freedesktop/impl/portal/PermissionStore"
)]
trait PermissionStore {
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

/// Forgets every answer about the actions of an app.
pub(crate) async fn forget(connection: &Connection, app: &str) -> zbus::Result<()> {
    let store = PermissionStoreProxy::new(connection).await?;
    let actions = match store.list(TABLE).await {
        Ok(actions) => actions,
        Err(error) if is_missing(&error) || error.to_string().contains("NotFound") => {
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

fn is_missing(error: &zbus::Error) -> bool {
    error
        .to_string()
        .contains("org.freedesktop.DBus.Error.ServiceUnknown")
}
