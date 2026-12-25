#!/usr/bin/env python3
"""Live `gtk-mcp` R1–R3 verifier & screenshot driver for unmodified `rpmx-gui`."""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[3]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from tests.e2e.harness.harness import (  # noqa: E402
    GtkMcpSession,
    assert_gui_verified_symbol_contract,
    filter_real_layout_findings,
    find_hero_image_via_mcp,
    inspect_button_layouts_via_mcp,
    inspect_package_row_via_mcp,
)


@dataclass
class _RunContext:
    """Shared state passed across live `gtk-mcp` check phases."""

    args: argparse.Namespace
    session: GtkMcpSession
    artifacts_dir: Path
    passed: list[str]
    pending: list[dict[str, str]]
    captures: list[str]


def _host_gsettings_icon_theme() -> str | None:
    """Return the host GNOME icon theme from `gsettings`, or None if unavailable."""
    if not shutil.which("gsettings"):
        return None
    proc = subprocess.run(
        ["gsettings", "get", "org.gnome.desktop.interface", "icon-theme"],
        capture_output=True,
        text=True,
        timeout=5,
    )
    if proc.returncode != 0:
        return None
    val = proc.stdout.strip().strip("'\"")
    return val or None


def _verify_png_file(path: Path) -> None:
    """Assert that `path` exists and starts with a valid PNG signature."""
    if not path.is_file():
        raise AssertionError(f"Expected capture PNG missing: {path}")
    data = path.read_bytes()
    if len(data) < 64 or not data.startswith(b"\x89PNG\r\n\x1a\n"):
        raise AssertionError(f"Invalid PNG capture at {path} (len={len(data)})")


def _select_sidebar_tab(mcp: GtkMcpSession, index: int) -> None:
    """Activate the sidebar navigation row at `index`."""
    mcp.interact(
        {
            "target": {
                "type_name": "GtkListBoxRow",
                "ancestor": {"css_class": "rpmx-sidebar-list"},
                "nth": index,
            },
            "operation": "activate",
        }
    )


def _record_check(
    name: str,
    fn: Any,
    *,
    skip_pending: bool,
    pending_list: list[dict[str, str]],
    passed_list: list[str],
    pending_tagged: bool = True,
) -> Any:
    """Execute one check callback and record pass or pending status."""
    try:
        res = fn()
    except AssertionError as exc:
        if skip_pending and pending_tagged:
            pending_list.append({"check": name, "reason": str(exc)})
            print(f"[PENDING] {name}: {exc}", file=sys.stderr)
            return None
        raise
    passed_list.append(name)
    print(f"[PASS] {name}")
    return res


def _build_isolated_session_config(
    args: argparse.Namespace,
) -> tuple[list[str], dict[str, str | None], tempfile.TemporaryDirectory[str] | None]:
    """Prepare launch arguments and an isolated `RPMX_CONFIG` when unset."""
    launch_args = ["--tab", "dashboard"]
    if args.offline:
        launch_args.append("--offline")
    if os.environ.get("RPMX_CONFIG"):
        return launch_args, {}, None

    tmpdir = tempfile.TemporaryDirectory(prefix="rpmx-mcp-cfg-")
    cfg_file = Path(tmpdir.name) / "config.toml"
    offline_val = "true" if args.offline else "false"
    enabled_sources = (
        '["native", "flatpak", "appimage", "tarball"]'
        if args.offline
        else '["native", "flatpak", "appimage", "tarball", "cargo-binstall"]'
    )
    cfg_file.write_text(
        f"[sources]\nenabled = {enabled_sources}\n\n"
        f"[behavior]\noffline = {offline_val}\n\n"
        f'[ui]\ntheme = "system"\n',
        encoding="utf-8",
    )
    return launch_args, {"RPMX_CONFIG": str(cfg_file)}, tmpdir


def _open_session(
    args: argparse.Namespace,
) -> tuple[GtkMcpSession, tempfile.TemporaryDirectory[str] | None]:
    """Attach to an existing PID or launch `rpmx-gui` under `gtk-mcp`."""
    if args.pid is not None:
        return GtkMcpSession(attach_pid=args.pid, startup_timeout=20.0), None
    launch_args, extra_env, tmpdir = _build_isolated_session_config(args)
    session = GtkMcpSession(
        args=launch_args,
        extra_env=extra_env or None,
        bin_path=Path(args.rpmx_gui_bin) if args.rpmx_gui_bin else None,
        startup_timeout=20.0,
    )
    return session, tmpdir


def _verify_gtk_mcp_attach(session: GtkMcpSession, passed: list[str]) -> None:
    """Confirm the target PID is reported as running by `gtk-mcp apps`."""
    apps_proc = subprocess.run(
        ["gtk-mcp", "apps", "--json"],
        env={k: v for k, v in os.environ.items() if k != "GTK_MCP_DIR"},
        capture_output=True,
        text=True,
        check=True,
        timeout=10,
    )
    apps = json.loads(apps_proc.stdout)
    matching = [a for a in apps if a.get("pid") == session.pid]
    if not matching or matching[0].get("state") != "running":
        raise AssertionError(f"Target pid={session.pid} not running in gtk-mcp apps: {apps!r}")
    passed.append("gtk_mcp_attach")
    print(f"[PASS] gtk_mcp_attach (pid={session.pid}, app_id={matching[0].get('app_id')})")


def _capture_and_record(ctx: _RunContext, filename: str) -> None:
    """Capture the main window to `filename`, verify the PNG, and record it."""
    out_path = ctx.artifacts_dir / filename
    ctx.session.capture({"type_name": "AdwApplicationWindow"}, out_path)
    _verify_png_file(out_path)
    ctx.captures.append(str(out_path))


def _assert_no_layout_findings(session: GtkMcpSession, label: str) -> None:
    """Assert that layout auditing reports no real overflow or overlap bugs."""
    audit = session.audit_layout(checks=["outside_parent", "overlapping_siblings"])
    real = filter_real_layout_findings(audit)
    if real:
        raise AssertionError(f"{label} layout audit findings: {real!r}")


def _check_r3_system_theme(session: GtkMcpSession) -> None:
    """Verify system theme mode preserves the host icon theme without custom accents."""
    settings = session.inspect_settings()
    icon_theme = settings.get("gtk", {}).get("gtk-icon-theme-name")
    host_icon = _host_gsettings_icon_theme()
    if host_icon and host_icon != "Adwaita":
        if icon_theme != host_icon:
            raise AssertionError(f"Expected host icon theme {host_icon!r}, got {icon_theme!r}")
    elif icon_theme == "Adwaita" and host_icon != "Adwaita":
        raise AssertionError(f"Forced Adwaita icon theme: {icon_theme!r}")

    style = session.inspect_style({"type_name": "AdwApplicationWindow"})
    if "rpmx-custom-accent" in style.get("css_classes", []):
        raise AssertionError(
            f"System theme mode must NOT set .rpmx-custom-accent, got {style.get('css_classes')!r}"
        )


def _check_r2_dashboard_os_logo(session: GtkMcpSession) -> None:
    """Verify the Dashboard hero image does not fall back to the generic emblem."""
    hero = find_hero_image_via_mcp(session)
    if hero.get("icon-name") == "emblem-system-symbolic":
        raise AssertionError(
            f"Dashboard hero must show host OS logo, not emblem-system-symbolic: {hero!r}"
        )


def _assert_single_line_button(lbl: str, info: dict[str, Any], message: str) -> None:
    """Raise if a button wraps its label or exceeds single-line height."""
    h = info["allocation"].get("height", 999)
    if h > 44 or info["label"].get("wrap", False):
        raise AssertionError(
            f"{message} (label={lbl!r}, height={h}, wrap={info['label'].get('wrap')}): {info!r}"
        )


def _check_r1_desktop_buttons(session: GtkMcpSession) -> None:
    """Verify primary Dashboard CTA buttons render on a single line at desktop width."""
    btns = inspect_button_layouts_via_mcp(
        session, ("System Upgrade", "Check Updates", "Browse Packages")
    )
    if len(btns) < 3:
        raise AssertionError(f"Missing expected Dashboard buttons: {btns!r}")
    for lbl, info in btns.items():
        _assert_single_line_button(lbl, info, f"Desktop button {lbl!r} is not single-line")


def _assert_narrow_cta_buttons(session: GtkMcpSession, max_width: int) -> None:
    """Verify Dashboard CTA buttons stay within `max_width` and height bounds."""
    cta_btns = inspect_button_layouts_via_mcp(
        session, ("System Upgrade", "Check Updates", "Browse Packages")
    )
    if len(cta_btns) < 3:
        raise AssertionError(f"Missing narrow Dashboard CTA buttons: {cta_btns!r}")
    for lbl, info in cta_btns.items():
        alloc = info["allocation"]
        width = alloc.get("width", 0)
        if width <= 0 or width > max_width or alloc.get("height", 999) > 64:
            raise AssertionError(f"Narrow Dashboard button {lbl!r} out of bounds: {info!r}")


def _check_r1_narrow_dashboard_buttons(session: GtkMcpSession, max_width: int) -> None:
    """Verify compact `Manage` and CTA buttons at narrow (`<=360px`) Dashboard width."""
    manage_btns = inspect_button_layouts_via_mcp(session, ("Manage",))
    if "Manage" not in manage_btns:
        raise AssertionError(
            f"Expected compact 'Manage' row-suffix button at <=360px, got {manage_btns!r}"
        )
    _assert_single_line_button(
        "Manage",
        manage_btns["Manage"],
        "Narrow 'Manage' button wrapped or exceeded single-line height",
    )
    _assert_narrow_cta_buttons(session, max_width)


def _check_r1_activity_copy(session: GtkMcpSession) -> None:
    """Verify the Activity tab button omits any trailing ellipsis."""
    exact = session.query(
        {"type_name": "GtkButton", "text": "Diagnostics & Feedback", "state": {"visible": True}}
    )
    stale = session.query(
        {"type_name": "GtkButton", "text": "Diagnostics & Feedback…", "state": {"visible": True}}
    )
    if len(exact.get("matches", [])) != 1 or len(stale.get("matches", [])) != 0:
        raise AssertionError(
            f"Expected exact 'Diagnostics & Feedback' without ellipsis: exact={exact!r}, stale={stale!r}"
        )


def _fill_and_activate_search(session: GtkMcpSession, text: str) -> None:
    """Fill the visible Browse `GtkSearchEntry` with `text` and activate it."""
    target = {"type_name": "GtkSearchEntry", "state": {"visible": True}}
    session.interact({"target": target, "operation": "fill", "text": text})
    session.interact({"target": target, "operation": "activate"})


def _wait_for_browse_rows(session: GtkMcpSession, query: str) -> None:
    """Wait until Browse search rows appear and finish streaming in."""
    wf_rows = session.wait_for(
        {
            "target": {"type_name": "AdwExpanderRow", "state": {"visible": True}},
            "condition": "exists",
            "timeout_ms": 45000,
        },
        timeout=50.0,
    )
    if not wf_rows.get("satisfied", True):
        raise AssertionError(f"No Browse search result rows appeared for {query!r}: {wf_rows!r}")
    settle_deadline = time.monotonic() + 12.0
    last_count = -1
    stable_since = time.monotonic()
    while time.monotonic() < settle_deadline:
        matches = session.query(
            {"type_name": "AdwExpanderRow", "state": {"visible": True, "mapped": True}}
        ).get("matches", [])
        cnt = len(matches)
        if cnt != last_count:
            last_count = cnt
            stable_since = time.monotonic()
        elif cnt >= 6 or (cnt >= 1 and time.monotonic() - stable_since >= 2.0):
            break
        time.sleep(0.25)
    session.settle(0.4)


def _extract_row_id(session: GtkMcpSession, match: dict[str, Any]) -> str:
    """Return a row's automation ID or widget name, skipping stale references."""
    rname = str(match.get("automation_id") or "")
    if rname:
        return rname
    try:
        return str(session.get_property(match["ref"], ["name"]).get("name") or "")
    except AssertionError as exc:
        if "stale_reference" in str(exc):
            return ""
        raise


def _collect_inspected_rows(session: GtkMcpSession) -> list[dict[str, Any]]:
    """Inspect up to 12 visible `pkg-row::*` expander rows in Browse results."""
    row_matches = session.query(
        {"type_name": "AdwExpanderRow", "state": {"visible": True, "mapped": True}}
    ).get("matches", [])
    row_ids: list[str] = []
    for rm in row_matches[:12]:
        rname = _extract_row_id(session, rm)
        if rname.startswith("pkg-row::") and rname not in row_ids:
            row_ids.append(rname)
    inspected: list[dict[str, Any]] = []
    for rname in row_ids:
        _, src, pkg = rname.split("::", 2)
        inspected.append(inspect_package_row_via_mcp(session, src, pkg))
    return inspected


def _is_verified_row(row: dict[str, Any]) -> bool:
    """Return True if an inspected row carries a verified widget or marker text."""
    return bool(row.get("verified_widget")) or any(
        t.strip().lower() in ("verified", "[verified]") for t in row["row_texts"]
    )


def _check_r1_browse_verified_symbol(inspected_rows: list[dict[str, Any]], query: str) -> None:
    """Verify at least one Browse row exposes the F1 verified symbol contract."""
    if not inspected_rows:
        raise AssertionError("No pkg-row::* rows found to verify R1")
    verified_rows = [r for r in inspected_rows if _is_verified_row(r)]
    if not verified_rows:
        raise AssertionError(
            f"Expected at least one verified search result for {query!r}, inspected={inspected_rows!r}"
        )
    for vr in verified_rows:
        assert_gui_verified_symbol_contract(
            vr["row_texts"],
            verified_widget=vr["verified_widget"],
            expect_verified=True,
        )


def _has_full_color_icon(row: dict[str, Any]) -> bool:
    """Return True if a row icon uses a paintable, file, or non-symbolic icon name."""
    ic = row.get("package_icon", {})
    stype = ic.get("storage-type")
    iname = str(ic.get("icon-name") or "")
    if stype in ("paintable", "file"):
        return True
    return stype == "icon-name" and bool(iname) and not iname.endswith("-symbolic")


def _check_r2_browse_full_color_icons(inspected_rows: list[dict[str, Any]]) -> None:
    """Verify Browse results include at least one full-color application icon."""
    if not inspected_rows:
        raise AssertionError("No pkg-row::* rows found to verify R2")
    if not any(_has_full_color_icon(r) for r in inspected_rows):
        icons = [r.get("package_icon") for r in inspected_rows]
        raise AssertionError(f"Expected at least one full-color app icon in Browse results, got {icons!r}")


def _check_r1_narrow_browse_buttons(session: GtkMcpSession) -> None:
    """Verify the narrow Browse `Install` button stays single-line and unclipped."""
    inst_btns = inspect_button_layouts_via_mcp(session, ("Install",))
    if "Install" not in inst_btns:
        return
    i_info = inst_btns["Install"]
    i_alloc = i_info["allocation"]
    if (
        i_alloc.get("height", 999) > 44
        or i_alloc.get("width", 0) < 45
        or i_info["label"].get("wrap", False)
    ):
        raise AssertionError(f"Narrow 'Install' row-suffix button wrapped or clipped: {i_info!r}")


def _check_r2_browse_cli_generic_symbolic_icon(session: GtkMcpSession) -> None:
    """Verify CLI `cargo-binstall` `ripgrep` displays a generic `*-symbolic` icon."""
    session.interact(
        {
            "target": {"type_name": "GtkSearchEntry", "state": {"visible": True}},
            "operation": "fill",
            "text": "",
        }
    )
    dd_matches = session.query(
        {
            "type_name": "GtkDropDown",
            "ancestor": {"type_name": "GtkSearchBar"},
            "state": {"visible": True, "mapped": True},
        }
    ).get("matches", [])
    if not dd_matches:
        raise AssertionError(f"Browse source GtkDropDown not found: {dd_matches!r}")
    session.set_property(dd_matches[0]["ref"], "selected", 7)
    _fill_and_activate_search(session, "ripgrep")
    wf_cli = session.wait_for(
        {
            "target": {
                "type_name": "AdwExpanderRow",
                "automation_id": "pkg-row::cargo-binstall::ripgrep",
                "state": {"visible": True},
            },
            "condition": "exists",
            "timeout_ms": 30000,
        },
        timeout=35.0,
    )
    if not wf_cli.get("satisfied", True):
        raise AssertionError(f"Expected cargo-binstall ripgrep row for CLI symbolic icon check: {wf_cli!r}")
    cli_row = inspect_package_row_via_mcp(session, "cargo-binstall", "ripgrep")
    ic = cli_row.get("package_icon", {})
    if ic.get("storage-type") != "icon-name" or not str(ic.get("icon-name") or "").endswith("-symbolic"):
        raise AssertionError(f"Expected generic *-symbolic icon for CLI cargo-binstall ripgrep, got {ic!r}")


def _record(ctx: _RunContext, name: str, fn: Any) -> Any:
    """Invoke `_record_check` using shared context lists and flags."""
    return _record_check(
        name,
        fn,
        skip_pending=ctx.args.skip_pending,
        pending_list=ctx.pending,
        passed_list=ctx.passed,
    )


def _run_dashboard_checks(ctx: _RunContext) -> None:
    """Run Dashboard R1–R3 checks and desktop/narrow captures."""
    _record(ctx, "r3_system_theme_and_icon_adherence", lambda: _check_r3_system_theme(ctx.session))
    _record(ctx, "r2_dashboard_os_logo", lambda: _check_r2_dashboard_os_logo(ctx.session))

    ctx.session.resize_window(1280, 760)
    _capture_and_record(ctx, "desktop-dashboard.png")
    _assert_no_layout_findings(ctx.session, "Desktop Dashboard")
    ctx.passed.append("desktop_dashboard_layout_audit")
    print("[PASS] desktop_dashboard_layout_audit")
    _record(ctx, "r1_desktop_single_line_buttons", lambda: _check_r1_desktop_buttons(ctx.session))

    win_narrow = ctx.session.resize_window(340)
    if win_narrow["width"] > 360:
        raise AssertionError(f"Expected narrow width <=360, got {win_narrow['width']}")
    _assert_no_layout_findings(ctx.session, "Narrow Dashboard")
    _record(
        ctx,
        "r1_narrow_dashboard_buttons",
        lambda: _check_r1_narrow_dashboard_buttons(ctx.session, win_narrow["width"]),
    )
    _capture_and_record(ctx, "narrow-dashboard.png")
    ctx.passed.append("narrow_dashboard_reflow_and_capture")
    print(f"[PASS] narrow_dashboard_reflow_and_capture (width={win_narrow['width']})")
    ctx.session.resize_window(1280)


def _run_activity_checks(ctx: _RunContext) -> None:
    """Run Activity tab copy check and capture."""
    _select_sidebar_tab(ctx.session, 5)
    time.sleep(0.3)
    _record(ctx, "r1_activity_diagnostics_feedback_no_ellipsis", lambda: _check_r1_activity_copy(ctx.session))
    _capture_and_record(ctx, "desktop-activity.png")


def _run_browse_checks(ctx: _RunContext) -> None:
    """Run Browse search, R1/R2 checks, narrow reflow, and optional CLI icon check."""
    _select_sidebar_tab(ctx.session, 1)
    wf_search = ctx.session.wait_for(
        {
            "target": {"type_name": "GtkSearchEntry", "state": {"visible": True}},
            "condition": "exists",
            "timeout_ms": 8000,
        }
    )
    if not wf_search.get("satisfied", True):
        raise AssertionError(f"Browse GtkSearchEntry not visible: {wf_search!r}")
    _fill_and_activate_search(ctx.session, ctx.args.search_query)
    _wait_for_browse_rows(ctx.session, ctx.args.search_query)
    _capture_and_record(ctx, "desktop-browse.png")

    inspected_rows = _collect_inspected_rows(ctx.session)
    _record(
        ctx,
        "r1_browse_verified_symbol",
        lambda: _check_r1_browse_verified_symbol(inspected_rows, ctx.args.search_query),
    )
    _record(ctx, "r2_browse_full_color_app_icons", lambda: _check_r2_browse_full_color_icons(inspected_rows))

    win_narrow = ctx.session.resize_window(340)
    if win_narrow["width"] > 360:
        raise AssertionError(f"Expected narrow Browse width <=360, got {win_narrow['width']}")
    _assert_no_layout_findings(ctx.session, "Narrow Browse")
    _record(ctx, "r1_narrow_browse_buttons", lambda: _check_r1_narrow_browse_buttons(ctx.session))
    _capture_and_record(ctx, "narrow-browse.png")
    ctx.passed.append("narrow_browse_reflow_and_capture")
    print("[PASS] narrow_browse_reflow_and_capture")

    if not ctx.args.offline:
        ctx.session.resize_window(1280)
        _record(
            ctx,
            "r2_browse_cli_generic_symbolic_icon",
            lambda: _check_r2_browse_cli_generic_symbolic_icon(ctx.session),
        )


def _run_preset_check(ctx: _RunContext) -> None:
    """Verify the `cobalt` theme preset still applies `.rpmx-custom-accent`."""
    if not ctx.args.preset_check:
        return
    with tempfile.TemporaryDirectory(prefix="rpmx-preset-") as td:
        cfg_p = Path(td) / "config.toml"
        cfg_p.write_text('[ui]\ntheme = "cobalt"\n[behavior]\noffline = true\n', encoding="utf-8")
        with GtkMcpSession(
            args=["--offline", "--tab", "dashboard"],
            bin_path=Path(ctx.args.rpmx_gui_bin) if ctx.args.rpmx_gui_bin else None,
            extra_env={"RPMX_CONFIG": str(cfg_p)},
            startup_timeout=15.0,
        ) as preset_mcp:
            pstyle = preset_mcp.inspect_style({"type_name": "AdwApplicationWindow"})
            if "rpmx-custom-accent" not in pstyle.get("css_classes", []):
                raise AssertionError(
                    f"Expected .rpmx-custom-accent in cobalt preset, got {pstyle!r}"
                )
    ctx.passed.append("r3_optional_preset_still_applies")
    print("[PASS] r3_optional_preset_still_applies")


def run_checks(args: argparse.Namespace) -> dict[str, Any]:
    """Run all live `gtk-mcp` R1–R3 checks and return a summary dictionary."""
    artifacts_dir = Path(args.artifacts_dir)
    artifacts_dir.mkdir(parents=True, exist_ok=True)
    session, isolated_cfg_tmpdir = _open_session(args)
    ctx = _RunContext(
        args=args,
        session=session,
        artifacts_dir=artifacts_dir,
        passed=[],
        pending=[],
        captures=[],
    )
    try:
        _verify_gtk_mcp_attach(ctx.session, ctx.passed)
        time.sleep(1.0)
        _run_dashboard_checks(ctx)
        _run_activity_checks(ctx)
        _run_browse_checks(ctx)
        _run_preset_check(ctx)
    finally:
        session.close()
        if isolated_cfg_tmpdir is not None:
            isolated_cfg_tmpdir.cleanup()
    return {
        "passed": ctx.passed,
        "pending": ctx.pending,
        "captures": ctx.captures,
    }


def main() -> int:
    """Parse CLI arguments, execute `run_checks`, and print the JSON summary."""
    parser = argparse.ArgumentParser(description="Verify live rpmx-gui R1–R3 behavior via gtk-mcp")
    parser.add_argument("--pid", type=int, default=None, help="Attach to already-running rpmx-gui PID")
    parser.add_argument("--rpmx-gui-bin", default=None, help="Path to rpmx-gui binary when launching")
    parser.add_argument("--artifacts-dir", required=True, help="Directory for captured PNG screenshots")
    parser.add_argument("--search-query", default="vlc", help="Browse search query (default: vlc)")
    parser.add_argument("--offline", action="store_true", help="Launch in offline mode when spawning")
    parser.add_argument("--preset-check", action="store_true", help="Also verify cobalt preset applies .rpmx-custom-accent")
    parser.add_argument(
        "--skip-pending",
        action="store_true",
        help="Record pending R1–R3 checks instead of failing (for pre-M1/M2/M3 harness smoke)",
    )
    args = parser.parse_args()
    summary = run_checks(args)
    print(json.dumps(summary, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
