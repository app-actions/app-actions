//! `io.github.app_actions.Broker1`.

use std::convert::Infallible;
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use app_actions::locale::Locale;
use app_actions::manifest::{Action, Effect};
use app_actions::{
    Description, Error, InvokeOptions, Match, Outcome, PassedFile, Provider1Proxy, SearchOptions,
    parse_arguments, process_outside_sandbox, provider_path,
};
use rustix::fs::{FileType, OFlags};
use serde_json::Value;
use tokio::task::JoinSet;
use zbus::fdo::DBusProxy;
use zbus::message::Header;
use zbus::names::{BusName, WellKnownName};
use zbus::object_server::SignalEmitter;
use zbus::{Connection, interface};

use crate::consent::{About, Answer, Consent, Question};
use crate::registry::{App, Registry};
use crate::remembered::{Memory, Remembered};
use crate::running::{Running, Started};

/// How often a cancellation is repeated to an app that does not know the invocation yet.
const CANCEL_ATTEMPTS: u32 = 6;
const CANCEL_PAUSE: Duration = Duration::from_millis(50);
const UNNAMED_CLIENT: &str = "An app without a name";

#[derive(Debug)]
pub(crate) struct Broker {
    pub(crate) registry: Arc<Registry>,
    pub(crate) running: Arc<Running>,
    pub(crate) consent: Consent,
}

struct Caller {
    program: String,
    pid: u32,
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
        for app in apps {
            let allowed = allowed.contains(&app.id);
            if !allowed && options.not_allowed != Some(true) {
                continue;
            }
            let (registry, connection) = (Arc::clone(&self.registry), connection.clone());
            manifests.spawn(async move {
                // An app that is not allowed is never started.
                let manifest = if allowed {
                    Some(registry.manifest(&connection, &app).await)
                } else {
                    registry.installed_manifest(&app)
                };
                (app, allowed, manifest)
            });
        }
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let mut ranked = Vec::new();
        for (app, allowed, manifest) in manifests.join_all().await {
            match manifest {
                None => {}
                Some(Ok(manifest)) => ranked.extend(manifest.actions.iter().filter_map(|action| {
                    let score = relevance(&words, &app, action, &self.registry.locale)?;
                    Some((score, self.matched(&app, allowed, action, &options)))
                })),
                Some(Err(error)) => eprintln!("{} is left out: {error}", app.id),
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
        let (app, allowed) = self.registry.installed(app)?;
        if !allowed {
            return Err(not_allowed(&app));
        }
        let manifest = self.registry.manifest(connection, &app).await?;
        let action = manifest
            .action(action)
            .ok_or_else(|| unknown(&app, action))?;
        Ok(Description {
            app: app.id.clone(),
            app_name: app.name.clone(),
            action: action.id.clone(),
            title: action.title_in(&self.registry.locale).to_owned(),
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
        let sender = header
            .sender()
            .ok_or_else(|| Error::Denied("the call has no sender".to_owned()))?;
        // Before any wait, so that a cancellation sent right after finds it.
        let started = self
            .running
            .start(sender.clone().into(), invocation)
            .ok_or_else(|| Error::InvalidArguments(format!("“{invocation}” is already running")))?;
        let caller = Caller::admit(connection, &header).await?;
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
            activation_token: options.activation_token,
            files: (!files.is_empty()).then_some(files),
        };
        let mut answer = std::pin::pin!(provider.invoke(&started.id, action, &arguments, sent));
        tokio::select! {
            outcome = &mut answer => return checked(outcome?),
            () = started.cancel.notified() => {}
        }
        let cancellation = async {
            if let Err(error) = cancel_in(&provider, &started.id).await {
                eprintln!("{app} did not take the cancellation: {error}");
            }
            std::future::pending::<Infallible>().await
        };
        tokio::select! {
            outcome = &mut answer => checked(outcome?),
            never = cancellation => match never {},
        }
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "zbus hands the header over by value"
    )]
    fn cancel(&self, #[zbus(header)] header: Header<'_>, invocation: &str) -> Result<(), Error> {
        let known = header
            .sender()
            .is_some_and(|sender| self.running.cancel(sender.as_str(), invocation));
        if known {
            Ok(())
        } else {
            Err(Error::NotFound(format!("“{invocation}” is not running")))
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
        let app = self.allowed_app(caller, request).await?;
        let manifest = self.registry.manifest(connection, &app).await?;
        let action = manifest
            .action(request.action)
            .ok_or_else(|| unknown(&app, request.action))?;
        check_files(action, request.arguments, request.files)?;
        if action.effect == Effect::Destroy || !request.files.is_empty() {
            self.confirm(connection, caller, request, &app, action)
                .await?;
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

impl Broker {
    /// Asks whether to allow an app the first time a client uses it.
    async fn allowed_app(&self, caller: &Caller, request: &Request<'_>) -> Result<App, Error> {
        let (app, allowed) = self.registry.installed(request.app)?;
        if allowed {
            return Ok(app);
        }
        let question = Question {
            client: request.client_name,
            process: &caller.process(),
            app_id: &app.id,
            app: &app.name,
            about: About::App,
        };
        if self.consent.ask(&question, false).await == Answer::No {
            return Err(not_allowed(&app));
        }
        self.registry
            .set_allowed(&app.id, true)
            .map_err(|error| Error::Failed(format!("the permission was not saved: {error}")))?;
        Ok(app)
    }

    /// Asks before an action that may destroy something or receives a file.
    async fn confirm(
        &self,
        connection: &Connection,
        caller: &Caller,
        request: &Request<'_>,
        app: &App,
        action: &Action,
    ) -> Result<(), Error> {
        let title = action.title_in(&self.registry.locale);
        let client = format!("{} ({})", request.client_name, caller.program);
        let remembered = Remembered::new(connection, &app.id, &action.id, client).await?;
        // The person sees every file that is handed over.
        let memory = if request.files.is_empty() {
            remembered.read().await
        } else {
            Memory::Missing
        };
        if memory == Memory::Allowed {
            return Ok(());
        }
        let question = Question {
            client: request.client_name,
            process: &caller.process(),
            app_id: &app.id,
            app: &app.name,
            about: About::Action {
                title,
                arguments: request.arguments,
                files: request
                    .files
                    .iter()
                    .map(|(name, _, file)| Ok((name.as_str(), path_of(file)?)))
                    .collect::<io::Result<_>>()
                    .map_err(|error| Error::Failed(format!("a file has no path: {error}")))?,
            },
        };
        match self.consent.ask(&question, memory == Memory::Nothing).await {
            Answer::Once => {}
            Answer::Always => {
                if let Err(error) = remembered.allow().await {
                    eprintln!("the answer was not remembered: {error}");
                }
            }
            Answer::No => {
                return Err(Error::Denied(format!(
                    "the person did not allow “{title}” in {}",
                    app.name
                )));
            }
        }
        Ok(())
    }

    fn matched(&self, app: &App, allowed: bool, action: &Action, options: &SearchOptions) -> Match {
        let details = options.details == Some(true);
        Match {
            app: app.id.clone(),
            app_name: app.name.clone(),
            action: action.id.clone(),
            title: action.title_in(&self.registry.locale).to_owned(),
            effect: action.effect.as_str().to_owned(),
            icon: app.icon.clone(),
            allowed,
            description: details.then(|| action.description.clone()),
            input: details.then(|| action.input.to_string()),
            output: action
                .output
                .as_ref()
                .filter(|_| details)
                .map(Value::to_string),
        }
    }
}

impl Caller {
    fn process(&self) -> String {
        format!("{}, process {}", self.program, self.pid)
    }

    async fn admit(connection: &Connection, header: &Header<'_>) -> Result<Self, Error> {
        let pid = process_outside_sandbox(connection, header).await?;
        let program = std::fs::read_link(format!("/proc/{pid}/exe")).map_or_else(
            |_| "unknown program".to_owned(),
            |path| path.display().to_string(),
        );
        Ok(Self { program, pid })
    }
}

fn unknown(app: &App, action: &str) -> Error {
    Error::NotFound(format!("{} has no action “{action}”", app.name))
}

/// The app handles messages in any order, so the cancellation may arrive before the call.
async fn cancel_in(provider: &Provider1Proxy<'_>, id: &str) -> Result<(), Error> {
    let mut pause = CANCEL_PAUSE;
    for _ in 1..CANCEL_ATTEMPTS {
        match provider.cancel(id).await {
            Err(Error::NotFound(_)) => {}
            answer => return answer,
        }
        tokio::time::sleep(pause).await;
        pause *= 2;
    }
    provider.cancel(id).await
}

fn not_allowed(app: &App) -> Error {
    Error::Denied(format!(
        "the person has not allowed the actions of {}",
        app.name
    ))
}

/// `None` when no word of the query appears. The untranslated title counts too. A title weighs more than a description.
fn relevance(words: &[String], app: &App, action: &Action, locale: &Locale) -> Option<usize> {
    let title = format!("{} {} {}", app.name, action.title_in(locale), action.title).to_lowercase();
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
    check_descriptors(files).map_err(Error::InvalidArguments)
}

/// Refuses a result with a file that could block or harm the client that reads it.
fn checked(outcome: Outcome) -> Result<Outcome, Error> {
    check_descriptors(outcome.files.as_deref().unwrap_or_default()).map_err(|error| {
        Error::Failed(format!(
            "the action ended, but the app returned a file that is not valid: {error}"
        ))
    })?;
    Ok(outcome)
}

/// Only regular files open for reading and nothing else may pass, in either direction.
fn check_descriptors(files: &[PassedFile]) -> Result<(), String> {
    for (name, _, file) in files {
        let failed = |error: rustix::io::Errno| format!("“{name}”: {error}");
        let flags = rustix::fs::fcntl_getfl(file.as_fd()).map_err(failed)?;
        if flags & OFlags::ACCMODE != OFlags::RDONLY {
            return Err(format!("“{name}” is open for writing"));
        }
        let mode = rustix::fs::fstat(file.as_fd()).map_err(failed)?.st_mode;
        if flags.contains(OFlags::PATH) || !FileType::from_raw_mode(mode).is_file() {
            return Err(format!("“{name}” is not a regular file open for reading"));
        }
    }
    Ok(())
}

fn path_of(file: &impl AsFd) -> io::Result<PathBuf> {
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_fd().as_raw_fd()))
}
