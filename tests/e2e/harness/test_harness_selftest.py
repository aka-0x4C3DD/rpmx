"""Harness & validator self-tests (`scripts/e2e/run-e2e-suite.sh --self-test`).

Proves that `harness.py` validators reject non-compliant binaries (no false
positives) and accept compliant binaries (no false negatives), and that
workspace isolation and fixture generators work reliably.
"""

from __future__ import annotations

import gzip
import os
import shutil
import tarfile
import unittest
import urllib.error
import urllib.request
import xml.etree.ElementTree as ET
from pathlib import Path

from tests.e2e.harness.harness import (
    IsolatedEnv,
    MockIconServer,
    _parse_issue_template_yaml,
    _strip_markdown_code,
    _strip_mermaid_arrows,
    _validate_mermaid_block,
    assert_gui_verified_symbol_contract,
    assert_text_verified_badge,
    assert_verified_field,
    filter_real_layout_findings,
    is_pending_impl_skipped,
    is_verified_badge_candidate,
    isolate_no_browser_xdg,
    make_valid_png_bytes,
    validate_contribution_docs,
    validate_readme_and_svgs,
    validate_release_and_license_metadata,
    validate_v1_ndjson,
    write_cached_icon,
    write_custom_gtk4_theme,
    write_desktop_entry,
)


class TestHarnessSelfTest(unittest.TestCase):
    """Self-tests verifying harness validators, fixtures, and isolation guarantees."""

    def test_compliant_mock_rpmx_passes_v1_and_verified_assertions(self) -> None:
        """Verify compliant NDJSON and text mock output passes all harness assertions."""
        with IsolatedEnv("fedora-41-workstation") as env:
            mock_bin = env.make_mock_rpmx(
                r"""#!/bin/sh
if [ "$1" = "--output" ] && [ "$2" = "json" ]; then
  echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"start","command":"search","dry_run":false,"elevated":false}'
  echo '{"event":"v1","ts":"2026-12-05T12:00:01Z","type":"item","kind":"package","data":{"name":"ripgrep","version":"14.1.1","source":"native","installed":false,"summary":"Fast search","verified":true}}'
  echo '{"event":"v1","ts":"2026-12-05T12:00:01Z","type":"item","kind":"package","data":{"name":"copr-tool","version":"1.0","source":"copr","installed":false,"summary":"Third-party","verified":false}}'
  echo '{"event":"v1","ts":"2026-12-05T12:00:01Z","type":"item","kind":"package","data":{"name":"unknown-pkg","version":"2.0","source":"native","installed":false,"summary":"No metadata"}}'
  echo '{"event":"v1","ts":"2026-12-05T12:00:02Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false,"summary":"Listed 3 result(s)"}'
  exit 0
fi
echo "ripgrep  14.1.1  Fast search [verified]"
echo "copr-tool  1.0  Third-party"
echo "unknown-pkg  2.0  No metadata"
exit 0
"""
            )
            res_json = env.run_rpmx(["--output", "json", "search", "tool"], bin_path=mock_bin)
            self.assertEqual(res_json.returncode, 0)
            pkgs = res_json.item_data("package")
            self.assertEqual(len(pkgs), 3)
            assert_verified_field(pkgs[0], True)
            assert_verified_field(pkgs[1], False)
            assert_verified_field(pkgs[2], None)

            res_text = env.run_rpmx(["--output", "text", "search", "tool"], bin_path=mock_bin)
            self.assertEqual(res_text.returncode, 0)
            assert_text_verified_badge(res_text.stdout, "ripgrep", True)
            assert_text_verified_badge(res_text.stdout, "copr-tool", False)
            assert_text_verified_badge(res_text.stdout, "unknown-pkg", False)

    def test_rejects_duplicate_start_event(self) -> None:
        """Verify validator rejects NDJSON streams containing duplicate start events."""
        with IsolatedEnv() as env:
            broken = env.make_mock_rpmx(
                """#!/bin/sh
echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"start","command":"install","dry_run":false,"elevated":false}'
echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"start","command":"install","dry_run":false,"elevated":true}'
echo '{"event":"v1","ts":"2026-12-05T12:00:01Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}'
"""
            )
            with self.assertRaises(AssertionError):
                env.run_rpmx(["--output", "json", "install", "foo"], bin_path=broken)

    def test_rejects_mismatched_done_exit_code(self) -> None:
        """Verify validator rejects done events whose exit_code differs from process exit."""
        with IsolatedEnv() as env:
            broken = env.make_mock_rpmx(
                """#!/bin/sh
echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"start","command":"remove","dry_run":false,"elevated":false}'
echo '{"event":"v1","ts":"2026-12-05T12:00:01Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}'
exit 15
"""
            )
            with self.assertRaises(AssertionError):
                env.run_rpmx(["--output", "json", "remove", "missing"], bin_path=broken)

    def test_rejects_null_verified_and_missing_verified(self) -> None:
        """Verify assert_verified_field rejects null, missing, and non-boolean verified values."""
        with self.assertRaises(AssertionError):
            assert_verified_field({"name": "pkg", "verified": None}, None)
        with self.assertRaises(AssertionError):
            assert_verified_field({"name": "pkg"}, True)
        with self.assertRaises(AssertionError):
            assert_verified_field({"name": "pkg", "verified": "true"}, True)

    def test_rejects_false_positive_text_verified_badge(self) -> None:
        """Verify assert_text_verified_badge catches spurious or missing [verified] markers."""
        bad_stdout = "copr-tool  1.0  Third-party [verified]\n"
        with self.assertRaises(AssertionError):
            assert_text_verified_badge(bad_stdout, "copr-tool", False)
        missing_badge_stdout = "ripgrep  14.1.1  Official\n"
        with self.assertRaises(AssertionError):
            assert_text_verified_badge(missing_badge_stdout, "ripgrep", True)

    def test_rejects_substring_bypass_in_text_verified_badge(self) -> None:
        """Verify text badge matching anchors package names without substring false positives."""
        tricky_stdout = (
            "ripgrep  14.1.1  Official ripgrep\n"
            "rpmfusion-pkg  1.0  RPMFusion\n"
            "atim/ripgrep-copr  1.0  COPR pkg\n"
            "ripgrep-crate  14.1.1  Crate [verified]\n"
        )
        with self.assertRaises(AssertionError):
            assert_text_verified_badge(tricky_stdout, "ripgrep", True)
        with self.assertRaises(AssertionError):
            assert_text_verified_badge(tricky_stdout, "ripgrep-crate", False)

        clean_stdout = (
            "ripgrep  14.1.1  Official ripgrep [verified]\n"
            "ripgrep-crate  14.1.1  Crate\n"
        )
        assert_text_verified_badge(clean_stdout, "ripgrep", True)
        assert_text_verified_badge(clean_stdout, "ripgrep-crate", False)

    def test_rejects_bad_v1_envelope_or_non_utc_timestamp(self) -> None:
        """Verify validate_v1_ndjson rejects non-v1 envelopes and non-UTC timestamps."""
        bad_event = (
            '{"event":"v2","ts":"2026-12-05T12:00:00Z","type":"start"}\n'
            '{"event":"v2","ts":"2026-12-05T12:00:01Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}\n'
        )
        with self.assertRaises(AssertionError):
            validate_v1_ndjson(bad_event, 0)

        bad_ts = (
            '{"event":"v1","ts":"2026-12-05 12:00:00","type":"start"}\n'
            '{"event":"v1","ts":"2026-12-05T12:00:01Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}\n'
        )
        with self.assertRaises(AssertionError):
            validate_v1_ndjson(bad_ts, 0)

    def test_isolated_env_scrubs_host_overrides_and_cleans_up(self) -> None:
        """Verify IsolatedEnv scrubs host RPMX_* overrides and deletes its temp root on exit."""
        old_val = os.environ.get("RPMX_OS_RELEASE")
        os.environ["RPMX_OS_RELEASE"] = "/should/be/scrubbed"
        try:
            with IsolatedEnv("opensuse-aeon") as env:
                root_path = env.root
                built = env.build_env()
                self.assertNotIn("RPMX_OS_RELEASE", built)
                self.assertEqual(built["RPMX_ASSUME_ROOT"], "0")
                self.assertEqual(built["MOCK_BACKEND"], str(env.mock_dir))
                self.assertTrue((env.mock_dir / "os-release").is_file())
                self.assertIn("opensuse-aeon", (env.mock_dir / "os-release").read_text())
            self.assertFalse(root_path.exists())
        finally:
            if old_val is None:
                os.environ.pop("RPMX_OS_RELEASE", None)
            else:
                os.environ["RPMX_OS_RELEASE"] = old_val

    def test_appstream_and_tarball_fixture_generators(self) -> None:
        """Verify AppStream XML/gzip and FHS tarball fixture helpers emit valid artifacts."""
        with IsolatedEnv() as env:
            xml_path = env.write_appstream_xml(
                "flathub",
                [{"id": "org.mozilla.firefox", "name": "Firefox", "verified": True}],
                gzipped=False,
            )
            gz_path = env.write_appstream_xml(
                "flathub",
                [{"id": "org.example.App", "name": "Example", "verified": False}],
                gzipped=True,
                filename="components.xml.gz",
            )
            root_xml = ET.fromstring(xml_path.read_text(encoding="utf-8"))  # nosec B314
            self.assertEqual(root_xml.findtext(".//id"), "org.mozilla.firefox")
            self.assertEqual(
                root_xml.find('.//value[@key="flathub::verification::verified"]').text,
                "true",
            )
            with gzip.open(gz_path, "rt", encoding="utf-8") as gz:
                root_gz = ET.fromstring(gz.read())  # nosec B314
                self.assertEqual(
                    root_gz.find('.//value[@key="flathub::verification::verified"]').text,
                    "false",
                )

            tb_path, digest = env.make_fhs_tarball("demo-1.0.0.tar.gz", bin_name="demo")
            self.assertEqual(len(digest), 64)
            with tarfile.open(tb_path, "r:gz") as tf:
                names = tf.getnames()
                self.assertIn("bin/demo", names)
                self.assertIn("share/doc/demo/README", names)

    def test_standard_mocks_dynamic_flatpak_columns_and_invocation_log(self) -> None:
        """Verify standard Flatpak mock supports --columns formatting and invocation logging."""
        with IsolatedEnv() as env:
            env.install_standard_mocks(
                ["flatpak"],
                {
                    "flatpak": {
                        "search_rows": [
                            {
                                "id": "org.mozilla.firefox",
                                "name": "Firefox",
                                "version": "132.0",
                                "summary": "Web Browser",
                                "remotes": "fedora,flathub",
                            }
                        ]
                    }
                },
            )
            import subprocess

            out = subprocess.run(
                [
                    str(env.mock_dir / "flatpak"),
                    "--user",
                    "search",
                    "--columns=remotes:f,application:f,name:f",
                    "firefox",
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(out.stdout.strip(), "fedora,flathub\torg.mozilla.firefox\tFirefox")
            logs = env.read_invocations("flatpak")
            self.assertEqual(len(logs), 1)
            self.assertIn("--user", logs[0]["argv"])

            env.set_scenario(
                {
                    "flatpak": {
                        "remotes": [
                            {
                                "name": "flathub",
                                "title": "Flathub",
                                "url": "https://dl.flathub.org/repo/",
                                "options": "user",
                            },
                            {
                                "name": "fedora",
                                "title": "Fedora Flatpaks",
                                "url": "oci+https://registry.fedoraproject.org",
                                "options": "user,disabled",
                            },
                        ],
                        "remote_ls_rows": [
                            {
                                "id": "org.example.Fed",
                                "name": "FedApp",
                                "version": "1.0",
                                "remotes": "fedora",
                            }
                        ],
                    }
                }
            )
            rem_out = subprocess.run(
                [
                    str(env.mock_dir / "flatpak"),
                    "--user",
                    "remotes",
                    "--show-disabled",
                    "--columns=name:f,title:f,url:f,options:f",
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(
                rem_out.stdout.splitlines(),
                [
                    "flathub\tFlathub\thttps://dl.flathub.org/repo/\tuser",
                    "fedora\tFedora Flatpaks\toci+https://registry.fedoraproject.org\tuser,disabled",
                ],
            )
            ls_out = subprocess.run(
                [
                    str(env.mock_dir / "flatpak"),
                    "--user",
                    "remote-ls",
                    "--columns=application:f,origin:f",
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(ls_out.stdout.strip(), "org.example.Fed\tfedora")

    def test_elevated_worker_validator_expect_start_false(self) -> None:
        """Verify validate_v1_ndjson enforces absence of start events when expect_start=False."""
        valid_worker = (
            '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"error","code":"invalid_elevated_worker","message":"bad"}\n'
            '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"done","ok":false,"exit_code":2,"staged":false,"reboot_required":false}\n'
        )
        events = validate_v1_ndjson(valid_worker, 2, expect_start=False)
        self.assertEqual(len(events), 2)

        unexpected_start = (
            '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"start","command":"install","dry_run":false,"elevated":true}\n'
            '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}\n'
        )
        with self.assertRaises(AssertionError):
            validate_v1_ndjson(unexpected_start, 0, expect_start=False)

    def _build_valid_doc_fixture(
        self, root: Path, env: IsolatedEnv, *, ui_theme_doc: str = "system", ui_theme_live: str = "system"
    ) -> tuple[Path, Path]:
        """Create a minimal valid README, SVG assets, and mock CLI binaries for validator tests."""
        assets_app = root / "assets" / "app"
        assets_docs = root / "assets" / "docs"
        assets_app.mkdir(parents=True, exist_ok=True)
        assets_docs.mkdir(parents=True, exist_ok=True)
        (assets_app / "icon.svg").write_text(
            '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128"><rect width="128" height="128"/></svg>\n',
            encoding="utf-8",
        )
        (assets_docs / "banner.svg").write_text(
            '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 800 200">'
            "<defs><style>@keyframes pulse { 0% { opacity: 0.5; } 100% { opacity: 1; } }</style></defs>"
            '<rect width="800" height="200"/>'
            "</svg>\n",
            encoding="utf-8",
        )
        (assets_docs / "architecture.svg").write_text(
            '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 800 300">'
            '<circle cx="50" cy="50" r="10"><animate attributeName="r" from="8" to="12" dur="2s" repeatCount="indefinite"/></circle>'
            "</svg>\n",
            encoding="utf-8",
        )
        (root / "README.md").write_text(
            "# YAPA\n\n"
            "[Overview](#overview) • [Configuration](#configuration)\n\n"
            "![Banner](assets/docs/banner.svg)\n"
            "![Arch](assets/docs/architecture.svg)\n"
            '<img src="assets/app/icon.svg" alt="YAPA"/>\n\n'
            "## Overview\n\n"
            "`rpmx` subcommands: detect list info search install remove update upgrade sources config diagnostics history rollback.\n"
            "`rpmx-gui` flags: --check-updates --headless-smoke --settings --offline --tab --reset-cache.\n"
            "Exit codes: 0, 1, 2, 10, 11, 12, 13, 14, 15.\n\n"
            "```mermaid\n"
            "sequenceDiagram\n"
            "    User->>CLI: install\n"
            "    alt user\n"
            "        CLI-->>User: ok\n"
            "    else sys\n"
            "        CLI-->>User: pkexec\n"
            "    end\n"
            "```\n\n"
            "```mermaid\n"
            "flowchart TD\n"
            "    A[Input] --> B{Check}\n"
            "```\n\n"
            "## Configuration\n\n"
            "```toml\n"
            "[sources]\n"
            'priority = ["native", "flatpak", "homebrew", "copr", "obs", "cargo-binstall", "github-releases", "appimage", "tarball"]\n'
            'enabled = ["native", "flatpak", "appimage", "tarball"]\n\n'
            "[behavior]\n"
            "offline = false\n\n"
            "[downloads]\n"
            "icons = true\n\n"
            "[rollback]\n"
            "max_backups = 10\n\n"
            "[ui]\n"
            f'theme = "{ui_theme_doc}"\n'
            "```\n",
            encoding="utf-8",
        )
        mock_rpmx = env.make_mock_rpmx(
            f"""#!/bin/sh
if [ "$1" = "--help" ]; then
  echo "detect list info search install remove update upgrade sources config diagnostics history rollback"
  exit 0
fi
echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"start","command":"config","dry_run":false,"elevated":false}}'
echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"config-entry","data":{{"key":"sources.priority","value":"native,flatpak,homebrew,copr,obs,cargo-binstall,github-releases,appimage,tarball"}}}}'
echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"config-entry","data":{{"key":"sources.enabled","value":"native,flatpak,appimage,tarball"}}}}'
echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"config-entry","data":{{"key":"offline","value":"false"}}}}'
echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"config-entry","data":{{"key":"downloads.icons","value":"true"}}}}'
echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"config-entry","data":{{"key":"rollback.max_backups","value":"10"}}}}'
echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"config-entry","data":{{"key":"ui.theme","value":"{ui_theme_live}"}}}}'
echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}}'
""",
            name="mock-rpmx-doc",
        )
        mock_gui = env.make_mock_rpmx(
            """#!/bin/sh
echo "--check-updates --headless-smoke --settings --offline --tab --reset-cache"
""",
            name="mock-rpmx-gui-doc",
        )
        return mock_rpmx, mock_gui

    def test_validate_readme_and_svgs_accepts_valid_fixture(self) -> None:
        """Verify validate_readme_and_svgs accepts a complete valid documentation fixture."""
        with IsolatedEnv() as env:
            repo = env.root / "repo"
            rbin, gbin = self._build_valid_doc_fixture(repo, env)
            res = validate_readme_and_svgs(repo, rpmx_bin=rbin, rpmx_gui_bin=gbin)
            self.assertEqual(res["svg_count"], 3)
            self.assertEqual(res["mermaid_count"], 2)
            self.assertTrue(res["dynamic_svgs"]["docs/banner.svg"])
            self.assertTrue(res["dynamic_svgs"]["docs/architecture.svg"])

    def test_validate_readme_and_svgs_rejects_broken_links_and_anchors(self) -> None:
        """Verify validate_readme_and_svgs rejects missing asset paths and broken anchors."""
        with IsolatedEnv() as env:
            repo = env.root / "repo"
            rbin, gbin = self._build_valid_doc_fixture(repo, env)
            readme = repo / "README.md"
            orig = readme.read_text(encoding="utf-8")

            readme.write_text(orig + "\n[Broken](assets/missing.svg)\n", encoding="utf-8")
            with self.assertRaises(AssertionError):
                validate_readme_and_svgs(repo, rpmx_bin=rbin, rpmx_gui_bin=gbin)

            readme.write_text(orig + "\n[Broken Anchor](#does-not-exist)\n", encoding="utf-8")
            with self.assertRaises(AssertionError):
                validate_readme_and_svgs(repo, rpmx_bin=rbin, rpmx_gui_bin=gbin)

    def test_validate_readme_and_svgs_rejects_bad_svgs(self) -> None:
        """Verify validate_readme_and_svgs rejects malformed, static, scripted, or javascript SVGs."""
        with IsolatedEnv() as env:
            repo = env.root / "repo"
            rbin, gbin = self._build_valid_doc_fixture(repo, env)
            banner = repo / "assets" / "docs" / "banner.svg"
            orig_banner = banner.read_text(encoding="utf-8")

            # Malformed XML
            banner.write_text("<svg viewBox='0 0 100 100'><rect></svg>", encoding="utf-8")
            with self.assertRaises(AssertionError):
                validate_readme_and_svgs(repo, rpmx_bin=rbin, rpmx_gui_bin=gbin)

            # <script> tag
            banner.write_text(
                '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">'
                "<defs><style>@keyframes a{to{opacity:1;}}</style></defs>"
                "<script>alert(1)</script></svg>",
                encoding="utf-8",
            )
            with self.assertRaises(AssertionError):
                validate_readme_and_svgs(repo, rpmx_bin=rbin, rpmx_gui_bin=gbin)

            # Static-only banner.svg (no @keyframes or <animate>)
            banner.write_text(
                '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><rect width="100" height="100"/></svg>',
                encoding="utf-8",
            )
            with self.assertRaises(AssertionError):
                validate_readme_and_svgs(repo, rpmx_bin=rbin, rpmx_gui_bin=gbin)

            # Inline on* event handler
            banner.write_text(
                orig_banner.replace("<rect ", '<rect onclick="alert(1)" '),
                encoding="utf-8",
            )
            with self.assertRaises(AssertionError):
                validate_readme_and_svgs(repo, rpmx_bin=rbin, rpmx_gui_bin=gbin)

            # javascript: href / xlink:href URI
            banner.write_text(
                '<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 100 100">'
                "<defs><style>@keyframes a{to{opacity:1;}}</style></defs>"
                '<a href="javascript:alert(1)"><rect width="100" height="100"/></a></svg>',
                encoding="utf-8",
            )
            with self.assertRaises(AssertionError):
                validate_readme_and_svgs(repo, rpmx_bin=rbin, rpmx_gui_bin=gbin)

            banner.write_text(
                '<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 100 100">'
                "<defs><style>@keyframes a{to{opacity:1;}}</style></defs>"
                '<a xlink:href="  java\nscript:alert(1)"><rect width="100" height="100"/></a></svg>',
                encoding="utf-8",
            )
            with self.assertRaises(AssertionError):
                validate_readme_and_svgs(repo, rpmx_bin=rbin, rpmx_gui_bin=gbin)

    def test_validate_readme_and_svgs_rejects_unclosed_mermaid_and_wrong_ui_theme(self) -> None:
        """Verify validate_readme_and_svgs catches unclosed Mermaid fences and ui.theme drift."""
        with IsolatedEnv() as env:
            repo = env.root / "repo"
            rbin, gbin = self._build_valid_doc_fixture(repo, env)
            readme = repo / "README.md"
            orig = readme.read_text(encoding="utf-8")

            # Unclosed Mermaid fence
            readme.write_text(orig + "\n```mermaid\nflowchart TD\nA-->B\n", encoding="utf-8")
            with self.assertRaises(AssertionError):
                validate_readme_and_svgs(repo, rpmx_bin=rbin, rpmx_gui_bin=gbin)

            # Wrong ui.theme in README.md
            repo2 = env.root / "repo_bad_theme_doc"
            rbin2, gbin2 = self._build_valid_doc_fixture(
                repo2, env, ui_theme_doc="distro", ui_theme_live="distro"
            )
            with self.assertRaises(AssertionError):
                validate_readme_and_svgs(repo2, rpmx_bin=rbin2, rpmx_gui_bin=gbin2)

            # Live binary ui.theme mismatch
            repo3 = env.root / "repo_bad_theme_live"
            rbin3, gbin3 = self._build_valid_doc_fixture(
                repo3, env, ui_theme_doc="system", ui_theme_live="distro"
            )
            with self.assertRaises(AssertionError):
                validate_readme_and_svgs(repo3, rpmx_bin=rbin3, rpmx_gui_bin=gbin3)

            # Multi-TOML block drift: earlier wrong block followed by later matching block
            repo4 = env.root / "repo_multi_toml_drift"
            rbin4, gbin4 = self._build_valid_doc_fixture(
                repo4, env, ui_theme_doc="system", ui_theme_live="system"
            )
            rm4 = repo4 / "README.md"
            rm4.write_text(
                rm4.read_text(encoding="utf-8")
                .replace('theme = "system"', 'theme = "distro"', 1)
                + '\n```toml\n[ui]\ntheme = "system"\n```\n',
                encoding="utf-8",
            )
            with self.assertRaises(AssertionError):
                validate_readme_and_svgs(repo4, rpmx_bin=rbin4, rpmx_gui_bin=gbin4)

            # Multi-TOML block conflict on non-ui key
            repo5 = env.root / "repo_multi_toml_conflict"
            rbin5, gbin5 = self._build_valid_doc_fixture(
                repo5, env, ui_theme_doc="system", ui_theme_live="system"
            )
            rm5 = repo5 / "README.md"
            rm5.write_text(
                rm5.read_text(encoding="utf-8") + "\n```toml\n[behavior]\noffline = true\n```\n",
                encoding="utf-8",
            )
            with self.assertRaises(AssertionError):
                validate_readme_and_svgs(repo5, rpmx_bin=rbin5, rpmx_gui_bin=gbin5)

    def test_assert_gui_verified_symbol_contract_positive_and_negative(self) -> None:
        """Verify GUI verified symbol contract accepts valid symbols and rejects legacy pills."""
        # Positive verified
        assert_gui_verified_symbol_contract(
            ["Firefox", "132.0 • Web Browser"],
            subtitle="132.0 • Web Browser",
            verified_widget={
                "tooltip_text": "Verified publisher on Flathub",
                "accessible_label": "Verified package",
            },
            expect_verified=True,
        )
        # Positive unverified
        assert_gui_verified_symbol_contract(
            ["copr-tool", "1.0 • COPR app"],
            subtitle="1.0 • COPR app",
            verified_widget=None,
            expect_verified=False,
        )
        # Negative: stale "Verified" pill
        with self.assertRaises(AssertionError):
            assert_gui_verified_symbol_contract(
                ["Firefox", "Verified"],
                verified_widget={"tooltip_text": "Verified", "accessible_label": "Verified"},
                expect_verified=True,
            )
        # Negative: stale "Verified • " subtitle prefix
        with self.assertRaises(AssertionError):
            assert_gui_verified_symbol_contract(
                ["Firefox", "Verified • 132.0 • Flatpak"],
                subtitle="Verified • 132.0 • Flatpak",
                verified_widget={"tooltip_text": "Verified", "accessible_label": "Verified"},
                expect_verified=True,
            )
        # Negative: missing tooltip or accessible label
        with self.assertRaises(AssertionError):
            assert_gui_verified_symbol_contract(
                ["Firefox"],
                verified_widget={"tooltip_text": "", "accessible_label": "Verified"},
                expect_verified=True,
            )
        with self.assertRaises(AssertionError):
            assert_gui_verified_symbol_contract(
                ["Firefox"],
                verified_widget={"tooltip_text": "Verified publisher"},
                expect_verified=True,
            )
        # Negative: unexpected symbol on unverified row
        with self.assertRaises(AssertionError):
            assert_gui_verified_symbol_contract(
                ["copr-tool"],
                verified_widget={"tooltip_text": "Oops", "accessible_label": "Oops"},
                expect_verified=False,
            )

    def test_custom_theme_desktop_icon_fixtures_and_mock_icon_server(self) -> None:
        """Verify theme, desktop entry, icon writers, and MockIconServer behavior."""
        with IsolatedEnv() as env:
            paths = write_custom_gtk4_theme(
                env,
                accent_hex="#e01b24",
                bg_hex="#141820",
                icon_theme_name="custom-e2e-theme",
                include_addon_symbolic=False,
                distro_logos=("distributor-logo-fedora",),
            )
            self.assertIn("#e01b24", paths["gtk_css"].read_text(encoding="utf-8"))
            self.assertIn("custom-e2e-theme", paths["settings_ini"].read_text(encoding="utf-8"))
            self.assertTrue(
                (paths["icon_theme_dir"] / "scalable" / "apps" / "distributor-logo-fedora.svg").is_file()
            )
            self.assertFalse(
                (paths["icon_theme_dir"] / "scalable" / "actions" / "application-x-addon-symbolic.svg").exists()
            )

            paths2 = write_custom_gtk4_theme(
                env,
                accent_hex="#2ec27e",
                bg_hex="#101418",
                icon_theme_name="custom-e2e-theme-2",
                include_addon_symbolic=True,
            )
            self.assertTrue(
                (paths2["icon_theme_dir"] / "scalable" / "actions" / "application-x-addon-symbolic.svg").is_file()
            )

            desktop = write_desktop_entry(env, "org.example.Demo", "Demo App", "demo-app")
            self.assertIn("Icon=demo-app", desktop.read_text(encoding="utf-8"))

            png_p = write_cached_icon(env.root / "icons", "app.png", fmt="png")
            svg_p = write_cached_icon(env.root / "icons", "app.svg", fmt="svg")
            jxl_p = write_cached_icon(env.root / "icons", "app.jxl", fmt="jxl")
            bad_p = write_cached_icon(env.root / "icons", "bad.png", fmt="corrupt")
            self.assertTrue(png_p.read_bytes().startswith(b"\x89PNG\r\n\x1a\n"))
            self.assertIn("<svg", svg_p.read_text(encoding="utf-8"))
            self.assertEqual(jxl_p.read_bytes()[:2], b"\xff\n")
            self.assertIn(b"CORRUPT", bad_p.read_bytes())

            png_bytes = make_valid_png_bytes(32, 32)
            with MockIconServer({"/icons/demo.png": (png_bytes, "image/png")}) as srv:
                with urllib.request.urlopen(f"{srv.base_url}/icons/demo.png", timeout=5) as resp:  # nosec B310
                    self.assertEqual(resp.status, 200)
                    self.assertEqual(resp.read(), png_bytes)
                self.assertEqual(srv.requests, ["/icons/demo.png"])
                with self.assertRaises(urllib.error.HTTPError) as ctx:
                    urllib.request.urlopen(f"{srv.base_url}/missing.png", timeout=5)  # nosec B310
                ctx.exception.close()

    def test_is_verified_badge_candidate_rejects_unverified_copr_button_and_matches_badge(self) -> None:
        """Verify badge candidate matching ignores action buttons and matches verified widgets."""
        # Negative: action button whose tooltip contains "unverified-copr" or "verified-copr"
        self.assertFalse(
            is_verified_badge_candidate(
                "GtkButton",
                ["text-button", "rpmx-btn"],
                "Remove unverified-copr",
                "Remove",
                "",
                "Remove",
            )
        )
        self.assertFalse(
            is_verified_badge_candidate(
                "GtkButton",
                ["text-button", "rpmx-btn"],
                "Remove verified-copr",
                "Remove",
                "",
                "Remove",
            )
        )
        self.assertFalse(
            is_verified_badge_candidate(
                "GtkLabel",
                ["title"],
                "",
                "unverified-copr",
                "",
                "unverified-copr",
            )
        )
        # Positive: real verified symbol widget and legacy pill detection
        self.assertTrue(
            is_verified_badge_candidate(
                "GtkImage",
                ["rpmx-verified-badge"],
                "Verified package",
                "Verified",
                "Verified publisher",
                "",
            )
        )
        self.assertTrue(
            is_verified_badge_candidate(
                "GtkLabel",
                ["pill"],
                "",
                "Verified",
                "",
                "Verified",
            )
        )

    def test_filter_real_layout_findings_ignores_1px_headerbar_and_overlay_only(self) -> None:
        """Verify layout finding filter drops 1px headerbar and overlay noise while keeping real bugs."""
        audit = {
            "findings": [
                {
                    "check": "overlapping_siblings",
                    "type": "AdwBreakpointBin",
                    "evidence": {"parent_type": "GtkOverlay"},
                },
                {
                    "check": "overlapping_siblings",
                    "type": "AdwDialog",
                    "evidence": {"parent_type": "AdwDialogHost", "other": {"type": "AdwBin"}},
                },
                {
                    "check": "overlapping_siblings",
                    "type": "GtkBox",
                    "evidence": {"parent_type": "AdwDialogHost", "other": {"type": "AdwBin"}},
                },
                {
                    "check": "outside_parent",
                    "type": "AdwHeaderBar",
                    "evidence": {
                        "fully_outside": False,
                        "overflow_px": {"top": 0.0, "bottom": 0.0, "left": 1.0, "right": 1.0},
                    },
                },
                {
                    "check": "outside_parent",
                    "type": "AdwHeaderBar",
                    "evidence": {
                        "fully_outside": False,
                        "overflow_px": {"top": 0.0, "bottom": 0.0, "left": 2.0, "right": 0.0},
                    },
                },
                {
                    "check": "outside_parent",
                    "type": "GtkButton",
                    "evidence": {
                        "fully_outside": False,
                        "overflow_px": {"top": 0.0, "bottom": 0.0, "left": 1.0, "right": 0.0},
                    },
                },
            ]
        }
        real = filter_real_layout_findings(audit)
        self.assertEqual(len(real), 3)
        self.assertEqual(real[0]["check"], "overlapping_siblings")
        self.assertEqual(real[0]["type"], "GtkBox")
        self.assertEqual(real[1]["type"], "AdwHeaderBar")
        self.assertEqual(real[1]["evidence"]["overflow_px"]["left"], 2.0)
        self.assertEqual(real[2]["type"], "GtkButton")

    def test_skip_if_pending_impl_gate_flag(self) -> None:
        """Verify RPMX_E2E_SKIP_PENDING toggles is_pending_impl_skipped accurately."""
        old = os.environ.get("RPMX_E2E_SKIP_PENDING")
        try:
            os.environ.pop("RPMX_E2E_SKIP_PENDING", None)
            self.assertFalse(is_pending_impl_skipped())
            os.environ["RPMX_E2E_SKIP_PENDING"] = "0"
            self.assertFalse(is_pending_impl_skipped())
            os.environ["RPMX_E2E_SKIP_PENDING"] = "1"
            self.assertTrue(is_pending_impl_skipped())
        finally:
            if old is None:
                os.environ.pop("RPMX_E2E_SKIP_PENDING", None)
            else:
                os.environ["RPMX_E2E_SKIP_PENDING"] = old

    def _build_valid_r1_r3_repo_fixture(self, root: Path, env: IsolatedEnv) -> tuple[Path, Path]:
        """Create a complete valid repo fixture for R1 contribution and R3 release validators."""
        root.mkdir(parents=True, exist_ok=True)
        for rel in (
            "crates/rpmx-core/src/adapter/mod.rs",
            "crates/rpmx-core/src/platform/diagnostics.rs",
            "crates/rpmx/src/main.rs",
            "crates/rpmx-gui/src/ui/theme/themes.rs",
            "assets/app/icon.svg",
            "packaging/rpm/build-vendor-tarball.sh",
        ):
            p = root / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text("placeholder\n", encoding="utf-8")

        (root / "LICENSE-MIT").write_text("MIT License text\n", encoding="utf-8")
        (root / "LICENSE-APACHE").write_text("Apache-2.0 License text\n", encoding="utf-8")
        (root / "Cargo.toml").write_text(
            '[workspace]\nmembers = ["crates/rpmx-core", "crates/rpmx", "crates/rpmx-gui"]\n\n'
            '[workspace.package]\nversion = "0.1.0"\nedition = "2024"\nrust-version = "1.93"\n'
            'license = "MIT OR Apache-2.0"\n',
            encoding="utf-8",
        )
        (root / "deny.toml").write_text(
            "[advisories]\nignore = []\n\n"
            "[licenses]\n"
            'allow = ["MIT", "Apache-2.0", "Apache-2.0 WITH LLVM-exception", "Unicode-3.0"]\n\n'
            "[bans]\nwildcards = \"deny\"\n\n"
            "[sources]\nunknown-registry = \"deny\"\nunknown-git = \"deny\"\n",
            encoding="utf-8",
        )
        (root / "cliff.toml").write_text(
            '[git]\nconventional_commits = true\ncommit_parsers = [\n'
            '  { message = "^feat", group = "Features" },\n'
            '  { message = "^fix", group = "Bug Fixes" },\n'
            '  { message = "^refactor", group = "Refactoring" },\n'
            ']\n',
            encoding="utf-8",
        )
        (root / "README.md").write_text(
            "# YAPA\n\nRun `rpmx config get system.zypp.max_concurrent_connections`.\n"
            "See [Contributing](CONTRIBUTING.md) and [Events](docs/specs/events.md).\n",
            encoding="utf-8",
        )
        (root / "CONTRIBUTING.md").write_text(
            "# Contributing\n\n"
            "Deps: `gtk4-devel` `libadwaita-devel` `pkgconf`.\n"
            "Run `MOCK_BACKEND` tests and `tests/e2e/` suite.\n"
            "Run `cargo clippy -p rpmx-gui --no-default-features -- -D warnings`.\n"
            "Commits: `feat(scope): ...`, `fix(scope): ...`, `refactor(scope): ...`.\n"
            "See [AGENTS.md](AGENTS.md), [GEMINI.md](GEMINI.md), [DESIGN.md](docs/design/DESIGN.md), [Journal](docs/operations/journal.md).\n",
            encoding="utf-8",
        )
        (root / "AGENTS.md").write_text(
            "# AGENTS\n\n"
            "Never commit directly to `main`; use a topic branch.\n"
            "`cargo clippy -p rpmx-gui --no-default-features -- -D warnings`\n"
            "Update [docs/operations/journal.md](docs/operations/journal.md).\n",
            encoding="utf-8",
        )
        (root / "GEMINI.md").write_text("# GEMINI\n\nSee [docs/operations/journal.md](docs/operations/journal.md).\n", encoding="utf-8")

        docs_dir = root / "docs"
        arch_dir = docs_dir / "architecture"
        design_dir = docs_dir / "design"
        ops_dir = docs_dir / "operations"
        specs_dir = docs_dir / "specs"
        for d in (arch_dir, design_dir, ops_dir, specs_dir):
            d.mkdir(parents=True, exist_ok=True)
        (arch_dir / "PLAN.md").write_text("# PLAN\n\nSee [DESIGN.md](../design/DESIGN.md).\n", encoding="utf-8")
        (design_dir / "DESIGN.md").write_text("# DESIGN\n\nSee [assets/app/icon.svg](../../assets/app/icon.svg).\n", encoding="utf-8")
        (specs_dir / "events.md").write_text("# Events\n", encoding="utf-8")
        (ops_dir / "journal.md").write_text("# Journal\n", encoding="utf-8")
        (arch_dir / "adapters.md").write_text("# Adapters\n", encoding="utf-8")
        (specs_dir / "uninstall-and-elevation-spec.md").write_text("# Spec\n", encoding="utf-8")
        (arch_dir / "architecture.md").write_text(
            "# Architecture\n\n"
            "pkexec /usr/bin/rpmx --elevated-worker --system --yes install|remove|rollback --from tarball\n"
            "See [Polkit](../../packaging/policies/io.github.aka_0x4C3DD.rpmx.policy).\n",
            encoding="utf-8",
        )
        (ops_dir / "release-checklist.md").write_text(
            "# Release Checklist\n\n"
            "- [ ] Run `rpmx config get system.zypp.max_concurrent_connections`\n"
            "- [ ] Verified on Fedora and openSUSE Leap 16.0\n"
            "- [ ] COPR and OBS steps skip cleanly when secrets are unset.\n",
            encoding="utf-8",
        )

        gh_dir = root / ".github"
        tpl_dir = gh_dir / "ISSUE_TEMPLATE"
        wf_dir = gh_dir / "workflows"
        tpl_dir.mkdir(parents=True, exist_ok=True)
        wf_dir.mkdir(parents=True, exist_ok=True)
        (gh_dir / "PULL_REQUEST_TEMPLATE.md").write_text(
            "## Verification Checklist\n"
            "- [ ] `cargo fmt --all -- --check`\n"
            "- [ ] `cargo clippy --workspace --all-targets --all-features -- -D warnings`\n"
            "- [ ] `cargo clippy -p rpmx --no-default-features -- -D warnings`\n"
            "- [ ] `cargo clippy -p rpmx-gui --no-default-features -- -D warnings`\n"
            "- [ ] `cargo test --workspace --all-features`\n"
            "- [ ] `cargo test -p rpmx-core --no-default-features`\n"
            "- [ ] `cargo-deny --offline --all-features check`\n"
            "- [ ] MSRV `1.93.0`\n",
            encoding="utf-8",
        )
        (tpl_dir / "config.yml").write_text("blank_issues_enabled: false\n", encoding="utf-8")
        (tpl_dir / "bug_report.yml").write_text(
            'name: Bug Report\nlabels: ["bug"]\nbody:\n'
            '  - type: markdown\n    attributes:\n      value: |\n        Attach `rpmx-diagnostics.md`.\n'
            '  - type: input\n    id: rpmx_version\n    validations:\n      required: true\n'
            '  - type: input\n    id: distro\n    validations:\n      required: true\n'
            '  - type: textarea\n    id: diagnostics\n',
            encoding="utf-8",
        )
        (tpl_dir / "feature_request.yml").write_text(
            'name: Feature Request\nlabels: ["enhancement"]\nbody:\n'
            '  - type: input\n    id: rpmx_version\n'
            '  - type: textarea\n    id: proposal\n',
            encoding="utf-8",
        )
        (tpl_dir / "feedback.yml").write_text(
            'name: Feedback\nlabels: ["feedback"]\nbody:\n'
            '  - type: input\n    id: rpmx_version\n'
            '  - type: textarea\n    id: feedback\n',
            encoding="utf-8",
        )
        (wf_dir / "release.yml").write_text(
            "name: Release\n"
            "steps:\n"
            "  - run: git-cliff --config cliff.toml\n"
            "  - run: cp LICENSE-MIT LICENSE-APACHE /tmp/pkg/\n"
            "  - run: tar -czf yapa-cli-${TAG}-linux-${ARCH}.tar.gz .\n"
            "  - run: tar -czf yapa-gui-${TAG}-linux-${ARCH}.tar.gz .\n"
            "  - run: sha256sum yapa-* > SHA256SUMS.txt\n"
            '  - env:\n      COPR_CONFIG: ${{ secrets.COPR_CONFIG }}\n    run: echo "skipping COPR"\n'
            '  - env:\n      OBS_USER: ${{ secrets.OBS_USER }}\n    run: echo "skipping openSUSE OBS"\n',
            encoding="utf-8",
        )

        polkit_dir = root / "packaging" / "policies"
        desktop_dir = root / "packaging" / "desktop"
        rpm_dir = root / "packaging" / "rpm"
        fp_dir = root / "packaging" / "flatpak"
        for d in (polkit_dir, desktop_dir, rpm_dir, fp_dir):
            d.mkdir(parents=True, exist_ok=True)

        (polkit_dir / "io.github.aka_0x4C3DD.rpmx.policy").write_text(
            '<?xml version="1.0" encoding="UTF-8"?>\n'
            '<policyconfig>\n'
            '  <action id="io.github.aka_0x4C3DD.rpmx.pkexec">\n'
            '    <defaults><allow_any>no</allow_any><allow_inactive>no</allow_inactive>'
            '<allow_active>auth_admin_keep</allow_active></defaults>\n'
            '    <annotate key="org.freedesktop.policykit.exec.path">/usr/bin/rpmx</annotate>\n'
            '    <annotate key="org.freedesktop.policykit.exec.argv1">--elevated-worker</annotate>\n'
            '  </action>\n'
            '</policyconfig>\n',
            encoding="utf-8",
        )
        (desktop_dir / "io.github.aka_0x4C3DD.rpmx.metainfo.xml").write_text(
            '<?xml version="1.0" encoding="UTF-8"?>\n'
            '<component type="desktop-application">\n'
            '  <id>io.github.aka_0x4C3DD.rpmx</id>\n'
            '  <metadata_license>MIT</metadata_license>\n'
            '  <project_license>MIT OR Apache-2.0</project_license>\n'
            '  <name>YAPA</name>\n'
            '  <summary>Yet Another Package management Application</summary>\n'
            '  <description><p>Unified package manager for Fedora and openSUSE.</p></description>\n'
            '  <launchable type="desktop-id">io.github.aka_0x4C3DD.rpmx.desktop</launchable>\n'
            '  <url type="homepage">https://github.com/aka-0x4C3DD/rpmx</url>\n'
            '  <content_rating type="oars-1.1" />\n'
            '  <releases>\n'
            '    <release version="0.1.0" date="2026-12-06">\n'
            '      <description><p>Initial YAPA GUI release.</p></description>\n'
            '    </release>\n'
            '  </releases>\n'
            '</component>\n',
            encoding="utf-8",
        )
        (desktop_dir / "io.github.aka_0x4C3DD.rpmx.desktop").write_text(
            "[Desktop Entry]\nType=Application\nName=YAPA\nExec=rpmx-gui %U\n"
            "Icon=io.github.aka_0x4C3DD.rpmx\nCategories=System;PackageManager;GTK;\n",
            encoding="utf-8",
        )
        (rpm_dir / "rpmx.spec").write_text(
            "Name: yapa\nVersion: 0.1.0\nLicense: MIT OR Apache-2.0\n"
            "Source0: https://example.org/v%{version}/rpmx-%{version}.tar.gz\n"
            "%files -n yapa-cli\n%license LICENSE-MIT LICENSE-APACHE\n%{_bindir}/rpmx\n"
            "%files -n yapa-gui\n%license LICENSE-MIT LICENSE-APACHE\n%{_bindir}/rpmx\n%{_bindir}/rpmx-gui\n"
            "%{_datadir}/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy\n"
            "%changelog\n* Sun Dec 06 2026 aka-0x4C3DD <noreply@github.com> - 0.1.0-1\n- Release\n",
            encoding="utf-8",
        )
        (fp_dir / "io.github.aka_0x4C3DD.rpmx.yml").write_text(
            "id: io.github.aka_0x4C3DD.rpmx\n"
            "finish-args:\n  - --socket=wayland\n"
            "modules:\n  - name: yapa-rpmx\n    build-commands:\n"
            "      - install -Dm644 LICENSE-MIT /app/share/licenses/io.github.aka_0x4C3DD.rpmx/LICENSE-MIT\n"
            "      - install -Dm644 LICENSE-APACHE /app/share/licenses/io.github.aka_0x4C3DD.rpmx/LICENSE-APACHE\n"
            "    sources:\n      - type: git\n        tag: v0.1.0\n",
            encoding="utf-8",
        )

        mock_rpmx = env.make_mock_rpmx(
            """#!/bin/sh
key=""
for a in "$@"; do key="$a"; done
echo '{"event":"v1","ts":"2026-12-06T12:00:00Z","type":"start","command":"config","dry_run":false,"elevated":false}'
if [ "$key" = "system.zypp.max_concurrent_connections" ]; then
  echo '{"event":"v1","ts":"2026-12-06T12:00:00Z","type":"item","kind":"config-entry","data":{"key":"system.zypp.max_concurrent_connections","value":"5"}}'
  echo '{"event":"v1","ts":"2026-12-06T12:00:00Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}'
  exit 0
fi
echo '{"event":"v1","ts":"2026-12-06T12:00:00Z","type":"error","code":"unknown_key","message":"unknown configuration key"}'
echo '{"event":"v1","ts":"2026-12-06T12:00:00Z","type":"done","ok":false,"exit_code":2,"staged":false,"reboot_required":false}'
exit 2
""",
            name="mock-rpmx-config",
        )
        return root, mock_rpmx

    def test_validate_contribution_docs_accepts_valid_fixture_and_catches_faults(self) -> None:
        """Verify contribution doc validator passes valid repos and flags doc/template regressions."""
        with IsolatedEnv() as env:
            repo, mock_rpmx = self._build_valid_r1_r3_repo_fixture(env.root / "r1_repo", env)
            self.assertEqual(
                validate_contribution_docs(repo, rpmx_bin=mock_rpmx, check_live_binaries=True),
                [],
            )

            # 1) Broken relative link
            bad1 = env.root / "r1_bad_link"
            shutil.copytree(repo, bad1)
            (bad1 / "CONTRIBUTING.md").write_text(
                (bad1 / "CONTRIBUTING.md").read_text(encoding="utf-8") + "\n[Missing](docs/missing.md)\n",
                encoding="utf-8",
            )
            self.assertTrue(
                any("docs/missing.md" in v for v in validate_contribution_docs(bad1, check_live_binaries=False))
            )

            # 2) Stale ref( in CONTRIBUTING.md
            bad2 = env.root / "r1_bad_ref"
            shutil.copytree(repo, bad2)
            (bad2 / "CONTRIBUTING.md").write_text(
                (bad2 / "CONTRIBUTING.md").read_text(encoding="utf-8").replace("refactor(", "ref("),
                encoding="utf-8",
            )
            self.assertTrue(
                any("ref(" in v for v in validate_contribution_docs(bad2, check_live_binaries=False))
            )

            # 3) Stale downloads.zypp_max_concurrent_connections & live non-zero exit
            bad3 = env.root / "r1_bad_zypp"
            shutil.copytree(repo, bad3)
            (bad3 / "docs" / "operations" / "release-checklist.md").write_text(
                (bad3 / "docs" / "operations" / "release-checklist.md")
                .read_text(encoding="utf-8")
                .replace("system.zypp.max_concurrent_connections", "downloads.zypp_max_concurrent_connections"),
                encoding="utf-8",
            )
            v3 = validate_contribution_docs(bad3, rpmx_bin=mock_rpmx, check_live_binaries=True)
            self.assertTrue(any("downloads.zypp_max_concurrent_connections" in v for v in v3), v3)
            self.assertTrue(any("exited 2" in v for v in v3), v3)

            # 4) Missing rpmx-gui --no-default-features in PR template & AGENTS & CONTRIBUTING
            bad4 = env.root / "r1_bad_gui_clippy"
            shutil.copytree(repo, bad4)
            for rel in (".github/PULL_REQUEST_TEMPLATE.md", "CONTRIBUTING.md", "AGENTS.md"):
                p = bad4 / rel
                p.write_text(
                    p.read_text(encoding="utf-8").replace(
                        "cargo clippy -p rpmx-gui --no-default-features -- -D warnings", ""
                    ),
                    encoding="utf-8",
                )
            v4 = validate_contribution_docs(bad4, check_live_binaries=False)
            self.assertGreaterEqual(len([v for v in v4 if "rpmx-gui --no-default-features" in v]), 3, v4)

            # 5) Missing rollback in docs/architecture/architecture.md
            bad5 = env.root / "r1_bad_arch"
            shutil.copytree(repo, bad5)
            (bad5 / "docs" / "architecture" / "architecture.md").write_text(
                (bad5 / "docs" / "architecture" / "architecture.md")
                .read_text(encoding="utf-8")
                .replace("install|remove|rollback", "install|remove"),
                encoding="utf-8",
            )
            self.assertTrue(
                any("rollback" in v for v in validate_contribution_docs(bad5, check_live_binaries=False))
            )

            # 6) Issue template fault: diagnostics leaked to feature_request + missing rpmx-diagnostics.md
            bad6 = env.root / "r1_bad_issues"
            shutil.copytree(repo, bad6)
            (bad6 / ".github" / "ISSUE_TEMPLATE" / "feature_request.yml").write_text(
                'name: Feature\nlabels: ["enhancement"]\nbody:\n  - type: textarea\n    id: diagnostics\n',
                encoding="utf-8",
            )
            (bad6 / ".github" / "ISSUE_TEMPLATE" / "bug_report.yml").write_text(
                (bad6 / ".github" / "ISSUE_TEMPLATE" / "bug_report.yml")
                .read_text(encoding="utf-8")
                .replace("rpmx-diagnostics.md", "report.md"),
                encoding="utf-8",
            )
            v6 = validate_contribution_docs(bad6, check_live_binaries=False)
            self.assertTrue(any("feature_request.yml" in v and "diagnostics" in v for v in v6), v6)
            self.assertTrue(any("rpmx-diagnostics.md" in v for v in v6), v6)

    def test_validate_release_and_license_metadata_accepts_valid_fixture_and_catches_faults(self) -> None:
        """Verify release metadata validator accepts valid repos and catches license/spec drift."""
        with IsolatedEnv() as env:
            repo, _ = self._build_valid_r1_r3_repo_fixture(env.root / "r3_repo", env)
            self.assertEqual(
                validate_release_and_license_metadata(repo, run_external_validators=True),
                [],
            )

            # 1) Hardcoded cli-v%{version} Source0 in rpmx.spec
            bad1 = env.root / "r3_bad_spec"
            shutil.copytree(repo, bad1)
            (bad1 / "packaging" / "rpm" / "rpmx.spec").write_text(
                (bad1 / "packaging" / "rpm" / "rpmx.spec")
                .read_text(encoding="utf-8")
                .replace("v%{version}", "cli-v%{version}"),
                encoding="utf-8",
            )
            v1 = validate_release_and_license_metadata(bad1, run_external_validators=False)
            self.assertTrue(any("Source0" in v for v in v1), v1)

            # 2) Missing Flatpak license install
            bad2 = env.root / "r3_bad_flatpak"
            shutil.copytree(repo, bad2)
            fp = bad2 / "packaging" / "flatpak" / "io.github.aka_0x4C3DD.rpmx.yml"
            fp.write_text(
                "\n".join(
                    ln for ln in fp.read_text(encoding="utf-8").splitlines() if "LICENSE-APACHE" not in ln
                )
                + "\n",
                encoding="utf-8",
            )
            v2 = validate_release_and_license_metadata(bad2, run_external_validators=False)
            self.assertTrue(any("LICENSE-APACHE" in v and "Flatpak" in v for v in v2), v2)

            # 3) Wrong Cargo.toml license and missing %license in %files -n yapa-gui
            bad3 = env.root / "r3_bad_lic"
            shutil.copytree(repo, bad3)
            (bad3 / "Cargo.toml").write_text(
                (bad3 / "Cargo.toml").read_text(encoding="utf-8").replace("MIT OR Apache-2.0", "GPL-3.0"),
                encoding="utf-8",
            )
            spec_p = bad3 / "packaging" / "rpm" / "rpmx.spec"
            spec_p.write_text(
                spec_p.read_text(encoding="utf-8").replace(
                    "%files -n yapa-gui\n%license LICENSE-MIT LICENSE-APACHE\n",
                    "%files -n yapa-gui\n",
                ),
                encoding="utf-8",
            )
            v3 = validate_release_and_license_metadata(bad3, run_external_validators=False)
            self.assertTrue(any("Cargo.toml" in v for v in v3), v3)
            self.assertTrue(any("yapa-gui" in v and "%license" in v for v in v3), v3)

    def test_validate_contribution_docs_regression_edge_cases(self) -> None:
        """Verify doc validator handles exit-15 config keys, markdown stripping, and YAML comments."""
        with IsolatedEnv() as env:
            repo, _ = self._build_valid_r1_r3_repo_fixture(env.root / "r1_edge", env)

            # 1) Historical reference in docs/operations/journal.md & `rpmx config get --help` + angle-bracket link + wrapped architecture.md
            (repo / "README.md").write_text(
                (repo / "README.md").read_text(encoding="utf-8") + "\nSee [Arch](<docs/architecture/architecture.md>).\n",
                encoding="utf-8",
            )
            (repo / "docs" / "operations" / "journal.md").write_text(
                "# Journal\n\nPreviously fixed `downloads.zypp_max_concurrent_connections` in release-checklist.\n"
                "Check `rpmx config get --help` and [Arch](<../architecture/architecture.md>).\n",
                encoding="utf-8",
            )
            (repo / "docs" / "architecture" / "architecture.md").write_text(
                "# Architecture\n\n"
                "pkexec /usr/bin/rpmx --elevated-worker --system --yes\n"
                "install|remove|rollback --from tarball\n"
                "See [Polkit](../../packaging/policies/io.github.aka_0x4C3DD.rpmx.policy).\n",
                encoding="utf-8",
            )
            # 2) Mock rpmx returning exit 15 (NotFound / config_key_not_found) on non-openSUSE host
            mock_exit15 = env.make_mock_rpmx(
                """#!/bin/sh
key=""
for a in "$@"; do key="$a"; done
echo '{"event":"v1","ts":"2026-12-06T12:00:00Z","type":"start","command":"config","dry_run":false,"elevated":false}'
if [ "$key" = "system.zypp.max_concurrent_connections" ]; then
  echo '{"event":"v1","ts":"2026-12-06T12:00:00Z","type":"error","code":"config_key_not_found","message":"missing zypp.conf"}'
  echo '{"event":"v1","ts":"2026-12-06T12:00:00Z","type":"done","ok":false,"exit_code":15,"staged":false,"reboot_required":false}'
  exit 15
fi
echo '{"event":"v1","ts":"2026-12-06T12:00:00Z","type":"error","code":"unknown_key","message":"unknown configuration key"}'
echo '{"event":"v1","ts":"2026-12-06T12:00:00Z","type":"done","ok":false,"exit_code":2,"staged":false,"reboot_required":false}'
exit 2
""",
                name="mock-rpmx-zypp-15",
            )
            self.assertEqual(
                validate_contribution_docs(repo, rpmx_bin=mock_exit15, check_live_binaries=True),
                [],
            )

            # Exit 2 (`unknown_key`) for system.zypp.max_concurrent_connections MUST be rejected
            mock_exit2 = env.make_mock_rpmx(
                """#!/bin/sh
echo '{"event":"v1","ts":"2026-12-06T12:00:00Z","type":"start","command":"config","dry_run":false,"elevated":false}'
echo '{"event":"v1","ts":"2026-12-06T12:00:00Z","type":"error","code":"unknown_key","message":"unknown configuration key"}'
echo '{"event":"v1","ts":"2026-12-06T12:00:00Z","type":"done","ok":false,"exit_code":2,"staged":false,"reboot_required":false}'
exit 2
""",
                name="mock-rpmx-zypp-2",
            )
            v_exit2 = validate_contribution_docs(repo, rpmx_bin=mock_exit2, check_live_binaries=True)
            self.assertTrue(any("exited 2" in v for v in v_exit2), v_exit2)

            # 3) _strip_markdown_code handles double-backtick spans & non-closing fences
            md_sample = (
                "Inline: `` `foo` [bad_inline](missing4.md) ``.\n\n"
                "````markdown\n"
                "``` not-a-closing-fence\n"
                "[inside_4tick](missing5.md)\n"
                "```\n"
                "[still_inside](missing6.md)\n"
                "````\n"
                "[Real](docs/specs/events.md)\n"
            )
            stripped = _strip_markdown_code(md_sample)
            self.assertNotIn("missing4.md", stripped)
            self.assertNotIn("missing5.md", stripped)
            self.assertNotIn("missing6.md", stripped)
            self.assertIn("docs/specs/events.md", stripped)

            # 4) _parse_issue_template_yaml handles inline `#` comments & indent-0 body items
            parsed_cfg = _parse_issue_template_yaml("blank_issues_enabled: false # disallow blank\n")
            self.assertIs(parsed_cfg.get("blank_issues_enabled"), False)
            parsed_tpl = _parse_issue_template_yaml(
                'name: Bug # title\nlabels: ["bug"] # label\nbody:\n'
                "- type: input\n  id: rpmx_version\n  validations:\n    required: true # must provide\n"
                "- type: textarea\n  id: diagnostics\n"
            )
            self.assertEqual(parsed_tpl["labels"], ["bug"])
            self.assertEqual(len(parsed_tpl["body"]), 2)
            self.assertIs(parsed_tpl["body"][0].get("validations.required"), True)
            self.assertEqual(parsed_tpl["body"][1].get("id"), "diagnostics")

    def test_validate_release_metadata_regression_edge_cases(self) -> None:
        """Verify release metadata validator handles multiline licenses and catches workflow gaps."""
        with IsolatedEnv() as env:
            repo, _ = self._build_valid_r1_r3_repo_fixture(env.root / "r3_edge", env)

            # Separate %license lines + space-padded `Dec  6 2026` must pass
            (repo / "packaging" / "rpm" / "rpmx.spec").write_text(
                "Name: yapa\nVersion: 0.1.0\nLicense: MIT OR Apache-2.0\n"
                "Source0: https://example.org/v%{version}/rpmx-%{version}.tar.gz\n"
                "%files -n yapa-cli\n%license LICENSE-MIT\n%license LICENSE-APACHE\n%{_bindir}/rpmx\n"
                "%files -n yapa-gui\n%license LICENSE-MIT\n%license LICENSE-APACHE\n"
                "%{_bindir}/rpmx\n%{_bindir}/rpmx-gui\n"
                "%{_datadir}/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy\n"
                "%changelog\n* Sun Dec  6 2026 aka-0x4C3DD <noreply@github.com> - 0.1.0-1\n- Release\n",
                encoding="utf-8",
            )
            # Flatpak comments + backslash-continued install lines must pass
            (repo / "packaging" / "flatpak" / "io.github.aka_0x4C3DD.rpmx.yml").write_text(
                "id: io.github.aka_0x4C3DD.rpmx\n"
                "# Security: never expose --filesystem=home\n"
                "finish-args:\n  - --socket=wayland\n"
                "modules:\n  - name: yapa-rpmx\n    build-commands:\n"
                "      - |\n"
                "        install -Dm644 LICENSE-MIT \\\n"
                "          /app/share/licenses/io.github.aka_0x4C3DD.rpmx/LICENSE-MIT\n"
                "      - |\n"
                "        install -Dm644 LICENSE-APACHE \\\n"
                "          /app/share/licenses/io.github.aka_0x4C3DD.rpmx/LICENSE-APACHE\n"
                "    sources:\n      - type: git\n        tag: v0.1.0 # release tag\n",
                encoding="utf-8",
            )
            self.assertEqual(
                validate_release_and_license_metadata(repo, run_external_validators=False),
                [],
            )

            # Bogus Source0 `gui-v%{version}` (not unified `v%{version}`) must fail
            bad_src0 = env.root / "r3_bad_src0"
            shutil.copytree(repo, bad_src0)
            (bad_src0 / "packaging" / "rpm" / "rpmx.spec").write_text(
                (bad_src0 / "packaging" / "rpm" / "rpmx.spec")
                .read_text(encoding="utf-8")
                .replace("v%{version}", "gui-v%{version}"),
                encoding="utf-8",
            )
            self.assertTrue(
                any("Source0" in v for v in validate_release_and_license_metadata(bad_src0, run_external_validators=False))
            )

            # Removing `%{_bindir}/rpmx` from %files -n yapa-gui while keeping `%{_bindir}/rpmx-gui` must fail
            bad_gui_cli = env.root / "r3_bad_gui_cli"
            shutil.copytree(repo, bad_gui_cli)
            spec_gui = bad_gui_cli / "packaging" / "rpm" / "rpmx.spec"
            spec_gui.write_text(
                spec_gui.read_text(encoding="utf-8").replace("%{_bindir}/rpmx\n%{_bindir}/rpmx-gui\n", "%{_bindir}/rpmx-gui\n"),
                encoding="utf-8",
            )
            v_gui_cli = validate_release_and_license_metadata(bad_gui_cli, run_external_validators=False)
            self.assertTrue(any("%{_bindir}/rpmx`" in v for v in v_gui_cli), v_gui_cli)

            # Adding `Requires: rpmx` to %package -n yapa-gui must fail
            bad_gui_req = env.root / "r3_bad_gui_req"
            shutil.copytree(repo, bad_gui_req)
            spec_req = bad_gui_req / "packaging" / "rpm" / "rpmx.spec"
            spec_req.write_text(
                spec_req.read_text(encoding="utf-8")
                .replace("v%{version}", "v%{upstream_version}")
                .replace("%files -n yapa-cli\n", "%package -n yapa-gui\nRequires: rpmx = %{version}-%{release}\n%files -n yapa-cli\n"),
                encoding="utf-8",
            )
            v_gui_req = validate_release_and_license_metadata(bad_gui_req, run_external_validators=False)
            self.assertEqual(len(v_gui_req), 1, v_gui_req)
            self.assertTrue(any("yapa-gui" in v and "Requires" in v for v in v_gui_req), v_gui_req)

            # release.yml with cliff.toml but missing git-cliff invocation, plus build-flatpak missing LICENSE-*
            bad_rel = env.root / "r3_bad_rel"
            shutil.copytree(repo, bad_rel)
            (bad_rel / ".github" / "workflows" / "release.yml").write_text(
                "name: Release\n"
                "jobs:\n"
                "  verify-and-source:\n"
                "    steps:\n"
                "      - run: echo cliff.toml\n"
                "      - run: cp LICENSE-MIT LICENSE-APACHE /tmp/pkg/\n"
                "      - run: tar -czf yapa-cli-${TAG}-linux-${ARCH}.tar.gz .\n"
                "      - run: tar -czf yapa-gui-${TAG}-linux-${ARCH}.tar.gz .\n"
                "      - run: sha256sum yapa-* > SHA256SUMS.txt\n"
                "  build-flatpak:\n"
                "    steps:\n"
                "      - run: echo build flatpak without licenses\n"
                "  publish:\n"
                "    steps:\n"
                '      - env:\n          COPR_CONFIG: ${{ secrets.COPR_CONFIG }}\n        run: echo "skipping COPR"\n'
                '      - env:\n          OBS_USER: ${{ secrets.OBS_USER }}\n        run: echo "skipping openSUSE OBS"\n',
                encoding="utf-8",
            )
            v_rel = validate_release_and_license_metadata(bad_rel, run_external_validators=False)
            self.assertTrue(any("git-cliff" in v for v in v_rel), v_rel)
            self.assertTrue(any("build-flatpak" in v for v in v_rel), v_rel)

    def test_isolate_no_browser_xdg_sets_isolation_without_clobbering_path(self) -> None:
        """Verify isolate_no_browser_xdg isolates portal/browser handlers without altering PATH."""
        with IsolatedEnv() as env:
            overrides = isolate_no_browser_xdg(env)
            self.assertEqual(overrides["ADW_DISABLE_PORTAL"], "1")
            self.assertNotIn("PATH", overrides)
            self.assertTrue((env.xdg_config / "mimeapps.list").is_file())
            self.assertTrue((env.xdg_data / "applications" / "no-browser.desktop").is_file())
            xdg_dirs = Path(overrides["XDG_DATA_DIRS"])
            self.assertTrue((xdg_dirs / "applications").is_dir())
            self.assertEqual(list((xdg_dirs / "applications").iterdir()), [])

    def test_strip_mermaid_arrows_and_validate_mermaid_block(self) -> None:
        """Verify Mermaid arrow stripping and syntax validation accept valid blocks and reject broken ones."""
        cases = [
            ("A-->B", "A B"),
            ("A-.->B", "A B"),
            ("A==>B", "A B"),
            ("A-->>B", "A B"),
            ("A->B", "A B"),
            ("A<--B", "A B"),
            ("A<---B", "A B"),
            ("A<--.B", "A B"),
            ("A<-=B", "A B"),
            ("A<-B", "A<-B"),
            ("A---B", "A---B"),
            ('<div id="x">', '<div id="x">'),
            ("A<-->B", "A >B"),
        ]
        for raw, expected in cases:
            with self.subTest(raw=raw):
                self.assertEqual(_strip_mermaid_arrows(raw), expected)

        valid_flowchart = (
            "flowchart LR\n"
            "  A[Start] --> B(Middle)\n"
            "  B -.-> C{Check}\n"
            "  C ==> D[End]\n"
            "  D <-- E\n"
            "  E <--- F\n"
            "  F <--. G\n"
            '  G["text (with) [brackets]"] -> H\n'
        )
        _validate_mermaid_block(valid_flowchart, 1)

        valid_seq = (
            "sequenceDiagram\n"
            "  Client->>Server: Request\n"
            "  Server-->>Client: Response\n"
        )
        _validate_mermaid_block(valid_seq, 2)

        invalid_blocks = [
            "flowchart LR\n  A[unclosed --> B\n",
            "flowchart LR\n  A(unclosed --> B\n",
            "flowchart LR\n  A{unclosed --> B\n",
            "flowchart LR\n  A) --> B\n",
            'flowchart LR\n  A["unclosed --> B\n',
        ]
        for idx, block in enumerate(invalid_blocks, start=1):
            with self.subTest(invalid_block=idx):
                with self.assertRaises(AssertionError):
                    _validate_mermaid_block(block, idx)


if __name__ == "__main__":
    unittest.main()
