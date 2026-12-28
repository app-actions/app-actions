//! Asks in a dialog of the desktop: the one its portals use for permissions.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use zbus::Connection;
use zbus::{DeserializeDict, ObjectPath, OwnedObjectPath, SerializeDict, Type};

use crate::consent::{About, Answer, Question, Reply};
use crate::registry::group;

const ACCESS: &str = "org.freedesktop.impl.portal.Access";
const GRANTED: u32 = 0;
const REFUSED: u32 = 1;
const REMEMBER: &str = "remember";
const ACCESS_CHOICE: &str = "access";
/// The GTK dialog takes its title as a format string, so no text of others goes there.
const TITLE: &str = "Allow this?";

/// Id, label, options and initial value; one without options is a check box.
type Choice = (String, String, Vec<(String, String)>, String);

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
) -> zbus::Result<Reply> {
    let sender = connection
        .unique_name()
        .map(|name| name.trim_start_matches(':').replace('.', "_"))
        .unwrap_or_default();
    let handle = OwnedObjectPath::try_from(format!(
        "/org/freedesktop/portal/desktop/request/{sender}/app_actions_{number}"
    ))?;
    let mut choices = offered(&question.about);
    if offer_to_remember {
        let label = match question.about {
            About::Access { .. } => "Do not ask again for this from this program",
            _ => "Do not ask again for this action from this program",
        };
        choices.push(check_box(REMEMBER.to_owned(), label.to_owned()));
    }
    let options = DialogOptions {
        deny_label: "Don’t Allow",
        grant_label: "Allow",
        choices: (!choices.is_empty()).then_some(choices),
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
    let results = results.choices.unwrap_or_default();
    let is_on = |id: &str| {
        results
            .iter()
            .any(|(choice, value)| choice == id && value == "true")
    };
    let answer = match (response, offer_to_remember && is_on(REMEMBER)) {
        (GRANTED, true) => Answer::Always,
        (GRANTED, false) => Answer::Once,
        (REFUSED, _) => Answer::No,
        _ => Answer::Unanswered,
    };
    let chosen = match question.about {
        About::Access { offers, .. } if offers.len() == 1 => vec![0],
        About::Access {
            offers,
            multiple: true,
        } => (0..offers.len())
            .filter(|place| is_on(&place.to_string()))
            .collect(),
        // A desktop that does not show the choices leaves the least one.
        About::Access { .. } => {
            let place = results
                .iter()
                .find(|(choice, _)| choice == ACCESS_CHOICE)
                .map_or(Some(0), |(_, value)| value.parse().ok());
            place.into_iter().collect()
        }
        _ => Vec::new(),
    };
    Ok(Reply { answer, chosen })
}

fn check_box(id: String, label: String) -> Choice {
    (id, label, Vec::new(), "false".to_owned())
}

/// The offers of a request for access: a list to pick one from, or a check box for each.
fn offered(about: &About<'_>) -> Vec<Choice> {
    let About::Access { offers, multiple } = about else {
        return Vec::new();
    };
    let labels = offers
        .iter()
        .enumerate()
        .map(|(place, offer)| (place.to_string(), without_markup(&offer.wish())));
    match offers.len() {
        // The question itself says what it is.
        1 => Vec::new(),
        _ if *multiple => labels.map(|(id, label)| check_box(id, label)).collect(),
        _ => vec![(
            ACCESS_CHOICE.to_owned(),
            "Allow it to".to_owned(),
            labels.collect(),
            "0".to_owned(),
        )],
    }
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
