"""Tier 3 Pairwise Cross-Feature Combinations for F1–F6."""

from __future__ import annotations

import shutil
import unittest

from tests.e2e.harness.harness import (
    PROJECT_ROOT,
    GtkMcpSession,
    IsolatedEnv,
    assert_gui_verified_symbol_contract,
    filter_real_layout_findings,
    find_hero_image_via_mcp,
    inspect_button_layouts_via_mcp,
    inspect_package_row_via_mcp,
    skip_if_pending_impl,
    validate_readme_and_svgs,
    write_cached_icon,
    write_custom_gtk4_theme,
    write_desktop_entry,
)
from tests.e2e.suites.tier1_feature.test_tier1_gui_polish import _write_gui_mock_cli


class TestTier3GuiPolishPairwise(unittest.TestCase):
    @skip_if_pending_impl("M1", "F1xF2 narrow compact verified symbol + wrapped buttons pending M1")
    def test_p22_f1_x_f2_narrow_compact_verified_symbol_and_wrapped_buttons(self) -> None:
        """F1 × F2: Narrow <=360px viewport + Compact density + verified symbol + button reflow."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            env.write_config('[ui]\ndensity = "compact"\ntheme = "system"\n[behavior]\noffline = true\n')
            cli = _write_gui_mock_cli(env)
            with GtkMcpSession(
                env, ["--offline", "--tab", "installed"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                win = mcp.resize_window(340)
                self.assertLessEqual(win["width"], 360)
                ver = inspect_package_row_via_mcp(mcp, "flatpak", "org.mozilla.firefox")
                assert_gui_verified_symbol_contract(
                    ver["row_texts"], verified_widget=ver["verified_widget"], expect_verified=True
                )
                audit = mcp.audit_layout(checks=["outside_parent", "overlapping_siblings"])
                self.assertEqual(filter_real_layout_findings(audit), [], audit)

    @skip_if_pending_impl("M2", "F1xF5 verified AppStream PNG vs CLI & corrupt offline .desktop pending M1+M2")
    def test_p23_f1_x_f5_verified_appstream_png_vs_unverified_cli_and_corrupt_desktop(self) -> None:
        """F1 × F5: Verified AppStream PNG + unverified CLI + corrupt AppStream falling back to .desktop."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            icons_64 = env.xdg_data / "flatpak" / "appstream" / "flathub" / "x86_64" / "active" / "icons" / "64x64"
            write_cached_icon(icons_64, "org.mozilla.firefox.png", fmt="png")
            env.write_appstream_xml(
                "flathub",
                [
                    {
                        "id": "org.mozilla.firefox",
                        "name": "Firefox",
                        "verified": True,
                        "icons": [{"type": "cached", "width": 64, "height": 64, "value": "org.mozilla.firefox.png"}],
                    }
                ],
                gzipped=True,
            )
            env.write_appstream_xml("broken", [], gzipped=True, corrupt=True, filename="broken.xml.gz")
            hicolor_apps = env.xdg_data / "icons" / "hicolor" / "scalable" / "apps"
            write_cached_icon(hicolor_apps, "desktop-fallback-color.svg", fmt="svg")
            write_desktop_entry(env, "org.example.DesktopFallback", "Desktop Fallback", "desktop-fallback-color")

            cli = _write_gui_mock_cli(
                env,
                packages=[
                    {"name": "org.mozilla.firefox", "version": "132.0", "source": "flatpak", "installed": True, "summary": "Web", "verified": True},
                    {"name": "org.example.DesktopFallback", "version": "1.0", "source": "native", "installed": True, "summary": "Desktop", "verified": False},
                    {"name": "cli-only-tool", "version": "0.1", "source": "native", "installed": True, "summary": "CLI"},
                ],
            )
            with GtkMcpSession(
                env, ["--offline", "--tab", "installed"], extra_env={"RPMX_CLI_BIN": str(cli)}
            ) as mcp:
                ff = inspect_package_row_via_mcp(mcp, "flatpak", "org.mozilla.firefox")
                assert_gui_verified_symbol_contract(
                    ff["row_texts"], verified_widget=ff["verified_widget"], expect_verified=True
                )
                self.assertIn(ff["package_icon"].get("storage-type"), ("paintable", "file"), ff)

                dt = inspect_package_row_via_mcp(mcp, "native", "org.example.DesktopFallback")
                assert_gui_verified_symbol_contract(
                    dt["row_texts"], verified_widget=dt["verified_widget"], expect_verified=False
                )
                self.assertFalse(str(dt["package_icon"].get("icon-name") or "").endswith("-symbolic"), dt)

                cli_row = inspect_package_row_via_mcp(mcp, "native", "cli-only-tool")
                self.assertTrue(str(cli_row["package_icon"].get("icon-name") or "").endswith("-symbolic"), cli_row)

    @skip_if_pending_impl("M1", "F2xF3 System theme + desktop single-line + narrow reflow pending M1")
    def test_p24_f2_x_f3_system_custom_theme_desktop_single_line_and_narrow_reflow(self) -> None:
        """F2 × F3: System theme + custom GTK4 CSS/icon theme across 1280px desktop and 360px narrow."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            env.write_config('[ui]\ntheme = "system"\n[behavior]\noffline = true\n')
            write_custom_gtk4_theme(
                env,
                accent_hex="#e01b24",
                bg_hex="#141820",
                icon_theme_name="custom-p24-theme",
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
                self.assertNotEqual(icon_theme, "Adwaita")
                if shutil.which("dbus-daemon"):
                    self.assertEqual(icon_theme, "custom-p24-theme")
                style = mcp.inspect_style({"type_name": "AdwApplicationWindow"})
                self.assertNotIn("rpmx-custom-accent", style.get("css_classes", []))

                mcp.resize_window(1280)
                btns = inspect_button_layouts_via_mcp(
                    mcp, ("System Upgrade", "Check Updates", "Browse Packages")
                )
                for lbl, info in btns.items():
                    self.assertLessEqual(info["allocation"].get("height", 999), 44, lbl)

                mcp.resize_window(340)
                audit = mcp.audit_layout(checks=["outside_parent", "overlapping_siblings"])
                self.assertEqual(filter_real_layout_findings(audit), [], audit)

    @skip_if_pending_impl("M2", "F3xF4 System theme + custom host openSUSE logo pending M1+M2")
    def test_p25_f3_x_f4_system_theme_plus_custom_opensuse_distro_logo(self) -> None:
        """F3 × F4: UiTheme::System + custom GTK4 CSS + custom icon theme providing distributor-logo-opensuse."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            env.write_config('[ui]\ntheme = "system"\n[behavior]\noffline = true\n')
            write_custom_gtk4_theme(
                env,
                accent_hex="#2ec27e",
                bg_hex="#101815",
                icon_theme_name="custom-opensuse-theme",
                include_addon_symbolic=False,
                distro_logos=("distributor-logo-opensuse", "opensuse-logo"),
            )
            cli = _write_gui_mock_cli(
                env,
                distro_id="opensuse-tumbleweed",
                distro_name="openSUSE Tumbleweed",
                distro_family="opensuse",
                distro_pm="zypper",
                distro_logo="distributor-logo-opensuse",
            )
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "dashboard"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
                isolate_gsettings=True,
            ) as mcp:
                self.assertNotEqual(mcp.inspect_settings().get("gtk", {}).get("gtk-icon-theme-name"), "Adwaita")
                self.assertNotIn(
                    "rpmx-custom-accent",
                    mcp.inspect_style({"type_name": "AdwApplicationWindow"}).get("css_classes", []),
                )
                img = find_hero_image_via_mcp(mcp)
                self.assertNotEqual(img.get("icon-name"), "emblem-system-symbolic")
                self.assertIn(img.get("icon-name"), ("distributor-logo-opensuse", "opensuse-logo"))

    @skip_if_pending_impl("M2", "F3xF5 System theme + full-color app icons pending M1+M2")
    def test_p26_f3_x_f5_system_theme_preserves_full_color_app_icons(self) -> None:
        """F3 × F5: UiTheme::System without application-x-addon-symbolic preserves theme & full-color icons."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            env.write_config('[ui]\ntheme = "system"\n[behavior]\noffline = true\n')
            write_custom_gtk4_theme(
                env,
                accent_hex="#e01b24",
                bg_hex="#141820",
                icon_theme_name="custom-p26-theme",
                include_addon_symbolic=False,
            )
            icons_64 = env.xdg_data / "flatpak" / "appstream" / "flathub" / "x86_64" / "active" / "icons" / "64x64"
            write_cached_icon(icons_64, "org.example.ThemedApp.svg", fmt="svg")
            env.write_appstream_xml(
                "flathub",
                [{"id": "org.example.ThemedApp", "name": "Themed App", "icons": [{"type": "cached", "value": "org.example.ThemedApp.svg"}]}],
            )
            cli = _write_gui_mock_cli(
                env,
                packages=[{"name": "org.example.ThemedApp", "version": "1.0", "source": "flatpak", "installed": True, "summary": "Themed"}],
            )
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "installed"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
                isolate_gsettings=True,
            ) as mcp:
                self.assertNotEqual(mcp.inspect_settings().get("gtk", {}).get("gtk-icon-theme-name"), "Adwaita")
                row = inspect_package_row_via_mcp(mcp, "flatpak", "org.example.ThemedApp")
                self.assertIn(row["package_icon"].get("storage-type"), ("paintable", "file"), row)

    @skip_if_pending_impl("M1", "F3xF6 live config defaults parity with README TOML pending M1")
    def test_p27_f3_x_f6_live_config_defaults_match_readme_toml_line_for_line(self) -> None:
        """F3 × F6: Live `rpmx --output json config list` defaults match README.md TOML snippet."""
        res = validate_readme_and_svgs(PROJECT_ROOT, check_live_binaries=True)
        live = res["live_config"]
        self.assertEqual(live.get("ui.theme"), "system")
        self.assertEqual(live.get("offline"), "false")
        self.assertEqual(live.get("downloads.icons"), "true")
        self.assertEqual(live.get("rollback.max_backups"), "10")

    @skip_if_pending_impl("M2", "F4xF5 bundled Fedora SVG hero + mixed PNG/JXL/CLI icons pending M2")
    def test_p28_f4_x_f5_fedora_bundled_svg_hero_plus_mixed_icons(self) -> None:
        """F4 × F5: Minimal theme uses bundled Fedora SVG on Dashboard while Installed renders PNG/JXL/CLI icons."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            write_custom_gtk4_theme(
                env,
                accent_hex="#3584e4",
                bg_hex="#141820",
                icon_theme_name="minimal-no-distro-logo",
                distro_logos=(),
            )
            icons_64 = env.xdg_data / "flatpak" / "appstream" / "flathub" / "x86_64" / "active" / "icons" / "64x64"
            write_cached_icon(icons_64, "org.example.PngPair.png", fmt="png")
            write_cached_icon(icons_64, "org.example.JxlPair.jxl", fmt="jxl")
            env.write_appstream_xml(
                "flathub",
                [
                    {"id": "org.example.PngPair", "name": "PngPair", "icons": [{"type": "cached", "value": "org.example.PngPair.png"}]},
                    {"id": "org.example.JxlPair", "name": "JxlPair", "icons": [{"type": "cached", "value": "org.example.JxlPair.jxl"}]},
                ],
            )
            cli = _write_gui_mock_cli(
                env,
                distro_id="fedora",
                distro_logo="missing-distro-logo",
                packages=[
                    {"name": "org.example.PngPair", "version": "1.0", "source": "flatpak", "installed": True, "summary": "PNG"},
                    {"name": "org.example.JxlPair", "version": "1.0", "source": "flatpak", "installed": True, "summary": "JXL"},
                    {"name": "headless-cli-pair", "version": "1.0", "source": "native", "installed": True, "summary": "CLI"},
                ],
            )
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "dashboard"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
                isolate_gsettings=True,
            ) as mcp:
                hero = find_hero_image_via_mcp(mcp)
                self.assertNotEqual(hero.get("icon-name"), "emblem-system-symbolic")

            with GtkMcpSession(
                env,
                ["--offline", "--tab", "installed"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
                isolate_gsettings=True,
            ) as mcp:
                png_r = inspect_package_row_via_mcp(mcp, "flatpak", "org.example.PngPair")
                jxl_r = inspect_package_row_via_mcp(mcp, "flatpak", "org.example.JxlPair")
                cli_r = inspect_package_row_via_mcp(mcp, "native", "headless-cli-pair")
                self.assertIn(png_r["package_icon"].get("storage-type"), ("paintable", "file"))
                self.assertIn(jxl_r["package_icon"].get("storage-type"), ("paintable", "file"))
                self.assertTrue(str(cli_r["package_icon"].get("icon-name") or "").endswith("-symbolic"))


if __name__ == "__main__":
    unittest.main()
