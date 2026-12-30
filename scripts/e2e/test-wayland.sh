#!/bin/sh
# Run the GTK widget tests (or a supplied command) on a private Wayland seat.
set -eu

default_mode=0
if [ "${1:-}" = "--scaling-css" ]; then
    shift
    default_mode=1
fi
if [ "$#" -eq 0 ]; then
    default_mode=1
    set -- cargo test -p rpmx-gui --features gtk --test gtk_widgets
fi

runtime=$(mktemp -d)
cleanup() {
    for sub in doc gvfs; do
        mp="$runtime/$sub"
        if [ -e "$mp" ]; then
            if command -v fusermount3 >/dev/null 2>&1; then
                fusermount3 -uz "$mp" 2>/dev/null || true
            elif command -v fusermount >/dev/null 2>&1; then
                fusermount -uz "$mp" 2>/dev/null || true
            fi
        fi
    done
    rm -rf -- "$runtime" 2>/dev/null || true
}
trap cleanup EXIT INT TERM
unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET DBUS_SESSION_BUS_ADDRESS AT_SPI_BUS_ADDRESS
export XDG_RUNTIME_DIR="$runtime" GSETTINGS_BACKEND=memory
export GDK_BACKEND=wayland GSK_RENDERER="${GSK_RENDERER:-cairo}" RPMX_REQUIRE_DISPLAY=1 RPMX_ISOLATED_DISPLAY=1
# The private session may have no system journal for dbus-broker.
export ATSPI_DBUS_IMPLEMENTATION="${ATSPI_DBUS_IMPLEMENTATION:-dbus-daemon}"
export RPMX_WAYLAND_SCALING_CSS="${RPMX_WAYLAND_SCALING_CSS:-$default_mode}"

# Start a new bus and compositor unconditionally. Keep the virtual keyboard
# connected for the entire test, without sending events to the desktop.
virtual_monitor="${RPMX_VIRTUAL_MONITOR:-1440x900}"
dbus-run-session -- mutter --wayland --headless --no-x11 --virtual-monitor "$virtual_monitor" -- \
    python3 -I -c '
import os
import shutil
import subprocess
import sys
import tempfile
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
    rc = subprocess.call(sys.argv[1:])
    if rc == 0 and os.environ.get("RPMX_WAYLAND_SCALING_CSS") == "1":
        cfg_home = tempfile.mkdtemp(prefix="rpmx-wayland-css-")
        try:
            gtk_dir = os.path.join(cfg_home, "gtk-4.0")
            os.makedirs(gtk_dir, exist_ok=True)
            with open(os.path.join(gtk_dir, "gtk.css"), "w", encoding="utf-8") as fh:
                fh.write("window { outline-style: none; }\n")
            env = os.environ.copy()
            env["XDG_CONFIG_HOME"] = cfg_home
            env["GDK_SCALE"] = "2"
            gui_bin = os.path.join("target", "debug", "rpmx-gui")
            if os.path.isfile(gui_bin) and os.access(gui_bin, os.X_OK):
                cmd = [gui_bin, "--headless-smoke", "--offline"]
            else:
                cmd = ["cargo", "run", "-p", "rpmx-gui", "--features", "gtk", "--", "--headless-smoke", "--offline"]
            rc = subprocess.call(cmd, env=env)
        finally:
            shutil.rmtree(cfg_home, ignore_errors=True)
    sys.exit(rc)
finally:
    call(path, session, "Stop")
' "$@"
