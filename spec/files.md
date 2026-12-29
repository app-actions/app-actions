# App Actions: files

Part of the [App Actions specification](../SPEC.md), v0 draft. An action can receive files
and return them. The broker MUST implement this part. Apps and clients MAY.

## 1. Files an action receives

An argument that takes files is a top-level property of `input`, in one of two forms:

```json
"cover":  {"type": "string", "format": "file"}
"photos": {"type": "array", "items": {"type": "string", "format": "file"}}
```

The files travel in the option `files` (`a(ssh)`) of `Invoke`, from the client to the broker
and from the broker to the app. An entry of `files` is a name, a media type and a read-only
file descriptor. Names are unique in a call.

The value of the first form is the name of one entry of `files`, and that of the second is a
list of such names, in the order the app gets them; `minItems` and `maxItems` limit it.
`"format": "file"` anywhere else in `input` has no meaning.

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

## 2. Files an action returns

The result has them under the key `files` (`a(ssh)`): name, media type and read-only file
descriptor. Large content SHOULD go there, not in `text`.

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
- A bridge to a language model SHOULD save files where its client can read them, apart
  from the person's own, and remove them after some time.

## 3. Permission

The broker MUST ask before it hands a file to an app, whatever the `effect`, and show the
file's path as the system reports it for the descriptor, not only the name the client gave.
It MUST show every file, however many. This answer MUST NOT be remembered.

## 4. Security

- **A descriptor fixes which file is passed, not its content**, which may change
  after the person allows it.
- **Open for reading does not mean protected from writing.** On Linux a process can
  open a descriptor again through `/proc/self/fd`, for writing too when the
  permissions of the file let its user do so. This works from inside a Flatpak
  sandbox. To allow a file is to trust the app with it. A client or a broker that
  wants more can pass a copy, such as a sealed `memfd`.
- **A returned file is as trustworthy as its app.** Its name, media type and content
  are what the app says. The broker does not look inside.
