# App Actions

A draft specification that lets Linux desktop apps declare what they can do, so
that other programs can find and run those actions over D-Bus, with the person in
control.

It is **not only for AI**. An app describes its actions once, and launchers such as
Rofi or KRunner, scripts, keyboard shortcuts, voice assistants and AI agents can
all use them.

**Status: v0 draft with a first reference broker. Nothing here is stable yet.** It
is not a freedesktop.org specification.

## What it is for

| Client | What it gains |
|---|---|
| Launchers: Rofi, KRunner, GNOME Shell | "Delete note" or "Start timer" next to the apps, with no plugin for each app |
| Scripts and shortcuts | One way to call any app, with declared arguments and results |
| Voice assistants | A list of what can be asked for, with titles in the person's language |
| Automation | Steps that join several apps |
| AI agents | One entry in their configuration, through a bridge for the [Model Context Protocol](https://modelcontextprotocol.io) |

The bridge for AI is one more client of the broker: the specification does not
depend on it. Of these clients, that bridge and one for KRunner exist today; one for
Rofi or GNOME Shell is a good first contribution.

## How it works

```
Rofi, KRunner ─────────────────────┐
script ────────────────────────────┼── broker ──┬── notes app
AI agent ── stdio (MCP) ── bridge ─┘   (D-Bus)  ├── music player
                                                └── …
```

- An app lists its actions in a file and answers on the session bus. It needs no
  open port, and starts only when one of its actions runs.
- The broker finds the apps, asks for permission and runs the actions.
- Every app is off until the person allows it. The broker asks before an action
  that may destroy something and before it hands over a file.

## Try it

With [Nix](https://nixos.org), or with Cargo 1.89 or later and `dbus-daemon` for
the tests:

```sh
nix develop
cargo test                                    # on a private bus
cargo run --bin app-actions-broker            # --terminal asks here, not in a dialog
```

`cargo test -- --ignored flatpak` also runs the example as a Flatpak app, installed in a
temporary folder with a minimal runtime. It needs `flatpak` and `patchelf`, and downloads
nothing.

To use it in your own session, install the broker and the notes example for your user.
D-Bus starts both when they are needed:

```sh
examples/try.sh                               # `examples/try.sh remove` undoes it
alias broker='busctl --user --timeout=300 call io.github.app_actions.Broker \
  /io/github/app_actions/Broker io.github.app_actions.Broker1'
broker Invoke 'ssssa{sv}' 1 org.example.Notes search-notes '{"query":"bread"}' 0
broker Invoke 'ssssa{sv}' 2 org.example.Notes delete-note '{"id":"0"}' 0   # asks first
broker Search 'sa{sv}' note 0
target/debug/app-actions-broker list          # also: allow <app-id>, disallow <app-id>
```

`Search` shows only the apps you have allowed, so here it comes after the first `Invoke`.

The first action of an app that is not allowed asks whether to allow it. So does the
search of an AI agent, when an app that is off fits better than the allowed ones: the agent
sees the app only if you say yes, and after a no its searches do not ask again.
`app-actions-broker disallow` turns the app off in the same way and forgets what you chose
not to be asked again.

The answers are in the permission store of the desktop's portals, in the table
`app-actions`, so a settings app can show and change them. Without that store, the
broker forgets them when it ends. A system can allow apps from the start in
`/etc/xdg/app-actions/allowed`, one app ID in each line; what you choose wins.

The broker asks in the permission dialog of the desktop's portals: GTK, GNOME, KDE and
COSMIC have one, and `portals.conf` chooses which. Where there is none it asks on its
terminal, and without a terminal it refuses. With
[`broker/io.github.app_actions.Broker.service`](broker) in
`~/.local/share/dbus-1/services/`, and the right path in `Exec`, D-Bus starts it when a
client needs it. The Nix package installs that file.

On NixOS, the module of the flake installs everything:

```nix
# with inputs.app-actions.url = "github:app-actions/app-actions";
imports = [ inputs.app-actions.nixosModules.default ];
programs.app-actions = {
  enable = true;
  allowed = [ "org.example.Notes" ];   # optional: allowed until you choose otherwise
};
```

An AI agent starts `app-actions-mcp`, with no arguments, as an MCP server on stdin
and stdout. It gets three tools whatever the number of apps: `search_actions`,
`describe_action` and `run_action`. A search answers in pages and says how many actions
match, so that the agent can get the rest. Files that an action returns go to
`~/.cache/app-actions/files/`, and the agent gets their paths. The bridge removes those
older than a week when it starts.

### In KRunner

Copy the two files of [`krunner/`](krunner) and start KRunner again; the Nix package
installs them already:

| File | Folder |
|---|---|
| `io.github.app_actions.KRunner.desktop` | `~/.local/share/krunner/dbusplugins/` |
| `io.github.app_actions.KRunner.service`, with the path of `app-actions-krunner` in `Exec` | `~/.local/share/dbus-1/services/` |

Type words of an action's title, such as `check notes`, and press Enter. When an action
requires one text or number, write it after the title: `search notes bread`. The words of
the title may be shortened: `sea not bread`. The result, or the reason it failed, arrives
as a notification.

Files that an action returns are saved in your downloads folder, never over another
file. The notification says where and has a button to open them, through the desktop's
portals.

KRunner has a single line to write in, so an action that requires files or more than one
argument does not appear.

## Add actions to an app

[Your first app](docs/first-app.md) is one page with a complete app: four short files, and
no library of this project.

Install a manifest, a D-Bus service file and one more key in the desktop entry, and
serve `io.github.app_actions.Provider1`. [`examples/`](examples) has all of them for
a notes app, with its code in [`notes.rs`](examples/notes.rs).

Two more examples use no library of this project, only what their toolkit has for D-Bus:

| Example | Language | What it shows |
|---|---|---|
| [Timer](examples/gtk) | Python with GTK 4 | An app with state, and an action that opens the window |
| [Shrink](examples/qt) | C++ with Qt 6 | Files in and out, progress and cancellation. The code that serves the interface is made from its XML |

Each one installs with the usual tool of its language:

```sh
nix build .#examples -o target/examples       # both, with Nix
make -C examples/gtk install PREFIX="$PWD/target/examples"     # or one by one
cmake -S examples/qt -B target/qt -DCMAKE_INSTALL_PREFIX="$PWD/target/examples"
cmake --build target/qt && cmake --install target/qt
```

After that, `examples/try.sh` installs them in your session too, and
`EXAMPLES="$PWD/target/examples" cargo test -- --ignored example_in` tests them and the page
above, inside `nix develop .#examples`. The tests open windows: `xvfb-run` keeps them off your
screen.

In Rust, the library has the types, the check of who calls and nothing of an async
runtime when its default feature is off. The app chooses one in its own `zbus`:

```toml
app-actions = { git = "https://github.com/app-actions/app-actions", default-features = false }
zbus = "6.8"                    # its own runtime, or features = ["tokio"]
```

An action that should reach only part of what the app holds asks for it with
[`RequestAccess`](spec/access.md) while it runs, as `read-note` does in the example: the broker shows the
question and remembers the answer, and the app enforces it.

A bus name has one owner. If a library of the app already takes the app ID, as GApplication
does and some notification libraries do to serve `org.freedesktop.Application`, serve the
actions on that same connection, or take the name before the library. Otherwise callers get
`UnknownInterface`.

The `Exec` line of the D-Bus service has to start the app without a window, for instance with an
argument that says so: most actions only return something. Take the name as the app starts. If a
library takes it later, such as at the first notification, D-Bus keeps the caller waiting until
it gives up.

A Flatpak app also needs `--talk-name=io.github.app_actions.Broker` in its `finish-args`.
Flatpak does not export the manifest, so the app has to answer `GetManifest`; the broker
starts it once to ask, after the person allows it.

## Contents

- [`SPEC.md`](SPEC.md): the specification, all that most apps and clients need
- [`spec/`](spec): its other parts, for files, access to part of an app and richer searches
- [`docs/first-app.md`](docs/first-app.md): a complete app in one page
- [`interfaces/`](interfaces): D-Bus introspection XML
- [`src/`](src): the reference broker, the MCP bridge and the KRunner runner
- [`broker/`](broker): the D-Bus service file of the broker
- [`krunner/`](krunner): the files that register the runner
- [`examples/`](examples): apps that offer actions, in Rust, Python and C++
- [`nix/`](nix): the NixOS module

## What is missing

- The broker asks in English only, though the titles of the actions are translated.
- It recognizes the sandbox of Flatpak, not that of Snap.
- The KRunner runner shows no progress and cannot cancel an action.

## Before v1

- [x] Reference broker, with a stdio bridge for MCP
- [x] A client that does not use MCP: KRunner
- [ ] Two real apps: a simple one and a demanding one
- [ ] An app by other authors, in GTK or Qt and not in Rust
- [ ] The broker running on GNOME and on KDE Plasma
- [x] A Flatpak app working from end to end

## License

[MIT](LICENSE)
