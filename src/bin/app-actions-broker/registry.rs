//! The apps that offer actions and which of them the person allows.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};
use std::{fs, io};

use app_actions::locale::Locale;
use app_actions::manifest::{Action, Manifest};
use app_actions::{Error, PROVIDER_INTERFACE, Provider1Proxy, provider_path};
use zbus::Connection;
use zbus::fdo::DBusProxy;
use zbus::names::{BusName, OwnedUniqueName, WellKnownName};

const MANIFEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub(crate) struct App {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) icon: Option<String>,
    version: Version,
}

/// Where the desktop entry really is and when it changed. Some systems give every file
/// the same date, but a new folder for each version, behind a link.
type Version = (PathBuf, SystemTime);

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
    data_dirs: Vec<PathBuf>,
    allowed_file: PathBuf,
    /// The apps the person said no to or turned off.
    refused_file: PathBuf,
    asked: Mutex<HashMap<String, Asked>>,
}

impl Registry {
    pub(crate) fn from_environment() -> io::Result<Self> {
        let base = xdg::BaseDirectories::new();
        let config = base
            .config_home
            .ok_or_else(|| io::Error::other("neither XDG_CONFIG_HOME nor HOME is set"))?;
        Ok(Self {
            locale: Locale::from_environment(),
            data_dirs: base.data_home.into_iter().chain(base.data_dirs).collect(),
            allowed_file: config.join("app-actions/allowed"),
            refused_file: config.join("app-actions/refused"),
            asked: Mutex::default(),
        })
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

    pub(crate) fn allowed(&self) -> io::Result<BTreeSet<String>> {
        listed(&self.allowed_file)
    }

    pub(crate) fn refused(&self) -> io::Result<BTreeSet<String>> {
        listed(&self.refused_file)
    }

    /// Keeps what the person chose, yes or no.
    pub(crate) fn set_allowed(&self, app_id: &str, allow: bool) -> io::Result<()> {
        for (file, listed_there) in [(&self.allowed_file, allow), (&self.refused_file, !allow)] {
            let mut apps = listed(file)?;
            let changed = if listed_there {
                apps.insert(app_id.to_owned())
            } else {
                apps.remove(app_id)
            };
            if changed {
                write_list(file, apps)?;
            }
        }
        Ok(())
    }

    /// The app and whether the person allows it.
    pub(crate) fn installed(&self, app_id: &str) -> Result<(App, bool), Error> {
        let app = self
            .find(app_id)
            .ok_or_else(|| Error::NotFound(format!("no app “{app_id}” offers actions")))?;
        let allowed = self
            .allowed()
            .map_err(|error| Error::Failed(format!("the permissions cannot be read: {error}")))?;
        let allowed = allowed.contains(app_id);
        Ok((app, allowed))
    }

    /// The manifest the app installs, read without starting it.
    pub(crate) fn installed_manifest(&self, app: &App) -> Option<Result<Arc<Manifest>, Error>> {
        let path = self
            .data_dirs
            .iter()
            .map(|dir| dir.join("app-actions").join(format!("{}.json", app.id)))
            .find(|path| path.is_file())?;
        let text = fs::read_to_string(&path)
            .map_err(|error| Error::Failed(format!("{}: {error}", path.display())));
        Some(text.and_then(|text| parsed(app, &text)))
    }

    pub(crate) async fn manifest(
        &self,
        connection: &Connection,
        app: &App,
    ) -> Result<Arc<Manifest>, Error> {
        if let Some(manifest) = self.installed_manifest(app) {
            return manifest;
        }
        if let Some(asked) = self.asked().get(&app.id)
            && asked.version == app.version
        {
            return Ok(Arc::clone(&asked.manifest));
        }
        let asking = async {
            let owner = app.start(connection).await?;
            self.ask(connection, app, owner).await
        };
        tokio::time::timeout(MANIFEST_TIMEOUT, asking)
            .await
            .map_err(|_| app.lists_nothing())?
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
        self.asked().insert(app.id.clone(), asked);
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
        if self.installed_manifest(app).is_some()
            || self.asked().get(&app.id).is_some_and(same_process)
        {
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
        self.asked().clear();
    }

    fn asked(&self) -> std::sync::MutexGuard<'_, HashMap<String, Asked>> {
        self.asked.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn listed(file: &Path) -> io::Result<BTreeSet<String>> {
    match fs::read_to_string(file) {
        Ok(text) => Ok(text.lines().map(str::to_owned).collect()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(error) => Err(error),
    }
}

fn write_list(file: &Path, apps: BTreeSet<String>) -> io::Result<()> {
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    let text: String = apps.into_iter().map(|app| app + "\n").collect();
    let written = file.with_extension("new");
    fs::write(&written, text)?;
    fs::rename(written, file)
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
        bus.start_service_by_name(name.clone(), 0)
            .await
            .map_err(|error| Error::Failed(format!("{} did not start: {error}", self.name)))?;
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
        let changed = fs::metadata(path).and_then(|data| data.modified()).ok()?;
        let version = (fs::canonicalize(path).ok()?, changed);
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
