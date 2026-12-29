//! Types of the App Actions draft shared by the broker, its clients and providers.

pub mod files;
pub mod locale;
pub mod manifest;
#[cfg(feature = "programs")]
pub mod search;

use std::io;

use serde_json::Value;
use zbus::fdo::DBusProxy;
use zbus::message::Header;
use zbus::names::{BusName, WellKnownName};
use zbus::{Connection, DBusError, DeserializeDict, OwnedFd, SerializeDict, Type};

pub const BROKER_NAME: &str = "io.github.app_actions.Broker";
pub const BROKER_PATH: &str = "/io/github/app_actions/Broker";
pub const PROVIDER_INTERFACE: &str = "io.github.app_actions.Provider1";

/// Files of one call or one result. `dbus-daemon` disconnects who sends a message with
/// more descriptors.
pub const MOST_FILES: usize = 16;

/// Offers of one request for access: more would not fit in a question.
pub const MOST_OFFERS: usize = 16;

/// Bytes of the name a client gives itself.
pub const LONGEST_CLIENT_NAME: usize = 128;

/// Name, media type and descriptor open for reading.
pub type PassedFile = (String, String, OwnedFd);

#[derive(Debug, DBusError)]
#[zbus(prefix = "io.github.app_actions.Error")]
pub enum Error {
    #[zbus(error)]
    ZBus(zbus::Error),
    NotFound(String),
    InvalidArguments(String),
    Denied(String),
    Cancelled(String),
    Failed(String),
}

#[derive(Debug, Default, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "kebab-case")]
pub struct InvokeOptions {
    pub client_name: Option<String>,
    /// Tells clients apart, also after an update. Only the broker sets it.
    pub client_id: Option<String>,
    /// Lets the app bring its window to the front.
    pub activation_token: Option<String>,
    pub files: Option<Vec<PassedFile>>,
}

/// Resource, access and the title the person sees.
pub type Offer = (String, String, String);

/// Resource and access.
pub type Grant = (String, String);

#[derive(Debug, Default, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "kebab-case")]
pub struct AccessOptions {
    /// Lets the person choose more than one offer.
    pub multiple: Option<bool>,
}

#[derive(Debug, Default, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "kebab-case")]
pub struct Outcome {
    pub text: Option<String>,
    pub data: Option<String>,
    pub files: Option<Vec<PassedFile>>,
}

#[derive(Debug, Default, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "kebab-case")]
pub struct SearchOptions {
    pub limit: Option<u32>,
    /// Also the description and the schemas of each action.
    pub details: Option<bool>,
    /// Also the actions of apps the person has not allowed yet.
    pub not_allowed: Option<bool>,
    /// Lets the broker ask the person to allow an app that fits better than the allowed ones.
    pub ask: Option<bool>,
    /// Shown in that question.
    pub client_name: Option<String>,
}

#[derive(Debug, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "kebab-case")]
pub struct Match {
    pub app: String,
    pub app_name: String,
    pub action: String,
    pub title: String,
    pub effect: String,
    /// As in the desktop entry: a name in the icon theme or an absolute path.
    pub icon: Option<String>,
    pub allowed: bool,
    pub description: Option<String>,
    pub input: Option<String>,
    pub output: Option<String>,
}

#[derive(Debug, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "kebab-case")]
pub struct Description {
    pub app: String,
    pub app_name: String,
    pub action: String,
    pub title: String,
    pub effect: String,
    pub description: String,
    pub input: String,
    pub output: Option<String>,
}

#[zbus::proxy(interface = "io.github.app_actions.Provider1")]
pub trait Provider1 {
    fn get_manifest(&self) -> Result<String, Error>;
    fn invoke(
        &self,
        invocation: &str,
        action: &str,
        arguments: &str,
        options: InvokeOptions,
    ) -> Result<Outcome, Error>;
    fn cancel(&self, invocation: &str) -> Result<(), Error>;
}

#[zbus::proxy(
    interface = "io.github.app_actions.Broker1",
    default_service = "io.github.app_actions.Broker",
    default_path = "/io/github/app_actions/Broker"
)]
pub trait Broker1 {
    fn search(&self, query: &str, options: SearchOptions) -> Result<Vec<Match>, Error>;
    fn describe(&self, app: &str, action: &str) -> Result<Description, Error>;
    fn invoke(
        &self,
        invocation: &str,
        app: &str,
        action: &str,
        arguments: &str,
        options: InvokeOptions,
    ) -> Result<Outcome, Error>;
    fn cancel(&self, invocation: &str) -> Result<(), Error>;
    #[zbus(signal)]
    fn progress(&self, invocation: String, fraction: f64, message: String) -> zbus::Result<()>;
    #[zbus(signal)]
    fn actions_changed(&self) -> zbus::Result<()>;
}

/// For an app, about the invocation it is running. A broker may not serve it.
#[zbus::proxy(
    interface = "io.github.app_actions.Access1",
    default_service = "io.github.app_actions.Broker",
    default_path = "/io/github/app_actions/Broker"
)]
pub trait Access1 {
    fn request_access(
        &self,
        invocation: &str,
        offers: &[Offer],
        options: AccessOptions,
    ) -> Result<Vec<String>, Error>;
    fn list_access(&self, invocation: &str) -> Result<Vec<Grant>, Error>;
    fn add_access(&self, invocation: &str, created: &[Grant]) -> Result<(), Error>;
}

/// The object path a provider serves, made from its app ID as for `DBusActivatable`.
#[must_use]
pub fn provider_path(app_id: &str) -> String {
    format!("/{}", app_id.replace('.', "/").replace('-', "_"))
}

/// Parses the `arguments` of an `Invoke`; an empty string stands for no arguments.
///
/// # Errors
///
/// `InvalidArguments` when they are not a JSON object.
pub fn parse_arguments(arguments: &str) -> Result<Value, Error> {
    if arguments.trim().is_empty() {
        return Ok(Value::Object(serde_json::Map::new()));
    }
    match serde_json::from_str(arguments) {
        Ok(object @ Value::Object(_)) => Ok(object),
        Ok(_) => Err(Error::InvalidArguments(
            "the arguments are not a JSON object".to_owned(),
        )),
        Err(error) => Err(Error::InvalidArguments(error.to_string())),
    }
}

/// The check every provider makes before it answers: only the broker may call it.
///
/// # Errors
///
/// `Denied` when the sender does not own the broker's name, or when nobody does.
pub async fn require_broker(connection: &Connection, header: &Header<'_>) -> Result<(), Error> {
    let broker = WellKnownName::from_static_str(BROKER_NAME)?;
    let owner = DBusProxy::new(connection)
        .await?
        .get_name_owner(BusName::from(broker))
        .await;
    match (owner, header.sender()) {
        (Ok(owner), Some(sender)) if owner.as_str() == sender.as_str() => Ok(()),
        (Err(zbus::fdo::Error::NameHasNoOwner(_)), _) => Err(Error::Denied(format!(
            "this app sees no owner of {BROKER_NAME}; in Flatpak it needs --talk-name={BROKER_NAME}"
        ))),
        _ => Err(Error::Denied(
            "only the App Actions broker may call this app".to_owned(),
        )),
    }
}

/// The process that sent a call, for services that run actions for others.
///
/// # Errors
///
/// `Denied` when it is in a sandbox or cannot be identified.
pub async fn process_outside_sandbox(
    connection: &Connection,
    header: &Header<'_>,
) -> Result<u32, Error> {
    let sender = header
        .sender()
        .ok_or_else(|| Error::Denied("the call has no sender".to_owned()))?;
    let pid = DBusProxy::new(connection)
        .await?
        .get_connection_credentials(BusName::from(sender.clone()))
        .await
        .map_err(zbus::Error::from)?
        .process_id()
        .ok_or_else(|| Error::Denied("the caller cannot be identified".to_owned()))?;
    // Any other answer than "no such file" may hide a sandbox.
    let outside = std::fs::symlink_metadata(format!("/proc/{pid}/root/.flatpak-info"))
        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
    if outside {
        Ok(pid)
    } else {
        Err(Error::Denied(
            "apps in a sandbox may not use the broker".to_owned(),
        ))
    }
}

/// Whether a call failed because no broker is running.
#[must_use]
pub fn broker_is_missing(error: &Error) -> bool {
    // The broker may quote the same words about an app, in an error of its own.
    matches!(error, Error::ZBus(error)
        if error.to_string().contains("org.freedesktop.DBus.Error.ServiceUnknown"))
}
