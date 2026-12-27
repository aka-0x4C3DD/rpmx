"""Opaque-box E2E test harness for rpmx and rpmx-gui.

Provides isolated temporary workspaces, sanitized environments, flag-aware
mock backend executables, AppStream/tarball/AppImage fixture builders, and
strict frozen `v1` NDJSON + exit code validators.
"""

from __future__ import annotations

import gzip
import hashlib
import http.server
import io
import json
import os
import pwd
import re
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import tomllib
import unittest
import xml.etree.ElementTree as ET
import xml.sax.saxutils as saxutils
import zlib
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

PROJECT_ROOT = Path(__file__).resolve().parents[3]
FIXTURES_OS_RELEASE = PROJECT_ROOT / "tests" / "fixtures" / "os-release"
DEFAULT_RPMX_BIN = PROJECT_ROOT / "target" / "debug" / "rpmx"
DEFAULT_RPMX_GUI_BIN = PROJECT_ROOT / "target" / "debug" / "rpmx-gui"

RFC3339_UTC_RE = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z$")
VALID_V1_TYPES = frozenset(
    {"start", "item", "progress", "confirm-required", "warning", "error", "done"}
)
VALID_V1_KINDS = frozenset(
    {
        "distro",
        "package",
        "package-info",
        "installed-meta",
        "source",
        "history-entry",
        "config-entry",
        "diagnostics",
    }
)

SENSITIVE_HOST_ENV_KEYS = (
    "RPMX_OS_RELEASE",
    "RPMX_OSTREE_BOOTED",
    "RPMX_ROOT_RO",
    "RPMX_ASSUME_ROOT",
    "RPMX_PKEXEC",
    "PKEXEC_UID",
    "SUDO_USER",
    "PKEXEC_USER",
    "RPMX_ZYPP_HISTORY",
    "RPMX_CARGO_HOME",
    "CARGO_HOME",
    "RPMX_COPR_API",
    "RPMX_OBS_SEARCH_URL",
    "RPMX_OBS_REPO_BASE",
    "RPMX_CRATES_API",
    "RPMX_GITHUB_API",
    "RPMX_FLATHUB_API",
    "RPMX_CLI_BIN",
    "MOCK_BACKEND",
    "RPMX_CONFIG",
    "RPMX_USER_STATE_DB",
    "RPMX_SYSTEM_STATE_DB",
    "RPMX_USER_PREFIX",
    "RPMX_SYSTEM_PREFIX",
    "RPMX_APPIMAGE_DIR",
    "RPMX_EXTERNAL_APPIMAGE_DIRS",
    "RPMX_APPLICATIONS_DIR",
    "RPMX_LOG_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "HOME",
)


def resolve_rpmx_bin() -> Path:
    """Return the `rpmx` CLI binary path from `RPMX_BIN` or default target dir."""
    override = os.environ.get("RPMX_BIN", "").strip()
    return Path(override) if override else DEFAULT_RPMX_BIN


def resolve_rpmx_gui_bin() -> Path:
    """Return the `rpmx-gui` binary path from `RPMX_GUI_BIN` or default target dir."""
    override = os.environ.get("RPMX_GUI_BIN", "").strip()
    return Path(override) if override else DEFAULT_RPMX_GUI_BIN


def has_display() -> bool:
    """Return True when X11, Wayland, or GTK4 Broadway display is configured."""
    if os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY"):
        return True
    return (
        os.environ.get("GDK_BACKEND", "").strip().lower() == "broadway"
        and bool(os.environ.get("BROADWAY_DISPLAY", "").strip())
    )


_CONFIRM_REQUIRED_FIELDS = (
    "action",
    "source",
    "requires_elevation",
    "reboot_required",
    "summary",
    "changes",
)


@dataclass
class CommandResult:
    """Captured result and parsed `v1` NDJSON events from a CLI/GUI invocation."""

    returncode: int
    stdout: str
    stderr: str
    events: list[dict[str, Any]]

    def items(self, kind: str | None = None) -> list[dict[str, Any]]:
        """Return `item` events, optionally filtered by `kind`."""
        out: list[dict[str, Any]] = []
        for ev in self.events:
            if ev.get("type") == "item" and (kind is None or ev.get("kind") == kind):
                out.append(ev)
        return out

    def item_data(self, kind: str | None = None) -> list[dict[str, Any]]:
        """Return dictionary `data` payloads from matching `item` events."""
        return [ev["data"] for ev in self.items(kind) if isinstance(ev.get("data"), dict)]

    def done_event(self) -> dict[str, Any] | None:
        """Return the final `done` event, or None if absent."""
        for ev in reversed(self.events):
            if ev.get("type") == "done":
                return ev
        return None

    def error_events(self) -> list[dict[str, Any]]:
        """Return all `error` events emitted during the command."""
        return [ev for ev in self.events if ev.get("type") == "error"]

    def confirm_event(self) -> dict[str, Any] | None:
        """Return the first `confirm-required` event, or None if absent."""
        for ev in self.events:
            if ev.get("type") == "confirm-required":
                return ev
        return None


def _parse_v1_event_line(idx: int, line: str) -> dict[str, Any]:
    """Decode one NDJSON line and validate its common `v1` event envelope."""
    try:
        obj = json.loads(line)
    except json.JSONDecodeError as exc:
        raise AssertionError(f"Line {idx + 1} is not valid JSON: {line!r} ({exc})") from exc
    if not isinstance(obj, dict):
        raise AssertionError(f"Line {idx + 1} JSON is not an object: {obj!r}")
    if obj.get("event") != "v1":
        raise AssertionError(f"Line {idx + 1} missing/invalid event=='v1': {obj!r}")
    ts = obj.get("ts")
    if not isinstance(ts, str) or not RFC3339_UTC_RE.match(ts):
        raise AssertionError(f"Line {idx + 1} invalid RFC3339 UTC ts: {ts!r}")
    ev_type = obj.get("type")
    if ev_type not in VALID_V1_TYPES:
        raise AssertionError(f"Line {idx + 1} invalid event type: {ev_type!r}")
    return obj


def _validate_v1_item_event(idx: int, obj: dict[str, Any]) -> None:
    """Validate `kind` and `data` fields on a `v1` `item` event."""
    kind = obj.get("kind")
    if kind not in VALID_V1_KINDS:
        raise AssertionError(f"Line {idx + 1} unexpected item kind: {kind!r}")
    if "data" not in obj:
        raise AssertionError(f"Line {idx + 1} item missing 'data': {obj!r}")


def _validate_v1_confirm_event(obj: dict[str, Any]) -> None:
    """Validate required fields on a `v1` `confirm-required` event."""
    for req in _CONFIRM_REQUIRED_FIELDS:
        if req not in obj:
            raise AssertionError(f"confirm-required missing {req!r}: {obj!r}")


def _validate_v1_error_event(obj: dict[str, Any]) -> None:
    """Validate non-empty string `code` and `message` on a `v1` `error` event."""
    for req in ("code", "message"):
        if not isinstance(obj.get(req), str) or not obj[req]:
            raise AssertionError(f"error event missing {req!r}: {obj!r}")


def _validate_v1_event_payload(idx: int, obj: dict[str, Any]) -> None:
    """Validate type-specific payload fields for a parsed `v1` event."""
    ev_type = obj.get("type")
    if ev_type == "item":
        _validate_v1_item_event(idx, obj)
    elif ev_type == "confirm-required":
        _validate_v1_confirm_event(obj)
    elif ev_type == "error":
        _validate_v1_error_event(obj)


def _validate_v1_start_events(events: list[dict[str, Any]], expect_start: bool) -> None:
    """Validate presence, count, and ordering of `start` events."""
    starts = [e for e in events if e.get("type") == "start"]
    if not expect_start:
        if starts:
            raise AssertionError(
                f"Expected 0 'start' events in elevated-worker mode, got {len(starts)}"
            )
        return
    if len(starts) != 1:
        raise AssertionError(f"Expected exactly 1 'start' event, got {len(starts)}: {events!r}")
    if events[0].get("type") != "start":
        raise AssertionError(f"First event must be 'start', got {events[0].get('type')!r}")


def _validate_v1_done_flags(done: dict[str, Any], returncode: int) -> None:
    """Validate boolean flags and `exit_code` parity on a `done` event."""
    if not isinstance(done.get("ok"), bool):
        raise AssertionError(f"'done.ok' must be bool: {done!r}")
    if done.get("exit_code") != returncode:
        raise AssertionError(
            f"'done.exit_code' ({done.get('exit_code')!r}) != process returncode ({returncode})"
        )
    if not isinstance(done.get("staged"), bool):
        raise AssertionError(f"'done.staged' must be bool: {done!r}")
    if not isinstance(done.get("reboot_required"), bool):
        raise AssertionError(f"'done.reboot_required' must be bool: {done!r}")


def _validate_v1_done_outcome(
    done: dict[str, Any], events: list[dict[str, Any]], returncode: int
) -> None:
    """Validate `done.ok` against emitted `error` events and success exit codes."""
    has_errors = any(e.get("type") == "error" for e in events)
    if has_errors and done["ok"] is not False:
        raise AssertionError(f"'done.ok' must be False when error event present: {done!r}")
    if returncode in (0, 10) and done["ok"] is not True:
        raise AssertionError(f"'done.ok' must be True for rc={returncode}: {done!r}")


def _validate_v1_done_event(events: list[dict[str, Any]], returncode: int) -> None:
    """Validate count, position, and consistency of the terminal `done` event."""
    dones = [e for e in events if e.get("type") == "done"]
    if len(dones) != 1:
        raise AssertionError(f"Expected exactly 1 'done' event, got {len(dones)}: {events!r}")
    if events[-1].get("type") != "done":
        raise AssertionError(f"Last event must be 'done', got {events[-1].get('type')!r}")
    _validate_v1_done_flags(dones[0], returncode)
    _validate_v1_done_outcome(dones[0], events, returncode)


def validate_v1_ndjson(
    stdout: str,
    returncode: int,
    *,
    expect_done: bool = True,
    expect_start: bool = True,
) -> list[dict[str, Any]]:
    """Parse and strictly validate frozen `v1` NDJSON stdout lines."""
    lines = [line for line in stdout.splitlines() if line.strip()]
    if not lines:
        raise AssertionError(f"Expected non-empty v1 NDJSON stdout (rc={returncode})")

    events: list[dict[str, Any]] = []
    for idx, line in enumerate(lines):
        obj = _parse_v1_event_line(idx, line)
        _validate_v1_event_payload(idx, obj)
        events.append(obj)

    _validate_v1_start_events(events, expect_start)
    if expect_done:
        _validate_v1_done_event(events, returncode)
    return events


def assert_verified_field(pkg_data: dict[str, Any], expected: bool | None) -> None:
    """Assert `PackageSummary::verified` contract (`true`, `false`, or omitted)."""
    if expected is None:
        if "verified" in pkg_data:
            raise AssertionError(
                f"Expected 'verified' key to be omitted when unknown/offline, got {pkg_data!r}"
            )
        return
    if "verified" not in pkg_data:
        raise AssertionError(f"Expected 'verified'={expected!r} in package data, got {pkg_data!r}")
    val = pkg_data["verified"]
    if not isinstance(val, bool) or val is not expected:
        raise AssertionError(
            f"Expected 'verified' to be strictly bool {expected!r}, got {val!r} in {pkg_data!r}"
        )


def assert_text_verified_badge(stdout: str, pkg_name: str, expect_verified: bool) -> None:
    """Assert `rpmx search` text line for `pkg_name` visibly marks verified iff `expect_verified`."""
    line_re = re.compile(rf"^\s*{re.escape(pkg_name)}(?:\s|$)")
    matching_lines = [line for line in stdout.splitlines() if line_re.match(line)]
    if not matching_lines:
        raise AssertionError(f"Package {pkg_name!r} not found in text output:\n{stdout}")
    if expect_verified:
        missing = [line for line in matching_lines if "[verified]" not in line.lower()]
        if missing:
            raise AssertionError(
                f"Expected '[verified]' indicator on line(s) for {pkg_name!r}, missing on:\n"
                + "\n".join(missing)
            )
    else:
        bad = [line for line in matching_lines if "[verified]" in line.lower()]
        if bad:
            raise AssertionError(
                f"Unexpected '[verified]' indicator on unverified/unknown package {pkg_name!r}:\n"
                + "\n".join(bad)
            )


MOCK_DISPATCHER_PY = r'''import json
import os
import re
import sys

MOCK_DIR = os.path.dirname(os.path.abspath(__file__))
SCENARIO_PATH = os.path.join(MOCK_DIR, "scenario.json")
LOG_PATH = os.path.join(MOCK_DIR, "invocations.log")


def load_scenario():
    if os.path.isfile(SCENARIO_PATH):
        with open(SCENARIO_PATH, "r", encoding="utf-8") as fh:
            return json.load(fh)
    return {}


def log_invocation(prog, argv):
    tracked = {}
    for k, v in os.environ.items():
        if k.startswith("RPMX_") or k.startswith("PKEXEC_") or k in (
            "MOCK_BACKEND",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "HOME",
        ):
            tracked[k] = v
    rec = {"program": prog, "argv": argv, "env": tracked}
    with open(LOG_PATH, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(rec) + "\n")


def extract_columns(argv):
    for i, a in enumerate(argv):
        if a.startswith("--columns="):
            return a.split("=", 1)[1].split(",")
        if a == "--columns" and i + 1 < len(argv):
            return argv[i + 1].split(",")
    return ["application:f", "name:f", "version:f", "description:f"]


def format_flatpak_row(entry, cols):
    mapping = {
        "application": entry.get("id", ""),
        "name": entry.get("name", entry.get("id", "")),
        "version": entry.get("version", "1.0"),
        "description": entry.get("summary", ""),
        "remotes": entry.get("remotes") or entry.get("origin") or "flathub",
        "origin": entry.get("origin") or entry.get("remotes") or "flathub",
        "commit": entry.get("commit", "a" * 64),
    }
    vals = []
    for col in cols:
        key = col.split(":", 1)[0].strip().lower()
        vals.append(str(mapping.get(key, "")))
    return "\t".join(vals)


def handle_flatpak(argv, sc):
    fp = sc.get("flatpak", {})
    if fp.get("sleep_secs"):
        import time
        time.sleep(float(fp["sleep_secs"]))
    if "search" in argv:
        if "search_exit" in fp:
            sys.stderr.write(fp.get("search_stderr", ""))
            return int(fp["search_exit"])
        cols = extract_columns(argv)
        for row in fp.get("search_rows", []):
            sys.stdout.write(format_flatpak_row(row, cols) + "\n")
        return 0
    if "remote-ls" in argv:
        cols = extract_columns(argv)
        rows = fp.get("updates_rows", []) if "--updates" in argv else fp.get("remote_ls_rows", [])
        for row in rows:
            sys.stdout.write(format_flatpak_row(row, cols) + "\n")
        return 0
    if "list" in argv:
        cols = extract_columns(argv)
        target_scope = "system" if "--system" in argv else "user"
        for row in fp.get("installed_rows", []):
            if row.get("scope", "user") == target_scope:
                sys.stdout.write(format_flatpak_row(row, cols) + "\n")
        return 0
    if "info" in argv:
        if "--show-commit" in argv:
            sys.stdout.write(fp.get("commit", "a" * 64) + "\n")
            return 0
        target = argv[-1] if argv else ""
        for row in fp.get("installed_rows", []) + fp.get("search_rows", []):
            if row.get("id") == target:
                sys.stdout.write(
                    f"ID: {row['id']}\nVersion: {row.get('version', '1.0')}\n"
                    f"Origin: {row.get('origin', 'flathub')}\n"
                    f"Description: {row.get('summary', '')}\n"
                )
                return 0
        sys.stderr.write(f"error: {target} not installed\n")
        return 1
    if "remotes" in argv:
        has_cols = any(a == "--columns" or a.startswith("--columns=") for a in argv)
        cols = extract_columns(argv) if has_cols else ["name:f", "title:f", "url:f", "options:f"]
        default_remotes = [
            {
                "name": "flathub",
                "title": "Flathub",
                "url": "https://dl.flathub.org/repo/",
                "options": "user",
            }
        ]
        for r in fp.get("remotes", default_remotes):
            rmap = {
                "name": r["name"],
                "title": r.get("title", r["name"]),
                "url": r.get("url", "https://dl.flathub.org/repo/"),
                "options": r.get("options", "user"),
            }
            vals = [str(rmap.get(c.split(":", 1)[0].strip().lower(), "")) for c in cols]
            sys.stdout.write("\t".join(vals) + "\n")
        return 0
    if "uninstall" in argv:
        if "--unused" in argv:
            if "--noninteractive" in argv or "-y" in argv:
                sys.stdout.write(fp.get("unused_apply_stdout", fp.get("unused_stdout", "")))
                sys.stderr.write(fp.get("unused_stderr", ""))
                return int(fp.get("unused_apply_exit", 0))
            sys.stdout.write(fp.get("unused_stdout", ""))
            sys.stderr.write(fp.get("unused_stderr", ""))
            return int(fp.get("unused_exit", 0))
        if fp.get("uninstall_exit"):
            sys.stderr.write(fp.get("uninstall_stderr", ""))
            return int(fp["uninstall_exit"])
    return int(fp.get("default_exit", 0))


def handle_rpm_ostree(argv, sc):
    ro = sc.get("rpm_ostree", {})
    if ro.get("sleep_secs"):
        import time
        time.sleep(float(ro["sleep_secs"]))
    if argv and argv[0] == "status":
        if "status_raw" in ro:
            sys.stdout.write(ro["status_raw"])
            return int(ro.get("status_exit", 0))
        status = ro.get("status_json", {"deployments": []})
        sys.stdout.write(json.dumps(status))
        return int(ro.get("status_exit", 0))
    if argv and argv[0] == "override":
        sys.stdout.write(ro.get("override_stdout", ""))
        sys.stderr.write(ro.get("override_stderr", ""))
        return int(ro.get("override_exit", 0))
    if "upgrade" in argv and "--check" in argv:
        if "check_exit" in ro:
            sys.stdout.write(ro.get("check_stdout", ""))
            sys.stderr.write(ro.get("check_stderr", ""))
            return int(ro["check_exit"])
        sys.stdout.write(ro.get("check_stdout", ""))
        return 77 if not ro.get("check_stdout") else 0
    if "upgrade" in argv and "--preview" in argv:
        sys.stdout.write(ro.get("preview_stdout", ""))
        sys.stderr.write(ro.get("preview_stderr", ""))
        return int(ro.get("preview_exit", 77 if not ro.get("preview_stdout") else 0))
    if "upgrade" in argv:
        sys.stdout.write(ro.get("upgrade_stdout", ""))
        sys.stderr.write(ro.get("upgrade_stderr", ""))
        return int(ro.get("upgrade_exit", 0))
    if "uninstall" in argv:
        sys.stdout.write(ro.get("uninstall_stdout", ""))
        sys.stderr.write(ro.get("uninstall_stderr", ""))
        return int(ro.get("uninstall_exit", 0))
    if "install" in argv:
        sys.stdout.write(ro.get("install_stdout", ""))
        sys.stderr.write(ro.get("install_stderr", ""))
        return int(ro.get("install_exit", 0))
    if "rollback" in argv:
        sys.stdout.write(ro.get("rollback_stdout", ""))
        sys.stderr.write(ro.get("rollback_stderr", ""))
        return int(ro.get("rollback_exit", 0))
    return int(ro.get("default_exit", 0))


def handle_dnf(prog, argv, sc):
    dnf = sc.get(prog, sc.get("dnf", {}))
    if dnf.get("sleep_secs"):
        import time
        time.sleep(float(dnf["sleep_secs"]))
    # Strip leading -C / --setopt=...
    pos = [a for a in argv if not a.startswith("-")]
    sub = pos[0] if pos else ""
    if sub == "search":
        if "search_exit" in dnf and int(dnf["search_exit"]) != 0:
            sys.stderr.write(dnf.get("search_stderr", "search failed\n"))
            return int(dnf["search_exit"])
        for row in dnf.get("search_rows", []):
            name = row["name"]
            arch = row.get("arch", "x86_64")
            summary = row.get("summary", "")
            sys.stdout.write(f"{name}.{arch} : {summary}\n")
        return 0
    if sub == "repoquery":
        if "-C" in argv and dnf.get("offline_repoquery_exit") is not None:
            sys.stderr.write(dnf.get("offline_repoquery_stderr", "Cache-only enabled but no cache\n"))
            return int(dnf["offline_repoquery_exit"])
        if "--userinstalled" in argv and "userinstalled_exit" in dnf and int(dnf["userinstalled_exit"]) != 0:
            sys.stderr.write(dnf.get("userinstalled_stderr", "userinstalled failed\n"))
            return int(dnf["userinstalled_exit"])
        if dnf.get("repoquery_exit") is not None and int(dnf["repoquery_exit"]) != 0:
            sys.stderr.write(dnf.get("repoquery_stderr", "repoquery failed\n"))
            return int(dnf["repoquery_exit"])
        rq_rows = (
            dnf["userinstalled_rows"]
            if "--userinstalled" in argv and "userinstalled_rows" in dnf
            else dnf.get("repoquery_rows", dnf.get("search_rows", []))
        )
        for row in rq_rows:
            name = row["name"]
            repoid = row.get("repoid", row.get("repo", "fedora"))
            ver = row.get("version", "1.0-1.fc41")
            arch = row.get("arch", "x86_64")
            qf = ""
            for i, a in enumerate(argv):
                if a.startswith("--qf=") or a.startswith("--queryformat="):
                    qf = a.split("=", 1)[1]
                elif a in ("--qf", "--queryformat") and i + 1 < len(argv):
                    qf = argv[i + 1]
            if qf:
                out_line = (
                    qf.replace("%{name}", name)
                    .replace("%{NAME}", name)
                    .replace("%{repoid}", repoid)
                    .replace("%{REPOID}", repoid)
                    .replace("%{from_repo}", repoid)
                    .replace("%{version}", ver.split("-", 1)[0])
                    .replace("%{release}", ver.split("-", 1)[1] if "-" in ver else "1.fc41")
                    .replace("%{arch}", arch)
                    .replace("\\n", "\n")
                    .replace("\\t", "\t")
                )
                if not out_line.endswith("\n"):
                    out_line += "\n"
                sys.stdout.write(out_line)
            else:
                sys.stdout.write(f"{name}\t{repoid}\n")
        return 0
    if sub == "copr":
        if "copr_exit" in dnf and int(dnf["copr_exit"]) != 0:
            sys.stderr.write(dnf.get("copr_stderr", ""))
            return int(dnf["copr_exit"])
        for repo in dnf.get("copr_list", []):
            sys.stdout.write(f"{repo}\n")
        return 0
    if sub == "provides":
        if dnf.get("provides_exit"):
            sys.stderr.write(dnf.get("provides_stderr", ""))
            return int(dnf["provides_exit"])
        for row in dnf.get("provides_rows", []):
            sys.stdout.write(f"{row['nevra']} : {row.get('summary', '')}\n")
        return 0
    if sub == "repolist":
        for r in dnf.get("repolist", ["fedora Fedora 41 enabled", "updates Fedora 41 Updates enabled"]):
            sys.stdout.write(r + "\n")
        return 0
    if sub == "info":
        for line in dnf.get("info_lines", []):
            sys.stdout.write(line + "\n")
        return int(dnf.get("info_exit", 0 if dnf.get("info_lines") else 1))
    if sub == "list":
        for line in dnf.get("list_lines", []):
            sys.stdout.write(line + "\n")
        return 0
    if sub == "history":
        for line in dnf.get("history_lines", []):
            sys.stdout.write(line + "\n")
        return 0
    if sub == "autoremove":
        if "--assumeno" in argv:
            sys.stdout.write(dnf.get("autoremove_plan_stdout", "Nothing to do.\n"))
            sys.stderr.write(dnf.get("autoremove_plan_stderr", ""))
            return int(dnf.get("autoremove_plan_exit", 0))
        sys.stdout.write(dnf.get("autoremove_stdout", ""))
        sys.stderr.write(dnf.get("autoremove_stderr", ""))
        return int(dnf.get("autoremove_exit", 0))
    if sub in ("install", "remove", "upgrade"):
        if "--assumeno" in argv:
            sys.stdout.write(dnf.get("plan_stdout", "Operation aborted.\n"))
            return int(dnf.get("plan_exit", 1))
        if dnf.get(f"{sub}_stdout"):
            sys.stdout.write(dnf[f"{sub}_stdout"])
        if dnf.get(f"{sub}_stderr"):
            sys.stderr.write(dnf[f"{sub}_stderr"])
        return int(dnf.get(f"{sub}_exit", 0))
    return int(dnf.get("default_exit", 0))


def handle_zypper(argv, sc):
    zy = sc.get("zypper", {})
    if "--xmlout" in argv and "lr" in argv:
        repos = zy.get("repos", [])
        sys.stdout.write('<?xml version="1.0" encoding="UTF-8"?>\n<stream>\n<repo-list>\n')
        for r in repos:
            alias = r.get("alias", r.get("name", "repo"))
            name = r.get("name", alias)
            enabled = "1" if r.get("enabled", True) else "0"
            url = r.get("url", "https://download.opensuse.org/tumbleweed/repo/oss/")
            sys.stdout.write(
                f'<repo alias="{alias}" name="{name}" enabled="{enabled}">'
                f'<url>{url}</url></repo>\n'
            )
        sys.stdout.write("</repo-list>\n</stream>\n")
        return int(zy.get("lr_exit", 0))
    if "--xmlout" in argv and ("se" in argv or "search" in argv):
        if zy.get("se_exit") is not None and int(zy["se_exit"]) not in (0, 100, 106):
            sys.stderr.write(zy.get("se_stderr", ""))
            return int(zy["se_exit"])
        solvables = zy.get("solvables", [])
        # Filter by -r <repo> if passed (e.g. ObsProvider)
        repo_filter = None
        if "-r" in argv:
            idx = argv.index("-r")
            if idx + 1 < len(argv):
                repo_filter = argv[idx + 1]
        sys.stdout.write('<?xml version="1.0" encoding="UTF-8"?>\n<stream>\n<search-result version="0.0"><solvable-list>\n')
        for s in solvables:
            repo_name = s.get("repository", s.get("repo", "repo-oss"))
            if repo_filter and repo_name != repo_filter:
                continue
            status = s.get("status", "not-installed")
            edition = s.get("edition", "1.0-1.1")
            summary = s.get("summary", "")
            sys.stdout.write(
                f'<solvable status="{status}" name="{s["name"]}" kind="package" '
                f'edition="{edition}" arch="{s.get("arch", "x86_64")}" '
                f'repository="{repo_name}" summary="{summary}"/>\n'
            )
        sys.stdout.write("</solvable-list></search-result>\n</stream>\n")
        return int(zy.get("se_exit", 0))
    if "--xmlout" in argv and "lu" in argv:
        sys.stdout.write('<?xml version="1.0" encoding="UTF-8"?>\n<stream><update-status><update-list>\n')
        for u in zy.get("updates", []):
            sys.stdout.write(
                f'<update name="{u["name"]}" edition="{u.get("edition", "2.0-1.1")}" '
                f'summary="{u.get("summary", "")}"/>\n'
            )
        sys.stdout.write("</update-list></update-status></stream>\n")
        return int(zy.get("lu_exit", 0))
    if "packages" in argv:
        if "--unneeded" in argv and "--xmlout" in argv:
            sys.stdout.write(zy.get("unneeded_xml", "<stream><package-list/></stream>\n"))
            sys.stderr.write(zy.get("unneeded_stderr", ""))
            return int(zy.get("unneeded_exit", 0))
        if "--installed-only" in argv:
            sys.stdout.write(zy.get("packages_installed_stdout", ""))
            sys.stderr.write(zy.get("packages_installed_stderr", ""))
            return int(zy.get("packages_installed_exit", 0))
    if "--xmlout" in argv and "rm" in argv and "--dry-run" in argv:
        if zy.get("rm_dry_run_exit") is not None:
            sys.stdout.write(zy.get("rm_dry_run_stdout", ""))
            sys.stderr.write(zy.get("rm_dry_run_stderr", ""))
            return int(zy["rm_dry_run_exit"])
        if "rm_dry_run_xml" in zy:
            sys.stdout.write(zy["rm_dry_run_xml"])
            return 0
    if "rm" in argv and "-y" in argv and any(k in zy for k in ("rm_exit", "rm_stdout", "rm_stderr")):
        sys.stdout.write(zy.get("rm_stdout", ""))
        sys.stderr.write(zy.get("rm_stderr", ""))
        return int(zy.get("rm_exit", 0))
    if "--dry-run" in argv and zy.get("dry_run_exit") is not None:
        sys.stderr.write(zy.get("dry_run_stderr", ""))
        return int(zy["dry_run_exit"])
    return int(zy.get("default_exit", 0))


def handle_snapper(argv, sc):
    sn = sc.get("snapper", {})
    if "--csvout" in argv and "list" in argv:
        if "csv" in sn:
            sys.stdout.write(sn["csv"])
            return int(sn.get("list_exit", 0))
        rows = sn.get("rows", [])
        sys.stdout.write("config,subvolume,#,type,pre-#,date,user,cleanup,description,userdata\n")
        for r in rows:
            sys.stdout.write(
                f"root,/,{r['id']},{r.get('type', 'single')},{r.get('pre', '')},"
                f"{r.get('date', '2026-12-01 12:00:00')},root,{r.get('cleanup', 'number')},"
                f"{r.get('description', 'snapshot')},\n"
            )
        return int(sn.get("list_exit", 0))
    return int(sn.get("default_exit", 0))


def handle_tu(argv, sc):
    tu = sc.get("transactional_update", {})
    sys.stdout.write(tu.get("stdout", ""))
    sys.stderr.write(tu.get("stderr", ""))
    return int(tu.get("exit", 0))


def handle_curl(argv, sc):
    cu = sc.get("curl", {})
    url = argv[-1] if argv else ""
    for a in argv:
        if a.startswith("http://") or a.startswith("https://"):
            url = a
    if cu.get("fail_all"):
        sys.stderr.write(cu.get("fail_stderr", "curl: (22) The requested URL returned error: 503\n"))
        return int(cu.get("fail_exit", 22))
    routes = cu.get("routes", {})
    for pattern, resp in routes.items():
        if pattern in url:
            if isinstance(resp, dict) and "exit" in resp:
                if resp.get("stderr"):
                    sys.stderr.write(resp["stderr"])
                if resp.get("stdout"):
                    sys.stdout.write(resp["stdout"])
                return int(resp["exit"])
            # Support -o <path>
            if "-o" in argv:
                out_path = argv[argv.index("-o") + 1]
                payload = resp if isinstance(resp, str) else json.dumps(resp)
                with open(out_path, "w", encoding="utf-8") as fh:
                    fh.write(payload)
            else:
                sys.stdout.write(resp if isinstance(resp, str) else json.dumps(resp))
            return 0
    if cu.get("default_body") is not None:
        body = cu["default_body"]
        sys.stdout.write(body if isinstance(body, str) else json.dumps(body))
        return 0
    sys.stderr.write(f"curl: mock route not found for {url}\n")
    return 22


def handle_rpm(argv, sc):
    rp = sc.get("rpm", {})
    if "--whatprovides" in argv:
        for line in rp.get("whatprovides_lines", []):
            sys.stdout.write(line + "\n")
        return int(rp.get("whatprovides_exit", 0 if rp.get("whatprovides_lines") else 1))
    if "-qa" in argv:
        sys.stdout.write(rp.get("qa_stdout", ""))
        return int(rp.get("qa_exit", 0))
    if "--whatrequires" in argv:
        sys.stdout.write(rp.get("whatrequires_stdout", ""))
        sys.stderr.write(rp.get("whatrequires_stderr", ""))
        return int(rp.get("whatrequires_exit", 0))
    if "-qp" in argv:
        sys.stdout.write(rp.get("qp_stdout", ""))
        return int(rp.get("qp_exit", 0))
    if "-q" in argv and "--" in argv:
        target = argv[argv.index("--") + 1] if argv.index("--") + 1 < len(argv) else ""
        q_map = rp.get("q_map", {})
        if target in q_map:
            sys.stdout.write(q_map[target])
            return 0
        if "q_stdout" in rp:
            sys.stdout.write(rp["q_stdout"])
            return int(rp.get("q_exit", 0))
        return int(rp.get("q_exit", 1))
    return int(rp.get("default_exit", 0))


def handle_pkexec(argv, sc):
    pk = sc.get("pkexec", {})
    if pk.get("exit") is not None:
        sys.stderr.write(pk.get("stderr", "Dismissed\n"))
        return int(pk["exit"])
    if not argv:
        sys.stderr.write("pkexec: missing command\n")
        return 127
    if len(argv) > 1 and argv[1] == "--elevated-worker":
        # Match the Rust fixtures. The process stays unprivileged in the mock directory.
        os.environ["RPMX_ASSUME_ROOT"] = "1"
    os.execvp(argv[0], argv)


def main():
    prog = sys.argv[1]
    argv = sys.argv[2:]
    sc = load_scenario()
    log_invocation(prog, argv)
    if prog == "flatpak":
        rc = handle_flatpak(argv, sc)
    elif prog == "rpm-ostree":
        rc = handle_rpm_ostree(argv, sc)
    elif prog in ("dnf", "dnf5"):
        rc = handle_dnf(prog, argv, sc)
    elif prog == "zypper":
        rc = handle_zypper(argv, sc)
    elif prog == "snapper":
        rc = handle_snapper(argv, sc)
    elif prog == "transactional-update":
        rc = handle_tu(argv, sc)
    elif prog == "curl":
        rc = handle_curl(argv, sc)
    elif prog == "rpm":
        rc = handle_rpm(argv, sc)
    elif prog == "pkexec":
        rc = handle_pkexec(argv, sc)
    elif prog == "cargo-binstall":
        cb = sc.get("cargo_binstall", {})
        sys.stdout.write(cb.get("stdout", ""))
        sys.stderr.write(cb.get("stderr", ""))
        rc = int(cb.get("exit", 0))
    else:
        rc = 0
    sys.exit(rc)


if __name__ == "__main__":
    main()
'''


def _format_appstream_icons(icons: list[dict[str, Any]]) -> list[str]:
    """Render AppStream `<icon>` XML lines for one component."""
    lines: list[str] = []
    for icon in icons:
        itype = saxutils.quoteattr(str(icon.get("type", "stock")))
        attrs = [f"type={itype}"]
        if icon.get("width") is not None:
            attrs.append(f'width={saxutils.quoteattr(str(icon["width"]))}')
        if icon.get("height") is not None:
            attrs.append(f'height={saxutils.quoteattr(str(icon["height"]))}')
        lines.append(f"    <icon {' '.join(attrs)}>{saxutils.escape(str(icon['value']))}</icon>\n")
    return lines


def _format_appstream_categories(categories: list[str]) -> list[str]:
    """Render AppStream `<categories>` XML lines when non-empty."""
    if not categories:
        return []
    lines = ["    <categories>\n"]
    for cat in categories:
        lines.append(f"      <category>{saxutils.escape(str(cat))}</category>\n")
    lines.append("    </categories>\n")
    return lines


def _format_appstream_custom(comp: dict[str, Any]) -> list[str]:
    """Render AppStream `<custom>` entries including `verified` when present."""
    custom = dict(comp.get("custom", {}))
    if "verified" in comp:
        val = comp["verified"]
        if isinstance(val, bool):
            custom["flathub::verification::verified"] = "true" if val else "false"
        elif val is not None:
            custom["flathub::verification::verified"] = str(val)
    if not custom:
        return []
    lines = ["    <custom>\n"]
    for k, v in custom.items():
        lines.append(f'      <value key={saxutils.quoteattr(k)}>{saxutils.escape(str(v))}</value>\n')
    lines.append("    </custom>\n")
    return lines


def _format_appstream_component(comp: dict[str, Any]) -> str:
    """Render one AppStream `<component>` XML element."""
    cid = saxutils.escape(comp["id"])
    cname = saxutils.escape(comp.get("name", comp["id"]))
    csum = saxutils.escape(comp.get("summary", ""))
    ctype = saxutils.quoteattr(str(comp.get("type", "desktop-application")))
    parts = [
        f"  <component type={ctype}>\n"
        f"    <id>{cid}</id>\n"
        f"    <name>{cname}</name>\n"
        f"    <summary>{csum}</summary>\n"
    ]
    if comp.get("pkgname"):
        parts.append(f"    <pkgname>{saxutils.escape(str(comp['pkgname']))}</pkgname>\n")
    if comp.get("launchable"):
        parts.append(
            f'    <launchable type="desktop-id">{saxutils.escape(str(comp["launchable"]))}</launchable>\n'
        )
    parts.extend(_format_appstream_icons(comp.get("icons", [])))
    parts.extend(_format_appstream_categories(comp.get("categories", [])))
    parts.extend(_format_appstream_custom(comp))
    parts.append("  </component>\n")
    return "".join(parts)


def _build_appstream_xml_bytes(components: list[dict[str, Any]], *, truncated: bool) -> bytes:
    """Serialize AppStream `<components>` XML bytes with optional truncation."""
    chunks = ['<?xml version="1.0" encoding="UTF-8"?>\n<components version="0.14">\n']
    chunks.extend(_format_appstream_component(comp) for comp in components)
    if not truncated:
        chunks.append("</components>\n")
    xml_bytes = "".join(chunks).encode("utf-8")
    if truncated:
        return xml_bytes[: max(10, len(xml_bytes) // 2)]
    return xml_bytes


def _atspi_walk_nodes(node: Any, depth: int = 0) -> list[Any]:
    """Collect reachable AT-SPI accessible nodes up to bounded depth and breadth."""
    out: list[Any] = []
    if node is None or depth > 40:
        return out
    out.append(node)
    for idx in range(min(node.get_child_count(), 80)):
        out.extend(_atspi_walk_nodes(node.get_child_at_index(idx), depth + 1))
    return out


def _atspi_collect_labels(node: Any, depth: int = 0) -> list[tuple[str, str]]:
    """Collect `(role_name, name)` pairs from an AT-SPI subtree."""
    labels: list[tuple[str, str]] = []
    if node is None or depth > 20:
        return labels
    name = (node.get_name() or "").strip()
    if name:
        labels.append((node.get_role_name(), name))
    for idx in range(min(node.get_child_count(), 60)):
        labels.extend(_atspi_collect_labels(node.get_child_at_index(idx), depth + 1))
    return labels


def _wait_for_atspi_app(atspi_mod: Any, pid: int, deadline: float) -> Any:
    """Poll the AT-SPI desktop tree until `pid` registers an accessible app."""
    while time.monotonic() < deadline:
        desktop = atspi_mod.get_desktop(0)
        for idx in range(desktop.get_child_count()):
            child = desktop.get_child_at_index(idx)
            if child and child.get_process_id() == pid:
                return child
        time.sleep(0.15)
    raise AssertionError("rpmx-gui did not register on AT-SPI desktop")


def _try_click_atspi_button(app: Any, button_substr: str) -> bool:
    """Attempt to press the first push button whose name contains `button_substr`."""
    for node in _atspi_walk_nodes(app):
        if node.get_role_name() != "push button":
            continue
        if button_substr not in (node.get_name() or ""):
            continue
        act = node.get_action_iface()
        if act is not None:
            act.do_action(0)
            return True
    return False


def _atspi_click_button(app: Any, button_substr: str, deadline: float) -> None:
    """Retry clicking an AT-SPI push button matching `button_substr` until `deadline`."""
    while time.monotonic() < deadline:
        if _try_click_atspi_button(app, button_substr):
            return
        time.sleep(0.15)


def _atspi_collect_target_rows(
    app: Any,
    target_names: tuple[str, ...],
    deadline: float,
) -> dict[str, list[tuple[str, str]]]:
    """Poll AT-SPI list items until all `target_names` are observed or `deadline` expires."""
    found: dict[str, list[tuple[str, str]]] = {}
    while time.monotonic() < deadline:
        for node in _atspi_walk_nodes(app):
            if node.get_role_name() != "list item":
                continue
            rname = (node.get_name() or "").strip()
            if rname in target_names:
                found[rname] = _atspi_collect_labels(node)
        if all(t in found for t in target_names):
            break
        time.sleep(0.15)
    return found


class IsolatedEnv:
    """Per-test isolated workspace with sanitized env and mock backend builders."""

    def __init__(self, os_release_fixture: str = "fedora-41-workstation") -> None:
        """Create an isolated temporary directory tree, config, and standard tool wrappers."""
        self._tmpdir = tempfile.TemporaryDirectory(prefix="rpmx-e2e-")
        self.root = Path(self._tmpdir.name)
        self.mock_dir = self.root / "mock"
        self.home_dir = self.root / "home"
        self.xdg_config = self.root / "xdg_config"
        self.xdg_data = self.root / "xdg_data"
        self.xdg_cache = self.root / "xdg_cache"
        self.xdg_state = self.root / "xdg_state"
        self.user_db = self.root / "state" / "user" / "state.db"
        self.system_db = self.root / "state" / "system" / "state.db"
        self.user_prefix = self.root / "user_prefix"
        self.system_prefix = self.root / "system_prefix"
        self.appimage_dir = self.root / "appimages"
        self.applications_dir = self.root / "applications"
        self.log_dir = self.root / "logs"
        self.config_path = self.root / "config.toml"

        for d in (
            self.mock_dir,
            self.home_dir,
            self.xdg_config,
            self.xdg_data,
            self.xdg_cache,
            self.xdg_state,
            self.user_prefix,
            self.system_prefix,
            self.appimage_dir,
            self.applications_dir,
            self.log_dir,
        ):
            d.mkdir(parents=True, exist_ok=True)

        self.set_os_release(os_release_fixture)
        self.write_config(
            "[sources]\n"
            'enabled = ["native", "flatpak", "appimage", "tarball"]\n\n'
            "[behavior]\n"
            "offline = false\n"
        )
        self._scenario: dict[str, Any] = {}
        self.dispatcher_path = self.mock_dir / "mock_dispatch.py"
        self.dispatcher_path.write_text(MOCK_DISPATCHER_PY, encoding="utf-8")
        # Provide real passthrough wrappers for archive/hash tools invoked via SystemRunner
        for util in ("tar", "sha256sum"):
            real_util = shutil.which(util)
            if real_util:
                self.write_mock(util, f'exec "{real_util}" "$@"')

    def __enter__(self) -> IsolatedEnv:
        """Enter the context manager and return this environment."""
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        """Clean up temporary files when exiting the context manager."""
        self.cleanup()

    def cleanup(self) -> None:
        """Restore writable permissions under `self.root` and remove the temp directory."""
        # Ensure any 0o555/0o444 dirs/files created during split-state tests can be removed cleanly
        for dirpath, dirnames, filenames in os.walk(self.root):
            try:
                os.chmod(dirpath, 0o755)  # nosec B103
            except OSError:
                pass
            for fn in filenames:
                fp = Path(dirpath) / fn
                try:
                    if not fp.is_symlink():
                        os.chmod(fp, 0o644)
                except OSError:
                    pass
        self._tmpdir.cleanup()

    def set_os_release(self, fixture_name: str) -> None:
        """Copy a named `os-release` fixture into the isolated mock directory."""
        src = FIXTURES_OS_RELEASE / fixture_name
        if not src.is_file():
            raise FileNotFoundError(f"Unknown os-release fixture: {src}")
        shutil.copyfile(src, self.mock_dir / "os-release")

    def write_os_release(self, content: str) -> None:
        """Write custom `os-release` contents into the isolated mock directory."""
        (self.mock_dir / "os-release").write_text(content, encoding="utf-8")

    def write_config(self, toml_text: str) -> None:
        """Write `config.toml` inside this isolated environment."""
        self.config_path.parent.mkdir(parents=True, exist_ok=True)
        self.config_path.write_text(toml_text, encoding="utf-8")

    def remove_config(self) -> None:
        """Delete `config.toml` from this isolated environment if it exists."""
        if self.config_path.exists():
            self.config_path.unlink()

    def write_mock(self, name: str, body: str, *, executable: bool = True) -> Path:
        """Create a mock executable script named `name` inside `mock_dir`."""
        path = self.mock_dir / name
        if body.startswith("#!"):
            content = body if body.endswith("\n") else body + "\n"
        else:
            content = f"#!/bin/sh\n{body.rstrip()}\n"
        path.write_text(content, encoding="utf-8")
        os.chmod(path, 0o755 if executable else 0o644)
        return path

    def install_standard_mocks(
        self,
        programs: list[str] | tuple[str, ...],
        scenario: dict[str, Any] | None = None,
    ) -> None:
        """Install flag-aware mock wrappers for `programs` backed by `scenario.json`."""
        if scenario is not None:
            self.set_scenario(scenario)
        for prog in programs:
            self.write_mock(
                prog,
                f'exec "{sys.executable}" "{self.dispatcher_path}" "{prog}" "$@"',
                executable=True,
            )

    def set_scenario(self, scenario: dict[str, Any]) -> None:
        """Persist `scenario` JSON for consumption by `mock_dispatch.py`."""
        self._scenario = scenario
        (self.mock_dir / "scenario.json").write_text(
            json.dumps(scenario, indent=2), encoding="utf-8"
        )

    def read_invocations(self, program: str | None = None) -> list[dict[str, Any]]:
        """Read logged mock invocations, optionally filtered by `program`."""
        log_path = self.mock_dir / "invocations.log"
        if not log_path.is_file():
            return []
        entries = []
        for line in log_path.read_text(encoding="utf-8").splitlines():
            if not line.strip():
                continue
            rec = json.loads(line)
            if program is None or rec.get("program") == program:
                entries.append(rec)
        return entries

    def clear_invocations(self) -> None:
        """Delete the mock invocation log file if present."""
        log_path = self.mock_dir / "invocations.log"
        if log_path.exists():
            log_path.unlink()

    def write_appstream_xml(
        self,
        remote: str,
        components: list[dict[str, Any]],
        *,
        arch: str = "x86_64",
        gzipped: bool = False,
        corrupt: bool = False,
        truncated: bool = False,
        filename: str | None = None,
        dest_dir: Path | None = None,
    ) -> Path:
        """Generate AppStream catalog XML / `.xml.gz` under `$XDG_DATA_HOME/flatpak/appstream/` or `dest_dir`."""
        active_dir = dest_dir or (self.xdg_data / "flatpak" / "appstream" / remote / arch / "active")
        active_dir.mkdir(parents=True, exist_ok=True)
        fname = filename or ("appstream.xml.gz" if gzipped else "appstream.xml")
        dest = active_dir / fname

        if corrupt:
            dest.write_bytes(b"\x1f\x8b\x08\x00not-valid-gzip-payload\xff\xfe")
            return dest

        xml_bytes = _build_appstream_xml_bytes(components, truncated=truncated)
        if gzipped:
            with gzip.open(dest, "wb") as gz:
                gz.write(xml_bytes)
        else:
            dest.write_bytes(xml_bytes)
        return dest

    def make_fhs_tarball(
        self,
        archive_name: str,
        *,
        bin_name: str = "demotool",
        bin_content: str = "#!/bin/sh\necho ok\n",
        extra_files: dict[str, bytes] | None = None,
        unsafe_symlink: bool = False,
        hardlink: bool = False,
        subdir: str | None = None,
    ) -> tuple[Path, str]:
        """Build an FHS `.tar.gz` archive and return `(path, sha256_hex)`."""
        dest = self.root / archive_name
        dest.parent.mkdir(parents=True, exist_ok=True)
        prefix = f"{subdir.strip('/')}/" if subdir else ""
        with tarfile.open(dest, "w:gz") as tf:
            bin_bytes = bin_content.encode("utf-8")
            ti = tarfile.TarInfo(f"{prefix}bin/{bin_name}")
            ti.size = len(bin_bytes)
            ti.mode = 0o755
            tf.addfile(ti, io.BytesIO(bin_bytes))

            readme = b"demo package\n"
            ri = tarfile.TarInfo(f"{prefix}share/doc/{bin_name}/README")
            ri.size = len(readme)
            ri.mode = 0o644
            tf.addfile(ri, io.BytesIO(readme))

            if extra_files:
                for rel_path, content in extra_files.items():
                    ei = tarfile.TarInfo(f"{prefix}{rel_path.lstrip('/')}")
                    ei.size = len(content)
                    ei.mode = 0o644
                    tf.addfile(ei, io.BytesIO(content))

            if unsafe_symlink:
                si = tarfile.TarInfo(f"{prefix}bin/escape")
                si.type = tarfile.SYMTYPE
                si.linkname = "/etc/passwd"
                tf.addfile(si)

            if hardlink:
                hi = tarfile.TarInfo(f"{prefix}bin/hardlink-alias")
                hi.type = tarfile.LNKTYPE
                hi.linkname = f"{prefix}bin/{bin_name}"
                tf.addfile(hi)

        digest = hashlib.sha256(dest.read_bytes()).hexdigest()
        return dest, digest

    def make_appimage(self, filename: str, *, content: str = "#!/bin/sh\necho appimage\n") -> Path:
        """Write an executable mock AppImage file under `self.root`."""
        path = self.root / filename
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
        os.chmod(path, 0o755)  # nosec B103
        return path

    def make_mock_rpmx(self, script_body: str, name: str = "mock-rpmx") -> Path:
        """Write an executable mock `rpmx` script under `self.root`."""
        path = self.root / name
        if script_body.startswith("#!"):
            content = script_body if script_body.endswith("\n") else script_body + "\n"
        else:
            content = f"#!/bin/sh\n{script_body.rstrip()}\n"
        path.write_text(content, encoding="utf-8")
        os.chmod(path, 0o755)  # nosec B103
        return path

    def build_env(
        self,
        extra_env: dict[str, str | None] | None = None,
        *,
        include_user_db: bool = True,
        include_config: bool = True,
    ) -> dict[str, str]:
        """Build a sanitized subprocess environment pointing at this isolated workspace."""
        env = os.environ.copy()
        for key in SENSITIVE_HOST_ENV_KEYS:
            env.pop(key, None)

        env.update(
            {
                "HOME": str(self.home_dir),
                "XDG_CONFIG_HOME": str(self.xdg_config),
                "XDG_DATA_HOME": str(self.xdg_data),
                "XDG_CACHE_HOME": str(self.xdg_cache),
                "XDG_STATE_HOME": str(self.xdg_state),
                "MOCK_BACKEND": str(self.mock_dir),
                "RPMX_ASSUME_ROOT": "0",
                "RPMX_SYSTEM_STATE_DB": str(self.system_db),
                "RPMX_USER_PREFIX": str(self.user_prefix),
                "RPMX_SYSTEM_PREFIX": str(self.system_prefix),
                "RPMX_APPIMAGE_DIR": str(self.appimage_dir),
                "RPMX_APPLICATIONS_DIR": str(self.applications_dir),
                "RPMX_LOG_DIR": str(self.log_dir),
            }
        )
        if include_user_db:
            env["RPMX_USER_STATE_DB"] = str(self.user_db)
        if include_config:
            env["RPMX_CONFIG"] = str(self.config_path)

        if extra_env:
            for k, v in extra_env.items():
                if v is None:
                    env.pop(k, None)
                else:
                    env[k] = v
        return env

    def run_rpmx(
        self,
        args: list[str],
        *,
        extra_env: dict[str, str | None] | None = None,
        check_v1: bool = True,
        expect_done: bool = True,
        expect_start: bool = True,
        include_user_db: bool = True,
        include_config: bool = True,
        timeout: int = 30,
        umask: int | None = None,
        bin_path: Path | None = None,
    ) -> CommandResult:
        """Execute `rpmx` with sanitized env and optionally validate frozen `v1` NDJSON."""
        exe = str(bin_path or resolve_rpmx_bin())
        env = self.build_env(
            extra_env,
            include_user_db=include_user_db,
            include_config=include_config,
        )
        preexec = (lambda: os.umask(umask)) if umask is not None else None
        proc = subprocess.run(
            [exe, *args],
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
            preexec_fn=preexec,
        )
        events: list[dict[str, Any]] = []
        is_json = "--output" in args and (
            args[args.index("--output") + 1] == "json"
            if args.index("--output") + 1 < len(args)
            else False
        )
        if check_v1 and is_json:
            events = validate_v1_ndjson(
                proc.stdout,
                proc.returncode,
                expect_done=expect_done,
                expect_start=expect_start,
            )
        return CommandResult(
            returncode=proc.returncode,
            stdout=proc.stdout,
            stderr=proc.stderr,
            events=events,
        )

    def run_rpmx_gui(
        self,
        args: list[str],
        *,
        extra_env: dict[str, str | None] | None = None,
        timeout: int = 30,
        bin_path: Path | None = None,
        isolate_gsettings: bool = False,
    ) -> CommandResult:
        """Execute `rpmx-gui` with optional isolated D-Bus and memory GSettings."""
        exe = str(bin_path or resolve_rpmx_gui_bin())
        env = self.build_env(extra_env)
        dbus_proc: subprocess.Popen[str] | None = None
        dbus_tmpdir: tempfile.TemporaryDirectory[str] | None = None
        if isolate_gsettings:
            env["GSETTINGS_BACKEND"] = "memory"
            env["ADW_DISABLE_PORTAL"] = "1"
            if not (extra_env and "DBUS_SESSION_BUS_ADDRESS" in extra_env):
                dbus_tmpdir = tempfile.TemporaryDirectory(prefix="rpmx-dbus-")
                dbus_proc, bus_addr = _start_isolated_dbus(Path(dbus_tmpdir.name))
                if bus_addr:
                    env["DBUS_SESSION_BUS_ADDRESS"] = bus_addr
        env.setdefault("GSK_RENDERER", "cairo")
        try:
            proc = subprocess.run(
                [exe, *args],
                env=env,
                capture_output=True,
                text=True,
                timeout=timeout,
            )
            return CommandResult(
                returncode=proc.returncode,
                stdout=proc.stdout,
                stderr=proc.stderr,
                events=[],
            )
        finally:
            _stop_proc_cleanly(dbus_proc)
            if dbus_tmpdir is not None:
                dbus_tmpdir.cleanup()

    def spawn_rpmx(
        self,
        args: list[str],
        *,
        extra_env: dict[str, str | None] | None = None,
        stdout: Any = subprocess.PIPE,
        stderr: Any = subprocess.PIPE,
    ) -> subprocess.Popen[str]:
        """Spawn `rpmx` in a new session using the isolated environment."""
        exe = str(resolve_rpmx_bin())
        env = self.build_env(extra_env)
        return subprocess.Popen(
            [exe, *args],
            env=env,
            stdout=stdout,
            stderr=stderr,
            text=True,
            start_new_session=True,
        )

    def has_display(self) -> bool:
        """Return True when X11, Wayland, or Broadway display env vars are active."""
        return has_display()

    def atspi_available(self) -> bool:
        """Return True when an X11/Wayland display and AT-SPI desktop are reachable."""
        if not (os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY")):
            return False
        try:
            import gi

            gi.require_version("Atspi", "2.0")
            from gi.repository import Atspi

            desktop = Atspi.get_desktop(0)
            return desktop is not None
        except Exception:
            return False

    def inspect_gui_rows_via_atspi(
        self,
        *,
        tab: str = "installed",
        target_names: tuple[str, ...],
        click_button_substr: str | None = None,
        extra_env: dict[str, str | None] | None = None,
        timeout_secs: float = 8.0,
    ) -> dict[str, list[tuple[str, str]]]:
        """Read each row's accessible roles and names, including labelled images."""
        import gi

        gi.require_version("Atspi", "2.0")
        from gi.repository import Atspi

        env = self.build_env(extra_env)
        env["GTK_A11Y"] = "atspi"
        env.setdefault("GSK_RENDERER", "cairo")
        proc = subprocess.Popen(
            [str(resolve_rpmx_gui_bin()), "--offline", "--tab", tab],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            deadline = time.monotonic() + timeout_secs
            app = _wait_for_atspi_app(Atspi, proc.pid, deadline)
            if click_button_substr:
                _atspi_click_button(app, click_button_substr, deadline)
            return _atspi_collect_target_rows(app, target_names, deadline)
        finally:
            _stop_proc_cleanly(proc)


def assert_atspi_verified_symbol(labels: list[tuple[str, str]], *, verified: bool) -> None:
    """Require the icon's accessible name and reject a visible Verified text pill."""
    markers = [
        (role, name.casefold()) for role, name in labels
        if name.casefold() in ("verified", "[verified]") or name.casefold().startswith("verified •")
    ]
    if verified and is_pending_impl_skipped() and markers:
        return
    expected = [("image", "verified")] if verified else []
    if markers != expected:
        raise AssertionError(f"Expected verification markers {expected!r}, got {labels!r}")


def is_pending_impl_skipped() -> bool:
    """Return True ONLY when RPMX_E2E_SKIP_PENDING=1 is explicitly set."""
    return os.environ.get("RPMX_E2E_SKIP_PENDING", "").strip() == "1"


def skip_if_pending_impl(milestone: str, reason: str) -> Any:
    """Decorator gating tests for unimplemented milestone features ONLY when RPMX_E2E_SKIP_PENDING=1."""
    return unittest.skipIf(
        is_pending_impl_skipped(),
        f"[{milestone}] pending implementation: {reason}",
    )


GTK_MCP_PRELOAD_C = PROJECT_ROOT / "scripts" / "e2e" / "gtk_mcp_preload.c"

VALID_JXL_64X64_BYTES = (
    b"\xff\nO\xc0J\x08\x00\x10\x00\x88\x00K\x18\x8b\x15\x00\xd4\x88q7\xc6\x8d{\x00"
    b"\x07pD\x01 aA\x05\x0c:&\x1e\x1d\xb5\xea\xdd{\xe5\xbd\xf9\x03"
)


def make_valid_png_bytes(
    width: int = 64,
    height: int = 64,
    rgba: tuple[int, int, int, int] = (53, 132, 228, 255),
) -> bytes:
    """Generate a valid RGBA PNG image purely with stdlib zlib/struct."""
    row = b"\x00" + bytes(rgba) * width
    raw = row * height

    def _chunk(tag: bytes, data: bytes) -> bytes:
        """Build one length-prefixed, CRC-checked PNG chunk."""
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + _chunk(b"IHDR", ihdr)
        + _chunk(b"IDAT", zlib.compress(raw))
        + _chunk(b"IEND", b"")
    )


def resolve_gtk_mcp_capi_lib() -> Path | None:
    """Locate libgtk_mcp_agent_capi.so without mutating or trusting isolated HOME alone."""
    candidates: list[Path] = []
    explicit = os.environ.get("GTK_MCP_CAPI_LIB", "").strip()
    if explicit:
        candidates.append(Path(explicit))
    candidates.append(Path.home() / ".local" / "lib" / "libgtk_mcp_agent_capi.so")
    try:
        pw_dir = Path(pwd.getpwuid(os.getuid()).pw_dir)
        candidates.append(pw_dir / ".local" / "lib" / "libgtk_mcp_agent_capi.so")
    except KeyError:
        pass
    for cand in candidates:
        if cand.is_file():
            return cand
    return None


def compile_gtk_mcp_preload(build_dir: Path) -> Path:
    """Compile scripts/e2e/gtk_mcp_preload.c into `build_dir/libgtk_mcp_preload.so`."""
    gcc = shutil.which("gcc")
    if not gcc:
        raise RuntimeError("gcc is required to compile scripts/e2e/gtk_mcp_preload.c")
    if not GTK_MCP_PRELOAD_C.is_file():
        raise FileNotFoundError(f"Missing preload source: {GTK_MCP_PRELOAD_C}")
    build_dir.mkdir(parents=True, exist_ok=True)
    out_so = build_dir / "libgtk_mcp_preload.so"
    subprocess.run(
        [
            gcc,
            "-Wall",
            "-Wextra",
            "-Werror",
            "-shared",
            "-fPIC",
            "-O2",
            str(GTK_MCP_PRELOAD_C),
            "-ldl",
            "-o",
            str(out_so),
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    return out_so


def _stop_proc_cleanly(proc: subprocess.Popen[str] | None) -> None:
    """Terminate a subprocess if running and close its stdio pipes to avoid ResourceWarning."""
    if proc is None:
        return
    try:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
    finally:
        for stream in (proc.stdin, proc.stdout, proc.stderr):
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass


def _resolve_atspi_bus_address() -> str | None:
    """Resolve the active AT-SPI bus address so private-DBus sessions don't stall on org.a11y.Bus."""
    existing = os.environ.get("AT_SPI_BUS_ADDRESS", "").strip()
    if existing:
        return existing
    xdg_runtime = os.environ.get("XDG_RUNTIME_DIR", "").strip()
    if xdg_runtime:
        sock = Path(xdg_runtime) / "at-spi" / "bus"
        if sock.exists():
            return f"unix:path={sock}"
    gdbus = shutil.which("gdbus")
    if gdbus:
        try:
            proc = subprocess.run(
                [
                    gdbus,
                    "call",
                    "--session",
                    "--dest",
                    "org.a11y.Bus",
                    "--object-path",
                    "/org/a11y/bus",
                    "--method",
                    "org.a11y.Bus.GetAddress",
                ],
                capture_output=True,
                text=True,
                timeout=2,
            )
            if proc.returncode == 0:
                m = re.search(r"'([^']+)'", proc.stdout.strip())
                if m:
                    return m.group(1)
        except (OSError, subprocess.SubprocessError):
            pass
    return None


def _start_isolated_dbus(bus_dir: Path) -> tuple[subprocess.Popen[str] | None, str | None]:
    """Start a minimal private D-Bus session daemon without portal service dirs."""
    dbus_daemon = shutil.which("dbus-daemon")
    if not dbus_daemon:
        return None, None
    bus_dir.mkdir(parents=True, exist_ok=True)
    cfg_path = bus_dir / "dbus-session.conf"
    cfg_path.write_text(
        '<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"\n'
        ' "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">\n'
        "<busconfig>\n"
        "  <type>session</type>\n"
        f"  <listen>unix:dir={saxutils.escape(str(bus_dir))}</listen>\n"
        '  <policy context="default">\n'
        '    <allow send_destination="*" eavesdrop="true"/>\n'
        '    <allow eavesdrop="true"/>\n'
        '    <allow own="*"/>\n'
        '    <allow user="*"/>\n'
        "  </policy>\n"
        "</busconfig>\n",
        encoding="utf-8",
    )
    proc = subprocess.Popen(
        [dbus_daemon, f"--config-file={cfg_path}", "--print-address=1", "--nofork"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    addr = proc.stdout.readline().strip() if proc.stdout is not None else ""
    if not addr or proc.poll() is not None:
        _stop_proc_cleanly(proc)
        return None, None
    return proc, addr


class GtkMcpSession:
    """Live `gtk-mcp` inspector driving an unmodified `rpmx-gui` via `LD_PRELOAD`."""

    @classmethod
    def is_available(cls) -> bool:
        """Return True when display, `gcc`, `gtk-mcp`, CAPI library, and preload source exist."""
        return (
            has_display()
            and shutil.which("gcc") is not None
            and shutil.which("gtk-mcp") is not None
            and resolve_gtk_mcp_capi_lib() is not None
            and GTK_MCP_PRELOAD_C.is_file()
        )

    def _resolve_build_dir(self, env: IsolatedEnv | None, build_dir: Path | None) -> Path:
        """Return the build directory for compiling the `gtk-mcp` preload library."""
        if build_dir is not None:
            return build_dir
        if env is not None:
            return env.root / "gtk-mcp-build"
        self._own_tmpdir = tempfile.TemporaryDirectory(prefix="rpmx-gtkmcp-")
        return Path(self._own_tmpdir.name)

    @staticmethod
    def _apply_env_overrides(
        launch_env: dict[str, str], extra_env: dict[str, str | None] | None
    ) -> None:
        """Apply env var overrides, removing keys mapped to `None`."""
        if not extra_env:
            return
        for k, v in extra_env.items():
            if v is None:
                launch_env.pop(k, None)
            else:
                launch_env[k] = v

    @staticmethod
    def _has_explicit_env_key(
        key: str,
        raw_env: dict[str, str] | None,
        extra_env: dict[str, str | None] | None,
    ) -> bool:
        """Return True if `key` was explicitly supplied via `raw_env` or `extra_env`."""
        return (raw_env is not None and key in raw_env) or (
            extra_env is not None and key in extra_env
        )

    def _build_initial_env(
        self,
        env: IsolatedEnv | None,
        extra_env: dict[str, str | None] | None,
        raw_env: dict[str, str] | None,
    ) -> dict[str, str]:
        """Construct the base launch environment before D-Bus and `LD_PRELOAD` setup."""
        if raw_env is not None:
            launch_env = dict(raw_env)
        elif env is not None:
            launch_env = env.build_env(extra_env)
        else:
            launch_env = os.environ.copy()
            self._apply_env_overrides(launch_env, extra_env)
        # Never set GTK_MCP_DIR: long temp paths exceed the 108-byte sun_path limit.
        launch_env.pop("GTK_MCP_DIR", None)
        return launch_env

    def _configure_atspi_env(
        self,
        launch_env: dict[str, str],
        raw_env: dict[str, str] | None,
        extra_env: dict[str, str | None] | None,
    ) -> None:
        """Propagate the host AT-SPI bus address or disable `GTK_A11Y` when absent."""
        if "AT_SPI_BUS_ADDRESS" in launch_env:
            return
        atspi_addr = _resolve_atspi_bus_address()
        if atspi_addr:
            launch_env["AT_SPI_BUS_ADDRESS"] = atspi_addr
        elif not self._has_explicit_env_key("GTK_A11Y", raw_env, extra_env):
            launch_env["GTK_A11Y"] = "none"

    def _configure_isolated_dbus(
        self,
        launch_env: dict[str, str],
        bdir: Path,
        raw_env: dict[str, str] | None,
        extra_env: dict[str, str | None] | None,
    ) -> None:
        """Enable memory GSettings and spawn an isolated session D-Bus when needed."""
        launch_env["GSETTINGS_BACKEND"] = "memory"
        launch_env["ADW_DISABLE_PORTAL"] = "1"
        if self._has_explicit_env_key("DBUS_SESSION_BUS_ADDRESS", raw_env, extra_env):
            return
        bus_dir = bdir / "dbus"
        if len(str(bus_dir)) > 75:
            self._dbus_tmpdir = tempfile.TemporaryDirectory(prefix="rpmx-dbus-")
            bus_dir = Path(self._dbus_tmpdir.name)
        self._dbus_proc, bus_addr = _start_isolated_dbus(bus_dir)
        if bus_addr:
            launch_env["DBUS_SESSION_BUS_ADDRESS"] = bus_addr
            self._configure_atspi_env(launch_env, raw_env, extra_env)

    @staticmethod
    def _init_preload_env(launch_env: dict[str, str], preload_so: Path, capi_lib: Path) -> None:
        """Populate GTK renderer, accessibility, CAPI path, and `LD_PRELOAD` vars."""
        launch_env.setdefault("GSK_RENDERER", "cairo")
        launch_env.setdefault("GTK_A11Y", "atspi")
        launch_env["GTK_MCP_CAPI_LIB"] = str(capi_lib)
        prev_preload = launch_env.get("LD_PRELOAD", "").strip()
        launch_env["LD_PRELOAD"] = (
            f"{preload_so}:{prev_preload}" if prev_preload else str(preload_so)
        )

    def __init__(
        self,
        env: IsolatedEnv | None = None,
        args: list[str] | None = None,
        *,
        extra_env: dict[str, str | None] | None = None,
        raw_env: dict[str, str] | None = None,
        bin_path: Path | None = None,
        startup_timeout: float = 12.0,
        isolate_gsettings: bool = False,
        build_dir: Path | None = None,
        attach_pid: int | None = None,
    ) -> None:
        """Attach to `attach_pid` or launch `rpmx-gui` with the `gtk-mcp` preload agent."""
        self._own_tmpdir: tempfile.TemporaryDirectory[str] | None = None
        self._dbus_tmpdir: tempfile.TemporaryDirectory[str] | None = None
        self._dbus_proc: subprocess.Popen[str] | None = None
        self._owns_proc = attach_pid is None
        self.proc: subprocess.Popen[str] | None = None
        if attach_pid is not None:
            self.pid = attach_pid
            self.preload_so = None
            self._wait_for_app(startup_timeout)
            return

        capi_lib = resolve_gtk_mcp_capi_lib()
        if capi_lib is None:
            raise RuntimeError("libgtk_mcp_agent_capi.so not found")
        bdir = self._resolve_build_dir(env, build_dir)
        self.preload_so = compile_gtk_mcp_preload(bdir)
        launch_env = self._build_initial_env(env, extra_env, raw_env)
        if isolate_gsettings:
            self._configure_isolated_dbus(launch_env, bdir, raw_env, extra_env)
        self._init_preload_env(launch_env, self.preload_so, capi_lib)
        self.proc = subprocess.Popen(
            [str(bin_path or resolve_rpmx_gui_bin()), *(args or [])],
            env=launch_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            start_new_session=True,
        )
        self.pid = self.proc.pid
        try:
            self._wait_for_app(startup_timeout)
        except Exception:
            self.close()
            raise

    def __enter__(self) -> GtkMcpSession:
        """Enter the context manager and return this session."""
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        """Close the session when exiting the context manager."""
        self.close()

    def _cli_env(self) -> dict[str, str]:
        """Return a copy of the process environment without `GTK_MCP_DIR`."""
        cli_env = os.environ.copy()
        cli_env.pop("GTK_MCP_DIR", None)
        return cli_env

    def _check_proc_alive(self) -> None:
        """Raise if the spawned `rpmx-gui` process exited before attaching."""
        if self.proc is not None and self.proc.poll() is not None:
            out, err = self.proc.communicate(timeout=2)
            raise AssertionError(
                f"rpmx-gui exited early (rc={self.proc.returncode}): stdout={out!r} stderr={err!r}"
            )

    def _probe_gtkmcp_app(self) -> tuple[bool, str]:
        """Query `gtk-mcp apps --json` and report whether `self.pid` is running."""
        res = subprocess.run(
            ["gtk-mcp", "apps", "--json"],
            env=self._cli_env(),
            capture_output=True,
            text=True,
            timeout=5,
        )
        if res.returncode != 0 or not res.stdout.strip():
            return False, res.stderr.strip()
        try:
            apps = json.loads(res.stdout)
        except json.JSONDecodeError as exc:
            return False, str(exc)
        attached = any(a.get("pid") == self.pid and a.get("state") == "running" for a in apps)
        return attached, ""

    @staticmethod
    def _is_mapped_window(win: dict[str, Any]) -> bool:
        """Return True when a window dict is visible, mapped, and positively sized."""
        return bool(
            win.get("visible")
            and win.get("mapped")
            and (win.get("width") or 0) > 0
            and (win.get("height") or 0) > 0
        )

    def _wait_for_primary_window(self, deadline: float) -> None:
        """Wait until at least one primary window maps with non-zero dimensions."""
        while time.monotonic() < deadline:
            try:
                wins = self.list_windows().get("windows", [])
            except AssertionError:
                wins = []
            if any(self._is_mapped_window(w) for w in wins):
                break
            time.sleep(0.05)
        self.settle(0.25)

    def _wait_for_app(self, timeout_secs: float) -> None:
        """Wait for `self.pid` to attach to `gtk-mcp` and map its primary window."""
        deadline = time.monotonic() + timeout_secs
        last_err = ""
        attached = False
        while time.monotonic() < deadline:
            self._check_proc_alive()
            attached, last_err = self._probe_gtkmcp_app()
            if attached:
                break
            time.sleep(0.15)
        if not attached:
            raise AssertionError(
                f"rpmx-gui pid={self.pid} did not attach to gtk-mcp within {timeout_secs}s ({last_err})"
            )
        self._wait_for_primary_window(deadline)

    def settle(self, seconds: float = 0.25) -> None:
        """Allow GTK4/Wayland frame layout and widget allocation to settle."""
        if seconds > 0:
            time.sleep(seconds)

    @staticmethod
    def _window_size(win: dict[str, Any]) -> tuple[int, int]:
        """Extract `(width, height)` integers from a `list_windows` entry."""
        return int(win.get("width") or 0), int(win.get("height") or 0)

    @staticmethod
    def _resize_stabilized(
        cur: tuple[int, int],
        init_size: tuple[int, int],
        stable_count: int,
        width: int,
        height: int | None,
    ) -> bool:
        """Return True once the window dimensions have stabilized after resizing."""
        exact_match = cur[0] == width and (height is None or cur[1] == height)
        if exact_match and stable_count >= 2:
            return True
        if cur != init_size and stable_count >= 4:
            return True
        return cur == init_size and stable_count >= 6

    def _poll_resized_window(
        self,
        init_size: tuple[int, int],
        latest_win: dict[str, Any],
        width: int,
        height: int | None,
        timeout: float,
    ) -> dict[str, Any]:
        """Poll `list_windows` until dimensions stabilize or `timeout` elapses."""
        deadline = time.monotonic() + timeout
        last_size: tuple[int, int] | None = None
        stable_count = 0
        while time.monotonic() < deadline:
            wins = self.list_windows().get("windows", [])
            if wins:
                latest_win = wins[0]
                cur = self._window_size(latest_win)
                stable_count = stable_count + 1 if cur == last_size else 1
                last_size = cur
                if self._resize_stabilized(cur, init_size, stable_count, width, height):
                    break
            time.sleep(0.05)
        return latest_win

    def resize_window(
        self,
        width: int,
        height: int | None = None,
        *,
        target: str | dict[str, Any] | None = None,
        timeout: float = 5.0,
        settle_seconds: float = 0.3,
    ) -> dict[str, Any]:
        """Resize the target window and wait until its allocated dimensions stabilize."""
        tgt: str | dict[str, Any] = (
            target if target is not None else {"type_name": "AdwApplicationWindow"}
        )
        before_wins = self.list_windows().get("windows", [])
        init_size = self._window_size(before_wins[0]) if before_wins else (0, 0)
        self.set_property(tgt, "default-width", width)
        if height is not None:
            self.set_property(tgt, "default-height", height)
        latest_win = self._poll_resized_window(
            init_size, before_wins[0] if before_wins else {}, width, height, timeout
        )
        self.settle(settle_seconds)
        final_wins = self.list_windows().get("windows", [])
        return final_wins[0] if final_wins else latest_win

    def _run_cli_call(
        self,
        tool: str,
        args: dict[str, Any] | None = None,
        *,
        output_path: Path | str | None = None,
        allow_atspi: bool = False,
        timeout: float = 20.0,
    ) -> tuple[subprocess.CompletedProcess[str], Any]:
        """Run a `gtk-mcp` CLI command against `self.pid` and decode JSON output on exit 0."""
        cmd = ["gtk-mcp", "call", "--app", str(self.pid)]
        if allow_atspi:
            cmd.append("--allow-atspi")
        if output_path is not None:
            cmd.extend(["-o", str(output_path)])
        cmd.extend([tool, "-"])
        proc = subprocess.run(
            cmd,
            input=json.dumps(args or {}),
            env=self._cli_env(),
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        if proc.returncode != 0:
            return proc, None
        txt = proc.stdout.strip()
        if not txt:
            return proc, {}
        try:
            return proc, json.loads(txt)
        except json.JSONDecodeError:
            return proc, txt

    def call(
        self,
        tool: str,
        args: dict[str, Any] | None = None,
        *,
        output_path: Path | str | None = None,
        allow_atspi: bool = False,
        timeout: float = 20.0,
    ) -> Any:
        """Invoke a `gtk-mcp` CLI tool against `self.pid` and decode its response."""
        proc, data = self._run_cli_call(
            tool,
            args,
            output_path=output_path,
            allow_atspi=allow_atspi,
            timeout=timeout,
        )
        if proc.returncode != 0:
            raise AssertionError(
                f"gtk-mcp call {tool} failed (rc={proc.returncode}): "
                f"stderr={proc.stderr!r} stdout={proc.stdout!r}"
            )
        return data

    def try_call(
        self,
        tool: str,
        args: dict[str, Any] | None = None,
        *,
        allow_atspi: bool = False,
        timeout: float = 20.0,
    ) -> tuple[bool, Any]:
        """Invoke a `gtk-mcp` CLI tool and return `(succeeded, decoded_response)` without raising on nonzero exit."""
        proc, data = self._run_cli_call(
            tool,
            args,
            allow_atspi=allow_atspi,
            timeout=timeout,
        )
        return proc.returncode == 0, data

    def batch(
        self,
        steps: list[dict[str, Any]],
        *,
        output_path: Path | str | None = None,
        stop_on_error: bool = True,
        timeout: float = 25.0,
    ) -> dict[str, Any]:
        """Run multiple `gtk-mcp` operations in a single batch call."""
        payload: dict[str, Any] = {"steps": steps, "stop_on_error": stop_on_error}
        return self.call("batch", payload, output_path=output_path, timeout=timeout)

    def inspect_settings(self) -> dict[str, Any]:
        """Inspect active GTK and Adwaita settings via `gtk-mcp`."""
        return self.call("inspect_settings", {})

    def inspect_style(self, target: str | dict[str, Any]) -> dict[str, Any]:
        """Inspect computed CSS style and classes for `target`."""
        return self.call("inspect_style", {"target": target})

    def inspect_layout(
        self, target: str | dict[str, Any], *, for_size: int | None = None
    ) -> dict[str, Any]:
        """Inspect layout allocation and measurement metrics for `target`."""
        args: dict[str, Any] = {"target": target}
        if for_size is not None:
            args["for_size"] = for_size
        return self.call("inspect_layout", args)

    def audit_layout(
        self,
        target: str | dict[str, Any] | None = None,
        checks: list[str] | None = None,
    ) -> dict[str, Any]:
        """Run layout audits for overflow or sibling overlap checks."""
        args: dict[str, Any] = {}
        if target is not None:
            args["target"] = target
        if checks is not None:
            args["checks"] = checks
        return self.call("audit_layout", args)

    def get_property(self, target: str | dict[str, Any], name: str | list[str]) -> Any:
        """Fetch one or more GObject properties from `target`."""
        names = [name] if isinstance(name, str) else list(name)
        res = self.call("get_property", {"target": target, "names": names})
        values = res.get("values", {}) if isinstance(res, dict) else {}
        if isinstance(name, str):
            return values.get(name)
        return values

    def set_property(
        self, target: str | dict[str, Any], name: str, value: Any
    ) -> dict[str, Any]:
        """Set a GObject property on `target`."""
        return self.call("set_property", {"target": target, "name": name, "value": value})

    def inspect_accessible(
        self, target: str | dict[str, Any], *, allow_atspi: bool = True
    ) -> dict[str, Any]:
        """Inspect accessible metadata for `target`, optionally permitting AT-SPI fallback."""
        return self.call("inspect_accessible", {"target": target}, allow_atspi=allow_atspi)

    def query(self, args: dict[str, Any]) -> dict[str, Any]:
        """Query widgets matching a `gtk-mcp` selector specification."""
        payload = args if "selector" in args else {"selector": args}
        return self.call("query", payload)

    def interact(self, args: dict[str, Any]) -> dict[str, Any]:
        """Execute a widget interaction (`activate`, `fill`, etc.) via `gtk-mcp`."""
        return self.call("interact", args)

    def list_windows(self) -> dict[str, Any]:
        """Return currently registered windows for the attached application."""
        return self.call("list_windows", {})

    def capture(self, target: str | dict[str, Any], out_path: Path | str) -> dict[str, Any]:
        """Capture a widget screenshot to `out_path`."""
        out = Path(out_path)
        out.parent.mkdir(parents=True, exist_ok=True)
        return self.call("capture", {"target": target}, output_path=out)

    def wait_for(self, args: dict[str, Any], timeout: float = 20.0) -> dict[str, Any]:
        """Wait for a `gtk-mcp` condition to become satisfied."""
        return self.call("wait_for", args, timeout=timeout)

    @staticmethod
    def _close_proc_streams(proc: subprocess.Popen[str]) -> None:
        """Close stdin, stdout, and stderr streams on `proc`, ignoring OS errors."""
        for stream in (proc.stdin, proc.stdout, proc.stderr):
            if stream is None:
                continue
            try:
                stream.close()
            except OSError:
                pass

    def close(self) -> None:
        """Terminate owned processes and clean up temporary session directories."""
        try:
            if self._owns_proc and self.proc is not None:
                _stop_proc_cleanly(self.proc)
            elif self.proc is not None:
                self._close_proc_streams(self.proc)
            self.proc = None
        finally:
            _stop_proc_cleanly(self._dbus_proc)
            self._dbus_proc = None
            if self._dbus_tmpdir is not None:
                self._dbus_tmpdir.cleanup()
                self._dbus_tmpdir = None
            if self._own_tmpdir is not None:
                self._own_tmpdir.cleanup()
                self._own_tmpdir = None


_GTK4_INDEX_THEME_TEMPLATE = (
    "[Icon Theme]\n"
    "Name={icon_theme_name}\n"
    "Comment=Isolated E2E custom icon theme\n"
    "Inherits=hicolor\n"
    "Directories=scalable/apps,scalable/actions\n\n"
    "[scalable/apps]\n"
    "Size=64\n"
    "MinSize=16\n"
    "MaxSize=512\n"
    "Type=Scalable\n\n"
    "[scalable/actions]\n"
    "Size=16\n"
    "MinSize=16\n"
    "MaxSize=64\n"
    "Type=Scalable\n"
)

_ADDON_SYMBOLIC_SVG = (
    '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" width="16" height="16">'
    '<rect x="2" y="2" width="12" height="12" rx="2" fill="currentColor"/>'
    "</svg>\n"
)


def _render_gtk4_theme_css(accent_hex: str, bg_hex: str) -> str:
    """Build custom GTK4 color definition CSS using `accent_hex` and `bg_hex`."""
    return (
        f"@define-color accent_bg_color {accent_hex};\n"
        f"@define-color accent_color {accent_hex};\n"
        "@define-color accent_fg_color #ffffff;\n"
        f"@define-color window_bg_color {bg_hex};\n"
        f"@define-color view_bg_color {bg_hex};\n"
        f"@define-color card_bg_color {bg_hex};\n"
        "@define-color window_fg_color #f3f4f6;\n"
        "@define-color view_fg_color #f3f4f6;\n"
        ":root {\n"
        f"  --accent-bg-color: {accent_hex};\n"
        f"  --accent-color: {accent_hex};\n"
        "  --accent-fg-color: #ffffff;\n"
        "}\n"
    )


def _write_gtk4_icon_theme(
    theme_dir: Path,
    accent_hex: str,
    icon_theme_name: str,
    include_addon_symbolic: bool,
    distro_logos: tuple[str, ...] | list[str],
) -> Path:
    """Populate `index.theme`, distro logo SVGs, and optional symbolic addon icon."""
    apps_dir = theme_dir / "scalable" / "apps"
    actions_dir = theme_dir / "scalable" / "actions"
    apps_dir.mkdir(parents=True, exist_ok=True)
    actions_dir.mkdir(parents=True, exist_ok=True)

    index_theme = theme_dir / "index.theme"
    index_theme.write_text(
        _GTK4_INDEX_THEME_TEMPLATE.format(icon_theme_name=icon_theme_name),
        encoding="utf-8",
    )
    sample_svg = (
        '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64" width="64" height="64">'
        f'<rect width="64" height="64" rx="14" fill="{accent_hex}"/>'
        '<circle cx="32" cy="32" r="16" fill="#ffffff"/>'
        "</svg>\n"
    )
    for logo in distro_logos:
        (apps_dir / f"{logo}.svg").write_text(sample_svg, encoding="utf-8")
    if include_addon_symbolic:
        (actions_dir / "application-x-addon-symbolic.svg").write_text(
            _ADDON_SYMBOLIC_SVG, encoding="utf-8"
        )
    return index_theme


def write_custom_gtk4_theme(
    env: IsolatedEnv,
    accent_hex: str,
    bg_hex: str,
    icon_theme_name: str,
    include_addon_symbolic: bool = False,
    distro_logos: tuple[str, ...] | list[str] = (),
) -> dict[str, Path]:
    """Populate isolated `$XDG_CONFIG_HOME/gtk-4.0/` CSS/settings and `$XDG_DATA_HOME/icons/` theme."""
    gtk4_dir = env.xdg_config / "gtk-4.0"
    gtk4_dir.mkdir(parents=True, exist_ok=True)
    gtk_css = gtk4_dir / "gtk.css"
    gtk_css.write_text(_render_gtk4_theme_css(accent_hex, bg_hex), encoding="utf-8")

    settings_ini = gtk4_dir / "settings.ini"
    settings_ini.write_text(
        "[Settings]\n"
        f"gtk-icon-theme-name={icon_theme_name}\n"
        "gtk-application-prefer-dark-theme=1\n",
        encoding="utf-8",
    )
    theme_dir = env.xdg_data / "icons" / icon_theme_name
    index_theme = _write_gtk4_icon_theme(
        theme_dir, accent_hex, icon_theme_name, include_addon_symbolic, distro_logos
    )
    return {
        "gtk_css": gtk_css,
        "settings_ini": settings_ini,
        "icon_theme_dir": theme_dir,
        "index_theme": index_theme,
    }


def write_desktop_entry(
    env: IsolatedEnv,
    app_id: str,
    name: str,
    icon_value: str,
) -> Path:
    """Write `$XDG_DATA_HOME/applications/<app_id>.desktop`."""
    apps_dir = env.xdg_data / "applications"
    apps_dir.mkdir(parents=True, exist_ok=True)
    fname = app_id if app_id.endswith(".desktop") else f"{app_id}.desktop"
    dest = apps_dir / fname
    dest.write_text(
        "[Desktop Entry]\n"
        "Type=Application\n"
        f"Name={name}\n"
        "Exec=/usr/bin/true\n"
        f"Icon={icon_value}\n"
        "Categories=Utility;\n",
        encoding="utf-8",
    )
    return dest


def write_cached_icon(base_dir: Path, filename: str, fmt: str = "png") -> Path:
    """Write a valid PNG, SVG, JXL, or intentionally corrupt icon file."""
    base_dir.mkdir(parents=True, exist_ok=True)
    dest = base_dir / filename
    dest.parent.mkdir(parents=True, exist_ok=True)
    kind = fmt.strip().lower()
    if kind == "png":
        dest.write_bytes(make_valid_png_bytes(64, 64))
    elif kind == "svg":
        dest.write_text(
            '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64" width="64" height="64">'
            '<rect width="64" height="64" rx="12" fill="#2ec27e"/>'
            '<path d="M18 34 L28 44 L46 22" fill="none" stroke="#ffffff" stroke-width="6" stroke-linecap="round"/>'
            "</svg>\n",
            encoding="utf-8",
        )
    elif kind == "jxl":
        dest.write_bytes(VALID_JXL_64X64_BYTES)
    elif kind == "corrupt":
        dest.write_bytes(b"\x89PNG\r\n\x1a\nCORRUPT-IMAGE-PAYLOAD\x00\xff")
    else:
        raise ValueError(f"Unsupported icon format {fmt!r}")
    return dest


class MockIconServer:
    """Local offline-safe HTTP server on 127.0.0.1:0 serving icon bytes and logging requests."""

    def __init__(self, routes: dict[str, tuple[bytes, str]] | None = None) -> None:
        """Start a daemonized localhost HTTP server populated with optional `routes`."""
        self.routes: dict[str, tuple[bytes, str]] = {}
        self.requests: list[str] = []
        self._lock = threading.Lock()
        parent = self

        class _Handler(http.server.BaseHTTPRequestHandler):
            """Request handler serving registered mock icon payloads."""

            def do_GET(self) -> None:  # noqa: N802
                """Serve a registered icon route or respond 404 while logging the path."""
                req_path = self.path.split("?", 1)[0]
                with parent._lock:
                    parent.requests.append(self.path)
                    entry = parent.routes.get(req_path)
                if entry is None:
                    self.send_response(404)
                    self.end_headers()
                    return
                body, ctype = entry
                self.send_response(200)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                """Suppress default stderr request logging."""
                return

        self._server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        self.port = self._server.server_address[1]
        self.base_url = f"http://127.0.0.1:{self.port}"
        if routes:
            for path, (body, ctype) in routes.items():
                self.register(path, body, ctype)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def register(
        self, path: str, body: bytes, content_type: str = "image/png"
    ) -> str:
        """Register `body` at `path` and return the full mock URL."""
        norm = path if path.startswith("/") else f"/{path}"
        with self._lock:
            self.routes[norm] = (body, content_type)
        return f"{self.base_url}{norm}"

    def __enter__(self) -> MockIconServer:
        """Enter the context manager and return this mock icon server."""
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        """Stop the HTTP server when exiting the context manager."""
        self.close()

    def close(self) -> None:
        """Shut down and close the underlying HTTP server socket."""
        self._server.shutdown()
        self._server.server_close()


_MERMAID_HEADERS = (
    "sequenceDiagram",
    "flowchart ",
    "flowchart",
    "graph ",
    "graph",
    "stateDiagram-v2",
    "stateDiagram",
    "classDiagram",
    "erDiagram",
    "gantt",
    "pie",
    "journey",
)
_SEQ_BLOCK_KEYWORDS = ("alt", "loop", "opt", "par", "critical", "break", "rect")
_MERMAID_DELIM_DELTAS = {
    "(": (0, 1),
    ")": (0, -1),
    "[": (1, 1),
    "]": (1, -1),
    "{": (2, 1),
    "}": (2, -1),
}
_REQUIRED_DYNAMIC_SVGS = ("docs/banner.svg", "docs/architecture.svg")
_README_EXIT_CODES = ("0", "1", "2", "10", "11", "12", "13", "14", "15")
_README_CONFIG_SECTIONS = ("ui", "sources", "behavior", "downloads", "rollback")
_REQUIRED_CLI_SUBCOMMANDS = (
    "detect",
    "list",
    "info",
    "search",
    "install",
    "remove",
    "update",
    "upgrade",
    "sources",
    "config",
    "diagnostics",
    "history",
    "rollback",
)
_REQUIRED_GUI_FLAGS = (
    "--check-updates",
    "--headless-smoke",
    "--settings",
    "--offline",
    "--tab",
    "--reset-cache",
)
_LIVE_CONFIG_PARITY_SPECS = (
    ("ui.theme", "ui", "theme", "raw"),
    ("sources.priority", "sources", "priority", "csv"),
    ("sources.enabled", "sources", "enabled", "csv"),
    ("rollback.max_backups", "rollback", "max_backups", "str"),
    ("offline", "behavior", "offline", "lower"),
    ("downloads.icons", "downloads", "icons", "lower"),
)
_REQUIRED_DOC_FILES = (
    "README.md",
    "CONTRIBUTING.md",
    "AGENTS.md",
    "GEMINI.md",
    "docs/architecture/PLAN.md",
    "docs/design/DESIGN.md",
    ".github/PULL_REQUEST_TEMPLATE.md",
)
_REQUIRED_PR_TEMPLATE_ITEMS = (
    "cargo fmt --all -- --check",
    "cargo clippy --workspace --all-targets --all-features -- -D warnings",
    "cargo clippy -p rpmx --no-default-features -- -D warnings",
    "cargo clippy -p rpmx-gui --no-default-features -- -D warnings",
    "cargo test --workspace --all-features",
    "cargo test -p rpmx-core --no-default-features",
    "cargo-deny --offline --all-features check",
    "1.93.0",
)
_REQUIRED_CONTRIB_TOKENS = (
    "MOCK_BACKEND",
    "tests/e2e/",
    "AGENTS.md",
    "GEMINI.md",
    "docs/design/DESIGN.md",
    "docs/operations/journal.md",
)
_ISSUE_TEMPLATE_EXPECTATIONS = (
    ("bug_report.yml", True),
    ("feature_request.yml", False),
    ("feedback.yml", False),
)
_REQUIRED_DENY_LICENSES = frozenset(
    {"MIT", "Apache-2.0", "Apache-2.0 WITH LLVM-exception", "Unicode-3.0"}
)
_POLKIT_EXPECTATIONS = (
    ("./defaults/allow_any", "no"),
    ("./defaults/allow_inactive", "no"),
    ("./defaults/allow_active", "auth_admin_keep"),
    ("./annotate[@key='org.freedesktop.policykit.exec.path']", "/usr/bin/rpmx"),
    ("./annotate[@key='org.freedesktop.policykit.exec.argv1']", "--elevated-worker"),
)
_REQUIRED_GUI_FILES_ENTRIES = (
    "%{_bindir}/rpmx",
    "%{_bindir}/rpmx-gui",
    "%{_datadir}/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy",
)
_VERIFIED_BADGE_TYPES = ("GtkImage", "GtkButton", "GtkBox", "GtkLabel")
_YAML_KV_RE = re.compile(r"^([A-Za-z0-9_-]+):\s*(.*)$")


def _github_heading_slug(raw_heading: str) -> str:
    """Convert a markdown or HTML heading title into a GitHub-style anchor slug."""
    txt = re.sub(r"<[^>]+>", "", raw_heading)
    txt = re.sub(r"`([^`]*)`", r"\1", txt)
    txt = re.sub(r"\[([^\]]+)\]\([^)]+\)", r"\1", txt)
    txt = txt.replace("*", "").replace("_", "").strip().lower()
    out_chars: list[str] = []
    for ch in txt:
        if ch.isalnum() or ch == "_":
            out_chars.append(ch)
        elif ch in (" ", "-"):
            out_chars.append("-")
    return "".join(out_chars)


def _strip_mermaid_quoted(line: str) -> str:
    """Replace double-quoted Mermaid label contents with empty quotes."""
    return re.sub(r'"[^"]*"', '""', line)


def _consume_forward_arrow(line: str, i: int) -> tuple[str, int]:
    """Consume a forward Mermaid arrow starting at `-`, `=`, or `.`."""
    n = len(line)
    j = i
    while j < n and line[j] in "-=.":
        j += 1
    if j < n and line[j] == ">":
        k = j
        while k < n and line[k] == ">":
            k += 1
        return " ", k
    return line[i:j], j


def _consume_backward_arrow(line: str, i: int) -> tuple[str, int] | None:
    """Consume a backward Mermaid arrow starting at `<-`, or return None."""
    n = len(line)
    if i + 2 >= n or line[i + 1] != "-" or line[i + 2] not in "-=.":
        return None
    k = i + 1
    while k < n and line[k] in "-=.":
        k += 1
    return " ", k


def _strip_mermaid_arrows(line: str) -> str:
    """Replace Mermaid arrow tokens with spaces without regex backtracking."""
    out: list[str] = []
    i = 0
    n = len(line)
    while i < n:
        ch = line[i]
        if ch in "-=.":
            tok, i = _consume_forward_arrow(line, i)
            out.append(tok)
            continue
        if ch == "<":
            back = _consume_backward_arrow(line, i)
            if back is not None:
                tok, i = back
                out.append(tok)
                continue
        out.append(ch)
        i += 1
    return "".join(out)


def _check_mermaid_header(non_empty: list[str], index: int) -> str:
    """Validate that a Mermaid block is non-empty and starts with a known header."""
    if not non_empty:
        raise AssertionError(f"Mermaid block #{index} is empty")
    header = non_empty[0]
    if not any(header == kw or header.startswith(kw) for kw in _MERMAID_HEADERS):
        raise AssertionError(
            f"Mermaid block #{index} has unrecognized diagram header: {header!r}"
        )
    return header


def _update_mermaid_seq_stack(
    first_tok: str, block_stack: list[str], index: int, lineno: int
) -> None:
    """Update nested block stack state for a `sequenceDiagram` statement."""
    if first_tok in _SEQ_BLOCK_KEYWORDS:
        block_stack.append(first_tok)
    elif first_tok == "else":
        if not block_stack or block_stack[-1] != "alt":
            raise AssertionError(f"Mermaid block #{index} line {lineno}: 'else' outside 'alt'")
    elif first_tok == "end":
        if not block_stack:
            raise AssertionError(f"Mermaid block #{index} line {lineno}: unexpected 'end'")
        block_stack.pop()


def _update_mermaid_flow_stack(
    first_tok: str, block_stack: list[str], index: int, lineno: int
) -> None:
    """Update nested subgraph stack state for a `flowchart`/`graph` statement."""
    if first_tok == "subgraph":
        block_stack.append("subgraph")
    elif first_tok == "end":
        if not block_stack:
            raise AssertionError(f"Mermaid block #{index} line {lineno}: unexpected 'end'")
        block_stack.pop()


def _update_mermaid_delims(
    cleaned: str, depths: list[int], index: int, lineno: int, raw_line: str
) -> None:
    """Track balanced `()`, `[]`, and `{}` delimiters on one Mermaid line."""
    for ch in cleaned:
        spec = _MERMAID_DELIM_DELTAS.get(ch)
        if spec is None:
            continue
        slot, delta = spec
        depths[slot] += delta
        if depths[slot] < 0:
            raise AssertionError(
                f"Mermaid block #{index} line {lineno}: unmatched closing delimiter in {raw_line!r}"
            )


def _process_mermaid_line(
    raw_line: str,
    is_seq: bool,
    is_flow: bool,
    block_stack: list[str],
    depths: list[int],
    index: int,
    lineno: int,
) -> None:
    """Validate block nesting and delimiter balance for one Mermaid statement line."""
    stripped = raw_line.strip()
    first_tok = stripped.split(None, 1)[0]
    if is_seq:
        _update_mermaid_seq_stack(first_tok, block_stack, index, lineno)
    elif is_flow:
        _update_mermaid_flow_stack(first_tok, block_stack, index, lineno)
    cleaned = _strip_mermaid_arrows(_strip_mermaid_quoted(stripped))
    _update_mermaid_delims(cleaned, depths, index, lineno, raw_line)


def _validate_mermaid_block(block: str, index: int) -> None:
    """Validate header, nested blocks, and delimiter balance for one Mermaid block."""
    non_empty = [
        ln.strip() for ln in block.splitlines() if ln.strip() and not ln.strip().startswith("%%")
    ]
    header = _check_mermaid_header(non_empty, index)
    is_seq = header.startswith("sequenceDiagram")
    is_flow = header.startswith("flowchart") or header.startswith("graph")
    block_stack: list[str] = []
    depths = [0, 0, 0]
    for lineno, raw_line in enumerate(non_empty[1:], start=2):
        _process_mermaid_line(raw_line, is_seq, is_flow, block_stack, depths, index, lineno)
    if block_stack:
        raise AssertionError(f"Mermaid block #{index} has unclosed block(s): {block_stack!r}")
    if any(depths):
        raise AssertionError(
            f"Mermaid block #{index} has unbalanced delimiters "
            f"(paren={depths[0]}, bracket={depths[1]}, brace={depths[2]})"
        )


def _check_svg_attr_safety(attr_name: str, attr_val: str, svg_name: str) -> None:
    """Reject inline event handlers and dangerous URI schemes on an SVG attribute."""
    attr_local = attr_name.rsplit("}", 1)[-1].lower()
    if attr_local.startswith("on"):
        raise AssertionError(f"Forbidden inline event handler {attr_name!r} in {svg_name}")
    if attr_local in ("href", "src"):
        val_norm = re.sub(r"[\s\x00-\x1f]+", "", str(attr_val)).lower()
        if val_norm.startswith(("javascript:", "vbscript:", "data:text/html")):
            raise AssertionError(
                f"Forbidden unsafe URI in {attr_name!r} of {svg_name}: {attr_val!r}"
            )


def _check_svg_element_safety(elem: ET.Element, svg_name: str) -> bool:
    """Validate one SVG element for safety and return True if it defines animation."""
    local = elem.tag.rsplit("}", 1)[-1].lower()
    if local == "script":
        raise AssertionError(f"Forbidden <script> element found in {svg_name}")
    for attr_name, attr_val in elem.attrib.items():
        _check_svg_attr_safety(attr_name, attr_val, svg_name)
    if local in ("animate", "animatemotion", "animatetransform"):
        return True
    return local == "style" and bool(elem.text) and "@keyframes" in elem.text


def _parse_svg_viewbox_dims(vb: str, svg_name: str) -> tuple[float, float]:
    """Parse width and height from an SVG `viewBox` string."""
    vb_parts = [p for p in re.split(r"[\s,]+", vb) if p]
    if len(vb_parts) != 4:
        raise AssertionError(f"{svg_name} missing/invalid viewBox: {vb!r}")
    try:
        _, _, vb_w, vb_h = (float(x) for x in vb_parts)
    except ValueError as exc:
        raise AssertionError(f"{svg_name} non-numeric viewBox: {vb!r}") from exc
    return vb_w, vb_h


def _validate_svg_viewbox(root: ET.Element, svg_name: str) -> None:
    """Verify the SVG root tag and a valid positive 4-value `viewBox`."""
    if not root.tag.lower().endswith("svg"):
        raise AssertionError(f"{svg_name} root tag is not <svg>: {root.tag!r}")
    vb = (root.attrib.get("viewBox") or "").strip()
    vb_w, vb_h = _parse_svg_viewbox_dims(vb, svg_name)
    if vb_w <= 0 or vb_h <= 0:
        raise AssertionError(f"{svg_name} non-positive viewBox dimensions: {vb!r}")


def _validate_single_svg(svg_path: Path, xmllint: str | None) -> bool:
    """Validate one SVG file's XML, `xmllint`, viewBox, safety, and animation presence."""
    raw = svg_path.read_text(encoding="utf-8")
    try:
        root = ET.fromstring(raw)  # nosec B314
    except ET.ParseError as exc:
        raise AssertionError(f"Malformed SVG XML in {svg_path.name}: {exc}") from exc
    if xmllint:
        lint = subprocess.run(
            [xmllint, "--noout", str(svg_path)], capture_output=True, text=True, timeout=10
        )
        if lint.returncode != 0:
            raise AssertionError(f"xmllint failed for {svg_path.name}: {lint.stderr.strip()}")
    _validate_svg_viewbox(root, svg_path.name)
    # Check every element without short-circuiting so animations cannot mask unsafe tags.
    has_anim = False
    for elem in root.iter():
        if _check_svg_element_safety(elem, svg_path.name):
            has_anim = True
    return has_anim


def _validate_assets_svgs(repo_root: Path) -> tuple[int, dict[str, bool]]:
    """Validate all `assets/**/*.svg` files and enforce required animated assets."""
    assets_dir = repo_root / "assets"
    if not assets_dir.is_dir():
        raise AssertionError(f"Missing assets directory at {assets_dir}")
    svg_files = sorted(assets_dir.rglob("*.svg"))
    if not svg_files:
        raise AssertionError(f"No SVG files found in {assets_dir}")
    xmllint = shutil.which("xmllint")
    dynamic_svgs = {
        p.relative_to(assets_dir).as_posix(): _validate_single_svg(p, xmllint)
        for p in svg_files
    }
    for required_dynamic in _REQUIRED_DYNAMIC_SVGS:
        if required_dynamic not in dynamic_svgs:
            raise AssertionError(f"Missing required asset assets/{required_dynamic}")
        if not dynamic_svgs[required_dynamic]:
            raise AssertionError(
                f"assets/{required_dynamic} must contain CSS @keyframes or SMIL animation"
            )
    return len(svg_files), dynamic_svgs


@dataclass
class _ReadmeScanState:
    """Mutable parser state while scanning `README.md` fences and headings."""

    in_fence: bool = False
    fence_char: str = ""
    fence_lang: str = ""
    fence_buf: list[str] = field(default_factory=list)
    mermaid_blocks: list[str] = field(default_factory=list)
    toml_blocks: list[str] = field(default_factory=list)
    outside_lines: list[str] = field(default_factory=list)
    headings: dict[str, int] = field(default_factory=dict)
    slug_counts: dict[str, int] = field(default_factory=dict)


def _record_heading_slug(
    raw_title: str, headings: dict[str, int], slug_counts: dict[str, int]
) -> None:
    """Register a unique GitHub heading slug for `raw_title`."""
    base = _github_heading_slug(raw_title)
    cnt = slug_counts.get(base, 0)
    slug = base if cnt == 0 else f"{base}-{cnt}"
    slug_counts[base] = cnt + 1
    headings[slug] = 1


def _handle_readme_fence_marker(state: _ReadmeScanState, marker: str, info: str) -> bool:
    """Process a fenced code block boundary line and return True if consumed."""
    if not state.in_fence:
        state.in_fence = True
        state.fence_char = marker[0]
        state.fence_lang = info.split()[0] if info else ""
        state.fence_buf = []
        return True
    if marker[0] != state.fence_char:
        return False
    content = "\n".join(state.fence_buf)
    if state.fence_lang == "mermaid":
        state.mermaid_blocks.append(content)
    elif state.fence_lang == "toml":
        state.toml_blocks.append(content)
    state.in_fence = False
    state.fence_char = ""
    state.fence_lang = ""
    state.fence_buf = []
    return True


def _record_readme_outside_line(state: _ReadmeScanState, line: str) -> None:
    """Record a non-fenced README line and index any Markdown or HTML headings."""
    state.outside_lines.append(line)
    m_h = re.match(r"^#{1,6}\s+(.+?)\s*#*\s*$", line)
    if m_h:
        _record_heading_slug(m_h.group(1), state.headings, state.slug_counts)
    for hm in re.finditer(r"<h[1-6][^>]*>(.*?)</h[1-6]>", line, flags=re.IGNORECASE):
        _record_heading_slug(hm.group(1), state.headings, state.slug_counts)


def _parse_readme_sections(
    readme_text: str,
) -> tuple[list[str], list[str], list[str], dict[str, int]]:
    """Extract Mermaid blocks, TOML blocks, non-fenced lines, and heading slugs."""
    state = _ReadmeScanState()
    for line in readme_text.splitlines():
        m_fence = re.match(r"^\s*(```+|~~~+)\s*(.*)$", line)
        if m_fence and _handle_readme_fence_marker(
            state, m_fence.group(1), m_fence.group(2).strip().lower()
        ):
            continue
        if state.in_fence:
            state.fence_buf.append(line)
        else:
            _record_readme_outside_line(state, line)
    if state.in_fence:
        raise AssertionError("README.md contains an unclosed fenced code block")
    return state.mermaid_blocks, state.toml_blocks, state.outside_lines, state.headings


def _extract_markdown_targets(outside_text: str, *, allow_angle_dest: bool = False) -> list[str]:
    """Extract Markdown and HTML `src`/`href` link targets from non-code text."""
    targets: list[str] = []
    if allow_angle_dest:
        pattern = r"!?\[[^\]]*\]\((?:<([^>\n]+)>|([^)\s]+))(?:\s+[\"'][^\"']*[\"'])?\)"
        for m in re.finditer(pattern, outside_text):
            targets.append((m.group(1) or m.group(2) or "").strip())
    else:
        pattern = r"!?\[[^\]]*\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)"
        for m in re.finditer(pattern, outside_text):
            targets.append(m.group(1).strip())
    for m in re.finditer(r"""<(?:img|a)\b[^>]*?\b(?:src|href)=["']([^"']+)["']""", outside_text):
        targets.append(m.group(1).strip())
    return targets


def _validate_readme_links(repo_root: Path, outside_text: str, headings: dict[str, int]) -> int:
    """Validate relative file links and `#anchor` links in `README.md`."""
    checked_links = 0
    for target in _extract_markdown_targets(outside_text):
        if target.startswith(("http://", "https://", "mailto:", "data:")):
            continue
        checked_links += 1
        if target.startswith("#"):
            if target[1:] not in headings:
                raise AssertionError(
                    f"Broken heading anchor {target!r} in README.md (known: {sorted(headings)})"
                )
            continue
        rel_part = target.split("#", 1)[0].split("?", 1)[0]
        if not rel_part:
            continue
        resolved = (repo_root / rel_part).resolve()
        if not resolved.exists():
            raise AssertionError(
                f"Broken relative link {target!r} in README.md (missing {resolved})"
            )
    return checked_links


def _merge_toml_section(
    sec: str, sec_val: dict[str, Any], parsed_toml: dict[str, Any], seen: dict[tuple[str, str], Any]
) -> None:
    """Merge one TOML config section while rejecting conflicting duplicate keys."""
    merged_sec = parsed_toml.setdefault(sec, {})
    for k, v in sec_val.items():
        key_pair = (sec, str(k))
        if key_pair in seen and seen[key_pair] != v:
            raise AssertionError(
                f"Conflicting TOML values in README.md for {sec}.{k}: {seen[key_pair]!r} vs {v!r}"
            )
        seen[key_pair] = v
        merged_sec[k] = v


def _check_readme_toml_ui_theme(doc: dict[str, Any]) -> None:
    """Assert that a parsed README TOML snippet defaults `[ui].theme` to `'system'`."""
    ui_sec = doc.get("ui")
    if isinstance(ui_sec, dict) and ui_sec.get("theme") != "system":
        raise AssertionError(
            f"README.md TOML [ui].theme must default to 'system', got {ui_sec.get('theme')!r}"
        )


def _check_merged_toml_theme(parsed_toml: dict[str, Any]) -> None:
    """Ensure merged README TOML snippets with `[ui]`/`[sources]` default theme to `'system'`."""
    if not (parsed_toml and ("ui" in parsed_toml or "sources" in parsed_toml)):
        return
    theme = parsed_toml.get("ui", {}).get("theme")
    if theme != "system":
        raise AssertionError(
            f"README.md TOML [ui].theme must default to 'system', got {theme!r}"
        )


def _validate_readme_toml_blocks(toml_blocks: list[str]) -> dict[str, Any]:
    """Parse README TOML config snippets and verify `[ui].theme == 'system'`."""
    parsed_toml: dict[str, Any] = {}
    seen_keys: dict[tuple[str, str], Any] = {}
    for tb in toml_blocks:
        try:
            doc = tomllib.loads(tb)
        except tomllib.TOMLDecodeError as exc:
            raise AssertionError(f"Invalid TOML example in README.md: {exc}") from exc
        _check_readme_toml_ui_theme(doc)
        for sec in _README_CONFIG_SECTIONS:
            sec_val = doc.get(sec)
            if isinstance(sec_val, dict):
                _merge_toml_section(sec, sec_val, parsed_toml, seen_keys)
    _check_merged_toml_theme(parsed_toml)
    return parsed_toml


def _make_clean_doc_env(td_path: Path) -> dict[str, str]:
    """Build a minimal isolated environment for doc-parity CLI invocations."""
    empty_cfg = td_path / "config.toml"
    empty_cfg.write_text("", encoding="utf-8")
    clean_env = os.environ.copy()
    for k in SENSITIVE_HOST_ENV_KEYS:
        clean_env.pop(k, None)
    clean_env.update(
        {
            "HOME": str(td_path),
            "XDG_CONFIG_HOME": str(td_path / "cfg"),
            "XDG_DATA_HOME": str(td_path / "data"),
            "XDG_CACHE_HOME": str(td_path / "cache"),
            "XDG_STATE_HOME": str(td_path / "state"),
            "RPMX_CONFIG": str(empty_cfg),
        }
    )
    return clean_env


def _parse_live_config_output(stdout: str) -> dict[str, str]:
    """Parse `rpmx --output json config list` lines into a `{key: value}` map."""
    live_config: dict[str, str] = {}
    for line in stdout.splitlines():
        if not line.strip():
            continue
        ev = json.loads(line)
        if ev.get("type") == "item" and ev.get("kind") == "config-entry":
            d = ev.get("data", {})
            if "key" in d and "value" in d:
                live_config[str(d["key"])] = str(d["value"])
    return live_config


def _verify_live_cli_help(rbin: Path, clean_env: dict[str, str], readme_text: str) -> None:
    """Confirm every required CLI subcommand exists in `rpmx --help` and `README.md`."""
    help_proc = subprocess.run(
        [str(rbin), "--help"], env=clean_env, capture_output=True, text=True, timeout=15
    )
    if help_proc.returncode != 0:
        raise AssertionError(f"rpmx --help failed: {help_proc.stderr}")
    for subcmd in _REQUIRED_CLI_SUBCOMMANDS:
        if subcmd not in help_proc.stdout:
            raise AssertionError(f"rpmx --help missing subcommand {subcmd!r}")
        if subcmd not in readme_text:
            raise AssertionError(f"README.md missing CLI subcommand {subcmd!r}")


def _format_doc_config_val(parsed_toml: dict[str, Any], sec: str, field_name: str, mode: str) -> Any:
    """Format a README TOML field for comparison with `rpmx config list` output."""
    section_map = parsed_toml.get(sec, {})
    if mode == "raw":
        return section_map.get(field_name)
    if mode == "csv":
        return ",".join(section_map.get(field_name, []))
    if mode == "str":
        return str(section_map.get(field_name, ""))
    return str(section_map.get(field_name, "")).lower()


def _verify_live_config_parity(parsed_toml: dict[str, Any], live_config: dict[str, str]) -> None:
    """Verify README TOML config defaults match live `rpmx config list` values."""
    if not (parsed_toml and live_config):
        return
    for live_key, sec, field_name, mode in _LIVE_CONFIG_PARITY_SPECS:
        if live_key not in live_config:
            continue
        doc_val = _format_doc_config_val(parsed_toml, sec, field_name, mode)
        if doc_val != live_config[live_key]:
            raise AssertionError(
                f"README.md {sec}.{field_name}={doc_val!r} != live {live_config[live_key]!r}"
            )


def _verify_live_rpmx_docs(
    rbin: Path, parsed_toml: dict[str, Any], readme_text: str
) -> dict[str, str]:
    """Run live `rpmx config list` and `--help` parity checks when `rbin` is executable."""
    if not (rbin.is_file() and os.access(rbin, os.X_OK)):
        return {}
    with tempfile.TemporaryDirectory(prefix="rpmx-doc-check-") as td:
        clean_env = _make_clean_doc_env(Path(td))
        cfg_proc = subprocess.run(
            [str(rbin), "--output", "json", "config", "list"],
            env=clean_env,
            capture_output=True,
            text=True,
            timeout=15,
        )
        if cfg_proc.returncode != 0:
            raise AssertionError(
                f"rpmx config list failed (rc={cfg_proc.returncode}): {cfg_proc.stderr}"
            )
        live_config = _parse_live_config_output(cfg_proc.stdout)
        _verify_live_cli_help(rbin, clean_env, readme_text)
        _verify_live_config_parity(parsed_toml, live_config)
        return live_config


def _verify_live_gui_help(gbin: Path, readme_text: str) -> None:
    """Confirm every required GUI flag appears in `rpmx-gui --help` and `README.md`."""
    if not (gbin.is_file() and os.access(gbin, os.X_OK)):
        return
    gui_help = subprocess.run(
        [str(gbin), "--help"], capture_output=True, text=True, timeout=15
    )
    if gui_help.returncode != 0:
        raise AssertionError(f"rpmx-gui --help failed: {gui_help.stderr}")
    for flag in _REQUIRED_GUI_FLAGS:
        if flag not in gui_help.stdout:
            raise AssertionError(f"rpmx-gui --help missing flag {flag!r}")
        if flag not in readme_text:
            raise AssertionError(f"README.md missing rpmx-gui flag {flag!r}")


def _check_readme_contract_basics(readme_text: str, mermaid_blocks: list[str]) -> None:
    """Validate Mermaid diagram syntax and documented CLI exit codes in `README.md`."""
    if not mermaid_blocks:
        raise AssertionError("README.md must contain at least one Mermaid diagram")
    for idx, mb in enumerate(mermaid_blocks, start=1):
        _validate_mermaid_block(mb, idx)
    for code in _README_EXIT_CODES:
        if not re.search(rf"(?<!\d){re.escape(code)}(?!\d)", readme_text):
            raise AssertionError(f"README.md missing documented exit code {code}")


def validate_readme_and_svgs(
    repo_root: Path,
    *,
    rpmx_bin: Path | None = None,
    rpmx_gui_bin: Path | None = None,
    check_live_binaries: bool = True,
) -> dict[str, Any]:
    """Validate `assets/**/*.svg`, `README.md` links/anchors/Mermaid/branding, and live CLI/config parity."""
    readme_path = repo_root / "README.md"
    if not readme_path.is_file():
        raise AssertionError(f"Missing README.md at {readme_path}")
    readme_text = readme_path.read_text(encoding="utf-8")
    svg_count, dynamic_svgs = _validate_assets_svgs(repo_root)
    if "YAPA" not in readme_text or "rpmx" not in readme_text:
        raise AssertionError("README.md must preserve YAPA and rpmx branding")

    mermaid_blocks, toml_blocks, outside_lines, headings = _parse_readme_sections(readme_text)
    _check_readme_contract_basics(readme_text, mermaid_blocks)
    checked_links = _validate_readme_links(repo_root, "\n".join(outside_lines), headings)
    parsed_toml = _validate_readme_toml_blocks(toml_blocks)
    live_config: dict[str, str] = {}
    if check_live_binaries:
        live_config = _verify_live_rpmx_docs(
            rpmx_bin or resolve_rpmx_bin(), parsed_toml, readme_text
        )
        _verify_live_gui_help(rpmx_gui_bin or resolve_rpmx_gui_bin(), readme_text)
    return {
        "svg_count": svg_count,
        "dynamic_svgs": dynamic_svgs,
        "mermaid_count": len(mermaid_blocks),
        "checked_links": checked_links,
        "live_config": live_config,
    }


def _reject_legacy_verified_text(row_texts: list[str], subtitle: str | None) -> None:
    """Reject legacy `"Verified"` pill labels and `"Verified • "` subtitle prefixes."""
    for txt in row_texts:
        norm = txt.strip().lower()
        if norm in ("verified", "[verified]"):
            raise AssertionError(
                f"Legacy 'Verified' pill label must be removed under F1, found {txt!r} in {row_texts!r}"
            )
        if norm.startswith(("verified •", "verified \u2022")):
            raise AssertionError(
                f"Legacy 'Verified • ' subtitle prefix must be removed under F1, found {txt!r}"
            )
    if subtitle is not None and subtitle.strip().lower().startswith(("verified •", "verified \u2022")):
        raise AssertionError(
            f"Legacy 'Verified • ' subtitle prefix must be removed under F1, got {subtitle!r}"
        )


def _first_non_empty_field(widget: dict[str, Any], keys: tuple[str, ...]) -> str:
    """Return the first stripped non-empty value among `keys` in `widget`."""
    for key in keys:
        val = str(widget.get(key) or "").strip()
        if val:
            return val
    return ""


def _assert_verified_widget_metadata(verified_widget: dict[str, Any] | None) -> None:
    """Verify the compact verified symbol widget exposes tooltip and accessible text."""
    if not verified_widget:
        raise AssertionError(
            "Expected compact verified symbol widget beside package name, got None"
        )
    tooltip = _first_non_empty_field(verified_widget, ("tooltip_text", "tooltip"))
    a11y_text = _first_non_empty_field(
        verified_widget,
        ("accessible_label", "label", "accessible_description", "description"),
    )
    if not tooltip:
        raise AssertionError(
            f"Verified symbol widget must expose a non-empty hover tooltip: {verified_widget!r}"
        )
    if not a11y_text:
        raise AssertionError(
            f"Verified symbol widget must expose an accessible label or description: {verified_widget!r}"
        )
    if _first_non_empty_field(verified_widget, ("text",)).lower() in ("verified", "[verified]"):
        raise AssertionError(
            f"Verified symbol widget must be a compact symbol, not a 'Verified' pill: {verified_widget!r}"
        )


def assert_gui_verified_symbol_contract(
    row_texts: list[str],
    *,
    subtitle: str | None = None,
    verified_widget: dict[str, Any] | None = None,
    expect_verified: bool = True,
) -> None:
    """Enforce F1 verified symbol contract and reject legacy `"Verified"` pill / `"Verified • "` subtitle."""
    _reject_legacy_verified_text(row_texts, subtitle)
    if expect_verified:
        _assert_verified_widget_metadata(verified_widget)
    elif verified_widget:
        raise AssertionError(
            f"Unverified/unknown package row must NOT show a verified symbol: {verified_widget!r}"
        )


def is_verified_badge_candidate(
    widget_type: str,
    css_classes: list[str],
    tooltip: str,
    a11y_label: str,
    a11y_desc: str,
    text: str = "",
) -> bool:
    """Return True iff widget attributes represent a verified badge/pill, ignoring action buttons & 'unverified'."""
    css_lower = [c.lower() for c in css_classes]
    if "rpmx-verified-badge" in css_lower:
        return True
    text_norm = text.strip().lower()
    if widget_type == "GtkButton" and (
        "rpmx-btn" in css_lower
        or text_norm in ("install", "remove", "update", "upgrade", "launch", "open", "details", "cancel")
    ):
        return False
    combined = " ".join(
        [*css_lower, tooltip.lower(), a11y_label.lower(), a11y_desc.lower(), text_norm]
    )
    return bool(re.search(r"\bverified\b", combined))


def _read_row_labels(session: GtkMcpSession, row_id: str) -> list[str]:
    """Read visible label strings inside the expander row identified by `row_id`."""
    label_res = session.query(
        {
            "type_name": "GtkLabel",
            "ancestor": {"automation_id": row_id},
            "state": {"visible": True, "mapped": True},
        }
    )
    row_texts: list[str] = []
    for m in label_res.get("matches", []):
        txt = m.get("text") or session.get_property(m["ref"], "label")
        if isinstance(txt, str) and txt.strip():
            row_texts.append(txt.strip())
    return row_texts


def _read_row_icon_props(
    session: GtkMcpSession, row_id: str
) -> tuple[dict[str, Any], str | None]:
    """Inspect the primary package icon inside `.rpmx-icon-frame` for `row_id`."""
    frame_imgs = session.query(
        {
            "type_name": "GtkImage",
            "ancestor": {"css_class": "rpmx-icon-frame", "ancestor": {"automation_id": row_id}},
            "state": {"visible": True, "mapped": True},
        }
    ).get("matches", [])
    if not frame_imgs:
        return {}, None
    ref = frame_imgs[0]["ref"]
    props = session.get_property(
        ref, ["icon-name", "file", "paintable", "storage-type", "pixel-size"]
    )
    return props, ref


def _extract_a11y_text(a11y: dict[str, Any]) -> tuple[str, str]:
    """Extract accessible `(label, description)` strings from `inspect_accessible` output."""
    fields = a11y.get("fields", {})
    label = str(
        (fields.get("label") or {}).get("value")
        or (fields.get("name") or {}).get("value")
        or ""
    ).strip()
    desc = str((fields.get("description") or {}).get("value") or "").strip()
    return label, desc


def _inspect_verified_candidate(
    session: GtkMcpSession, type_cand: str, match: dict[str, Any]
) -> dict[str, Any] | None:
    """Return widget metadata if `match` represents a verified badge/symbol candidate."""
    ref = match["ref"]
    style = session.inspect_style(ref)
    css_raw = style.get("css_classes", [])
    css_classes = [c.lower() for c in css_raw]
    props = session.get_property(ref, ["tooltip-text", "name"])
    tooltip = str(props.get("tooltip-text") or "").strip()
    a11y_label, a11y_desc = _extract_a11y_text(
        session.inspect_accessible(ref, allow_atspi=True)
    )
    widget_text = str(match.get("text") or "").strip()
    if not is_verified_badge_candidate(
        type_cand, css_classes, tooltip, a11y_label, a11y_desc, widget_text
    ):
        return None
    return {
        "ref": ref,
        "type": type_cand,
        "css_classes": css_raw,
        "tooltip_text": tooltip,
        "accessible_label": a11y_label,
        "accessible_description": a11y_desc,
        "text": widget_text,
    }


def _find_verified_widget(
    session: GtkMcpSession, row_id: str, icon_ref: str | None
) -> dict[str, Any] | None:
    """Search visible descendants of `row_id` for a verified symbol widget."""
    for type_cand in _VERIFIED_BADGE_TYPES:
        matches = session.query(
            {
                "type_name": type_cand,
                "ancestor": {"automation_id": row_id},
                "state": {"visible": True, "mapped": True},
            }
        ).get("matches", [])
        for m in matches:
            if icon_ref is not None and m["ref"] == icon_ref:
                continue
            found = _inspect_verified_candidate(session, type_cand, m)
            if found is not None:
                return found
    return None


def _inspect_row_once(
    session: GtkMcpSession, row_id: str, timeout_ms: int
) -> dict[str, Any]:
    """Wait for `row_id` and collect its labels, package icon, and verified widget."""
    wf = session.wait_for(
        {"target": {"automation_id": row_id}, "condition": "exists", "timeout_ms": timeout_ms},
        timeout=max(10.0, timeout_ms / 1000.0 + 5.0),
    )
    if not wf.get("satisfied", True):
        raise AssertionError(f"Package row {row_id!r} did not appear: {wf!r}")
    row_texts = _read_row_labels(session, row_id)
    pkg_icon_props, icon_ref = _read_row_icon_props(session, row_id)
    verified_widget = _find_verified_widget(session, row_id, icon_ref)
    return {
        "row_id": row_id,
        "row_texts": row_texts,
        "package_icon": pkg_icon_props,
        "verified_widget": verified_widget,
    }


def inspect_package_row_via_mcp(
    session: GtkMcpSession,
    source: str,
    pkg_name: str,
    *,
    timeout_ms: int = 10000,
) -> dict[str, Any]:
    """Inspect a visible `adw::ExpanderRow` for `(source, pkg_name)` via `gtk-mcp`."""
    row_id = f"pkg-row::{source}::{pkg_name}"
    last_stale: AssertionError | None = None
    for attempt in range(3):
        try:
            return _inspect_row_once(session, row_id, timeout_ms)
        except AssertionError as exc:
            if "stale_reference" in str(exc) and attempt < 2:
                last_stale = exc
                session.settle(0.35)
                continue
            raise
    if last_stale is not None:
        raise last_stale
    raise AssertionError(f"Failed to inspect package row {row_id!r}")


def find_hero_image_via_mcp(session: GtkMcpSession) -> dict[str, Any]:
    """Read Dashboard hero OS logo `GtkImage` properties via `gtk-mcp`."""
    matches = session.query(
        {
            "type_name": "GtkImage",
            "ancestor": {"css_class": "rpmx-hero-card"},
            "state": {"visible": True, "mapped": True},
        }
    ).get("matches", [])
    if not matches:
        raise AssertionError("No visible GtkImage found inside .rpmx-hero-card")
    return session.get_property(
        matches[0]["ref"],
        ["icon-name", "file", "paintable", "storage-type", "pixel-size"],
    )


def _is_benign_overlap(finding: dict[str, Any], evidence: dict[str, Any]) -> bool:
    """Return True for benign `GtkOverlay` or `AdwDialogHost` sibling overlaps."""
    if finding.get("check") != "overlapping_siblings":
        return False
    parent_type = evidence.get("parent_type")
    return parent_type == "GtkOverlay" or (
        parent_type == "AdwDialogHost" and finding.get("type") == "AdwDialog"
    )


def _is_benign_headerbar_overhang(finding: dict[str, Any], evidence: dict[str, Any]) -> bool:
    """Return True for a <=1px partial `AdwHeaderBar` border overhang."""
    if (
        finding.get("check") != "outside_parent"
        or finding.get("type") != "AdwHeaderBar"
        or evidence.get("fully_outside") is not False
    ):
        return False
    overflow = evidence.get("overflow_px")
    return isinstance(overflow, dict) and bool(overflow) and all(
        isinstance(v, (int, float)) and v <= 1.0 for v in overflow.values()
    )


def filter_real_layout_findings(audit_result: dict[str, Any]) -> list[dict[str, Any]]:
    """Filter out benign Libadwaita/GTK layout artifacts (`GtkOverlay` / `AdwDialogHost` modal overlaps & 1px `AdwHeaderBar` border overhang)."""
    real: list[dict[str, Any]] = []
    for f in audit_result.get("findings", []):
        ev = f.get("evidence") or {}
        if _is_benign_overlap(f, ev) or _is_benign_headerbar_overhang(f, ev):
            continue
        real.append(f)
    return real


def inspect_button_layouts_via_mcp(
    session: GtkMcpSession, button_texts: tuple[str, ...] | list[str]
) -> dict[str, dict[str, Any]]:
    """Measure button allocation & label wrap properties for named visible GtkButtons."""
    results: dict[str, dict[str, Any]] = {}
    for text in button_texts:
        matches = session.query(
            {
                "type_name": "GtkButton",
                "text": text,
                "state": {"visible": True, "mapped": True},
            }
        ).get("matches", [])
        if not matches:
            continue
        btn_ref = matches[0]["ref"]
        layout = session.inspect_layout(btn_ref)
        lbl_matches = session.query(
            {"type_name": "GtkLabel", "ancestor": {"text": text, "type_name": "GtkButton"}}
        ).get("matches", [])
        lbl_props = (
            session.get_property(lbl_matches[0]["ref"], ["wrap", "lines", "ellipsize", "label"])
            if lbl_matches
            else {}
        )
        results[text] = {
            "allocation": layout.get("allocation", {}),
            "measure": layout.get("measure", {}),
            "bounds_in_root": layout.get("bounds_in_root", {}),
            "label": lbl_props,
        }
    return results


def _count_char_run(text: str, start: int, target: str) -> int:
    """Return the index just past consecutive `target` characters starting at `start`."""
    idx = start
    n = len(text)
    while idx < n and text[idx] == target:
        idx += 1
    return idx


def _find_matching_backtick_run(part: str, start: int, tick_len: int) -> int:
    """Return the end index past the matching N-backtick run, or `-1` if unmatched."""
    k = start
    n = len(part)
    while k < n:
        if part[k] != "`":
            k += 1
            continue
        m = _count_char_run(part, k, "`")
        if m - k == tick_len:
            return m
        k = m
    return -1


def _strip_paragraph_code_spans(part: str) -> str:
    """Strip inline N-backtick code spans within a single paragraph string."""
    out_chars: list[str] = []
    i = 0
    n = len(part)
    while i < n:
        if part[i] != "`":
            out_chars.append(part[i])
            i += 1
            continue
        j = _count_char_run(part, i, "`")
        matched_end = _find_matching_backtick_run(part, j, j - i)
        if matched_end != -1:
            i = matched_end
        else:
            out_chars.append(part[i:j])
            i = j
    return "".join(out_chars)


def _strip_inline_code_spans(text: str) -> str:
    """Strip CommonMark N-backtick inline code spans within each paragraph."""
    paragraphs = re.split(r"(\n\s*\n)", text)
    return "".join(
        part if not part or (part.isspace() and "\n" in part) else _strip_paragraph_code_spans(part)
        for part in paragraphs
    )


def _step_markdown_fence(
    line: str, state: tuple[bool, str, int]
) -> tuple[tuple[bool, str, int], bool]:
    """Advance fenced-code state for `line`; return `(new_state, keep_line)`."""
    in_fence, fence_char, fence_len = state
    m_fence = re.match(r"^\s*(```+|~~~+)(.*)$", line)
    if not m_fence:
        return state, not in_fence
    marker, trailing = m_fence.group(1), m_fence.group(2)
    if not in_fence:
        if marker[0] == "`" and "`" in trailing:
            return state, True
        return (True, marker[0], len(marker)), False
    if marker[0] == fence_char and len(marker) >= fence_len and not trailing.strip():
        return (False, "", 0), False
    return state, False


def _strip_markdown_code(text: str) -> str:
    """Return markdown text outside fenced code blocks and inline code spans."""
    state: tuple[bool, str, int] = (False, "", 0)
    outside_lines: list[str] = []
    for line in text.splitlines():
        state, keep = _step_markdown_fence(line, state)
        if keep:
            outside_lines.append(line)
    return _strip_inline_code_spans("\n".join(outside_lines))


def _yaml_comment_step(
    ch: str, raw: str, idx: int, state: tuple[bool, bool, bool]
) -> tuple[tuple[bool, bool, bool], bool]:
    """Update `(in_single, in_double, escape)` for one char; True means comment starts."""
    in_single, in_double, escape = state
    if escape:
        return (in_single, in_double, False), False
    if in_double:
        return (in_single, ch != '"', ch == "\\"), False
    if in_single:
        return (ch != "'", in_double, False), False
    if ch == '"':
        return (False, True, False), False
    if ch == "'":
        return (True, False, False), False
    return state, ch == "#" and (idx == 0 or raw[idx - 1].isspace())


def _strip_yaml_inline_comment(raw: str) -> str:
    """Strip unquoted YAML `# ...` comments while preserving `#` inside quotes."""
    state: tuple[bool, bool, bool] = (False, False, False)
    for idx, ch in enumerate(raw):
        state, is_comment = _yaml_comment_step(ch, raw, idx, state)
        if is_comment:
            return raw[:idx].strip()
    return raw.strip()


def _is_wrapped_scalar(val: str, opener: str, closer: str) -> bool:
    """Return True when `val` starts with `opener` and ends with `closer`."""
    return val.startswith(opener) and val.endswith(closer)


def _parse_yaml_scalar_value(val: str) -> Any:
    """Convert an already comment-stripped YAML scalar token into a Python value."""
    if _is_wrapped_scalar(val, '"', '"') or _is_wrapped_scalar(val, "'", "'"):
        return val[1:-1]
    low = val.lower()
    if low in ("true", "false"):
        return low == "true"
    if _is_wrapped_scalar(val, "[", "]"):
        inner = val[1:-1].strip()
        return [_unquote_yaml_scalar(p) for p in inner.split(",")] if inner else []
    return val


def _unquote_yaml_scalar(raw: str) -> Any:
    """Strip inline YAML comments and unquote scalars, booleans, and inline lists."""
    val = _strip_yaml_inline_comment(raw)
    return _parse_yaml_scalar_value(val) if val else ""


@dataclass
class _IssueYamlState:
    """Mutable cursor state for the stdlib GitHub issue-template YAML subset parser."""

    doc: dict[str, Any]
    in_body: bool = False
    in_labels_list: bool = False
    current_item: dict[str, Any] | None = None
    item_indent: int | None = None
    child_indent: int | None = None
    in_validations: bool = False


def _skip_yaml_block_scalar(lines: list[str], start: int, block_indent: int) -> int:
    """Skip indented literal/folded block scalar lines starting at `start`."""
    idx = start
    while idx < len(lines):
        nxt = lines[idx]
        if not nxt.strip():
            idx += 1
            continue
        if len(nxt) - len(nxt.lstrip(" ")) > block_indent:
            idx += 1
        else:
            break
    return idx


def _handle_yaml_top_level(state: _IssueYamlState, stripped: str) -> None:
    """Reset section state and record one top-level `key: value` mapping entry."""
    state.in_body = False
    state.in_labels_list = False
    state.in_validations = False
    state.current_item = None
    state.item_indent = None
    state.child_indent = None
    m = _YAML_KV_RE.match(stripped)
    if not m:
        return
    key, rest = m.group(1), _strip_yaml_inline_comment(m.group(2))
    if key == "body":
        state.in_body = True
    elif key == "labels":
        if rest:
            parsed = _unquote_yaml_scalar(rest)
            state.doc["labels"] = parsed if isinstance(parsed, list) else [parsed]
        else:
            state.in_labels_list = True
    else:
        state.doc[key] = _unquote_yaml_scalar(rest) if rest else None


def _handle_yaml_body_item(state: _IssueYamlState, stripped: str, indent: int) -> None:
    """Start a new `body:` sequence item and parse any inline key/value pair."""
    state.item_indent = indent
    state.child_indent = None
    state.in_validations = False
    state.current_item = {}
    state.doc["body"].append(state.current_item)
    m_kv = _YAML_KV_RE.match(_strip_yaml_inline_comment(stripped[2:]))
    if not m_kv:
        return
    v = _strip_yaml_inline_comment(m_kv.group(2))
    if m_kv.group(1) == "validations" and not v:
        state.in_validations = True
    else:
        state.current_item[m_kv.group(1)] = _unquote_yaml_scalar(v)


def _assign_yaml_body_child_kv(
    state: _IssueYamlState, key: str, raw_val: str
) -> None:
    """Store a direct child field on the active YAML `body` item or enter `validations`."""
    if state.current_item is None:
        return
    val = _strip_yaml_inline_comment(raw_val)
    if key == "validations":
        state.in_validations = True
    elif val:
        state.current_item[key] = _unquote_yaml_scalar(val)


def _handle_yaml_body_child(state: _IssueYamlState, stripped: str, indent: int) -> None:
    """Parse child keys and nested `validations.*` fields inside a `body` item."""
    m_kv = _YAML_KV_RE.match(stripped)
    if not m_kv or state.current_item is None:
        return
    if state.child_indent is None or indent == state.child_indent:
        state.child_indent = indent
        state.in_validations = False
        _assign_yaml_body_child_kv(state, m_kv.group(1), m_kv.group(2))
    elif state.in_validations and indent > state.child_indent:
        state.current_item[f"validations.{m_kv.group(1)}"] = _unquote_yaml_scalar(m_kv.group(2))


def _is_new_yaml_body_item(state: _IssueYamlState, stripped: str, indent: int) -> bool:
    """Return True if `stripped` begins a new sequence item inside `body:`."""
    if not stripped.startswith("- "):
        return False
    if state.item_indent is None:
        return indent <= 2
    return indent == state.item_indent


def _handle_yaml_body_line(state: _IssueYamlState, stripped: str, indent: int) -> None:
    """Dispatch one line belonging to the `body:` sequence section."""
    if _is_new_yaml_body_item(state, stripped, indent):
        _handle_yaml_body_item(state, stripped, indent)
    elif state.current_item is not None and state.item_indent is not None and indent > state.item_indent:
        _handle_yaml_body_child(state, stripped, indent)


def _is_yaml_top_level_line(state: _IssueYamlState, stripped: str, indent: int) -> bool:
    """Return True when a zero-indented line begins a new top-level YAML key."""
    if indent != 0:
        return False
    return not (
        (state.in_labels_list or state.in_body) and stripped.startswith("- ")
    )


def _is_yaml_block_scalar_header(stripped: str) -> bool:
    """Return True when `stripped` introduces a YAML literal or folded block scalar."""
    return bool(re.match(r"^[^#:\n]+:\s*[|>][-+]?\s*(?:#.*)?$", stripped))


def _dispatch_issue_yaml_line(
    state: _IssueYamlState, lines: list[str], next_idx: int, indent: int, stripped: str
) -> int:
    """Handle one non-blank issue-template YAML line and return the next line index."""
    if _is_yaml_block_scalar_header(stripped):
        return _skip_yaml_block_scalar(lines, next_idx, indent)
    if _is_yaml_top_level_line(state, stripped, indent):
        _handle_yaml_top_level(state, stripped)
    elif state.in_labels_list and stripped.startswith("- "):
        state.doc["labels"].append(_unquote_yaml_scalar(stripped[2:]))
    elif state.in_body:
        _handle_yaml_body_line(state, stripped, indent)
    return next_idx


def _parse_issue_template_yaml(text: str) -> dict[str, Any]:
    """Parse GitHub `.github/ISSUE_TEMPLATE/*.yml` subsets using Python stdlib only (no PyYAML)."""
    state = _IssueYamlState(doc={"labels": [], "body": []})
    lines = text.splitlines()
    i = 0
    while i < len(lines):
        raw = lines[i]
        stripped = raw.strip()
        i += 1
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(raw) - len(raw.lstrip(" "))
        i = _dispatch_issue_yaml_line(state, lines, i, indent, stripped)
    return state.doc


def _collect_contribution_md_files(repo_root: Path, violations: list[str]) -> list[Path]:
    """Collect required root and `docs/**/*.md` files, recording any missing entries."""
    md_files: list[Path] = []
    for rel in _REQUIRED_DOC_FILES:
        p = repo_root / rel
        if not p.is_file():
            violations.append(f"Missing required documentation file: {rel}")
        else:
            md_files.append(p)
    docs_dir = repo_root / "docs"
    if not docs_dir.is_dir():
        violations.append("Missing required docs/ directory")
        return md_files
    doc_mds = sorted(docs_dir.rglob("*.md"))
    if not doc_mds:
        violations.append("No markdown files found in docs/")
    md_files.extend(p for p in doc_mds if p not in md_files)
    return md_files


def _check_md_relative_links(
    repo_root: Path, md_files: list[Path], violations: list[str]
) -> None:
    """Validate relative links outside code blocks across `md_files`."""
    for md_path in md_files:
        outside = _strip_markdown_code(md_path.read_text(encoding="utf-8"))
        rel_md = md_path.relative_to(repo_root)
        for target in _extract_markdown_targets(outside, allow_angle_dest=True):
            if target.startswith(("http://", "https://", "mailto:", "data:", "#")):
                continue
            rel_part = target.split("#", 1)[0].split("?", 1)[0]
            if not rel_part:
                continue
            resolved = (md_path.parent / rel_part).resolve()
            if not resolved.exists():
                violations.append(f"Broken relative link {target!r} in {rel_md} (missing {resolved})")


_CONFIG_GET_RE = re.compile(
    r"\brpmx(?:\s+--output\s+\S+)?\s+config\s+get\s+([A-Za-z][A-Za-z0-9_.-]*)"
)


def _scan_doc_file_config_keys(
    cf: Path, repo_root: Path, doc_keys: list[tuple[Path, str]], violations: list[str]
) -> None:
    """Collect `rpmx config get <key>` entries and flag stale zypp keys in one doc file."""
    txt = cf.read_text(encoding="utf-8")
    rel_cf = cf.relative_to(repo_root)
    if "downloads.zypp_max_concurrent_connections" in txt:
        violations.append(
            f"Stale config key 'downloads.zypp_max_concurrent_connections' in {rel_cf} "
            "(expected 'system.zypp.max_concurrent_connections')"
        )
    for m in _CONFIG_GET_RE.finditer(txt):
        key = m.group(1).rstrip(".")
        if not key or key.startswith("-"):
            continue
        doc_keys.append((cf, key))
        if "zypp" in key and key != "system.zypp.max_concurrent_connections":
            violations.append(
                f"Unexpected zypp config key {key!r} in {rel_cf} "
                "(expected 'system.zypp.max_concurrent_connections')"
            )


def _collect_doc_config_keys(repo_root: Path, violations: list[str]) -> list[tuple[Path, str]]:
    """Scan active docs for `rpmx config get <key>` commands and stale zypp keys."""
    config_files: list[Path] = []
    if (repo_root / "README.md").is_file():
        config_files.append(repo_root / "README.md")
    docs_dir = repo_root / "docs"
    if docs_dir.is_dir():
        config_files.extend(p for p in sorted(docs_dir.rglob("*.md")) if p.name != "journal.md")
    doc_keys: list[tuple[Path, str]] = []
    for cf in config_files:
        _scan_doc_file_config_keys(cf, repo_root, doc_keys, violations)
    return doc_keys


def _probe_single_config_get_key(
    env: IsolatedEnv, rbin: Path, key: str, violations: list[str]
) -> None:
    """Execute `rpmx --output json config get <key>` and record contract violations."""
    try:
        res = env.run_rpmx(["--output", "json", "config", "get", key], bin_path=rbin)
    except AssertionError as exc:
        violations.append(f"Documented `rpmx config get {key}` failed v1 validation: {exc}")
        return
    if res.returncode == 0:
        return
    if key == "system.zypp.max_concurrent_connections" and res.returncode == 15:
        if not any(ev.get("code") == "config_key_not_found" for ev in res.error_events()):
            violations.append(
                "Documented `rpmx config get system.zypp.max_concurrent_connections` "
                f"exited 15 without `config_key_not_found` error event: {res.events!r}"
            )
        return
    violations.append(
        f"Documented `rpmx config get {key}` exited {res.returncode}: {res.stderr.strip()}"
    )


def _resolve_live_rpmx_bin(rpmx_bin: Path | None, violations: list[str]) -> Path | None:
    """Return an executable `rpmx` path for live doc checks, or None if unavailable."""
    rbin = rpmx_bin if rpmx_bin is not None else resolve_rpmx_bin()
    if rbin.is_file() and os.access(rbin, os.X_OK):
        return rbin
    if rpmx_bin is not None:
        violations.append(f"Configured rpmx_bin is missing or not executable: {rbin}")
    return None


def _check_doc_config_keys_parity(
    repo_root: Path, rpmx_bin: Path | None, check_live: bool, violations: list[str]
) -> None:
    """Validate documented `rpmx config get` keys statically and against live `rpmx`."""
    doc_keys = _collect_doc_config_keys(repo_root, violations)
    if not check_live or not doc_keys:
        return
    rbin = _resolve_live_rpmx_bin(rpmx_bin, violations)
    if rbin is None:
        return
    seen_keys: set[str] = set()
    with IsolatedEnv() as env:
        env.config_path.write_text("", encoding="utf-8")
        for _, key in doc_keys:
            if key not in seen_keys:
                seen_keys.add(key)
                _probe_single_config_get_key(env, rbin, key, violations)


def _check_cliff_toml(repo_root: Path, violations: list[str]) -> None:
    """Verify `cliff.toml` parses cleanly and includes a `^refactor` commit parser."""
    cliff_path = repo_root / "cliff.toml"
    if not cliff_path.is_file():
        return
    try:
        cliff_doc = tomllib.loads(cliff_path.read_text(encoding="utf-8"))
    except tomllib.TOMLDecodeError as exc:
        violations.append(f"Invalid cliff.toml: {exc}")
        return
    parsers = cliff_doc.get("git", {}).get("commit_parsers", [])
    if not any(isinstance(p, dict) and "refactor" in str(p.get("message", "")) for p in parsers):
        violations.append("cliff.toml missing ^refactor commit_parser")


def _check_pr_template_and_cliff(repo_root: Path, violations: list[str]) -> None:
    """Check `.github/PULL_REQUEST_TEMPLATE.md` CI gates and `cliff.toml` parsers."""
    pr_tpl = repo_root / ".github" / "PULL_REQUEST_TEMPLATE.md"
    if pr_tpl.is_file():
        pr_text = pr_tpl.read_text(encoding="utf-8")
        for req in _REQUIRED_PR_TEMPLATE_ITEMS:
            if req not in pr_text:
                violations.append(
                    f".github/PULL_REQUEST_TEMPLATE.md missing required verification item: {req!r}"
                )
    _check_cliff_toml(repo_root, violations)


def _has_contributing_gtk_deps(contrib: str) -> bool:
    """Return True if `CONTRIBUTING.md` documents GTK4, Libadwaita, and pkg-config."""
    has_gtk = "gtk4-devel" in contrib or "libgtk-4-dev" in contrib
    has_adw = "libadwaita-devel" in contrib or "libadwaita-1-dev" in contrib
    has_pkg = "pkgconf" in contrib or "pkg-config" in contrib
    return has_gtk and has_adw and has_pkg


def _check_contributing_md(repo_root: Path, violations: list[str]) -> None:
    """Verify `CONTRIBUTING.md` commit prefixes, GTK4 dev deps, and doc references."""
    contrib_path = repo_root / "CONTRIBUTING.md"
    if not contrib_path.is_file():
        return
    contrib = contrib_path.read_text(encoding="utf-8")
    if re.search(r"(?<![A-Za-z0-9_-])ref\(", contrib):
        violations.append(
            "CONTRIBUTING.md contains stale Conventional Commit prefix 'ref(' instead of 'refactor('"
        )
    if "refactor(" not in contrib:
        violations.append(
            "CONTRIBUTING.md missing Conventional Commit prefix 'refactor(' matching cliff.toml"
        )
    if "cargo clippy -p rpmx-gui --no-default-features -- -D warnings" not in contrib:
        violations.append(
            "CONTRIBUTING.md missing `cargo clippy -p rpmx-gui --no-default-features -- -D warnings`"
        )
    if not _has_contributing_gtk_deps(contrib):
        violations.append(
            "CONTRIBUTING.md missing GTK4/Libadwaita dev packages and pkgconf/pkg-config setup instructions"
        )
    for token in _REQUIRED_CONTRIB_TOKENS:
        if token not in contrib:
            violations.append(f"CONTRIBUTING.md missing required reference/topic: {token!r}")


def _check_agents_md(repo_root: Path, violations: list[str]) -> None:
    """Verify `AGENTS.md` documents GUI clippy parity and the `main` branch policy."""
    agents_path = repo_root / "AGENTS.md"
    if not agents_path.is_file():
        return
    agents = agents_path.read_text(encoding="utf-8")
    if "cargo clippy -p rpmx-gui --no-default-features -- -D warnings" not in agents:
        violations.append(
            "AGENTS.md missing `cargo clippy -p rpmx-gui --no-default-features -- -D warnings`"
        )
    low = agents.lower()
    if not (re.search(r"\bmain\b", agents) and ("branch" in low or "commit" in low)):
        violations.append("AGENTS.md missing branch policy pointer referencing `main`")


def _paragraph_documents_worker_rollback(para: str) -> bool:
    """Return True if a normalized paragraph documents tarball worker rollback."""
    return (
        "--from tarball" in para
        and "install" in para
        and "remove" in para
        and "rollback" in para
    )


def _check_architecture_doc(repo_root: Path, violations: list[str]) -> None:
    """Verify `docs/architecture/architecture.md` documents elevated-worker `rollback` parity."""
    arch_path = repo_root / "docs" / "architecture" / "architecture.md"
    if not arch_path.is_file():
        return
    arch = arch_path.read_text(encoding="utf-8")
    if re.search(r"install\s*\|\s*remove(?!\s*\|\s*rollback)", re.sub(r"\s+", " ", arch)):
        violations.append(
            "docs/architecture/architecture.md omits `rollback` alongside `install|remove` for `--elevated-worker`"
        )
    paras = (re.sub(r"\s+", " ", para) for para in arch.split("\n\n"))
    if not any(_paragraph_documents_worker_rollback(p) for p in paras):
        violations.append(
            "docs/architecture/architecture.md must document `rollback` alongside `install` and `remove` for `--elevated-worker` `--from tarball`"
        )


def _check_agents_and_arch_docs(repo_root: Path, violations: list[str]) -> None:
    """Verify `AGENTS.md` gates/branch policy and `docs/architecture/architecture.md` rollback parity."""
    _check_agents_md(repo_root, violations)
    _check_architecture_doc(repo_root, violations)


def _check_release_checklist_doc(repo_root: Path, violations: list[str]) -> None:
    """Verify `docs/operations/release-checklist.md` distro labels, unified tags, and secret skips."""
    rc_path = repo_root / "docs" / "operations" / "release-checklist.md"
    if not rc_path.is_file():
        return
    rc_text = rc_path.read_text(encoding="utf-8")
    if re.search(r"\bLeap\s+15\.6\b", rc_text, re.IGNORECASE):
        violations.append("docs/operations/release-checklist.md cites EOL openSUSE Leap 15.6")
    if re.search(r"(?<![A-Za-z0-9_-])(?:cli|gui)-v", rc_text):
        violations.append("docs/operations/release-checklist.md contains legacy split cli-v*/gui-v* tag reference")
    if "fc45" in rc_text.lower():
        violations.append("docs/operations/release-checklist.md contains legacy fc45 distro label")
    rc_low = rc_text.lower()
    if not all(tok in rc_low for tok in ("obs", "copr", "skip", "secret")):
        violations.append(
            "docs/operations/release-checklist.md must document OBS/COPR skip behavior when secrets are unset"
        )


def _extract_yaml_field_ids(parsed: dict[str, Any]) -> list[str]:
    """Return string `id` values declared on dict entries of an issue template body."""
    return [
        str(item.get("id"))
        for item in parsed.get("body", [])
        if isinstance(item, dict) and item.get("id")
    ]


def _check_single_issue_template(
    tpl_dir: Path, name: str, expect_diag: bool, violations: list[str]
) -> None:
    """Validate one `.github/ISSUE_TEMPLATE/*.yml` file using the stdlib subset parser."""
    tpath = tpl_dir / name
    if not tpath.is_file():
        violations.append(f"Missing .github/ISSUE_TEMPLATE/{name}")
        return
    raw_yml = tpath.read_text(encoding="utf-8")
    has_diag = "diagnostics" in _extract_yaml_field_ids(_parse_issue_template_yaml(raw_yml))
    if expect_diag and not has_diag:
        violations.append(f".github/ISSUE_TEMPLATE/{name} missing `diagnostics` field")
    if not expect_diag and has_diag:
        violations.append(f".github/ISSUE_TEMPLATE/{name} must NOT contain `diagnostics` field")
    if name == "bug_report.yml" and "rpmx-diagnostics.md" not in raw_yml:
        violations.append(".github/ISSUE_TEMPLATE/bug_report.yml must mention `rpmx-diagnostics.md`")


def _check_issue_templates(repo_root: Path, violations: list[str]) -> None:
    """Validate `.github/ISSUE_TEMPLATE/config.yml` and issue form templates."""
    tpl_dir = repo_root / ".github" / "ISSUE_TEMPLATE"
    if not tpl_dir.is_dir():
        violations.append("Missing .github/ISSUE_TEMPLATE directory")
        return
    cfg_yml = tpl_dir / "config.yml"
    if not cfg_yml.is_file():
        violations.append("Missing .github/ISSUE_TEMPLATE/config.yml")
    else:
        cfg_parsed = _parse_issue_template_yaml(cfg_yml.read_text(encoding="utf-8"))
        if cfg_parsed.get("blank_issues_enabled") is not False:
            violations.append(".github/ISSUE_TEMPLATE/config.yml must set `blank_issues_enabled: false`")
    for name, expect_diag in _ISSUE_TEMPLATE_EXPECTATIONS:
        _check_single_issue_template(tpl_dir, name, expect_diag, violations)


def validate_contribution_docs(
    repo_root: Path,
    rpmx_bin: Path | None = None,
    check_live_binaries: bool = True,
) -> list[str]:
    """Validate R1 contribution docs, templates, links, config keys, and CI command parity."""
    violations: list[str] = []
    repo_root = Path(repo_root)
    md_files = _collect_contribution_md_files(repo_root, violations)
    _check_md_relative_links(repo_root, md_files, violations)
    _check_doc_config_keys_parity(repo_root, rpmx_bin, check_live_binaries, violations)
    _check_pr_template_and_cliff(repo_root, violations)
    _check_contributing_md(repo_root, violations)
    _check_agents_and_arch_docs(repo_root, violations)
    _check_release_checklist_doc(repo_root, violations)
    _check_issue_templates(repo_root, violations)
    return violations


def _check_license_and_cargo_toml(repo_root: Path, violations: list[str]) -> str:
    """Validate dual-license files and `Cargo.toml` metadata, returning workspace version."""
    for lic_name in ("LICENSE-MIT", "LICENSE-APACHE"):
        lp = repo_root / lic_name
        if not lp.is_file() or lp.stat().st_size == 0:
            violations.append(f"Missing or empty license file: {lic_name}")
    cargo_toml = repo_root / "Cargo.toml"
    if not cargo_toml.is_file():
        violations.append("Missing Cargo.toml")
        return "0.1.0"
    try:
        ct = tomllib.loads(cargo_toml.read_text(encoding="utf-8"))
    except tomllib.TOMLDecodeError as exc:
        violations.append(f"Malformed Cargo.toml: {exc}")
        return "0.1.0"
    pkg = ct.get("workspace", {}).get("package", {})
    lic = pkg.get("license")
    if lic != "MIT OR Apache-2.0":
        violations.append(f"Cargo.toml workspace.package.license is {lic!r}, expected 'MIT OR Apache-2.0'")
    return str(pkg.get("version") or "0.1.0")


def _check_deny_toml(repo_root: Path, violations: list[str]) -> None:
    """Validate `deny.toml` advisory, license, wildcard, and source policies."""
    deny_toml = repo_root / "deny.toml"
    if not deny_toml.is_file():
        violations.append("Missing deny.toml")
        return
    try:
        dt = tomllib.loads(deny_toml.read_text(encoding="utf-8"))
    except tomllib.TOMLDecodeError as exc:
        violations.append(f"Malformed deny.toml: {exc}")
        return
    if dt.get("advisories", {}).get("ignore") != []:
        violations.append(f"deny.toml advisories.ignore must be [], got {dt.get('advisories', {}).get('ignore')!r}")
    missing_lics = sorted(_REQUIRED_DENY_LICENSES - set(dt.get("licenses", {}).get("allow", [])))
    if missing_lics:
        violations.append(f"deny.toml licenses.allow missing {missing_lics!r}")
    for section, key in (
        ("bans", "wildcards"),
        ("sources", "unknown-registry"),
        ("sources", "unknown-git"),
    ):
        if dt.get(section, {}).get(key) != "deny":
            violations.append(f"deny.toml {section}.{key} must be 'deny'")


def _check_polkit_policy(repo_root: Path, violations: list[str]) -> None:
    """Validate the Polkit action defaults and exec annotations."""
    polkit_path = repo_root / "packaging" / "policies" / "io.github.aka_0x4C3DD.rpmx.policy"
    if not polkit_path.is_file():
        violations.append("Missing packaging/policies/io.github.aka_0x4C3DD.rpmx.policy")
        return
    try:
        proot = ET.parse(polkit_path).getroot()  # nosec B314
    except ET.ParseError as exc:
        violations.append(f"Malformed Polkit policy XML: {exc}")
        return
    action = proot.find("./action[@id='io.github.aka_0x4C3DD.rpmx.pkexec']")
    if action is None:
        violations.append("Polkit policy missing action id='io.github.aka_0x4C3DD.rpmx.pkexec'")
        return
    for tag, expected in _POLKIT_EXPECTATIONS:
        got = (action.findtext(tag) or "").strip()
        if got != expected:
            violations.append(f"Polkit policy {tag} is {got!r}, expected {expected!r}")


def _is_valid_metainfo_release(release: ET.Element, cargo_version: str) -> bool:
    """Return True if a `<release>` element matches `cargo_version` with a valid date."""
    date = release.attrib.get("date") or ""
    return (
        release.attrib.get("version") == cargo_version
        and bool(re.fullmatch(r"\d{4}-\d{2}-\d{2}", date))
        and date >= "2026-12-06"
    )


_METAINFO_TEXT_EXPECTATIONS = (
    ("./id", "io.github.aka_0x4C3DD.rpmx", "metainfo.xml <id> must be 'io.github.aka_0x4C3DD.rpmx'"),
    ("./metadata_license", "MIT", "metainfo.xml <metadata_license> must be 'MIT'"),
    ("./project_license", "MIT OR Apache-2.0", "metainfo.xml <project_license> must be 'MIT OR Apache-2.0'"),
)


def _check_metainfo_releases(
    mroot: ET.Element, cargo_version: str, violations: list[str]
) -> None:
    """Verify metainfo `<releases>` contains an entry matching `cargo_version` and date."""
    if not any(
        _is_valid_metainfo_release(r, cargo_version) for r in mroot.findall("./releases/release")
    ):
        violations.append(
            f"metainfo.xml missing <release version='{cargo_version}' date>='2026-12-06'>"
        )


def _check_metainfo_xml_content(
    metainfo_path: Path, cargo_version: str, violations: list[str]
) -> None:
    """Validate AppStream metainfo ID, licenses, launchable, and release date entry."""
    try:
        mroot = ET.parse(metainfo_path).getroot()  # nosec B314
    except ET.ParseError as exc:
        violations.append(f"Malformed metainfo.xml: {exc}")
        return
    for xpath, expected, message in _METAINFO_TEXT_EXPECTATIONS:
        if (mroot.findtext(xpath) or "").strip() != expected:
            violations.append(message)
    launchable = (mroot.findtext("./launchable[@type='desktop-id']") or "").strip()
    if launchable != "io.github.aka_0x4C3DD.rpmx.desktop":
        violations.append(f"metainfo.xml launchable desktop-id is {launchable!r}")
    _check_metainfo_releases(mroot, cargo_version, violations)


def _run_external_validator(
    tool_name: str, args: list[str], label: str, violations: list[str]
) -> None:
    """Run an optional external metadata validator CLI if installed on `PATH`."""
    exe = shutil.which(tool_name)
    if not exe:
        return
    proc = subprocess.run([exe, *args], capture_output=True, text=True, timeout=15)
    if proc.returncode != 0:
        violations.append(
            f"{label} failed (rc={proc.returncode}): {(proc.stdout + proc.stderr).strip()}"
        )


def _check_metainfo_and_desktop(
    repo_root: Path, cargo_version: str, run_external: bool, violations: list[str]
) -> None:
    """Validate AppStream metainfo XML and `.desktop` entry files."""
    metainfo_path = repo_root / "packaging" / "desktop" / "io.github.aka_0x4C3DD.rpmx.metainfo.xml"
    if not metainfo_path.is_file():
        violations.append("Missing packaging/desktop/io.github.aka_0x4C3DD.rpmx.metainfo.xml")
    else:
        _check_metainfo_xml_content(metainfo_path, cargo_version, violations)
        if run_external:
            _run_external_validator(
                "appstreamcli", ["validate", "--no-net", str(metainfo_path)], "appstreamcli validate --no-net", violations
            )
    desktop_path = repo_root / "packaging" / "desktop" / "io.github.aka_0x4C3DD.rpmx.desktop"
    if not desktop_path.is_file():
        violations.append("Missing packaging/desktop/io.github.aka_0x4C3DD.rpmx.desktop")
    elif run_external:
        _run_external_validator(
            "desktop-file-validate", [str(desktop_path)], "desktop-file-validate", violations
        )


def _check_rpm_spec_requires(spec_text: str, sec_end: str, violations: list[str]) -> None:
    """Ensure `yapa-gui` does not declare an external CLI `Requires:` in `rpmx.spec`."""
    pkg_gui_sec = re.search(
        rf"^%package\s+-n\s+yapa-gui\s*$(.*?){sec_end}", spec_text, re.MULTILINE | re.DOTALL
    )
    if not pkg_gui_sec:
        return
    cli_req = r"(?<![A-Za-z0-9_-])(?:rpmx|yapa-cli|%\{name\})(?![A-Za-z0-9_-])"
    for ln in pkg_gui_sec.group(1).splitlines():
        if re.match(r"^\s*Requires(?:\([^)]+\))?:", ln) and re.search(cli_req, ln):
            violations.append(
                f"rpmx.spec %package -n yapa-gui must not have Requires on external CLI (`{ln.strip()}`)"
            )


def _check_rpm_spec_files(spec_text: str, sec_end: str, violations: list[str]) -> None:
    """Verify `%files` license entries and standalone GUI payload entries in `rpmx.spec`."""
    files_cli = re.search(rf"^%files\s+-n\s+yapa-cli\s*$(.*?){sec_end}", spec_text, re.MULTILINE | re.DOTALL)
    files_gui = re.search(rf"^%files\s+-n\s+yapa-gui\s*$(.*?){sec_end}", spec_text, re.MULTILINE | re.DOTALL)
    for sec_name, sec_match in (("%files -n yapa-cli", files_cli), ("%files -n yapa-gui", files_gui)):
        if not sec_match:
            violations.append(f"rpmx.spec missing {sec_name} section")
            continue
        sec_body = sec_match.group(1)
        has_mit = bool(re.search(r"^%license\b.*\bLICENSE-MIT\b", sec_body, re.MULTILINE))
        has_apache = bool(re.search(r"^%license\b.*\bLICENSE-APACHE\b", sec_body, re.MULTILINE))
        if not (has_mit and has_apache):
            violations.append(
                f"rpmx.spec {sec_name} missing `%license` entries for LICENSE-MIT and LICENSE-APACHE"
            )
    if not files_gui:
        return
    gui_body = files_gui.group(1)
    for req_entry in _REQUIRED_GUI_FILES_ENTRIES:
        if not re.search(rf"^\s*{re.escape(req_entry)}\s*$", gui_body, re.MULTILINE):
            violations.append(f"rpmx.spec %files -n yapa-gui missing standalone entry `{req_entry}`")


def _check_rpm_spec_source0(spec_text: str, violations: list[str]) -> None:
    """Verify `rpmx.spec` `Source0:` uses a unified `v%{version}` / `v%{upstream_version}` tag."""
    src0_match = re.search(r"^Source0:\s*(.+)$", spec_text, re.MULTILINE)
    src0_val = src0_match.group(1).strip() if src0_match else ""
    has_unified = "v%{version}" in src0_val or "v%{upstream_version}" in src0_val
    if not src0_val or "cli-v" in src0_val or "gui-v" in src0_val or not has_unified:
        violations.append(
            "rpmx.spec Source0 must use unified `v%{version}` or `v%{upstream_version}` "
            "(not `cli-v*` or `gui-v*`)"
        )


def _check_rpm_spec(repo_root: Path, violations: list[str]) -> None:
    """Validate `packaging/rpm/rpmx.spec` license, Source0 tag, requires, files, and changelog."""
    spec_path = repo_root / "packaging" / "rpm" / "rpmx.spec"
    if not spec_path.is_file():
        violations.append("Missing packaging/rpm/rpmx.spec")
        return
    spec_text = spec_path.read_text(encoding="utf-8")
    if not re.search(r"^License:\s*MIT OR Apache-2\.0\s*$", spec_text, re.MULTILINE):
        violations.append("rpmx.spec missing `License: MIT OR Apache-2.0`")
    _check_rpm_spec_source0(spec_text, violations)
    sec_end = r"(?=^%(?:files|changelog|package|prep|build|install|check|clean|description|post|pre|postun|preun)\b|\Z)"
    _check_rpm_spec_requires(spec_text, sec_end, violations)
    _check_rpm_spec_files(spec_text, sec_end, violations)
    changelog_sec = re.search(r"^%changelog\s*$(.*)$", spec_text, re.MULTILINE | re.DOTALL)
    if not changelog_sec or not re.search(r"\bDec\s+(?:0?6)\s+2026\b", changelog_sec.group(1)):
        violations.append("rpmx.spec %changelog missing `Dec 06 2026` / `Dec  6 2026` release entry")


def _strip_flatpak_comments_and_join(fp_text: str) -> tuple[str, str]:
    """Strip YAML comments from a Flatpak manifest and join backslash continuations."""
    fp_lines: list[str] = []
    for raw_ln in fp_text.splitlines():
        stripped_ln = raw_ln.lstrip()
        if stripped_ln.startswith("#") and not stripped_ln.startswith("#!"):
            continue
        cleaned = _strip_yaml_inline_comment(raw_ln) if not stripped_ln.startswith("#!") else raw_ln
        fp_lines.append(cleaned)
    joined_lines: list[str] = []
    cont_buf = ""
    for fp_ln in fp_lines:
        s_ln = fp_ln.rstrip()
        if s_ln.endswith("\\"):
            cont_buf += s_ln[:-1] + " "
        else:
            joined_lines.append(cont_buf + s_ln)
            cont_buf = ""
    if cont_buf:
        joined_lines.append(cont_buf)
    return "\n".join(fp_lines), "\n".join(joined_lines)


def _check_flatpak_manifest(repo_root: Path, cargo_version: str, violations: list[str]) -> None:
    """Validate Flatpak manifest tag, filesystem permissions, and license installation."""
    flatpak_path = repo_root / "packaging" / "flatpak" / "io.github.aka_0x4C3DD.rpmx.yml"
    if not flatpak_path.is_file():
        violations.append("Missing packaging/flatpak/io.github.aka_0x4C3DD.rpmx.yml")
        return
    fp_no_comments, fp_joined = _strip_flatpak_comments_and_join(
        flatpak_path.read_text(encoding="utf-8")
    )
    if not re.search(rf"^\s*tag:\s*['\"]?v{re.escape(cargo_version)}['\"]?\s*$", fp_no_comments, re.MULTILINE):
        violations.append(f"Flatpak manifest missing `tag: v{cargo_version}`")
    if re.search(r"--filesystem=(?:home|xdg-state|xdg-cache)\b", fp_no_comments):
        violations.append("Flatpak manifest must not expose --filesystem=home/xdg-state/xdg-cache")
    for lic_name in ("LICENSE-MIT", "LICENSE-APACHE"):
        if not re.search(
            rf"{re.escape(lic_name)}.*/app/share/licenses/io\.github\.aka_0x4C3DD\.rpmx/",
            fp_joined,
        ):
            violations.append(
                f"Flatpak manifest must install {lic_name} into /app/share/licenses/io.github.aka_0x4C3DD.rpmx/"
            )


_RELEASE_WORKFLOW_REQUIRED_GROUPS = (
    (("SHA256SUMS.txt",), "release.yml missing SHA256SUMS.txt generation"),
    (("COPR_CONFIG", "skipping COPR"), "release.yml missing COPR secret-empty skip guard"),
    (("OBS_USER", "skipping openSUSE OBS"), "release.yml missing OBS secret-empty skip guard"),
    (("git-cliff", "cliff.toml"), "release.yml missing git-cliff invocation with cliff.toml"),
    (("LICENSE-MIT", "LICENSE-APACHE"), "release.yml missing LICENSE-MIT and LICENSE-APACHE packaging/install references"),
    (("yapa-cli-", "yapa-gui-"), "release.yml must package yapa-cli- and yapa-gui- release assets"),
)
_RELEASE_WORKFLOW_FORBIDDEN_TOKENS = (
    ("cli-v*", "release.yml must use unified v* tags instead of cli-v* / gui-v*"),
    ("gui-v*", "release.yml must use unified v* tags instead of cli-v* / gui-v*"),
    ("fc45", "release.yml must not reference fc45"),
)


def _check_release_workflow_tokens(rel_text: str, violations: list[str]) -> None:
    """Validate required token groups and forbidden legacy strings in `release.yml`."""
    for tokens, msg in _RELEASE_WORKFLOW_REQUIRED_GROUPS:
        if any(tok not in rel_text for tok in tokens):
            violations.append(msg)
    for token, msg in _RELEASE_WORKFLOW_FORBIDDEN_TOKENS:
        if token in rel_text and msg not in violations:
            violations.append(msg)


def _check_release_workflow_content(rel_text: str, violations: list[str]) -> None:
    """Check required guards, tools, licenses, and tag conventions in `release.yml`."""
    _check_release_workflow_tokens(rel_text, violations)
    if "jobs:" in rel_text and not re.search(
        r"(?i)(?:install\b[^\n]*\bgit-cliff|git-cliff[^\n]*install|tool:\s*[^\n]*git-cliff|git-cliff-action)",
        rel_text,
    ):
        violations.append("release.yml missing git-cliff installation/setup step")
    fp_job = re.search(r"(?ms)^  build-flatpak:\s*(.*?)(?=^  [A-Za-z0-9_-]+:|\Z)", rel_text)
    if fp_job and ("LICENSE-MIT" not in fp_job.group(1) or "LICENSE-APACHE" not in fp_job.group(1)):
        violations.append("release.yml build-flatpak job missing LICENSE-MIT / LICENSE-APACHE installation")


def _check_release_workflow(repo_root: Path, violations: list[str]) -> None:
    """Validate `.github/workflows/release.yml` exists and meets release invariants."""
    rel_yml = repo_root / ".github" / "workflows" / "release.yml"
    if not rel_yml.is_file():
        violations.append("Missing .github/workflows/release.yml")
        return
    _check_release_workflow_content(rel_yml.read_text(encoding="utf-8"), violations)


def validate_release_and_license_metadata(
    repo_root: Path,
    run_external_validators: bool = True,
) -> list[str]:
    """Validate R3 license files, deny.toml, Polkit, AppStream, .desktop, RPM spec, Flatpak, and release.yml."""
    violations: list[str] = []
    repo_root = Path(repo_root)
    cargo_version = _check_license_and_cargo_toml(repo_root, violations)
    _check_deny_toml(repo_root, violations)
    _check_polkit_policy(repo_root, violations)
    _check_metainfo_and_desktop(repo_root, cargo_version, run_external_validators, violations)
    _check_rpm_spec(repo_root, violations)
    _check_flatpak_manifest(repo_root, cargo_version, violations)
    _check_release_workflow(repo_root, violations)
    return violations


def _wait_for_visible_button(session: GtkMcpSession, text: str, error_prefix: str) -> None:
    """Wait until a visible `GtkButton` labeled `text` exists or raise AssertionError."""
    wf = session.wait_for(
        {
            "target": {"type_name": "GtkButton", "text": text, "state": {"visible": True}},
            "condition": "exists",
            "timeout_ms": 8000,
        }
    )
    if not wf.get("satisfied", True):
        raise AssertionError(f"{error_prefix}: {wf!r}")


def open_feedback_dialog_via_mcp(session: GtkMcpSession) -> None:
    """Navigate to Activity tab if needed and open the `Diagnostics & Feedback` dialog."""
    existing = session.query(
        {"type_name": "GtkButton", "text": "Diagnostics & Feedback", "state": {"visible": True}}
    ).get("matches", [])
    if not existing:
        session.interact(
            {
                "target": {
                    "type_name": "GtkListBoxRow",
                    "ancestor": {"css_class": "rpmx-sidebar-list"},
                    "nth": 5,
                },
                "operation": "activate",
            }
        )
        _wait_for_visible_button(
            session, "Diagnostics & Feedback", "`Diagnostics & Feedback` button did not appear"
        )
    session.interact(
        {
            "target": {
                "type_name": "GtkButton",
                "text": "Diagnostics & Feedback",
                "state": {"visible": True},
            },
            "operation": "activate",
        }
    )
    _wait_for_visible_button(
        session, "Open on GitHub", "Feedback dialog (`Open on GitHub` button) did not open"
    )
    session.settle(0.2)


def isolate_no_browser_xdg(env: IsolatedEnv) -> dict[str, str]:
    """Return env overrides that disable portals & host URI handlers without breaking `PATH` or GTK schemas."""
    xdg_dirs = env.root / "isolated_xdg_data_dirs"
    (xdg_dirs / "applications").mkdir(parents=True, exist_ok=True)
    host_data_dirs = [
        Path(p)
        for p in os.environ.get("XDG_DATA_DIRS", "/usr/local/share:/usr/share").split(":")
        if p.strip()
    ]
    for fallback in (Path("/usr/local/share"), Path("/usr/share")):
        if fallback not in host_data_dirs:
            host_data_dirs.append(fallback)
    for sub in ("glib-2.0", "icons", "themes", "mime"):
        dest = xdg_dirs / sub
        if dest.exists():
            continue
        for base in host_data_dirs:
            src = base / sub
            if src.exists():
                dest.symlink_to(src)
                break

    apps_dir = env.xdg_data / "applications"
    apps_dir.mkdir(parents=True, exist_ok=True)
    (apps_dir / "no-browser.desktop").write_text(
        "[Desktop Entry]\n"
        "Type=Application\n"
        "Name=NoBrowser\n"
        "Exec=/nonexistent/rpmx-no-browser %u\n"
        "MimeType=x-scheme-handler/https;x-scheme-handler/http;\n",
        encoding="utf-8",
    )
    mimeapps = (
        "[Default Applications]\n"
        "x-scheme-handler/https=no-browser.desktop\n"
        "x-scheme-handler/http=no-browser.desktop\n"
    )
    (env.xdg_config / "mimeapps.list").write_text(mimeapps, encoding="utf-8")
    (apps_dir / "mimeapps.list").write_text(mimeapps, encoding="utf-8")
    return {
        "XDG_DATA_DIRS": str(xdg_dirs),
        "ADW_DISABLE_PORTAL": "1",
    }
