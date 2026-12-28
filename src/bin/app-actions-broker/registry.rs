//! The apps that offer actions and which of them the person allows.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use app_actions::locale::Locale;
use app_actions::manifest::{Action, Manifest};
use app_actions::{Error, PROVIDER_INTERFACE, Provider1Proxy, provider_path};
use zbus::Connection;
use zbus::fdo::DBusProxy;
use zbus::names::{BusName, OwnedUniqueName, WellKnownName};

use crate::permissions::{Choices, Permissions};

const MANIFEST_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the searches do without an app that did not list its actions.
const SILENCE: Duration = Duration::from_secs(30);

/// What to do with an app that did not list its actions a moment ago.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Silent {
    /// For a call about that app.
    AskAgain,
    /// For a search, which would keep every other app waiting.
    LeaveOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct App {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) icon: Option<String>,
    version: Version,
}

/// Where a file really is and when it changed. Some systems give every file
/// the same date, but a new folder for each version, behind a link.
type Version = (PathBuf, SystemTime);

fn version(path: &Path) -> Option<Version> {
    let changed = fs::metadata(path).and_then(|data| data.modified()).ok()?;
    Some((fs::canonicalize(path).ok()?, changed))
}

/// The apps that offer actions and their manifests, to tell whether they changed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Installed(Vec<(App, Option<Version>)>);

/// A manifest that came over D-Bus.
#[derive(Debug)]
struct Asked {
    version: Version,
    /// The process that gave it.
    owner: OwnedUniqueName,
    manifest: Arc<Manifest>,
}

#[derive(Debug)]
pub(crate) struct Registry {
    pub(crate) locale: Locale,
    pub(crate) permissions: Permissions,
    data_dirs: Vec<PathBuf>,
    asked: Mutex<HashMap<String, Asked>>,
    /// The apps that did not list their actions, and when.
    silent: Mutex<HashMap<String, (Version, Instant)>>,
    /// One question at a time to each app: a launcher searches at every key.
    turns: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Registry {
    pub(crate) fn from_environment() -> Self {
        let base = xdg::BaseDirectories::new();
        Self {
            locale: Locale::from_environment(),
            data_dirs: base.data_home.into_iter().chain(base.data_dirs).collect(),
            permissions: Permissions::new(base.config_dirs),
            asked: Mutex::default(),
            silent: Mutex::default(),
            turns: Mutex::default(),
        }
    }

    pub(crate) fn find(&self, app_id: &str) -> Option<App> {
        WellKnownName::try_from(app_id).ok()?;
        self.data_dirs
            .iter()
            .map(|dir| dir.join("applications").join(format!("{app_id}.desktop")))
            .find(|path| path.is_file())
            .and_then(|path| App::read(app_id, &path, &self.locale))
    }

    pub(crate) fn all(&self) -> Vec<App> {
        let ids: BTreeSet<String> = self
            .data_dirs
            .iter()
            .filter_map(|dir| fs::read_dir(dir.join("applications")).ok())
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                name.strip_suffix(".desktop").map(str::to_owned)
            })
            .collect();
        ids.iter().filter_map(|id| self.find(id)).collect()
    }

    pub(crate) fn everything_installed(&self) -> Installed {
        let with_manifest = |app: App| {
            let manifest = self.manifest_path(&app).and_then(|path| version(&path));
            (app, manifest)
        };
        Installed(self.all().into_iter().map(with_manifest).collect())
    }

    /// Where the files of the apps are installed.
    pub(crate) fn folders(&self) -> impl Iterator<Item = PathBuf> {
        self.data_dirs
            .iter()
            .flat_map(|dir| [dir.join("applications"), dir.join("app-actions")])
    }

    /// The app and whether the person allows it.
    pub(crate) async fn installed(
        &self,
        connection: &Connection,
        app_id: &str,
    ) -> Result<(App, bool), Error> {
        let app = self
            .find(app_id)
            .ok_or_else(|| Error::NotFound(format!("no app “{app_id}” offers actions")))?;
        let allowed = self.choices(connection).await?.allows(app_id);
        Ok((app, allowed))
    }

    pub(crate) async fn choices(&self, connection: &Connection) -> Result<Choices, Error> {
        self.permissions
            .read(connection)
            .await
            .map_err(|error| Error::Failed(format!("the permissions cannot be read: {error}")))
    }

    fn manifest_path(&self, app: &App) -> Option<PathBuf> {
        self.data_dirs
            .iter()
            .map(|dir| dir.join("app-actions").join(format!("{}.json", app.id)))
            .find(|path| path.is_file())
    }

    /// The manifest the app installs, read without starting it.
    pub(crate) fn installed_manifest(&self, app: &App) -> Option<Result<Arc<Manifest>, Error>> {
        let path = self.manifest_path(app)?;
        let text = fs::read_to_string(&path)
            .map_err(|error| Error::Failed(format!("{}: {error}", path.display())));
        Some(text.and_then(|text| parsed(app, &text)))
    }

    pub(crate) async fn manifest(
        &self,
        connection: &Connection,
        app: &App,
        silent: Silent,
    ) -> Result<Arc<Manifest>, Error> {
        let installed = self.installed_manifest(app).transpose()?;
        let Some(installed) = installed else {
            return self.asked_manifest(connection, app, silent).await;
        };
        if !installed.dynamic {
            return Ok(installed);
        }
        Ok(match self.asked_manifest(connection, app, silent).await {
            Ok(more) => Arc::new(installed.with(&more)),
            Err(_already_told) => installed,
        })
    }

    /// The manifest the app tells over D-Bus.
    async fn asked_manifest(
        &self,
        connection: &Connection,
        app: &App,
        silent: Silent,
    ) -> Result<Arc<Manifest>, Error> {
        if let Some(manifest) = self.known(app) {
            return Ok(manifest);
        }
        let turn = Arc::clone(locked(&self.turns).entry(app.id.clone()).or_default());
        let _turn = turn.lock().await;
        // Another call may have asked while this one waited.
        if let Some(manifest) = self.known(app) {
            return Ok(manifest);
        }
        if silent == Silent::LeaveOut && self.is_silent(app) {
            return Err(app.lists_nothing());
        }
        let asking = async {
            let owner = app.start(connection).await?;
            self.ask(connection, app, owner).await
        };
        let answer = tokio::time::timeout(MANIFEST_TIMEOUT, asking)
            .await
            .map_err(|_| app.lists_nothing())
            .flatten();
        if let Err(error) = &answer {
            eprintln!("{} did not list its actions: {error}", app.id);
            let since = (app.version.clone(), Instant::now());
            locked(&self.silent).insert(app.id.clone(), since);
        }
        answer
    }

    fn known(&self, app: &App) -> Option<Arc<Manifest>> {
        let asked = locked(&self.asked);
        let asked = asked.get(&app.id)?;
        (asked.version == app.version).then(|| Arc::clone(&asked.manifest))
    }

    fn is_silent(&self, app: &App) -> bool {
        locked(&self.silent)
            .get(&app.id)
            .is_some_and(|(version, since)| *version == app.version && since.elapsed() < SILENCE)
    }

    /// The app has just started, so it may answer now.
    pub(crate) fn expect_answer(&self, app_id: &str) {
        locked(&self.silent).remove(app_id);
    }

    async fn ask(
        &self,
        connection: &Connection,
        app: &App,
        owner: OwnedUniqueName,
    ) -> Result<Arc<Manifest>, Error> {
        let text = app
            .provider(connection, &owner)
            .await?
            .get_manifest()
            .await?;
        let manifest = parsed(app, &text)?;
        let asked = Asked {
            version: app.version.clone(),
            owner,
            manifest: Arc::clone(&manifest),
        };
        locked(&self.asked).insert(app.id.clone(), asked);
        self.expect_answer(&app.id);
        Ok(manifest)
    }

    /// Refuses when the process that will run `action` declares it in another way than the
    /// one that listed it, as after an update.
    pub(crate) async fn check_unchanged(
        &self,
        connection: &Connection,
        app: &App,
        owner: &OwnedUniqueName,
        action: &Action,
    ) -> Result<(), Error> {
        let same_process = |asked: &Asked| asked.owner == *owner;
        let is_installed = self
            .installed_manifest(app)
            .transpose()?
            .is_some_and(|manifest| manifest.action(&action.id).is_some());
        if is_installed || locked(&self.asked).get(&app.id).is_some_and(same_process) {
            return Ok(());
        }
        let asking = self.ask(connection, app, owner.clone());
        let manifest = tokio::time::timeout(MANIFEST_TIMEOUT, asking)
            .await
            .map_err(|_| app.lists_nothing())??;
        if manifest.action(&action.id) == Some(action) {
            Ok(())
        } else {
            Err(Error::Failed(format!(
                "{} changed the action “{}” since it was listed; describe it again before running it",
                app.name, action.id
            )))
        }
    }

    pub(crate) fn forget_asked(&self) {
        locked(&self.asked).clear();
        locked(&self.silent).clear();
    }
}

fn locked<T>(shared: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

fn parsed(app: &App, text: &str) -> Result<Arc<Manifest>, Error> {
    Manifest::parse(text)
        .map(Arc::new)
        .map_err(|error| Error::Failed(format!("the manifest of {}: {error}", app.id)))
}

impl App {
    /// Starts the app if it is not running. The unique name keeps later calls with the
    /// same process.
    pub(crate) async fn start(&self, connection: &Connection) -> Result<OwnedUniqueName, Error> {
        let bus = DBusProxy::new(connection).await?;
        let name = WellKnownName::try_from(self.id.clone())?;
        // The bus only starts names it has a service file for, and says so even when the
        // app is running.
        if let Ok(owner) = bus.get_name_owner(BusName::from(name.clone())).await {
            return Ok(owner);
        }
        bus.start_service_by_name(name.clone(), 0)
            .await
            .map_err(|error| {
                Error::Failed(match error {
                    zbus::fdo::Error::ServiceUnknown(_) => {
                        format!("{} is not open and cannot start on its own", self.name)
                    }
                    error => format!("{} did not start: {error}", self.name),
                })
            })?;
        let owner = bus.get_name_owner(BusName::from(name)).await;
        Ok(owner.map_err(zbus::Error::from)?)
    }

    pub(crate) async fn provider(
        &self,
        connection: &Connection,
        owner: &OwnedUniqueName,
    ) -> zbus::Result<Provider1Proxy<'static>> {
        Provider1Proxy::builder(connection)
            .destination(owner.clone())
            .path(provider_path(&self.id))
            .build()
            .await
    }

    fn lists_nothing(&self) -> Error {
        Error::Failed(format!("{} did not list its actions", self.name))
    }

    fn read(id: &str, path: &Path, locale: &Locale) -> Option<Self> {
        let version = version(path)?;
        let text = fs::read_to_string(path).ok()?;
        let keys = group(&text, "[Desktop Entry]");
        let offers_actions = keys
            .get("Implements")?
            .split(';')
            .any(|interface| interface == PROVIDER_INTERFACE);
        let hidden = keys.get("Hidden") == Some(&"true");
        let name = locale
            .translation("Name", |key| keys.get(key).copied())
            .or_else(|| keys.get("Name").copied());
        (offers_actions && !hidden).then(|| Self {
            id: id.to_owned(),
            name: name.unwrap_or(id).to_owned(),
            icon: keys.get("Icon").map(|&icon| icon.to_owned()),
            version,
        })
    }
}

/// The keys of one group of a file in the format of desktop entries.
pub(crate) fn group<'a>(text: &'a str, name: &str) -> BTreeMap<&'a str, &'a str> {
    text.lines()
        .skip_while(|line| line.trim_end() != name)
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim(), value.trim()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_group_asked_for_is_read() {
        let text = "# x\n[Desktop Entry]\nName = Notes\n[Desktop Action new]\nName=New\n";
        assert_eq!(
            group(text, "[Desktop Entry]"),
            BTreeMap::from([("Name", "Notes")])
        );
    }
}
