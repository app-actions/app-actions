//! `io.github.app_actions.Broker1`.

use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::path::PathBuf;
use std::sync::Arc;

use app_actions::manifest::{Action, Effect};
use app_actions::{
    Description, Error, InvokeOptions, Match, Outcome, PassedFile, Provider1Proxy, SearchOptions,
    parse_arguments, provider_path,
};
use serde_json::Value;
use tokio::task::JoinSet;
use zbus::fdo::DBusProxy;
use zbus::message::Header;
use zbus::names::{BusName, OwnedUniqueName, WellKnownName};
use zbus::object_server::SignalEmitter;
use zbus::{Connection, interface};

use crate::consent::{Consent, Question};
use crate::registry::{App, Registry};
use crate::running::{Running, Started};

const UNNAMED_CLIENT: &str = "An app without a name";

#[derive(Debug)]
pub(crate) struct Broker {
    pub(crate) registry: Arc<Registry>,
    pub(crate) running: Arc<Running>,
    pub(crate) consent: Consent,
}

struct Caller {
    name: OwnedUniqueName,
    process: String,
}

struct Request<'a> {
    app: &'a str,
    action: &'a str,
    arguments: &'a Value,
    client_name: &'a str,
    files: &'a [PassedFile],
}

#[interface(name = "io.github.app_actions.Broker1")]
impl Broker {
    #[zbus(out_args("actions"))]
    async fn search(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        query: &str,
        options: SearchOptions,
    ) -> Result<Vec<Match>, Error> {
        Caller::admit(connection, &header).await?;
        let allowed = self
            .registry
            .allowed()
            .map_err(|error| Error::Failed(format!("the permissions cannot be read: {error}")))?;
        let mut manifests = JoinSet::new();
        let apps = self.registry.all();
        for app in apps.into_iter().filter(|app| allowed.contains(&app.id)) {
            let (registry, connection) = (Arc::clone(&self.registry), connection.clone());
            manifests.spawn(async move {
                let manifest = registry.manifest(&connection, &app).await;
                (app, manifest)
            });
        }
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let mut ranked = Vec::new();
        for (app, manifest) in manifests.join_all().await {
            match manifest {
                Ok(manifest) => ranked.extend(manifest.actions.iter().filter_map(|action| {
                    let score = relevance(&words, &app, action)?;
                    Some((score, matched(&app, action)))
                })),
                Err(error) => eprintln!("{} is left out: {error}", app.id),
            }
        }
        ranked.sort_by(|(a, left), (b, right)| {
            b.cmp(a)
                .then_with(|| (&left.app, &left.action).cmp(&(&right.app, &right.action)))
        });
        let limit = options.limit.map_or(usize::MAX, |limit| {
            usize::try_from(limit).unwrap_or(usize::MAX)
        });
        Ok(ranked
            .into_iter()
            .take(limit)
            .map(|(_, action)| action)
            .collect())
    }

    #[zbus(out_args("description"))]
    async fn describe(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        app: &str,
        action: &str,
    ) -> Result<Description, Error> {
        Caller::admit(connection, &header).await?;
        let app = self.registry.permitted(app)?;
        let manifest = self.registry.manifest(connection, &app).await?;
        let action = manifest
            .action(action)
            .ok_or_else(|| unknown(&app, action))?;
        Ok(Description {
            app: app.id.clone(),
            app_name: app.name.clone(),
            action: action.id.clone(),
            title: action.title.clone(),
            effect: action.effect.as_str().to_owned(),
            description: action.description.clone(),
            input: action.input.to_string(),
            output: action.output.as_ref().map(Value::to_string),
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the D-Bus signature plus zbus's own"
    )]
    #[zbus(out_args("result"))]
    async fn invoke(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        invocation: &str,
        app: &str,
        action: &str,
        arguments: &str,
        options: InvokeOptions,
    ) -> Result<Outcome, Error> {
        let caller = Caller::admit(connection, &header).await?;
        let started = self
            .running
            .start(caller.name.clone(), invocation)
            .ok_or_else(|| Error::InvalidArguments(format!("“{invocation}” is already running")))?;
        let arguments = parse_arguments(arguments)?;
        let files = options.files.unwrap_or_default();
        let request = Request {
            app,
            action,
            arguments: &arguments,
            client_name: options.client_name.as_deref().unwrap_or(UNNAMED_CLIENT),
            files: &files,
        };
        let provider = tokio::select! {
            biased;
            () = started.cancel.notified() => {
                return Err(Error::Cancelled("cancelled before it started".to_owned()));
            }
            ready = self.prepare(connection, &caller, &request, &started) => ready?,
        };
        // The app gets the arguments the person saw: parsed once, with no repeated keys.
        let arguments = arguments.to_string();
        let sent = InvokeOptions {
            client_name: options.client_name,
            files: (!files.is_empty()).then_some(files),
        };
        let mut answer = std::pin::pin!(provider.invoke(&started.id, action, &arguments, sent));
        tokio::select! {
            outcome = &mut answer => return outcome,
            () = started.cancel.notified() => {}
        }
        if let Err(error) = provider.cancel(&started.id).await {
            eprintln!("{app} did not take the cancellation: {error}");
        }
        answer.await
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "zbus hands the header over by value"
    )]
    fn cancel(&self, #[zbus(header)] header: Header<'_>, invocation: &str) {
        if let Some(sender) = header.sender() {
            self.running.cancel(sender.as_str(), invocation);
        }
    }

    #[zbus(signal)]
    pub(crate) async fn progress(
        emitter: &SignalEmitter<'_>,
        invocation: &str,
        fraction: f64,
        message: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(crate) async fn actions_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

impl Broker {
    /// Checks the request, asks the person if needed and starts the app.
    async fn prepare(
        &self,
        connection: &Connection,
        caller: &Caller,
        request: &Request<'_>,
        started: &Started,
    ) -> Result<Provider1Proxy<'static>, Error> {
        let app = self.registry.permitted(request.app)?;
        let manifest = self.registry.manifest(connection, &app).await?;
        let action = manifest
            .action(request.action)
            .ok_or_else(|| unknown(&app, request.action))?;
        check_files(action, request.arguments, request.files)?;
        if action.effect == Effect::Destroy || !request.files.is_empty() {
            let question = Question {
                client: request.client_name,
                process: &caller.process,
                app: &app.name,
                action: &action.title,
                arguments: request.arguments,
                files: request
                    .files
                    .iter()
                    .map(|(name, _, file)| Ok((name.as_str(), path_of(file)?)))
                    .collect::<io::Result<_>>()
                    .map_err(|error| Error::Failed(format!("a file has no path: {error}")))?,
            };
            if !self.consent.ask(&question).await {
                return Err(Error::Denied(format!(
                    "the person did not allow “{}” in {}",
                    action.title, app.name
                )));
            }
        }
        let bus = DBusProxy::new(connection).await?;
        let name = WellKnownName::try_from(app.id.clone())?;
        bus.start_service_by_name(name.clone(), 0)
            .await
            .map_err(|error| Error::Failed(format!("{} did not start: {error}", app.name)))?;
        let owner = bus
            .get_name_owner(BusName::from(name))
            .await
            .map_err(zbus::Error::from)?;
        started.runs_in(owner.clone());
        // The unique name keeps the call and its progress with the same process.
        Ok(Provider1Proxy::builder(connection)
            .destination(owner)
            .path(provider_path(&app.id))
            .build()
            .await?)
    }
}

impl Caller {
    async fn admit(connection: &Connection, header: &Header<'_>) -> Result<Self, Error> {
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
        if !outside {
            return Err(Error::Denied(
                "apps in a sandbox may not use the broker".to_owned(),
            ));
        }
        let program = std::fs::read_link(format!("/proc/{pid}/exe")).map_or_else(
            |_| "unknown program".to_owned(),
            |path| path.display().to_string(),
        );
        Ok(Self {
            name: sender.clone().into(),
            process: format!("{program}, process {pid}"),
        })
    }
}

fn unknown(app: &App, action: &str) -> Error {
    Error::NotFound(format!("{} has no action “{action}”", app.name))
}

fn matched(app: &App, action: &Action) -> Match {
    Match {
        app: app.id.clone(),
        app_name: app.name.clone(),
        action: action.id.clone(),
        title: action.title.clone(),
        effect: action.effect.as_str().to_owned(),
    }
}

/// `None` when no word of the query appears. A title weighs more than a description.
fn relevance(words: &[String], app: &App, action: &Action) -> Option<usize> {
    let title = format!("{} {}", app.name, action.title).to_lowercase();
    let description = action.description.to_lowercase();
    let score = words
        .iter()
        .map(|word| 3 * usize::from(title.contains(word)) + usize::from(description.contains(word)))
        .sum();
    (words.is_empty() || score > 0).then_some(score)
}

fn check_files(action: &Action, arguments: &Value, files: &[PassedFile]) -> Result<(), Error> {
    let mut expected = Vec::new();
    for argument in action.file_arguments() {
        match &arguments[argument] {
            Value::Null => {}
            Value::String(name) => expected.push(name.as_str()),
            _ => {
                return Err(Error::InvalidArguments(format!(
                    "“{argument}” takes the name of a file"
                )));
            }
        }
    }
    let mut passed: Vec<&str> = files.iter().map(|(name, _, _)| name.as_str()).collect();
    passed.sort_unstable();
    if passed.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(Error::InvalidArguments(
            "two files have the same name".to_owned(),
        ));
    }
    expected.sort_unstable();
    expected.dedup();
    if passed != expected {
        return Err(Error::InvalidArguments(format!(
            "the arguments name the files {expected:?} and the call passes {passed:?}"
        )));
    }
    for (name, _, file) in files {
        let flags = rustix::fs::fcntl_getfl(file.as_fd())
            .map_err(|error| Error::InvalidArguments(format!("“{name}”: {error}")))?;
        if flags & rustix::fs::OFlags::ACCMODE != rustix::fs::OFlags::RDONLY {
            return Err(Error::InvalidArguments(format!(
                "“{name}” is open for writing"
            )));
        }
    }
    Ok(())
}

fn path_of(file: &impl AsFd) -> io::Result<PathBuf> {
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_fd().as_raw_fd()))
}
