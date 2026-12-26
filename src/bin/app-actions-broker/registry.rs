//! The apps that offer actions and which of them the person allows.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};
use std::{fs, io};

use app_actions::locale::Locale;
use app_actions::manifest::Manifest;
use app_actions::{Error, PROVIDER_INTERFACE, Provider1Proxy, provider_path};
use zbus::Connection;
use zbus::names::WellKnownName;

const MANIFEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub(crate) struct App {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) icon: Option<String>,
    changed: SystemTime,
}

#[derive(Debug)]
pub(crate) struct Registry {
    pub(crate) locale: Locale,
    data_dirs: Vec<PathBuf>,
    allowed_file: PathBuf,
    /// Manifests that came over D-Bus, with the time their desktop entry had then.
    asked: Mutex<HashMap<String, (SystemTime, Arc<Manifest>)>>,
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
        match fs::read_to_string(&self.allowed_file) {
            Ok(text) => Ok(text.lines().map(str::to_owned).collect()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeSet::new()),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn set_allowed(&self, app_id: &str, allow: bool) -> io::Result<()> {
        let mut allowed = self.allowed()?;
        if allow {
            allowed.insert(app_id.to_owned());
        } else {
            allowed.remove(app_id);
        }
        if let Some(dir) = self.allowed_file.parent() {
            fs::create_dir_all(dir)?;
        }
        let text = allowed.into_iter().collect::<Vec<_>>().join("\n") + "\n";
        let written = self.allowed_file.with_extension("new");
        fs::write(&written, text)?;
        fs::rename(written, &self.allowed_file)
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
        if let Some((changed, manifest)) = self.asked().get(&app.id)
            && *changed == app.changed
        {
            return Ok(Arc::clone(manifest));
        }
        let provider = Provider1Proxy::builder(connection)
            .destination(app.id.as_str())
            .path(provider_path(&app.id))
            .build()
            .await?;
        let text = tokio::time::timeout(MANIFEST_TIMEOUT, provider.get_manifest())
            .await
            .map_err(|_| Error::Failed(format!("{} did not list its actions", app.name)))??;
        let manifest = parsed(app, &text)?;
        self.asked()
            .insert(app.id.clone(), (app.changed, Arc::clone(&manifest)));
        Ok(manifest)
    }

    pub(crate) fn forget_asked(&self) {
        self.asked().clear();
    }

    fn asked(&self) -> std::sync::MutexGuard<'_, HashMap<String, (SystemTime, Arc<Manifest>)>> {
        self.asked.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn parsed(app: &App, text: &str) -> Result<Arc<Manifest>, Error> {
    Manifest::parse(text)
        .map(Arc::new)
        .map_err(|error| Error::Failed(format!("the manifest of {}: {error}", app.id)))
}

impl App {
    fn read(id: &str, path: &Path, locale: &Locale) -> Option<Self> {
        let changed = fs::metadata(path).and_then(|data| data.modified()).ok()?;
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
            changed,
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
