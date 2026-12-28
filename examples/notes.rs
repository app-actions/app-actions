//! A small provider: notes kept in memory. `examples/org.example.Notes.*` register it.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use app_actions::{
    AccessOptions, Broker1Proxy, Error, InvokeOptions, Outcome, parse_arguments, provider_path,
    require_broker,
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::Notify;
use zbus::message::Header;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, MessageStream, interface};

const APP_ID: &str = "org.example.Notes";
const LONGEST_NOTE: u64 = 1024 * 1024;
const STEPS: u32 = 20;

struct Notes {
    notes: Mutex<Vec<String>>,
    running: Mutex<HashMap<String, Arc<Notify>>>,
}

#[interface(name = "io.github.app_actions.Provider1")]
impl Notes {
    #[zbus(out_args("manifest"))]
    async fn get_manifest(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<&'static str, Error> {
        require_broker(connection, &header).await?;
        Ok(include_str!("org.example.Notes.json"))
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
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        invocation: &str,
        action: &str,
        arguments: &str,
        options: InvokeOptions,
    ) -> Result<Outcome, Error> {
        require_broker(connection, &header).await?;
        let arguments = parse_arguments(arguments)?;
        match action {
            "search-notes" => Ok(self.search(text(&arguments, "query")?)),
            "read-note" => {
                self.read(connection, invocation, text(&arguments, "id")?)
                    .await
            }
            "delete-note" => self.delete(text(&arguments, "id")?),
            "import-notes" => self.import(&arguments, options),
            "export-notes" => self.export(),
            "check-notes" => self.check(&emitter, invocation).await,
            _ => Err(Error::NotFound(format!("no action “{action}”"))),
        }
    }

    async fn cancel(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        invocation: &str,
    ) -> Result<(), Error> {
        require_broker(connection, &header).await?;
        locked(&self.running)
            .get(invocation)
            .ok_or_else(|| Error::NotFound(format!("“{invocation}” is not running")))?
            .notify_one();
        Ok(())
    }

    #[zbus(signal)]
    async fn progress(
        emitter: &SignalEmitter<'_>,
        invocation: &str,
        fraction: f64,
        message: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn manifest_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

impl Notes {
    fn search(&self, query: &str) -> Outcome {
        let notes = locked(&self.notes);
        let found: Vec<(usize, &String)> = notes
            .iter()
            .enumerate()
            .filter(|(_, note)| note.contains(query))
            .collect();
        let mut text = format!("{} notes", found.len());
        for (_, note) in &found {
            text.push('\n');
            text.push_str(note);
        }
        let found: Vec<Value> = found
            .into_iter()
            .map(|(id, note)| json!({"id": id.to_string(), "text": note}))
            .collect();
        Outcome {
            text: Some(text),
            data: Some(json!({"notes": found}).to_string()),
            files: None,
        }
    }

    /// The person decides, with the broker, and this app does what they said.
    async fn read(
        &self,
        connection: &Connection,
        invocation: &str,
        id: &str,
    ) -> Result<Outcome, Error> {
        let note = id
            .parse()
            .ok()
            .and_then(|id: usize| locked(&self.notes).get(id).cloned())
            .ok_or_else(|| Error::NotFound(format!("no note “{id}”")))?;
        let read = "read".to_owned();
        let offers = [
            (format!("note/{id}"), read.clone(), note.clone()),
            ("notes".to_owned(), read, "Every note".to_owned()),
        ];
        let granted = Broker1Proxy::new(connection)
            .await?
            .request_access(invocation, &offers, AccessOptions::default())
            .await?;
        if granted.is_empty() {
            return Err(Error::Denied("the person did not allow it".to_owned()));
        }
        Ok(said(note))
    }

    fn delete(&self, id: &str) -> Result<Outcome, Error> {
        let mut notes = locked(&self.notes);
        let id: usize = id
            .parse()
            .ok()
            .filter(|id| *id < notes.len())
            .ok_or_else(|| Error::NotFound(format!("no note “{id}”")))?;
        let note = notes.remove(id);
        Ok(said(format!("Deleted “{note}”")))
    }

    fn import(&self, arguments: &Value, options: InvokeOptions) -> Result<Outcome, Error> {
        let names = arguments["files"]
            .as_array()
            .filter(|names| !names.is_empty())
            .ok_or_else(|| Error::InvalidArguments("“files” is missing".to_owned()))?;
        let mut passed: HashMap<String, zbus::OwnedFd> = options
            .files
            .into_iter()
            .flatten()
            .map(|(name, _, file)| (name, file))
            .collect();
        let mut imported = Vec::new();
        for name in names {
            let file = name
                .as_str()
                .and_then(|name| passed.remove(name))
                .ok_or_else(|| Error::InvalidArguments(format!("no file {name}")))?;
            let mut note = String::new();
            File::from(OwnedFd::from(file))
                .take(LONGEST_NOTE)
                .read_to_string(&mut note)
                .map_err(|error| Error::Failed(format!("{name}: {error}")))?;
            imported.push(note);
        }
        let count = imported.len();
        locked(&self.notes).extend(imported);
        Ok(said(format!("Imported {count} notes")))
    }

    fn export(&self) -> Result<Outcome, Error> {
        let failed = |error: std::io::Error| Error::Failed(error.to_string());
        let mut file = tempfile::NamedTempFile::new().map_err(failed)?;
        for note in locked(&self.notes).iter() {
            writeln!(file, "{note}").map_err(failed)?;
        }
        // Opened again to give away no permission to write. The descriptor outlives the path.
        let readable = OwnedFd::from(File::open(file.path()).map_err(failed)?);
        Ok(Outcome {
            files: Some(vec![(
                "notes.txt".to_owned(),
                "text/plain".to_owned(),
                readable.into(),
            )]),
            ..said("Exported".to_owned())
        })
    }

    async fn check(&self, emitter: &SignalEmitter<'_>, invocation: &str) -> Result<Outcome, Error> {
        let cancel = Arc::new(Notify::new());
        locked(&self.running).insert(invocation.to_owned(), Arc::clone(&cancel));
        let slowly = async {
            for step in 1..=STEPS {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let fraction = f64::from(step) / f64::from(STEPS);
                Self::progress(emitter, invocation, fraction, "Checking").await?;
            }
            Ok(said("Every note is fine".to_owned()))
        };
        let outcome = tokio::select! {
            outcome = slowly => outcome,
            () = cancel.notified() => Err(Error::Cancelled("the check stopped".to_owned())),
        };
        locked(&self.running).remove(invocation);
        outcome
    }
}

fn text<'a>(arguments: &'a Value, name: &str) -> Result<&'a str, Error> {
    arguments[name]
        .as_str()
        .ok_or_else(|| Error::InvalidArguments(format!("“{name}” is missing")))
}

fn locked<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

fn said(text: String) -> Outcome {
    Outcome {
        text: Some(text),
        ..Outcome::default()
    }
}

#[tokio::main]
async fn main() -> zbus::Result<()> {
    let notes = Notes {
        notes: Mutex::new(vec!["Buy bread".to_owned(), "Call Ana".to_owned()]),
        running: Mutex::default(),
    };
    let connection = zbus::connection::Builder::session()
        .serve_at(provider_path(APP_ID), notes)
        .name(APP_ID)
        .build()
        .await?;
    let mut messages = MessageStream::from(&connection);
    while messages.next().await.is_some() {}
    Ok(())
}
