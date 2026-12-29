# Your first app

An app with one action, "Roll Dice", that any client of App Actions can find and run. It uses
only the [basic specification](../SPEC.md), Python and
[PyGObject](https://pygobject.gnome.org), the package `python3-gi`, `python3-gobject` or
`python-gobject` of your distribution.

You need the broker: [Try it](../README.md#try-it) says how to install it. Then make a folder
with these four files.

## 1. Say what the app can do

The manifest is read without starting the app. `effect` is `read` because rolling dice changes
nothing, so the broker does not ask each time.

`org.example.Dice.json`:

```json
{
  "version": 0,
  "actions": [
    {
      "id": "roll-dice",
      "title": "Roll Dice",
      "title[es]": "Tirar dados",
      "description": "Returns a random number from 1 to the number of sides.",
      "effect": "read",
      "input": {
        "type": "object",
        "properties": {
          "sides": {"type": "integer", "minimum": 2, "maximum": 100, "default": 6}
        },
        "additionalProperties": false
      }
    }
  ]
}
```

## 2. Say that the app has actions

`Implements` is the line that matters. `NoDisplay` keeps this app out of the menu, since it has no
window; yours will not need it.

`org.example.Dice.desktop`:

```ini
[Desktop Entry]
Type=Application
Name=Dice
Exec=python3 dice.py
NoDisplay=true
Implements=io.github.app_actions.Provider1
```

## 3. Answer

The app owns its ID on the session bus and answers three methods. Before any of them it checks that
the broker is the one calling: **without that check, any program could skip the permission of the
person.**

`dice.py`:

```python
import json
import random
import sys
from pathlib import Path

from gi.repository import Gio, GLib

INTERFACE = """
<node>
  <interface name="io.github.app_actions.Provider1">
    <method name="GetManifest"><arg name="manifest" type="s" direction="out"/></method>
    <method name="Invoke">
      <arg name="invocation" type="s" direction="in"/>
      <arg name="action" type="s" direction="in"/>
      <arg name="arguments" type="s" direction="in"/>
      <arg name="options" type="a{sv}" direction="in"/>
      <arg name="result" type="a{sv}" direction="out"/>
    </method>
    <method name="Cancel"><arg name="invocation" type="s" direction="in"/></method>
    <signal name="Progress">
      <arg name="invocation" type="s"/>
      <arg name="fraction" type="d"/>
      <arg name="message" type="s"/>
    </signal>
    <signal name="ManifestChanged"/>
  </interface>
</node>
"""


class Refusal(Exception):
    """The name of an error of the specification, and a text for the client."""


class Dice(Gio.Application):
    def do_dbus_register(self, bus, path):
        interface = Gio.DBusNodeInfo.new_for_xml(INTERFACE).interfaces[0]
        bus.register_object(path, interface, self.on_call, None, None)
        return True

    def on_call(self, bus, sender, _path, _interface, method, parameters, call):
        try:
            if sender != owner_of_broker(bus):
                raise Refusal("Denied", "Only the App Actions broker may call")
            call.return_value(answer(method, *parameters.unpack()))
        except Refusal as refusal:
            name, message = refusal.args
            call.return_dbus_error(f"io.github.app_actions.Error.{name}", message)


def owner_of_broker(bus):
    try:
        (owner,) = bus.call_sync(
            "org.freedesktop.DBus", "/", "org.freedesktop.DBus", "GetNameOwner",
            GLib.Variant("(s)", ("io.github.app_actions.Broker",)),
            None, Gio.DBusCallFlags.NONE, -1, None,
        ).unpack()
        return owner
    except GLib.Error:
        return None  # Nobody owns the name, so nobody may call.


def answer(method, invocation=None, action=None, arguments=None, _options=None):
    if method == "GetManifest":
        manifest = Path(__file__).with_name("org.example.Dice.json")
        return GLib.Variant("(s)", (manifest.read_text(),))
    if method == "Cancel":
        raise Refusal("NotFound", "Nothing is running")  # A roll ends at once.
    if action != "roll-dice":
        raise Refusal("NotFound", f"There is no action “{action}”")
    number = random.randint(1, sides_in(arguments))
    result = {
        "text": GLib.Variant("s", f"You rolled {number}"),
        "data": GLib.Variant("s", json.dumps({"number": number})),
    }
    return GLib.Variant("(a{sv})", (result,))


def sides_in(arguments):
    try:
        arguments = json.loads(arguments or "{}")
    except ValueError:
        arguments = None
    if not isinstance(arguments, dict) or arguments.keys() - {"sides"}:
        raise Refusal("InvalidArguments", "The only argument is “sides”")
    sides = arguments.get("sides", 6)
    if type(sides) is not int or not 2 <= sides <= 100:
        raise Refusal("InvalidArguments", "“sides” is a whole number from 2 to 100")
    return sides


Dice(application_id="org.example.Dice").run(sys.argv)
```

## 4. Install it

The last file, a D-Bus service, lets the bus start the app when somebody runs an action. It needs
the full path of the app, so the script writes it.

`install.sh`:

```sh
set -eu
data="${XDG_DATA_HOME:-$HOME/.local/share}"
mkdir -p "$data/app-actions" "$data/applications" "$data/dbus-1/services"
cp org.example.Dice.json "$data/app-actions/"
cp org.example.Dice.desktop "$data/applications/"
cat >"$data/dbus-1/services/org.example.Dice.service" <<END
[D-BUS Service]
Name=org.example.Dice
Exec=/usr/bin/env python3 "$PWD/dice.py" --gapplication-service
END
busctl --user call org.freedesktop.DBus / org.freedesktop.DBus ReloadConfig
```

Run it from the folder with `sh install.sh`.

## 5. Run the action

```sh
busctl --user --timeout=300 call io.github.app_actions.Broker /io/github/app_actions/Broker \
  io.github.app_actions.Broker1 Invoke 'ssssa{sv}' 1 org.example.Dice roll-dice '{"sides":20}' 0
```

The broker asks whether to allow Dice, starts it and prints what you rolled. From then on it also
appears in the clients: type `roll dice` in KRunner, or ask an AI agent for it.

To take it away, delete the three files that `install.sh` made in `~/.local/share` and run
`app-actions-broker disallow org.example.Dice`.

## What next

- An action that loses data or sends something has `"effect": "destroy"`, and the broker asks
  before each one.
- One that takes long sends `Progress` and stops with `Cancel`. The [Qt example](../examples/qt)
  does both.
- An app with a window needs no more than this. The [GTK example](../examples/gtk) opens it from
  an action.
- [Files](../spec/files.md) and [access to part of an app](../spec/access.md) are optional parts of
  the specification.
