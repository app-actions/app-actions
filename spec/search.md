# App Actions: richer searches

Part of the [App Actions specification](../SPEC.md), v0 draft. Brokers and clients MAY
implement it, one section or several. Apps have nothing to do.

It adds options to [`Search`](../SPEC.md#5-broker-interface). A broker ignores those it does
not implement, so a client MUST accept an answer as if it had not sent them.

## 1. All in one call

Two options, both `b` and false by default, let a client show actions with a single call:

- `details` adds what `Describe` gives: `description`, `input` and `output`. A client that
  finds no `input` in an answer calls `Describe`.
- `not-allowed` adds the actions of apps the person has not allowed yet, for a
  client where the person chooses, such as a launcher. The broker MUST take them
  only from installed manifests, without starting the app. A bridge to a
  language model MUST NOT set it.

## 2. Asking to allow an app

With the option `ask` (`b`, false by default) the broker MAY ask the person, before it
answers, to allow an app that is off and whose actions fit the query. It is for a
client that must not see such apps, as a bridge to a language model, and has no effect
with `not-allowed`. `client-name` (`s`) is the name to show in the question, with the limit it
has in `Invoke`. The answer may take as long as the person does.

The broker:

- MUST choose the app only from installed manifests, without starting it, and only
  when it fits the query better than every allowed app;
- MUST ask about one app at most in each search, and none when the query is empty;
- MUST show the client, the app, the action that fits and the query;
- MUST NOT ask about an app the person has refused or turned off, until the person
  allows it in another way. A question that nobody answered is not a refusal;
- MUST answer as if the app were not installed when it is not allowed, and MUST NOT
  tell the client that it asked.

The client may still guess from the delay that the person was asked, but not about which app.

## 3. Names written in another way

People and programs do not know how a name is written, so a query SHOULD also match:

- without its accents, in any case, and with or without the spaces of the app's name;
- the app ID and the action ID;
- the untranslated title;
- with a typo, in a word that matches no action as it is. An app that is not allowed MUST
  NOT change what the client gets by this, nor be offered to the person for it.

## 4. Bridges to a language model

A bridge SHOULD give the actions in pages, and MUST tell the model how many there are and let
it get the rest. It can search without `limit` and divide the answer, which is small without
`details`.
