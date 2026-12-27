#!/usr/bin/env python3
"""Timers, in GTK. Other programs start and list them through App Actions.

GApplication already takes the app ID and answers at the object path of the
specification, so `do_dbus_register` only adds one more interface there.
"""

import json
import math
import sys
import time
from pathlib import Path

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gio, GLib, Gtk  # noqa: E402

APP_ID = "org.example.Timer"
BROKER = "io.github.app_actions.Broker"
DATA = Path(__file__).resolve().parent.parent / "share/example-timer"


class Refusal(Exception):
    """An error of the specification, and the text the client reads."""

    def __init__(self, name, message):
        super().__init__(message)
        self.name = f"io.github.app_actions.Error.{name}"


class Timer(Gtk.Application):
    def __init__(self):
        super().__init__(application_id=APP_ID)
        self.timers = {}
        self.started = 0

    # App Actions

    def do_dbus_register(self, connection, path):
        interface = Gio.DBusNodeInfo.new_for_xml(
            (DATA / "io.github.app_actions.Provider1.xml").read_text()
        ).interfaces[0]
        connection.register_object(path, interface, self.on_call, None, None)
        return Gtk.Application.do_dbus_register(self, connection, path)

    def on_call(self, bus, sender, _path, _interface, method, parameters, call):
        def on_owner(bus, reply):
            try:
                (owner,) = bus.call_finish(reply).unpack()
            except GLib.Error:
                owner = None  # Nobody has the name.
            try:
                if sender != owner:
                    raise Refusal("Denied", "Only the App Actions broker may call")
                call.return_value(self.answer(method, parameters))
            except Refusal as refusal:
                call.return_dbus_error(refusal.name, str(refusal))

        bus.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetNameOwner",
            GLib.Variant("(s)", (BROKER,)),
            GLib.VariantType("(s)"),
            Gio.DBusCallFlags.NONE,
            -1,
            None,
            on_owner,
        )

    def answer(self, method, parameters):
        if method == "GetManifest":
            manifest = (DATA / f"{APP_ID}.json").read_text()
            return GLib.Variant("(s)", (manifest,))
        if method == "Cancel":
            # Every action here ends at once, so none is ever left to cancel.
            raise Refusal("NotFound", "No such invocation is running")
        _invocation, action, arguments, options = parameters.unpack()
        result = self.run_action(action, parse(arguments), options)
        return GLib.Variant("(a{sv})", (result,))

    def run_action(self, action, arguments, options):
        if action == "start-timer":
            check(arguments, {"minutes": is_minutes}, {"label": is_text})
            label = arguments.get("label", "Timer")
            timer = self.start(arguments["minutes"], label)
            return {
                "text": GLib.Variant("s", f"Started “{label}”"),
                "data": GLib.Variant("s", json.dumps({"id": timer})),
            }
        if action == "list-timers":
            check(arguments, {}, {})
            timers = [
                {"id": timer, "label": label, "seconds-left": left(end)}
                for timer, (label, end) in self.timers.items()
            ]
            lines = [f"{t['label']}: {t['seconds-left']} s left" for t in timers]
            return {
                "text": GLib.Variant("s", "\n".join(lines) or "No timer is running"),
                "data": GLib.Variant("s", json.dumps({"timers": timers})),
            }
        if action == "show-timers":
            check(arguments, {}, {})
            self.show(options.get("activation-token"))
            return {}
        raise Refusal("NotFound", f"There is no action “{action}”")

    # The app itself

    def start(self, minutes, label):
        self.started += 1
        timer = str(self.started)
        seconds = math.ceil(minutes * 60)
        self.timers[timer] = (label, time.monotonic() + seconds)
        self.hold()  # D-Bus may have started the app without a window.
        GLib.timeout_add_seconds(seconds, self.on_end, timer)
        self.refresh()
        return timer

    def on_end(self, timer):
        label, _ = self.timers.pop(timer)
        notification = Gio.Notification.new(label)
        notification.set_body("Time is up")
        self.send_notification(timer, notification)
        self.refresh()
        self.release()
        return GLib.SOURCE_REMOVE

    def do_activate(self):
        self.show(None)

    def show(self, token):
        window = self.props.active_window
        if window is None:
            window = Gtk.ApplicationWindow(
                application=self, title="Timers", default_width=320
            )
            box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12)
            for side in ("top", "bottom", "start", "end"):
                box.set_property(f"margin-{side}", 12)
            button = Gtk.Button(label="Start 5 Minutes")
            button.connect("clicked", lambda _: self.start(5, "Timer"))
            self.list = Gtk.Label()
            box.append(self.list)
            box.append(button)
            window.set_child(box)
            tick = GLib.timeout_add_seconds(1, self.refresh)
            window.connect("destroy", lambda _: GLib.source_remove(tick))
        if isinstance(token, str):
            window.set_startup_id(token)
        window.present()
        self.refresh()

    def refresh(self):
        if self.props.active_window:
            lines = [f"{label}: {left(end)} s" for label, end in self.timers.values()]
            self.list.set_label("\n".join(lines) or "No timer is running")
        return GLib.SOURCE_CONTINUE


def left(end):
    return max(0, math.ceil(end - time.monotonic()))


def parse(arguments):
    def refuse(_constant):
        raise ValueError

    try:
        # Python takes NaN and Infinity, which are not JSON.
        parsed = json.loads(arguments or "{}", parse_constant=refuse)
    except (ValueError, RecursionError):
        parsed = None
    if not isinstance(parsed, dict):
        raise Refusal("InvalidArguments", "The arguments are not a JSON object")
    return parsed


def check(arguments, required, optional):
    """The same rules as the `input` of the manifest."""
    known = required | optional
    for name in arguments.keys() - known.keys():
        raise Refusal("InvalidArguments", f"There is no argument “{name}”")
    for name in required.keys() - arguments.keys():
        raise Refusal("InvalidArguments", f"“{name}” is missing")
    for name, value in arguments.items():
        if not known[name](value):
            raise Refusal("InvalidArguments", f"“{name}” is not valid")


def is_minutes(value):
    # In Python `True` is an `int`.
    return type(value) in (int, float) and 0 < value <= 1440


def is_text(value):
    return isinstance(value, str) and len(value) <= 100


if __name__ == "__main__":
    sys.exit(Timer().run(sys.argv))
