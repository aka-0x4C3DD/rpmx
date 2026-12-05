"""Harness & validator self-tests (`scripts/run-e2e-suite.sh --self-test`).

Proves that `harness.py` validators reject non-compliant binaries (no false
positives) and accept compliant binaries (no false negatives), and that
workspace isolation and fixture generators work reliably.
"""

from __future__ import annotations

import gzip
import os
import tarfile
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path

from tests.e2e.harness import (
    IsolatedEnv,
    assert_text_verified_badge,
    assert_verified_field,
    validate_v1_ndjson,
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


if __name__ == "__main__":
    unittest.main()
