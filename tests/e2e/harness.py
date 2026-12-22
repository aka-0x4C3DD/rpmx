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
import signal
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
from dataclasses import dataclass
from pathlib import Path
from typing import Any

PROJECT_ROOT = Path(__file__).resolve().parents[2]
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
    "RPMX_APPLICATIONS_DIR",
    "RPMX_LOG_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "HOME",
)


def resolve_rpmx_bin() -> Path:
    override = os.environ.get("RPMX_BIN", "").strip()
    return Path(override) if override else DEFAULT_RPMX_BIN


def resolve_rpmx_gui_bin() -> Path:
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


@dataclass
class CommandResult:
    returncode: int
    stdout: str
    stderr: str
    events: list[dict[str, Any]]

    def items(self, kind: str | None = None) -> list[dict[str, Any]]:
        out: list[dict[str, Any]] = []
        for ev in self.events:
            if ev.get("type") == "item" and (kind is None or ev.get("kind") == kind):
                out.append(ev)
        return out

    def item_data(self, kind: str | None = None) -> list[dict[str, Any]]:
        return [ev["data"] for ev in self.items(kind) if isinstance(ev.get("data"), dict)]

    def done_event(self) -> dict[str, Any] | None:
        for ev in reversed(self.events):
            if ev.get("type") == "done":
                return ev
        return None

    def error_events(self) -> list[dict[str, Any]]:
        return [ev for ev in self.events if ev.get("type") == "error"]

    def confirm_event(self) -> dict[str, Any] | None:
        for ev in self.events:
            if ev.get("type") == "confirm-required":
                return ev
        return None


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
        if ev_type == "item":
            kind = obj.get("kind")
            if kind not in VALID_V1_KINDS:
                raise AssertionError(f"Line {idx + 1} unexpected item kind: {kind!r}")
            if "data" not in obj:
                raise AssertionError(f"Line {idx + 1} item missing 'data': {obj!r}")
        elif ev_type == "confirm-required":
            for req in (
                "action",
                "source",
                "requires_elevation",
                "reboot_required",
                "summary",
                "changes",
            ):
                if req not in obj:
                    raise AssertionError(f"confirm-required missing {req!r}: {obj!r}")
        elif ev_type == "error":
            for req in ("code", "message"):
                if not isinstance(obj.get(req), str) or not obj[req]:
                    raise AssertionError(f"error event missing {req!r}: {obj!r}")
        events.append(obj)

    starts = [e for e in events if e.get("type") == "start"]
    if expect_start:
        if len(starts) != 1:
            raise AssertionError(f"Expected exactly 1 'start' event, got {len(starts)}: {events!r}")
        if events[0].get("type") != "start":
            raise AssertionError(f"First event must be 'start', got {events[0].get('type')!r}")
    elif len(starts) != 0:
        raise AssertionError(f"Expected 0 'start' events in elevated-worker mode, got {len(starts)}")

    if expect_done:
        dones = [e for e in events if e.get("type") == "done"]
        if len(dones) != 1:
            raise AssertionError(f"Expected exactly 1 'done' event, got {len(dones)}: {events!r}")
        if events[-1].get("type") != "done":
            raise AssertionError(f"Last event must be 'done', got {events[-1].get('type')!r}")
        done = dones[0]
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
        has_errors = any(e.get("type") == "error" for e in events)
        if has_errors and done["ok"] is not False:
            raise AssertionError(f"'done.ok' must be False when error event present: {done!r}")
        if returncode in (0, 10) and done["ok"] is not True:
            raise AssertionError(f"'done.ok' must be True for rc={returncode}: {done!r}")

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
    if type(val) is not bool or val is not expected:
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
    if "uninstall" in argv and fp.get("uninstall_exit"):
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
        if dnf.get("repoquery_exit") is not None and int(dnf["repoquery_exit"]) != 0:
            sys.stderr.write(dnf.get("repoquery_stderr", "repoquery failed\n"))
            return int(dnf["repoquery_exit"])
        for row in dnf.get("repoquery_rows", dnf.get("search_rows", [])):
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


class IsolatedEnv:
    """Per-test isolated workspace with sanitized env and mock backend builders."""

    def __init__(self, os_release_fixture: str = "fedora-41-workstation") -> None:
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
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.cleanup()

    def cleanup(self) -> None:
        # Ensure any 0o555/0o444 dirs/files created during split-state tests can be removed cleanly
        for dirpath, dirnames, filenames in os.walk(self.root):
            try:
                os.chmod(dirpath, 0o755)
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
        src = FIXTURES_OS_RELEASE / fixture_name
        if not src.is_file():
            raise FileNotFoundError(f"Unknown os-release fixture: {src}")
        shutil.copyfile(src, self.mock_dir / "os-release")

    def write_os_release(self, content: str) -> None:
        (self.mock_dir / "os-release").write_text(content, encoding="utf-8")

    def write_config(self, toml_text: str) -> None:
        self.config_path.parent.mkdir(parents=True, exist_ok=True)
        self.config_path.write_text(toml_text, encoding="utf-8")

    def remove_config(self) -> None:
        if self.config_path.exists():
            self.config_path.unlink()

    def write_mock(self, name: str, body: str, *, executable: bool = True) -> Path:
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
        self._scenario = scenario
        (self.mock_dir / "scenario.json").write_text(
            json.dumps(scenario, indent=2), encoding="utf-8"
        )

    def read_invocations(self, program: str | None = None) -> list[dict[str, Any]]:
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

        chunks = ['<?xml version="1.0" encoding="UTF-8"?>\n<components version="0.14">\n']
        for comp in components:
            cid = saxutils.escape(comp["id"])
            cname = saxutils.escape(comp.get("name", comp["id"]))
            csum = saxutils.escape(comp.get("summary", ""))
            ctype = saxutils.quoteattr(str(comp.get("type", "desktop-application")))
            chunks.append(
                f"  <component type={ctype}>\n"
                f"    <id>{cid}</id>\n"
                f"    <name>{cname}</name>\n"
                f"    <summary>{csum}</summary>\n"
            )
            if comp.get("pkgname"):
                chunks.append(f"    <pkgname>{saxutils.escape(str(comp['pkgname']))}</pkgname>\n")
            if comp.get("launchable"):
                chunks.append(
                    f'    <launchable type="desktop-id">{saxutils.escape(str(comp["launchable"]))}</launchable>\n'
                )
            for icon in comp.get("icons", []):
                itype = saxutils.quoteattr(str(icon.get("type", "stock")))
                attrs = [f"type={itype}"]
                if icon.get("width") is not None:
                    attrs.append(f'width={saxutils.quoteattr(str(icon["width"]))}')
                if icon.get("height") is not None:
                    attrs.append(f'height={saxutils.quoteattr(str(icon["height"]))}')
                chunks.append(
                    f"    <icon {' '.join(attrs)}>{saxutils.escape(str(icon['value']))}</icon>\n"
                )
            if comp.get("categories"):
                chunks.append("    <categories>\n")
                for cat in comp["categories"]:
                    chunks.append(f"      <category>{saxutils.escape(str(cat))}</category>\n")
                chunks.append("    </categories>\n")
            custom = comp.get("custom", {})
            if "verified" in comp:
                val = comp["verified"]
                if isinstance(val, bool):
                    custom = {**custom, "flathub::verification::verified": "true" if val else "false"}
                elif val is not None:
                    custom = {**custom, "flathub::verification::verified": str(val)}
            if custom:
                chunks.append("    <custom>\n")
                for k, v in custom.items():
                    chunks.append(
                        f'      <value key={saxutils.quoteattr(k)}>{saxutils.escape(str(v))}</value>\n'
                    )
                chunks.append("    </custom>\n")
            chunks.append("  </component>\n")
        if not truncated:
            chunks.append("</components>\n")
        xml_bytes = "".join(chunks).encode("utf-8")
        if truncated:
            xml_bytes = xml_bytes[: max(10, len(xml_bytes) // 2)]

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
        path = self.root / filename
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
        os.chmod(path, 0o755)
        return path

    def make_mock_rpmx(self, script_body: str, name: str = "mock-rpmx") -> Path:
        path = self.root / name
        if script_body.startswith("#!"):
            content = script_body if script_body.endswith("\n") else script_body + "\n"
        else:
            content = f"#!/bin/sh\n{script_body.rstrip()}\n"
        path.write_text(content, encoding="utf-8")
        os.chmod(path, 0o755)
        return path

    def build_env(
        self,
        extra_env: dict[str, str | None] | None = None,
        *,
        include_user_db: bool = True,
        include_config: bool = True,
    ) -> dict[str, str]:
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
        return has_display()

    def atspi_available(self) -> bool:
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

        exe = str(resolve_rpmx_gui_bin())
        env = self.build_env(extra_env)
        env["GTK_A11Y"] = "atspi"
        env.setdefault("GSK_RENDERER", "cairo")
        proc = subprocess.Popen(
            [exe, "--offline", "--tab", tab],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            app = None
            deadline = time.monotonic() + timeout_secs
            while time.monotonic() < deadline:
                desktop = Atspi.get_desktop(0)
                for idx in range(desktop.get_child_count()):
                    child = desktop.get_child_at_index(idx)
                    if child and child.get_process_id() == proc.pid:
                        app = child
                        break
                if app is not None:
                    break
                time.sleep(0.15)
            if app is None:
                raise AssertionError("rpmx-gui did not register on AT-SPI desktop")

            def walk_nodes(node: Any, depth: int = 0) -> list[Any]:
                out: list[Any] = []
                if node is None or depth > 40:
                    return out
                out.append(node)
                for idx in range(min(node.get_child_count(), 80)):
                    out.extend(walk_nodes(node.get_child_at_index(idx), depth + 1))
                return out

            def collect_labels(node: Any, depth: int = 0) -> list[tuple[str, str]]:
                labels: list[tuple[str, str]] = []
                if node is None or depth > 20:
                    return labels
                name = (node.get_name() or "").strip()
                if name:
                    labels.append((node.get_role_name(), name))
                for idx in range(min(node.get_child_count(), 60)):
                    labels.extend(collect_labels(node.get_child_at_index(idx), depth + 1))
                return labels

            if click_button_substr:
                clicked = False
                while time.monotonic() < deadline and not clicked:
                    for node in walk_nodes(app):
                        if node.get_role_name() == "push button" and click_button_substr in (
                            node.get_name() or ""
                        ):
                            act = node.get_action_iface()
                            if act is not None:
                                act.do_action(0)
                                clicked = True
                                break
                    if not clicked:
                        time.sleep(0.15)

            found: dict[str, list[tuple[str, str]]] = {}
            while time.monotonic() < deadline:
                for node in walk_nodes(app):
                    if node.get_role_name() == "list item":
                        rname = (node.get_name() or "").strip()
                        if rname in target_names:
                            found[rname] = collect_labels(node)
                if all(t in found for t in target_names):
                    break
                time.sleep(0.15)
            return found
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)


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


GTK_MCP_PRELOAD_C = PROJECT_ROOT / "scripts" / "gtk_mcp_preload.c"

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
    """Compile scripts/gtk_mcp_preload.c into `build_dir/libgtk_mcp_preload.so`."""
    gcc = shutil.which("gcc")
    if not gcc:
        raise RuntimeError("gcc is required to compile scripts/gtk_mcp_preload.c")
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
        return (
            has_display()
            and shutil.which("gcc") is not None
            and shutil.which("gtk-mcp") is not None
            and resolve_gtk_mcp_capi_lib() is not None
            and GTK_MCP_PRELOAD_C.is_file()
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

        if build_dir is not None:
            bdir = build_dir
        elif env is not None:
            bdir = env.root / "gtk-mcp-build"
        else:
            self._own_tmpdir = tempfile.TemporaryDirectory(prefix="rpmx-gtkmcp-")
            bdir = Path(self._own_tmpdir.name)

        capi_lib = resolve_gtk_mcp_capi_lib()
        if capi_lib is None:
            raise RuntimeError("libgtk_mcp_agent_capi.so not found")

        self.preload_so = compile_gtk_mcp_preload(bdir)
        if raw_env is not None:
            launch_env = dict(raw_env)
        elif env is not None:
            launch_env = env.build_env(extra_env)
        else:
            launch_env = os.environ.copy()
            if extra_env:
                for k, v in extra_env.items():
                    if v is None:
                        launch_env.pop(k, None)
                    else:
                        launch_env[k] = v

        # Never set GTK_MCP_DIR: long temp paths exceed the 108-byte sun_path limit.
        launch_env.pop("GTK_MCP_DIR", None)
        if isolate_gsettings:
            launch_env["GSETTINGS_BACKEND"] = "memory"
            launch_env["ADW_DISABLE_PORTAL"] = "1"
            explicit_dbus = (
                (raw_env is not None and "DBUS_SESSION_BUS_ADDRESS" in raw_env)
                or (extra_env is not None and "DBUS_SESSION_BUS_ADDRESS" in extra_env)
            )
            if not explicit_dbus:
                bus_dir = bdir / "dbus"
                if len(str(bus_dir)) > 75:
                    self._dbus_tmpdir = tempfile.TemporaryDirectory(prefix="rpmx-dbus-")
                    bus_dir = Path(self._dbus_tmpdir.name)
                self._dbus_proc, bus_addr = _start_isolated_dbus(bus_dir)
                if bus_addr:
                    launch_env["DBUS_SESSION_BUS_ADDRESS"] = bus_addr
                    if "AT_SPI_BUS_ADDRESS" not in launch_env:
                        atspi_addr = _resolve_atspi_bus_address()
                        if atspi_addr:
                            launch_env["AT_SPI_BUS_ADDRESS"] = atspi_addr
                        elif not (
                            (raw_env is not None and "GTK_A11Y" in raw_env)
                            or (extra_env is not None and "GTK_A11Y" in extra_env)
                        ):
                            launch_env["GTK_A11Y"] = "none"
        launch_env.setdefault("GSK_RENDERER", "cairo")
        launch_env.setdefault("GTK_A11Y", "atspi")
        launch_env["GTK_MCP_CAPI_LIB"] = str(capi_lib)
        prev_preload = launch_env.get("LD_PRELOAD", "").strip()
        launch_env["LD_PRELOAD"] = (
            f"{self.preload_so}:{prev_preload}" if prev_preload else str(self.preload_so)
        )

        exe = str(bin_path or resolve_rpmx_gui_bin())
        self.proc = subprocess.Popen(
            [exe, *(args or [])],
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
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    def _cli_env(self) -> dict[str, str]:
        cli_env = os.environ.copy()
        cli_env.pop("GTK_MCP_DIR", None)
        return cli_env

    def _wait_for_app(self, timeout_secs: float) -> None:
        deadline = time.monotonic() + timeout_secs
        last_err = ""
        attached = False
        while time.monotonic() < deadline:
            if self.proc is not None and self.proc.poll() is not None:
                out, err = self.proc.communicate(timeout=2)
                raise AssertionError(
                    f"rpmx-gui exited early (rc={self.proc.returncode}): stdout={out!r} stderr={err!r}"
                )
            res = subprocess.run(
                ["gtk-mcp", "apps", "--json"],
                env=self._cli_env(),
                capture_output=True,
                text=True,
                timeout=5,
            )
            if res.returncode == 0 and res.stdout.strip():
                try:
                    apps = json.loads(res.stdout)
                except json.JSONDecodeError as exc:
                    last_err = str(exc)
                else:
                    for app in apps:
                        if app.get("pid") == self.pid and app.get("state") == "running":
                            attached = True
                            break
                    if attached:
                        break
            else:
                last_err = res.stderr.strip()
            time.sleep(0.15)
        if not attached:
            raise AssertionError(
                f"rpmx-gui pid={self.pid} did not attach to gtk-mcp within {timeout_secs}s ({last_err})"
            )

        # Wait for the primary window to map and complete initial frame allocation.
        while time.monotonic() < deadline:
            try:
                wins = self.list_windows().get("windows", [])
            except AssertionError:
                wins = []
            if any(
                w.get("visible") and w.get("mapped") and (w.get("width") or 0) > 0 and (w.get("height") or 0) > 0
                for w in wins
            ):
                self.settle(0.25)
                return
            time.sleep(0.05)
        self.settle(0.25)

    def settle(self, seconds: float = 0.25) -> None:
        """Allow GTK4/Wayland frame layout and widget allocation to settle."""
        if seconds > 0:
            time.sleep(seconds)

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
        tgt: str | dict[str, Any] = target if target is not None else {"type_name": "AdwApplicationWindow"}
        before_wins = self.list_windows().get("windows", [])
        init_size = (
            (int(before_wins[0].get("width") or 0), int(before_wins[0].get("height") or 0))
            if before_wins
            else (0, 0)
        )

        self.set_property(tgt, "default-width", width)
        if height is not None:
            self.set_property(tgt, "default-height", height)

        deadline = time.monotonic() + timeout
        last_size: tuple[int, int] | None = None
        stable_count = 0
        latest_win: dict[str, Any] = before_wins[0] if before_wins else {}
        while time.monotonic() < deadline:
            wins = self.list_windows().get("windows", [])
            if wins:
                latest_win = wins[0]
                cur = (int(latest_win.get("width") or 0), int(latest_win.get("height") or 0))
                if cur == last_size:
                    stable_count += 1
                else:
                    last_size = cur
                    stable_count = 1
                exact_match = cur[0] == width and (height is None or cur[1] == height)
                if exact_match and stable_count >= 2:
                    break
                if cur != init_size and stable_count >= 4:
                    break
                if cur == init_size and stable_count >= 6:
                    break
            time.sleep(0.05)
        self.settle(settle_seconds)
        final_wins = self.list_windows().get("windows", [])
        return final_wins[0] if final_wins else latest_win

    def call(
        self,
        tool: str,
        args: dict[str, Any] | None = None,
        *,
        output_path: Path | str | None = None,
        allow_atspi: bool = False,
        timeout: float = 20.0,
    ) -> Any:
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
            raise AssertionError(
                f"gtk-mcp call {tool} failed (rc={proc.returncode}): "
                f"stderr={proc.stderr!r} stdout={proc.stdout!r}"
            )
        txt = proc.stdout.strip()
        if not txt:
            return {}
        try:
            return json.loads(txt)
        except json.JSONDecodeError:
            return txt

    def batch(
        self,
        steps: list[dict[str, Any]],
        *,
        output_path: Path | str | None = None,
        stop_on_error: bool = True,
        timeout: float = 25.0,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {"steps": steps, "stop_on_error": stop_on_error}
        return self.call("batch", payload, output_path=output_path, timeout=timeout)

    def inspect_settings(self) -> dict[str, Any]:
        return self.call("inspect_settings", {})

    def inspect_style(self, target: str | dict[str, Any]) -> dict[str, Any]:
        return self.call("inspect_style", {"target": target})

    def inspect_layout(
        self, target: str | dict[str, Any], *, for_size: int | None = None
    ) -> dict[str, Any]:
        args: dict[str, Any] = {"target": target}
        if for_size is not None:
            args["for_size"] = for_size
        return self.call("inspect_layout", args)

    def audit_layout(
        self,
        target: str | dict[str, Any] | None = None,
        checks: list[str] | None = None,
    ) -> dict[str, Any]:
        args: dict[str, Any] = {}
        if target is not None:
            args["target"] = target
        if checks is not None:
            args["checks"] = checks
        return self.call("audit_layout", args)

    def get_property(self, target: str | dict[str, Any], name: str | list[str]) -> Any:
        names = [name] if isinstance(name, str) else list(name)
        res = self.call("get_property", {"target": target, "names": names})
        values = res.get("values", {}) if isinstance(res, dict) else {}
        if isinstance(name, str):
            return values.get(name)
        return values

    def set_property(
        self, target: str | dict[str, Any], name: str, value: Any
    ) -> dict[str, Any]:
        return self.call("set_property", {"target": target, "name": name, "value": value})

    def inspect_accessible(
        self, target: str | dict[str, Any], *, allow_atspi: bool = True
    ) -> dict[str, Any]:
        return self.call("inspect_accessible", {"target": target}, allow_atspi=allow_atspi)

    def query(self, args: dict[str, Any]) -> dict[str, Any]:
        payload = args if "selector" in args else {"selector": args}
        return self.call("query", payload)

    def interact(self, args: dict[str, Any]) -> dict[str, Any]:
        return self.call("interact", args)

    def list_windows(self) -> dict[str, Any]:
        return self.call("list_windows", {})

    def capture(self, target: str | dict[str, Any], out_path: Path | str) -> dict[str, Any]:
        out = Path(out_path)
        out.parent.mkdir(parents=True, exist_ok=True)
        return self.call("capture", {"target": target}, output_path=out)

    def wait_for(self, args: dict[str, Any], timeout: float = 20.0) -> dict[str, Any]:
        return self.call("wait_for", args, timeout=timeout)

    def close(self) -> None:
        try:
            if self._owns_proc and self.proc is not None:
                _stop_proc_cleanly(self.proc)
            elif self.proc is not None:
                for stream in (self.proc.stdin, self.proc.stdout, self.proc.stderr):
                    if stream is not None:
                        try:
                            stream.close()
                        except OSError:
                            pass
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
    gtk_css.write_text(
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
        "}\n",
        encoding="utf-8",
    )

    settings_ini = gtk4_dir / "settings.ini"
    settings_ini.write_text(
        "[Settings]\n"
        f"gtk-icon-theme-name={icon_theme_name}\n"
        "gtk-application-prefer-dark-theme=1\n",
        encoding="utf-8",
    )

    theme_dir = env.xdg_data / "icons" / icon_theme_name
    apps_dir = theme_dir / "scalable" / "apps"
    actions_dir = theme_dir / "scalable" / "actions"
    apps_dir.mkdir(parents=True, exist_ok=True)
    actions_dir.mkdir(parents=True, exist_ok=True)

    index_theme = theme_dir / "index.theme"
    index_theme.write_text(
        "[Icon Theme]\n"
        f"Name={icon_theme_name}\n"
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
        "Type=Scalable\n",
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
            '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" width="16" height="16">'
            '<rect x="2" y="2" width="12" height="12" rx="2" fill="currentColor"/>'
            "</svg>\n",
            encoding="utf-8",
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
        self.routes: dict[str, tuple[bytes, str]] = {}
        self.requests: list[str] = []
        self._lock = threading.Lock()
        parent = self

        class _Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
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
        norm = path if path.startswith("/") else f"/{path}"
        with self._lock:
            self.routes[norm] = (body, content_type)
        return f"{self.base_url}{norm}"

    def __enter__(self) -> MockIconServer:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()


def _github_heading_slug(raw_heading: str) -> str:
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
    return re.sub(r'"[^"]*"', '""', line)


def _strip_mermaid_arrows(line: str) -> str:
    """Replace Mermaid arrow tokens with spaces without regex backtracking."""
    out: list[str] = []
    i = 0
    n = len(line)
    while i < n:
        ch = line[i]
        if ch in "-=.":
            j = i
            while j < n and line[j] in "-=.":
                j += 1
            if j < n and line[j] == ">":
                k = j
                while k < n and line[k] == ">":
                    k += 1
                out.append(" ")
                i = k
                continue
            out.append(line[i:j])
            i = j
            continue
        if (
            ch == "<"
            and i + 2 < n
            and line[i + 1] == "-"
            and line[i + 2] in "-=."
        ):
            k = i + 1
            while k < n and line[k] in "-=.":
                k += 1
            out.append(" ")
            i = k
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def _validate_mermaid_block(block: str, index: int) -> None:
    lines = [ln.rstrip() for ln in block.splitlines()]
    non_empty = [ln.strip() for ln in lines if ln.strip() and not ln.strip().startswith("%%")]
    if not non_empty:
        raise AssertionError(f"Mermaid block #{index} is empty")
    header = non_empty[0]
    recognized = (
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
    if not any(header == kw or header.startswith(kw) for kw in recognized):
        raise AssertionError(
            f"Mermaid block #{index} has unrecognized diagram header: {header!r}"
        )

    is_seq = header.startswith("sequenceDiagram")
    is_flow = header.startswith("flowchart") or header.startswith("graph")
    block_stack: list[str] = []
    paren_depth = 0
    bracket_depth = 0
    brace_depth = 0

    for lineno, raw_line in enumerate(non_empty[1:], start=2):
        stripped = raw_line.strip()
        if stripped.startswith("%%"):
            continue
        first_tok = stripped.split(None, 1)[0]
        if is_seq:
            if first_tok in ("alt", "loop", "opt", "par", "critical", "break", "rect"):
                block_stack.append(first_tok)
            elif first_tok == "else":
                if not block_stack or block_stack[-1] != "alt":
                    raise AssertionError(
                        f"Mermaid block #{index} line {lineno}: 'else' outside 'alt'"
                    )
            elif first_tok == "end":
                if not block_stack:
                    raise AssertionError(
                        f"Mermaid block #{index} line {lineno}: unexpected 'end'"
                    )
                block_stack.pop()
        elif is_flow:
            if first_tok == "subgraph":
                block_stack.append("subgraph")
            elif first_tok == "end":
                if not block_stack:
                    raise AssertionError(
                        f"Mermaid block #{index} line {lineno}: unexpected 'end'"
                    )
                block_stack.pop()

        cleaned = _strip_mermaid_quoted(stripped)
        cleaned = _strip_mermaid_arrows(cleaned)
        for ch in cleaned:
            if ch == "(":
                paren_depth += 1
            elif ch == ")":
                paren_depth -= 1
            elif ch == "[":
                bracket_depth += 1
            elif ch == "]":
                bracket_depth -= 1
            elif ch == "{":
                brace_depth += 1
            elif ch == "}":
                brace_depth -= 1
            if paren_depth < 0 or bracket_depth < 0 or brace_depth < 0:
                raise AssertionError(
                    f"Mermaid block #{index} line {lineno}: unmatched closing delimiter in {raw_line!r}"
                )

    if block_stack:
        raise AssertionError(
            f"Mermaid block #{index} has unclosed block(s): {block_stack!r}"
        )
    if paren_depth != 0 or bracket_depth != 0 or brace_depth != 0:
        raise AssertionError(
            f"Mermaid block #{index} has unbalanced delimiters "
            f"(paren={paren_depth}, bracket={bracket_depth}, brace={brace_depth})"
        )


def validate_readme_and_svgs(
    repo_root: Path,
    *,
    rpmx_bin: Path | None = None,
    rpmx_gui_bin: Path | None = None,
    check_live_binaries: bool = True,
) -> dict[str, Any]:
    """Validate `assets/*.svg`, `README.md` links/anchors/Mermaid/branding, and live CLI/config parity."""
    readme_path = repo_root / "README.md"
    if not readme_path.is_file():
        raise AssertionError(f"Missing README.md at {readme_path}")
    readme_text = readme_path.read_text(encoding="utf-8")

    # 1. Validate all assets/*.svg
    assets_dir = repo_root / "assets"
    if not assets_dir.is_dir():
        raise AssertionError(f"Missing assets directory at {assets_dir}")
    svg_files = sorted(assets_dir.glob("*.svg"))
    if not svg_files:
        raise AssertionError(f"No SVG files found in {assets_dir}")

    xmllint = shutil.which("xmllint")
    dynamic_svgs: dict[str, bool] = {}
    for svg_path in svg_files:
        raw = svg_path.read_text(encoding="utf-8")
        try:
            root = ET.fromstring(raw)
        except ET.ParseError as exc:
            raise AssertionError(f"Malformed SVG XML in {svg_path.name}: {exc}") from exc

        if xmllint:
            lint = subprocess.run(
                [xmllint, "--noout", str(svg_path)],
                capture_output=True,
                text=True,
                timeout=10,
            )
            if lint.returncode != 0:
                raise AssertionError(
                    f"xmllint failed for {svg_path.name}: {lint.stderr.strip()}"
                )

        if not root.tag.lower().endswith("svg"):
            raise AssertionError(f"{svg_path.name} root tag is not <svg>: {root.tag!r}")
        vb = (root.attrib.get("viewBox") or "").strip()
        vb_parts = [p for p in re.split(r"[\s,]+", vb) if p]
        if len(vb_parts) != 4:
            raise AssertionError(f"{svg_path.name} missing/invalid viewBox: {vb!r}")
        try:
            _, _, vb_w, vb_h = (float(x) for x in vb_parts)
        except ValueError as exc:
            raise AssertionError(f"{svg_path.name} non-numeric viewBox: {vb!r}") from exc
        if vb_w <= 0 or vb_h <= 0:
            raise AssertionError(f"{svg_path.name} non-positive viewBox dimensions: {vb!r}")

        has_anim = False
        for elem in root.iter():
            local = elem.tag.rsplit("}", 1)[-1].lower()
            if local == "script":
                raise AssertionError(f"Forbidden <script> element found in {svg_path.name}")
            for attr_name, attr_val in elem.attrib.items():
                attr_local = attr_name.rsplit("}", 1)[-1].lower()
                if attr_local.startswith("on"):
                    raise AssertionError(
                        f"Forbidden inline event handler {attr_name!r} in {svg_path.name}"
                    )
                if attr_local in ("href", "src"):
                    val_norm = re.sub(r"[\s\x00-\x1f]+", "", str(attr_val)).lower()
                    if val_norm.startswith(("javascript:", "vbscript:", "data:text/html")):
                        raise AssertionError(
                            f"Forbidden unsafe URI in {attr_name!r} of {svg_path.name}: {attr_val!r}"
                        )
            if local in ("animate", "animatemotion", "animatetransform"):
                has_anim = True
            if local == "style" and elem.text and "@keyframes" in elem.text:
                has_anim = True
        dynamic_svgs[svg_path.name] = has_anim

    for required_dynamic in ("banner.svg", "architecture.svg"):
        if required_dynamic not in dynamic_svgs:
            raise AssertionError(f"Missing required asset assets/{required_dynamic}")
        if not dynamic_svgs[required_dynamic]:
            raise AssertionError(
                f"assets/{required_dynamic} must contain CSS @keyframes or SMIL animation"
            )

    # 2. README branding & fenced code blocks (Mermaid + TOML)
    if "YAPA" not in readme_text or "rpmx" not in readme_text:
        raise AssertionError("README.md must preserve YAPA and rpmx branding")

    in_fence = False
    fence_char = ""
    fence_lang = ""
    fence_buf: list[str] = []
    mermaid_blocks: list[str] = []
    toml_blocks: list[str] = []
    outside_lines: list[str] = []
    headings: dict[str, int] = {}
    slug_counts: dict[str, int] = {}

    for line in readme_text.splitlines():
        m_fence = re.match(r"^\s*(```+|~~~+)\s*(.*)$", line)
        if m_fence:
            marker = m_fence.group(1)
            info = m_fence.group(2).strip().lower()
            if not in_fence:
                in_fence = True
                fence_char = marker[0]
                fence_lang = info.split()[0] if info else ""
                fence_buf = []
                continue
            elif marker[0] == fence_char:
                content = "\n".join(fence_buf)
                if fence_lang == "mermaid":
                    mermaid_blocks.append(content)
                elif fence_lang == "toml":
                    toml_blocks.append(content)
                in_fence = False
                fence_char = ""
                fence_lang = ""
                fence_buf = []
                continue
        if in_fence:
            fence_buf.append(line)
        else:
            outside_lines.append(line)
            m_h = re.match(r"^#{1,6}\s+(.+?)\s*#*\s*$", line)
            if m_h:
                base = _github_heading_slug(m_h.group(1))
                cnt = slug_counts.get(base, 0)
                slug = base if cnt == 0 else f"{base}-{cnt}"
                slug_counts[base] = cnt + 1
                headings[slug] = 1
            for hm in re.finditer(r"<h[1-6][^>]*>(.*?)</h[1-6]>", line, flags=re.IGNORECASE):
                base = _github_heading_slug(hm.group(1))
                cnt = slug_counts.get(base, 0)
                slug = base if cnt == 0 else f"{base}-{cnt}"
                slug_counts[base] = cnt + 1
                headings[slug] = 1

    if in_fence:
        raise AssertionError("README.md contains an unclosed fenced code block")
    if not mermaid_blocks:
        raise AssertionError("README.md must contain at least one Mermaid diagram")
    for idx, mb in enumerate(mermaid_blocks, start=1):
        _validate_mermaid_block(mb, idx)

    # 3. Relative links & #heading-anchors outside code blocks
    outside_text = "\n".join(outside_lines)
    raw_targets: list[str] = []
    for m in re.finditer(r"!?\[[^\]]*\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)", outside_text):
        raw_targets.append(m.group(1).strip())
    for m in re.finditer(r"""<(?:img|a)\b[^>]*?\b(?:src|href)=["']([^"']+)["']""", outside_text):
        raw_targets.append(m.group(1).strip())

    checked_links = 0
    for target in raw_targets:
        if target.startswith(("http://", "https://", "mailto:", "data:")):
            continue
        checked_links += 1
        if target.startswith("#"):
            anchor = target[1:]
            if anchor not in headings:
                raise AssertionError(
                    f"Broken heading anchor {target!r} in README.md (known: {sorted(headings)})"
                )
        else:
            rel_part = target.split("#", 1)[0].split("?", 1)[0]
            if not rel_part:
                continue
            resolved = (repo_root / rel_part).resolve()
            if not resolved.exists():
                raise AssertionError(
                    f"Broken relative link {target!r} in README.md (missing {resolved})"
                )

    # 4. Exit code contract check
    for code in ("0", "1", "2", "10", "11", "12", "13", "14", "15"):
        if not re.search(rf"(?<!\d){re.escape(code)}(?!\d)", readme_text):
            raise AssertionError(f"README.md missing documented exit code {code}")

    # 5. Live CLI/config parity (validate every TOML config block & detect conflicts)
    parsed_toml: dict[str, Any] = {}
    seen_toml_keys: dict[tuple[str, str], Any] = {}
    config_sections = ("ui", "sources", "behavior", "downloads", "rollback")
    for tb in toml_blocks:
        try:
            doc = tomllib.loads(tb)
        except tomllib.TOMLDecodeError as exc:
            raise AssertionError(f"Invalid TOML example in README.md: {exc}") from exc
        if "ui" in doc and isinstance(doc["ui"], dict):
            if doc["ui"].get("theme") != "system":
                raise AssertionError(
                    f"README.md TOML [ui].theme must default to 'system', got {doc['ui'].get('theme')!r}"
                )
        for sec in config_sections:
            sec_val = doc.get(sec)
            if not isinstance(sec_val, dict):
                continue
            merged_sec = parsed_toml.setdefault(sec, {})
            for k, v in sec_val.items():
                key_pair = (sec, str(k))
                if key_pair in seen_toml_keys and seen_toml_keys[key_pair] != v:
                    raise AssertionError(
                        f"Conflicting TOML values in README.md for {sec}.{k}: "
                        f"{seen_toml_keys[key_pair]!r} vs {v!r}"
                    )
                seen_toml_keys[key_pair] = v
                merged_sec[k] = v

    if parsed_toml and ("ui" in parsed_toml or "sources" in parsed_toml):
        ui_sec = parsed_toml.get("ui", {})
        if ui_sec.get("theme") != "system":
            raise AssertionError(
                f"README.md TOML [ui].theme must default to 'system', got {ui_sec.get('theme')!r}"
            )

    live_config: dict[str, str] = {}
    if check_live_binaries:
        rbin = rpmx_bin or resolve_rpmx_bin()
        gbin = rpmx_gui_bin or resolve_rpmx_gui_bin()
        if rbin.is_file() and os.access(rbin, os.X_OK):
            with tempfile.TemporaryDirectory(prefix="rpmx-doc-check-") as td:
                td_path = Path(td)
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
                for line in cfg_proc.stdout.splitlines():
                    if not line.strip():
                        continue
                    ev = json.loads(line)
                    if ev.get("type") == "item" and ev.get("kind") == "config-entry":
                        d = ev.get("data", {})
                        if "key" in d and "value" in d:
                            live_config[str(d["key"])] = str(d["value"])

                help_proc = subprocess.run(
                    [str(rbin), "--help"],
                    env=clean_env,
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                if help_proc.returncode != 0:
                    raise AssertionError(f"rpmx --help failed: {help_proc.stderr}")
                for subcmd in (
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
                ):
                    if subcmd not in help_proc.stdout:
                        raise AssertionError(f"rpmx --help missing subcommand {subcmd!r}")
                    if subcmd not in readme_text:
                        raise AssertionError(f"README.md missing CLI subcommand {subcmd!r}")

                if parsed_toml and live_config:
                    if "ui.theme" in live_config:
                        doc_theme = parsed_toml.get("ui", {}).get("theme")
                        if doc_theme != live_config["ui.theme"]:
                            raise AssertionError(
                                f"README.md ui.theme={doc_theme!r} != live rpmx config ui.theme={live_config['ui.theme']!r}"
                            )
                    if "sources.priority" in live_config:
                        doc_prio = ",".join(parsed_toml.get("sources", {}).get("priority", []))
                        if doc_prio != live_config["sources.priority"]:
                            raise AssertionError(
                                f"README.md sources.priority={doc_prio!r} != live {live_config['sources.priority']!r}"
                            )
                    if "sources.enabled" in live_config:
                        doc_en = ",".join(parsed_toml.get("sources", {}).get("enabled", []))
                        if doc_en != live_config["sources.enabled"]:
                            raise AssertionError(
                                f"README.md sources.enabled={doc_en!r} != live {live_config['sources.enabled']!r}"
                            )
                    if "rollback.max_backups" in live_config:
                        doc_mb = str(parsed_toml.get("rollback", {}).get("max_backups", ""))
                        if doc_mb != live_config["rollback.max_backups"]:
                            raise AssertionError(
                                f"README.md rollback.max_backups={doc_mb!r} != live {live_config['rollback.max_backups']!r}"
                            )
                    if "offline" in live_config:
                        doc_off = str(parsed_toml.get("behavior", {}).get("offline", "")).lower()
                        if doc_off != live_config["offline"]:
                            raise AssertionError(
                                f"README.md behavior.offline={doc_off!r} != live {live_config['offline']!r}"
                            )
                    if "downloads.icons" in live_config:
                        doc_ic = str(parsed_toml.get("downloads", {}).get("icons", "")).lower()
                        if doc_ic != live_config["downloads.icons"]:
                            raise AssertionError(
                                f"README.md downloads.icons={doc_ic!r} != live {live_config['downloads.icons']!r}"
                            )

        if gbin.is_file() and os.access(gbin, os.X_OK):
            gui_help = subprocess.run(
                [str(gbin), "--help"],
                capture_output=True,
                text=True,
                timeout=15,
            )
            if gui_help.returncode != 0:
                raise AssertionError(f"rpmx-gui --help failed: {gui_help.stderr}")
            for flag in (
                "--check-updates",
                "--headless-smoke",
                "--settings",
                "--offline",
                "--tab",
                "--reset-cache",
            ):
                if flag not in gui_help.stdout:
                    raise AssertionError(f"rpmx-gui --help missing flag {flag!r}")
                if flag not in readme_text:
                    raise AssertionError(f"README.md missing rpmx-gui flag {flag!r}")

    return {
        "svg_count": len(svg_files),
        "dynamic_svgs": dynamic_svgs,
        "mermaid_count": len(mermaid_blocks),
        "checked_links": checked_links,
        "live_config": live_config,
    }


def assert_gui_verified_symbol_contract(
    row_texts: list[str],
    *,
    subtitle: str | None = None,
    verified_widget: dict[str, Any] | None = None,
    expect_verified: bool = True,
) -> None:
    """Enforce F1 verified symbol contract and reject legacy `"Verified"` pill / `"Verified • "` subtitle."""
    for txt in row_texts:
        norm = txt.strip().lower()
        if norm in ("verified", "[verified]"):
            raise AssertionError(
                f"Legacy 'Verified' pill label must be removed under F1, found {txt!r} in {row_texts!r}"
            )
        if norm.startswith("verified •") or norm.startswith("verified \u2022"):
            raise AssertionError(
                f"Legacy 'Verified • ' subtitle prefix must be removed under F1, found {txt!r}"
            )

    if subtitle is not None:
        sub_norm = subtitle.strip().lower()
        if sub_norm.startswith("verified •") or sub_norm.startswith("verified \u2022"):
            raise AssertionError(
                f"Legacy 'Verified • ' subtitle prefix must be removed under F1, got {subtitle!r}"
            )

    if expect_verified:
        if not verified_widget:
            raise AssertionError(
                "Expected compact verified symbol widget beside package name, got None"
            )
        tooltip = str(
            verified_widget.get("tooltip_text") or verified_widget.get("tooltip") or ""
        ).strip()
        a11y_label = str(
            verified_widget.get("accessible_label") or verified_widget.get("label") or ""
        ).strip()
        a11y_desc = str(
            verified_widget.get("accessible_description")
            or verified_widget.get("description")
            or ""
        ).strip()
        if not tooltip:
            raise AssertionError(
                f"Verified symbol widget must expose a non-empty hover tooltip: {verified_widget!r}"
            )
        if not (a11y_label or a11y_desc):
            raise AssertionError(
                f"Verified symbol widget must expose an accessible label or description: {verified_widget!r}"
            )
        widget_text = str(verified_widget.get("text") or "").strip().lower()
        if widget_text in ("verified", "[verified]"):
            raise AssertionError(
                f"Verified symbol widget must be a compact symbol, not a 'Verified' pill: {verified_widget!r}"
            )
    else:
        if verified_widget:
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
            wf = session.wait_for(
                {"target": {"automation_id": row_id}, "condition": "exists", "timeout_ms": timeout_ms},
                timeout=max(10.0, timeout_ms / 1000.0 + 5.0),
            )
            if not wf.get("satisfied", True):
                raise AssertionError(f"Package row {row_id!r} did not appear: {wf!r}")

            label_res = session.query(
                {
                    "type_name": "GtkLabel",
                    "ancestor": {"automation_id": row_id},
                    "state": {"visible": True, "mapped": True},
                }
            )
            row_texts: list[str] = []
            for m in label_res.get("matches", []):
                txt = m.get("text")
                if not txt:
                    txt = session.get_property(m["ref"], "label")
                if isinstance(txt, str) and txt.strip():
                    row_texts.append(txt.strip())

            # Inspect package icon inside .rpmx-icon-frame
            pkg_icon_props: dict[str, Any] = {}
            frame_imgs = session.query(
                {
                    "type_name": "GtkImage",
                    "ancestor": {"css_class": "rpmx-icon-frame", "ancestor": {"automation_id": row_id}},
                    "state": {"visible": True, "mapped": True},
                }
            ).get("matches", [])
            if frame_imgs:
                pkg_icon_props = session.get_property(
                    frame_imgs[0]["ref"],
                    ["icon-name", "file", "paintable", "storage-type", "pixel-size"],
                )

            # Search visible descendants for a verified symbol widget (image/button/box/label)
            verified_widget: dict[str, Any] | None = None
            for type_cand in ("GtkImage", "GtkButton", "GtkBox", "GtkLabel"):
                matches = session.query(
                    {
                        "type_name": type_cand,
                        "ancestor": {"automation_id": row_id},
                        "state": {"visible": True, "mapped": True},
                    }
                ).get("matches", [])
                for m in matches:
                    ref = m["ref"]
                    # Skip the primary app icon inside .rpmx-icon-frame
                    if frame_imgs and ref == frame_imgs[0]["ref"]:
                        continue
                    style = session.inspect_style(ref)
                    css_classes = [c.lower() for c in style.get("css_classes", [])]
                    props = session.get_property(ref, ["tooltip-text", "name"])
                    tooltip = str(props.get("tooltip-text") or "").strip()
                    a11y = session.inspect_accessible(ref, allow_atspi=True)
                    fields = a11y.get("fields", {})
                    a11y_label = str(
                        (fields.get("label") or {}).get("value")
                        or (fields.get("name") or {}).get("value")
                        or ""
                    ).strip()
                    a11y_desc = str((fields.get("description") or {}).get("value") or "").strip()
                    widget_text = str(m.get("text") or "").strip()
                    if is_verified_badge_candidate(
                        type_cand, css_classes, tooltip, a11y_label, a11y_desc, widget_text
                    ):
                        verified_widget = {
                            "ref": ref,
                            "type": type_cand,
                            "css_classes": style.get("css_classes", []),
                            "tooltip_text": tooltip,
                            "accessible_label": a11y_label,
                            "accessible_description": a11y_desc,
                            "text": widget_text,
                        }
                        break
                if verified_widget is not None:
                    break

            return {
                "row_id": row_id,
                "row_texts": row_texts,
                "package_icon": pkg_icon_props,
                "verified_widget": verified_widget,
            }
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


def filter_real_layout_findings(audit_result: dict[str, Any]) -> list[dict[str, Any]]:
    """Filter out benign Libadwaita/GTK layout artifacts (`GtkOverlay` / `AdwDialogHost` modal overlaps & 1px `AdwHeaderBar` border overhang)."""
    real: list[dict[str, Any]] = []
    for f in audit_result.get("findings", []):
        check = f.get("check")
        ev = f.get("evidence") or {}
        if check == "overlapping_siblings" and (
            ev.get("parent_type") == "GtkOverlay"
            or (ev.get("parent_type") == "AdwDialogHost" and f.get("type") == "AdwDialog")
        ):
            continue
        if (
            check == "outside_parent"
            and f.get("type") == "AdwHeaderBar"
            and ev.get("fully_outside") is False
        ):
            overflow = ev.get("overflow_px")
            if isinstance(overflow, dict) and overflow and all(
                isinstance(v, (int, float)) and v <= 1.0 for v in overflow.values()
            ):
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


def _strip_inline_code_spans(text: str) -> str:
    """Strip CommonMark N-backtick inline code spans within each paragraph."""
    paragraphs = re.split(r"(\n\s*\n)", text)
    cleaned: list[str] = []
    for part in paragraphs:
        if not part or (part.isspace() and "\n" in part):
            cleaned.append(part)
            continue
        out_chars: list[str] = []
        i = 0
        n = len(part)
        while i < n:
            if part[i] == "`":
                j = i
                while j < n and part[j] == "`":
                    j += 1
                tick_len = j - i
                k = j
                matched_end = -1
                while k < n:
                    if part[k] == "`":
                        m = k
                        while m < n and part[m] == "`":
                            m += 1
                        if m - k == tick_len:
                            matched_end = m
                            break
                        k = m
                    else:
                        k += 1
                if matched_end != -1:
                    i = matched_end
                    continue
                out_chars.append(part[i:j])
                i = j
            else:
                out_chars.append(part[i])
                i += 1
        cleaned.append("".join(out_chars))
    return "".join(cleaned)


def _strip_markdown_code(text: str) -> str:
    """Return markdown text outside fenced code blocks and inline code spans."""
    in_fence = False
    fence_char = ""
    fence_len = 0
    outside_lines: list[str] = []
    for line in text.splitlines():
        m_fence = re.match(r"^\s*(```+|~~~+)(.*)$", line)
        if m_fence:
            marker = m_fence.group(1)
            trailing = m_fence.group(2)
            if not in_fence:
                if marker[0] == "`" and "`" in trailing:
                    outside_lines.append(line)
                    continue
                in_fence = True
                fence_char = marker[0]
                fence_len = len(marker)
                continue
            if marker[0] == fence_char and len(marker) >= fence_len and not trailing.strip():
                in_fence = False
                fence_char = ""
                fence_len = 0
                continue
        if not in_fence:
            outside_lines.append(line)
    return _strip_inline_code_spans("\n".join(outside_lines))


def _strip_yaml_inline_comment(raw: str) -> str:
    """Strip unquoted YAML `# ...` comments while preserving `#` inside quotes."""
    in_single = False
    in_double = False
    escape = False
    for idx, ch in enumerate(raw):
        if escape:
            escape = False
            continue
        if in_double:
            if ch == "\\":
                escape = True
            elif ch == '"':
                in_double = False
            continue
        if in_single:
            if ch == "'":
                in_single = False
            continue
        if ch == '"':
            in_double = True
        elif ch == "'":
            in_single = True
        elif ch == "#" and (idx == 0 or raw[idx - 1].isspace()):
            return raw[:idx].strip()
    return raw.strip()


def _unquote_yaml_scalar(raw: str) -> Any:
    val = _strip_yaml_inline_comment(raw)
    if not val:
        return ""
    if (val.startswith('"') and val.endswith('"')) or (val.startswith("'") and val.endswith("'")):
        return val[1:-1]
    low = val.lower()
    if low == "true":
        return True
    if low == "false":
        return False
    if val.startswith("[") and val.endswith("]"):
        inner = val[1:-1].strip()
        if not inner:
            return []
        return [_unquote_yaml_scalar(p) for p in inner.split(",")]
    return val


def _parse_issue_template_yaml(text: str) -> dict[str, Any]:
    """Parse GitHub `.github/ISSUE_TEMPLATE/*.yml` subsets using Python stdlib only (no PyYAML)."""
    doc: dict[str, Any] = {"labels": [], "body": []}
    lines = text.splitlines()
    i = 0
    in_body = False
    in_labels_list = False
    current_item: dict[str, Any] | None = None
    item_indent: int | None = None
    child_indent: int | None = None
    in_validations = False

    while i < len(lines):
        raw = lines[i]
        stripped = raw.strip()
        i += 1
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(raw) - len(raw.lstrip(" "))

        # Consume literal/folded block scalars cleanly so embedded `:` lines are skipped.
        if re.match(r"^[^#:\n]+:\s*[|>][-+]?\s*(?:#.*)?$", stripped):
            block_indent = indent
            while i < len(lines):
                nxt = lines[i]
                if not nxt.strip():
                    i += 1
                    continue
                nxt_indent = len(nxt) - len(nxt.lstrip(" "))
                if nxt_indent > block_indent:
                    i += 1
                else:
                    break
            continue

        if indent == 0 and not (
            (in_labels_list and stripped.startswith("- "))
            or (in_body and stripped.startswith("- "))
        ):
            in_body = False
            in_labels_list = False
            in_validations = False
            current_item = None
            item_indent = None
            child_indent = None
            m = re.match(r"^([A-Za-z0-9_-]+):\s*(.*)$", stripped)
            if not m:
                continue
            key, rest = m.group(1), _strip_yaml_inline_comment(m.group(2))
            if key == "body":
                in_body = True
            elif key == "labels":
                if rest:
                    parsed = _unquote_yaml_scalar(rest)
                    doc["labels"] = parsed if isinstance(parsed, list) else [parsed]
                else:
                    in_labels_list = True
            elif rest:
                doc[key] = _unquote_yaml_scalar(rest)
            else:
                doc[key] = None
            continue

        if in_labels_list and stripped.startswith("- "):
            doc["labels"].append(_unquote_yaml_scalar(stripped[2:]))
            continue

        if in_body:
            if stripped.startswith("- ") and (
                (item_indent is None and indent <= 2) or (item_indent is not None and indent == item_indent)
            ):
                item_indent = indent
                child_indent = None
                in_validations = False
                current_item = {}
                doc["body"].append(current_item)
                after = _strip_yaml_inline_comment(stripped[2:])
                m_kv = re.match(r"^([A-Za-z0-9_-]+):\s*(.*)$", after)
                if m_kv:
                    v = _strip_yaml_inline_comment(m_kv.group(2))
                    if m_kv.group(1) == "validations" and not v:
                        in_validations = True
                    else:
                        current_item[m_kv.group(1)] = _unquote_yaml_scalar(v)
                continue
            if current_item is not None and item_indent is not None and indent > item_indent:
                if child_indent is None or indent == child_indent:
                    child_indent = indent
                    in_validations = False
                    m_kv = re.match(r"^([A-Za-z0-9_-]+):\s*(.*)$", stripped)
                    if m_kv:
                        k, v = m_kv.group(1), _strip_yaml_inline_comment(m_kv.group(2))
                        if k == "validations":
                            in_validations = True
                        elif v:
                            current_item[k] = _unquote_yaml_scalar(v)
                elif in_validations and indent > child_indent:
                    m_kv = re.match(r"^([A-Za-z0-9_-]+):\s*(.*)$", stripped)
                    if m_kv:
                        current_item[f"validations.{m_kv.group(1)}"] = _unquote_yaml_scalar(m_kv.group(2))

    return doc


def validate_contribution_docs(
    repo_root: Path,
    rpmx_bin: Path | None = None,
    check_live_binaries: bool = True,
) -> list[str]:
    """Validate R1 contribution docs, templates, links, config keys, and CI command parity."""
    violations: list[str] = []
    repo_root = Path(repo_root)

    # 1. Relative markdown links across contribution docs & PR template
    md_files: list[Path] = []
    for rel in (
        "README.md",
        "CONTRIBUTING.md",
        "AGENTS.md",
        "GEMINI.md",
        "PLAN.md",
        "DESIGN.md",
        ".github/PULL_REQUEST_TEMPLATE.md",
    ):
        p = repo_root / rel
        if not p.is_file():
            violations.append(f"Missing required documentation file: {rel}")
        else:
            md_files.append(p)

    docs_dir = repo_root / "docs"
    if not docs_dir.is_dir():
        violations.append("Missing required docs/ directory")
    else:
        doc_mds = sorted(docs_dir.glob("*.md"))
        if not doc_mds:
            violations.append("No markdown files found in docs/")
        md_files.extend(doc_mds)

    for md_path in md_files:
        outside = _strip_markdown_code(md_path.read_text(encoding="utf-8"))
        targets: list[str] = []
        for m in re.finditer(
            r"!?\[[^\]]*\]\((?:<([^>\n]+)>|([^)\s]+))(?:\s+[\"'][^\"']*[\"'])?\)",
            outside,
        ):
            targets.append((m.group(1) or m.group(2) or "").strip())
        for m in re.finditer(r"""<(?:img|a)\b[^>]*?\b(?:src|href)=["']([^"']+)["']""", outside):
            targets.append(m.group(1).strip())

        rel_md = md_path.relative_to(repo_root)
        for target in targets:
            if target.startswith(("http://", "https://", "mailto:", "data:", "#")):
                continue
            rel_part = target.split("#", 1)[0].split("?", 1)[0]
            if not rel_part:
                continue
            resolved = (md_path.parent / rel_part).resolve()
            if not resolved.exists():
                violations.append(f"Broken relative link {target!r} in {rel_md} (missing {resolved})")

    # 2. Documented `rpmx config get <KEY>` commands in active docs/*.md (excluding historical docs/journal.md) & README.md
    config_doc_files: list[Path] = []
    if (repo_root / "README.md").is_file():
        config_doc_files.append(repo_root / "README.md")
    if docs_dir.is_dir():
        config_doc_files.extend(p for p in sorted(docs_dir.glob("*.md")) if p.name != "journal.md")

    documented_get_keys: list[tuple[Path, str]] = []
    for cf in config_doc_files:
        txt = cf.read_text(encoding="utf-8")
        if "downloads.zypp_max_concurrent_connections" in txt:
            violations.append(
                f"Stale config key 'downloads.zypp_max_concurrent_connections' in {cf.relative_to(repo_root)} "
                f"(expected 'system.zypp.max_concurrent_connections')"
            )
        for m in re.finditer(r"\brpmx(?:\s+--output\s+\S+)?\s+config\s+get\s+([A-Za-z][A-Za-z0-9_.-]*)", txt):
            key = m.group(1).rstrip(".")
            if not key or key.startswith("-"):
                continue
            documented_get_keys.append((cf, key))
            if "zypp" in key and key != "system.zypp.max_concurrent_connections":
                violations.append(
                    f"Unexpected zypp config key {key!r} in {cf.relative_to(repo_root)} "
                    f"(expected 'system.zypp.max_concurrent_connections')"
                )

    if check_live_binaries:
        rbin = rpmx_bin if rpmx_bin is not None else resolve_rpmx_bin()
        if not (rbin.is_file() and os.access(rbin, os.X_OK)):
            if rpmx_bin is not None:
                violations.append(f"Configured rpmx_bin is missing or not executable: {rbin}")
        elif documented_get_keys:
            seen_keys: set[str] = set()
            with IsolatedEnv() as env:
                env.config_path.write_text("", encoding="utf-8")
                for _, key in documented_get_keys:
                    if key in seen_keys:
                        continue
                    seen_keys.add(key)
                    try:
                        res = env.run_rpmx(
                            ["--output", "json", "config", "get", key],
                            bin_path=rbin,
                        )
                        if res.returncode == 0:
                            continue
                        if key == "system.zypp.max_concurrent_connections" and res.returncode == 15:
                            if not any(ev.get("code") == "config_key_not_found" for ev in res.error_events()):
                                violations.append(
                                    "Documented `rpmx config get system.zypp.max_concurrent_connections` "
                                    f"exited 15 without `config_key_not_found` error event: {res.events!r}"
                                )
                            continue
                        violations.append(
                            f"Documented `rpmx config get {key}` exited {res.returncode}: {res.stderr.strip()}"
                        )
                    except AssertionError as exc:
                        violations.append(f"Documented `rpmx config get {key}` failed v1 validation: {exc}")

    # 3. `.github/PULL_REQUEST_TEMPLATE.md` CI gate parity
    pr_tpl = repo_root / ".github" / "PULL_REQUEST_TEMPLATE.md"
    if pr_tpl.is_file():
        pr_text = pr_tpl.read_text(encoding="utf-8")
        for req in (
            "cargo fmt --all -- --check",
            "cargo clippy --workspace --all-targets --all-features -- -D warnings",
            "cargo clippy -p rpmx --no-default-features -- -D warnings",
            "cargo clippy -p rpmx-gui --no-default-features -- -D warnings",
            "cargo test --workspace --all-features",
            "cargo test -p rpmx-core --no-default-features",
            "cargo-deny --offline --all-features check",
            "1.93.0",
        ):
            if req not in pr_text:
                violations.append(f".github/PULL_REQUEST_TEMPLATE.md missing required verification item: {req!r}")

    # 4. `CONTRIBUTING.md` completeness & cliff.toml parity
    cliff_path = repo_root / "cliff.toml"
    if cliff_path.is_file():
        try:
            cliff_doc = tomllib.loads(cliff_path.read_text(encoding="utf-8"))
            parsers = cliff_doc.get("git", {}).get("commit_parsers", [])
            has_refactor_parser = any(
                isinstance(p, dict) and "refactor" in str(p.get("message", "")) for p in parsers
            )
            if not has_refactor_parser:
                violations.append("cliff.toml missing ^refactor commit_parser")
        except tomllib.TOMLDecodeError as exc:
            violations.append(f"Invalid cliff.toml: {exc}")

    contrib_path = repo_root / "CONTRIBUTING.md"
    if contrib_path.is_file():
        contrib = contrib_path.read_text(encoding="utf-8")
        if re.search(r"(?<![A-Za-z0-9_-])ref\(", contrib):
            violations.append("CONTRIBUTING.md contains stale Conventional Commit prefix 'ref(' instead of 'refactor('")
        if "refactor(" not in contrib:
            violations.append("CONTRIBUTING.md missing Conventional Commit prefix 'refactor(' matching cliff.toml")
        if "cargo clippy -p rpmx-gui --no-default-features -- -D warnings" not in contrib:
            violations.append("CONTRIBUTING.md missing `cargo clippy -p rpmx-gui --no-default-features -- -D warnings`")
        has_gtk4_dev = ("gtk4-devel" in contrib or "libgtk-4-dev" in contrib)
        has_adw_dev = ("libadwaita-devel" in contrib or "libadwaita-1-dev" in contrib)
        has_pkgconf = ("pkgconf" in contrib or "pkg-config" in contrib)
        if not (has_gtk4_dev and has_adw_dev and has_pkgconf):
            violations.append(
                "CONTRIBUTING.md missing GTK4/Libadwaita dev packages and pkgconf/pkg-config setup instructions"
            )
        for token in ("MOCK_BACKEND", "tests/e2e/", "AGENTS.md", "GEMINI.md", "DESIGN.md", "docs/journal.md"):
            if token not in contrib:
                violations.append(f"CONTRIBUTING.md missing required reference/topic: {token!r}")

    # 5. `AGENTS.md` checks
    agents_path = repo_root / "AGENTS.md"
    if agents_path.is_file():
        agents = agents_path.read_text(encoding="utf-8")
        if "cargo clippy -p rpmx-gui --no-default-features -- -D warnings" not in agents:
            violations.append("AGENTS.md missing `cargo clippy -p rpmx-gui --no-default-features -- -D warnings`")
        if not (re.search(r"\bmain\b", agents) and ("branch" in agents.lower() or "commit" in agents.lower())):
            violations.append("AGENTS.md missing branch policy pointer referencing `main`")

    # 6. `docs/architecture.md` --elevated-worker rollback parity
    arch_path = repo_root / "docs" / "architecture.md"
    if arch_path.is_file():
        arch = arch_path.read_text(encoding="utf-8")
        arch_norm = re.sub(r"\s+", " ", arch)
        if re.search(r"install\s*\|\s*remove(?!\s*\|\s*rollback)", arch_norm):
            violations.append("docs/architecture.md omits `rollback` alongside `install|remove` for `--elevated-worker`")
        has_worker_rollback = any(
            "--from tarball" in p and "install" in p and "remove" in p and "rollback" in p
            for p in (re.sub(r"\s+", " ", para) for para in arch.split("\n\n"))
        )
        if not has_worker_rollback:
            violations.append(
                "docs/architecture.md must document `rollback` alongside `install` and `remove` for `--elevated-worker` `--from tarball`"
            )

    # 7. `docs/release-checklist.md` distro & OBS/COPR skip accuracy + unified v* tags
    rc_path = repo_root / "docs" / "release-checklist.md"
    if rc_path.is_file():
        rc_text = rc_path.read_text(encoding="utf-8")
        if re.search(r"\bLeap\s+15\.6\b", rc_text, re.IGNORECASE):
            violations.append("docs/release-checklist.md cites EOL openSUSE Leap 15.6")
        if re.search(r"(?<![A-Za-z0-9_-])(?:cli|gui)-v", rc_text):
            violations.append("docs/release-checklist.md contains legacy split cli-v*/gui-v* tag reference")
        if "fc45" in rc_text.lower():
            violations.append("docs/release-checklist.md contains legacy fc45 distro label")
        rc_low = rc_text.lower()
        if not ("obs" in rc_low and "copr" in rc_low and "skip" in rc_low and "secret" in rc_low):
            violations.append(
                "docs/release-checklist.md must document OBS/COPR skip behavior when secrets are unset"
            )

    # 8. `.github/ISSUE_TEMPLATE/*.yml` stdlib validation
    tpl_dir = repo_root / ".github" / "ISSUE_TEMPLATE"
    if not tpl_dir.is_dir():
        violations.append("Missing .github/ISSUE_TEMPLATE directory")
    else:
        cfg_yml = tpl_dir / "config.yml"
        if not cfg_yml.is_file():
            violations.append("Missing .github/ISSUE_TEMPLATE/config.yml")
        else:
            cfg_parsed = _parse_issue_template_yaml(cfg_yml.read_text(encoding="utf-8"))
            if cfg_parsed.get("blank_issues_enabled") is not False:
                violations.append(".github/ISSUE_TEMPLATE/config.yml must set `blank_issues_enabled: false`")

        for name, expect_diag in (
            ("bug_report.yml", True),
            ("feature_request.yml", False),
            ("feedback.yml", False),
        ):
            tpath = tpl_dir / name
            if not tpath.is_file():
                violations.append(f"Missing .github/ISSUE_TEMPLATE/{name}")
                continue
            raw_yml = tpath.read_text(encoding="utf-8")
            parsed = _parse_issue_template_yaml(raw_yml)
            field_ids = [
                str(item.get("id"))
                for item in parsed.get("body", [])
                if isinstance(item, dict) and item.get("id")
            ]
            has_diag = "diagnostics" in field_ids
            if expect_diag and not has_diag:
                violations.append(f".github/ISSUE_TEMPLATE/{name} missing `diagnostics` field")
            if not expect_diag and has_diag:
                violations.append(f".github/ISSUE_TEMPLATE/{name} must NOT contain `diagnostics` field")
            if name == "bug_report.yml" and "rpmx-diagnostics.md" not in raw_yml:
                violations.append(".github/ISSUE_TEMPLATE/bug_report.yml must mention `rpmx-diagnostics.md`")

    return violations


def validate_release_and_license_metadata(
    repo_root: Path,
    run_external_validators: bool = True,
) -> list[str]:
    """Validate R3 license files, deny.toml, Polkit, AppStream, .desktop, RPM spec, Flatpak, and release.yml."""
    violations: list[str] = []
    repo_root = Path(repo_root)

    # 1. LICENSE-MIT & LICENSE-APACHE
    for lic_name in ("LICENSE-MIT", "LICENSE-APACHE"):
        lp = repo_root / lic_name
        if not lp.is_file() or lp.stat().st_size == 0:
            violations.append(f"Missing or empty license file: {lic_name}")

    # 2. Cargo.toml license & version
    cargo_version = "0.1.0"
    cargo_toml = repo_root / "Cargo.toml"
    if not cargo_toml.is_file():
        violations.append("Missing Cargo.toml")
    else:
        try:
            ct = tomllib.loads(cargo_toml.read_text(encoding="utf-8"))
            cargo_version = str(ct.get("workspace", {}).get("package", {}).get("version") or "0.1.0")
            lic = ct.get("workspace", {}).get("package", {}).get("license")
            if lic != "MIT OR Apache-2.0":
                violations.append(f"Cargo.toml workspace.package.license is {lic!r}, expected 'MIT OR Apache-2.0'")
        except tomllib.TOMLDecodeError as exc:
            violations.append(f"Malformed Cargo.toml: {exc}")

    # 3. deny.toml
    deny_toml = repo_root / "deny.toml"
    if not deny_toml.is_file():
        violations.append("Missing deny.toml")
    else:
        try:
            dt = tomllib.loads(deny_toml.read_text(encoding="utf-8"))
            if dt.get("advisories", {}).get("ignore") != []:
                violations.append(f"deny.toml advisories.ignore must be [], got {dt.get('advisories', {}).get('ignore')!r}")
            allowed_lics = set(dt.get("licenses", {}).get("allow", []))
            required_lics = {"MIT", "Apache-2.0", "Apache-2.0 WITH LLVM-exception", "Unicode-3.0"}
            missing_lics = sorted(required_lics - allowed_lics)
            if missing_lics:
                violations.append(f"deny.toml licenses.allow missing {missing_lics!r}")
            if dt.get("bans", {}).get("wildcards") != "deny":
                violations.append("deny.toml bans.wildcards must be 'deny'")
            if dt.get("sources", {}).get("unknown-registry") != "deny":
                violations.append("deny.toml sources.unknown-registry must be 'deny'")
            if dt.get("sources", {}).get("unknown-git") != "deny":
                violations.append("deny.toml sources.unknown-git must be 'deny'")
        except tomllib.TOMLDecodeError as exc:
            violations.append(f"Malformed deny.toml: {exc}")

    # 4. Polkit policy
    polkit_path = repo_root / "dist" / "polkit" / "io.github.aka_0x4C3DD.rpmx.policy"
    if not polkit_path.is_file():
        violations.append("Missing dist/polkit/io.github.aka_0x4C3DD.rpmx.policy")
    else:
        try:
            proot = ET.parse(polkit_path).getroot()
            action = proot.find("./action[@id='io.github.aka_0x4C3DD.rpmx.pkexec']")
            if action is None:
                violations.append("Polkit policy missing action id='io.github.aka_0x4C3DD.rpmx.pkexec'")
            else:
                for tag, expected in (
                    ("./defaults/allow_any", "no"),
                    ("./defaults/allow_inactive", "no"),
                    ("./defaults/allow_active", "auth_admin_keep"),
                    ("./annotate[@key='org.freedesktop.policykit.exec.path']", "/usr/bin/rpmx"),
                    ("./annotate[@key='org.freedesktop.policykit.exec.argv1']", "--elevated-worker"),
                ):
                    got = (action.findtext(tag) or "").strip()
                    if got != expected:
                        violations.append(f"Polkit policy {tag} is {got!r}, expected {expected!r}")
        except ET.ParseError as exc:
            violations.append(f"Malformed Polkit policy XML: {exc}")

    # 5. AppStream metainfo
    metainfo_path = repo_root / "dist" / "metainfo" / "io.github.aka_0x4C3DD.rpmx.metainfo.xml"
    if not metainfo_path.is_file():
        violations.append("Missing dist/metainfo/io.github.aka_0x4C3DD.rpmx.metainfo.xml")
    else:
        try:
            mroot = ET.parse(metainfo_path).getroot()
            if (mroot.findtext("./id") or "").strip() != "io.github.aka_0x4C3DD.rpmx":
                violations.append("metainfo.xml <id> must be 'io.github.aka_0x4C3DD.rpmx'")
            if (mroot.findtext("./metadata_license") or "").strip() != "MIT":
                violations.append("metainfo.xml <metadata_license> must be 'MIT'")
            if (mroot.findtext("./project_license") or "").strip() != "MIT OR Apache-2.0":
                violations.append("metainfo.xml <project_license> must be 'MIT OR Apache-2.0'")
            launchable = (mroot.findtext("./launchable[@type='desktop-id']") or "").strip()
            if launchable != "io.github.aka_0x4C3DD.rpmx.desktop":
                violations.append(f"metainfo.xml launchable desktop-id is {launchable!r}")
            releases = mroot.findall("./releases/release")
            if not any(
                r.attrib.get("version") == cargo_version
                and bool(re.fullmatch(r"\d{4}-\d{2}-\d{2}", r.attrib.get("date") or ""))
                and (r.attrib.get("date") or "") >= "2026-12-06"
                for r in releases
            ):
                violations.append(
                    f"metainfo.xml missing <release version='{cargo_version}' date>='2026-12-06'>"
                )
        except ET.ParseError as exc:
            violations.append(f"Malformed metainfo.xml: {exc}")

        if run_external_validators:
            appstreamcli = shutil.which("appstreamcli")
            if appstreamcli:
                proc = subprocess.run(
                    [appstreamcli, "validate", "--no-net", str(metainfo_path)],
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                if proc.returncode != 0:
                    violations.append(
                        f"appstreamcli validate --no-net failed (rc={proc.returncode}): "
                        f"{(proc.stdout + proc.stderr).strip()}"
                    )

    # 6. Desktop file
    desktop_path = repo_root / "dist" / "applications" / "io.github.aka_0x4C3DD.rpmx.desktop"
    if not desktop_path.is_file():
        violations.append("Missing dist/applications/io.github.aka_0x4C3DD.rpmx.desktop")
    else:
        if run_external_validators:
            dfv = shutil.which("desktop-file-validate")
            if dfv:
                proc = subprocess.run(
                    [dfv, str(desktop_path)],
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                if proc.returncode != 0:
                    violations.append(
                        f"desktop-file-validate failed (rc={proc.returncode}): "
                        f"{(proc.stdout + proc.stderr).strip()}"
                    )

    # 7. RPM spec
    spec_path = repo_root / "dist" / "rpm" / "rpmx.spec"
    if not spec_path.is_file():
        violations.append("Missing dist/rpm/rpmx.spec")
    else:
        spec_text = spec_path.read_text(encoding="utf-8")
        if not re.search(r"^License:\s*MIT OR Apache-2\.0\s*$", spec_text, re.MULTILINE):
            violations.append("rpmx.spec missing `License: MIT OR Apache-2.0`")
        src0_match = re.search(r"^Source0:\s*(.+)$", spec_text, re.MULTILINE)
        src0_val = src0_match.group(1).strip() if src0_match else ""
        if (
            not src0_val
            or "cli-v" in src0_val
            or "gui-v" in src0_val
            or ("v%{version}" not in src0_val and "v%{upstream_version}" not in src0_val)
        ):
            violations.append(
                "rpmx.spec Source0 must use unified `v%{version}` or `v%{upstream_version}` "
                "(not `cli-v*` or `gui-v*`)"
            )

        sec_end = r"(?=^%(?:files|changelog|package|prep|build|install|check|clean|description|post|pre|postun|preun)\b|\Z)"
        pkg_gui_sec = re.search(
            rf"^%package\s+-n\s+yapa-gui\s*$(.*?){sec_end}", spec_text, re.MULTILINE | re.DOTALL
        )
        if pkg_gui_sec:
            for ln in pkg_gui_sec.group(1).splitlines():
                if re.match(r"^\s*Requires(?:\([^)]+\))?:", ln) and re.search(
                    r"(?<![A-Za-z0-9_-])(?:rpmx|yapa-cli|%\{name\})(?![A-Za-z0-9_-])", ln
                ):
                    violations.append(
                        f"rpmx.spec %package -n yapa-gui must not have Requires on external CLI (`{ln.strip()}`)"
                    )
        files_cli_sec = re.search(
            rf"^%files\s+-n\s+yapa-cli\s*$(.*?){sec_end}", spec_text, re.MULTILINE | re.DOTALL
        )
        files_gui_sec = re.search(
            rf"^%files\s+-n\s+yapa-gui\s*$(.*?){sec_end}", spec_text, re.MULTILINE | re.DOTALL
        )
        for sec_name, sec_match in (("%files -n yapa-cli", files_cli_sec), ("%files -n yapa-gui", files_gui_sec)):
            if not sec_match:
                violations.append(f"rpmx.spec missing {sec_name} section")
            else:
                sec_body = sec_match.group(1)
                has_mit = bool(re.search(r"^%license\b.*\bLICENSE-MIT\b", sec_body, re.MULTILINE))
                has_apache = bool(re.search(r"^%license\b.*\bLICENSE-APACHE\b", sec_body, re.MULTILINE))
                if not (has_mit and has_apache):
                    violations.append(
                        f"rpmx.spec {sec_name} missing `%license` entries for LICENSE-MIT and LICENSE-APACHE"
                    )
        if files_gui_sec:
            gui_body = files_gui_sec.group(1)
            for req_entry in (
                "%{_bindir}/rpmx",
                "%{_bindir}/rpmx-gui",
                "%{_datadir}/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy",
            ):
                if not re.search(rf"^\s*{re.escape(req_entry)}\s*$", gui_body, re.MULTILINE):
                    violations.append(
                        f"rpmx.spec %files -n yapa-gui missing standalone entry `{req_entry}`"
                    )

        changelog_sec = re.search(r"^%changelog\s*$(.*)$", spec_text, re.MULTILINE | re.DOTALL)
        if not changelog_sec or not re.search(r"\bDec\s+(?:0?6)\s+2026\b", changelog_sec.group(1)):
            violations.append("rpmx.spec %changelog missing `Dec 06 2026` / `Dec  6 2026` release entry")

    # 8. Flatpak manifest
    flatpak_path = repo_root / "dist" / "flatpak" / "io.github.aka_0x4C3DD.rpmx.yml"
    if not flatpak_path.is_file():
        violations.append("Missing dist/flatpak/io.github.aka_0x4C3DD.rpmx.yml")
    else:
        fp_text = flatpak_path.read_text(encoding="utf-8")
        fp_no_comments_lines: list[str] = []
        for raw_ln in fp_text.splitlines():
            stripped_ln = raw_ln.lstrip()
            if stripped_ln.startswith("#") and not stripped_ln.startswith("#!"):
                continue
            # Strip inline `# ...` comments outside quotes while keeping `#!/bin/sh`.
            cleaned_ln = _strip_yaml_inline_comment(raw_ln) if not stripped_ln.startswith("#!") else raw_ln
            fp_no_comments_lines.append(cleaned_ln)
        fp_no_comments = "\n".join(fp_no_comments_lines)

        joined_fp_lines: list[str] = []
        cont_buf = ""
        for fp_ln in fp_no_comments_lines:
            s_ln = fp_ln.rstrip()
            if s_ln.endswith("\\"):
                cont_buf += s_ln[:-1] + " "
            else:
                cont_buf += s_ln
                joined_fp_lines.append(cont_buf)
                cont_buf = ""
        if cont_buf:
            joined_fp_lines.append(cont_buf)
        fp_joined = "\n".join(joined_fp_lines)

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

    # 9. `.github/workflows/release.yml`
    rel_yml = repo_root / ".github" / "workflows" / "release.yml"
    if not rel_yml.is_file():
        violations.append("Missing .github/workflows/release.yml")
    else:
        rel_text = rel_yml.read_text(encoding="utf-8")
        if "SHA256SUMS.txt" not in rel_text:
            violations.append("release.yml missing SHA256SUMS.txt generation")
        if "COPR_CONFIG" not in rel_text or "skipping COPR" not in rel_text:
            violations.append("release.yml missing COPR secret-empty skip guard")
        if "OBS_USER" not in rel_text or "skipping openSUSE OBS" not in rel_text:
            violations.append("release.yml missing OBS secret-empty skip guard")
        if "git-cliff" not in rel_text or "cliff.toml" not in rel_text:
            violations.append("release.yml missing git-cliff invocation with cliff.toml")
        if "LICENSE-MIT" not in rel_text or "LICENSE-APACHE" not in rel_text:
            violations.append("release.yml missing LICENSE-MIT and LICENSE-APACHE packaging/install references")
        if "jobs:" in rel_text and not re.search(
            r"(?i)(?:install\b[^\n]*\bgit-cliff|git-cliff[^\n]*install|tool:\s*[^\n]*git-cliff|git-cliff-action)",
            rel_text,
        ):
            violations.append("release.yml missing git-cliff installation/setup step")
        fp_job = re.search(r"(?ms)^  build-flatpak:\s*(.*?)(?=^  [A-Za-z0-9_-]+:|\Z)", rel_text)
        if fp_job and ("LICENSE-MIT" not in fp_job.group(1) or "LICENSE-APACHE" not in fp_job.group(1)):
            violations.append("release.yml build-flatpak job missing LICENSE-MIT / LICENSE-APACHE installation")
        if "cli-v*" in rel_text or "gui-v*" in rel_text:
            violations.append("release.yml must use unified v* tags instead of cli-v* / gui-v*")
        if "yapa-cli-" not in rel_text or "yapa-gui-" not in rel_text:
            violations.append("release.yml must package yapa-cli- and yapa-gui- release assets")
        if "fc45" in rel_text:
            violations.append("release.yml must not reference fc45")

    return violations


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
        wf_btn = session.wait_for(
            {
                "target": {
                    "type_name": "GtkButton",
                    "text": "Diagnostics & Feedback",
                    "state": {"visible": True},
                },
                "condition": "exists",
                "timeout_ms": 8000,
            }
        )
        if not wf_btn.get("satisfied", True):
            raise AssertionError(f"`Diagnostics & Feedback` button did not appear: {wf_btn!r}")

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
    wf_dlg = session.wait_for(
        {
            "target": {
                "type_name": "GtkButton",
                "text": "Open on GitHub",
                "state": {"visible": True},
            },
            "condition": "exists",
            "timeout_ms": 8000,
        }
    )
    if not wf_dlg.get("satisfied", True):
        raise AssertionError(f"Feedback dialog (`Open on GitHub` button) did not open: {wf_dlg!r}")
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
