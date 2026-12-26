//! Reference broker of the App Actions draft. It asks for permission on its terminal.

mod broker;
mod consent;
mod registry;
mod running;

use std::error::Error;
use std::sync::Arc;

use app_actions::{BROKER_NAME, BROKER_PATH, PROVIDER_INTERFACE};
use futures_util::StreamExt;
use zbus::fdo::DBusProxy;
use zbus::message::Type;
use zbus::names::BusName;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, MatchRule, MessageStream};

use broker::Broker;
use consent::Consent;
use registry::Registry;
use running::Running;

const USAGE: &str = "usage: app-actions-broker [list | allow <app-id> | disallow <app-id>]";

fn main() -> Result<(), Box<dyn Error>> {
    let registry = Registry::from_environment()?;
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    match arguments[..] {
        [] => serve(registry),
        ["list"] => {
            let allowed = registry.allowed()?;
            for app in registry.all() {
                let state = if allowed.contains(&app.id) {
                    "allowed"
                } else {
                    "off"
                };
                println!("{state}\t{}\t{}", app.id, app.name);
            }
            Ok(())
        }
        ["allow", app] if registry.find(app).is_none() => {
            Err(format!("no installed app “{app}” offers actions").into())
        }
        [change @ ("allow" | "disallow"), app] => Ok(registry.set_allowed(app, change == "allow")?),
        _ => Err(USAGE.into()),
    }
}

#[tokio::main]
async fn serve(registry: Registry) -> Result<(), Box<dyn Error>> {
    let registry = Arc::new(registry);
    let running = Arc::new(Running::default());
    let broker = Broker {
        registry: Arc::clone(&registry),
        running: Arc::clone(&running),
        consent: Consent::on_terminal()?,
    };
    let connection = zbus::connection::Builder::session()
        .serve_at(BROKER_PATH, broker)
        .build()
        .await?;
    let progress = provider_signals(&connection, "Progress").await?;
    let manifests = provider_signals(&connection, "ManifestChanged").await?;
    let bus = DBusProxy::new(&connection).await?;
    let departures = bus.receive_name_owner_changed().await?;
    // Last, so that nobody finds the broker before it listens.
    connection.request_name(BROKER_NAME).await?;
    eprintln!("The App Actions broker is running. It asks for permission here.");
    let emitter = SignalEmitter::new(&connection, BROKER_PATH)?;
    tokio::select! {
        () = pass_progress_on(progress, &running, &emitter) => {}
        () = follow_manifests(manifests, &registry, &emitter) => {}
        () = departures.for_each(async |change| {
            if let Ok(change) = change.args()
                && change.new_owner().is_none()
                && let BusName::Unique(client) = change.name()
            {
                running.cancel_all_of(client.as_str());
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
        if let Err(error) = Broker::actions_changed(emitter).await {
            eprintln!("the change of actions was not announced: {error}");
        }
    }
}
