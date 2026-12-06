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
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[2]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from tests.e2e.harness import (  # noqa: E402
    GtkMcpSession,
    assert_gui_verified_symbol_contract,
    filter_real_layout_findings,
    find_hero_image_via_mcp,
    inspect_button_layouts_via_mcp,
    inspect_package_row_via_mcp,
)


def _host_gsettings_icon_theme() -> str | None:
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
    if not path.is_file():
        raise AssertionError(f"Expected capture PNG missing: {path}")
    data = path.read_bytes()
    if len(data) < 64 or not data.startswith(b"\x89PNG\r\n\x1a\n"):
        raise AssertionError(f"Invalid PNG capture at {path} (len={len(data)})")


def _select_sidebar_tab(mcp: GtkMcpSession, index: int) -> None:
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


def run_checks(args: argparse.Namespace) -> dict[str, Any]:
    artifacts_dir = Path(args.artifacts_dir)
    artifacts_dir.mkdir(parents=True, exist_ok=True)

    passed: list[str] = []
    pending: list[dict[str, str]] = []
    captures: list[str] = []

    isolated_cfg_tmpdir: tempfile.TemporaryDirectory[str] | None = None
    if args.pid is not None:
        session = GtkMcpSession(attach_pid=args.pid, startup_timeout=20.0)
    else:
        launch_args = ["--tab", "dashboard"]
        if args.offline:
            launch_args.append("--offline")
        extra_env: dict[str, str | None] = {}
        if not os.environ.get("RPMX_CONFIG"):
            isolated_cfg_tmpdir = tempfile.TemporaryDirectory(prefix="rpmx-mcp-cfg-")
            cfg_file = Path(isolated_cfg_tmpdir.name) / "config.toml"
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
            extra_env["RPMX_CONFIG"] = str(cfg_file)
        session = GtkMcpSession(
            args=launch_args,
            extra_env=extra_env or None,
            bin_path=Path(args.rpmx_gui_bin) if args.rpmx_gui_bin else None,
            startup_timeout=20.0,
        )

    try:
        # 0. Verify gtk-mcp handshake & apps listing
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

        # Wait briefly for initial detect item to populate Dashboard hero
        time.sleep(1.0)

        # 1. R3: System theme & host icon theme preservation
        def _check_r3_system_theme() -> None:
            settings = session.inspect_settings()
            icon_theme = settings.get("gtk", {}).get("gtk-icon-theme-name")
            host_icon = _host_gsettings_icon_theme()
            if host_icon and host_icon != "Adwaita":
                if icon_theme != host_icon:
                    raise AssertionError(
                        f"Expected host icon theme {host_icon!r}, got {icon_theme!r}"
                    )
            elif icon_theme == "Adwaita" and host_icon != "Adwaita":
                raise AssertionError(f"Forced Adwaita icon theme: {icon_theme!r}")

            style = session.inspect_style({"type_name": "AdwApplicationWindow"})
            if "rpmx-custom-accent" in style.get("css_classes", []):
                raise AssertionError(
                    f"System theme mode must NOT set .rpmx-custom-accent, got {style.get('css_classes')!r}"
                )

        _record_check(
            "r3_system_theme_and_icon_adherence",
            _check_r3_system_theme,
            skip_pending=args.skip_pending,
            pending_list=pending,
            passed_list=passed,
        )

        # 2. R2: Dashboard OS Logo != emblem-system-symbolic
        def _check_r2_dashboard_os_logo() -> None:
            hero = find_hero_image_via_mcp(session)
            if hero.get("icon-name") == "emblem-system-symbolic":
                raise AssertionError(
                    f"Dashboard hero must show host OS logo, not emblem-system-symbolic: {hero!r}"
                )

        _record_check(
            "r2_dashboard_os_logo",
            _check_r2_dashboard_os_logo,
            skip_pending=args.skip_pending,
            pending_list=pending,
            passed_list=passed,
        )

        # 3. R1: Desktop (1024x680 / 1280x800) single-line buttons + layout audit + capture
        session.resize_window(1280, 760)

        dash_desktop_png = artifacts_dir / "desktop-dashboard.png"
        session.capture({"type_name": "AdwApplicationWindow"}, dash_desktop_png)
        _verify_png_file(dash_desktop_png)
        captures.append(str(dash_desktop_png))

        audit_desktop = session.audit_layout(checks=["outside_parent", "overlapping_siblings"])
        real_desktop = filter_real_layout_findings(audit_desktop)
        if real_desktop:
            raise AssertionError(f"Desktop Dashboard layout audit findings: {real_desktop!r}")
        passed.append("desktop_dashboard_layout_audit")
        print("[PASS] desktop_dashboard_layout_audit")

        def _check_r1_desktop_buttons() -> None:
            btns = inspect_button_layouts_via_mcp(
                session, ("System Upgrade", "Check Updates", "Browse Packages")
            )
            if len(btns) < 3:
                raise AssertionError(f"Missing expected Dashboard buttons: {btns!r}")
            for lbl, info in btns.items():
                h = info["allocation"].get("height", 999)
                if h > 44 or info["label"].get("wrap", False):
                    raise AssertionError(
                        f"Desktop button {lbl!r} is not single-line (height={h}, wrap={info['label'].get('wrap')}): {info!r}"
                    )

        _record_check(
            "r1_desktop_single_line_buttons",
            _check_r1_desktop_buttons,
            skip_pending=args.skip_pending,
            pending_list=pending,
            passed_list=passed,
        )

        # 4. Narrow viewport resize (default-width=340 -> <=360px) + button sanity + audit + capture
        win_narrow = session.resize_window(340)
        if win_narrow["width"] > 360:
            raise AssertionError(f"Expected narrow width <=360, got {win_narrow['width']}")
        audit_narrow = session.audit_layout(checks=["outside_parent", "overlapping_siblings"])
        real_narrow = filter_real_layout_findings(audit_narrow)
        if real_narrow:
            raise AssertionError(f"Narrow Dashboard layout audit findings: {real_narrow!r}")

        def _check_r1_narrow_dashboard_buttons() -> None:
            manage_btns = inspect_button_layouts_via_mcp(session, ("Manage",))
            if "Manage" not in manage_btns:
                raise AssertionError(
                    f"Expected compact 'Manage' row-suffix button at <=360px, got {manage_btns!r}"
                )
            m_info = manage_btns["Manage"]
            m_alloc = m_info["allocation"]
            if m_alloc.get("height", 999) > 44 or m_info["label"].get("wrap", False):
                raise AssertionError(
                    f"Narrow 'Manage' button wrapped or exceeded single-line height: {m_info!r}"
                )
            cta_btns = inspect_button_layouts_via_mcp(
                session, ("System Upgrade", "Check Updates", "Browse Packages")
            )
            if len(cta_btns) < 3:
                raise AssertionError(f"Missing narrow Dashboard CTA buttons: {cta_btns!r}")
            for lbl, info in cta_btns.items():
                alloc = info["allocation"]
                if (
                    alloc.get("width", 0) <= 0
                    or alloc.get("width", 0) > win_narrow["width"]
                    or alloc.get("height", 999) > 64
                ):
                    raise AssertionError(
                        f"Narrow Dashboard button {lbl!r} out of bounds: {info!r}"
                    )

        _record_check(
            "r1_narrow_dashboard_buttons",
            _check_r1_narrow_dashboard_buttons,
            skip_pending=args.skip_pending,
            pending_list=pending,
            passed_list=passed,
        )

        dash_narrow_png = artifacts_dir / "narrow-dashboard.png"
        session.capture({"type_name": "AdwApplicationWindow"}, dash_narrow_png)
        _verify_png_file(dash_narrow_png)
        captures.append(str(dash_narrow_png))
        passed.append("narrow_dashboard_reflow_and_capture")
        print(f"[PASS] narrow_dashboard_reflow_and_capture (width={win_narrow['width']})")

        # Restore desktop width
        session.resize_window(1280)

        # 5. Activity tab: Diagnostics & Feedback copy (no trailing …)
        _select_sidebar_tab(session, 5)
        time.sleep(0.3)

        def _check_r1_activity_copy() -> None:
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

        _record_check(
            "r1_activity_diagnostics_feedback_no_ellipsis",
            _check_r1_activity_copy,
            skip_pending=args.skip_pending,
            pending_list=pending,
            passed_list=passed,
        )
        activity_desktop_png = artifacts_dir / "desktop-activity.png"
        session.capture({"type_name": "AdwApplicationWindow"}, activity_desktop_png)
        _verify_png_file(activity_desktop_png)
        captures.append(str(activity_desktop_png))

        # 6. Browse search -> desktop capture + R1 verified symbol + R2 colored icons + narrow capture
        _select_sidebar_tab(session, 1)
        wf_search = session.wait_for(
            {
                "target": {"type_name": "GtkSearchEntry", "state": {"visible": True}},
                "condition": "exists",
                "timeout_ms": 8000,
            }
        )
        if not wf_search.get("satisfied", True):
            raise AssertionError(f"Browse GtkSearchEntry not visible: {wf_search!r}")

        session.interact(
            {
                "target": {"type_name": "GtkSearchEntry", "state": {"visible": True}},
                "operation": "fill",
                "text": args.search_query,
            }
        )
        session.interact(
            {
                "target": {"type_name": "GtkSearchEntry", "state": {"visible": True}},
                "operation": "activate",
            }
        )

        # Wait for search results (AdwExpanderRow) — live debug flatpak search can take ~20s
        wf_rows = session.wait_for(
            {
                "target": {"type_name": "AdwExpanderRow", "state": {"visible": True}},
                "condition": "exists",
                "timeout_ms": 45000,
            },
            timeout=50.0,
        )
        if not wf_rows.get("satisfied", True):
            raise AssertionError(
                f"No Browse search result rows appeared for {args.search_query!r}: {wf_rows!r}"
            )
        # Wait for streaming search results to finish populating (>= 6 rows or stable count)
        row_matches: list[dict[str, Any]] = []
        settle_deadline = time.monotonic() + 12.0
        last_count = -1
        stable_since = time.monotonic()
        while time.monotonic() < settle_deadline:
            row_matches = session.query(
                {"type_name": "AdwExpanderRow", "state": {"visible": True, "mapped": True}}
            ).get("matches", [])
            cnt = len(row_matches)
            if cnt != last_count:
                last_count = cnt
                stable_since = time.monotonic()
            elif cnt >= 6 or (cnt >= 1 and time.monotonic() - stable_since >= 2.0):
                break
            time.sleep(0.25)
        session.settle(0.4)

        browse_desktop_png = artifacts_dir / "desktop-browse.png"
        session.capture({"type_name": "AdwApplicationWindow"}, browse_desktop_png)
        _verify_png_file(browse_desktop_png)
        captures.append(str(browse_desktop_png))

        row_matches = session.query(
            {"type_name": "AdwExpanderRow", "state": {"visible": True, "mapped": True}}
        ).get("matches", [])
        row_ids: list[str] = []
        for rm in row_matches[:12]:
            rname = str(rm.get("automation_id") or "")
            if not rname:
                try:
                    props = session.get_property(rm["ref"], ["name"])
                    rname = str(props.get("name") or "")
                except AssertionError as exc:
                    if "stale_reference" in str(exc):
                        continue
                    raise
            if rname.startswith("pkg-row::") and rname not in row_ids:
                row_ids.append(rname)
        inspected_rows: list[dict[str, Any]] = []
        for rname in row_ids:
            _, src, pkg = rname.split("::", 2)
            inspected_rows.append(inspect_package_row_via_mcp(session, src, pkg))

        def _check_r1_browse_verified_symbol() -> None:
            if not inspected_rows:
                raise AssertionError("No pkg-row::* rows found to verify R1")
            verified_rows = [r for r in inspected_rows if r.get("verified_widget") or any(t.strip().lower() in ("verified", "[verified]") for t in r["row_texts"])]
            if not verified_rows:
                raise AssertionError(
                    f"Expected at least one verified search result for {args.search_query!r}, inspected={inspected_rows!r}"
                )
            for vr in verified_rows:
                assert_gui_verified_symbol_contract(
                    vr["row_texts"],
                    verified_widget=vr["verified_widget"],
                    expect_verified=True,
                )

        _record_check(
            "r1_browse_verified_symbol",
            _check_r1_browse_verified_symbol,
            skip_pending=args.skip_pending,
            pending_list=pending,
            passed_list=passed,
        )

        def _check_r2_browse_full_color_icons() -> None:
            if not inspected_rows:
                raise AssertionError("No pkg-row::* rows found to verify R2")
            has_color = False
            for r in inspected_rows:
                ic = r.get("package_icon", {})
                stype = ic.get("storage-type")
                iname = str(ic.get("icon-name") or "")
                if stype in ("paintable", "file") or (
                    stype == "icon-name" and iname and not iname.endswith("-symbolic")
                ):
                    has_color = True
                    break
            if not has_color:
                raise AssertionError(
                    f"Expected at least one full-color app icon in Browse results, got {[r.get('package_icon') for r in inspected_rows]!r}"
                )

        _record_check(
            "r2_browse_full_color_app_icons",
            _check_r2_browse_full_color_icons,
            skip_pending=args.skip_pending,
            pending_list=pending,
            passed_list=passed,
        )

        # Narrow Browse check + button sanity + capture
        win_browse_narrow = session.resize_window(340)
        if win_browse_narrow["width"] > 360:
            raise AssertionError(
                f"Expected narrow Browse width <=360, got {win_browse_narrow['width']}"
            )
        audit_browse_narrow = session.audit_layout(checks=["outside_parent", "overlapping_siblings"])
        real_browse_narrow = filter_real_layout_findings(audit_browse_narrow)
        if real_browse_narrow:
            raise AssertionError(f"Narrow Browse layout audit findings: {real_browse_narrow!r}")

        def _check_r1_narrow_browse_buttons() -> None:
            inst_btns = inspect_button_layouts_via_mcp(session, ("Install",))
            if "Install" in inst_btns:
                i_info = inst_btns["Install"]
                i_alloc = i_info["allocation"]
                if (
                    i_alloc.get("height", 999) > 44
                    or i_alloc.get("width", 0) < 45
                    or i_info["label"].get("wrap", False)
                ):
                    raise AssertionError(
                        f"Narrow 'Install' row-suffix button wrapped or clipped: {i_info!r}"
                    )

        _record_check(
            "r1_narrow_browse_buttons",
            _check_r1_narrow_browse_buttons,
            skip_pending=args.skip_pending,
            pending_list=pending,
            passed_list=passed,
        )

        browse_narrow_png = artifacts_dir / "narrow-browse.png"
        session.capture({"type_name": "AdwApplicationWindow"}, browse_narrow_png)
        _verify_png_file(browse_narrow_png)
        captures.append(str(browse_narrow_png))
        passed.append("narrow_browse_reflow_and_capture")
        print("[PASS] narrow_browse_reflow_and_capture")

        # 6b. R2 online CLI/headless package generic symbolic icon check (cargo-binstall ripgrep)
        if not args.offline:
            session.resize_window(1280)

            def _check_r2_browse_cli_generic_symbolic_icon() -> None:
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
                session.interact(
                    {
                        "target": {"type_name": "GtkSearchEntry", "state": {"visible": True}},
                        "operation": "fill",
                        "text": "ripgrep",
                    }
                )
                session.interact(
                    {
                        "target": {"type_name": "GtkSearchEntry", "state": {"visible": True}},
                        "operation": "activate",
                    }
                )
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
                    raise AssertionError(
                        f"Expected cargo-binstall ripgrep row for CLI symbolic icon check: {wf_cli!r}"
                    )
                cli_row = inspect_package_row_via_mcp(session, "cargo-binstall", "ripgrep")
                ic = cli_row.get("package_icon", {})
                stype = ic.get("storage-type")
                iname = str(ic.get("icon-name") or "")
                if stype != "icon-name" or not iname.endswith("-symbolic"):
                    raise AssertionError(
                        f"Expected generic *-symbolic icon for CLI cargo-binstall ripgrep, got {ic!r}"
                    )

            _record_check(
                "r2_browse_cli_generic_symbolic_icon",
                _check_r2_browse_cli_generic_symbolic_icon,
                skip_pending=args.skip_pending,
                pending_list=pending,
                passed_list=passed,
            )

        # 7. Optional theme preset check (second short launch with cobalt preset)
        if args.preset_check:
            with tempfile.TemporaryDirectory(prefix="rpmx-preset-") as td:
                cfg_p = Path(td) / "config.toml"
                cfg_p.write_text('[ui]\ntheme = "cobalt"\n[behavior]\noffline = true\n', encoding="utf-8")
                with GtkMcpSession(
                    args=["--offline", "--tab", "dashboard"],
                    bin_path=Path(args.rpmx_gui_bin) if args.rpmx_gui_bin else None,
                    extra_env={"RPMX_CONFIG": str(cfg_p)},
                    startup_timeout=15.0,
                ) as preset_mcp:
                    pstyle = preset_mcp.inspect_style({"type_name": "AdwApplicationWindow"})
                    if "rpmx-custom-accent" not in pstyle.get("css_classes", []):
                        raise AssertionError(
                            f"Expected .rpmx-custom-accent in cobalt preset, got {pstyle!r}"
                        )
                passed.append("r3_optional_preset_still_applies")
                print("[PASS] r3_optional_preset_still_applies")

    finally:
        session.close()
        if isolated_cfg_tmpdir is not None:
            isolated_cfg_tmpdir.cleanup()

    return {
        "passed": passed,
        "pending": pending,
        "captures": captures,
    }


def main() -> int:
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
