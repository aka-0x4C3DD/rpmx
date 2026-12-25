"""Tier 3 Pairwise Cross-Feature Combinations for R1, R2, and R3 (P29–P32)."""

from __future__ import annotations

import re
import shutil
import time
import tomllib
import unittest
import urllib.parse
import xml.etree.ElementTree as ET

from tests.e2e.harness.harness import (
    PROJECT_ROOT,
    GtkMcpSession,
    IsolatedEnv,
    filter_real_layout_findings,
    open_feedback_dialog_via_mcp,
    skip_if_pending_impl,
    write_custom_gtk4_theme,
)
from tests.e2e.suites.tier1_feature.test_tier1_docs_feedback_release import _write_gui_feedback_mock_cli


class TestTier3DocsFeedbackReleasePairwise(unittest.TestCase):
    """Pairwise cross-feature interactions across R1, R2, and R3."""

    @skip_if_pending_impl("M1", "CLI --help cargo-binstall/github-releases & --export - pending M1")
    def test_p29_r1_x_r2_cli_help_matches_docs_and_diagnostics_flags(self) -> None:
        """P29 (R1 × R2): Live CLI `--help` (`--from`, `--sha256`, `diagnostics`) matches `README.md` & `docs/architecture/adapters.md`."""
        with IsolatedEnv("fedora-41-workstation") as env:
            for subcmd, expected_tokens in (
                (["info", "--help"], ("--from", "cargo-binstall", "github-releases")),
                (["rollback", "--help"], ("--from", "github-releases", "tarball")),
                (["install", "--help"], ("--sha256", "tarball", "github-releases")),
                (["diagnostics", "--help"], ("--export", "--template", "--tail")),
            ):
                res = env.run_rpmx(subcmd, check_v1=False)
                self.assertEqual(res.returncode, 0, res.stderr)
                for tok in expected_tokens:
                    self.assertIn(tok, res.stdout, f"`rpmx {' '.join(subcmd)}` missing {tok!r}")

        readme = (PROJECT_ROOT / "README.md").read_text(encoding="utf-8")
        adapters = (PROJECT_ROOT / "docs" / "architecture" / "adapters.md").read_text(encoding="utf-8")
        for tok in ("cargo-binstall", "github-releases", "diagnostics --export"):
            self.assertIn(tok, readme)
        self.assertIn("cargo-binstall", adapters)
        self.assertIn("github-releases", adapters)

    @skip_if_pending_impl("M1", "Feedback dialog narrow 340px + System theme reflow pending M1")
    def test_p30_r2_x_narrow_theme_feedback_dialog_at_340px_system_theme(self) -> None:
        """P30 (R2 × Narrow × System Theme): Feedback dialog at 340px under `ui.theme = 'system'` passes `audit_layout`."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            env.write_config('[ui]\ntheme = "system"\n[behavior]\noffline = true\n')
            write_custom_gtk4_theme(
                env,
                accent_hex="#e01b24",
                bg_hex="#141820",
                icon_theme_name="custom-p30-theme",
                include_addon_symbolic=False,
            )
            cli = _write_gui_feedback_mock_cli(env, log_tail_lines=["2026-12-06T12:00:00Z INFO narrow check"])
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "activity"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
                isolate_gsettings=True,
            ) as mcp:
                style = mcp.inspect_style({"type_name": "AdwApplicationWindow"})
                self.assertNotIn("rpmx-custom-accent", style.get("css_classes", []))
                if shutil.which("dbus-daemon"):
                    self.assertEqual(
                        mcp.inspect_settings().get("gtk", {}).get("gtk-icon-theme-name"),
                        "custom-p30-theme",
                    )

                win = mcp.resize_window(340)
                self.assertLessEqual(win["width"], 360)
                open_feedback_dialog_via_mcp(mcp)
                exp = mcp.query(
                    {
                        "type_name": "GtkExpander",
                        "ancestor": {"type_name": "AdwDialog"},
                        "state": {"visible": True},
                    }
                ).get("matches", [])
                if exp:
                    mcp.set_property(exp[0]["ref"], "expanded", True)
                    mcp.settle(0.2)
                audit = mcp.audit_layout(checks=["outside_parent", "overlapping_siblings"])
                self.assertEqual(filter_real_layout_findings(audit), [], audit)

    @skip_if_pending_impl("M1", "MOCK_BACKEND error -> rpmx.log & GUI activity_logs redaction pending M1")
    def test_p31_r2_x_mock_backend_error_to_rpmx_log_and_activity_logs_redaction(self) -> None:
        """P31 (R2 × MOCK_BACKEND × Activity Logs): Backend failure exit 13 -> `rpmx.log` & GUI `activity_logs` redacted in Feedback & CLI export."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "install_exit": 1,
                        "install_stderr": (
                            f"error: failed download from https://alice_p31:s3cr3tPassP31@mirror.local/pkg.rpm "
                            f"cache={env.home_dir}/cache/rpm/file\n"
                        ),
                    }
                },
            )
            fail_res = env.run_rpmx(
                ["--output", "json", "--yes", "install", "badpkg"],
                extra_env={"RPMX_OSTREE_BOOTED": "0", "USER": "p31_secret_user"},
            )
            self.assertEqual(fail_res.returncode, 13, fail_res.stderr)

            export_file = env.root / "p31-diag.md"
            diag = env.run_rpmx(
                ["--output", "json", "diagnostics", "--template", "bug", "--export", str(export_file)],
                extra_env={"RPMX_OSTREE_BOOTED": "0", "USER": "p31_secret_user"},
            )
            self.assertEqual(diag.returncode, 0, diag.stderr)
            exported = export_file.read_text(encoding="utf-8")
            issue_url = urllib.parse.unquote(str(diag.item_data("diagnostics")[0]["issue_url"]))
            for forbidden in ("alice_p31", "s3cr3tPassP31", "p31_secret_user", str(env.home_dir)):
                self.assertNotIn(forbidden, exported)
                self.assertNotIn(forbidden, issue_url)

        if GtkMcpSession.is_available():
            with IsolatedEnv() as gui_env:
                fake_gui_tok = "".join(["gh", "p_", "P31GuiSecretToken98765"])
                raw_err = (
                    "Download failed at file:///home/p31_gui_user/Downloads/pkg.rpm "
                    f"token={fake_gui_tok}"
                )
                cli = _write_gui_feedback_mock_cli(gui_env, fail_detect=True, error_message=raw_err)
                with GtkMcpSession(
                    gui_env,
                    ["--offline", "--tab", "activity"],
                    extra_env={"RPMX_CLI_BIN": str(cli), "USER": "p31_gui_user"},
                    isolate_gsettings=True,
                ) as mcp:
                    deadline = time.monotonic() + 3.0
                    while time.monotonic() < deadline:
                        act_tv = mcp.query(
                            {"type_name": "GtkTextView", "automation_id": "rpmx-activity-log-tv", "state": {"visible": True}}
                        ).get("matches", [])
                        if act_tv:
                            act_txt = str(
                                mcp.call("inspect_text", {"target": act_tv[0]["ref"], "limit": 8192}).get("text") or ""
                            )
                            if "Download failed" in act_txt:
                                break
                        mcp.settle(0.15)

                    open_feedback_dialog_via_mcp(mcp)
                    exp = mcp.query(
                        {
                            "type_name": "GtkExpander",
                            "ancestor": {"type_name": "AdwDialog"},
                            "state": {"visible": True, "mapped": True},
                        }
                    ).get("matches", [])
                    self.assertTrue(exp)
                    mcp.set_property(exp[0]["ref"], "expanded", True)
                    wf = mcp.wait_for(
                        {
                            "target": {
                                "type_name": "GtkTextView",
                                "ancestor": {"type_name": "AdwDialog"},
                                "state": {"visible": True},
                            },
                            "condition": "exists",
                            "timeout_ms": 5000,
                        }
                    )
                    self.assertTrue(wf.get("satisfied", True))
                    tv = mcp.query(
                        {
                            "type_name": "GtkTextView",
                            "ancestor": {"type_name": "AdwDialog"},
                            "state": {"visible": True, "mapped": True},
                        }
                    ).get("matches", [])
                    self.assertTrue(tv)
                    preview = str(
                        mcp.call("inspect_text", {"target": tv[0]["ref"], "limit": 16384}).get("text") or ""
                    )
                    self.assertIn("YAPA Diagnostics Report", preview)
                    self.assertIn("Redacted Config", preview)
                    self.assertIn("Download failed", preview)
                    self.assertNotIn("p31_gui_user", preview)
                    self.assertNotIn(fake_gui_tok, preview)
                    self.assertNotIn("file:///home/p31_gui_user", preview)

    @skip_if_pending_impl("M2", "R3 cross-artifact packaging parity pending M2")
    def test_p32_r3_x_packaging_cross_artifact_parity(self) -> None:
        """P32 (R3 × Packaging): `Cargo.toml`, `rpmx.spec`, `metainfo.xml`, `.desktop`, Polkit, Flatpak & `release.yml` agree on App ID, version, date, and license."""
        cargo = tomllib.loads((PROJECT_ROOT / "Cargo.toml").read_text(encoding="utf-8"))
        version = cargo["workspace"]["package"]["version"]
        lic = cargo["workspace"]["package"]["license"]
        self.assertEqual(version, "0.1.5")
        self.assertEqual(lic, "MIT OR Apache-2.0")

        app_id = "io.github.aka_0x4C3DD.rpmx"
        meta = ET.parse(PROJECT_ROOT / "packaging" / "desktop" / f"{app_id}.metainfo.xml").getroot()  # nosec B314
        self.assertEqual((meta.findtext("./id") or "").strip(), app_id)
        self.assertEqual((meta.findtext("./project_license") or "").strip(), lic)
        self.assertTrue(
            any(
                r.attrib.get("version") == version and r.attrib.get("date") == "2026-12-23"
                for r in meta.findall("./releases/release")
            )
        )

        spec = (PROJECT_ROOT / "packaging" / "rpm" / "rpmx.spec").read_text(encoding="utf-8")
        self.assertRegex(spec, r"(?m)^Name:\s+yapa\s*$")
        self.assertRegex(spec, rf"(?m)^Version:\s+{re.escape(version)}\s*$")
        self.assertRegex(spec, rf"(?m)^License:\s+{re.escape(lic)}\s*$")
        self.assertIn("%package -n yapa-cli", spec)
        self.assertIn("%package -n yapa-gui", spec)
        self.assertIn("Provides:       rpmx = %{version}-%{release}", spec)
        self.assertIn("upstream_version", spec)
        self.assertRegex(spec, rf"(?m)^\* Wed Dec 23 2026 .* - {re.escape(version)}-1$")

        fp = (PROJECT_ROOT / "packaging" / "flatpak" / f"{app_id}.yml").read_text(encoding="utf-8")
        self.assertIn(f"id: {app_id}", fp)
        self.assertIn(f"tag: v{version}", fp)
        self.assertNotIn("gui-v", fp)
        self.assertNotIn("cli-v", fp)
        self.assertIn("--device=dri", fp)
        self.assertNotIn("--env=PATH=", fp)
        self.assertIn(f"/app/share/licenses/{app_id}/LICENSE-MIT", fp)
        self.assertIn(f"/app/share/licenses/{app_id}/LICENSE-APACHE", fp)

        rel = (PROJECT_ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
        self.assertIn('- "v*"', rel)
        self.assertIn(f'default: "v{version}"', rel)
        self.assertIn("yapa-cli-", rel)
        self.assertIn("yapa-gui-", rel)
        self.assertIn("RPM_VER=", rel)
        self.assertIn('--define "dist .fedora"', rel)
        self.assertIn('--define "dist .opensuse"', rel)
        self.assertNotIn("cli-v*", rel)
        self.assertNotIn("gui-v*", rel)
        self.assertIn("--device=dri", rel)
        self.assertNotIn("cat <<EOF > ~/.oscrc", rel)
        self.assertIn("LICENSE-MIT", rel)
        self.assertIn("LICENSE-APACHE", rel)


if __name__ == "__main__":
    unittest.main()
