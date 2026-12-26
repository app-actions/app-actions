//! Offers the actions of the App Actions broker in `KRunner`, as a D-Bus runner.

use std::collections::HashMap;
use std::error::Error as StdError;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use app_actions::{
    Broker1Proxy, Error, InvokeOptions, Match, Outcome, SearchOptions, broker_is_missing,
    process_outside_sandbox,
};
use futures_util::StreamExt;
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zbus::message::Header;
use zbus::{Connection, MessageStream, SerializeDict, Type, interface};

const NAME: &str = "io.github.app_actions.KRunner";
const PATH: &str = "/io/github/app_actions/KRunner";
const MOST_ROWS: usize = 10;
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

struct Runner {
    broker: Broker1Proxy<'static>,
    notifications: NotificationsProxy<'static>,
    invocations: AtomicU64,
    /// For the next action that runs.
    activation_token: Mutex<Option<String>>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn StdError>> {
    let connection = Connection::session().await?;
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
        let found = match self.broker.search(query, SearchOptions::default()).await {
            Ok(found) => found,
            // KRunner asks at every key: without a broker there is just nothing to offer.
            Err(error) if broker_is_missing(&error) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let named = found
            .iter()
            .filter(|found| names(query, found) || value_after(query, &found.title).is_some())
            .take(MOST_ROWS);
        let rows = join_all(named.map(async |found| {
            let described = self.broker.describe(&found.app, &found.action).await.ok()?;
            let input = serde_json::from_str(&described.input).ok()?;
            row(query, found, &input)
        }));
        Ok(rows.await.into_iter().flatten().collect())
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
            files: None,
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
        // KRunner does not read the answer of Run, so a notification carries it.
        if let Some(body) = told(outcome)
            && let Err(error) = self
                .notifications
                .notify(
                    "App Actions",
                    0,
                    &choice.icon,
                    &choice.title,
                    &body,
                    &[],
                    HashMap::new(),
                    -1,
                )
                .await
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
    fn token(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.activation_token
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Whether every word typed starts a word of the app's name or of the title.
fn names(query: &str, found: &Match) -> bool {
    let name = format!("{} {}", found.app_name, found.title).to_lowercase();
    query
        .to_lowercase()
        .split_whitespace()
        .all(|typed| name.split_whitespace().any(|word| word.starts_with(typed)))
}

/// What follows the title in the query. Each word of the title may be shortened.
fn value_after<'a>(query: &'a str, title: &str) -> Option<&'a str> {
    let mut rest = query.trim();
    for word in title.split_whitespace() {
        let (typed, after) = rest.split_once(char::is_whitespace)?;
        if !word.to_lowercase().starts_with(&typed.to_lowercase()) {
            return None;
        }
        rest = after.trim_start();
    }
    (!rest.is_empty()).then_some(rest)
}

/// `None` when one line of text cannot give what the action requires.
fn row(query: &str, found: &Match, input: &Value) -> Option<Row> {
    let required = input["required"].as_array().map_or(&[][..], Vec::as_slice);
    let (arguments, title, relevance) = match required {
        [] if names(query, found) => (json!({}), found.title.clone(), 0.7),
        [Value::String(name)] => {
            let typed = value_after(query, &found.title)?;
            let value = value_of(typed, &input["properties"][name])?;
            let title = format!("{}: {typed}", found.title);
            (json!({ name.as_str(): value }), title, 1.0)
        }
        _ => return None,
    };
    let subtext = if found.effect == "destroy" {
        format!("{} · asks first", found.app_name)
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

/// The body of the notification, where `<` and `&` would be markup.
fn told(outcome: Result<Outcome, Error>) -> Option<String> {
    let text = match outcome {
        Ok(outcome) => outcome.text.or(outcome.data)?,
        Err(error) if broker_is_missing(&error) => {
            "The App Actions broker is not running. Start app-actions-broker.".to_owned()
        }
        Err(
            Error::NotFound(text)
            | Error::InvalidArguments(text)
            | Error::Denied(text)
            | Error::Cancelled(text)
            | Error::Failed(text),
        ) => text,
        Err(error @ Error::ZBus(_)) => error.to_string(),
    };
    Some(
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;"),
    )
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
        }
    }

    fn arguments(query: &str, input: &Value) -> Option<Value> {
        let (id, ..) = row(query, &found("Set Volume"), input)?;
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
        let outcome = Outcome {
            text: Some("<a href=\"x\">R&D</a>".to_owned()),
            ..Outcome::default()
        };
        let body = told(Ok(outcome)).unwrap();
        assert_eq!(body, "&lt;a href=\"x\"&gt;R&amp;D&lt;/a&gt;");
    }
}
