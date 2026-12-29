//! Reference broker of the App Actions draft. It asks for permission in a dialog
//! of the desktop or, where there is none, on its terminal.

mod access;
mod broker;
mod consent;
mod folders;
mod permissions;
mod portal;
mod registry;
mod running;

use std::error::Error;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use app_actions::{BROKER_NAME, BROKER_PATH, PROVIDER_INTERFACE};
use futures_util::StreamExt;
use tokio::sync::mpsc;
use zbus::fdo::DBusProxy;
use zbus::message::Type;
use zbus::names::BusName;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, MatchRule, MessageStream};

use access::AccessBroker;
use broker::Broker;
use consent::Consent;
use folders::Watches;
use registry::{Installed, Registry};
use running::Running;

/// Installing an app writes several files: they are announced together.
const SETTLING: Duration = Duration::from_secs(1);

const USAGE: &str =
    "usage: app-actions-broker [--terminal | list | allow <app-id> | disallow <app-id>]";

fn main() -> Result<(), Box<dyn Error>> {
    let registry = Registry::from_environment();
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    match arguments[..] {
        [] => serve(registry, false),
        ["--terminal"] => serve(registry, true),
        ["list"] => list(&registry),
        ["allow", app] if registry.find(app).is_none() => {
            Err(format!("no installed app “{app}” offers actions").into())
        }
        ["allow", app] => choose(&registry, app, true),
        ["disallow", app] => choose(&registry, app, false),
        _ => Err(USAGE.into()),
    }
}

#[tokio::main]
async fn list(registry: &Registry) -> Result<(), Box<dyn Error>> {
    let connection = Connection::session().await?;
    let choices = registry.permissions.read(&connection).await?;
    for app in registry.all() {
        let state = if choices.allows(&app.id) {
            "allowed"
        } else if choices.refuses(&app.id) {
            "refused"
        } else {
            "off"
        };
        println!("{state}\t{}\t{}", app.id, app.name);
    }
    Ok(())
}

#[tokio::main]
async fn choose(registry: &Registry, app: &str, allow: bool) -> Result<(), Box<dyn Error>> {
    let connection = Connection::session().await?;
    let choosing = registry.permissions.choose(&connection, app, allow);
    if !choosing.await? {
        return Err("there is no permission store in this session, so nothing was saved".into());
    }
    if !allow {
        permissions::forget(&connection, app).await?;
    }
    Ok(())
}

#[tokio::main]
async fn serve(registry: Registry, terminal_only: bool) -> Result<(), Box<dyn Error>> {
    let registry = Arc::new(registry);
    let running = Arc::new(Running::default());
    // The builder waits until the connection listens. Without an object it would not, and
    // the call the bus starts this program for could be lost.
    let connection = zbus::connection::Builder::session()
        .serve_at("/", zbus::fdo::ObjectManager)
        .build()
        .await?;
    let consent = Arc::new(Consent::new(connection.clone(), terminal_only)?);
    let broker = Broker {
        registry: Arc::clone(&registry),
        running: Arc::clone(&running),
        consent: Arc::clone(&consent),
        offering: tokio::sync::Mutex::default(),
    };
    let access = AccessBroker::new(Arc::clone(&running), consent);
    connection.object_server().at(BROKER_PATH, broker).await?;
    connection.object_server().at(BROKER_PATH, access).await?;
    let progress = provider_signals(&connection, "Progress").await?;
    let manifests = provider_signals(&connection, "ManifestChanged").await?;
    let bus = DBusProxy::new(&connection).await?;
    let departures = bus.receive_name_owner_changed().await?;
    let folders = folder_changes(&registry).unwrap_or_else(|error| {
        cannot_watch(&error);
        mpsc::channel(1).1
    });
    let installed = registry.everything_installed();
    // Last, so that nobody finds the broker before it listens.
    connection.request_name(BROKER_NAME).await?;
    eprintln!("The App Actions broker is running.");
    let emitter = SignalEmitter::new(&connection, BROKER_PATH)?;
    tokio::select! {
        () = pass_progress_on(progress, &running, &emitter) => {}
        () = follow_manifests(manifests, &registry, &emitter) => {}
        () = follow_installations(folders, installed, &registry, &emitter) => {}
        () = departures.for_each(async |change| {
            let Ok(change) = change.args() else {
                return;
            };
            match (change.name(), change.new_owner().is_some()) {
                (BusName::Unique(client), false) => running.cancel_all_of(client.as_str()),
                (BusName::WellKnown(app), true) => registry.expect_answer(app.as_str()),
                _ => {}
            }
        }) => {}
    }
    Err("the session bus closed the connection".into())
}

async fn provider_signals(
    connection: &Connection,
    member: &'static str,
) -> zbus::Result<MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(PROVIDER_INTERFACE)
        .member(member)
        .build()?;
    MessageStream::for_match_rule(rule, connection, None).await
}

async fn pass_progress_on(
    mut progress: MessageStream,
    running: &Running,
    emitter: &SignalEmitter<'_>,
) {
    while let Some(Ok(signal)) = progress.next().await {
        let header = signal.header();
        let body = signal.body();
        let Ok((id, fraction, message)) = body.deserialize::<(&str, f64, &str)>() else {
            continue;
        };
        let follower = header
            .sender()
            .and_then(|provider| running.follower(provider.as_str(), id));
        if let Some((client, invocation)) = follower {
            let only_to_client = emitter
                .clone()
                .set_destination(BusName::Unique(client.into()));
            if let Err(error) =
                Broker::progress(&only_to_client, &invocation, fraction, message).await
            {
                eprintln!("progress was not sent: {error}");
            }
        }
    }
}

async fn follow_manifests(
    mut manifests: MessageStream,
    registry: &Registry,
    emitter: &SignalEmitter<'_>,
) {
    while let Some(Ok(_)) = manifests.next().await {
        registry.forget_asked();
        announce(emitter).await;
    }
}

/// Says when the folders of the apps change. The thread waits, as inotify does.
fn folder_changes(registry: &Arc<Registry>) -> io::Result<mpsc::Receiver<()>> {
    let mut watches = Watches::new(registry.folders())?;
    let (sender, changes) = mpsc::channel(1);
    let registry = Arc::clone(registry);
    let mut wait = move || {
        watches.wait()?;
        std::thread::sleep(SETTLING);
        // Before anyone reads the folders, so that no later change is missed.
        watches = Watches::new(registry.folders())?;
        io::Result::Ok(())
    };
    std::thread::Builder::new()
        .name("app-folders".to_owned())
        .spawn(move || {
            loop {
                if let Err(error) = wait() {
                    return cannot_watch(&error);
                }
                if sender.blocking_send(()).is_err() {
                    return;
                }
            }
        })?;
    Ok(changes)
}

fn cannot_watch(error: &io::Error) {
    eprintln!("installed and removed apps will not be announced: {error}");
}

/// Announces the apps installed, updated and removed.
async fn follow_installations(
    mut changes: mpsc::Receiver<()>,
    mut installed: Installed,
    registry: &Registry,
    emitter: &SignalEmitter<'_>,
) {
    while changes.recv().await.is_some() {
        let now = registry.everything_installed();
        if now != installed {
            installed = now;
            announce(emitter).await;
        }
    }
    // The rest of the broker works without this.
    std::future::pending::<()>().await;
}

async fn announce(emitter: &SignalEmitter<'_>) {
    if let Err(error) = Broker::actions_changed(emitter).await {
        eprintln!("the change of actions was not announced: {error}");
    }
}
