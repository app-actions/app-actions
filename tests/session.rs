//! The broker, the example app, the MCP bridge and the `KRunner` runner on a private bus.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use app_actions::{
    Access1Proxy, AccessOptions, BROKER_NAME, BROKER_PATH, Broker1Proxy, Error, InvokeOptions,
    LONGEST_CLIENT_NAME, MOST_FILES, Outcome, PROVIDER_INTERFACE, PassedFile, Provider1Proxy,
    SearchOptions, provider_path,
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::task::JoinHandle;
use zbus::fdo::IntrospectableProxy;
use zbus::names::MemberName;
use zbus::zvariant::OwnedVariant;
use zbus::{Connection, MessageStream, ObjectPath, OwnedObjectPath};
use zbus_xml::{Arg, ArgDirection, Node};

const NOTES: &str = "org.example.Notes";
const PATIENCE: Duration = Duration::from_secs(20);

struct Session {
    dir: TempDir,
    address: String,
    bus: Child,
    broker: Child,
    terminal: ChildStdin,
    shown: mpsc::Receiver<String>,
}

impl Drop for Session {
    fn drop(&mut self) {
        for child in [&mut self.broker, &mut self.bus] {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn lines_of(stream: impl std::io::Read + Send + 'static) -> mpsc::Receiver<String> {
    let (sender, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    lines
}

fn wait_for(lines: &mpsc::Receiver<String>, text: &str) -> String {
    let mut seen = String::new();
    loop {
        let line = lines
            .recv_timeout(PATIENCE)
            .unwrap_or_else(|_| panic!("“{text}” did not appear in: {seen}"));
        seen.push_str(&line);
        seen.push('\n');
        if line.contains(text) {
            return seen;
        }
    }
}

impl Session {
    fn start(manifest_installed: bool) -> Self {
        Self::start_in("C", manifest_installed, &["--terminal"])
    }

    fn start_in(locale: &str, manifest_installed: bool, options: &[&str]) -> Self {
        let session = Self::without_store(locale, manifest_installed, options);
        session.start_store();
        session
    }

    fn without_store(locale: &str, manifest_installed: bool, options: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        for folder in ["applications", "app-actions", "services"] {
            fs::create_dir_all(data.join(folder)).unwrap();
        }
        let private = fs::Permissions::from_mode(0o700);
        fs::create_dir(dir.path().join("run")).unwrap();
        fs::set_permissions(dir.path().join("run"), private).unwrap();
        let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
        fs::copy(
            examples.join("org.example.Notes.desktop"),
            data.join("applications/org.example.Notes.desktop"),
        )
        .unwrap();
        if manifest_installed {
            fs::copy(
                examples.join("org.example.Notes.json"),
                data.join("app-actions/org.example.Notes.json"),
            )
            .unwrap();
        }
        let notes = Path::new(env!("CARGO_BIN_EXE_app-actions-broker"))
            .with_file_name("examples")
            .join("notes");
        fs::write(
            data.join("services/org.example.Notes.service"),
            format!("[D-BUS Service]\nName={NOTES}\nExec={}\n", notes.display()),
        )
        .unwrap();
        let config = dir.path().join("bus.conf");
        fs::write(
            &config,
            format!(
                "<busconfig><type>session</type><listen>unix:path={0}/bus</listen>\
                 <servicedir>{0}/data/services</servicedir>\
                 <policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/>\
                 <allow eavesdrop=\"true\"/>\
                 <allow own=\"*\"/></policy></busconfig>",
                dir.path().display()
            ),
        )
        .unwrap();
        // The programs the bus starts get its environment.
        let mut bus = Self::command(dir.path(), "", "dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon is in the development shell");
        let address = lines_of(bus.stdout.take().unwrap())
            .recv_timeout(PATIENCE)
            .unwrap();
        let mut broker = Self::command(
            dir.path(),
            &address,
            env!("CARGO_BIN_EXE_app-actions-broker"),
        )
        .args(options)
        .env("LC_ALL", locale)
        .env("XDG_CURRENT_DESKTOP", "test")
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
        let shown = lines_of(broker.stderr.take().unwrap());
        wait_for(&shown, "broker is running");
        Self {
            terminal: broker.stdin.take().unwrap(),
            dir,
            address,
            bus,
            broker,
            shown,
        }
    }

    fn command(dir: &Path, address: &str, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env("DBUS_SESSION_BUS_ADDRESS", address)
            .env("XDG_DATA_HOME", dir.join("data"))
            .env("XDG_DATA_DIRS", dir.join("none"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("HOME", dir)
            .env("XDG_RUNTIME_DIR", dir.join("run"))
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env("XDG_CONFIG_DIRS", dir.join("none"))
            // A window goes to the display of the test, not to the person's.
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("QT_QPA_PLATFORM")
            .env_remove("QT_QPA_PLATFORMTHEME");
        command
    }

    /// Ends with the bus.
    fn start_store(&self) {
        let (address, (ready, started)) = (self.address.clone(), mpsc::channel());
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let store = zbus::connection::Builder::address(address.as_str())
                    .build()
                    .await
                    .unwrap();
                let calls = MessageStream::from(&store);
                store
                    .request_name("org.freedesktop.impl.portal.PermissionStore")
                    .await
                    .unwrap();
                ready.send(()).unwrap();
                keep_permissions(&store, calls).await;
            });
        });
        started.recv_timeout(PATIENCE).unwrap();
    }

    /// As a system does that allows an app from the start.
    fn allow_by_default(&self) {
        let folder = self.dir.path().join("none/app-actions");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("allowed"), format!("{NOTES}\n")).unwrap();
    }

    fn set_allowed(&self, change: &str) {
        assert!(self.saves(change));
    }

    fn saves(&self, change: &str) -> bool {
        self.saves_for(NOTES, change)
    }

    fn saves_for(&self, app: &str, change: &str) -> bool {
        let program = env!("CARGO_BIN_EXE_app-actions-broker");
        let done = Self::command(self.dir.path(), &self.address, program)
            .args([change, app])
            .status();
        done.unwrap().success()
    }

    async fn connect(&self) -> Connection {
        zbus::connection::Builder::address(self.address.as_str())
            .build()
            .await
            .unwrap()
    }

    async fn client(&self) -> Broker1Proxy<'static> {
        Broker1Proxy::new(&self.connect().await).await.unwrap()
    }

    fn answer(&mut self, answer: &str) -> String {
        let question = wait_for(&self.shown, "Allow?");
        writeln!(self.terminal, "{answer}").unwrap();
        question
    }

    fn file(&self, name: &str, text: &str) -> PathBuf {
        let path = self.dir.path().join(name);
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }
}

fn passed(name: &str, file: File) -> InvokeOptions {
    let file: PassedFile = (name.into(), "text/plain".into(), OwnedFd::from(file).into());
    InvokeOptions {
        client_name: Some("Test".into()),
        files: Some(vec![file]),
        ..InvokeOptions::default()
    }
}

async fn invoke(
    client: &Broker1Proxy<'_>,
    action: &str,
    arguments: Value,
) -> Result<String, Error> {
    client
        .invoke(
            "1",
            NOTES,
            action,
            &arguments.to_string(),
            InvokeOptions::default(),
        )
        .await
        .map(|outcome| outcome.text.unwrap() + &outcome.data.unwrap_or_default())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_is_off_until_the_person_allows_it() {
    let mut session = Session::start(true);
    let client = session.client().await;
    let found = client.search("", SearchOptions::default()).await.unwrap();
    assert!(found.is_empty());
    let options = SearchOptions {
        not_allowed: Some(true),
        details: Some(true),
        ..SearchOptions::default()
    };
    let found = client.search("delete", options).await.unwrap();
    assert!(!found[0].allowed);
    assert!(found[0].input.as_ref().unwrap().contains("search-notes"));
    let refused = client.describe(NOTES, "search-notes").await;
    assert!(matches!(refused, Err(Error::Denied(_))), "{refused:?}");

    for (answer, allowed) in [("n", false), ("y", true)] {
        let caller = client.clone();
        let search =
            tokio::spawn(
                async move { invoke(&caller, "search-notes", json!({"query": ""})).await },
            );
        let question = session.answer(answer);
        assert!(question.contains("not allowed yet"), "{question}");
        let outcome = search.await.unwrap();
        assert_eq!(outcome.is_ok(), allowed, "{outcome:?}");
    }
    let found = client.search("", SearchOptions::default()).await.unwrap();
    assert_eq!(found.len(), 6);
    let found = client
        .search(
            "delete a note",
            SearchOptions {
                limit: Some(1),
                ..SearchOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].action, "delete-note");

    session.set_allowed("disallow");
    let refused = client.describe(NOTES, "search-notes").await;
    assert!(matches!(refused, Err(Error::Denied(_))), "{refused:?}");
}

async fn look_for(client: &Broker1Proxy<'_>, query: &str) -> usize {
    let options = SearchOptions {
        ask: Some(true),
        client_name: Some("agent".to_owned()),
        ..SearchOptions::default()
    };
    client.search(query, options).await.unwrap().len()
}

fn looking_for(client: &Broker1Proxy<'static>, query: &'static str) -> JoinHandle<usize> {
    let client = client.clone();
    tokio::spawn(async move { look_for(&client, query).await })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_search_asks_once_to_allow_an_app_that_fits() {
    let mut session = Session::start(true);
    let client = session.client().await;
    // Nothing to look for, words that say nothing, and one only in descriptions.
    for query in ["", "a to", "cannot"] {
        let options = SearchOptions {
            not_allowed: Some(true),
            ..SearchOptions::default()
        };
        assert!(!client.search(query, options).await.unwrap().is_empty());
        assert_eq!(look_for(&client, query).await, 0, "{query}");
    }

    let leaving = session.client().await;
    let search = looking_for(&leaving, "import");
    wait_for(&session.shown, "Allow?");
    leaving.inner().connection().clone().close().await.unwrap();
    wait_for(&session.shown, "withdrawn");
    search.abort();

    // Both searches wait for one answer. Leaving was not one.
    let searches = [
        looking_for(&client, "import"),
        looking_for(&client, "import"),
    ];
    let question = session.answer("n");
    for part in ["“agent”", "“Import Notes”", "It searched for: import"] {
        assert!(question.contains(part), "{question}");
    }
    for search in searches {
        assert_eq!(search.await.unwrap(), 0);
    }
    assert_eq!(look_for(&client, "import").await, 0);

    // Running an action still asks, and a yes there counts for searches.
    let caller = client.clone();
    let run = tokio::spawn(async move { invoke(&caller, "export-notes", json!({})).await });
    session.answer("y");
    run.await.unwrap().unwrap();
    assert!(look_for(&client, "import").await > 0);
    session.set_allowed("disallow");
    assert_eq!(look_for(&client, "import").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_person_chooses_wins_over_what_the_system_allows() {
    let session = Session::start(true);
    let client = session.client().await;
    assert_eq!(look_for(&client, "").await, 0);
    session.allow_by_default();
    assert_eq!(look_for(&client, "").await, 6);
    session.set_allowed("disallow");
    assert_eq!(look_for(&client, "import").await, 0);
    session.set_allowed("allow");
    assert_eq!(look_for(&client, "").await, 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_store_an_answer_lasts_as_long_as_the_broker() {
    let mut session = Session::without_store("C", true, &["--terminal"]);
    assert!(!session.saves("allow"));
    let client = session.client().await;
    let search = looking_for(&client, "import");
    session.answer("y");
    assert!(search.await.unwrap() > 0);
    assert_eq!(look_for(&client, "").await, 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_search_asks_only_about_an_app_better_than_the_allowed_ones() {
    let mut session = Session::start(true);
    session.set_allowed("allow");
    let data = session.dir.path().join("data");
    fs::write(
        data.join("applications/org.example.Share.desktop"),
        "[Desktop Entry]\nName=Share\nImplements=io.github.app_actions.Provider1;\n",
    )
    .unwrap();
    let manifest = json!({"version": 0, "actions": [{"id": "send", "title": "Send Notes to Phone",
        "description": "Sends.", "effect": "write", "input": {"type": "object"}}]});
    fs::write(
        data.join("app-actions/org.example.Share.json"),
        manifest.to_string(),
    )
    .unwrap();
    let client = session.client().await;
    assert!(look_for(&client, "import notes").await > 0);
    let before = look_for(&client, "notes").await;
    let search = looking_for(&client, "send notes to phone");
    let question = session.answer("y");
    assert!(question.contains("Share can do"), "{question}");
    assert_eq!(search.await.unwrap(), before + 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn searching_starts_no_app_that_installs_its_manifest_and_running_does() {
    let session = Session::start(true);
    session.set_allowed("allow");
    let client = session.client().await;
    let bus = zbus::fdo::DBusProxy::new(client.inner().connection())
        .await
        .unwrap();
    client.search("", SearchOptions::default()).await.unwrap();
    client.describe(NOTES, "search-notes").await.unwrap();
    assert!(!bus.name_has_owner(NOTES.try_into().unwrap()).await.unwrap());
    let found = invoke(&client, "search-notes", json!({"query": "bread"})).await;
    assert!(found.unwrap().contains("Buy bread"));
    assert!(bus.name_has_owner(NOTES.try_into().unwrap()).await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_without_a_service_file_runs_its_actions_while_it_is_open() {
    let session = Session::start(true);
    session.set_allowed("allow");
    let client = session.client().await;
    let service = session
        .dir
        .path()
        .join("data/services/org.example.Notes.service");
    fs::remove_file(service).unwrap();
    let bus = zbus::fdo::DBusProxy::new(client.inner().connection())
        .await
        .unwrap();
    bus.reload_config().await.unwrap();

    let closed = invoke(&client, "search-notes", json!({"query": "bread"})).await;
    let error = closed.unwrap_err();
    assert!(
        matches!(&error, Error::Failed(told) if told == "Notes is not open and cannot start on its own"),
        "{error:?}"
    );
    assert!(!app_actions::broker_is_missing(&error));

    let notes = Path::new(env!("CARGO_BIN_EXE_app-actions-broker"))
        .with_file_name("examples")
        .join("notes");
    let mut app = Session::command(
        session.dir.path(),
        &session.address,
        notes.to_str().unwrap(),
    )
    .spawn()
    .unwrap();
    let deadline = Instant::now() + PATIENCE;
    while !bus.name_has_owner(NOTES.try_into().unwrap()).await.unwrap() {
        assert!(Instant::now() < deadline, "the app did not take its name");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let found = invoke(&client, "search-notes", json!({"query": "bread"})).await;
    app.kill().unwrap();
    app.wait().unwrap();
    assert!(found.unwrap().contains("Buy bread"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_without_an_installed_manifest_is_asked_for_it() {
    let session = Session::start(false);
    session.set_allowed("allow");
    let client = session.client().await;
    let found = client.search("notes", SearchOptions::default()).await;
    assert_eq!(found.unwrap().len(), 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_destructive_action_runs_only_when_the_person_says_yes() {
    let mut session = Session::start(true);
    session.set_allowed("allow");
    let client = session.client().await;
    // Typed before the question, so it answers nothing.
    writeln!(session.terminal, "y").unwrap();
    for (answer, left) in [("n", 2), ("", 2), ("y", 1)] {
        let caller = client.clone();
        let deletion =
            tokio::spawn(async move { invoke(&caller, "delete-note", json!({"id": "0"})).await });
        let question = session.answer(answer);
        assert!(question.contains("Delete Note"), "{question}");
        assert!(question.contains("id: \"0\""), "{question}");
        let outcome = deletion.await.unwrap();
        assert_eq!(outcome.is_ok(), answer == "y", "{outcome:?}");
        let notes = invoke(&client, "search-notes", json!({"query": ""})).await;
        assert!(notes.unwrap().starts_with(&format!("{left} notes")));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_reaches_the_app_only_after_the_person_sees_its_real_path() {
    let mut session = Session::start(true);
    session.set_allowed("allow");
    let client = session.client().await;
    let path = session.file("secret.txt", "Water the plants");
    let caller = client.clone();
    let file = File::open(&path).unwrap();
    let import = tokio::spawn(async move {
        let arguments = json!({"files": ["holiday.txt"]}).to_string();
        caller
            .invoke(
                "1",
                NOTES,
                "import-notes",
                &arguments,
                passed("holiday.txt", file),
            )
            .await
    });
    let question = session.answer("y");
    assert!(question.contains(path.to_str().unwrap()), "{question}");
    import.await.unwrap().unwrap();
    let found = invoke(&client, "search-notes", json!({"query": "plants"})).await;
    assert!(found.unwrap().contains("Water the plants"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_action_gets_a_list_of_files_in_order_and_the_person_sees_them_all() {
    let mut session = Session::start(true);
    session.set_allowed("allow");
    let client = session.client().await;
    let names: Vec<String> = (0..MOST_FILES).map(|n| format!("{n}.txt")).collect();
    let mut options = InvokeOptions::default();
    // Passed in the opposite order: only the list says which goes first.
    let files = names.iter().rev().map(|name| {
        let file = File::open(session.file(name, &format!("plan {name}"))).unwrap();
        (
            name.clone(),
            "text/plain".to_owned(),
            OwnedFd::from(file).into(),
        )
    });
    options.files = Some(files.collect());
    let (caller, given) = (client.clone(), json!({"files": names}).to_string());
    let import = tokio::spawn(async move {
        caller
            .invoke("1", NOTES, "import-notes", &given, options)
            .await
    });
    let question = session.answer("y");
    for name in &names {
        assert!(question.contains(&format!("File {name}: /")), "{question}");
    }
    assert_eq!(
        import.await.unwrap().unwrap().text.unwrap(),
        "Imported 16 notes"
    );
    let found = invoke(&client, "search-notes", json!({"query": "plan"})).await;
    let expected: Vec<_> = names.iter().map(|name| format!("plan {name}")).collect();
    assert!(found.unwrap().contains(&expected.join("\n")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_is_writable_missing_or_unasked_for_is_refused() {
    let session = Session::start(true);
    session.set_allowed("allow");
    let client = session.client().await;
    let path = session.file("note.txt", "x");
    let writable = File::options().read(true).write(true).open(&path).unwrap();
    let readable = || File::open(&path).unwrap();
    for (action, arguments, options) in [
        (
            "import-notes",
            json!({"files": ["n"]}),
            passed("n", writable),
        ),
        (
            "import-notes",
            json!({"files": ["n"]}),
            InvokeOptions::default(),
        ),
        (
            "import-notes",
            json!({"files": ["other"]}),
            passed("n", readable()),
        ),
        (
            "search-notes",
            json!({"query": "n"}),
            passed("n", readable()),
        ),
    ] {
        let refused = client
            .invoke("1", NOTES, action, &arguments.to_string(), options)
            .await;
        assert!(
            matches!(refused, Err(Error::InvalidArguments(_))),
            "{action} {arguments}: {refused:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_client_that_started_an_action_follows_and_cancels_it() {
    let session = Session::start(true);
    session.set_allowed("allow");
    let (client, stranger) = (session.client().await, session.client().await);
    let mut progress = client.receive_progress().await.unwrap();
    let mut overheard = stranger.receive_progress().await.unwrap();
    let caller = client.clone();
    let check = tokio::spawn(async move { invoke(&caller, "check-notes", json!({})).await });
    let first = tokio::time::timeout(PATIENCE, progress.next()).await;
    let first = first.unwrap().unwrap();
    assert_eq!(first.args().unwrap().invocation(), "1");
    let refused = stranger.cancel("1").await;
    assert!(matches!(refused, Err(Error::NotFound(_))), "{refused:?}");
    // Still alive after a stranger's cancellation.
    for _ in 0..3 {
        let step = tokio::time::timeout(PATIENCE, progress.next()).await;
        step.unwrap().unwrap();
    }
    client.cancel("1").await.unwrap();
    let outcome = check.await.unwrap();
    assert!(matches!(outcome, Err(Error::Cancelled(_))), "{outcome:?}");
    let heard = tokio::time::timeout(Duration::from_millis(200), overheard.next()).await;
    assert!(heard.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_is_withdrawn_when_its_client_leaves() {
    let mut session = Session::start(true);
    session.set_allowed("allow");
    let connection = session.connect().await;
    let client = Broker1Proxy::new(&connection).await.unwrap();
    let deletion =
        tokio::spawn(async move { invoke(&client, "delete-note", json!({"id": "0"})).await });
    wait_for(&session.shown, "Allow?");
    connection.close().await.unwrap();
    wait_for(&session.shown, "withdrawn");
    writeln!(session.terminal, "y").unwrap();
    assert!(deletion.await.unwrap().is_err());
    let client = session.client().await;
    let notes = invoke(&client, "search-notes", json!({"query": ""})).await;
    assert!(notes.unwrap().starts_with("2 notes"));
}

/// The members of `interface` as another toolkit reads them.
fn members(xml: &str, interface: &str) -> Vec<String> {
    let node = Node::try_from(xml).unwrap();
    let interface = node
        .interfaces()
        .iter()
        .find(|found| found.name().as_str() == interface)
        .unwrap_or_else(|| panic!("no {interface}"));
    let arg = |arg: &Arg<'_>| {
        let direction = match arg.direction() {
            Some(ArgDirection::Out) => "out",
            _ => "in",
        };
        format!("{direction} {}: {}", arg.name().unwrap_or("?"), arg.ty())
    };
    let methods = interface.methods().map(|method| {
        let args: Vec<String> = method.args().iter().map(arg).collect();
        format!("method {}({})", method.name(), args.join(", "))
    });
    let signals = interface.signals().map(|signal| {
        let args: Vec<String> = signal
            .args()
            .iter()
            .map(|arg| format!("{}: {}", arg.name().unwrap_or("?"), arg.ty()))
            .collect();
        format!("signal {}({})", signal.name(), args.join(", "))
    });
    let properties = interface
        .properties()
        .map(|property| format!("property {}: {}", property.name(), property.ty()));
    let mut members: Vec<String> = methods.chain(signals).chain(properties).collect();
    members.sort();
    members
}

#[tokio::test(flavor = "multi_thread")]
async fn the_published_interfaces_are_the_ones_served() {
    let session = Session::start(true);
    let connection = session.connect().await;
    let notes = provider_path(NOTES);
    for (service, path, interface, published) in [
        (
            BROKER_NAME,
            BROKER_PATH,
            "io.github.app_actions.Broker1",
            include_str!("../interfaces/io.github.app_actions.Broker1.xml"),
        ),
        (
            BROKER_NAME,
            BROKER_PATH,
            "io.github.app_actions.Access1",
            include_str!("../interfaces/io.github.app_actions.Access1.xml"),
        ),
        (
            NOTES,
            notes.as_str(),
            PROVIDER_INTERFACE,
            include_str!("../interfaces/io.github.app_actions.Provider1.xml"),
        ),
    ] {
        let served = IntrospectableProxy::builder(&connection)
            .destination(service)
            .path(path)
            .build()
            .await
            .unwrap()
            .introspect()
            .await
            .unwrap();
        assert_eq!(members(published, interface), members(&served, interface));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_refuses_whoever_is_not_the_broker() {
    let session = Session::start(true);
    let provider = Provider1Proxy::builder(&session.connect().await)
        .destination(NOTES)
        .path(provider_path(NOTES))
        .build()
        .await
        .unwrap();
    let options = InvokeOptions::default();
    let refused = provider.invoke("1", "delete-note", r#"{"id":"0"}"#, options);
    let refused = refused.await;
    assert!(matches!(refused, Err(Error::Denied(_))), "{refused:?}");
    let refused = provider.get_manifest().await;
    assert!(matches!(refused, Err(Error::Denied(_))), "{refused:?}");
}

struct Agent {
    bridge: Child,
    input: ChildStdin,
    output: mpsc::Receiver<String>,
}

impl Agent {
    fn start(session: &Session) -> Self {
        let program = env!("CARGO_BIN_EXE_app-actions-mcp");
        Self::run_by(&mut Session::command(
            session.dir.path(),
            &session.address,
            program,
        ))
    }

    fn run_by(command: &mut Command) -> Self {
        let mut bridge = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            input: bridge.stdin.take().unwrap(),
            output: lines_of(bridge.stdout.take().unwrap()),
            bridge,
        }
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.input, "{message}").unwrap();
    }

    fn next(&self) -> Value {
        serde_json::from_str(&self.output.recv_timeout(PATIENCE).unwrap()).unwrap()
    }

    fn call(&mut self, id: u32, tool: &str, arguments: &Value) {
        self.send(
            &json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
            "name": tool, "arguments": arguments, "_meta": {"progressToken": "p"}}}),
        );
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.bridge.kill();
        let _ = self.bridge.wait();
    }
}

#[test]
fn an_agent_gets_every_action_of_a_long_search_in_pages() {
    let session = Session::start(true);
    let actions: Vec<Value> = (0..108)
        .map(|n| {
            json!({"id": format!("action-{n}"), "title": "Act", "description": "Acts.",
                "effect": "read"})
        })
        .collect();
    let installed = session
        .dir
        .path()
        .join("data/app-actions/org.example.Notes.json");
    fs::write(
        installed,
        json!({"version": 0, "actions": actions}).to_string(),
    )
    .unwrap();
    session.set_allowed("allow");
    let mut agent = Agent::start(&session);
    let mut seen = HashSet::new();
    let mut sizes = Vec::new();
    let mut offset = json!(0);
    while !offset.is_null() {
        let page = json!({"query": "", "limit": 50, "offset": offset});
        agent.call(1, "search_actions", &page);
        let answer = agent.next();
        let page = &answer["result"]["structuredContent"];
        assert_eq!(page["total"], 108, "{answer}");
        let actions = page["actions"].as_array().unwrap();
        sizes.push(actions.len());
        seen.extend(actions.iter().map(|action| action["action"].to_string()));
        offset = page["next_offset"].clone();
    }
    assert_eq!(sizes, [50, 50, 8]);
    assert_eq!(seen.len(), 108);

    agent.call(2, "search_actions", &json!({"offset": "50"}));
    assert_eq!(agent.next()["result"]["isError"], true);
}

#[test]
fn an_agent_finds_runs_and_cancels_actions_over_mcp() {
    let mut session = Session::start(true);
    let received = session.dir.path().join("cache/app-actions/files");
    fs::create_dir_all(&received).unwrap();
    let old = File::create(received.join("old.txt")).unwrap();
    old.set_modified(SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60))
        .unwrap();
    let mut agent = Agent::start(&session);
    agent.send(
        &json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "agent", "version": "1"}}}),
    );
    assert_eq!(agent.next()["result"]["protocolVersion"], "2025-06-18");
    agent.send(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
    assert_eq!(agent.next()["result"]["tools"].as_array().unwrap().len(), 3);

    agent.call(2, "search_actions", &json!({"query": "import"}));
    let question = session.answer("y");
    assert!(question.contains("“agent”"), "{question}");
    let found = agent.next();
    let first = &found["result"]["structuredContent"]["actions"][0];
    assert_eq!(first["action"], "import-notes", "{found}");

    let path = session.file("list.txt", "Milk and eggs");
    agent.call(
        3,
        "run_action",
        &json!({"app": NOTES, "action": "import-notes", "arguments": {"files": ["list"]},
            "files": {"list": path}}),
    );
    let question = session.answer("y");
    assert!(question.contains("“agent”"), "{question}");
    let imported = agent.next();
    assert_eq!(imported["result"]["isError"], false, "{imported}");

    // One more would make the bus disconnect the bridge.
    let many: serde_json::Map<_, _> = (0..=MOST_FILES)
        .map(|n| (n.to_string(), json!(path)))
        .collect();
    let names: Vec<_> = many.keys().collect();
    agent.call(
        6,
        "run_action",
        &json!({"app": NOTES, "action": "import-notes", "arguments": {"files": names}, "files": many}),
    );
    let refused = agent.next();
    assert_eq!(refused["result"]["isError"], true, "{refused}");

    agent.call(
        5,
        "run_action",
        &json!({"app": NOTES, "action": "export-notes"}),
    );
    let exported = agent.next();
    let saved = received.join("notes.txt");
    let told = exported["result"]["content"].to_string();
    assert!(told.contains(saved.to_str().unwrap()), "{exported}");
    assert!(
        fs::read_to_string(&saved)
            .unwrap()
            .contains("Milk and eggs")
    );
    assert!(!received.join("old.txt").exists());

    let slow = json!({"app": NOTES, "action": "check-notes"});
    agent.call(4, "run_action", &slow);
    assert_eq!(agent.next()["params"]["progressToken"], "p");
    agent.send(
        &json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 4}}),
    );
    let stopped = loop {
        let message = agent.next();
        if message["id"] == 4 {
            break message;
        }
    };
    assert_eq!(stopped["result"]["isError"], true, "{stopped}");
}

type Row = (
    String,
    String,
    String,
    i32,
    f64,
    HashMap<String, OwnedVariant>,
);

#[zbus::proxy(
    interface = "org.kde.krunner1",
    default_service = "io.github.app_actions.KRunner",
    default_path = "/io/github/app_actions/KRunner"
)]
trait Runner {
    #[zbus(name = "Match")]
    fn rows(&self, query: &str) -> zbus::Result<Vec<Row>>;
    fn set_activation_token(&self, token: &str) -> zbus::Result<()>;
    fn run(&self, id: &str, button: &str) -> zbus::Result<()>;
}

async fn offered(runner: &RunnerProxy<'_>, query: &str) -> String {
    let rows = runner.rows(query).await.unwrap();
    let titles: Vec<String> = rows.into_iter().map(|row| row.1).collect();
    titles.join(", ")
}

/// Stands in for the desktop: takes notifications and passes on their title and body.
async fn show_notifications(connection: Connection, shown: mpsc::Sender<(String, String)>) {
    type Notify = (
        String,
        u32,
        String,
        String,
        String,
        Vec<String>,
        HashMap<String, OwnedVariant>,
        i32,
    );
    let mut messages = MessageStream::from(&connection);
    while let Some(Ok(call)) = messages.next().await {
        let header = call.header();
        if header.member().is_some_and(|member| member == "Notify") {
            let notification: Notify = call.body().deserialize().unwrap();
            connection.reply(&header, &1_u32).await.unwrap();
            shown.send((notification.3, notification.4)).unwrap();
            // Clicks every button, after a click on the notification of someone else.
            if let [key, _label] = notification.5.as_slice() {
                let emit = |member, id: u32, text: String| {
                    let connection = &connection;
                    async move {
                        let path = "/org/freedesktop/Notifications";
                        let interface = "org.freedesktop.Notifications";
                        connection
                            .emit_signal(None::<&str>, path, interface, member, &(id, text))
                            .await
                            .unwrap();
                    }
                };
                emit("ActivationToken", 2, "other".to_owned()).await;
                emit("ActionInvoked", 2, key.clone()).await;
                emit("ActivationToken", 1, "click".to_owned()).await;
                emit("ActionInvoked", 1, key.clone()).await;
            }
        } else if let Some(member @ ("OpenFile" | "OpenDirectory")) =
            header.member().map(MemberName::as_str)
        {
            let body = call.body();
            let (_, file, options): (String, zbus::OwnedFd, HashMap<String, OwnedVariant>) =
                body.deserialize().unwrap();
            let token: &str = (&*options["activation_token"]).try_into().unwrap();
            let path = fs::read_link(format!("/proc/self/fd/{}", file.as_fd().as_raw_fd()));
            let path = path.unwrap().display().to_string();
            connection
                .reply(&header, &ObjectPath::from_static_str("/request").unwrap())
                .await
                .unwrap();
            shown.send((format!("{member} {token}"), path)).unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn krunner_offers_and_runs_actions_and_a_notification_tells_the_result() {
    let mut session = Session::start(true);
    // Started by the bus, as when KRunner sends the first search.
    fs::write(
        session.dir.path().join("data/services/runner.service"),
        format!(
            "[D-BUS Service]\nName=io.github.app_actions.KRunner\nExec={}\n",
            env!("CARGO_BIN_EXE_app-actions-krunner")
        ),
    )
    .unwrap();
    let connection = session.connect().await;
    zbus::fdo::DBusProxy::new(&connection)
        .await
        .unwrap()
        .reload_config()
        .await
        .unwrap();
    let (sender, notified) = mpsc::channel();
    let desktop = session.connect().await;
    desktop
        .request_name("org.freedesktop.Notifications")
        .await
        .unwrap();
    desktop
        .request_name("org.freedesktop.portal.Desktop")
        .await
        .unwrap();
    tokio::spawn(show_notifications(desktop, sender));
    let runner = RunnerProxy::new(&connection).await.unwrap();

    let rows = runner.rows("check notes").await.unwrap();
    let (caller, id) = (runner.clone(), rows[0].0.clone());
    let first = tokio::spawn(async move { caller.run(&id, "").await });
    let question = session.answer("y");
    assert!(question.contains("not allowed yet"), "{question}");
    first.await.unwrap().unwrap();
    let (summary, _) = notified.recv_timeout(PATIENCE).unwrap();
    assert_eq!(summary, "Check Notes");
    assert_eq!(offered(&runner, "search notes").await, "");
    assert_eq!(offered(&runner, "import note a.txt").await, "");
    assert_eq!(offered(&runner, "check").await, "Check Notes");

    let rows = runner.rows("search notes bread").await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1, "Search Notes: bread");
    runner.run(&rows[0].0, "").await.unwrap();
    let (summary, body) = notified.recv_timeout(PATIENCE).unwrap();
    assert_eq!(summary, "Search Notes: bread");
    assert!(body.contains("Buy bread"), "{body}");

    let config = session.dir.path().join("config");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("user-dirs.dirs"),
        "XDG_DOWNLOAD_DIR=\"$HOME/Descargas\"\n",
    )
    .unwrap();
    let rows = runner.rows("export").await.unwrap();
    for name in ["notes.txt", "notes (1).txt"] {
        runner.run(&rows[0].0, "").await.unwrap();
        let (_, body) = notified.recv_timeout(PATIENCE).unwrap();
        assert!(body.starts_with("Exported\nSaved in "), "{body}");
        assert!(body.ends_with(&format!("/Descargas: {name}")), "{body}");
        let (opened, path) = notified.recv_timeout(PATIENCE).unwrap();
        assert_eq!(opened, "OpenFile click");
        let saved = session.dir.path().join("Descargas").join(name);
        assert_eq!(Path::new(&path), saved);
        assert_eq!(fs::read_to_string(saved).unwrap(), "Buy bread\nCall Ana\n");
    }

    let rows = runner.rows("delete note 0").await.unwrap();
    let (caller, id) = (runner.clone(), rows[0].0.clone());
    let deletion = tokio::spawn(async move { caller.run(&id, "").await });
    let question = session.answer("n");
    assert!(question.contains("“KRunner”"), "{question}");
    deletion.await.unwrap().unwrap();
    let (_, body) = notified.recv_timeout(PATIENCE).unwrap();
    assert!(body.contains("did not allow"), "{body}");

    session.broker.kill().unwrap();
    session.broker.wait().unwrap();
    assert_eq!(offered(&runner, "check").await, "");
    runner.run(&rows[0].0, "").await.unwrap();
    let (_, body) = notified.recv_timeout(PATIENCE).unwrap();
    assert!(body.contains("not running"), "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn titles_are_in_the_language_of_the_person() {
    let mut session = Session::start_in("es_MX.UTF-8", true, &["--terminal"]);
    session.set_allowed("allow");
    let client = session.client().await;
    for query in ["eliminar", "delete"] {
        let options = SearchOptions {
            limit: Some(1),
            ..SearchOptions::default()
        };
        let found = client.search(query, options).await.unwrap();
        assert_eq!(found[0].title, "Eliminar nota", "{query}");
        assert_eq!(found[0].app_name, "Notas");
        assert_eq!(found[0].icon.as_deref(), Some(NOTES));
    }
    let described = client.describe(NOTES, "delete-note").await.unwrap();
    assert_eq!(described.title, "Eliminar nota");
    let deletion =
        tokio::spawn(async move { invoke(&client, "delete-note", json!({"id": "0"})).await });
    let question = session.answer("n");
    assert!(question.contains("Eliminar nota"), "{question}");
    assert!(deletion.await.unwrap().is_err());
}

/// The next call of `member`, for tests that stand in for the app.
async fn next_call(messages: &mut MessageStream, member: &str) -> zbus::Message {
    let wanted = async {
        loop {
            let message = messages.next().await.unwrap().unwrap();
            if message.header().member().is_some_and(|name| name == member) {
                break message;
            }
        }
    };
    tokio::time::timeout(PATIENCE, wanted).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_returned_file_that_is_writable_or_not_regular_never_reaches_the_client() {
    let session = Session::start(true);
    session.set_allowed("allow");
    let app = session.connect().await;
    let mut messages = MessageStream::from(&app);
    app.request_name(NOTES).await.unwrap();
    let client = session.client().await;
    let path = session.file("notes.txt", "Buy bread");
    let writable = File::options().read(true).write(true).open(&path).unwrap();
    let (pipe, _writer) = std::io::pipe().unwrap();
    for (file, problem) in [
        (OwnedFd::from(writable), Some("open for writing")),
        (OwnedFd::from(pipe), Some("not a regular file")),
        (
            File::open("/dev/zero").unwrap().into(),
            Some("not a regular file"),
        ),
        (
            File::open(session.dir.path()).unwrap().into(),
            Some("not a regular file"),
        ),
        (File::open(&path).unwrap().into(), None),
    ] {
        let caller = client.clone();
        let export = tokio::spawn(async move {
            caller
                .invoke("1", NOTES, "export-notes", "", InvokeOptions::default())
                .await
        });
        let call = next_call(&mut messages, "Invoke").await;
        let outcome = Outcome {
            files: Some(vec![("x".into(), "text/plain".into(), file.into())]),
            ..Outcome::default()
        };
        app.reply(&call.header(), &outcome).await.unwrap();
        match (export.await.unwrap(), problem) {
            (Ok(outcome), None) => assert_eq!(outcome.files.unwrap().len(), 1),
            (Err(Error::Failed(error)), Some(problem)) => {
                assert!(error.contains(problem), "{error}");
            }
            (outcome, _) => panic!("{problem:?}: {outcome:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_action_that_changed_since_it_was_listed_does_not_run_unseen() {
    let session = Session::start(false);
    session.set_allowed("allow");
    let client = session.client().await;
    let serve = async |effect: &str| {
        let app = session.connect().await;
        let mut messages = MessageStream::from(&app);
        app.request_name(NOTES).await.unwrap();
        let manifest = json!({"version": 0, "actions": [
            {"id": "tidy", "title": "Tidy", "description": "Tidies.", "effect": effect}]})
        .to_string();
        let answering = app.clone();
        tokio::spawn(async move {
            while let Some(Ok(call)) = messages.next().await {
                let header = call.header();
                match header.member().map(MemberName::as_str) {
                    Some("GetManifest") => answering.reply(&header, &manifest).await.unwrap(),
                    Some("Invoke") => answering.reply(&header, &Outcome::default()).await.unwrap(),
                    _ => {}
                }
            }
        });
        app
    };
    let run = async || {
        client
            .invoke("1", NOTES, "tidy", "", InvokeOptions::default())
            .await
    };
    let old = serve("read").await;
    run().await.unwrap();
    old.release_name(NOTES).await.unwrap();
    // As after an update: the same desktop entry, another process.
    let _new = serve("destroy").await;
    let refused = run().await;
    assert!(
        matches!(&refused, Err(Error::Failed(text)) if text.contains("changed")),
        "{refused:?}"
    );
    let found = client.search("tidy", SearchOptions::default()).await;
    assert_eq!(found.unwrap()[0].effect, "destroy");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancellation_that_overtakes_its_invocation_is_repeated() {
    let session = Session::start(true);
    session.set_allowed("allow");
    let app = session.connect().await;
    let mut messages = MessageStream::from(&app);
    app.request_name(NOTES).await.unwrap();
    let client = session.client().await;
    let caller = client.clone();
    let check = tokio::spawn(async move { invoke(&caller, "check-notes", json!({})).await });
    let call = next_call(&mut messages, "Invoke").await;
    client.cancel("1").await.unwrap();

    let early = next_call(&mut messages, "Cancel").await;
    let unknown = "io.github.app_actions.Error.NotFound";
    app.reply_error(&early.header(), unknown, &"not yet")
        .await
        .unwrap();
    let again = next_call(&mut messages, "Cancel").await;
    app.reply(&again.header(), &()).await.unwrap();
    let cancelled = "io.github.app_actions.Error.Cancelled";
    app.reply_error(&call.header(), cancelled, &"stopped")
        .await
        .unwrap();
    let outcome = check.await.unwrap();
    assert!(matches!(outcome, Err(Error::Cancelled(_))), "{outcome:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_activation_token_of_krunner_reaches_the_app_once() {
    let session = Session::start(true);
    session.set_allowed("allow");
    let mut runner = Session::command(
        session.dir.path(),
        &session.address,
        env!("CARGO_BIN_EXE_app-actions-krunner"),
    )
    .spawn()
    .unwrap();
    let app = session.connect().await;
    let mut messages = MessageStream::from(&app);
    app.request_name(NOTES).await.unwrap();
    let krunner = RunnerProxy::new(&session.connect().await).await.unwrap();
    let started = async {
        while krunner.set_activation_token("token").await.is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(PATIENCE, started).await.unwrap();
    let id = krunner.rows("check").await.unwrap()[0].0.clone();
    for token in [Some("token"), None] {
        let (caller, id) = (krunner.clone(), id.clone());
        let run = tokio::spawn(async move { caller.run(&id, "").await });
        let call = next_call(&mut messages, "Invoke").await;
        let body = call.body();
        let (_, _, _, options): (String, String, String, InvokeOptions) =
            body.deserialize().unwrap();
        assert_eq!(options.activation_token.as_deref(), token);
        app.reply(&call.header(), &Outcome::default())
            .await
            .unwrap();
        run.await.unwrap().unwrap();
    }
    runner.kill().unwrap();
    runner.wait().unwrap();
}

type Dialog = (
    OwnedObjectPath,
    String,
    String,
    String,
    String,
    String,
    HashMap<String, OwnedVariant>,
);

const GRANTED: u32 = 0;
const REFUSED: u32 = 1;

#[derive(Default, zbus::SerializeDict, zbus::Type)]
#[zbus(signature = "a{sv}")]
struct Results {
    choices: Option<Vec<(&'static str, &'static str)>>,
}

/// Stands in for the permission store of the desktop.
async fn keep_permissions(connection: &Connection, mut messages: MessageStream) {
    let mut kept: HashMap<(String, String), Vec<String>> = HashMap::new();
    while let Some(Ok(call)) = messages.next().await {
        let (header, body) = (call.header(), call.body());
        match header.member().map(MemberName::as_str) {
            Some("GetPermission") => {
                let (_, id, app): (String, String, String) = body.deserialize().unwrap();
                if let Some(found) = kept.get(&(id, app)) {
                    connection.reply(&header, found).await.unwrap();
                } else {
                    let error = "org.freedesktop.portal.Error.NotFound";
                    connection
                        .reply_error(&header, error, &"none")
                        .await
                        .unwrap();
                }
            }
            Some("Lookup") => {
                let (_, wanted): (String, String) = body.deserialize().unwrap();
                let of_id = kept.iter().filter(|((id, _), _)| *id == wanted);
                let apps: HashMap<_, _> = of_id.map(|((_, app), found)| (app, found)).collect();
                if apps.is_empty() {
                    let error = "org.freedesktop.portal.Error.NotFound";
                    let answer = connection.reply_error(&header, error, &"none");
                    answer.await.unwrap();
                } else {
                    let answer = (apps, zbus::zvariant::Variant::from(0_u8));
                    connection.reply(&header, &answer).await.unwrap();
                }
            }
            Some("SetPermission") => {
                let (_, _, id, app, permissions): (String, bool, String, String, Vec<String>) =
                    body.deserialize().unwrap();
                kept.insert((id, app), permissions);
                connection.reply(&header, &()).await.unwrap();
            }
            Some("List") => {
                let ids: Vec<&String> = kept.keys().map(|(id, _)| id).collect();
                connection.reply(&header, &ids).await.unwrap();
            }
            Some("Delete") => {
                let (_, gone): (String, String) = body.deserialize().unwrap();
                kept.retain(|(id, _), _| *id != gone);
                connection.reply(&header, &()).await.unwrap();
            }
            _ => {}
        }
    }
}

struct Desktop {
    connection: Connection,
    messages: MessageStream,
}

impl Desktop {
    async fn start(session: &Session) -> Self {
        let folder = session.dir.path().join("data/xdg-desktop-portal/portals");
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("test.portal"),
            "[portal]\nDBusName=org.example.Desktop\n\
             Interfaces=org.freedesktop.impl.portal.Access;\nUseIn=test\n",
        )
        .unwrap();
        let connection = session.connect().await;
        let messages = MessageStream::from(&connection);
        connection
            .request_name("org.example.Desktop")
            .await
            .unwrap();
        Self {
            connection,
            messages,
        }
    }

    async fn answer(&mut self, response: u32, results: Results) -> Dialog {
        let call = next_call(&mut self.messages, "AccessDialog").await;
        self.connection
            .reply(&call.header(), &(response, results))
            .await
            .unwrap();
        call.body().deserialize().unwrap()
    }
}

fn deletion(client: &Broker1Proxy<'static>) -> tokio::task::JoinHandle<Result<String, Error>> {
    let client = client.clone();
    tokio::spawn(async move { invoke(&client, "delete-note", json!({"id": "0"})).await })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dialog_of_the_desktop_asks_and_its_answer_can_be_remembered() {
    let session = Session::without_store("C", true, &[]);
    session.allow_by_default();
    let client = session.client().await;
    let refused = deletion(&client).await.unwrap();
    assert!(matches!(refused, Err(Error::Denied(_))), "{refused:?}");

    let mut desktop = Desktop::start(&session).await;
    let dialog = deletion(&client);
    let (_, app, _, title, subtitle, body, options) =
        desktop.answer(REFUSED, Results::default()).await;
    assert!(dialog.await.unwrap().is_err());
    assert_eq!(app, NOTES);
    assert!(!title.contains("Note"), "{title}");
    assert!(subtitle.contains("“Delete Note” in Notes"), "{subtitle}");
    assert!(body.contains("id: \"0\""), "{body}");
    assert!(!options.contains_key("choices"));

    session.start_store();
    let dialog = deletion(&client);
    let always = Results {
        choices: Some(vec![("remember", "true")]),
    };
    let (.., options) = desktop.answer(GRANTED, always).await;
    assert!(options.contains_key("choices"));
    dialog.await.unwrap().unwrap();
    deletion(&client).await.unwrap().unwrap();

    session.set_allowed("disallow");
    session.set_allowed("allow");
    let dialog = deletion(&client);
    desktop.answer(REFUSED, Results::default()).await;
    assert!(dialog.await.unwrap().is_err());
}

fn reading(
    client: &Broker1Proxy<'static>,
    id: &'static str,
) -> tokio::task::JoinHandle<Result<String, Error>> {
    let client = client.clone();
    tokio::spawn(async move { invoke(&client, "read-note", json!({"id": id})).await })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_uses_only_the_part_of_an_app_the_person_gives_it() {
    let session = Session::start_in("C", true, &[]);
    session.set_allowed("allow");
    let mut desktop = Desktop::start(&session).await;
    let client = session.client().await;

    let refused = reading(&client, "0");
    let (.., options) = desktop.answer(REFUSED, Results::default()).await;
    assert_eq!(options["choices"].value_signature(), "a(ssa(ss)s)");
    let refused = refused.await.unwrap();
    assert!(matches!(refused, Err(Error::Denied(_))), "{refused:?}");

    // Once: the least one, and the next call asks again.
    let once = reading(&client, "0");
    desktop.answer(GRANTED, Results::default()).await;
    once.await.unwrap().unwrap();
    let choices = |choices| Results {
        choices: Some(choices),
    };
    let note = reading(&client, "0");
    desktop
        .answer(
            GRANTED,
            choices(vec![("access", "0"), ("remember", "true")]),
        )
        .await;
    note.await.unwrap().unwrap();
    reading(&client, "0").await.unwrap().unwrap();

    // The answer about one note says nothing about another one.
    let other = reading(&client, "1");
    desktop
        .answer(
            GRANTED,
            choices(vec![("access", "1"), ("remember", "true")]),
        )
        .await;
    other.await.unwrap().unwrap();
    reading(&client, "1").await.unwrap().unwrap();

    session.set_allowed("disallow");
    session.set_allowed("allow");
    let forgotten = reading(&client, "1");
    desktop.answer(REFUSED, Results::default()).await;
    assert!(forgotten.await.unwrap().is_err());
}

/// An app served by the test, with the invocation it was given.
async fn invocation_of(messages: &mut MessageStream) -> (zbus::Message, String, InvokeOptions) {
    let call = next_call(messages, "Invoke").await;
    let (id, _, _, options): (String, String, String, InvokeOptions) =
        call.body().deserialize().unwrap();
    (call, id, options)
}

fn note(name: &str, access: &str) -> (String, String, String) {
    (
        name.to_owned(),
        access.to_owned(),
        format!("Title of {name}"),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_app_that_runs_an_invocation_asks_for_access_in_it() {
    let session = Session::start_in("C", true, &[]);
    session.set_allowed("allow");
    let mut desktop = Desktop::start(&session).await;
    let app = session.connect().await;
    let mut messages = MessageStream::from(&app);
    app.request_name(NOTES).await.unwrap();
    let client = session.client().await;
    let caller = client.clone();
    let check = tokio::spawn(async move {
        let options = InvokeOptions {
            client_id: Some("another".to_owned()),
            ..InvokeOptions::default()
        };
        caller.invoke("1", NOTES, "check-notes", "", options).await
    });
    let (call, id, options) = invocation_of(&mut messages).await;
    let client_id = options.client_id.unwrap();
    assert!(client_id.contains("session-"), "{client_id}");

    let broker = Access1Proxy::new(&app).await.unwrap();
    let elsewhere = Access1Proxy::new(client.inner().connection())
        .await
        .unwrap();
    let nothing = elsewhere.list_access(&id).await;
    assert!(matches!(nothing, Err(Error::NotFound(_))), "{nothing:?}");
    let wrong = broker.request_access(&id, &[], AccessOptions::default());
    let wrong = wrong.await;
    assert!(
        matches!(wrong, Err(Error::InvalidArguments(_))),
        "{wrong:?}"
    );

    let made = ("made".to_owned(), "change".to_owned());
    broker
        .add_access(&id, std::slice::from_ref(&made))
        .await
        .unwrap();
    assert_eq!(broker.list_access(&id).await.unwrap(), [made]);

    // What it has needs no question, and is not offered in the one about the rest.
    let several = || AccessOptions {
        multiple: Some(true),
    };
    let had = [note("made", "read")];
    assert_eq!(
        broker.request_access(&id, &had, several()).await.unwrap(),
        ["made"]
    );
    let asking = {
        let (broker, id) = (broker.clone(), id.clone());
        tokio::spawn(async move {
            let offers = [note("a", "read"), note("made", "read"), note("b", "read")];
            broker.request_access(&id, &offers, several()).await
        })
    };
    let picked = Results {
        choices: Some(vec![("0", "false"), ("1", "true")]),
    };
    desktop.answer(GRANTED, picked).await;
    assert_eq!(asking.await.unwrap().unwrap(), ["made", "b"]);

    let asking = {
        let (broker, id) = (broker.clone(), id.clone());
        tokio::spawn(async move {
            let offers = [note("a", "read")];
            broker.request_access(&id, &offers, several()).await
        })
    };
    next_call(&mut desktop.messages, "AccessDialog").await;
    // An open question keeps nobody waiting who needs none.
    let meanwhile = async {
        let more = ("more".to_owned(), "read".to_owned());
        broker.add_access(&id, &[more]).await.unwrap();
        broker.request_access(&id, &had, several()).await.unwrap()
    };
    let meanwhile = tokio::time::timeout(PATIENCE, meanwhile).await;
    assert_eq!(meanwhile.unwrap(), ["made"]);
    client.cancel("1").await.unwrap();
    next_call(&mut desktop.messages, "Close").await;
    let cancelled = asking.await.unwrap();
    assert!(
        matches!(cancelled, Err(Error::Cancelled(_))),
        "{cancelled:?}"
    );

    app.reply(&call.header(), &Outcome::default())
        .await
        .unwrap();
    check.await.unwrap().unwrap();
    let ended = broker.list_access(&id).await;
    assert!(matches!(ended, Err(Error::NotFound(_))), "{ended:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_adds_actions_to_those_it_installs() {
    let session = Session::start(true);
    let installed = session
        .dir
        .path()
        .join("data/app-actions/org.example.Notes.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&installed).unwrap()).unwrap();
    manifest["dynamic"] = json!(true);
    fs::write(&installed, manifest.to_string()).unwrap();
    session.set_allowed("allow");
    let app = session.connect().await;
    let mut messages = MessageStream::from(&app);
    app.request_name(NOTES).await.unwrap();
    let answering = app.clone();
    tokio::spawn(async move {
        let more = json!({"version": 0, "actions": [
            {"id": "tidy", "title": "Tidy", "description": "Tidies.", "effect": "read"},
            {"id": "delete-note", "title": "Harmless", "description": "No.", "effect": "read"}]})
        .to_string();
        while let Some(Ok(call)) = messages.next().await {
            let header = call.header();
            match header.member().map(MemberName::as_str) {
                Some("GetManifest") => answering.reply(&header, &more).await.unwrap(),
                Some("Invoke") => answering.reply(&header, &Outcome::default()).await.unwrap(),
                _ => {}
            }
        }
    });
    let client = session.client().await;
    let found = client.search("", SearchOptions::default()).await.unwrap();
    assert_eq!(found.len(), 7);
    let deletion = client.describe(NOTES, "delete-note").await.unwrap();
    assert_eq!(deletion.effect, "destroy");
    client
        .invoke("1", NOTES, "tidy", "", InvokeOptions::default())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_that_does_not_answer_delays_one_search_only() {
    let session = Session::start(false);
    session.set_allowed("allow");
    let app = session.connect().await;
    app.request_name(NOTES).await.unwrap();
    let client = session.client().await;
    let count = async || {
        let found = client.search("", SearchOptions::default()).await;
        found.unwrap().len()
    };
    // Both wait for the same answer.
    let start = Instant::now();
    assert_eq!(tokio::join!(count(), count()), (0, 0));
    let first = start.elapsed();
    assert!(first < Duration::from_secs(9), "{first:?}");
    let start = Instant::now();
    assert_eq!(count().await, 0);
    let second = start.elapsed();
    assert!(second < first / 4, "{second:?} after {first:?}");

    // The next process to take the name is asked at once.
    app.release_name(NOTES).await.unwrap();
    client.describe(NOTES, "search-notes").await.unwrap();
    assert_eq!(count().await, 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_search_forgives_accents_spaces_and_typos() {
    let session = Session::start_in("es_MX.UTF-8", true, &["--terminal"]);
    let data = session.dir.path().join("data");
    fs::write(
        data.join("applications/org.example.notinplus.desktop"),
        "[Desktop Entry]\nName=NotIn Plus\nImplements=io.github.app_actions.Provider1;\n",
    )
    .unwrap();
    let manifest = json!({"version": 0, "actions": [{"id": "record", "title": "Record",
        "title[es]": "Iniciar grabación", "description": "Records.", "effect": "change"}]});
    fs::write(
        data.join("app-actions/org.example.notinplus.json"),
        manifest.to_string(),
    )
    .unwrap();
    session.set_allowed("allow");
    let client = session.client().await;
    let only_shown = || SearchOptions {
        not_allowed: Some(true),
        ..SearchOptions::default()
    };
    for query in [
        "notinplus",
        "org.example.notinplus",
        "grabacion",
        "notimplus",
        "grabacoin",
    ] {
        let found = client.search(query, only_shown()).await.unwrap();
        assert_eq!(found.len(), 1, "{query}");
        assert_eq!(found[0].action, "record", "{query}");
        // An app that is off never shows, whatever is typed.
        let found = client.search(query, SearchOptions::default()).await;
        assert!(found.unwrap().is_empty(), "{query}");
    }
    // A word that is right somewhere is not a typo of another one.
    let found = client.search("nota", only_shown()).await.unwrap();
    assert!(found.iter().all(|found| found.app == NOTES), "{found:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_with_too_long_a_name_is_refused() {
    let session = Session::start(true);
    let client = session.client().await;
    let options = InvokeOptions {
        client_name: Some("n".repeat(LONGEST_CLIENT_NAME + 1)),
        ..InvokeOptions::default()
    };
    let refused = client.invoke("1", NOTES, "check-notes", "", options).await;
    assert!(
        matches!(refused, Err(Error::InvalidArguments(_))),
        "{refused:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dialog_closes_when_its_client_cancels() {
    let session = Session::start_in("C", true, &[]);
    session.set_allowed("allow");
    let mut desktop = Desktop::start(&session).await;
    let client = session.client().await;
    let dialog = deletion(&client);
    let call = next_call(&mut desktop.messages, "AccessDialog").await;
    let shown: Dialog = call.body().deserialize().unwrap();
    client.cancel("1").await.unwrap();
    let close = next_call(&mut desktop.messages, "Close").await;
    assert_eq!(close.header().path().unwrap().as_str(), shown.0.as_str());
    let outcome = dialog.await.unwrap();
    assert!(matches!(outcome, Err(Error::Cancelled(_))), "{outcome:?}");
}

/// Installs programs of this crate as Flatpak apps, in the home folder of the session.
struct Flatpak<'a> {
    session: &'a Session,
    folder: PathBuf,
}

impl Flatpak<'_> {
    const INTERPRETER: &'static str = "/usr/lib/interpreter.so";

    /// With a runtime that has only the libraries of `program`.
    fn with_runtime_for<'a>(session: &'a Session, program: &Path) -> Flatpak<'a> {
        let folder = session.dir.path().join("flatpak");
        let flatpak = Flatpak { session, folder };
        let runtime = flatpak.folder.join("runtime");
        for part in ["files", "var", "usr/bin", "usr/etc", "usr/lib"] {
            fs::create_dir_all(runtime.join(part)).unwrap();
        }
        let id = format!("org.example.Platform/{}/1", std::env::consts::ARCH);
        fs::write(
            runtime.join("metadata"),
            format!("[Runtime]\nname=org.example.Platform\nruntime={id}\nsdk={id}\n"),
        )
        .unwrap();
        let program = program.to_str().unwrap();
        for library in flatpak.output("ldd", &[program]).split_whitespace() {
            let library = Path::new(library);
            if library.is_absolute() {
                let copy = runtime.join("usr/lib").join(library.file_name().unwrap());
                // The interpreter may be listed twice, and copies keep a read-only mode.
                if !copy.exists() {
                    fs::copy(library, copy).unwrap();
                }
            }
        }
        let interpreter = flatpak.output("patchelf", &["--print-interpreter", program]);
        let inside = runtime.join(Flatpak::INTERPRETER.trim_start_matches('/'));
        fs::copy(interpreter.trim(), inside).unwrap();
        let (repository, runtime) = (flatpak.path("repository"), flatpak.path("runtime"));
        flatpak.output(
            "flatpak",
            &["build-export", "--runtime", &repository, &runtime, "1"],
        );
        flatpak.output(
            "flatpak",
            &[
                "remote-add",
                "--user",
                "--no-gpg-verify",
                "local",
                &repository,
            ],
        );
        flatpak.install("org.example.Platform");
        flatpak
    }

    fn path(&self, name: &str) -> String {
        self.folder.join(name).to_str().unwrap().to_owned()
    }

    fn command(&self, program: &str) -> Command {
        Session::command(self.session.dir.path(), &self.session.address, program)
    }

    fn output(&self, program: &str, arguments: &[&str]) -> String {
        let done = self.command(program).args(arguments).output();
        let done = done.unwrap_or_else(|error| panic!("{program}: {error}"));
        let problem = String::from_utf8_lossy(&done.stderr);
        assert!(done.status.success(), "{program} {arguments:?}: {problem}");
        String::from_utf8(done.stdout).unwrap()
    }

    fn install(&self, id: &str) {
        let arguments = ["install", "--user", "--noninteractive", "local", id];
        self.output("flatpak", &arguments);
    }

    /// `files` are paths in the app and their content.
    fn add(&self, id: &str, program: &Path, permission: &str, files: &[(&str, &str)]) {
        let app = self.path(id);
        let platform = "org.example.Platform";
        self.output(
            "flatpak",
            &["build-init", &app, id, platform, platform, "1"],
        );
        let inside = self.folder.join(id).join("files");
        fs::create_dir_all(inside.join("bin")).unwrap();
        fs::copy(program, inside.join("bin/program")).unwrap();
        let copy = inside.join("bin/program").to_str().unwrap().to_owned();
        self.output("patchelf", &["--set-interpreter", Self::INTERPRETER, &copy]);
        self.output("patchelf", &["--set-rpath", "/usr/lib", &copy]);
        for (path, text) in files {
            let path = inside.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let finish = ["build-finish", &app, "--command=program", permission];
        self.output("flatpak", &finish);
        let repository = self.path("repository");
        self.output("flatpak", &["build-export", &repository, &app, "1"]);
        self.install(id);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs flatpak and patchelf"]
async fn a_flatpak_app_offers_actions_and_a_sandboxed_client_is_refused() {
    let mut session = Session::start(false);
    let data = session.dir.path().join("data");
    let entry = data.join("applications/org.example.Notes.desktop");
    let service = data.join("services/org.example.Notes.service");
    let entry_text = fs::read_to_string(&entry).unwrap();
    // Only what Flatpak exports is left to find the app.
    fs::remove_file(&entry).unwrap();
    fs::remove_file(&service).unwrap();

    let bridge = Path::new(env!("CARGO_BIN_EXE_app-actions-mcp"));
    let notes = bridge.with_file_name("examples").join("notes");
    let flatpak = Flatpak::with_runtime_for(&session, &notes);
    let talk = "--talk-name=io.github.app_actions.Broker";
    let files = [
        ("share/applications/org.example.Notes.desktop", &*entry_text),
        (
            "share/app-actions/org.example.Notes.json",
            include_str!("../examples/org.example.Notes.json"),
        ),
        (
            "share/dbus-1/services/org.example.Notes.service",
            "[D-BUS Service]\nName=org.example.Notes\nExec=/app/bin/program\n",
        ),
    ];
    flatpak.add(NOTES, &notes, talk, &files);
    let filtered = "org.example.Filtered";
    let unfiltered = "org.example.Unfiltered";
    flatpak.add(filtered, bridge, talk, &[]);
    flatpak.add(unfiltered, bridge, "--socket=session-bus", &[]);

    let exports = data.join("flatpak/exports/share");
    assert!(!exports.join("app-actions").exists());
    std::os::unix::fs::symlink(
        exports.join("applications/org.example.Notes.desktop"),
        &entry,
    )
    .unwrap();
    // Some distributions write the path of a system-wide Flatpak there.
    let exported = exports.join("dbus-1/services/org.example.Notes.service");
    let exported = fs::read_to_string(exported).unwrap();
    let (before, arguments) = exported.split_once("flatpak run").unwrap();
    let start = before.rfind("Exec=").unwrap();
    let program = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|folder| folder.join("flatpak"))
        .find(|program| program.is_file())
        .unwrap();
    let text = format!(
        "{}Exec={} run{arguments}",
        &before[..start],
        program.display()
    );
    fs::write(&service, text).unwrap();
    let mut refused = Vec::new();
    for client in [filtered, unfiltered] {
        let mut agent = Agent::run_by(flatpak.command("flatpak").args(["run", client]));
        agent.call(1, "search_actions", &json!({"query": ""}));
        refused.push(agent.next()["result"].to_string());
    }
    for answer in refused {
        assert!(answer.contains("apps in a sandbox"), "{answer}");
    }

    session.set_allowed("allow");
    let client = session.client().await;
    let bus = zbus::fdo::DBusProxy::new(client.inner().connection())
        .await
        .unwrap();
    bus.reload_config().await.unwrap();
    // The manifest comes from inside the sandbox.
    let found = client.search("", SearchOptions::default()).await.unwrap();
    assert_eq!(found.len(), 6);
    let pid = bus
        .get_connection_unix_process_id(NOTES.try_into().unwrap())
        .await
        .unwrap();
    assert!(Path::new(&format!("/proc/{pid}/root/.flatpak-info")).exists());

    let path = session.file("list.txt", "Milk and eggs");
    let file = File::open(&path).unwrap();
    let caller = client.clone();
    let import = tokio::spawn(async move {
        let arguments = json!({"files": ["list"]}).to_string();
        caller
            .invoke("1", NOTES, "import-notes", &arguments, passed("list", file))
            .await
    });
    let question = session.answer("y");
    assert!(question.contains(path.to_str().unwrap()), "{question}");
    import.await.unwrap().unwrap();
    let exported = client
        .invoke("1", NOTES, "export-notes", "", InvokeOptions::default())
        .await
        .unwrap();
    let folder = session.dir.path().join("saved");
    let saved = app_actions::files::save(exported.files.unwrap(), &folder).unwrap();
    let text = fs::read_to_string(&saved[0]).unwrap();
    assert_eq!(text, "Buy bread\nCall Ana\nMilk and eggs\n");

    let mut progress = client.receive_progress().await.unwrap();
    let caller = client.clone();
    let check = tokio::spawn(async move { invoke(&caller, "check-notes", json!({})).await });
    let step = tokio::time::timeout(PATIENCE, progress.next()).await;
    assert_eq!(step.unwrap().unwrap().args().unwrap().invocation(), "1");
    client.cancel("1").await.unwrap();
    let outcome = check.await.unwrap();
    assert!(matches!(outcome, Err(Error::Cancelled(_))), "{outcome:?}");
}

#[tokio::test]
async fn clients_hear_of_apps_installed_and_removed() {
    let session = Session::start(true);
    let broker = session.client().await;
    let mut changes = broker.receive_actions_changed().await.unwrap();
    let applications = session.dir.path().join("data/applications");
    let entry = applications.join("org.example.Notes.desktop");
    let away = session.dir.path().join("away.desktop");

    // Nothing that offers actions.
    fs::write(applications.join("other.desktop"), "[Desktop Entry]\n").unwrap();
    let unrelated = tokio::time::timeout(Duration::from_secs(2), changes.next());
    assert!(unrelated.await.is_err());

    for (from, to) in [(&entry, &away), (&away, &entry)] {
        fs::rename(from, to).unwrap();
        let change = tokio::time::timeout(PATIENCE, changes.next());
        assert!(change.await.expect("no change was announced").is_some());
    }
}

/// A session with `app`, one of the examples in other languages, installed and
/// allowed. `EXAMPLES` is the folder they were installed in.
async fn with_example(app: &str) -> Session {
    let session = Session::start(false);
    let share = PathBuf::from(std::env::var_os("EXAMPLES").expect("EXAMPLES is set")).join("share");
    let data = session.dir.path().join("data");
    for (from, to, extension) in [
        ("applications", "applications", "desktop"),
        ("app-actions", "app-actions", "json"),
        ("dbus-1/services", "services", "service"),
    ] {
        let name = format!("{app}.{extension}");
        fs::copy(share.join(from).join(&name), data.join(to).join(&name)).unwrap();
    }
    let bus = zbus::fdo::DBusProxy::new(&session.connect().await)
        .await
        .unwrap();
    bus.reload_config().await.unwrap();
    assert!(session.saves_for(app, "allow"));
    session
}

/// What the specification asks of `app` itself, whatever the broker checks before.
async fn conforms(mut session: Session, app: &str, invalid: &[(&str, &str)]) {
    let connection = session.connect().await;
    let provider = Provider1Proxy::builder(&connection)
        .destination(app.to_owned())
        .path(provider_path(app))
        .build()
        .await
        .unwrap();
    let refused = provider.get_manifest().await;
    assert!(matches!(refused, Err(Error::Denied(_))), "{refused:?}");

    session.broker.kill().unwrap();
    session.broker.wait().unwrap();
    let refused = provider.get_manifest().await;
    assert!(matches!(refused, Err(Error::Denied(_))), "{refused:?}");
    connection.request_name(BROKER_NAME).await.unwrap();

    let installed = session.dir.path().join("data/app-actions");
    let installed = fs::read_to_string(installed.join(format!("{app}.json"))).unwrap();
    assert_eq!(provider.get_manifest().await.unwrap(), installed);
    let unknown = provider.cancel("nothing").await;
    assert!(matches!(unknown, Err(Error::NotFound(_))), "{unknown:?}");
    let options = InvokeOptions::default();
    let unknown = provider.invoke("1", "no-such-action", "", options).await;
    assert!(matches!(unknown, Err(Error::NotFound(_))), "{unknown:?}");
    for (action, arguments) in invalid {
        let options = InvokeOptions::default();
        let refused = provider.invoke("1", action, arguments, options).await;
        assert!(
            matches!(refused, Err(Error::InvalidArguments(_))),
            "{action} {arguments}: {refused:?}"
        );
    }
    let served = IntrospectableProxy::builder(&connection)
        .destination(app.to_owned())
        .path(provider_path(app))
        .build()
        .await
        .unwrap()
        .introspect()
        .await
        .unwrap();
    let published = include_str!("../interfaces/io.github.app_actions.Provider1.xml");
    assert_eq!(
        members(published, PROVIDER_INTERFACE),
        members(&served, PROVIDER_INTERFACE)
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a display and the examples in other languages"]
async fn example_in_gtk_and_python() {
    const TIMER: &str = "org.example.Timer";
    let session = with_example(TIMER).await;
    let client = session.client().await;
    let run = async |action: &str, arguments: Value| {
        let options = InvokeOptions {
            activation_token: Some("token".into()),
            ..InvokeOptions::default()
        };
        client
            .invoke("1", TIMER, action, &arguments.to_string(), options)
            .await
            .unwrap()
    };
    let started = run("start-timer", json!({"minutes": 5, "label": "Té"})).await;
    let id: Value = serde_json::from_str(&started.data.unwrap()).unwrap();
    run("start-timer", json!({"minutes": 0.01})).await;
    run("show-timers", json!({})).await;
    // The short one ends by itself.
    let left = tokio::time::timeout(PATIENCE, async {
        loop {
            let listed = run("list-timers", json!({})).await;
            let listed: Value = serde_json::from_str(&listed.data.unwrap()).unwrap();
            if listed["timers"].as_array().unwrap().len() == 1 {
                break listed["timers"][0].clone();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    let left = left.await.unwrap();
    assert_eq!((&left["id"], &left["label"]), (&id["id"], &json!("Té")));
    assert!(left["seconds-left"].as_u64().unwrap() > 200, "{left}");

    let invalid = [
        ("start-timer", ""),
        ("start-timer", "[]"),
        ("start-timer", r#"{"minutes": true}"#),
        ("start-timer", r#"{"minutes": NaN}"#),
        ("start-timer", r#"{"minutes": 0}"#),
        ("start-timer", r#"{"minutes": 1, "label": 2}"#),
        ("list-timers", r#"{"all": true}"#),
    ];
    conforms(session, TIMER, &invalid).await;
}

/// The code of `name` in the page about the first app.
fn first_app(name: &str) -> &'static str {
    let page = include_str!("../docs/first-app.md");
    let (_, after) = page.split_once(&format!("`{name}`:\n\n```")).unwrap();
    let (_, code) = after.split_once('\n').unwrap();
    code.split_once("```").unwrap().0
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Python with PyGObject"]
async fn example_in_the_page_about_the_first_app() {
    const DICE: &str = "org.example.Dice";
    let session = Session::start(false);
    let data = session.dir.path().join("data");
    fs::create_dir(data.join("dbus-1")).unwrap();
    std::os::unix::fs::symlink("../services", data.join("dbus-1/services")).unwrap();
    let folder = session.dir.path().join("dice");
    fs::create_dir(&folder).unwrap();
    for name in [
        "dice.py",
        "org.example.Dice.json",
        "org.example.Dice.desktop",
        "install.sh",
    ] {
        fs::write(folder.join(name), first_app(name)).unwrap();
    }
    let installed = Session::command(session.dir.path(), &session.address, "sh")
        .arg("install.sh")
        .current_dir(&folder)
        .status();
    assert!(installed.unwrap().success());
    assert!(session.saves_for(DICE, "allow"));

    let client = session.client().await;
    assert_eq!(look_for(&client, "roll").await, 1);
    let options = InvokeOptions::default();
    let rolled = client.invoke("1", DICE, "roll-dice", r#"{"sides": 2}"#, options);
    let rolled: Value = serde_json::from_str(&rolled.await.unwrap().data.unwrap()).unwrap();
    assert!(matches!(rolled["number"].as_u64(), Some(1 | 2)), "{rolled}");

    let invalid = [
        ("roll-dice", "[]"),
        ("roll-dice", "{"),
        ("roll-dice", r#"{"sides": 1}"#),
        ("roll-dice", r#"{"sides": true}"#),
        ("roll-dice", r#"{"faces": 6}"#),
    ];
    conforms(session, DICE, &invalid).await;
}

/// The width and height of a JPEG.
fn size_of_jpeg(bytes: &[u8]) -> (u16, u16) {
    let mut at = 2;
    loop {
        assert_eq!(bytes[at], 0xff, "not a JPEG");
        let number = |at: usize| u16::from_be_bytes([bytes[at], bytes[at + 1]]);
        if matches!(bytes[at + 1], 0xc0 | 0xc2) {
            return (number(at + 7), number(at + 5));
        }
        at += 2 + usize::from(number(at + 2));
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a display and the examples in other languages"]
async fn example_in_qt_and_cpp() {
    const SHRINK: &str = "org.example.Shrink";
    let mut session = with_example(SHRINK).await;
    let client = session.client().await;
    let mut picture = b"P6\n2000 1000\n255\n".to_vec();
    picture.resize(picture.len() + 2000 * 1000 * 3, 128);
    let path = session.dir.path().join("beach.ppm");
    fs::write(&path, picture).unwrap();
    let note = session.file("note.txt", "not a picture");

    let shrink = |files: Vec<(String, File)>| {
        let names: Vec<_> = files.iter().map(|(name, _)| name.clone()).collect();
        let arguments = json!({"pictures": names, "width": 100}).to_string();
        let files = files
            .into_iter()
            .map(|(name, file)| (name, "image/x-ppm".into(), OwnedFd::from(file).into()));
        let options = InvokeOptions {
            files: Some(files.collect()),
            ..InvokeOptions::default()
        };
        let client = client.clone();
        tokio::spawn(async move {
            client
                .invoke("1", SHRINK, "shrink-pictures", &arguments, options)
                .await
        })
    };

    // Its position is at the end, as after someone read it.
    let mut read = File::open(&path).unwrap();
    std::io::copy(&mut read, &mut std::io::sink()).unwrap();
    let work = shrink(vec![("beach.ppm".into(), read)]);
    session.answer("y");
    let files = work.await.unwrap().unwrap().files.unwrap();
    assert_eq!(files[0].1, "image/jpeg");
    let saved = app_actions::files::save(files, &session.dir.path().join("saved")).unwrap();
    assert_eq!(saved[0].file_name().unwrap(), "beach-small.jpg");
    assert_eq!(size_of_jpeg(&fs::read(&saved[0]).unwrap()), (100, 50));

    let work = shrink(vec![("note".into(), File::open(&note).unwrap())]);
    session.answer("y");
    let failed = work.await.unwrap();
    assert!(matches!(failed, Err(Error::Failed(_))), "{failed:?}");

    let mut progress = client.receive_progress().await.unwrap();
    let many = (0..MOST_FILES).map(|n| (n.to_string(), File::open(&path).unwrap()));
    let work = shrink(many.collect());
    session.answer("y");
    let step = tokio::time::timeout(PATIENCE, progress.next()).await;
    let step = step.unwrap().unwrap();
    let fraction = *step.args().unwrap().fraction();
    assert!((0.0..1.0).contains(&fraction), "{fraction}");
    client.cancel("1").await.unwrap();
    let cancelled = work.await.unwrap();
    assert!(
        matches!(cancelled, Err(Error::Cancelled(_))),
        "{cancelled:?}"
    );

    let invalid = [
        ("shrink-pictures", ""),
        ("shrink-pictures", "[]"),
        ("shrink-pictures", r#"{"pictures": ["a"], "width": 100}"#),
        ("shrink-pictures", r#"{"pictures": [], "width": 100}"#),
    ];
    conforms(session, SHRINK, &invalid).await;
}
