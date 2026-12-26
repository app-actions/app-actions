//! Asks in a dialog of the desktop: the one its portals use for permissions.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use zbus::Connection;
use zbus::{DeserializeDict, ObjectPath, OwnedObjectPath, SerializeDict, Type};

use crate::consent::{Answer, Question};
use crate::registry::group;

const ACCESS: &str = "org.freedesktop.impl.portal.Access";
const GRANTED: u32 = 0;
const REFUSED: u32 = 1;
const REMEMBER: &str = "remember";
/// The GTK dialog takes its title as a format string, so no text of others goes there.
const TITLE: &str = "Allow this?";

/// Id, label, options and initial value; one without options is a check box.
type Choice = (
    &'static str,
    &'static str,
    Vec<(&'static str, &'static str)>,
    &'static str,
);

#[derive(Debug, SerializeDict, Type)]
#[zbus(signature = "a{sv}")]
struct DialogOptions {
    deny_label: &'static str,
    grant_label: &'static str,
    choices: Option<Vec<Choice>>,
}

#[derive(Debug, DeserializeDict, Type)]
#[zbus(signature = "a{sv}")]
struct DialogResults {
    choices: Option<Vec<(String, String)>>,
}

#[zbus::proxy(
    interface = "org.freedesktop.impl.portal.Access",
    default_path = "/org/freedesktop/portal/desktop"
)]
trait Access {
    #[expect(clippy::too_many_arguments, reason = "the signature of the portal")]
    fn access_dialog(
        &self,
        handle: &ObjectPath<'_>,
        app_id: &str,
        parent_window: &str,
        title: &str,
        subtitle: &str,
        body: &str,
        options: DialogOptions,
    ) -> zbus::Result<(u32, DialogResults)>;
}

#[zbus::proxy(interface = "org.freedesktop.impl.portal.Request")]
trait Request {
    fn close(&self) -> zbus::Result<()>;
}

/// Closes the dialog when the question is dropped before its answer.
struct Dialog {
    connection: Connection,
    backend: String,
    handle: OwnedObjectPath,
    open: bool,
}

impl Drop for Dialog {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        let (connection, backend, handle) = (
            self.connection.clone(),
            std::mem::take(&mut self.backend),
            self.handle.clone(),
        );
        tokio::spawn(async move {
            let closed = async {
                RequestProxy::builder(&connection)
                    .destination(backend)
                    .path(handle)
                    .build()
                    .await?
                    .close()
                    .await
            };
            if let Err(error) = closed.await {
                eprintln!("a dialog was not closed: {error}");
            }
        });
    }
}

/// # Errors
///
/// When the dialog could not be shown.
pub(crate) async fn ask(
    connection: &Connection,
    backend: &str,
    number: u64,
    question: &Question<'_>,
    offer_to_remember: bool,
) -> zbus::Result<Answer> {
    let sender = connection
        .unique_name()
        .map(|name| name.trim_start_matches(':').replace('.', "_"))
        .unwrap_or_default();
    let handle = OwnedObjectPath::try_from(format!(
        "/org/freedesktop/portal/desktop/request/{sender}/app_actions_{number}"
    ))?;
    let options = DialogOptions {
        deny_label: "Don’t Allow",
        grant_label: "Allow",
        choices: offer_to_remember.then(|| {
            let label = "Do not ask again for this action from this program";
            vec![(REMEMBER, label, Vec::new(), "false")]
        }),
    };
    let access = AccessProxy::builder(connection)
        .destination(backend.to_owned())
        .build()
        .await?;
    let mut dialog = Dialog {
        connection: connection.clone(),
        backend: backend.to_owned(),
        handle,
        open: true,
    };
    let answer = access
        .access_dialog(
            &dialog.handle,
            question.app_id,
            "",
            TITLE,
            &without_markup(&question.summary()),
            &without_markup(&question.details()),
            options,
        )
        .await;
    dialog.open = false;
    let (response, results) = answer?;
    let remember = results
        .choices
        .into_iter()
        .flatten()
        .any(|(id, value)| id == REMEMBER && value == "true");
    Ok(match (response, remember && offer_to_remember) {
        (GRANTED, true) => Answer::Always,
        (GRANTED, false) => Answer::Once,
        (REFUSED, _) => Answer::No,
        _ => Answer::Unanswered,
    })
}

/// Some desktops read these labels as rich text, where a tag or an entity could hide words.
fn without_markup(text: &str) -> String {
    text.replace('<', "‹").replace('&', "＆")
}

/// The bus name of the program that shows access dialogs, chosen as portals.conf(5) says.
pub(crate) fn backend() -> Option<String> {
    let base = xdg::BaseDirectories::new();
    let data: Vec<PathBuf> = base.data_home.into_iter().chain(base.data_dirs).collect();
    let config = base.config_home.into_iter().chain(base.config_dirs);
    let folders: Vec<PathBuf> = config
        .chain([PathBuf::from("/etc")])
        .chain(data.iter().cloned())
        .map(|dir| dir.join("xdg-desktop-portal"))
        .collect();
    let desktops = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let desktops: Vec<String> = desktops.split(':').map(str::to_lowercase).collect();
    chosen(&folders, &desktops)
}

fn chosen(folders: &[PathBuf], desktops: &[String]) -> Option<String> {
    let named = |name: &str| {
        folders
            .iter()
            .map(|folder| folder.join("portals").join(format!("{name}.portal")))
            .find_map(|path| Backend::read(&path))
    };
    let installed: BTreeSet<String> = folders
        .iter()
        .filter_map(|folder| fs::read_dir(folder.join("portals")).ok())
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            name.strip_suffix(".portal").map(str::to_owned)
        })
        .collect();
    let preferred = folders
        .iter()
        .find_map(|folder| preferred(folder, desktops))
        .unwrap_or_default();
    for name in &preferred {
        let backend = match name.as_str() {
            "none" => return None,
            "*" => installed.iter().find_map(|name| named(name)),
            name => named(name),
        };
        if let Some(backend) = backend {
            return Some(backend.bus_name);
        }
    }
    let used_here = |backend: &Backend| {
        backend
            .desktops
            .iter()
            .any(|desktop| desktops.contains(desktop))
    };
    installed
        .iter()
        .filter_map(|name| named(name))
        .find(used_here)
        .or_else(|| named("gtk"))
        .map(|backend| backend.bus_name)
}

/// The backends that the configuration in `folder` prefers, if it has one.
fn preferred(folder: &Path, desktops: &[String]) -> Option<Vec<String>> {
    desktops
        .iter()
        .map(|desktop| format!("{desktop}-portals.conf"))
        .chain(["portals.conf".to_owned()])
        .find_map(|file| {
            let text = fs::read_to_string(folder.join(file)).ok()?;
            let keys = group(&text, "[preferred]");
            (!keys.is_empty()).then(|| {
                let names = keys.get(ACCESS).or_else(|| keys.get("default"));
                list(names.copied().unwrap_or_default())
            })
        })
}

/// A program that shows access dialogs.
struct Backend {
    bus_name: String,
    desktops: Vec<String>,
}

impl Backend {
    fn read(path: &Path) -> Option<Self> {
        let text = fs::read_to_string(path).ok()?;
        let keys = group(&text, "[portal]");
        let offers_dialog = keys
            .get("Interfaces")?
            .split(';')
            .any(|interface| interface == ACCESS);
        offers_dialog.then_some(())?;
        Some(Self {
            bus_name: (*keys.get("DBusName")?).to_owned(),
            desktops: list(
                &keys
                    .get("UseIn")
                    .copied()
                    .unwrap_or_default()
                    .to_lowercase(),
            ),
        })
    }
}

fn list(value: &str) -> Vec<String> {
    value
        .split(';')
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_backend_follows_the_configuration_of_the_desktop() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().to_owned();
        fs::create_dir(folder.join("portals")).unwrap();
        for (name, interfaces, desktop) in [
            ("a", "org.freedesktop.impl.portal.Screenshot;", "niri"),
            ("gtk", "org.freedesktop.impl.portal.Access;", "gnome"),
            ("kde", "x;org.freedesktop.impl.portal.Access", "KDE"),
        ] {
            let text = format!(
                "[portal]\nDBusName=bus.{name}\nInterfaces={interfaces}\nUseIn={desktop}\n"
            );
            fs::write(folder.join(format!("portals/{name}.portal")), text).unwrap();
        }
        let chosen_in =
            |desktop: &str| chosen(std::slice::from_ref(&folder), &[desktop.to_owned()]);
        assert_eq!(chosen_in("kde").as_deref(), Some("bus.kde"));
        assert_eq!(chosen_in("niri").as_deref(), Some("bus.gtk"));

        let configure = |file: &str, text: &str| {
            fs::write(folder.join(file), format!("[preferred]\n{text}\n")).unwrap();
        };
        configure("portals.conf", "default=a;kde;");
        assert_eq!(chosen_in("niri").as_deref(), Some("bus.kde"));
        configure(
            "niri-portals.conf",
            "default=kde\norg.freedesktop.impl.portal.Access=gtk",
        );
        assert_eq!(chosen_in("niri").as_deref(), Some("bus.gtk"));
        configure("niri-portals.conf", "default=none");
        assert_eq!(chosen_in("niri"), None);
    }

    #[test]
    fn a_text_cannot_carry_markup_or_entities() {
        assert_eq!(without_markup("<b>R&#8238;D"), "‹b>R＆#8238;D");
    }
}
