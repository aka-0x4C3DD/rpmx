"""Tier 1 Feature Coverage for F1–F6 (GUI Polish, Icons, System Theme & Dynamic README/SVGs)."""

from __future__ import annotations

import json
import os
import re
import shutil
import tomllib
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path
from typing import Any

from tests.e2e.harness.harness import (
    PROJECT_ROOT,
    GtkMcpSession,
    IsolatedEnv,
    MockIconServer,
    assert_gui_verified_symbol_contract,
    assert_text_verified_badge,
    assert_verified_field,
    filter_real_layout_findings,
    find_hero_image_via_mcp,
    inspect_button_layouts_via_mcp,
    inspect_package_row_via_mcp,
    make_valid_png_bytes,
    skip_if_pending_impl,
    validate_readme_and_svgs,
    write_cached_icon,
    write_custom_gtk4_theme,
    write_desktop_entry,
)


def _write_gui_mock_cli(
    env: IsolatedEnv,
    *,
    distro_id: str = "fedora",
    distro_name: str = "Fedora Linux 42",
    distro_family: str = "fedora",
    distro_pm: str = "dnf5",
    distro_logo: str | None = "fedora-logo-icon",
    packages: list[dict] | None = None,
) -> Path:
    """Create a mock rpmx CLI emitting configurable distro and package NDJSON payloads."""
    distro_obj: dict = {
        "id": distro_id,
        "name": distro_name,
        "pretty_name": distro_name,
        "family": distro_family,
        "package_manager": distro_pm,
        "upgrade_mode": "dup" if distro_family == "opensuse" else "upgrade",
        "is_immutable": False,
        "supports_rollback": True,
    }
    if distro_logo is not None:
        distro_obj["logo"] = distro_logo

    pkg_list = packages if packages is not None else [
        {
            "name": "org.mozilla.firefox",
            "version": "132.0",
            "source": "flatpak",
            "installed": True,
            "summary": "Web Browser",
            "verified": True,
        },
        {
            "name": "unverified-copr",
            "version": "1.0",
            "source": "copr",
            "installed": True,
            "summary": "COPR community tool",
            "verified": False,
        },
        {
            "name": "unknown-cli-pkg",
            "version": "2.0",
            "source": "native",
            "installed": True,
            "summary": "Headless CLI package",
        },
    ]

    payload_file = env.root / "gui_mock_payload.json"
    payload_file.write_text(
        json.dumps({"distro": distro_obj, "packages": pkg_list}),
        encoding="utf-8",
    )

    script = f"""#!/usr/bin/env python3
import json, sys

with open({str(payload_file)!r}, "r", encoding="utf-8") as fh:
    data = json.load(fh)

argv = sys.argv[1:]
cmd = ""
for a in argv:
    if a in ("detect", "list", "search", "sources", "history", "info"):
        cmd = a
        break

def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\\n")

emit({{"event": "v1", "ts": "2026-12-05T12:00:00Z", "type": "start", "command": cmd or "unknown", "dry_run": False, "elevated": False}})
if cmd == "detect":
    emit({{"event": "v1", "ts": "2026-12-05T12:00:00Z", "type": "item", "kind": "distro", "data": data["distro"]}})
elif cmd in ("list", "search"):
    for p in data["packages"]:
        emit({{"event": "v1", "ts": "2026-12-05T12:00:00Z", "type": "item", "kind": "package", "data": p}})
emit({{"event": "v1", "ts": "2026-12-05T12:00:01Z", "type": "done", "ok": True, "exit_code": 0, "staged": False, "reboot_required": False}})
"""
    return env.make_mock_rpmx(script, name="mock-rpmx-gui-cli")


def _trigger_browse_search(mcp: GtkMcpSession, query_text: str) -> None:
    """Wait for the Browse GtkSearchEntry, fill it with query_text, and activate search."""
    wf = mcp.wait_for(
        {
            "target": {"type_name": "GtkSearchEntry", "state": {"visible": True}},
            "condition": "exists",
            "timeout_ms": 8000,
        }
    )
    if not wf.get("satisfied", True):
        raise AssertionError(f"Browse GtkSearchEntry not visible: {wf!r}")
    mcp.interact(
        {
            "target": {"type_name": "GtkSearchEntry", "state": {"visible": True}},
            "operation": "fill",
            "text": query_text,
        }
    )
    mcp.interact(
        {
            "target": {"type_name": "GtkSearchEntry", "state": {"visible": True}},
            "operation": "activate",
        }
    )


class TestTier1Feature1VerifiedSymbol(unittest.TestCase):
    """F1: Compact verified symbol beside package name in GUI + CLI [verified] preservation."""

    def test_f1_cli_text_search_keeps_verified_bracket_tag(self) -> None:
        """Verify CLI text search retains [verified] only for verified official packages."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native", "copr"]\n')
            env.install_standard_mocks(
                ["dnf5", "curl"],
                {
                    "dnf5": {
                        "search_rows": [
                            {"name": "ripgrep", "summary": "Fast search", "repoid": "fedora"}
                        ]
                    },
                    "curl": {
                        "routes": {
                            "project/search": {
                                "items": [{"full_name": "atim/ripgrep-copr", "description": "COPR"}]
                            }
                        }
                    },
                },
            )
            res = env.run_rpmx(["--output", "text", "search", "ripgrep"], extra_env={"RPMX_OSTREE_BOOTED": "0"})
            self.assertEqual(res.returncode, 0)
            assert_text_verified_badge(res.stdout, "ripgrep", True)
            assert_text_verified_badge(res.stdout, "atim/ripgrep-copr", False)

    def test_f1_cli_json_search_preserves_verified_boolean(self) -> None:
        """Verify CLI JSON search emits boolean verified values and omits key offline."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native", "copr"]\n[behavior]\noffline = false\n')
            env.install_standard_mocks(
                ["dnf5", "curl"],
                {
                    "dnf5": {
                        "search_rows": [
                            {"name": "ripgrep", "summary": "Official RPM", "repoid": "fedora"}
                        ],
                        "offline_repoquery_exit": 1,
                    },
                    "curl": {
                        "routes": {
                            "project/search": {
                                "items": [{"full_name": "atim/ripgrep-copr", "description": "COPR"}]
                            }
                        }
                    },
                },
            )
            res = env.run_rpmx(["--output", "json", "search", "ripgrep"], extra_env={"RPMX_OSTREE_BOOTED": "0"})
            self.assertEqual(res.returncode, 0)
            by_name = {p["name"]: p for p in res.item_data("package")}
            assert_verified_field(by_name["ripgrep"], True)
            assert_verified_field(by_name["atim/ripgrep-copr"], False)

            env.write_config('[sources]\nenabled = ["native"]\n[behavior]\noffline = true\n')
            res_off = env.run_rpmx(["--output", "json", "search", "ripgrep"], extra_env={"RPMX_OSTREE_BOOTED": "0"})
            self.assertEqual(res_off.returncode, 0)
            assert_verified_field(res_off.item_data("package")[0], None)

    @skip_if_pending_impl("M1", "Compact verified symbol in rpmx-gui pending M1")
    def test_f1_gui_desktop_shows_compact_verified_symbol_without_pill(self) -> None:
        """Verify desktop Browse view renders a compact verified symbol without a pill."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "browse"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                _trigger_browse_search(mcp, "firefox")
                row = inspect_package_row_via_mcp(mcp, "flatpak", "org.mozilla.firefox")
                assert_gui_verified_symbol_contract(
                    row["row_texts"],
                    verified_widget=row["verified_widget"],
                    expect_verified=True,
                )

    @skip_if_pending_impl("M1", "Compact verified symbol without Verified • prefix pending M1")
    def test_f1_gui_compact_density_no_verified_bullet_prefix(self) -> None:
        """Verify compact density omits legacy 'Verified •' prefixes on verified rows."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            env.write_config('[ui]\ndensity = "compact"\ntheme = "system"\n[behavior]\noffline = true\n')
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "installed"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                row = inspect_package_row_via_mcp(mcp, "flatpak", "org.mozilla.firefox")
                assert_gui_verified_symbol_contract(
                    row["row_texts"],
                    verified_widget=row["verified_widget"],
                    expect_verified=True,
                )

    @skip_if_pending_impl("M1", "Unverified/unknown row verified symbol absence pending M1")
    def test_f1_gui_unverified_and_unknown_rows_omit_verified_symbol(self) -> None:
        """Verify unverified and unknown-status rows omit the verified symbol."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "installed"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                unv = inspect_package_row_via_mcp(mcp, "copr", "unverified-copr")
                unk = inspect_package_row_via_mcp(mcp, "native", "unknown-cli-pkg")
                assert_gui_verified_symbol_contract(
                    unv["row_texts"], verified_widget=unv["verified_widget"], expect_verified=False
                )
                assert_gui_verified_symbol_contract(
                    unk["row_texts"], verified_widget=unk["verified_widget"], expect_verified=False
                )


class TestTier1Feature2ButtonsAndCopy(unittest.TestCase):
    """F2: Single-line desktop buttons, narrow viewport reflow & Diagnostics & Feedback copy."""

    @skip_if_pending_impl("M1", "Single-line desktop buttons pending M1")
    def test_f2_dashboard_desktop_buttons_single_line_no_wrap(self) -> None:
        """Verify primary dashboard buttons remain single-line at 1280x800."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "dashboard"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                mcp.resize_window(1280, 800)
                btns = inspect_button_layouts_via_mcp(
                    mcp, ("System Upgrade", "Check Updates", "Browse Packages")
                )
                self.assertEqual(len(btns), 3)
                for label, info in btns.items():
                    h = info["allocation"].get("height", 999)
                    self.assertLessEqual(h, 44, f"Desktop button {label!r} wrapped/tall: {info!r}")
                    self.assertFalse(info["label"].get("wrap", False), f"Button {label!r} should not wrap at 1280px")

    @skip_if_pending_impl("M1", "Single-line desktop buttons on Updates & Sources pending M1")
    def test_f2_updates_and_sources_desktop_buttons_single_line(self) -> None:
        """Verify Sources tab action buttons remain single-line at 1280px width."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "sources"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                mcp.resize_window(1280)
                btns = inspect_button_layouts_via_mcp(mcp, ("Add Source", "Refresh"))
                self.assertTrue(btns)
                for label, info in btns.items():
                    self.assertLessEqual(info["allocation"].get("height", 999), 44, f"{label!r}: {info!r}")
                    self.assertFalse(info["label"].get("wrap", False))

    @skip_if_pending_impl("M1", "Diagnostics & Feedback copy cleanup pending M1")
    def test_f2_activity_diagnostics_feedback_exact_copy_no_ellipsis(self) -> None:
        """Verify Activity tab uses exact 'Diagnostics & Feedback' copy without ellipsis."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "activity"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                exact = mcp.query({"type_name": "GtkButton", "text": "Diagnostics & Feedback"})
                stale = mcp.query({"type_name": "GtkButton", "text": "Diagnostics & Feedback…"})
                self.assertEqual(len(exact.get("matches", [])), 1, f"Expected exact 'Diagnostics & Feedback': {exact!r}")
                self.assertEqual(len(stale.get("matches", [])), 0, f"Trailing ellipsis still present: {stale!r}")
                btns = inspect_button_layouts_via_mcp(mcp, ("Diagnostics & Feedback", "Refresh History"))
                for label, info in btns.items():
                    self.assertLessEqual(info["allocation"].get("height", 999), 44, f"{label!r}: {info!r}")

    @skip_if_pending_impl("M1", "Narrow viewport reflow pending M1")
    def test_f2_narrow_viewport_360_reflows_without_overflow(self) -> None:
        """Verify dashboard reflows cleanly at narrow viewport width <= 360px."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "dashboard"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                win = mcp.resize_window(340)
                self.assertLessEqual(win["width"], 360)
                audit = mcp.audit_layout(checks=["outside_parent", "overlapping_siblings"])
                self.assertEqual(filter_real_layout_findings(audit), [], f"Layout overflow at <=360px: {audit!r}")

    @skip_if_pending_impl("M1", "Desktop layout audit without ellipsized buttons pending M1")
    def test_f2_desktop_layout_audit_zero_ellipsized_or_clipped_buttons(self) -> None:
        """Verify desktop dashboard layout audit reports zero clipped or ellipsized widgets."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "dashboard"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                mcp.resize_window(1280)
                audit = mcp.audit_layout(
                    checks=["outside_parent", "overlapping_siblings", "ellipsized_label"]
                )
                self.assertEqual(filter_real_layout_findings(audit), [], f"Desktop audit findings: {audit!r}")


class TestTier1Feature3SystemThemeAdherence(unittest.TestCase):
    """F3: UiTheme::System default & strict host GTK4/Libadwaita theme/icon adherence."""

    @skip_if_pending_impl("M1", "UiTheme::System default pending M1")
    def test_f3_default_config_ui_theme_is_system(self) -> None:
        """Verify default ui.theme configuration resolves to system."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.remove_config()
            (env.config_path).write_text("", encoding="utf-8")
            res = env.run_rpmx(["--output", "json", "config", "get", "ui.theme"])
            self.assertEqual(res.returncode, 0)
            entries = res.item_data("config-entry")
            self.assertEqual(entries[0]["value"], "system")

    @skip_if_pending_impl("M1", "System icon theme preservation pending M1")
    def test_f3_system_mode_preserves_custom_icon_theme_without_addon_symbolic(self) -> None:
        """Verify system theme mode honors the host icon theme instead of forcing Adwaita."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            env.write_config('[ui]\ntheme = "system"\n[behavior]\noffline = true\n')
            write_custom_gtk4_theme(
                env,
                accent_hex="#e01b24",
                bg_hex="#141820",
                icon_theme_name="custom-e2e-theme",
                include_addon_symbolic=False,
            )
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "dashboard"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
                isolate_gsettings=True,
            ) as mcp:
                settings = mcp.inspect_settings()
                icon_theme = settings.get("gtk", {}).get("gtk-icon-theme-name")
                self.assertNotEqual(icon_theme, "Adwaita", f"Forced Adwaita icon theme: {settings!r}")
                if shutil.which("dbus-daemon"):
                    self.assertEqual(
                        icon_theme,
                        "custom-e2e-theme",
                        f"Expected isolated custom-e2e-theme from settings.ini, got {settings!r}",
                    )

    @skip_if_pending_impl("M1", "System mode css_classes & accent adherence pending M1")
    def test_f3_system_mode_omits_rpmx_custom_accent_class_and_honors_css(self) -> None:
        """Verify system theme mode omits rpmx-custom-accent on the main window."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            env.write_config('[ui]\ntheme = "system"\n[behavior]\noffline = true\n')
            write_custom_gtk4_theme(
                env,
                accent_hex="#e01b24",
                bg_hex="#141820",
                icon_theme_name="custom-e2e-theme",
            )
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "dashboard"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
                isolate_gsettings=True,
            ) as mcp:
                style = mcp.inspect_style({"type_name": "AdwApplicationWindow"})
                self.assertNotIn("rpmx-custom-accent", style.get("css_classes", []), style)

    @skip_if_pending_impl("M1", "Preferences theme preset list order pending M1")
    def test_f3_preferences_lists_system_first_and_retains_all_8_presets(self) -> None:
        """Verify Preferences theme picker lists System first across all 8 presets."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            env.write_config('[ui]\ntheme = "system"\n[behavior]\noffline = true\n')
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env,
                ["--offline", "--settings"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
            ) as mcp:
                theme_target = {"type_name": "AdwComboRow", "text": "Theme"}
                wf = mcp.wait_for({"target": theme_target, "condition": "exists"})
                self.assertTrue(wf.get("satisfied", True))
                selected = mcp.get_property(theme_target, "selected")
                self.assertEqual(selected, 0, "System preset should be selected first by default")
                model_info = mcp.call("inspect_model", {"target": theme_target})
                items = model_info.get("items", [])
                self.assertEqual(len(items), 8, f"Expected 8 theme presets, got {model_info!r}")
                self.assertTrue(
                    str(items[0].get("summary", "")).startswith("System"),
                    f"First theme preset should be System, got {items[0]!r}",
                )
                text_dump = json.dumps(model_info)
                for preset in ("System", "Distro", "Cobalt", "Sage", "Nord", "Catppuccin", "Sunset", "Graphite"):
                    self.assertIn(preset, text_dump, f"Missing preset {preset} in {text_dump}")

    @skip_if_pending_impl("M1", "Explicit preset vs System class toggle pending M1")
    def test_f3_explicit_preset_applies_custom_accent_then_system_clears_it(self) -> None:
        """Verify explicit presets apply rpmx-custom-accent and reverting to system removes it."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            env.write_config('[ui]\ntheme = "cobalt"\n[behavior]\noffline = true\n')
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "dashboard"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                style = mcp.inspect_style({"type_name": "AdwApplicationWindow"})
                self.assertIn("rpmx-custom-accent", style.get("css_classes", []))

            env.write_config('[ui]\ntheme = "system"\n[behavior]\noffline = true\n')
            with GtkMcpSession(
                env, ["--offline", "--tab", "dashboard"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                style = mcp.inspect_style({"type_name": "AdwApplicationWindow"})
                self.assertNotIn("rpmx-custom-accent", style.get("css_classes", []))


class TestTier1Feature4DashboardOsLogo(unittest.TestCase):
    """F4: Dashboard host OS logo priority (IconTheme -> bundled SVG -> generic)."""

    @skip_if_pending_impl("M2", "DistroInfo::logo field pending M2")
    def test_f4_detect_json_emits_logo_from_os_release(self) -> None:
        """Verify detect JSON includes the LOGO field read from os-release."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_os_release(
                'NAME="Fedora Linux"\nID=fedora\nVERSION_ID=42\nPRETTY_NAME="Fedora Linux 42"\nLOGO=fedora-logo-icon\n'
            )
            env.install_standard_mocks(["dnf5"])
            res = env.run_rpmx(["--output", "json", "detect"], extra_env={"RPMX_OSTREE_BOOTED": "0"})
            self.assertEqual(res.returncode, 0)
            distro = res.item_data("distro")[0]
            self.assertEqual(distro.get("logo"), "fedora-logo-icon")

    @skip_if_pending_impl("M2", "Dashboard host icon theme OS logo pending M2")
    def test_f4_dashboard_prefers_host_icon_theme_distro_logo(self) -> None:
        """Verify dashboard hero image prefers the host icon theme's distro logo."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            write_custom_gtk4_theme(
                env,
                accent_hex="#3584e4",
                bg_hex="#141820",
                icon_theme_name="custom-distro-logos",
                distro_logos=("distributor-logo-fedora", "fedora-logo-icon"),
            )
            cli = _write_gui_mock_cli(env, distro_id="fedora", distro_logo="fedora-logo-icon")
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "dashboard"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
                isolate_gsettings=True,
            ) as mcp:
                img = find_hero_image_via_mcp(mcp)
                self.assertNotEqual(img.get("icon-name"), "emblem-system-symbolic")
                self.assertIn(
                    img.get("icon-name"),
                    ("fedora-logo-icon", "distributor-logo-fedora"),
                    f"Expected host theme distro logo, got {img!r}",
                )

    @skip_if_pending_impl("M2", "Bundled Fedora SVG fallback pending M2")
    def test_f4_dashboard_falls_back_to_bundled_fedora_svg(self) -> None:
        """Verify dashboard falls back to bundled Fedora artwork when theme logo is missing."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            write_custom_gtk4_theme(
                env,
                accent_hex="#3584e4",
                bg_hex="#141820",
                icon_theme_name="empty-e2e-theme",
                distro_logos=(),
            )
            cli = _write_gui_mock_cli(env, distro_id="fedora", distro_logo="nonexistent-logo-xyz")
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "dashboard"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
                isolate_gsettings=True,
            ) as mcp:
                img = find_hero_image_via_mcp(mcp)
                self.assertNotEqual(img.get("icon-name"), "emblem-system-symbolic")
                self.assertIn(img.get("storage-type"), ("paintable", "file", "icon-name"))

    @skip_if_pending_impl("M2", "Bundled openSUSE SVG fallback pending M2")
    def test_f4_dashboard_falls_back_to_bundled_opensuse_svg(self) -> None:
        """Verify dashboard falls back to bundled openSUSE artwork when theme logo is missing."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            write_custom_gtk4_theme(
                env,
                accent_hex="#62a0ea",
                bg_hex="#1e1e24",
                icon_theme_name="empty-suse-theme",
                distro_logos=(),
            )
            cli = _write_gui_mock_cli(
                env,
                distro_id="opensuse-tumbleweed",
                distro_name="openSUSE Tumbleweed",
                distro_family="opensuse",
                distro_pm="zypper",
                distro_logo="nonexistent-suse-logo",
            )
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "dashboard"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
                isolate_gsettings=True,
            ) as mcp:
                img = find_hero_image_via_mcp(mcp)
                self.assertNotEqual(img.get("icon-name"), "emblem-system-symbolic")
                self.assertIn(img.get("storage-type"), ("paintable", "file", "icon-name"))

    @skip_if_pending_impl("M2", "Dashboard non-emblem-system generic fallback pending M2")
    def test_f4_dashboard_other_distro_or_generic_never_emblem_system(self) -> None:
        """Verify generic distros never fall back to emblem-system-symbolic on dashboard."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(
                env,
                distro_id="generic-linux",
                distro_name="Generic Linux",
                distro_family="fedora",
                distro_logo=None,
            )
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "dashboard"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
                isolate_gsettings=True,
            ) as mcp:
                img = find_hero_image_via_mcp(mcp)
                self.assertNotEqual(img.get("icon-name"), "emblem-system-symbolic")


class TestTier1Feature5FullColorAppIcons(unittest.TestCase):
    """F5: Full-color searched/listed app icons from AppStream, .desktop, theme, remote cache."""

    @skip_if_pending_impl("M2", "Full-color AppStream PNG search icon pending M2")
    def test_f5_appstream_cached_png_resolves_full_color_icon(self) -> None:
        """Verify cached AppStream PNG icons render as full-color paintable/file images."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            icons_dir = env.xdg_data / "flatpak" / "appstream" / "flathub" / "x86_64" / "active" / "icons" / "64x64"
            write_cached_icon(icons_dir, "org.example.PngApp.png", fmt="png")
            env.write_appstream_xml(
                "flathub",
                [
                    {
                        "id": "org.example.PngApp",
                        "name": "PNG App",
                        "summary": "Cached PNG icon",
                        "verified": True,
                        "icons": [{"type": "cached", "width": 64, "height": 64, "value": "org.example.PngApp.png"}],
                    }
                ],
            )
            cli = _write_gui_mock_cli(
                env,
                packages=[
                    {
                        "name": "org.example.PngApp",
                        "version": "1.0",
                        "source": "flatpak",
                        "installed": False,
                        "summary": "Cached PNG icon",
                        "verified": True,
                    }
                ],
            )
            with GtkMcpSession(
                env, ["--offline", "--tab", "browse"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                _trigger_browse_search(mcp, "pngapp")
                row = inspect_package_row_via_mcp(mcp, "flatpak", "org.example.PngApp")
                icon = row["package_icon"]
                self.assertIn(icon.get("storage-type"), ("paintable", "file"), icon)

    @skip_if_pending_impl("M2", "Full-color AppStream SVG & JXL icon resolution pending M2")
    def test_f5_appstream_cached_svg_and_jxl_resolve_full_color_icons(self) -> None:
        """Verify cached AppStream SVG and JXL icons resolve as full-color images."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            icons_dir = env.xdg_data / "flatpak" / "appstream" / "flathub" / "x86_64" / "active" / "icons" / "128x128"
            write_cached_icon(icons_dir, "org.example.SvgApp.svg", fmt="svg")
            write_cached_icon(icons_dir, "org.example.JxlApp.jxl", fmt="jxl")
            env.write_appstream_xml(
                "flathub",
                [
                    {
                        "id": "org.example.SvgApp",
                        "name": "SVG App",
                        "icons": [{"type": "cached", "width": 128, "height": 128, "value": "org.example.SvgApp.svg"}],
                    },
                    {
                        "id": "org.example.JxlApp",
                        "name": "JXL App",
                        "icons": [{"type": "cached", "width": 128, "height": 128, "value": "org.example.JxlApp.jxl"}],
                    },
                ],
            )
            cli = _write_gui_mock_cli(
                env,
                packages=[
                    {"name": "org.example.SvgApp", "version": "1.0", "source": "flatpak", "installed": True, "summary": "SVG"},
                    {"name": "org.example.JxlApp", "version": "1.0", "source": "flatpak", "installed": True, "summary": "JXL"},
                ],
            )
            with GtkMcpSession(
                env, ["--offline", "--tab", "installed"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                for pkg_id in ("org.example.SvgApp", "org.example.JxlApp"):
                    row = inspect_package_row_via_mcp(mcp, "flatpak", pkg_id)
                    self.assertIn(row["package_icon"].get("storage-type"), ("paintable", "file"), row)

    @skip_if_pending_impl("M2", ".desktop Icon= full-color resolution pending M2")
    def test_f5_desktop_entry_icon_resolves_full_color_over_symbolic(self) -> None:
        """Verify .desktop Icon= entries resolve full-color icons instead of symbolic ones."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            hicolor_apps = env.xdg_data / "icons" / "hicolor" / "scalable" / "apps"
            write_cached_icon(hicolor_apps, "my-color-app.svg", fmt="svg")
            write_desktop_entry(env, "org.example.DesktopApp", "Desktop App", "my-color-app")
            cli = _write_gui_mock_cli(
                env,
                packages=[
                    {
                        "name": "org.example.DesktopApp",
                        "version": "1.0",
                        "source": "native",
                        "installed": True,
                        "summary": "Desktop entry app",
                    }
                ],
            )
            with GtkMcpSession(
                env, ["--offline", "--tab", "installed"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                row = inspect_package_row_via_mcp(mcp, "native", "org.example.DesktopApp")
                icon = row["package_icon"]
                if icon.get("storage-type") == "icon-name":
                    self.assertFalse(
                        str(icon.get("icon-name", "")).endswith("-symbolic"),
                        f"Expected non-symbolic desktop icon, got {icon!r}",
                    )
                else:
                    self.assertIn(icon.get("storage-type"), ("paintable", "file"), icon)

    @skip_if_pending_impl("M2", "Remote HTTPS icon fetch & cache pending M2")
    def test_f5_remote_https_icon_downloads_and_caches_under_xdg_cache(self) -> None:
        """Verify remote HTTPS AppStream icons are fetched and cached under XDG_CACHE_HOME."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            png_bytes = make_valid_png_bytes(64, 64)
            with MockIconServer({"/remote-app.png": (png_bytes, "image/png")}) as srv:
                env.write_mock(
                    "curl",
                    f'out=""\nprev=""\nfor a in "$@"; do\n  if [ "$prev" = "-o" ] || [ "$prev" = "--output" ]; then out="$a"; fi\n  prev="$a"\ndone\nexec "{os.sys.executable}" -c "import urllib.request; data=urllib.request.urlopen(\'{srv.base_url}/remote-app.png\').read(); open(\'$out\', \'wb\').write(data)"\n',
                )
                env.write_appstream_xml(
                    "flathub",
                    [
                        {
                            "id": "org.example.RemoteApp",
                            "name": "Remote App",
                            "icons": [{"type": "remote", "value": "https://mock.local/remote-app.png"}],
                        }
                    ],
                )
                cli = _write_gui_mock_cli(
                    env,
                    packages=[
                        {
                            "name": "org.example.RemoteApp",
                            "version": "1.0",
                            "source": "flatpak",
                            "installed": True,
                            "summary": "Remote icon",
                        }
                    ],
                )
                with GtkMcpSession(
                    env,
                    ["--tab", "installed"],
                    extra_env={"RPMX_CLI_BIN": str(cli), "PATH": f"{env.mock_dir}:{os.environ.get('PATH', '')}"},
                ) as mcp:
                    # Wait briefly for background remote icon download & re-render
                    cache_dir = env.xdg_cache / "rpmx" / "icons"
                    for _ in range(30):
                        if cache_dir.is_dir() and any(cache_dir.iterdir()):
                            break
                        import time
                        time.sleep(0.2)
                    self.assertTrue(
                        cache_dir.is_dir() and any(cache_dir.iterdir()),
                        "Expected downloaded remote icon in $XDG_CACHE_HOME/rpmx/icons",
                    )
                    row = inspect_package_row_via_mcp(mcp, "flatpak", "org.example.RemoteApp")
                    self.assertIn(row["package_icon"].get("storage-type"), ("paintable", "file"), row)

    @skip_if_pending_impl("M2", "CLI headless package generic fallback pending M2")
    def test_f5_headless_cli_package_falls_back_to_generic_symbolic(self) -> None:
        """Verify headless CLI packages without metadata fall back to a symbolic icon."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(
                env,
                packages=[
                    {
                        "name": "ripgrep-headless-cli-999",
                        "version": "14.1.1",
                        "source": "native",
                        "installed": True,
                        "summary": "Headless CLI tool",
                    }
                ],
            )
            with GtkMcpSession(
                env, ["--offline", "--tab", "installed"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                row = inspect_package_row_via_mcp(mcp, "native", "ripgrep-headless-cli-999")
                icon = row["package_icon"]
                self.assertEqual(icon.get("storage-type"), "icon-name", icon)
                self.assertTrue(
                    str(icon.get("icon-name", "")).endswith("-symbolic"),
                    f"Expected symbolic generic fallback for headless CLI pkg, got {icon!r}",
                )


class TestTier1Feature6ReadmeAndDynamicSvgs(unittest.TestCase):
    """F6: Dynamic README overhaul, animated GitHub-safe SVGs & live CLI/config parity."""

    def test_f6_assets_svgs_valid_xml_xmllint_and_github_safe(self) -> None:
        """Verify repository SVG assets pass XML, xmllint, and GitHub safety checks."""
        validate_readme_and_svgs(PROJECT_ROOT, check_live_binaries=False)

    def test_f6_banner_and_architecture_svgs_have_animations_and_reduced_motion(self) -> None:
        """Verify documentation SVGs include animations and prefers-reduced-motion handling."""
        for name in ("docs/banner.svg", "docs/architecture.svg", "docs/source-pipeline.svg"):
            svg_path = PROJECT_ROOT / "assets" / name
            self.assertTrue(svg_path.is_file(), f"Missing {svg_path}")
            txt = svg_path.read_text(encoding="utf-8")
            root = ET.fromstring(txt)  # nosec B314
            self.assertTrue(root.attrib.get("viewBox"))
            self.assertIn("prefers-reduced-motion", txt, f"{name} should respect reduced motion")
            has_anim = "@keyframes" in txt or "<animate" in txt
            self.assertTrue(has_anim, f"{name} must include CSS @keyframes or SMIL animation")

    def test_f6_app_icon_svg_is_static_minimalist_vector(self) -> None:
        """Verify assets/app/icon.svg is a clean 128x128 static minimalist SVG without filters or gradients."""
        svg_path = PROJECT_ROOT / "assets" / "app" / "icon.svg"
        self.assertTrue(svg_path.is_file(), f"Missing {svg_path}")
        txt = svg_path.read_text(encoding="utf-8")
        root = ET.fromstring(txt)  # nosec B314
        self.assertEqual(root.attrib.get("viewBox"), "0 0 128 128")
        lower = txt.lower()
        for forbidden in (
            "<style",
            "@keyframes",
            "<animate",
            "<filter",
            "<lineargradient",
            "<radialgradient",
        ):
            self.assertNotIn(forbidden, lower, f"assets/app/icon.svg must not contain {forbidden}")

    def test_f6_readme_links_anchors_and_branding_valid(self) -> None:
        """Verify README links, anchors, and branding strings pass validation."""
        res = validate_readme_and_svgs(PROJECT_ROOT, check_live_binaries=False)
        self.assertGreaterEqual(res["checked_links"], 10)
        readme = (PROJECT_ROOT / "README.md").read_text(encoding="utf-8")
        self.assertIn("YAPA", readme)
        self.assertIn("rpmx", readme)
        self.assertIn("Diagnostics & Feedback", readme)

    def test_f6_readme_mermaid_diagrams_valid(self) -> None:
        """Verify README contains at least three valid Mermaid diagrams."""
        res = validate_readme_and_svgs(PROJECT_ROOT, check_live_binaries=False)
        self.assertGreaterEqual(res["mermaid_count"], 3)

    @skip_if_pending_impl("M1", "Live config ui.theme == 'system' parity pending M1")
    def test_f6_readme_matches_live_rpmx_config_cli_and_exit_codes(self) -> None:
        """Verify README config, CLI flags, and exit codes match live rpmx binaries."""
        res = validate_readme_and_svgs(PROJECT_ROOT, check_live_binaries=True)
        self.assertEqual(res["live_config"].get("ui.theme"), "system")


_DEFAULT_MOCK_SOURCES: tuple[dict[str, object], ...] = (
    {"id": "fedora", "name": "Fedora Linux", "enabled": True, "source": "native"},
    {
        "id": "flathub",
        "name": "Flathub",
        "enabled": True,
        "uri": "https://dl.flathub.org/repo/",
        "source": "flatpak",
    },
    {
        "id": "homebrew/core",
        "name": "homebrew/core",
        "enabled": True,
        "uri": "https://formulae.brew.sh",
        "source": "homebrew",
    },
    {"id": "copr-atim", "name": "atim/lazygit", "enabled": True, "source": "copr"},
    {"id": "obs-home", "name": "home:obs:demo", "enabled": True, "source": "obs"},
    {"id": "cargo-user", "name": "crates.io", "enabled": True, "source": "cargo-binstall"},
    {"id": "gh-user", "name": "GitHub Releases", "enabled": True, "source": "github-releases"},
    {"id": "appimage-user", "name": "AppImage Directory", "enabled": True, "source": "appimage"},
    {"id": "tarball-user", "name": "Local Tarballs", "enabled": True, "source": "tarball"},
    {"id": "custom-repo", "name": "Custom Mirror", "enabled": True, "source": "custom-mirror"},
)

_SOURCES_MOCK_CLI_TEMPLATE = """#!/usr/bin/env python3
import json
import sys

with open({payload_path!r}, "r", encoding="utf-8") as fh:
    data = json.load(fh)

argv = sys.argv[1:]
cmd = ""
for arg in argv:
    if arg in ("detect", "list", "search", "sources", "history", "info"):
        cmd = arg
        break


def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\\n")


emit({{"event": "v1", "ts": "2026-12-05T12:00:00Z", "type": "start", "command": cmd or "unknown", "dry_run": False, "elevated": False}})
if cmd == "detect":
    emit({{"event": "v1", "ts": "2026-12-05T12:00:00Z", "type": "item", "kind": "distro", "data": data["distro"]}})
elif cmd == "sources":
    for src in data["sources"]:
        emit({{"event": "v1", "ts": "2026-12-05T12:00:00Z", "type": "item", "kind": "source", "data": src}})
emit({{"event": "v1", "ts": "2026-12-05T12:00:01Z", "type": "done", "ok": True, "exit_code": 0, "staged": False, "reboot_required": False}})
"""


def _write_sources_mock_cli(
    env: IsolatedEnv,
    *,
    distro_id: str = "fedora",
    distro_family: str = "fedora",
    distro_pm: str = "dnf5",
    distro_logo: str | None = "fedora-logo-icon",
    sources: tuple[dict[str, object], ...] = _DEFAULT_MOCK_SOURCES,
) -> Path:
    """Create a mock `rpmx` CLI emitting `detect` and `sources` NDJSON payloads."""
    distro_obj: dict[str, object] = {
        "id": distro_id,
        "name": f"{distro_id.title()} Linux",
        "pretty_name": f"{distro_id.title()} Linux",
        "family": distro_family,
        "package_manager": distro_pm,
        "upgrade_mode": "dup" if distro_family == "opensuse" else "upgrade",
        "is_immutable": False,
        "supports_rollback": True,
    }
    if distro_logo is not None:
        distro_obj["logo"] = distro_logo
    payload_file = env.root / "gui_sources_mock_payload.json"
    payload_file.write_text(
        json.dumps({"distro": distro_obj, "sources": list(sources)}),
        encoding="utf-8",
    )
    script = _SOURCES_MOCK_CLI_TEMPLATE.format(payload_path=str(payload_file))
    return env.make_mock_rpmx(script, name="mock-rpmx-sources-cli")


def _wait_for_sources_screen_ready(
    testcase: unittest.TestCase, mcp: GtkMcpSession, expected_repo_label: str
) -> None:
    """Wait until Sources priority arrows and configured repository rows are visible."""
    wf_dn = mcp.wait_for(
        {
            "target": {"automation_id": "prio-dn:0", "state": {"visible": True}},
            "condition": "exists",
            "timeout_ms": 8000,
        }
    )
    testcase.assertTrue(wf_dn.get("satisfied", False), f"prio-dn:0 missing: {wf_dn!r}")
    wf_repo = mcp.wait_for(
        {
            "target": {"type_name": "GtkLabel", "text": expected_repo_label, "state": {"visible": True}},
            "condition": "exists",
            "timeout_ms": 8000,
        }
    )
    testcase.assertTrue(
        wf_repo.get("satisfied", False), f"Configured repo {expected_repo_label!r} missing: {wf_repo!r}"
    )
    mcp.settle(0.25)


def _find_preferences_group_ref(mcp: GtkMcpSession, title: str) -> str:
    """Return the widget ref of the `AdwPreferencesGroup` with exact `title`."""
    groups = mcp.query({"type_name": "AdwPreferencesGroup"}).get("matches", [])
    for group in groups:
        if mcp.get_property(group["ref"], "title") == title:
            return str(group["ref"])
    raise AssertionError(f"Missing AdwPreferencesGroup {title!r}: {groups!r}")


_MONO_SOURCE_SVG_NAMES: tuple[str, ...] = (
    "source-fedora.svg",
    "source-opensuse.svg",
    "source-native.svg",
    "source-flatpak.svg",
    "source-homebrew.svg",
    "source-copr.svg",
    "source-obs.svg",
    "source-cargo.svg",
    "source-github.svg",
    "source-appimage.svg",
    "source-tarball.svg",
    "source-generic.svg",
)

_FORBIDDEN_SVG_TAGS: frozenset[str] = frozenset(
    {"defs", "lineargradient", "radialgradient", "filter", "script"}
)

_PROVIDER_PILL_LABELS: frozenset[str] = frozenset(
    {"Native", "Flatpak", "Homebrew", "COPR", "OBS", "AppImage", "Tarball", "Cargo", "GitHub"}
)

_SVG_HEX_COLOR_RE = re.compile(
    r"#(?:[0-9a-fA-F]{8}|[0-9a-fA-F]{6}|[0-9a-fA-F]{4}|[0-9a-fA-F]{3})(?![0-9a-fA-F])"
)


def _collect_snapshot_widgets(
    root: dict[str, Any], widget_type: str | None = None
) -> list[dict[str, Any]]:
    """Collect all descendant snapshot nodes, optionally filtered by `widget_type`."""
    found: list[dict[str, Any]] = []
    stack: list[dict[str, Any]] = [root]
    while stack:
        cur = stack.pop()
        if widget_type is None or cur.get("type") == widget_type:
            found.append(cur)
        children = cur.get("children", [])
        if isinstance(children, list):
            stack.extend(reversed(children))
    return found


def _snapshot_css_classes(node: dict[str, Any]) -> list[str]:
    """Return the CSS class list from a snapshot node's `identity` dictionary."""
    ident = node.get("identity")
    if not isinstance(ident, dict):
        return []
    classes = ident.get("css_classes")
    return [str(c) for c in classes] if isinstance(classes, list) else []


def _has_css_class(node: dict[str, Any], css_class: str) -> bool:
    """Return True if snapshot `node` carries `css_class` in its identity."""
    return css_class in _snapshot_css_classes(node)


def _find_icon_frame_images(row_node: dict[str, Any]) -> list[dict[str, Any]]:
    """Return `GtkImage` snapshot nodes nested inside `.rpmx-icon-frame` under `row_node`."""
    frames: list[dict[str, Any]] = []
    stack: list[dict[str, Any]] = [row_node]
    while stack:
        cur = stack.pop()
        if _has_css_class(cur, "rpmx-icon-frame"):
            frames.append(cur)
        else:
            stack.extend(reversed(cur.get("children", [])))
    images: list[dict[str, Any]] = []
    for frame in frames:
        images.extend(_collect_snapshot_widgets(frame, "GtkImage"))
    return images


def _is_achromatic_hex(code: str) -> bool:
    """Return True if a `#rgb`/`#rrggbb` (optionally with alpha) hex literal has `r == g == b`."""
    digits = code.lstrip("#").lower()
    if len(digits) in (3, 4):
        return digits[0] == digits[1] == digits[2]
    if len(digits) in (6, 8):
        return digits[0:2] == digits[2:4] == digits[4:6]
    return False


def _assert_flat_mono_svg(testcase: unittest.TestCase, svg_path: Path) -> None:
    """Verify `svg_path` is transparent-canvas static `64x64` XML with zero gradients/filters/scripts and achromatic hexes."""
    testcase.assertTrue(svg_path.is_file(), f"Missing bundled source SVG: {svg_path}")
    txt = svg_path.read_text(encoding="utf-8")
    testcase.assertNotIn('rx="13"', txt, f"Nested background tile forbidden in symbolic {svg_path.name}")
    root = ET.fromstring(txt)  # nosec B314
    testcase.assertTrue(
        root.tag.lower().endswith("svg"), f"Non-SVG root in {svg_path.name}: {root.tag!r}"
    )
    testcase.assertEqual(
        (root.attrib.get("viewBox") or "").strip(),
        "0 0 64 64",
        f"Expected viewBox='0 0 64 64' in {svg_path.name}",
    )
    testcase.assertNotIn("onload=", txt.lower(), f"Forbidden onload= in {svg_path.name}")
    for elem in root.iter():
        local_tag = elem.tag.rsplit("}", 1)[-1].lower()
        testcase.assertNotIn(local_tag, _FORBIDDEN_SVG_TAGS, f"Forbidden <{local_tag}> in {svg_path.name}")
        attr_names = {k.rsplit("}", 1)[-1].lower() for k in elem.attrib}
        testcase.assertNotIn("onload", attr_names, f"Forbidden onload attr in {svg_path.name}")
    colors = _SVG_HEX_COLOR_RE.findall(txt)
    testcase.assertTrue(bool(colors), f"Expected hex color literals in {svg_path.name}")
    non_achromatic = [c for c in colors if not _is_achromatic_hex(c)]
    testcase.assertEqual(
        non_achromatic, [], f"Non-achromatic colors {non_achromatic!r} in {svg_path.name}"
    )


def _assert_non_blank_source_logo(
    testcase: unittest.TestCase, row_label: str, props: dict[str, Any]
) -> None:
    """Assert a Sources `GtkImage` renders a bundled non-null `paintable` logo."""
    testcase.assertEqual(
        props.get("storage-type"),
        "paintable",
        f"Expected bundled paintable logo on {row_label!r}, got {props!r}",
    )
    testcase.assertIsNotNone(
        props.get("paintable"), f"Blank paintable logo on {row_label!r}: {props!r}"
    )


def _query_icon_frame_refs(testcase: unittest.TestCase, mcp: GtkMcpSession) -> set[str]:
    """Query all visible, mapped `GtkImage` refs inside `.rpmx-icon-frame`."""
    res = mcp.query(
        {
            "type_name": "GtkImage",
            "ancestor": {"css_class": "rpmx-icon-frame"},
            "state": {"visible": True, "mapped": True},
        }
    )
    testcase.assertFalse(res.get("truncated", False), f"Query truncated: {res!r}")
    return {str(m["ref"]) for m in res.get("matches", [])}


def _snapshot_preferences_group(
    testcase: unittest.TestCase, mcp: GtkMcpSession, group_title: str
) -> dict[str, Any]:
    """Capture and validate a full JSON snapshot root for `group_title`."""
    group_ref = _find_preferences_group_ref(mcp, group_title)
    snap = mcp.call(
        "snapshot",
        {"target": group_ref, "view": "full", "format": "json", "max_depth": 25, "max_nodes": 800},
    )
    testcase.assertFalse(snap.get("truncated", False), f"Snapshot truncated for {group_title!r}")
    testcase.assertTrue(snap.get("complete", True), f"Snapshot incomplete for {group_title!r}")
    roots = snap.get("roots") or []
    testcase.assertTrue(bool(roots), f"Missing snapshot root for {group_title!r}: {snap!r}")
    return roots[0]


def _verify_group_row_logos(
    testcase: unittest.TestCase,
    mcp: GtkMcpSession,
    group_title: str,
    expected_rows: int,
    queried_refs: set[str],
) -> list[tuple[str, dict[str, Any]]]:
    """Verify every `AdwActionRow` in `group_title` renders a >=16px paintable `.rpmx-icon-frame` logo."""
    group_root = _snapshot_preferences_group(testcase, mcp, group_title)
    rows = _collect_snapshot_widgets(group_root, "AdwActionRow")
    testcase.assertEqual(len(rows), expected_rows, f"Unexpected row count in {group_title!r}")
    inspected: list[tuple[str, dict[str, Any]]] = []
    for row in rows:
        row_label = str(row.get("label") or row.get("ref"))
        imgs = _find_icon_frame_images(row)
        testcase.assertEqual(
            len(imgs), 1, f"Expected 1 .rpmx-icon-frame GtkImage on {group_title}/{row_label!r}"
        )
        img_ref = str(imgs[0]["ref"])
        testcase.assertIn(img_ref, queried_refs, f"Unmapped/invisible icon on {row_label!r}")
        alloc = mcp.inspect_layout(img_ref).get("allocation", {})
        testcase.assertGreaterEqual(alloc.get("width", 0), 16, f"Small logo width on {row_label!r}: {alloc!r}")
        testcase.assertGreaterEqual(alloc.get("height", 0), 16, f"Small logo height on {row_label!r}: {alloc!r}")
        props = mcp.get_property(img_ref, ["storage-type", "paintable", "icon-name", "file"])
        _assert_non_blank_source_logo(testcase, row_label, props)
        inspected.append((row_label, props))
    return inspected


def _find_rpmx_src_widgets(nodes: list[dict[str, Any]]) -> list[tuple[Any, list[str]]]:
    """Return `(ref, classes)` for every snapshot node carrying an `rpmx-src-*` CSS class."""
    found: list[tuple[Any, list[str]]] = []
    for node in nodes:
        matches = [c for c in _snapshot_css_classes(node) if c.startswith("rpmx-src-")]
        if matches:
            found.append((node.get("ref"), matches))
    return found


def _read_snapshot_label(mcp: GtkMcpSession, node: dict[str, Any]) -> str:
    """Return stripped label text from a `GtkLabel` or `GtkButton` snapshot node."""
    raw = str(node.get("label") or node.get("text") or "").strip()
    if raw:
        return raw
    ref = node.get("ref")
    if ref and node.get("type") in ("GtkLabel", "GtkButton"):
        return str(mcp.get_property(str(ref), "label") or "").strip()
    return ""


_EXPECTED_CFG_PROVIDERS: dict[str, tuple[str, bool]] = {
    "Fedora Linux": ("Native", True),
    "Flathub": ("Flatpak", True),
    "homebrew/core": ("Homebrew", False),
    "atim/lazygit": ("COPR", True),
    "home:obs:demo": ("OBS", True),
    "crates.io": ("Cargo", False),
    "GitHub Releases": ("GitHub", False),
    "AppImage Directory": ("AppImage", False),
    "Local Tarballs": ("Tarball", False),
    "Custom Mirror": ("Source", False),
}


def _assert_configured_rows_provider_a11y(
    testcase: unittest.TestCase, mcp: GtkMcpSession, group_root: dict[str, Any]
) -> None:
    """Verify configured provider rows expose icon tooltips and live AT-SPI button descriptions."""
    provider_rows = [
        row
        for row in _collect_snapshot_widgets(group_root, "AdwActionRow")
        if _find_icon_frame_images(row)
    ]
    testcase.assertEqual(len(provider_rows), len(_EXPECTED_CFG_PROVIDERS))
    for row in provider_rows:
        title = str(row.get("label") or "").strip()
        testcase.assertIn(title, _EXPECTED_CFG_PROVIDERS, f"Unexpected configured row {title!r}")
        label, has_toggle_btns = _EXPECTED_CFG_PROVIDERS[title]
        imgs = _find_icon_frame_images(row)
        testcase.assertEqual(mcp.get_property(str(imgs[0]["ref"]), "tooltip-text"), label)
        if has_toggle_btns:
            btns = _collect_snapshot_widgets(row, "GtkButton")
            testcase.assertTrue(bool(btns), f"Expected action buttons on {title!r}")
            fields = mcp.inspect_accessible(str(btns[0]["ref"]), allow_atspi=True).get("fields", {})
            desc = str((fields.get("description") or {}).get("value") or "").strip()
            testcase.assertEqual(desc, f"Provider: {label}", f"Button a11y mismatch on {title!r}")


def _assert_configured_repos_no_provider_pills(
    testcase: unittest.TestCase, mcp: GtkMcpSession, expected_rows: int
) -> None:
    """Verify `Configured Repositories` omits provider pills while keeping status pills and buttons."""
    group_root = _snapshot_preferences_group(testcase, mcp, "Configured Repositories")
    _assert_configured_rows_provider_a11y(testcase, mcp, group_root)
    nodes = _collect_snapshot_widgets(group_root)
    bad_src = _find_rpmx_src_widgets(nodes)
    testcase.assertEqual(
        bad_src, [], f"Redundant rpmx-src-* classes in Configured Repositories: {bad_src!r}"
    )
    pill_nodes = [
        n for n in nodes if _has_css_class(n, "rpmx-pill-tag") or _has_css_class(n, "rpmx-pill")
    ]
    pill_labels = [_read_snapshot_label(mcp, n) for n in pill_nodes]
    for lbl in pill_labels:
        testcase.assertNotIn(
            lbl, _PROVIDER_PILL_LABELS, f"Redundant provider pill {lbl!r} in Configured Repositories"
        )
        testcase.assertIn(
            lbl, ("Enabled", "Disabled"), f"Unexpected pill tag {lbl!r} in Configured Repositories"
        )
    testcase.assertEqual(
        len(pill_labels), expected_rows, f"Expected 1 status pill per row, got {pill_labels!r}"
    )
    btn_labels = {
        _read_snapshot_label(mcp, b) for b in _collect_snapshot_widgets(group_root, "GtkButton")
    }
    testcase.assertIn("Remove", btn_labels, f"Missing Remove action button: {btn_labels!r}")
    testcase.assertTrue(
        bool({"Enable", "Disable"} & btn_labels),
        f"Missing Enable/Disable action buttons: {btn_labels!r}",
    )


def _assert_zero_rank_pills(testcase: unittest.TestCase, mcp: GtkMcpSession) -> None:
    """Assert zero `.rpmx-rank-pill` widgets exist on the active screen."""
    pills = mcp.query({"css_class": "rpmx-rank-pill"})
    testcase.assertEqual(
        pills.get("matches", []),
        [],
        f"Numeric .rpmx-rank-pill widgets must be absent: {pills!r}",
    )


def _dismiss_toast_if_present(mcp: GtkMcpSession) -> None:
    """Dismiss any active `AdwToastWidget` and wait until it is absent."""
    toast_btns = mcp.query(
        {
            "type_name": "GtkButton",
            "ancestor": {"type_name": "AdwToastWidget"},
            "state": {"visible": True},
        }
    ).get("matches", [])
    if toast_btns:
        mcp.interact({"target": toast_btns[-1]["ref"], "operation": "activate"})
    mcp.wait_for({"target": {"type_name": "AdwToastWidget"}, "condition": "absent", "timeout_ms": 7000})


def _assert_sources_layout_clean(testcase: unittest.TestCase, mcp: GtkMcpSession) -> None:
    """Assert zero real overlap, clipping/ellipsization, or outside-parent layout issues."""
    audit = mcp.audit_layout(
        checks=["outside_parent", "overlapping_siblings", "ellipsized_label"]
    )
    testcase.assertEqual(
        filter_real_layout_findings(audit), [], f"Sources layout audit findings: {audit!r}"
    )


def _verify_priority_reorder(
    testcase: unittest.TestCase, mcp: GtkMcpSession, env: IsolatedEnv
) -> None:
    """Click `prio-dn:0` and verify UI order, tooltip, logos, and `config.toml` update cleanly."""
    mcp.interact({"target": {"automation_id": "prio-dn:0"}, "operation": "activate"})
    wf = mcp.wait_for(
        {
            "target": {"automation_id": "prio-dn:0"},
            "condition": "property",
            "name": "tooltip-text",
            "equals": "Move Flatpak down",
            "timeout_ms": 5000,
        }
    )
    testcase.assertTrue(wf.get("satisfied", False), f"prio-dn:0 did not reorder: {wf!r}")
    testcase.assertEqual(
        mcp.get_property({"automation_id": "prio-dn:1"}, "tooltip-text"),
        "Move Native down",
    )
    _assert_zero_rank_pills(testcase, mcp)
    refs_after = _query_icon_frame_refs(testcase, mcp)
    prio_after = _verify_group_row_logos(testcase, mcp, "Source Priority Order", 9, refs_after)
    testcase.assertEqual([lbl for lbl, _ in prio_after[:2]], ["Flatpak", "Native"])
    cfg_data = tomllib.loads(env.config_path.read_text(encoding="utf-8"))
    testcase.assertEqual(cfg_data["sources"]["priority"][:2], ["flatpak", "native"])
    _dismiss_toast_if_present(mcp)
    _assert_sources_layout_clean(testcase, mcp)


class TestTier1SourcesProviderLogos(unittest.TestCase):
    """Sources tab geometric symbolic provider SVGs, Homebrew E2E, zero rank/provider pills, and layout audit."""

    def test_bundled_source_svgs_are_flat_monochrome_black_grey_white(self) -> None:
        """Verify all 12 source SVGs are transparent-canvas 64x64 achromatic symbolics while distro logos stay colorful."""
        assets_dir = PROJECT_ROOT / "assets"
        self.assertEqual(len(_MONO_SOURCE_SVG_NAMES), 12)
        for name in _MONO_SOURCE_SVG_NAMES:
            _assert_flat_mono_svg(self, assets_dir / "icons" / "sources" / name)
        for distro_name in ("distro-fedora.svg", "distro-opensuse.svg"):
            distro_path = assets_dir / "icons" / "distro" / distro_name
            self.assertTrue(distro_path.is_file(), f"Missing distro SVG: {distro_path}")
            txt = distro_path.read_text(encoding="utf-8")
            ET.fromstring(txt)  # nosec B314
            colors = _SVG_HEX_COLOR_RE.findall(txt)
            self.assertTrue(
                any(not _is_achromatic_hex(c) for c in colors),
                f"{distro_name} should remain a full-color OS logo, got {colors!r}",
            )

    def test_sources_tab_renders_provider_logos_without_rank_pills_and_reorders(self) -> None:
        """Verify Sources rows render paintable logos, zero rank/provider pills, and reorder cleanly."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_sources_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "sources"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                mcp.resize_window(1280, 800)
                _wait_for_sources_screen_ready(self, mcp, "Custom Mirror")
                _assert_zero_rank_pills(self, mcp)
                refs = _query_icon_frame_refs(self, mcp)
                self.assertEqual(len(refs), 9 + len(_DEFAULT_MOCK_SOURCES), f"Unexpected icons: {refs!r}")
                prio_before = _verify_group_row_logos(self, mcp, "Source Priority Order", 9, refs)
                self.assertEqual([lbl for lbl, _ in prio_before[:2]], ["Native", "Flatpak"])
                cfg_rows = _verify_group_row_logos(
                    self, mcp, "Configured Repositories", len(_DEFAULT_MOCK_SOURCES), refs
                )
                self.assertIn("Custom Mirror", dict(cfg_rows))
                _assert_configured_repos_no_provider_pills(self, mcp, len(_DEFAULT_MOCK_SOURCES))
                _assert_sources_layout_clean(self, mcp)
                _verify_priority_reorder(self, mcp, env)

    def test_sources_tab_opensuse_fallback_renders_paintable_logos(self) -> None:
        """Verify openSUSE Sources screen renders bundled paintable logos with zero rank/provider pills."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv("opensuse-tumbleweed") as env:
            write_custom_gtk4_theme(
                env,
                accent_hex="#62a0ea",
                bg_hex="#1e1e24",
                icon_theme_name="empty-suse-theme",
                distro_logos=(),
            )
            cli = _write_sources_mock_cli(
                env,
                distro_id="opensuse-tumbleweed",
                distro_family="opensuse",
                distro_pm="zypper",
                distro_logo="nonexistent-suse-logo",
            )
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "sources"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
                isolate_gsettings=True,
            ) as mcp:
                mcp.resize_window(1280, 800)
                _wait_for_sources_screen_ready(self, mcp, "Custom Mirror")
                _assert_zero_rank_pills(self, mcp)
                refs = _query_icon_frame_refs(self, mcp)
                self.assertEqual(len(refs), 9 + len(_DEFAULT_MOCK_SOURCES), f"Unexpected icons: {refs!r}")
                _verify_group_row_logos(self, mcp, "Source Priority Order", 9, refs)
                _verify_group_row_logos(
                    self, mcp, "Configured Repositories", len(_DEFAULT_MOCK_SOURCES), refs
                )
                _assert_configured_repos_no_provider_pills(self, mcp, len(_DEFAULT_MOCK_SOURCES))
                _assert_sources_layout_clean(self, mcp)

    def test_homebrew_cli_works_across_fedora_and_opensuse_envs(self) -> None:
        """Verify unprivileged Linuxbrew `--from homebrew` works cleanly on Fedora Atomic and openSUSE."""
        for fixture in ("fedora-41-silverblue", "opensuse-tumbleweed"):
            with IsolatedEnv(fixture) as env:
                env.write_config('[sources]\nenabled = ["native", "homebrew"]\n')
                env.write_mock(
                    "brew",
                    'case "$1" in\n'
                    '  list) echo "bat 0.24.0" ;;\n'
                    '  tap) echo "oven-sh/bun" ;;\n'
                    '  install) echo "Installed $4" ;;\n'
                    '  *) exit 0 ;;\n'
                    "esac\n",
                )
                env.write_mock(
                    "curl",
                    'echo \'[{"name":"jq","versions":{"stable":"1.7.1"},"desc":"JSON CLI"}]\'\n',
                )
                extra = {"RPMX_HOMEBREW_API": "https://formulae.brew.sh/api"}
                s_res = env.run_rpmx(
                    ["--output", "json", "search", "--from", "homebrew", "jq"],
                    extra_env=extra,
                )
                self.assertEqual(s_res.returncode, 0, s_res.stderr)
                self.assertEqual(s_res.item_data("package")[0]["name"], "jq")
                p_res = env.run_rpmx(["--output", "json", "install", "--from", "homebrew", "jq"])
                self.assertEqual(p_res.returncode, 10)
                a_res = env.run_rpmx(["--output", "json", "--yes", "install", "--from", "homebrew", "jq"])
                self.assertEqual(a_res.returncode, 0, a_res.stderr)


if __name__ == "__main__":
    unittest.main()
