"""Tier 2 Boundary & Corner Cases for F1–F6 (GUI Polish, Icons, System Theme & Docs)."""

from __future__ import annotations

import os
import shutil
import time
import unittest
from pathlib import Path

from tests.e2e.harness.harness import (
    PROJECT_ROOT,
    GtkMcpSession,
    IsolatedEnv,
    MockIconServer,
    assert_gui_verified_symbol_contract,
    assert_text_verified_badge,
    filter_real_layout_findings,
    find_hero_image_via_mcp,
    inspect_button_layouts_via_mcp,
    inspect_package_row_via_mcp,
    make_valid_png_bytes,
    skip_if_pending_impl,
    validate_readme_and_svgs,
    write_cached_icon,
    write_custom_gtk4_theme,
)
from tests.e2e.suites.tier1_feature.test_tier1_gui_polish import _write_gui_mock_cli


def _copy_doc_repo(env: IsolatedEnv, dest: Path) -> Path:
    """Copy project docs, assets, and metadata into a temporary directory and validate baseline."""
    dest.mkdir(parents=True, exist_ok=True)
    shutil.copytree(PROJECT_ROOT / "assets", dest / "assets")
    shutil.copy2(PROJECT_ROOT / "README.md", dest / "README.md")
    for name in (
        "AGENTS.md",
        "GEMINI.md",
        "CONTRIBUTING.md",
        "SECURITY.md",
        "CHANGELOG.md",
        "THIRD_PARTY_NOTICES.md",
        "LICENSE-MIT",
        "LICENSE-APACHE",
        "Cargo.toml",
        "justfile",
        "Makefile",
    ):
        src = PROJECT_ROOT / name
        if src.exists():
            shutil.copy2(src, dest / name)
    for dname in (
        "crates",
        "docs",
        "scripts",
        "packaging",
        "screenshots",
        ".devcontainer",
        ".agents",
    ):
        src_d = PROJECT_ROOT / dname
        if src_d.exists():
            shutil.copytree(
                src_d,
                dest / dname,
                ignore=shutil.ignore_patterns("target", "__pycache__", "*.pyc"),
            )
    validate_readme_and_svgs(dest, check_live_binaries=False)
    return dest


class TestTier2GuiPolishBoundaries(unittest.TestCase):
    """Boundary tests for GUI polish, themes, OS logos, icons, and README/SVG validation."""

    # --- F1 boundaries (5) ---

    @skip_if_pending_impl("M1", "Markup escaping next to verified symbol pending M1")
    def test_b_f1_markup_special_chars_next_to_verified_symbol(self) -> None:
        """Verify XML-special characters in version and summary render safely beside verified symbol."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(
                env,
                packages=[
                    {
                        "name": "app-xml-test",
                        "version": "1.0 & <beta>",
                        "source": "flatpak",
                        "installed": True,
                        "summary": 'App & <Tool> "quoted" summary',
                        "verified": True,
                    }
                ],
            )
            with GtkMcpSession(
                env, ["--offline", "--tab", "installed"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                row = inspect_package_row_via_mcp(mcp, "flatpak", "app-xml-test")
                assert_gui_verified_symbol_contract(
                    row["row_texts"], verified_widget=row["verified_widget"], expect_verified=True
                )

    @skip_if_pending_impl("M1", "Mixed verified true/false/omitted rendering pending M1")
    def test_b_f1_verified_true_vs_false_vs_omitted_mixed_list(self) -> None:
        """Verify mixed installed rows render verified symbol only for verified=true."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "installed"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                ver = inspect_package_row_via_mcp(mcp, "flatpak", "org.mozilla.firefox")
                unv = inspect_package_row_via_mcp(mcp, "copr", "unverified-copr")
                unk = inspect_package_row_via_mcp(mcp, "native", "unknown-cli-pkg")
                assert_gui_verified_symbol_contract(
                    ver["row_texts"], verified_widget=ver["verified_widget"], expect_verified=True
                )
                assert_gui_verified_symbol_contract(
                    unv["row_texts"], verified_widget=unv["verified_widget"], expect_verified=False
                )
                assert_gui_verified_symbol_contract(
                    unk["row_texts"], verified_widget=unk["verified_widget"], expect_verified=False
                )

    @skip_if_pending_impl("M1", "Verified symbol tooltip & accessible metadata pending M1")
    def test_b_f1_verified_tooltip_and_a11y_description_nonempty_and_no_pill(self) -> None:
        """Verify verified symbol exposes nonempty tooltip and accessibility metadata without a pill."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "installed"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                row = inspect_package_row_via_mcp(mcp, "flatpak", "org.mozilla.firefox")
                vw = row["verified_widget"]
                self.assertIsNotNone(vw)
                self.assertTrue(vw["tooltip_text"].strip())
                self.assertTrue((vw["accessible_label"] or vw["accessible_description"]).strip())
                assert_gui_verified_symbol_contract(
                    row["row_texts"], verified_widget=vw, expect_verified=True
                )

    def test_b_f1_cli_text_verified_false_and_omitted_never_emit_bracket_tag(self) -> None:
        """Verify CLI text search omits [verified] when verification metadata is unavailable."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native", "copr"]\n[behavior]\noffline = true\n')
            env.install_standard_mocks(
                ["dnf5", "curl"],
                {
                    "dnf5": {
                        "search_rows": [{"name": "unknown-tool", "summary": "Offline", "repoid": "fedora"}],
                        "offline_repoquery_exit": 1,
                    },
                    "curl": {"fail_all": True},
                },
            )
            res = env.run_rpmx(["--output", "text", "search", "unknown-tool"], extra_env={"RPMX_OSTREE_BOOTED": "0"})
            self.assertEqual(res.returncode, 0)
            assert_text_verified_badge(res.stdout, "unknown-tool", False)

    @skip_if_pending_impl("M1", "Updates tab verified symbol contract pending M1")
    def test_b_f1_verified_badge_works_on_updates_tab_too(self) -> None:
        """Verify verified symbol renders accurately on the Updates tab."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "updates"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                ver = inspect_package_row_via_mcp(mcp, "flatpak", "org.mozilla.firefox")
                assert_gui_verified_symbol_contract(
                    ver["row_texts"], verified_widget=ver["verified_widget"], expect_verified=True
                )

    # --- F2 boundaries (5) ---

    @skip_if_pending_impl("M1", "320px narrow viewport reflow pending M1")
    def test_b_f2_width_320_reflow_zero_overflow(self) -> None:
        """Verify dashboard reflows at 320px width with no real layout overflows."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "dashboard"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                mcp.resize_window(320)
                audit = mcp.audit_layout(checks=["outside_parent", "overlapping_siblings"])
                self.assertEqual(filter_real_layout_findings(audit), [], audit)

    @skip_if_pending_impl("M1", "360px narrow viewport reflow pending M1")
    def test_b_f2_width_360_reflow_zero_overflow(self) -> None:
        """Verify dashboard reflows at 360px width with no real layout overflows."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "dashboard"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                win = mcp.resize_window(360)
                self.assertLessEqual(win["width"], 360)
                audit = mcp.audit_layout(checks=["outside_parent", "overlapping_siblings"])
                self.assertEqual(filter_real_layout_findings(audit), [], audit)

    @skip_if_pending_impl("M1", "719 vs 720 breakpoint reflow pending M1")
    def test_b_f2_width_719_collapsed_vs_720_desktop_breakpoint(self) -> None:
        """Verify layout remains clean across the 719px/720px responsive breakpoint."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "dashboard"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                for width in (719, 720):
                    mcp.resize_window(width)
                    audit = mcp.audit_layout(checks=["outside_parent", "overlapping_siblings"])
                    self.assertEqual(filter_real_layout_findings(audit), [], f"Width {width}px findings: {audit!r}")

    @skip_if_pending_impl("M1", "1280px single-line buttons & zero ellipsized labels pending M1")
    def test_b_f2_width_1280_desktop_buttons_single_line_no_ellipsized_labels(self) -> None:
        """Verify dashboard buttons stay single-line without ellipsized labels at 1280px."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "dashboard"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                mcp.resize_window(1280)
                btns = inspect_button_layouts_via_mcp(
                    mcp, ("System Upgrade", "Check Updates", "Browse Packages")
                )
                for label, info in btns.items():
                    self.assertLessEqual(info["allocation"].get("height", 999), 44, label)
                audit = mcp.audit_layout(checks=["ellipsized_label"])
                self.assertEqual(audit.get("findings", []), [], audit)

    @skip_if_pending_impl("M1", "Activity Diagnostics & Feedback boundary layout pending M1")
    def test_b_f2_activity_diagnostics_feedback_button_never_clips_at_360_or_1280(self) -> None:
        """Verify the Activity Diagnostics & Feedback button never clips at 360px or 1280px."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "activity"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                for w in (1280, 360):
                    mcp.resize_window(w)
                    exact = mcp.query({"type_name": "GtkButton", "text": "Diagnostics & Feedback"})
                    self.assertEqual(len(exact.get("matches", [])), 1)
                    audit = mcp.audit_layout(checks=["outside_parent", "overlapping_siblings"])
                    self.assertEqual(filter_real_layout_findings(audit), [], f"Width {w}: {audit!r}")

    # --- F3 boundaries (5) ---

    @skip_if_pending_impl("M1", "System + accent override & reset pending M1")
    def test_b_f3_system_plus_custom_accent_hex_adds_then_reset_removes_class(self) -> None:
        """Verify custom accent hex toggles rpmx-custom-accent on system theme and clears on reset."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            env.write_config('[ui]\ntheme = "system"\naccent_color = "#ff6600"\n[behavior]\noffline = true\n')
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "dashboard"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                style = mcp.inspect_style({"type_name": "AdwApplicationWindow"})
                self.assertIn("rpmx-custom-accent", style.get("css_classes", []))

            res = env.run_rpmx(["--output", "json", "config", "set", "ui.accent_color", ""])
            self.assertEqual(res.returncode, 0)
            with GtkMcpSession(
                env, ["--offline", "--tab", "dashboard"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                style2 = mcp.inspect_style({"type_name": "AdwApplicationWindow"})
                self.assertNotIn("rpmx-custom-accent", style2.get("css_classes", []))

    @skip_if_pending_impl("M1", "Preset to System revert boundary pending M1")
    def test_b_f3_switching_catppuccin_to_system_restores_host_theme(self) -> None:
        """Verify switching ui.theme from catppuccin back to system removes rpmx-custom-accent."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            env.write_config('[ui]\ntheme = "catppuccin"\n[behavior]\noffline = true\n')
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "dashboard"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                self.assertIn(
                    "rpmx-custom-accent",
                    mcp.inspect_style({"type_name": "AdwApplicationWindow"}).get("css_classes", []),
                )
            env.write_config('[ui]\ntheme = "system"\n[behavior]\noffline = true\n')
            with GtkMcpSession(
                env, ["--offline", "--tab", "dashboard"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                self.assertNotIn(
                    "rpmx-custom-accent",
                    mcp.inspect_style({"type_name": "AdwApplicationWindow"}).get("css_classes", []),
                )

    def test_b_f3_invalid_ui_theme_or_invalid_accent_color_rejected_exit_1(self) -> None:
        """Verify invalid ui.theme and ui.accent_color values are rejected by config set."""
        with IsolatedEnv("fedora-41-workstation") as env:
            bad_theme = env.run_rpmx(["--output", "json", "config", "set", "ui.theme", "invalid-preset"])
            self.assertNotEqual(bad_theme.returncode, 0)
            bad_hex = env.run_rpmx(["--output", "json", "config", "set", "ui.accent_color", "nothex"])
            self.assertNotEqual(bad_hex.returncode, 0)

    @skip_if_pending_impl("M1", "System mode light/dark icon theme preservation pending M1")
    def test_b_f3_system_mode_with_light_vs_dark_color_scheme_preserves_icon_theme(self) -> None:
        """Verify system mode preserves custom icon theme across light and dark color schemes."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            write_custom_gtk4_theme(
                env,
                accent_hex="#e01b24",
                bg_hex="#141820",
                icon_theme_name="custom-e2e-scheme-theme",
                include_addon_symbolic=False,
            )
            cli = _write_gui_mock_cli(env)
            for scheme in ("light", "dark"):
                env.write_config(f'[ui]\ntheme = "system"\ncolor_scheme = "{scheme}"\n[behavior]\noffline = true\n')
                with GtkMcpSession(
                    env,
                    ["--offline", "--tab", "dashboard"],
                    extra_env={"RPMX_CLI_BIN": str(cli)},
                    isolate_gsettings=True,
                ) as mcp:
                    icon_theme = mcp.inspect_settings().get("gtk", {}).get("gtk-icon-theme-name")
                    self.assertNotEqual(icon_theme, "Adwaita")
                    if shutil.which("dbus-daemon"):
                        self.assertEqual(icon_theme, "custom-e2e-scheme-theme")

    @skip_if_pending_impl("M1", "System mode + vivid surface omits custom accent pending M1")
    def test_b_f3_system_mode_omits_custom_accent_even_with_vivid_surface(self) -> None:
        """Verify system mode with vivid surface sets rpmx-vivid without rpmx-custom-accent."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            env.write_config('[ui]\ntheme = "system"\nsurface = "vivid"\n[behavior]\noffline = true\n')
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "dashboard"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                style = mcp.inspect_style({"type_name": "AdwApplicationWindow"})
                self.assertIn("rpmx-vivid", style.get("css_classes", []))
                self.assertNotIn("rpmx-custom-accent", style.get("css_classes", []))

    # --- F4 boundaries (5) ---

    @skip_if_pending_impl("M2", "Dashboard missing logo field backwards-compat pending M2")
    def test_b_f4_detect_json_without_logo_field_backwards_compatible(self) -> None:
        """Verify dashboard handles detect JSON without logo without showing emblem-system-symbolic."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(env, distro_logo=None)
            with GtkMcpSession(
                env, ["--offline", "--tab", "dashboard"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                img = find_hero_image_via_mcp(mcp)
                self.assertNotEqual(img.get("icon-name"), "emblem-system-symbolic")

    @skip_if_pending_impl("M2", "os-release LOGO= parsing variants pending M2")
    def test_b_f4_os_release_quoted_vs_unquoted_vs_missing_logo(self) -> None:
        """Verify os-release LOGO= parsing handles quoted, unquoted, and missing values."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            env.write_os_release('NAME="Fedora"\nID=fedora\nLOGO="fedora-logo-icon"\n')
            r1 = env.run_rpmx(["--output", "json", "detect"], extra_env={"RPMX_OSTREE_BOOTED": "0"})
            self.assertEqual(r1.item_data("distro")[0].get("logo"), "fedora-logo-icon")

            env.write_os_release('NAME="openSUSE Tumbleweed"\nID=opensuse-tumbleweed\nLOGO=opensuse-logo\n')
            r2 = env.run_rpmx(["--output", "json", "detect"], extra_env={"RPMX_OSTREE_BOOTED": "0"})
            self.assertEqual(r2.item_data("distro")[0].get("logo"), "opensuse-logo")

            env.write_os_release('NAME="Fedora"\nID=fedora\n')
            r3 = env.run_rpmx(["--output", "json", "detect"], extra_env={"RPMX_OSTREE_BOOTED": "0"})
            self.assertNotIn("logo", r3.item_data("distro")[0])

    @skip_if_pending_impl("M2", "Dashboard initial/error logo never emblem-system pending M2")
    def test_b_f4_detect_pending_or_error_state_never_shows_emblem_system(self) -> None:
        """Verify dashboard detect failure never falls back to emblem-system-symbolic."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            failing_cli = env.make_mock_rpmx(
                """#!/bin/sh
echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"start","command":"detect","dry_run":false,"elevated":false}'
echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"error","code":"detect_fail","message":"fail"}'
echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"done","ok":false,"exit_code":1,"staged":false,"reboot_required":false}'
exit 1
""",
                name="mock-fail-detect",
            )
            with GtkMcpSession(
                env, ["--offline", "--tab", "dashboard"], extra_env={"RPMX_CLI_BIN": str(failing_cli)}
            ) as mcp:
                img = find_hero_image_via_mcp(mcp)
                self.assertNotEqual(img.get("icon-name"), "emblem-system-symbolic")

    @skip_if_pending_impl("M2", "openSUSE MicroOS logo fallback pending M2")
    def test_b_f4_opensuse_leap_and_microos_logo_fallback(self) -> None:
        """Verify openSUSE MicroOS dashboard logo avoids emblem-system-symbolic fallback."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(
                env,
                distro_id="opensuse-microos",
                distro_name="openSUSE MicroOS",
                distro_family="opensuse",
                distro_pm="transactional-update",
                distro_logo=None,
            )
            with GtkMcpSession(
                env, ["--offline", "--tab", "dashboard"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                img = find_hero_image_via_mcp(mcp)
                self.assertNotEqual(img.get("icon-name"), "emblem-system-symbolic")

    @skip_if_pending_impl("M2", "Fedora Silverblue logo fallback pending M2")
    def test_b_f4_fedora_silverblue_logo_fallback(self) -> None:
        """Verify Fedora Silverblue dashboard logo avoids emblem-system-symbolic fallback."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_mock_cli(
                env,
                distro_id="fedora",
                distro_name="Fedora Linux 42 (Silverblue)",
                distro_family="fedora",
                distro_pm="rpm-ostree",
                distro_logo="fedora-logo-icon",
            )
            with GtkMcpSession(
                env, ["--offline", "--tab", "dashboard"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                img = find_hero_image_via_mcp(mcp)
                self.assertNotEqual(img.get("icon-name"), "emblem-system-symbolic")

    # --- F5 boundaries (5) ---

    @skip_if_pending_impl("M2", "Corrupt PNG/JXL graceful fallback pending M2")
    def test_b_f5_corrupt_png_and_corrupt_jxl_gracefully_fallback(self) -> None:
        """Verify corrupt PNG and JXL AppStream icons fall back gracefully without crashing."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            icons_64 = env.xdg_data / "flatpak" / "appstream" / "flathub" / "x86_64" / "active" / "icons" / "64x64"
            write_cached_icon(icons_64, "org.example.BadPng.png", fmt="corrupt")
            write_cached_icon(icons_64, "org.example.BadJxl.jxl", fmt="corrupt")
            env.write_appstream_xml(
                "flathub",
                [
                    {"id": "org.example.BadPng", "name": "BadPng", "icons": [{"type": "cached", "value": "org.example.BadPng.png"}]},
                    {"id": "org.example.BadJxl", "name": "BadJxl", "icons": [{"type": "cached", "value": "org.example.BadJxl.jxl"}]},
                ],
            )
            cli = _write_gui_mock_cli(
                env,
                packages=[
                    {"name": "org.example.BadPng", "version": "1.0", "source": "flatpak", "installed": True, "summary": "Bad PNG"},
                    {"name": "org.example.BadJxl", "version": "1.0", "source": "flatpak", "installed": True, "summary": "Bad JXL"},
                ],
            )
            with GtkMcpSession(
                env, ["--offline", "--tab", "installed"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                r1 = inspect_package_row_via_mcp(mcp, "flatpak", "org.example.BadPng")
                r2 = inspect_package_row_via_mcp(mcp, "flatpak", "org.example.BadJxl")
                self.assertTrue(r1["package_icon"])
                self.assertTrue(r2["package_icon"])

    @skip_if_pending_impl("M2", "128x128 fallback when 64x64 missing pending M2")
    def test_b_f5_missing_64x64_falls_back_to_128x128_or_48x48(self) -> None:
        """Verify icon lookup falls back to 128x128 when 64x64 cached icon is absent."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            icons_128 = env.xdg_data / "flatpak" / "appstream" / "flathub" / "x86_64" / "active" / "icons" / "128x128"
            write_cached_icon(icons_128, "org.example.HiRes.png", fmt="png")
            env.write_appstream_xml(
                "flathub",
                [
                    {
                        "id": "org.example.HiRes",
                        "name": "HiRes App",
                        "icons": [{"type": "cached", "width": 128, "height": 128, "value": "org.example.HiRes.png"}],
                    }
                ],
            )
            cli = _write_gui_mock_cli(
                env,
                packages=[{"name": "org.example.HiRes", "version": "1.0", "source": "flatpak", "installed": True, "summary": "HiRes"}],
            )
            with GtkMcpSession(
                env, ["--offline", "--tab", "installed"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                row = inspect_package_row_via_mcp(mcp, "flatpak", "org.example.HiRes")
                self.assertIn(row["package_icon"].get("storage-type"), ("paintable", "file"), row)

    def test_b_f5_offline_flag_and_downloads_icons_false_block_remote_fetch(self) -> None:
        """Verify --offline and downloads.icons=false prevent remote icon downloads."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            png_bytes = make_valid_png_bytes(64, 64)
            with MockIconServer({"/blocked.png": (png_bytes, "image/png")}) as srv:
                env.write_mock(
                    "curl",
                    f'echo "curl-invoked" >> "{env.root}/curl_called.log"\nexit 22\n',
                )
                env.write_appstream_xml(
                    "flathub",
                    [{"id": "org.example.Blocked", "name": "Blocked", "icons": [{"type": "remote", "value": "https://mock.local/blocked.png"}]}],
                )
                cli = _write_gui_mock_cli(
                    env,
                    packages=[{"name": "org.example.Blocked", "version": "1.0", "source": "flatpak", "installed": True, "summary": "Blocked"}],
                )
                # Case 1: --offline
                with GtkMcpSession(
                    env,
                    ["--offline", "--tab", "installed"],
                    extra_env={"RPMX_CLI_BIN": str(cli), "PATH": f"{env.mock_dir}:{os.environ.get('PATH', '')}"},
                ) as mcp:
                    inspect_package_row_via_mcp(mcp, "flatpak", "org.example.Blocked")
                # Case 2: downloads.icons = false
                env.write_config('[downloads]\nicons = false\n[behavior]\noffline = false\n')
                with GtkMcpSession(
                    env,
                    ["--tab", "installed"],
                    extra_env={"RPMX_CLI_BIN": str(cli), "PATH": f"{env.mock_dir}:{os.environ.get('PATH', '')}"},
                ) as mcp:
                    inspect_package_row_via_mcp(mcp, "flatpak", "org.example.Blocked")

                self.assertFalse((env.root / "curl_called.log").exists())
                self.assertEqual(srv.requests, [])

    def test_b_f5_http_non_https_remote_icon_rejected(self) -> None:
        """Verify plain HTTP remote AppStream icon URLs are rejected without calling curl."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            png_bytes = make_valid_png_bytes(64, 64)
            with MockIconServer({"/insecure.png": (png_bytes, "image/png")}) as srv:
                env.write_mock("curl", f'printf "%s\\n" "$*" >> "{env.root}/curl_http.log"\nexit 22\n')
                env.write_appstream_xml(
                    "flathub",
                    [{"id": "org.example.HttpOnly", "name": "HttpOnly", "icons": [{"type": "remote", "value": f"{srv.base_url}/insecure.png"}]}],
                )
                cli = _write_gui_mock_cli(
                    env,
                    packages=[{"name": "org.example.HttpOnly", "version": "1.0", "source": "flatpak", "installed": True, "summary": "HTTP"}],
                )
                with GtkMcpSession(
                    env,
                    ["--tab", "installed"],
                    extra_env={"RPMX_CLI_BIN": str(cli), "PATH": f"{env.mock_dir}:{os.environ.get('PATH', '')}"},
                ) as mcp:
                    inspect_package_row_via_mcp(mcp, "flatpak", "org.example.HttpOnly")
                    time.sleep(0.4)
                self.assertEqual(srv.requests, [])
                if (env.root / "curl_http.log").exists():
                    curl_calls = (env.root / "curl_http.log").read_text(encoding="utf-8")
                    self.assertNotIn("http://", curl_calls, f"Insecure http:// URL passed to curl: {curl_calls!r}")
                    self.assertNotIn("insecure.png", curl_calls, f"Insecure remote icon passed to curl: {curl_calls!r}")

    def test_b_f5_reset_cache_clears_downloaded_icon_cache(self) -> None:
        """Verify --reset-cache removes downloaded icons under XDG_CACHE_HOME/rpmx/icons."""
        with IsolatedEnv() as env:
            icon_cache = env.xdg_cache / "rpmx" / "icons"
            cached = write_cached_icon(icon_cache, "icon-1234abcd.png", fmt="png")
            self.assertTrue(cached.is_file())
            cli = _write_gui_mock_cli(env, packages=[])
            res = env.run_rpmx_gui(
                ["--reset-cache", "--check-updates", "--offline"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertFalse(cached.exists(), f"--reset-cache should remove {cached}")

    # --- F6 boundaries (5) ---

    def test_b_f6_validator_rejects_broken_relative_asset_link(self) -> None:
        """Verify README validator catches broken relative asset links."""
        with IsolatedEnv() as env:
            repo = _copy_doc_repo(env, env.root / "repo1")
            readme = repo / "README.md"
            readme.write_text(readme.read_text(encoding="utf-8") + "\n![Missing](assets/nonexistent.svg)\n", encoding="utf-8")
            with self.assertRaisesRegex(AssertionError, r"assets/nonexistent\.svg"):
                validate_readme_and_svgs(repo, check_live_binaries=False)

    def test_b_f6_validator_rejects_broken_heading_anchor(self) -> None:
        """Verify README validator catches broken markdown heading anchors."""
        with IsolatedEnv() as env:
            repo = _copy_doc_repo(env, env.root / "repo2")
            readme = repo / "README.md"
            readme.write_text(readme.read_text(encoding="utf-8") + "\n[Jump](#nonexistent-anchor)\n", encoding="utf-8")
            with self.assertRaisesRegex(AssertionError, r"#nonexistent-anchor"):
                validate_readme_and_svgs(repo, check_live_binaries=False)

    def test_b_f6_validator_rejects_script_and_malformed_svg(self) -> None:
        """Verify README validator rejects SVGs containing script tags or malformed XML."""
        with IsolatedEnv() as env:
            repo = _copy_doc_repo(env, env.root / "repo3")
            banner = repo / "assets" / "docs" / "banner.svg"
            banner.write_text(
                '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><script>alert(1)</script></svg>',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(AssertionError, r"<script>"):
                validate_readme_and_svgs(repo, check_live_binaries=False)

            banner.write_text("<svg viewBox='0 0 10 10'><g></svg>", encoding="utf-8")
            with self.assertRaisesRegex(AssertionError, r"Malformed SVG XML|xmllint failed"):
                validate_readme_and_svgs(repo, check_live_binaries=False)

    def test_b_f6_validator_rejects_unclosed_mermaid_fence_and_bad_diagram(self) -> None:
        """Verify README validator rejects unclosed Mermaid fences and invalid diagram headers."""
        with IsolatedEnv() as env:
            repo = _copy_doc_repo(env, env.root / "repo4")
            readme = repo / "README.md"
            orig = readme.read_text(encoding="utf-8")

            readme.write_text(orig + "\n```mermaid\nbogusDiagram\nA-->B\n```\n", encoding="utf-8")
            with self.assertRaisesRegex(AssertionError, r"unrecognized diagram header"):
                validate_readme_and_svgs(repo, check_live_binaries=False)

            readme.write_text(orig + "\n```mermaid\nflowchart TD\nA-->B\n", encoding="utf-8")
            with self.assertRaisesRegex(AssertionError, r"unclosed fenced code block"):
                validate_readme_and_svgs(repo, check_live_binaries=False)

    def test_b_f6_validator_rejects_wrong_ui_theme_default_in_readme(self) -> None:
        """Verify README validator rejects non-system default ui.theme in README TOML blocks."""
        with IsolatedEnv() as env:
            repo = _copy_doc_repo(env, env.root / "repo5")
            readme = repo / "README.md"
            txt = readme.read_text(encoding="utf-8").replace('theme = "system"', 'theme = "distro"')
            readme.write_text(txt, encoding="utf-8")
            with self.assertRaisesRegex(AssertionError, r"TOML \[ui\]\.theme"):
                validate_readme_and_svgs(repo, check_live_binaries=False)


if __name__ == "__main__":
    unittest.main()
