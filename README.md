# App Actions

A draft specification that lets Linux desktop apps declare what they can do, so
that launchers, scripts, voice assistants and AI agents can find and run those
actions over D-Bus, with the person in control.

**Status: v0 draft. Nothing here is stable and there is no implementation yet.**
It is not a freedesktop.org specification.

## Why

Today an app that wants to be automated opens a local HTTP port or ships its own
command for each client to configure. Tools that need neither drive the app from
outside, through screenshots and accessibility trees.

With App Actions:

- an app describes its actions in a file and answers on the session bus;
- one broker finds the apps, asks for permission and runs the actions;
- each client talks only to the broker.

```
AI agent ── stdio (MCP) ── bridge ─┐
launcher ──────────────────────────┼── broker ──┬── notes app
script ────────────────────────────┘   (D-Bus)  ├── music player
                                                └── …
```

No open ports, one entry in an agent's configuration, and an app starts only
when one of its actions runs. The
[Model Context Protocol](https://modelcontextprotocol.io) is one client of the
broker, not part of the specification.

## Contents

- [`SPEC.md`](SPEC.md): the specification
- [`interfaces/`](interfaces): D-Bus introspection XML
- [`examples/`](examples): the files an app installs

## Before v1

- [ ] Reference broker, with a stdio bridge for MCP
- [ ] A simple app and a demanding one (long tasks, files, destructive actions)
- [ ] An app by other authors, in GTK or Qt and not in Rust
- [ ] A client that does not use MCP
- [ ] The broker running on GNOME and on KDE Plasma
- [ ] A Flatpak app working from end to end

## License

[MIT](LICENSE)
