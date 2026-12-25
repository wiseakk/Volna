"""Private Volna child. Gio exports MPRIS; stdin/out carry bounded app state and controls."""

import json
import math
import os
import sys
import time

from gi.repository import Gio, GLib

ROOT = "org.mpris.MediaPlayer2"
PLAYER = ROOT + ".Player"
PROPERTIES = "org.freedesktop.DBus.Properties"
OBJECT = "/org/mpris/MediaPlayer2"
NAME = ROOT + ".volna.instance" + sys.argv[1]
NO_TRACK = OBJECT + "/TrackList/NoTrack"
LOOPS = {"off": "None", "one": "Track", "all": "Playlist"}
ACTIONS = {"PlayPause": "play_pause", "Play": "play", "Pause": "pause", "Stop": "stop",
           "Next": "next", "Previous": "previous"}

ROOT_VALUES = {
    "Identity": ("s", "Volna"),
    "CanQuit": ("b", False),
    "CanRaise": ("b", False),
    "HasTrackList": ("b", False),
    "SupportedUriSchemes": ("as", []),
    "SupportedMimeTypes": ("as", []),
}
PLAYER_VALUES = {
    "PlaybackStatus": ("s", "Stopped"), "LoopStatus": ("s", "None"),
    "Rate": ("d", 1.0), "Shuffle": ("b", False), "Metadata": ("a{sv}", {}),
    "Volume": ("d", 1.0), "Position": ("x", 0), "MinimumRate": ("d", 1.0),
    "MaximumRate": ("d", 1.0), "CanGoNext": ("b", False), "CanGoPrevious": ("b", False),
    "CanPlay": ("b", False), "CanPause": ("b", False), "CanSeek": ("b", False),
    "CanControl": ("b", True),
}
WRITABLE = {"LoopStatus", "Rate", "Shuffle", "Volume"}


def properties_xml(values):
    return "".join(
        f'<property name="{name}" type="{kind}" access="{"readwrite" if name in WRITABLE else "read"}"/>'
        for name, (kind, _) in values.items()
    )


METHODS = "".join(f'<method name="{name}"/>' for name in ACTIONS)
INTROSPECTION = f"""
<node>
  <interface name="{ROOT}">
    <method name="Raise"/><method name="Quit"/>
    {properties_xml(ROOT_VALUES)}
  </interface>
  <interface name="{PLAYER}">
    {METHODS}
    <method name="Seek"><arg name="Offset" type="x" direction="in"/></method>
    <method name="SetPosition"><arg name="TrackId" type="o" direction="in"/>
      <arg name="Position" type="x" direction="in"/></method>
    <method name="OpenUri"><arg name="Uri" type="s" direction="in"/></method>
    <signal name="Seeked"><arg name="Position" type="x"/></signal>
    {properties_xml(PLAYER_VALUES)}
  </interface>
</node>"""


def variant(spec):
    return GLib.Variant(*spec)


class Service:
    def __init__(self):
        # The launcher provides a real session-bus address; no system bus and
        # no autolaunch of a desktop bus outside a session.
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION)
        self.loop = GLib.MainLoop()
        self.pending = bytearray()
        self.values = {name: variant(value) for name, value in PLAYER_VALUES.items()}
        self.track_id = NO_TRACK
        self.length = 0
        self.position = 0
        self.position_at = time.monotonic()
        xml = Gio.DBusNodeInfo.new_for_xml(INTROSPECTION)
        for interface in xml.interfaces:
            self.bus.register_object(OBJECT, interface, self.method, self.get, self.set)
        self.owner = Gio.bus_own_name_on_connection(
            self.bus, NAME, Gio.BusNameOwnerFlags.DO_NOT_QUEUE, None, lambda *_: self.loop.quit())
        GLib.io_add_watch(sys.stdin.fileno(), GLib.PRIORITY_DEFAULT,
                          GLib.IO_IN | GLib.IO_HUP | GLib.IO_ERR, self.read)
        # One small command per write. A wedged parent must not stall D-Bus.
        os.set_blocking(sys.stdout.fileno(), False)

    def send(self, command, **fields):
        data = (json.dumps({"command": command, **fields}, separators=(",", ":")) + "\n").encode()
        try:
            return os.write(sys.stdout.fileno(), data) == len(data)
        except BlockingIOError:
            return False
        except BrokenPipeError:
            self.loop.quit()
            return False

    def method(self, _bus, _sender, _path, iface, name, args, invocation):
        ok = True
        if iface == PLAYER and name in ACTIONS:
            ok = self.send(ACTIONS[name])
        elif iface == PLAYER and name == "Seek" and self.values["CanSeek"].unpack():
            ok = self.send("seek", micros=args.unpack()[0])
        elif iface == PLAYER and name == "SetPosition":
            track_id, position = args.unpack()
            if track_id == self.track_id and 0 <= position <= self.length:
                ok = self.send("set_position", id=track_id, micros=position)
        elif iface == PLAYER and name == "OpenUri":
            invocation.return_dbus_error("org.freedesktop.DBus.Error.NotSupported",
                                         "Volna does not accept external media URIs")
            return
        if ok:
            invocation.return_value(None)
        else:
            invocation.return_dbus_error("org.freedesktop.DBus.Error.LimitsExceeded",
                                         "Volna is temporarily busy")

    def get(self, _bus, _sender, _path, iface, name):
        if iface == ROOT:
            return variant(ROOT_VALUES[name])
        if name == "Position":
            return GLib.Variant("x", self.live_position())
        return self.values[name]

    def set(self, _bus, _sender, _path, iface, name, value):
        if iface != PLAYER:
            return False
        value = value.unpack()
        if name == "Rate":
            return value == 1.0
        if name == "Shuffle":
            return self.send("set_shuffle", shuffle=value)
        if name == "Volume" and math.isfinite(value):
            return self.send("set_volume", volume=max(0.0, min(1.0, value)))
        if name == "LoopStatus":
            mode = next((key for key, label in LOOPS.items() if label == value), None)
            return mode is not None and self.send("set_loop", mode=mode)
        return False

    def live_position(self):
        pos = self.position
        if self.values["PlaybackStatus"].unpack() == "Playing":
            pos += int((time.monotonic() - self.position_at) * 1_000_000)
        return min(pos, self.length) if self.length else pos

    def update(self, state):
        track = state["metadata"]
        metadata = {}
        track_id = NO_TRACK
        length = 0
        if track:
            track_id = track["id"]
            length = track["length"]
            metadata = {
                "mpris:trackid": GLib.Variant("o", track_id),
                "mpris:length": GLib.Variant("x", length),
                "xesam:title": GLib.Variant("s", track["title"]),
                "xesam:artist": GLib.Variant("as", [track["artist"]]),
                "xesam:album": GLib.Variant("s", track["album"]),
            }
            if art_url := track.get("art_url"):
                metadata["mpris:artUrl"] = GLib.Variant("s", art_url)
        previous = self.live_position()
        # Continuous position changes are deliberately not PropertiesChanged
        # events. Emit Seeked only on a same-track discontinuity.
        if (self.track_id == track_id != NO_TRACK
                and self.values["PlaybackStatus"].unpack() == state["status"]
                and abs(state["position"] - previous) > 400_000):
            self.bus.emit_signal(None, OBJECT, PLAYER, "Seeked",
                                 GLib.Variant("(x)", (state["position"],)))
        self.position = state["position"]
        self.position_at = time.monotonic()
        self.track_id, self.length = track_id, length
        current = {
            "PlaybackStatus": ("s", state["status"]), "Metadata": ("a{sv}", metadata),
            "CanPlay": ("b", state["can_play"]), "CanPause": ("b", state["can_pause"]),
            "CanSeek": ("b", state["can_seek"]), "CanGoNext": ("b", state["can_next"]),
            "CanGoPrevious": ("b", state["can_previous"]), "Volume": ("d", state["volume"]),
            "Shuffle": ("b", state["shuffle"]), "LoopStatus": ("s", LOOPS[state["repeat"]]),
        }
        changes = {}
        for name, value in current.items():
            value = variant(value)
            if not self.values[name].equal(value):
                self.values[name] = changes[name] = value
        if changes:
            self.bus.emit_signal(None, OBJECT, PROPERTIES, "PropertiesChanged",
                                 GLib.Variant("(sa{sv}as)", (PLAYER, changes, [])))

    def read(self, fd, condition):
        if not condition & GLib.IO_IN:
            self.loop.quit()
            return False
        data = os.read(fd, 4096)
        if not data:
            self.loop.quit()
            return False
        self.pending.extend(data)
        if len(self.pending) > 8192:
            self.loop.quit()
            return False
        while b"\n" in self.pending:
            frame, _, self.pending = self.pending.partition(b"\n")
            self.update(json.loads(frame))
        return True


service = Service()
try:
    service.loop.run()
finally:
    Gio.bus_unown_name(service.owner)
