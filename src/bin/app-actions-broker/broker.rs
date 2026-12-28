//! `io.github.app_actions.Broker1`.

use std::convert::Infallible;
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use app_actions::locale::Locale;
use app_actions::manifest::{Action, Effect};
use app_actions::search::{Fit, Names, Word, folded};
use app_actions::{
    AccessOptions, Description, Error, Grant, InvokeOptions, LONGEST_CLIENT_NAME, MOST_FILES,
    Match, Offer, Outcome, PassedFile, Provider1Proxy, SearchOptions, parse_arguments,
    process_outside_sandbox,
};
use futures_util::StreamExt;
use rustix::fs::{FileType, OFlags};
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use zbus::fdo::DBusProxy;
use zbus::message::Header;
use zbus::names::BusName;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, interface};

use crate::access::{self, Grants, Offered};
use crate::consent::{About, Answer, Consent, Question};
use crate::permissions::{Choices, Memory, Remembered};
use crate::registry::{App, Registry, Silent};
use crate::running::{Asking, Ongoing, Running, Started};

/// How often a cancellation is repeated to an app that does not know the invocation yet.
const CANCEL_ATTEMPTS: u32 = 6;
const CANCEL_PAUSE: Duration = Duration::from_millis(50);
const UNNAMED_CLIENT: &str = "An app without a name";
/// Bytes of the path of a program in the ID of a client, which has 512 with its name.
const LONGEST_PROGRAM: usize = 380;

#[derive(Debug)]
pub(crate) struct Broker {
    pub(crate) registry: Arc<Registry>,
    pub(crate) running: Arc<Running>,
    pub(crate) consent: Consent,
    /// One search at a time asks whether to allow an app.
    pub(crate) offering: Mutex<()>,
    /// One request for access at a time asks the person.
    pub(crate) asking_access: Mutex<()>,
    /// One change at a time to what the clients may use of the apps. Never held during a
    /// question.
    pub(crate) granting: Mutex<()>,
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
        let caller = Caller::admit(connection, &header).await?;
        client_name(options.client_name.as_deref())?;
        let words = Word::all_in(query);
        let shows_all = options.not_allowed == Some(true);
        let may_ask = !shows_all && options.ask == Some(true);
        let choices = self.registry.choices(connection).await?;
        let mut found = self
            .find(connection, &words, &options, &choices, shows_all || may_ask)
            .await;
        if may_ask {
            if let Some(offer) = Self::worth_offering(&choices, &found)
                && self
                    .offer(connection, &header, &caller, query, &options, offer)
                    .await?
            {
                let choices = self.registry.choices(connection).await?;
                found = self
                    .find(connection, &words, &options, &choices, false)
                    .await;
            }
            found.retain(|found| found.action.allowed);
        }
        let limit = options.limit.map_or(usize::MAX, |limit| {
            usize::try_from(limit).unwrap_or(usize::MAX)
        });
        Ok(found
            .into_iter()
            .take(limit)
            .map(|found| found.action)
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
        let (app, allowed) = self.registry.installed(connection, app).await?;
        if !allowed {
            return Err(not_allowed(&app));
        }
        let manifest = self
            .registry
            .manifest(connection, &app, Silent::AskAgain)
            .await?;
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
            client_name: client_name(options.client_name.as_deref())?,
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
        // Never the one the client sent.
        let client_id = Some(caller.id(request.client_name));
        let sent = InvokeOptions {
            client_name: options.client_name,
            client_id,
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

    #[zbus(out_args("granted"))]
    async fn request_access(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        invocation: &str,
        offers: Vec<Offer>,
        options: AccessOptions,
    ) -> Result<Vec<String>, Error> {
        let mut ongoing = self.ongoing(&header, invocation)?;
        let offers = access::offered(offers)?;
        let asking = Arc::clone(&ongoing.asking);
        tokio::select! {
            granted = self.grant(connection, &asking, &offers, options.multiple == Some(true)) => {
                granted
            }
            () = ongoing.over() => Err(Error::Cancelled("the invocation ended".to_owned())),
        }
    }

    #[zbus(out_args("granted"))]
    async fn list_access(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        invocation: &str,
    ) -> Result<Vec<Grant>, Error> {
        let asking = self.ongoing(&header, invocation)?.asking;
        let grants = Grants::read(connection, &asking.app.id, &asking.client_id).await?;
        Ok(grants.list())
    }

    async fn add_access(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        invocation: &str,
        created: Vec<Grant>,
    ) -> Result<(), Error> {
        let asking = self.ongoing(&header, invocation)?.asking;
        let created = access::created(created)?;
        let _turn = self.granting.lock().await;
        let mut grants = Grants::read(connection, &asking.app.id, &asking.client_id).await?;
        grants.add(created);
        grants.save().await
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
        let app = self.allowed_app(connection, caller, request).await?;
        let manifest = self
            .registry
            .manifest(connection, &app, Silent::AskAgain)
            .await?;
        let action = manifest
            .action(request.action)
            .ok_or_else(|| unknown(&app, request.action))?;
        check_files(action, request.arguments, request.files)?;
        if action.effect == Effect::Destroy || !request.files.is_empty() {
            self.confirm(connection, caller, request, &app, action)
                .await?;
        }
        let owner = app.start(connection).await?;
        self.registry
            .check_unchanged(connection, &app, &owner, action)
            .await?;
        started.runs_in(
            owner.clone(),
            Asking {
                app: app.clone(),
                client_id: caller.id(request.client_name),
                client_name: request.client_name.to_owned(),
                process: caller.process(),
            },
        );
        Ok(app.provider(connection, &owner).await?)
    }
}

impl Broker {
    fn ongoing(&self, header: &Header<'_>, invocation: &str) -> Result<Ongoing, Error> {
        header
            .sender()
            .and_then(|sender| self.running.ongoing(sender.as_str(), invocation))
            .ok_or_else(|| Error::NotFound(format!("this app is not running “{invocation}”")))
    }

    /// The resources of `offers` the client may use, after asking the person if needed.
    async fn grant(
        &self,
        connection: &Connection,
        asking: &Asking,
        offers: &[Offered],
        multiple: bool,
    ) -> Result<Vec<String>, Error> {
        let read = || Grants::read(connection, &asking.app.id, &asking.client_id);
        let enough = |grants: &Grants| {
            let mut held = offers.iter().map(|offer| grants.cover(offer));
            if multiple {
                held.all(|held| held)
            } else {
                held.any(|held| held)
            }
        };
        let resources = |offers: &[&Offered]| -> Vec<String> {
            offers.iter().map(|offer| offer.resource.clone()).collect()
        };
        let mut grants = read().await?;
        let mut turn = None;
        if !enough(&grants) {
            // One at a time, so that two calls that need the same ask once.
            turn = Some(self.asking_access.lock().await);
            grants = read().await?;
        }
        let (held, missing): (Vec<&Offered>, Vec<&Offered>) =
            offers.iter().partition(|offer| grants.cover(offer));
        if turn.is_none() || enough(&grants) {
            return Ok(resources(&held));
        }
        let question = Question {
            client: &asking.client_name,
            process: &asking.process,
            app_id: &asking.app.id,
            app: &asking.app.name,
            about: About::Access {
                offers: &missing,
                multiple,
            },
        };
        let reply = self.consent.ask(&question, grants.can_be_saved()).await;
        let chosen: Vec<&Offered> = match reply.answer {
            Answer::No | Answer::Unanswered => Vec::new(),
            Answer::Once | Answer::Always => reply
                .chosen
                .iter()
                .filter_map(|index| missing.get(*index).copied())
                .collect(),
        };
        if reply.answer == Answer::Always && !chosen.is_empty() {
            let saved = async {
                let _change = self.granting.lock().await;
                // The app may have added some during the question.
                let mut grants = read().await?;
                grants.add(chosen.iter().map(|offer| offer.grant()));
                grants.save().await
            };
            if let Err(error) = saved.await {
                eprintln!("the answer was not remembered: {error}");
            }
        }
        let mut granted = resources(&held);
        granted.extend(resources(&chosen));
        Ok(granted)
    }
}

/// An action that answers a search.
struct Found {
    relevance: Relevance,
    action: Match,
}

impl Broker {
    /// The actions that match, the most relevant first.
    async fn find(
        &self,
        connection: &Connection,
        words: &[Word],
        options: &SearchOptions,
        choices: &Choices,
        not_allowed_too: bool,
    ) -> Vec<Found> {
        let mut manifests = JoinSet::new();
        for app in self.registry.all() {
            let allowed = choices.allows(&app.id);
            if !allowed && !not_allowed_too {
                continue;
            }
            let (registry, connection) = (Arc::clone(&self.registry), connection.clone());
            manifests.spawn(async move {
                // An app that is not allowed is never started.
                let manifest = if allowed {
                    Some(registry.manifest(&connection, &app, Silent::LeaveOut).await)
                } else {
                    registry.installed_manifest(&app)
                };
                (app, allowed, manifest)
            });
        }
        let mut offering = Vec::new();
        for (app, allowed, manifest) in manifests.join_all().await {
            match manifest {
                None => {}
                Some(Ok(manifest)) => offering.push((app, allowed, manifest)),
                Some(Err(error)) => eprintln!("{} is left out: {error}", app.id),
            }
        }
        let candidates: Vec<(&App, bool, &Action, Described)> = offering
            .iter()
            .flat_map(|(app, allowed, manifest)| {
                manifest.actions.iter().map(move |action| {
                    let described = Described::new(app, action, &self.registry.locale);
                    (app, *allowed, action, described)
                })
            })
            .collect();
        // Only what the client will see counts: the rest must not change its answer.
        let shows_all = options.not_allowed == Some(true);
        let misspelled: Vec<bool> = words
            .iter()
            .map(|word| {
                !candidates.iter().any(|(_, allowed, _, described)| {
                    (*allowed || shows_all) && described.points(word) > 0
                })
            })
            .collect();
        let mut found: Vec<Found> = candidates
            .iter()
            .filter_map(|(app, allowed, action, described)| {
                Some(Found {
                    relevance: described.relevance(words, &misspelled)?,
                    action: self.matched(app, *allowed, action, options),
                })
            })
            .collect();
        found.sort_by(|a, b| {
            b.relevance.score.cmp(&a.relevance.score).then_with(|| {
                (&a.action.app, &a.action.action).cmp(&(&b.action.app, &b.action.action))
            })
        });
        found
    }

    /// The action of an app the person has not decided on, when it fits better than every
    /// allowed one.
    fn worth_offering<'a>(choices: &Choices, found: &'a [Found]) -> Option<&'a Match> {
        let best_allowed = found
            .iter()
            .filter(|found| found.action.allowed)
            .map(|found| found.relevance.fit)
            .max()
            .unwrap_or_default();
        let mut offer: Option<&Found> = None;
        for candidate in found {
            if !candidate.action.allowed
                && candidate.relevance.in_title
                && candidate.relevance.fit > offer.map_or(best_allowed, |best| best.relevance.fit)
                && !choices.refuses(&candidate.action.app)
            {
                offer = Some(candidate);
            }
        }
        offer.map(|found| &found.action)
    }

    /// Asks whether to allow the app of `offer`, and keeps the answer. Says whether it is
    /// allowed now.
    async fn offer(
        &self,
        connection: &Connection,
        header: &Header<'_>,
        caller: &Caller,
        query: &str,
        options: &SearchOptions,
        offer: &Match,
    ) -> Result<bool, Error> {
        let left = departure(connection, header).await?;
        let asked = async {
            let _turn = self.offering.lock().await;
            // Another search may have asked the same while this one waited.
            let choices = self.registry.choices(connection).await?;
            if choices.allows(&offer.app) || choices.refuses(&offer.app) {
                return Ok(choices.allows(&offer.app));
            }
            let question = Question {
                client: client_name(options.client_name.as_deref())?,
                process: &caller.process(),
                app_id: &offer.app,
                app: &offer.app_name,
                about: About::Found {
                    title: &offer.title,
                    query,
                },
            };
            let answer = self.consent.ask(&question, false).await.answer;
            self.decided(connection, &offer.app, answer).await
        };
        tokio::select! {
            allowed = asked => allowed,
            () = left => Ok(false),
        }
    }

    /// Keeps the answer about an app. Says whether it is allowed now.
    async fn decided(
        &self,
        connection: &Connection,
        app: &str,
        answer: Answer,
    ) -> Result<bool, Error> {
        let allowed = match answer {
            Answer::Unanswered => return Ok(false),
            Answer::No => false,
            Answer::Once | Answer::Always => true,
        };
        let saved = self
            .registry
            .permissions
            .choose(connection, app, allowed)
            .await
            .map_err(|error| Error::Failed(format!("the permission was not saved: {error}")))?;
        if !saved {
            eprintln!(
                "there is no permission store: the answer about {app} lasts until the broker ends"
            );
        }
        Ok(allowed)
    }

    /// Asks whether to allow an app the first time a client uses it.
    async fn allowed_app(
        &self,
        connection: &Connection,
        caller: &Caller,
        request: &Request<'_>,
    ) -> Result<App, Error> {
        let (app, allowed) = self.registry.installed(connection, request.app).await?;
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
        let answer = self.consent.ask(&question, false).await.answer;
        if self.decided(connection, &app.id, answer).await? {
            Ok(app)
        } else {
            Err(not_allowed(&app))
        }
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
        let client = caller.id(request.client_name);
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
        let reply = self.consent.ask(&question, memory == Memory::Nothing).await;
        match reply.answer {
            Answer::Once => {}
            Answer::Always => {
                if let Err(error) = remembered.allow().await {
                    eprintln!("the answer was not remembered: {error}");
                }
            }
            Answer::No | Answer::Unanswered => {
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
    /// Names the client in what is remembered about it.
    fn id(&self, client_name: &str) -> String {
        let program = lasting(&self.program);
        // The end tells programs apart better than the start.
        let start = program
            .char_indices()
            .map(|(start, _)| start)
            .find(|start| program.len() - start <= LONGEST_PROGRAM)
            .unwrap_or_default();
        format!("{client_name} ({})", &program[start..])
    }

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

/// The name to show and remember for a client. A long one is refused: cut, it could be that
/// of another client.
fn client_name(given: Option<&str>) -> Result<&str, Error> {
    let name = given.unwrap_or(UNNAMED_CLIENT);
    if name.len() > LONGEST_CLIENT_NAME {
        return Err(Error::InvalidArguments(format!(
            "the name of the client has more than {LONGEST_CLIENT_NAME} bytes"
        )));
    }
    Ok(name)
}

/// The path of a program without what an update changes. In the Nix store that is the hash
/// and the version of its folder; Linux marks a program replaced while it runs.
fn lasting(program: &str) -> String {
    let program = program.strip_suffix(" (deleted)").unwrap_or(program);
    let Some((folder, inside)) = program
        .strip_prefix("/nix/store/")
        .and_then(|path| path.split_once('/'))
    else {
        return program.to_owned();
    };
    let name = folder.split_once('-').map_or(folder, |(_hash, name)| name);
    // As Nix does: the version starts at the first dash that no letter follows.
    let version = name
        .match_indices('-')
        .map(|(dash, _)| dash)
        .find(|dash| !name[dash + 1..].starts_with(|next: char| next.is_ascii_alphabetic()));
    format!("{}/{inside}", &name[..version.unwrap_or(name.len())])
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

/// Ends when the caller leaves the bus.
async fn departure(
    connection: &Connection,
    header: &Header<'_>,
) -> Result<impl Future<Output = ()> + use<>, Error> {
    let caller = header
        .sender()
        .ok_or_else(|| Error::Failed("the call has no sender".to_owned()))?
        .to_owned();
    let bus = DBusProxy::new(connection).await?;
    let mut changes = bus
        .receive_name_owner_changed_with_args(&[(0, caller.as_str())])
        .await?;
    let here = bus.name_has_owner(BusName::Unique(caller)).await;
    let here = here.map_err(zbus::Error::from)?;
    Ok(async move {
        if here {
            changes.next().await;
        }
    })
}

/// How well an action answers a search.
struct Relevance {
    /// Orders the results.
    score: usize,
    /// The score without guesses and without the words that are too short to mean something.
    fit: usize,
    /// A word of the title starts with one of the words that count for `fit`.
    in_title: bool,
}

/// What a search reads of an action.
struct Described {
    names: Names,
    description: String,
}

impl Described {
    const SHORTEST_WORD: usize = 3;
    /// Less than a name that has the word and more than a description that does.
    const GUESS: usize = 2;

    /// The untranslated title and the ID of the action count too.
    fn new(app: &App, action: &Action, locale: &Locale) -> Self {
        let titles = [action.title_in(locale), &action.title, &action.id];
        Self {
            names: Names::new(&app.id, &app.name, &titles),
            description: folded(&action.description),
        }
    }

    /// A name weighs more than a description.
    fn points(&self, word: &Word) -> usize {
        let name = match self.names.fit(word) {
            Some(Fit::Start) => 4,
            Some(Fit::Inside) => 3,
            None => 0,
        };
        name + usize::from(word.is_in(&self.description))
    }

    /// `None` when no word of the query appears. The words in `misspelled` are in no action,
    /// so one with a typo is enough.
    fn relevance(&self, words: &[Word], misspelled: &[bool]) -> Option<Relevance> {
        let guesses = words
            .iter()
            .zip(misspelled)
            .filter(|(word, misspelled)| **misspelled && self.names.resemble(word))
            .count();
        let exact: usize = words.iter().map(|word| self.points(word)).sum();
        let score = exact + guesses * Self::GUESS;
        let telling = || {
            words
                .iter()
                .filter(|word| word.letters() >= Self::SHORTEST_WORD)
        };
        (words.is_empty() || score > 0).then(|| Relevance {
            score,
            fit: telling().map(|word| self.points(word)).sum(),
            in_title: telling().any(|word| self.names.fit(word) == Some(Fit::Start)),
        })
    }
}

fn check_files(action: &Action, arguments: &Value, files: &[PassedFile]) -> Result<(), Error> {
    let mut expected = action
        .files_in(arguments)
        .map_err(Error::InvalidArguments)?;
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
    if files.len() > MOST_FILES {
        return Err(format!(
            "there are {} files and the most is {MOST_FILES}",
            files.len()
        ));
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_keeps_its_name_after_an_update() {
        let store = |folder: &str| lasting(&format!("/nix/store/{folder}/bin/agent"));
        assert_eq!(store("0a1b-my-agent-1.2.0"), "my-agent/bin/agent");
        assert_eq!(store("9z8y-my-agent-1.3.0-rc1"), "my-agent/bin/agent");
        assert_eq!(store("9z8y-agent"), "agent/bin/agent");
        assert_eq!(lasting("/usr/bin/agent (deleted)"), "/usr/bin/agent");
    }

    #[test]
    fn the_id_of_a_client_fits_in_what_the_specification_gives_it() {
        let name = "n".repeat(LONGEST_CLIENT_NAME);
        let caller = Caller {
            program: format!("/{}/agent", "ñ".repeat(400)),
            pid: 1,
        };
        let id = caller.id(client_name(Some(&name)).unwrap());
        assert!(id.len() <= 512, "{}", id.len());
        assert!(id.ends_with("ñ/agent)"), "{id}");
        assert!(client_name(Some(&format!("{name}n"))).is_err());
    }
}
