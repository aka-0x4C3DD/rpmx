"""Tier 1 Feature Coverage for F1–F6 (GUI Polish, Icons, System Theme & Dynamic README/SVGs)."""

from __future__ import annotations

import json
import os
import shutil
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path

from tests.e2e.harness import (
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
                accent_hex="#2ec27e",
                bg_hex="#101815",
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
        """Verify branding SVGs include animations and prefers-reduced-motion handling."""
        for name in ("banner.svg", "architecture.svg", "icon.svg", "source-pipeline.svg"):
            svg_path = PROJECT_ROOT / "assets" / name
            self.assertTrue(svg_path.is_file(), f"Missing {svg_path}")
            txt = svg_path.read_text(encoding="utf-8")
            root = ET.fromstring(txt)  # nosec B314
            self.assertTrue(root.attrib.get("viewBox"))
            self.assertIn("prefers-reduced-motion", txt, f"{name} should respect reduced motion")
            has_anim = "@keyframes" in txt or "<animate" in txt
            self.assertTrue(has_anim, f"{name} must include CSS @keyframes or SMIL animation")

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


if __name__ == "__main__":
    unittest.main()
