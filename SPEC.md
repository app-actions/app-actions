# App Actions specification, v0 draft

The words MUST, SHOULD and MAY are used as in
[RFC 2119](https://www.rfc-editor.org/rfc/rfc2119).

## 1. Roles

- **Provider**: an app that offers actions.
- **Broker**: the one service per session that finds providers, applies
  permissions and runs actions.
- **Client**: a program that searches for and runs actions through the broker.

All of them use the session bus.

This document is all that an app or a client needs at first, and
[Your first app](docs/first-app.md) is a complete one. The rest is in parts:

| Part | What it adds | App | Broker | Client |
|---|---|---|---|---|
| This document | Declaring, finding and running actions, with permission | MUST | MUST | MUST |
| [More actions than the file lists](#more-actions-than-the-file-lists) | Actions of plugins or of the app's state | MAY | SHOULD | |
| [Files](spec/files.md) | Files that an action receives or returns | MAY | MUST | MAY |
| [Access to part of an app](spec/access.md) | The person chooses what a client may use of what the app holds | MAY | MAY | |
| [Richer searches](spec/search.md) | Launchers, bridges to language models and names written in another way | | MAY | MAY |

Nobody has to find out which parts the others implement. A key or option that one does not
know MUST be ignored, unless this specification says otherwise, and each part says what
happens without it. What is missing MUST NOT give more permission nor lose something without
a word.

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

| Field | Required | Meaning |
|---|---|---|
| `version` | yes | `0` |
| `actions` | yes | An array of actions |
| `dynamic` | no | In a file: `true` when the app has [more actions](#more-actions-than-the-file-lists) than the file lists. Default: `false` |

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

### More actions than the file lists

This section is optional. Without it, only the actions of the file exist.

An app may have both: actions that are always there, and others that come from its
plugins or its state. Its file lists the first and has `"dynamic": true`. Once the
person has allowed the app, the broker also calls `GetManifest` and adds the actions
whose `id` the file does not have; when both have it, the file wins. The rules for an
app with no file apply to the actions added. When the app does not answer in a reasonable
time, the broker SHOULD go on with those of the file, and SHOULD NOT make each search after
that wait for it again. A search that finds nothing to run in such an app may start it, so
an app SHOULD set `dynamic` only when it needs it.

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
  - `files` (`a(ssh)`): the files the action receives, as in [Files](spec/files.md).

### Result

| Key | Type | Meaning |
|---|---|---|
| `text` | `s` | The result in words |
| `data` | `s` | The result as a JSON object |
| `files` | `a(ssh)` | The [files](spec/files.md) the action returns |

All keys are optional. A client that cannot save or show a file MUST say so, and that the
action ended.

An action whose result may be long, such as a list or a search, SHOULD return all of it
or take arguments to get it in parts. A result that leaves something out for its length
MUST say so, and SHOULD say how to get the rest. The broker MUST NOT shorten a result, and
a client that does MUST say so.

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
| `Progress` | signal `(s invocation, d fraction, s message)` |
| `ActionsChanged` | signal `()` |

- `ActionsChanged` is emitted after a `ManifestChanged` and when an app that
  offers actions is installed, updated or removed. A client that keeps a list
  reads it again.
- `Search` returns `app`, `app-name`, `action`, `title` and `effect`, all `s`,
  for allowed apps only, and `icon` (`s`) when the desktop entry has an `Icon`,
  with the same value. An empty query matches everything. The option `limit`
  (`u`) caps the answer. Without it the broker MUST return every action that matches.
  [Richer searches](spec/search.md) has more options.
- Each action also has `allowed` (`b`), whether its app is allowed.
- `Search` MUST return the most relevant actions first; how it ranks them is up
  to the broker.
- `app-name` and `title` are in the person's language: the broker picks the
  translation for the locale of the session as
  [desktop entries](https://specifications.freedesktop.org/desktop-entry-spec/latest/localized-keys.html)
  do. The questions of section 6 use the same title.
- A client that shows only some of the actions SHOULD say that there are more.
- `Describe` adds `description`, `input` and `output`, the last two as JSON.
- The client chooses `invocation`, unique among its own running ones. The broker
  MUST use an ID of its own towards the provider.
- `Progress` MUST be sent only to the client that started the invocation, and
  only that client can cancel it. `Cancel` of any other invocation MUST answer
  `Error.NotFound`.
- When a client leaves the bus, the broker MUST cancel its invocations.

Search and description are separate so that a client with little room, such as a
language model, does not have to load every schema of every app.

## 6. Permissions

- An app MUST be off until the person allows it. When a client invokes an action
  of an app that is off, the broker MAY ask whether to allow the app, showing the
  client and the app, and MUST refuse with `Error.Denied` otherwise.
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

  The broker MUST follow a change by another program from the next call on.
- A system MAY allow apps from the start, with one app ID in each line of
  `app-actions/allowed` in a directory of `$XDG_CONFIG_DIRS`. What the person chooses
  MUST win over it.
- The person MAY choose not to be asked again. That answer MUST count only for the
  same action from the same client, and the person MUST be able to take it back.
- The broker MUST also ask before it hands a [file](spec/files.md#3-permission) to an app.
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
- **Client names are not verified.** The broker SHOULD also show what it can learn
  from the bus about the calling process. `client-id` SHOULD come from that too, but it is
  no proof of identity: another program of the same user can start that one, or copy its
  name.
- **Prompt injection.** Titles, descriptions and results may hold text written to
  steer a language model. A bridge to one MUST mark them as coming from the app
  and MUST NOT present them as instructions.

[Files](spec/files.md#4-security) and [access](spec/access.md#4-security) have more to
consider.

## 8. Not in v0

Remote access, the system bus, MCP resources and prompts, choosing one of
several windows, and standard actions shared between apps.
