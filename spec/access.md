# App Actions: access to part of an app

Part of the [App Actions specification](../SPEC.md), v0 draft. Apps and brokers MAY
implement it. Clients have nothing to do.

Allowing an app lets a client run its actions, but the person may want it to use only
some of what the app holds: one note and not the diary. The app knows what it holds and
enforces the limit; the broker asks and remembers, so that the question looks the same in
every app and is not drawn by the app.

## 1. Interface

[`io.github.app_actions.Access1`](../interfaces/io.github.app_actions.Access1.xml), on the
bus name and at the object path of the
[broker interface](../SPEC.md#5-broker-interface).

| Member | Signature |
|---|---|
| `RequestAccess` | `(s invocation, a(sss) offers, a{sv} options) → (as granted)` |
| `ListAccess` | `(s invocation) → (a(ss) granted)` |
| `AddAccess` | `(s invocation, a(ss) created)` |

While it runs an invocation, the provider MAY call them with the `invocation` it was given:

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
  question, each with its resource and access. An answer that was only for one invocation is
  not in it.
- `AddAccess` tells the broker that the client may use what this invocation created, with the
  resource and access of each. It asks nothing, so an app MUST NOT use it for what was there
  before.

## 2. The app

- It MUST answer `Error.Denied` when nothing was granted, or leave out of a result what was
  not. It MUST NOT tell the client the title, the number or the existence of what it left
  out, though it MAY say that there may be more.
- It MUST check each resource it is about to use and not only the one it asked about, such as
  a note that another one quotes.
- It MUST ask in its own window, or refuse, when the broker does not implement this part. The
  call then fails with `UnknownInterface` or `UnknownMethod` of
  `org.freedesktop.DBus.Error`, depending on the D-Bus library of the broker.

## 3. The broker

- The three methods are for the app that runs the invocation, with the ID the broker gave it.
  The broker MUST answer `Error.NotFound` to anybody else and once the invocation has ended.
- It MUST answer `Error.InvalidArguments` to a call that does not follow section 1, and to one
  with no offers, with more than 16 or, in `AddAccess`, with more than 16 resources.
- A cancelled or ended invocation MUST close its question, and `RequestAccess` then
  answers `Error.Cancelled`.
- The question MUST show the client, the app and the access of every offer, and MUST NOT
  choose any from the start when several may be chosen.
- The answer counts for this invocation, unless the person chooses not to be asked again: then
  it counts for the same client and app until the person takes it back. Turning the app off
  MUST forget it.
- What is remembered SHOULD be in the table of the
  [permission store](../SPEC.md#6-permissions), and the broker MUST follow a change by another
  program from the next call on:

  | Entry | Application | Permissions |
  |---|---|---|
  | `<app-id>/:access` | The client: its `client-id` | One `read:<resource>` or `change:<resource>` for each it was given |

## 4. Security

- **Access is as good as the app that enforces it.** The broker remembers what the person
  gave and does not see what the app does with it. The titles of the offers are also a
  claim by the app.
- **A question gives something away.** The client may guess from the delay that something
  matched. An app that wants to hide even that can answer the same after a refusal and
  when nothing matched.
