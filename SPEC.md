# App Actions specification, v0 draft

The words MUST, SHOULD and MAY are used as in
[RFC 2119](https://www.rfc-editor.org/rfc/rfc2119).

## 1. Roles

- **Provider**: an app that offers actions.
- **Broker**: the one service per session that finds providers, applies
  permissions and runs actions.
- **Client**: a program that searches for and runs actions through the broker.

All of them use the session bus.

## 2. Registration

A provider is registered by its desktop entry, which MUST list the interface in
the standard
[`Implements`](https://specifications.freedesktop.org/desktop-entry-spec/latest/interfaces.html)
key:

```
Implements=io.github.app_actions.Provider1
```

The provider:

- MUST own its app ID as a bus name;
- SHOULD install a D-Bus service file for that name. Without it the bus cannot start the
  app, and its actions run only while it is open;
- MUST serve `io.github.app_actions.Provider1` at the object path made from its
  app ID as for `DBusActivatable`: a `/` in front, `.` turned into `/` and `-`
  into `_`.

A Flatpak provider MUST also have
`--talk-name=io.github.app_actions.Broker` in its `finish-args`. Without it the
[bus filter](https://github.com/flatpak/xdg-dbus-proxy/blob/main/flatpak-proxy.c)
hides the owner of that name, and the provider cannot make the check of
section 7.

The broker MUST use the process that owns the app ID when there is one, and start the app
through the bus only when there is none: the bus refuses to start a name with no service
file even while the app is open. When the app is closed and cannot be started, the broker
MUST answer `Error.Failed` and SHOULD say that the app is not open.

The broker MUST ignore an entry with `Hidden=true`. An entry with
`NoDisplay=true` is valid.

## 3. Manifest

The manifest lists the actions. A provider SHOULD install it at

```
<datadir>/app-actions/<app-id>.json
```

where `<datadir>` is `$XDG_DATA_HOME` or a folder of `$XDG_DATA_DIRS`; the first
one found wins. The broker reads it without starting the app.

When there is no file, the broker calls `GetManifest` once the person has allowed
the app, and MAY keep the answer until the desktop entry changes or
`ManifestChanged` is emitted. An update can also change the actions without either:
before it runs an action known from such an answer, the broker MUST check that the
process that will run it declares it in the same way, and refuse with `Error.Failed`
otherwise. Asking each new process once is enough. Two kinds of provider need this:

- apps whose actions depend on their state;
- Flatpak apps, since Flatpak exports a fixed list of folders and this is not
  one of them.

An app may have both: actions that are always there, and others that come from its
plugins or its state. Its file lists the first and has `"dynamic": true`. Once the
person has allowed the app, the broker also calls `GetManifest` and adds the actions
whose `id` the file does not have; when both have it, the file wins. The rules above
apply to the actions added. When the app does not answer in a reasonable time, the
broker SHOULD go on with those of the file, and SHOULD NOT make each search after that
wait for it again. A search that finds nothing to run in such
an app may start it, so an app SHOULD set `dynamic` only when it needs it.

| Field | Required | Meaning |
|---|---|---|
| `version` | yes | `0` |
| `actions` | yes | An array of actions |
| `dynamic` | no | In a file: `true` when the app has more actions than the file lists. Default: `false` |

Each action:

| Field | Required | Meaning |
|---|---|---|
| `id` | yes | Unique in the app, `[a-z][a-z0-9-]{0,39}` |
| `title` | yes | Short name shown to people. `title[es]` holds a translation, as in desktop entries |
| `description` | yes | What it does, its units and its side effects, in English |
| `effect` | no | `read`, `change` or `destroy`. Default: `destroy` |
| `input` | no | JSON Schema (2020-12) of the arguments, of type `object`. Default: no arguments |
| `output` | no | JSON Schema of the result's `data` |

`read` changes nothing. `change` can be undone or only adds. `destroy` may lose
data or cannot be undone, such as sending a message. The broker MUST treat an
unknown `effect` as `destroy` and MUST ignore unknown fields.

## 4. Provider interface

[`io.github.app_actions.Provider1`](interfaces/io.github.app_actions.Provider1.xml)

| Member | Signature |
|---|---|
| `GetManifest` | `() → (s manifest)` |
| `Invoke` | `(s invocation, s action, s arguments, a{sv} options) → (a{sv} result)` |
| `Cancel` | `(s invocation)` |
| `Progress` | signal `(s invocation, d fraction, s message)` |
| `ManifestChanged` | signal `()` |

- `Invoke` answers when the action ends. The broker MUST NOT use the default
  timeout of its D-Bus library.
- `arguments` is a JSON object; an empty string stands for `{}`. The broker MUST
  send on what it parsed and showed, not the client's text, so that a repeated key
  cannot mean one thing to the person and another to the app. The provider MUST
  validate it, even if the broker already did.
- `fraction` goes from 0 to 1; a negative value means unknown. A client that shows
  progress SHOULD show the `message` then too: it may say what the person has to do.
- After `Cancel`, a pending `Invoke` MUST still answer: with `Error.Cancelled`,
  or with its result if it had already finished. `Cancel` of an invocation the
  provider does not know MUST answer `Error.NotFound`; that of one it cannot stop
  is accepted and changes nothing.
- A provider may handle `Cancel` before the `Invoke` sent ahead of it. While that
  `Invoke` has no answer, the broker SHOULD repeat a `Cancel` that got
  `Error.NotFound`, with growing pauses and a limit of attempts.
- Unknown `options` MUST be ignored. v0 defines:
  - `client-name` (`s`): the name to show for the client, which is not verified. It
    has at most 128 bytes, and the broker MUST refuse a longer one with
    `Error.InvalidArguments`;
  - `client-id` (`s`): tells one client from another, so that the app can keep things
    apart for each. Only the broker sets it: it MUST drop the one a client sends. It is
    opaque, at most 512 bytes, and SHOULD stay the same after an update of the client;
  - `activation-token` (`s`): an
    [XDG activation token](https://wayland.app/protocols/xdg-activation-v1), with
    which the app can bring its window to the front. A client that has one, such
    as a launcher, SHOULD send it and the broker MUST pass it on. An action that
    opens no window ignores it;
  - `files` (`a(ssh)`): the files the action receives, as below.

### Files an action receives

An argument that takes files is a top-level property of `input`, in one of two forms:

```json
"cover":  {"type": "string", "format": "file"}
"photos": {"type": "array", "items": {"type": "string", "format": "file"}}
```

The value of the first is the name of one entry of `files`, and that of the second is a
list of such names, in the order the app gets them; `minItems` and `maxItems` limit it.
An entry of `files` is a name, a media type and a read-only file descriptor. Names are
unique in a call. `"format": "file"` anywhere else in `input` has no meaning.

- A client MUST NOT pass a path in place of a file, and a provider MUST NOT open
  a path found in such an argument.
- The broker MUST refuse with `Error.InvalidArguments` a name with no entry, an entry
  no argument names, and a descriptor that is open for writing or is not a regular
  file open for reading.
- A call carries at most 16 files, whatever the number of arguments, and so does a
  result. The reference bus disconnects, with no error, who sends a message with
  [more descriptors](https://dbus.freedesktop.org/doc/dbus-daemon.1.html). A client
  MUST check it before the call, and the broker MUST refuse more than 16.
- A descriptor may have been read before. A provider SHOULD read it from the start,
  whatever its position.
- A folder is not a file, and v0 has no way to pass one.
- A bridge that takes paths, as one for MCP does, MUST open them with no more
  access than its client has. When the client is in a sandbox and the bridge is
  not, the bridge MUST accept only folders the person has chosen.

### Result

| Key | Type | Meaning |
|---|---|---|
| `text` | `s` | The result in words |
| `data` | `s` | The result as a JSON object |
| `files` | `a(ssh)` | Name, media type and read-only file descriptor |

All keys are optional. Large content SHOULD go in `files`, not in `text`.

An action whose result may be long, such as a list or a search, SHOULD return all of it
or take arguments to get it in parts. A result that leaves something out for its length
MUST say so, and SHOULD say how to get the rest. The broker MUST NOT shorten a result, and
a client that does MUST say so.

### Files an action returns

A provider passes a descriptor, not a path, so that it also works from a sandbox and
gives access to that file only. One that creates the file to return it has to open
it again for reading, since the descriptor it wrote with is refused. It may delete
the file as soon as it has that descriptor.

- The broker MUST answer `Error.Failed`, and pass on no part of the result, when a
  descriptor is open for writing or is not a regular file open for reading: a pipe
  could keep the client waiting for ever. The message SHOULD say that the action
  ended, since what it changed stays changed.
- An app with more than 16 files to return SHOULD return the first ones, say in
  `text` how many it left out and take an argument to get them.
- The name is a suggestion of the app, and may repeat. A client that saves the file
  MUST NOT use it as a path, MUST NOT replace a file that exists or follow a link in
  its place, and SHOULD drop what hides the file or misleads the person, such as a
  leading dot or characters that change the direction of the text.
- A client that saves a file MUST NOT make it executable, MUST limit how much it
  copies, SHOULD read from the start whatever the position of the descriptor, and
  MUST tell the person or the program it serves where the file is.
- A client MUST NOT open a returned file by itself. It MAY offer to.
- A client that cannot save or show a file MUST say so, and that the action ended.
- A bridge to a language model SHOULD save files where its client can read them, apart
  from the person's own, and remove them after some time.

### Access to part of an app

Allowing an app lets a client run its actions, but the person may want it to use only
some of what the app holds: one note and not the diary. The app knows what it holds and
enforces the limit; the broker asks and remembers, so that the question looks the same in
every app and is not drawn by the app.

While it runs an invocation, the provider MAY call three methods of
[the broker](#5-broker-interface) with the `invocation` it was given:

- `RequestAccess` asks the person. Each offer is a resource, an access and a title:
  - the resource is a name the app chooses, from 1 to 256 bytes, unique in the call. It is
    opaque to the broker, never shown, and SHOULD last as long as what it names;
  - the access is `read` or `change`, and `change` includes `read`;
  - the title is what the person sees, in their language.

  By default the person chooses one offer. The app SHOULD offer the least that is enough
  first, and may add wider ones after it, such as the folder of the note. With the option
  `multiple` (`b`) the person may choose several, as when the client searches and the
  person picks what it may see. The answer has the resources granted, and is empty when
  the person refuses. An offer the client already has is granted with no question, and
  without `multiple` one is enough to answer.
- `ListAccess` returns what the client was given and the broker remembers, without a
  question. An answer that was only for one invocation is not in it.
- `AddAccess` tells the broker that the client may use what this invocation created. It
  asks nothing, so an app MUST NOT use it for what was there before.

The app:

- MUST answer `Error.Denied` when nothing was granted, or leave out of a result what was
  not. It MUST NOT tell the client the title, the number or the existence of what it left
  out, though it MAY say that there may be more;
- MUST check each resource it is about to use and not only the one it asked about, such as
  a note that another one quotes;
- MUST ask in its own window, or refuse, when the broker answers `UnknownMethod`: it is
  older than these methods.

### Errors

Under `io.github.app_actions.Error`: `NotFound`, `InvalidArguments`, `Denied`,
`Cancelled` and `Failed`. The message is written to be read by the client.

## 5. Broker interface

[`io.github.app_actions.Broker1`](interfaces/io.github.app_actions.Broker1.xml),
on the bus name `io.github.app_actions.Broker` at `/io/github/app_actions/Broker`.
A broker SHOULD install a D-Bus service file, so that the first client starts it.

| Member | Signature |
|---|---|
| `Search` | `(s query, a{sv} options) → (aa{sv} actions)` |
| `Describe` | `(s app, s action) → (a{sv} description)` |
| `Invoke` | `(s invocation, s app, s action, s arguments, a{sv} options) → (a{sv} result)` |
| `Cancel` | `(s invocation)` |
| `RequestAccess` | `(s invocation, a(sss) offers, a{sv} options) → (as granted)` |
| `ListAccess` | `(s invocation) → (a(ss) granted)` |
| `AddAccess` | `(s invocation, a(ss) created)` |
| `Progress` | signal `(s invocation, d fraction, s message)` |
| `ActionsChanged` | signal `()` |

- `ActionsChanged` is emitted after a `ManifestChanged` and when an app that
  offers actions is installed, updated or removed. A client that keeps a list
  reads it again.
- `Search` returns `app`, `app-name`, `action`, `title` and `effect`, all `s`,
  for allowed apps only, and `icon` (`s`) when the desktop entry has an `Icon`,
  with the same value. An empty query matches everything. The option `limit`
  (`u`) caps the answer. Without it the broker MUST return every action that matches.
- Two more options, both `b` and false by default, let a client show actions with
  a single call:
  - `details` adds what `Describe` gives: `description`, `input` and `output`;
  - `not-allowed` adds the actions of apps the person has not allowed yet, for a
    client where the person chooses, such as a launcher. The broker MUST take them
    only from installed manifests, without starting the app. A bridge to a
    language model MUST NOT set it.
- With the option `ask` (`b`, false by default) the broker MAY ask the person, before it
  answers, to allow an app that is off and whose actions fit the query. It is for a
  client that must not see such apps, as a bridge to a language model, and has no effect
  with `not-allowed`. `client-name` (`s`) is the name to show in the question. The answer
  may take as long as the person does. [Section 6](#6-permissions) has the rules.
- Each action also has `allowed` (`b`), whether its app is allowed.
- `Search` MUST return the most relevant actions first; how it ranks them is up
  to the broker. People and programs do not know how a name is written, so a query SHOULD
  also match:
  - without its accents, in any case, and with or without the spaces of the app's name;
  - the app ID and the action ID;
  - with a typo, in a word that matches no action as it is. An app that is not allowed MUST
    NOT change what the client gets by this, nor be offered to the person for it.
- `app-name` and `title` are in the person's language: the broker picks the
  translation for the locale of the session as
  [desktop entries](https://specifications.freedesktop.org/desktop-entry-spec/latest/localized-keys.html)
  do. The question of section 6 uses the same title. A query SHOULD also match the
  untranslated title.
- A client that shows only some of the actions SHOULD say that there are more. A bridge to
  a language model SHOULD give them in pages, and MUST tell the model how many there are
  and let it get the rest. It can search without `limit` and divide the answer, which is
  small without `details`.
- `Describe` adds `description`, `input` and `output`, the last two as JSON.
- The client chooses `invocation`, unique among its own running ones. The broker
  MUST use an ID of its own towards the provider.
- `Progress` MUST be sent only to the client that started the invocation, and
  only that client can cancel it. `Cancel` of any other invocation MUST answer
  `Error.NotFound`.
- When a client leaves the bus, the broker MUST cancel its invocations.
- `RequestAccess`, `ListAccess` and `AddAccess` are for the app that runs the
  invocation, with the ID the broker gave it. The broker MUST answer `Error.NotFound`
  to anybody else and once the invocation has ended. It MUST answer
  `Error.InvalidArguments` to a call that does not follow [section 4](#4-provider-interface),
  and to one with more than 16 offers or, in `AddAccess`, more than 16 resources.
- A cancelled or ended invocation MUST close its question, and `RequestAccess` then
  answers `Error.Cancelled`.

Search and description are separate so that a client with little room, such as a
language model, does not have to load every schema of every app.

## 6. Permissions

- An app MUST be off until the person allows it. When a client invokes an action
  of an app that is off, the broker MAY ask whether to allow the app, showing the
  client and the app, and MUST refuse with `Error.Denied` otherwise.
- When a search asks to allow an app (`ask`), the broker:
  - MUST choose the app only from installed manifests, without starting it, and only
    when it fits the query better than every allowed app;
  - MUST ask about one app at most in each search, and none when the query is empty;
  - MUST show the client, the app, the action that fits and the query;
  - MUST NOT ask about an app the person has refused or turned off, until the person
    allows it in another way. A question that nobody answered is not a refusal;
  - MUST answer as if the app were not installed when it is not allowed, and MUST NOT
    tell the client that it asked.
- The broker MUST ask before a `destroy` action, showing the client, the app, the
  action's title and its arguments. A question MAY shorten what is too long to fit,
  if it says so.
- What the person chooses SHOULD be kept where the settings of the desktop can show and
  change it: in the
  [permission store](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.impl.portal.PermissionStore.html)
  of the portals, in the table `app-actions`:

  | Entry | Application | Permissions |
  |---|---|---|
  | `offer` | App ID | `yes`: allowed. `no`: refused or turned off |
  | `<app-id>/<action-id>` | The client: its `client-id` | `yes`: not asked again |
  | `<app-id>/:access` | The client: its `client-id` | One `read:<resource>` or `change:<resource>` for each it was given |

  The broker MUST follow a change by another program from the next call on.
- A system MAY allow apps from the start, with one app ID in each line of
  `app-actions/allowed` in a directory of `$XDG_CONFIG_DIRS`. What the person chooses
  MUST win over it.
- The person MAY choose not to be asked again. That answer MUST count only for the
  same action from the same client, and the person MUST be able to take it back.
- The broker MUST also ask before it hands a file to an app, whatever the
  `effect`, and show the file's path as the system reports it for the descriptor,
  not only the name the client gave. It MUST show every file, however many. This answer
  MUST NOT be remembered.
- The question of `RequestAccess` MUST show the client, the app and the access of every
  offer, and MUST NOT choose any from the start when several may be chosen. It counts for
  this invocation, unless the person chooses not to be asked again: then it counts for
  the same client and app until the person takes it back. Turning the app off MUST forget
  it.
- A question that is closed or cannot be shown counts as a refusal.
- How the broker asks is up to it. On a desktop with portals it can use the dialog
  of `org.freedesktop.impl.portal.Access`. Text that comes from the client or the
  app MUST NOT reach a dialog as markup or as a format string.
- The broker MUST refuse clients in a sandbox. v0 defines no permission for them.
- A client that runs actions for other programs over D-Bus, as one for a launcher
  may do, MUST refuse callers in a sandbox too. The broker sees only that client,
  so it cannot make this check.

## 7. Security

- **Who may call a provider.** `Invoke`, `Cancel` and `GetManifest` MUST be
  refused with `Error.Denied` unless the sender is the current owner of
  `io.github.app_actions.Broker`. When nobody owns that name, every sender is
  refused. `GetNameOwner` of the bus tells who does; the provider MUST ask it for
  each call, or follow `NameOwnerChanged`.
- **What that does not stop.** A process of the same user outside a sandbox can
  take the broker's name before the broker does, or change its settings. This
  specification does not protect against such a process.
- **`effect` is a claim by the app**, not a guarantee. Allowing an app means
  trusting what it says about its actions.
- **Search ranking can be gamed.** An app may fill its description with keywords
  to receive data meant for another. The broker SHOULD weigh titles over
  descriptions.
- **A search that asks can hint at an app.** The client may guess from the delay that the
  person was asked, but not about which app.
- **A descriptor fixes which file is passed, not its content**, which may change
  after the person allows it.
- **Open for reading does not mean protected from writing.** On Linux a process can
  open a descriptor again through `/proc/self/fd`, for writing too when the
  permissions of the file let its user do so. This works from inside a Flatpak
  sandbox. To allow a file is to trust the app with it. A client or a broker that
  wants more can pass a copy, such as a sealed `memfd`.
- **A returned file is as trustworthy as its app.** Its name, media type and content
  are what the app says. The broker does not look inside.
- **Client names are not verified.** The broker SHOULD also show what it can learn
  from the bus about the calling process. `client-id` SHOULD come from that too, but it is
  no proof of identity: another program of the same user can start that one, or copy its
  name.
- **Access is as good as the app that enforces it.** The broker remembers what the person
  gave and does not see what the app does with it. The titles of the offers are also a
  claim by the app.
- **A question gives something away.** The client may guess from the delay that something
  matched. An app that wants to hide even that can answer the same after a refusal and
  when nothing matched.
- **Prompt injection.** Titles, descriptions and results may hold text written to
  steer a language model. A bridge to one MUST mark them as coming from the app
  and MUST NOT present them as instructions.

## 8. Not in v0

Remote access, the system bus, MCP resources and prompts, choosing one of
several windows, and standard actions shared between apps.
