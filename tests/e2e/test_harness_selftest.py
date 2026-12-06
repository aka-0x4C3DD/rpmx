"""Harness & validator self-tests (`scripts/run-e2e-suite.sh --self-test`).

Proves that `harness.py` validators reject non-compliant binaries (no false
positives) and accept compliant binaries (no false negatives), and that
workspace isolation and fixture generators work reliably.
"""

from __future__ import annotations

import gzip
import os
import shutil
import tarfile
import tempfile
import unittest
import urllib.error
import urllib.request
import xml.etree.ElementTree as ET
from pathlib import Path

from tests.e2e.harness import (
    IsolatedEnv,
    MockIconServer,
    assert_gui_verified_symbol_contract,
    assert_text_verified_badge,
    assert_verified_field,
    filter_real_layout_findings,
    is_pending_impl_skipped,
    is_verified_badge_candidate,
    make_valid_png_bytes,
    validate_readme_and_svgs,
    validate_v1_ndjson,
    write_cached_icon,
    write_custom_gtk4_theme,
    write_desktop_entry,
)


class TestHarnessSelfTest(unittest.TestCase):
    def test_compliant_mock_rpmx_passes_v1_and_verified_assertions(self) -> None:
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
        with self.assertRaises(AssertionError):
            assert_verified_field({"name": "pkg", "verified": None}, None)
        with self.assertRaises(AssertionError):
            assert_verified_field({"name": "pkg"}, True)
        with self.assertRaises(AssertionError):
            assert_verified_field({"name": "pkg", "verified": "true"}, True)

    def test_rejects_false_positive_text_verified_badge(self) -> None:
        bad_stdout = "copr-tool  1.0  Third-party [verified]\n"
        with self.assertRaises(AssertionError):
            assert_text_verified_badge(bad_stdout, "copr-tool", False)
        missing_badge_stdout = "ripgrep  14.1.1  Official\n"
        with self.assertRaises(AssertionError):
            assert_text_verified_badge(missing_badge_stdout, "ripgrep", True)

    def test_rejects_substring_bypass_in_text_verified_badge(self) -> None:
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
            root_xml = ET.fromstring(xml_path.read_text(encoding="utf-8"))
            self.assertEqual(root_xml.findtext(".//id"), "org.mozilla.firefox")
            self.assertEqual(
                root_xml.find('.//value[@key="flathub::verification::verified"]').text,
                "true",
            )
            with gzip.open(gz_path, "rt", encoding="utf-8") as gz:
                root_gz = ET.fromstring(gz.read())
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
        assets = root / "assets"
        assets.mkdir(parents=True, exist_ok=True)
        (assets / "icon.svg").write_text(
            '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128"><rect width="128" height="128"/></svg>\n',
            encoding="utf-8",
        )
        (assets / "banner.svg").write_text(
            '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 800 200">'
            "<defs><style>@keyframes pulse { 0% { opacity: 0.5; } 100% { opacity: 1; } }</style></defs>"
            '<rect width="800" height="200"/>'
            "</svg>\n",
            encoding="utf-8",
        )
        (assets / "architecture.svg").write_text(
            '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 800 300">'
            '<circle cx="50" cy="50" r="10"><animate attributeName="r" from="8" to="12" dur="2s" repeatCount="indefinite"/></circle>'
            "</svg>\n",
            encoding="utf-8",
        )
        (root / "README.md").write_text(
            "# YAPA\n\n"
            "[Overview](#overview) • [Configuration](#configuration)\n\n"
            "![Banner](assets/banner.svg)\n"
            "![Arch](assets/architecture.svg)\n"
            '<img src="assets/icon.svg" alt="YAPA"/>\n\n'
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
            'priority = ["native", "flatpak", "copr", "obs", "cargo-binstall", "github-releases", "appimage", "tarball"]\n'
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
echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"config-entry","data":{{"key":"sources.priority","value":"native,flatpak,copr,obs,cargo-binstall,github-releases,appimage,tarball"}}}}'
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
        with IsolatedEnv() as env:
            repo = env.root / "repo"
            rbin, gbin = self._build_valid_doc_fixture(repo, env)
            res = validate_readme_and_svgs(repo, rpmx_bin=rbin, rpmx_gui_bin=gbin)
            self.assertEqual(res["svg_count"], 3)
            self.assertEqual(res["mermaid_count"], 2)
            self.assertTrue(res["dynamic_svgs"]["banner.svg"])
            self.assertTrue(res["dynamic_svgs"]["architecture.svg"])

    def test_validate_readme_and_svgs_rejects_broken_links_and_anchors(self) -> None:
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
        with IsolatedEnv() as env:
            repo = env.root / "repo"
            rbin, gbin = self._build_valid_doc_fixture(repo, env)
            banner = repo / "assets" / "banner.svg"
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
                with urllib.request.urlopen(f"{srv.base_url}/icons/demo.png", timeout=5) as resp:
                    self.assertEqual(resp.status, 200)
                    self.assertEqual(resp.read(), png_bytes)
                self.assertEqual(srv.requests, ["/icons/demo.png"])
                with self.assertRaises(urllib.error.HTTPError) as ctx:
                    urllib.request.urlopen(f"{srv.base_url}/missing.png", timeout=5)
                ctx.exception.close()

    def test_is_verified_badge_candidate_rejects_unverified_copr_button_and_matches_badge(self) -> None:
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
        audit = {
            "findings": [
                {
                    "check": "overlapping_siblings",
                    "type": "AdwBreakpointBin",
                    "evidence": {"parent_type": "GtkOverlay"},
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
        self.assertEqual(len(real), 2)
        self.assertEqual(real[0]["type"], "AdwHeaderBar")
        self.assertEqual(real[0]["evidence"]["overflow_px"]["left"], 2.0)
        self.assertEqual(real[1]["type"], "GtkButton")

    def test_skip_if_pending_impl_gate_flag(self) -> None:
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


if __name__ == "__main__":
    unittest.main()
