#!/bin/sh
# Run the GTK widget tests (or a supplied command) on a private Wayland seat.
set -eu

if [ "$#" -eq 0 ]; then
    set -- cargo test -p rpmx-gui --features gtk --test gtk_widgets
fi

runtime=$(mktemp -d)
trap 'rm -rf -- "$runtime"' EXIT
unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET DBUS_SESSION_BUS_ADDRESS AT_SPI_BUS_ADDRESS
export XDG_RUNTIME_DIR="$runtime" GSETTINGS_BACKEND=memory
export GDK_BACKEND=wayland GSK_RENDERER="${GSK_RENDERER:-cairo}" RPMX_REQUIRE_DISPLAY=1
# The private session may have no system journal for dbus-broker.
export ATSPI_DBUS_IMPLEMENTATION="${ATSPI_DBUS_IMPLEMENTATION:-dbus-daemon}"

# Start a new bus and compositor unconditionally. Keep the virtual keyboard
# connected for the entire test, without sending events to the desktop.
dbus-run-session -- mutter --wayland --headless --no-x11 --virtual-monitor 1440x900 -- \
    python3 -I -c '
import subprocess
import sys
from gi.repository import Gio, GLib

bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
name = "org.gnome.Mutter.RemoteDesktop"

def call(path, interface, method, args=None):
    return bus.call_sync(name, path, interface, method, args, None,
                         Gio.DBusCallFlags.NONE, 5000, None)

path, = call("/org/gnome/Mutter/RemoteDesktop", name, "CreateSession").unpack()
session = name + ".Session"
call(path, session, "Start")
try:
    # A Shift press and release before GTK starts makes Mutter expose wl_keyboard.
    for pressed in (True, False):
        call(path, session, "NotifyKeyboardKeycode", GLib.Variant("(ub)", (42, pressed)))
    sys.exit(subprocess.call(sys.argv[1:]))
finally:
    call(path, session, "Stop")
' "$@"
