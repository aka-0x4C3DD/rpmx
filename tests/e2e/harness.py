"""Opaque-box E2E test harness for rpmx and rpmx-gui.

Provides isolated temporary workspaces, sanitized environments, flag-aware
mock backend executables, AppStream/tarball/AppImage fixture builders, and
strict frozen `v1` NDJSON + exit code validators.
"""

from __future__ import annotations

import gzip
import hashlib
import io
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any
import xml.sax.saxutils as saxutils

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
        for row in fp.get("installed_rows", []):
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
        if sub == "remove" and dnf.get("remove_stdout"):
            sys.stdout.write(dnf["remove_stdout"])
        if sub == "remove" and dnf.get("remove_stderr"):
            sys.stderr.write(dnf["remove_stderr"])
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
    ) -> Path:
        """Generate AppStream catalog XML / `.xml.gz` under `$XDG_DATA_HOME/flatpak/appstream/`."""
        active_dir = self.xdg_data / "flatpak" / "appstream" / remote / arch / "active"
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
            chunks.append(
                f'  <component type="desktop-application">\n'
                f"    <id>{cid}</id>\n"
                f"    <name>{cname}</name>\n"
                f"    <summary>{csum}</summary>\n"
            )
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
    ) -> CommandResult:
        exe = str(bin_path or resolve_rpmx_gui_bin())
        env = self.build_env(extra_env)
        env.setdefault("GSK_RENDERER", "cairo")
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
    ) -> dict[str, list[str]]:
        """Launch `rpmx-gui` with `GTK_A11Y=atspi` and read child accessible labels per row."""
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

            def collect_texts(node: Any, depth: int = 0) -> list[str]:
                texts: list[str] = []
                if node is None or depth > 20:
                    return texts
                name = (node.get_name() or "").strip()
                if name:
                    texts.append(name)
                for idx in range(min(node.get_child_count(), 60)):
                    texts.extend(collect_texts(node.get_child_at_index(idx), depth + 1))
                return texts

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

            found: dict[str, list[str]] = {}
            while time.monotonic() < deadline:
                for node in walk_nodes(app):
                    if node.get_role_name() == "list item":
                        rname = (node.get_name() or "").strip()
                        if rname in target_names:
                            found[rname] = collect_texts(node)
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
