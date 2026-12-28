//! Offers the actions of the App Actions broker in `KRunner`, as a D-Bus runner.

use std::collections::HashMap;
use std::error::Error as StdError;
use std::fs::File;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use app_actions::search::{Fit, Names, Word, folded};
use app_actions::{
    Broker1Proxy, Error, InvokeOptions, Match, PassedFile, SearchOptions, broker_is_missing, files,
    process_outside_sandbox,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zbus::message::Header;
use zbus::names::MemberName;
use zbus::proxy::SignalStream;
use zbus::{Connection, MessageStream, SerializeDict, Type, interface};

const NAME: &str = "io.github.app_actions.KRunner";
const PATH: &str = "/io/github/app_actions/KRunner";
const MOST_ROWS: usize = 10;
/// The key of the only button a notification has.
const OPEN: &str = "open";
/// `KRunner::QueryMatch::CategoryRelevance::Moderate`.
const MODERATE: i32 = 50;

/// Id, text, icon, relevance of the category, relevance and properties.
type Row = (String, String, String, i32, f64, Properties);

#[derive(Debug, SerializeDict, Type)]
#[zbus(signature = "a{sv}")]
struct Properties {
    subtext: String,
}

/// What a row runs. It travels as the id of the row, so the runner remembers nothing.
#[derive(Debug, Serialize, Deserialize)]
struct Choice {
    app: String,
    action: String,
    arguments: Value,
    title: String,
    icon: String,
}

#[zbus::proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    #[expect(
        clippy::too_many_arguments,
        reason = "the signature of the notification specification"
    )]
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<&str, zbus::zvariant::Variant<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;
}

#[derive(Debug, SerializeDict, Type)]
#[zbus(signature = "a{sv}")]
struct OpenOptions {
    activation_token: Option<String>,
}

#[zbus::proxy(
    interface = "org.freedesktop.portal.OpenURI",
    default_service = "org.freedesktop.portal.Desktop",
    default_path = "/org/freedesktop/portal/desktop"
)]
trait Opener {
    fn open_file(
        &self,
        parent_window: &str,
        file: zbus::OwnedFd,
        options: OpenOptions,
    ) -> zbus::Result<zbus::OwnedObjectPath>;
    fn open_directory(
        &self,
        parent_window: &str,
        file: zbus::OwnedFd,
        options: OpenOptions,
    ) -> zbus::Result<zbus::OwnedObjectPath>;
}

struct Runner {
    broker: Broker1Proxy<'static>,
    notifications: NotificationsProxy<'static>,
    invocations: AtomicU64,
    /// For the next action that runs.
    activation_token: Mutex<Option<String>>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn StdError>> {
    // The builder waits until the connection listens. Without an object it would not, and
    // the call the bus starts this program for could be lost.
    let connection = zbus::connection::Builder::session()
        .serve_at("/", zbus::fdo::ObjectManager)
        .build()
        .await?;
    let runner = Runner {
        broker: Broker1Proxy::new(&connection).await?,
        notifications: NotificationsProxy::new(&connection).await?,
        invocations: AtomicU64::default(),
        activation_token: Mutex::default(),
    };
    let mut messages = MessageStream::from(&connection);
    connection.object_server().at(PATH, runner).await?;
    connection.request_name(NAME).await?;
    while let Some(Ok(_)) = messages.next().await {}
    Err("the session bus closed the connection".into())
}

#[interface(name = "org.kde.krunner1")]
impl Runner {
    /// Buttons for each row: none.
    #[expect(clippy::unused_self, reason = "zbus calls methods on the object")]
    #[zbus(out_args("matches"))]
    fn actions(&self) -> Vec<(String, String, String)> {
        Vec::new()
    }

    #[zbus(name = "Match", out_args("matches"))]
    async fn rows(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        query: &str,
    ) -> Result<Vec<Row>, Error> {
        process_outside_sandbox(connection, &header).await?;
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        let options = SearchOptions {
            details: Some(true),
            not_allowed: Some(true),
            limit: None,
            ..SearchOptions::default()
        };
        let found = match self.broker.search(query, options).await {
            Ok(found) => found,
            // KRunner asks at every key: without a broker there is just nothing to offer.
            Err(error) if broker_is_missing(&error) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let rows = |typos| -> Vec<Row> {
            let rows = found.iter().filter_map(|found| {
                let input = serde_json::from_str(found.input.as_deref()?).ok()?;
                row(query, found, &input, typos)
            });
            rows.take(MOST_ROWS).collect()
        };
        let exact = rows(false);
        Ok(if exact.is_empty() { rows(true) } else { exact })
    }

    /// `KRunner` calls it just before `Run`, on Wayland.
    fn set_activation_token(&self, token: String) {
        *self.token() = Some(token);
    }

    #[zbus(name = "Run")]
    async fn run(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        id: &str,
        button: &str,
    ) -> Result<(), Error> {
        process_outside_sandbox(connection, &header).await?;
        // After that wait: the token is a message of its own, handled at the same time.
        let activation_token = self.token().take();
        if !button.is_empty() {
            return Err(Error::InvalidArguments(format!("no button “{button}”")));
        }
        let choice: Choice =
            serde_json::from_str(id).map_err(|error| Error::InvalidArguments(error.to_string()))?;
        let invocation = self.invocations.fetch_add(1, Ordering::Relaxed).to_string();
        let options = InvokeOptions {
            client_name: Some("KRunner".to_owned()),
            activation_token,
            ..InvokeOptions::default()
        };
        let outcome = self
            .broker
            .invoke(
                &invocation,
                &choice.app,
                &choice.action,
                &choice.arguments.to_string(),
                options,
            )
            .await;
        let (told, saved) = match outcome {
            Ok(mut outcome) => {
                let returned = outcome.files.take().unwrap_or_default();
                let (note, saved) = kept(returned);
                let text = outcome.text.or(outcome.data);
                let lines: Vec<String> = text.into_iter().chain(note).collect();
                ((!lines.is_empty()).then(|| lines.join("\n")), saved)
            }
            Err(error) => (Some(reason(error)), Vec::new()),
        };
        // KRunner does not read the answer of Run, so a notification carries it.
        if let Some(told) = told
            && let Err(error) = self.notify(&choice, &escaped(&told), saved).await
        {
            eprintln!("the result of “{}” was not shown: {error}", choice.title);
        }
        Ok(())
    }

    /// Called when a search ends.
    #[expect(clippy::unused_self, reason = "zbus calls methods on the object")]
    fn teardown(&self) {}
}

impl Runner {
    async fn notify(&self, choice: &Choice, body: &str, saved: Vec<PathBuf>) -> zbus::Result<()> {
        // Subscribed before the notification, so that no click is lost.
        let signals = if saved.is_empty() {
            None
        } else {
            Some(self.notifications.inner().receive_all_signals().await?)
        };
        let buttons: &[&str] = match saved.len() {
            0 => &[],
            1 => &[OPEN, "Open"],
            _ => &[OPEN, "Show in folder"],
        };
        let id = self
            .notifications
            .notify(
                "App Actions",
                0,
                &choice.icon,
                &choice.title,
                body,
                buttons,
                HashMap::new(),
                -1,
            )
            .await?;
        if let Some(signals) = signals {
            let connection = self.notifications.inner().connection().clone();
            tokio::spawn(async move {
                if let Some(token) = clicked(signals, id).await
                    && let Err(error) = open(&connection, &saved, token).await
                {
                    eprintln!("the file was not opened: {error}");
                }
            });
        }
        Ok(())
    }

    fn token(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.activation_token
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Saves the files of a result and says where.
fn kept(returned: Vec<PassedFile>) -> (Option<String>, Vec<PathBuf>) {
    if returned.is_empty() {
        return (None, Vec::new());
    }
    let Some(folder) = files::downloads() else {
        let note = "The files were not saved: there is no home folder.";
        return (Some(note.to_owned()), Vec::new());
    };
    match tokio::task::block_in_place(|| files::save(returned, &folder)) {
        Ok(saved) => {
            let names: Vec<_> = saved
                .iter()
                .filter_map(|path| path.file_name())
                .map(|name| name.to_string_lossy())
                .collect();
            let note = format!("Saved in {}: {}", folder.display(), names.join(", "));
            (Some(note), saved)
        }
        Err(error) => {
            let note = format!("The action ended, but its files were not saved: {error}");
            (Some(note), Vec::new())
        }
    }
}

/// Waits for the button of a notification; `None` when it closes without a click.
///
/// Inside is the activation token, which arrives before the click on Wayland.
async fn clicked(mut signals: SignalStream<'_>, id: u32) -> Option<Option<String>> {
    let mut token = None;
    while let Some(signal) = signals.next().await {
        let header = signal.header();
        let body = signal.body();
        match header.member().map(MemberName::as_str) {
            Some("ActivationToken") => {
                if let Ok((about, given)) = body.deserialize::<(u32, String)>()
                    && about == id
                {
                    token = Some(given);
                }
            }
            Some("ActionInvoked") => {
                if let Ok((about, button)) = body.deserialize::<(u32, &str)>()
                    && about == id
                    && button == OPEN
                {
                    return Some(token);
                }
            }
            Some("NotificationClosed") => {
                if let Ok((about, _reason)) = body.deserialize::<(u32, u32)>()
                    && about == id
                {
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

/// Opens a single file with the person's app for it, or the folder of several.
async fn open(
    connection: &Connection,
    saved: &[PathBuf],
    activation_token: Option<String>,
) -> Result<(), Box<dyn StdError + Send + Sync>> {
    let descriptor = |path: &Path| File::open(path).map(|file| OwnedFd::from(file).into());
    let opener = OpenerProxy::new(connection).await?;
    let options = OpenOptions { activation_token };
    match saved {
        [] => {}
        [file] => {
            opener.open_file("", descriptor(file)?, options).await?;
        }
        [first, ..] => {
            opener
                .open_directory("", descriptor(first)?, options)
                .await?;
        }
    }
    Ok(())
}

/// Whether every word typed starts a name of the app or a word of the title.
fn names(query: &str, found: &Match, typos: bool) -> bool {
    let names = Names::new(&found.app, &found.app_name, &[&found.title]);
    Word::all_in(query)
        .iter()
        .all(|word| names.fit(word) == Some(Fit::Start) || (typos && names.resemble(word)))
}

/// What follows the title in the query. Each word of the title may be shortened.
fn value_after<'a>(query: &'a str, title: &str) -> Option<&'a str> {
    let mut rest = query.trim();
    for word in title.split_whitespace() {
        let (typed, after) = rest.split_once(char::is_whitespace)?;
        if !folded(word).starts_with(&folded(typed)) {
            return None;
        }
        rest = after.trim_start();
    }
    (!rest.is_empty()).then_some(rest)
}

/// `None` when one line of text cannot give what the action requires.
fn row(query: &str, found: &Match, input: &Value, typos: bool) -> Option<Row> {
    let required = input["required"].as_array().map_or(&[][..], Vec::as_slice);
    let (arguments, title, relevance) = match required {
        [] if names(query, found, typos) => (json!({}), found.title.clone(), 0.7),
        [Value::String(name)] => {
            let typed = value_after(query, &found.title)?;
            let value = value_of(typed, &input["properties"][name])?;
            let title = format!("{}: {typed}", found.title);
            (json!({ name.as_str(): value }), title, 1.0)
        }
        _ => return None,
    };
    let subtext = if found.effect == "destroy" || !found.allowed {
        format!("{} · may ask first", found.app_name)
    } else {
        found.app_name.clone()
    };
    let icon = found.icon.clone().unwrap_or_else(|| found.app.clone());
    let choice = Choice {
        app: found.app.clone(),
        action: found.action.clone(),
        arguments,
        title: title.clone(),
        icon: icon.clone(),
    };
    let id = serde_json::to_string(&choice).ok()?;
    Some((id, title, icon, MODERATE, relevance, Properties { subtext }))
}

fn value_of(typed: &str, schema: &Value) -> Option<Value> {
    let value = match schema["type"].as_str()? {
        "string" if schema["format"] != "file" => Value::from(typed),
        "integer" => Value::from(typed.parse::<i64>().ok()?),
        "number" => serde_json::from_str(typed).ok().filter(Value::is_number)?,
        _ => return None,
    };
    let allowed = schema["enum"]
        .as_array()
        .is_none_or(|values| values.contains(&value));
    allowed.then_some(value)
}

fn reason(error: Error) -> String {
    match error {
        error @ Error::ZBus(_) if broker_is_missing(&error) => {
            "The App Actions broker is not running. Start app-actions-broker.".to_owned()
        }
        Error::NotFound(text)
        | Error::InvalidArguments(text)
        | Error::Denied(text)
        | Error::Cancelled(text)
        | Error::Failed(text) => text,
        error @ Error::ZBus(_) => error.to_string(),
    }
}

/// For the body of a notification, where `<` and `&` would be markup.
fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(title: &str) -> Match {
        Match {
            app: "org.example.Notes".to_owned(),
            app_name: "Notes".to_owned(),
            action: "a".to_owned(),
            title: title.to_owned(),
            effect: "read".to_owned(),
            icon: None,
            allowed: true,
            description: None,
            input: None,
            output: None,
        }
    }

    fn arguments(query: &str, input: &Value) -> Option<Value> {
        let (id, ..) = row(query, &found("Set Volume"), input, false)?;
        Some(serde_json::from_str::<Choice>(&id).unwrap().arguments)
    }

    #[test]
    fn the_text_after_the_title_is_the_value() {
        assert_eq!(
            value_after("search notes  Oat Milk ", "Search Notes"),
            Some("Oat Milk")
        );
        assert_eq!(value_after("SEA not n", "Search Notes"), Some("n"));
        for query in [
            "search",
            "search notes",
            "search notes ",
            "notes milk",
            "search the milk",
        ] {
            assert_eq!(value_after(query, "Search Notes"), None, "{query}");
        }
    }

    #[test]
    fn an_action_without_required_arguments_is_found_by_any_of_its_words() {
        let input = json!({"type": "object", "properties": {"level": {"type": "integer"}}});
        for query in ["vol", "volume set", "notes volume"] {
            assert_eq!(arguments(query, &input), Some(json!({})), "{query}");
        }
        assert_eq!(arguments("volume 5", &input), None);
        assert_eq!(arguments("volmue", &input), None);
        assert!(row("volmue", &found("Set Volume"), &input, true).is_some());
    }

    #[test]
    fn a_value_has_the_type_the_action_requires() {
        let input = |schema: Value| json!({"type": "object", "properties": {"v": schema}, "required": ["v"]});
        let run = |typed: &str, schema: Value| {
            arguments(&format!("set volume {typed}"), &input(schema))
                .map(|given| given["v"].clone())
        };
        assert_eq!(run("50", json!({"type": "integer"})), Some(json!(50)));
        assert_eq!(run("0.5", json!({"type": "number"})), Some(json!(0.5)));
        assert_eq!(run("50", json!({"type": "string"})), Some(json!("50")));
        assert_eq!(
            run("low", json!({"type": "string", "enum": ["low"]})),
            Some(json!("low"))
        );
        assert_eq!(run("mid", json!({"type": "string", "enum": ["low"]})), None);
        assert_eq!(run("loud", json!({"type": "integer"})), None);
        assert_eq!(run("true", json!({"type": "number"})), None);
        assert_eq!(
            run("a.txt", json!({"type": "string", "format": "file"})),
            None
        );
    }

    #[test]
    fn an_action_that_requires_two_values_is_not_offered() {
        let input = json!({"type": "object", "properties": {"a": {"type": "string"},
            "b": {"type": "string"}}, "required": ["a", "b"]});
        assert_eq!(arguments("set volume x", &input), None);
    }

    #[test]
    fn a_result_cannot_carry_markup() {
        let body = escaped("<a href=\"x\">R&D</a>");
        assert_eq!(body, "&lt;a href=\"x\"&gt;R&amp;D&lt;/a&gt;");
    }
}
