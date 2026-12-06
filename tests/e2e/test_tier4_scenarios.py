"""Tier 4 Real-World Application Scenarios (S1–S15 from TEST_INFRA.md)."""

from __future__ import annotations

import hashlib
import os
import stat
import subprocess
import time
import unittest
import urllib.parse

from tests.e2e.harness import (
    PROJECT_ROOT,
    GtkMcpSession,
    IsolatedEnv,
    MockIconServer,
    _parse_issue_template_yaml,
    assert_gui_verified_symbol_contract,
    assert_text_verified_badge,
    assert_verified_field,
    filter_real_layout_findings,
    find_hero_image_via_mcp,
    inspect_button_layouts_via_mcp,
    inspect_package_row_via_mcp,
    is_pending_impl_skipped,
    isolate_no_browser_xdg,
    make_valid_png_bytes,
    open_feedback_dialog_via_mcp,
    skip_if_pending_impl,
    validate_contribution_docs,
    validate_readme_and_svgs,
    validate_release_and_license_metadata,
    write_cached_icon,
    write_custom_gtk4_theme,
    write_desktop_entry,
)
from tests.e2e.test_tier1_docs_feedback_release import (
    _find_dialog_buttons,
    _write_gui_feedback_mock_cli,
)
from tests.e2e.test_tier1_gui_polish import _write_gui_mock_cli


class TestTier4RealWorldScenarios(unittest.TestCase):
    def test_s1_silverblue_user_lifecycle_search_layer_offline_rollback_copr_gated(self) -> None:
        """Scenario 1: Fedora Silverblue user searches Firefox, checks Copr gated, stages layered install, checks updates offline, removes missing -> 15, rolls back by tx_id."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.write_config(
                '[sources]\nenabled = ["native", "flatpak", "copr"]\n\n[behavior]\noffline = false\n'
            )
            env.write_appstream_xml(
                "flathub",
                [{"id": "org.mozilla.firefox", "name": "Firefox", "verified": True}],
                gzipped=True,
            )
            env.install_standard_mocks(
                ["rpm-ostree", "flatpak", "curl", "pkexec"],
                {
                    "rpm_ostree": {
                        "status_json": {
                            "deployments": [
                                {
                                    "id": "deploy-41-current",
                                    "version": "41.20241101.0",
                                    "booted": True,
                                    "timestamp": 1730460000,
                                    "requested-packages": ["htop"],
                                    "requested-local-packages": [],
                                    "requested-local-fileoverride-packages": [],
                                },
                                {
                                    "id": "deploy-41-previous",
                                    "version": "41.20241025.0",
                                    "booted": False,
                                    "timestamp": 1729850000,
                                    "requested-packages": [],
                                    "requested-local-packages": [],
                                    "requested-local-fileoverride-packages": [],
                                },
                            ]
                        },
                        "check_stdout": "Version: 41.20241110.0\n",
                        "check_exit": 0,
                        "uninstall_exit": 1,
                        "uninstall_stderr": "error: Package 'notlayered' is not currently requested\n",
                    },
                    "flatpak": {
                        "search_rows": [
                            {
                                "id": "org.mozilla.firefox",
                                "name": "Firefox",
                                "version": "132.0",
                                "summary": "Web Browser",
                                "remotes": "fedora,flathub",
                            },
                            {
                                "id": "org.mozilla.Firefox",
                                "name": "Firefox (Fedora)",
                                "version": "132.0",
                                "summary": "Fedora build",
                                "remotes": "fedora",
                            },
                        ]
                    },
                },
            )

            # 1) Detect immutable Silverblue & verify Copr gated
            det = env.run_rpmx(["--output", "json", "detect"], extra_env={"RPMX_OSTREE_BOOTED": "1"})
            self.assertEqual(det.returncode, 0)
            self.assertTrue(det.item_data("distro")[0]["is_immutable"])

            srcs = env.run_rpmx(["--output", "json", "sources", "list"], extra_env={"RPMX_OSTREE_BOOTED": "1"})
            self.assertEqual(srcs.returncode, 0)
            self.assertEqual([s for s in srcs.item_data("source") if s.get("source") == "copr"], [])

            # 2) Search Firefox (Flathub verified vs Fedora-only unverified)
            srch = env.run_rpmx(["--output", "json", "search", "firefox"], extra_env={"RPMX_OSTREE_BOOTED": "1"})
            self.assertEqual(srch.returncode, 0)
            by_id = {p["name"]: p for p in srch.item_data("package")}
            assert_verified_field(by_id["org.mozilla.firefox"], True)
            self.assertNotEqual(by_id["org.mozilla.Firefox"].get("verified"), True)

            # 3) Two-phase layered install
            plan_in = env.run_rpmx(["--output", "json", "install", "vim"], extra_env={"RPMX_OSTREE_BOOTED": "1"})
            self.assertEqual(plan_in.returncode, 10)
            self.assertTrue(plan_in.confirm_event()["reboot_required"])
            app_in = env.run_rpmx(["--output", "json", "--yes", "install", "vim"], extra_env={"RPMX_OSTREE_BOOTED": "1"})
            self.assertEqual(app_in.returncode, 0)
            self.assertTrue(app_in.done_event()["staged"])

            # 4) Switch offline -> check updates uses -C/--cache-only
            env.write_config('[sources]\nenabled = ["native", "flatpak"]\n\n[behavior]\noffline = true\n')
            env.clear_invocations()
            upd = env.run_rpmx(["--output", "json", "list", "--updates"], extra_env={"RPMX_OSTREE_BOOTED": "1"})
            self.assertEqual(upd.returncode, 0)
            ro_args = env.read_invocations("rpm-ostree")[-1]["argv"]
            self.assertTrue(any(f in ro_args for f in ("-C", "--cache-only", "--cacheonly")))

            # 5) Unlayered remove plan -> exit 15
            rm_miss = env.run_rpmx(["--output", "json", "remove", "notlayered"], extra_env={"RPMX_OSTREE_BOOTED": "1"})
            self.assertEqual(rm_miss.returncode, 15)

            # 6) History rollback_id -> plan & apply rollback
            hist = env.run_rpmx(["--output", "json", "history"], extra_env={"RPMX_OSTREE_BOOTED": "1"})
            self.assertEqual(hist.returncode, 0)
            rids = [e["rollback_id"] for e in hist.item_data("history-entry") if e.get("rollback_id")]
            self.assertTrue(rids)
            rb = env.run_rpmx(["--output", "json", "--yes", "rollback", rids[0]], extra_env={"RPMX_OSTREE_BOOTED": "1"})
            self.assertEqual(rb.returncode, 0)
            self.assertTrue(rb.done_event()["staged"])

    def test_s2_microos_aeon_user_lifecycle_official_vs_obs_and_single_id_rollback(self) -> None:
        """Scenario 2: openSUSE MicroOS/Aeon user searches official vs OBS, gets UnsupportedOp on sources add, upgrades offline, inspects single-ID history, plans & applies rollback."""
        with IsolatedEnv("opensuse-microos") as env:
            env.write_config('[sources]\nenabled = ["native", "obs"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(
                ["transactional-update", "zypper", "snapper", "curl", "pkexec"],
                {
                    "zypper": {
                        "repos": [
                            {"alias": "repo-oss", "url": "https://download.opensuse.org/tumbleweed/repo/oss/"},
                            {"alias": "obs-home", "url": "https://download.opensuse.org/repositories/home:/alice/openSUSE_Tumbleweed/"},
                        ],
                        "solvables": [
                            {"name": "neovim", "repository": "repo-oss", "summary": "Official editor"},
                            {"name": "alice-tool", "repository": "obs-home", "summary": "Community OBS"},
                        ],
                    },
                    "snapper": {
                        "rows": [
                            {"id": "0", "type": "single", "description": "current"},
                            {"id": "11", "type": "pre", "description": "zypp(transactional-update)"},
                            {"id": "12", "type": "post", "pre": "11", "description": "after"},
                        ]
                    },
                },
            )
            srch = env.run_rpmx(["--output", "json", "search", "tool"])
            self.assertEqual(srch.returncode, 0)
            by_name = {(p["source"], p["name"]): p for p in srch.item_data("package")}
            assert_verified_field(by_name[("native", "neovim")], True)
            assert_verified_field(by_name[("obs", "alice-tool")], False)

            repo_err = env.run_rpmx(["--output", "json", "sources", "add", "extra", "https://example.invalid/repo"])
            self.assertEqual(repo_err.returncode, 1)

            env.clear_invocations()
            upg_plan = env.run_rpmx(["--output", "json", "upgrade"])
            self.assertEqual(upg_plan.returncode, 10)
            self.assertIn("--no-refresh", env.read_invocations("zypper")[-1]["argv"])

            hist = env.run_rpmx(["--output", "json", "history"])
            self.assertEqual(hist.returncode, 0)
            entry12 = [e for e in hist.item_data("history-entry") if e["id"] == "12"][0]
            self.assertEqual(entry12["rollback_id"], "12")

            self.assertEqual(env.run_rpmx(["--output", "json", "rollback", "12"]).returncode, 10)
            rb = env.run_rpmx(["--output", "json", "--yes", "rollback", "12"])
            self.assertEqual(rb.returncode, 0)
            self.assertTrue(rb.done_event()["staged"])
            self.assertEqual(env.read_invocations("transactional-update")[-1]["argv"], ["--non-interactive", "rollback", "12"])

    def test_s3_system_tarball_split_state_0555_pkexec_uid_and_delete_data_refusal(self) -> None:
        """Scenario 3: System tarball install + umask 0077 + 0o555 split-state read-only query + PKEXEC_UID isolation + --delete-data refusal + rollback."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(["rpm-ostree", "pkexec"])
            tb_v1, sha_v1 = env.make_fhs_tarball("v1/demotool-1.0.tar.gz", bin_name="demotool", bin_content="#!/bin/sh\necho v1\n")
            tb_v2, sha_v2 = env.make_fhs_tarball("v2/demotool-1.0.tar.gz", bin_name="demotool", bin_content="#!/bin/sh\necho v2\n")

            i1 = env.run_rpmx(
                ["--output", "json", "--system", "--yes", "install", "--from", "tarball", "--sha256", sha_v1, str(tb_v1)],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
                umask=0o077,
            )
            self.assertEqual(i1.returncode, 0)
            i2 = env.run_rpmx(
                ["--output", "json", "--system", "--yes", "install", "--from", "tarball", "--sha256", sha_v2, str(tb_v2)],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(i2.returncode, 0)

            self.assertEqual(stat.S_IMODE(env.system_db.parent.stat().st_mode), 0o755)
            self.assertEqual(stat.S_IMODE(env.system_db.stat().st_mode), 0o644)

            os.chmod(env.system_db, 0o444)
            os.chmod(env.system_db.parent, 0o555)
            try:
                self.assertEqual(
                    env.run_rpmx(["--output", "json", "--system", "list", "--installed"], extra_env={"RPMX_OSTREE_BOOTED": "1"}).returncode,
                    0,
                )
                self.assertEqual(
                    env.run_rpmx(["--output", "json", "history"], extra_env={"RPMX_OSTREE_BOOTED": "1"}).returncode,
                    0,
                )
                # PKEXEC_UID user write guard
                self.assertNotEqual(
                    env.run_rpmx(
                        ["--output", "json", "--user", "--yes", "install", "--from", "tarball", str(tb_v1)],
                        include_user_db=False,
                        extra_env={"RPMX_OSTREE_BOOTED": "1", "RPMX_ASSUME_ROOT": "1", "PKEXEC_UID": "1000"},
                    ).returncode,
                    0,
                )
                # --delete-data refused on --system
                self.assertEqual(
                    env.run_rpmx(
                        ["--output", "json", "--system", "--yes", "remove", "--from", "tarball", "--delete-data", "demotool"],
                        extra_env={"RPMX_OSTREE_BOOTED": "1"},
                    ).returncode,
                    1,
                )
            finally:
                os.chmod(env.system_db.parent, 0o755)
                os.chmod(env.system_db, 0o644)

            # Rollback v2 -> v1 via elevated-worker
            rb = env.run_rpmx(
                ["--output", "json", "--system", "--yes", "rollback", "--from", "tarball"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(rb.returncode, 0)
            self.assertIn("echo v1", (env.system_prefix / "bin" / "demotool").read_text(encoding="utf-8"))

    def test_s4_fedora_workstation_mixed_search_official_vs_third_party_text_and_json(self) -> None:
        """Scenario 4: Fedora Workstation mixed search comparing official fedora/updates vs copr vs rpmfusion vs appimage/tarball/cargo-binstall/github-releases."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config(
                '[sources]\nenabled = ["native", "copr", "appimage", "tarball", "cargo-binstall", "github-releases"]\n'
            )
            env.install_standard_mocks(
                ["dnf5", "curl", "cargo-binstall"],
                {
                    "dnf5": {
                        "search_rows": [
                            {"name": "ripgrep", "summary": "Official ripgrep", "repoid": "fedora"},
                            {"name": "ffmpeg-free", "summary": "Official updates", "repoid": "updates"},
                            {"name": "rpmfusion-pkg", "summary": "RPMFusion", "repoid": "rpmfusion-free"},
                        ],
                        "copr_list": [],
                    },
                    "curl": {
                        "routes": {
                            "project/search": {
                                "items": [{"full_name": "atim/ripgrep-copr", "description": "COPR pkg"}]
                            },
                            "/crates?": {
                                "crates": [{"id": "ripgrep-crate", "max_stable_version": "14.1.1", "description": "Crate"}]
                            },
                            "search/repositories": {
                                "items": [{"full_name": "BurntSushi/ripgrep", "description": "GitHub release"}]
                            },
                        }
                    },
                },
            )
            ai = env.make_appimage("RipgrepApp-1.0.AppImage")
            self.assertEqual(
                env.run_rpmx(
                    ["--output", "json", "--yes", "install", "--from", "appimage", str(ai)],
                    extra_env={"RPMX_OSTREE_BOOTED": "0"},
                ).returncode,
                0,
            )
            tb, _ = env.make_fhs_tarball("ripgrep-tar-1.0.tar.gz", bin_name="ripgrep-tar")
            self.assertEqual(
                env.run_rpmx(
                    ["--output", "json", "--user", "--yes", "install", "--from", "tarball", str(tb)],
                    extra_env={"RPMX_OSTREE_BOOTED": "0"},
                ).returncode,
                0,
            )

            res_json = env.run_rpmx(
                ["--output", "json", "search", "ripgrep"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res_json.returncode, 0)
            by_name = {p["name"]: p for p in res_json.item_data("package")}
            assert_verified_field(by_name["ripgrep"], True)
            assert_verified_field(by_name["ffmpeg-free"], True)
            assert_verified_field(by_name["rpmfusion-pkg"], False)
            assert_verified_field(by_name["atim/ripgrep-copr"], False)
            assert_verified_field(by_name["ripgrep-crate"], False)
            assert_verified_field(by_name["BurntSushi/ripgrep"], False)
            assert_verified_field(by_name["RipgrepApp-1.0"], False)
            assert_verified_field(by_name["ripgrep-tar-1.0"], False)

            res_text = env.run_rpmx(
                ["--output", "text", "search", "ripgrep"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res_text.returncode, 0)
            assert_text_verified_badge(res_text.stdout, "ripgrep", True)
            assert_text_verified_badge(res_text.stdout, "ffmpeg-free", True)
            assert_text_verified_badge(res_text.stdout, "rpmfusion-pkg", False)
            assert_text_verified_badge(res_text.stdout, "atim/ripgrep-copr", False)
            assert_text_verified_badge(res_text.stdout, "ripgrep-crate", False)
            assert_text_verified_badge(res_text.stdout, "BurntSushi/ripgrep", False)
            assert_text_verified_badge(res_text.stdout, "RipgrepApp-1.0", False)
            assert_text_verified_badge(res_text.stdout, "ripgrep-tar-1.0", False)

    def test_s5_opensuse_leap16_cdn_and_codecs_vs_obs_offline_degradation(self) -> None:
        """Scenario 5: openSUSE Leap 16.0 (cdn.opensuse.org RIS + codecs) vs OBS /repositories/ search + offline degradation."""
        with IsolatedEnv("opensuse-leap-15.6") as env:
            env.write_config('[sources]\nenabled = ["native"]\n\n[behavior]\noffline = false\n')
            env.install_standard_mocks(
                ["zypper"],
                {
                    "zypper": {
                        "repos": [
                            {"alias": "openSUSE:repo-oss", "url": "https://cdn.opensuse.org/distribution/leap/16.0/repo/oss/"},
                            {"alias": "openSUSE:repo-openh264", "url": "https://codecs.opensuse.org/openh264/openSUSE_Leap/"},
                            {"alias": "obs-community", "url": "https://download.opensuse.org/repositories/home:/obsuser/16.0/"},
                        ],
                        "solvables": [
                            {"name": "ripgrep", "repository": "openSUSE:repo-oss", "summary": "Official Leap 16"},
                            {"name": "openh264", "repository": "openSUSE:repo-openh264", "summary": "Official codec"},
                            {"name": "obs-app", "repository": "obs-community", "summary": "OBS community"},
                        ],
                    }
                },
            )
            online = env.run_rpmx(["--output", "json", "search", "pkg"])
            self.assertEqual(online.returncode, 0)
            by_name = {p["name"]: p for p in online.item_data("package")}
            assert_verified_field(by_name["ripgrep"], True)
            assert_verified_field(by_name["openh264"], True)
            assert_verified_field(by_name["obs-app"], False)

            # Degrade offline with failing lr
            env.write_config('[sources]\nenabled = ["native"]\n\n[behavior]\noffline = true\n')
            env.set_scenario(
                {
                    "zypper": {
                        "lr_exit": 1,
                        "solvables": [{"name": "ripgrep", "repository": "openSUSE:repo-oss", "summary": "Cached"}],
                    }
                }
            )
            offline = env.run_rpmx(["--output", "json", "search", "ripgrep"])
            self.assertEqual(offline.returncode, 0)
            assert_verified_field(offline.item_data("package")[0], None)

    def test_s6_flatpak_multi_remote_collision_offline_gz_vs_missing_appstream(self) -> None:
        """Scenario 6: Flatpak multi-remote collision (org.mozilla.firefox on fedora,flathub vs org.mozilla.Firefox on fedora only) offline."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["flatpak"]\n\n[behavior]\noffline = true\n')
            env.write_appstream_xml(
                "flathub",
                [
                    {"id": "org.mozilla.firefox", "name": "Firefox", "verified": True},
                    {"id": "org.mozilla.Firefox", "name": "Firefox Fedora", "verified": True},
                ],
                gzipped=True,
            )
            env.install_standard_mocks(
                ["dnf5", "flatpak"],
                {
                    "flatpak": {
                        "search_rows": [
                            {
                                "id": "org.mozilla.firefox",
                                "name": "Firefox",
                                "version": "132.0",
                                "summary": "Flathub verified",
                                "remotes": "fedora,flathub",
                            },
                            {
                                "id": "org.mozilla.Firefox",
                                "name": "Firefox",
                                "version": "132.0",
                                "summary": "Fedora remote only",
                                "remotes": "fedora",
                            },
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "--from", "flatpak", "firefox"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            by_id = {p["name"]: p for p in res.item_data("package")}
            assert_verified_field(by_id["org.mozilla.firefox"], True)
            self.assertNotEqual(by_id["org.mozilla.Firefox"].get("verified"), True)

            # Remove flathub AppStream -> offline missing cache degrades gracefully to omitted
            import shutil

            shutil.rmtree(env.xdg_data / "flatpak")
            res2 = env.run_rpmx(
                ["--output", "json", "search", "--from", "flatpak", "firefox"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res2.returncode, 0)
            for p in res2.item_data("package"):
                assert_verified_field(p, None)

    def test_s7_rpmx_gui_browse_and_updates_flow_via_rpmx_cli_bin_and_atspi(self) -> None:
        """Scenario 7: rpmx-gui --check-updates, --offline, --headless-smoke, and live GTK4 AT-SPI pill verification."""
        with IsolatedEnv() as env:
            cli = env.make_mock_rpmx(
                """#!/bin/sh
cmd=""
for a in "$@"; do
  case "$a" in
    detect|list|sources|history|search) cmd="$a"; break ;;
  esac
done
case "$cmd" in
  detect)
    echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"start","command":"detect","dry_run":false,"elevated":false}'
    echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"distro","data":{"id":"fedora","name":"Fedora Linux","family":"fedora","package_manager":"dnf5","upgrade_mode":"upgrade","is_immutable":false}}'
    echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}'
    ;;
  list)
    echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"start","command":"list","dry_run":false,"elevated":false}'
    echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"package","data":{"name":"org.mozilla.firefox","version":"132.0","source":"flatpak","installed":true,"summary":"Web Browser","verified":true}}'
    echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"package","data":{"name":"copr-tool","version":"1.0","source":"copr","installed":true,"summary":"COPR app","verified":false}}'
    echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"package","data":{"name":"offline-pkg","version":"2.0","source":"native","installed":true,"summary":"Unknown metadata"}}'
    echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}'
    ;;
  *)
    echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"start","command":"'"$cmd"'","dry_run":false,"elevated":false}'
    echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}'
    ;;
esac
"""
            )
            cu = env.run_rpmx_gui(["--check-updates", "--offline"], extra_env={"RPMX_CLI_BIN": str(cli)})
            self.assertEqual(cu.returncode, 0)
            self.assertIn("3 updates available.", cu.stdout)

            if env.has_display():
                hs = env.run_rpmx_gui(["--headless-smoke", "--offline", "--tab", "browse"], extra_env={"RPMX_CLI_BIN": str(cli)})
                self.assertEqual(hs.returncode, 0)

            if not is_pending_impl_skipped() and GtkMcpSession.is_available():
                with GtkMcpSession(
                    env,
                    ["--offline", "--tab", "installed"],
                    extra_env={"RPMX_CLI_BIN": str(cli)},
                ) as mcp:
                    ff = inspect_package_row_via_mcp(mcp, "flatpak", "org.mozilla.firefox")
                    cp = inspect_package_row_via_mcp(mcp, "copr", "copr-tool")
                    op = inspect_package_row_via_mcp(mcp, "native", "offline-pkg")
                    assert_gui_verified_symbol_contract(
                        ff["row_texts"], verified_widget=ff["verified_widget"], expect_verified=True
                    )
                    assert_gui_verified_symbol_contract(
                        cp["row_texts"], verified_widget=cp["verified_widget"], expect_verified=False
                    )
                    assert_gui_verified_symbol_contract(
                        op["row_texts"], verified_widget=op["verified_widget"], expect_verified=False
                    )
            elif env.atspi_available():
                rows = env.inspect_gui_rows_via_atspi(
                    tab="installed",
                    target_names=("org.mozilla.firefox", "copr-tool", "offline-pkg"),
                    extra_env={"RPMX_CLI_BIN": str(cli)},
                )
                if is_pending_impl_skipped():
                    self.assertTrue(
                        any("verified" in l.lower() for l in rows["org.mozilla.firefox"]),
                        f"Expected verified pill or symbol on verified row, got {rows['org.mozilla.firefox']!r}",
                    )
                else:
                    self.assertFalse(
                        any(l.lower() in ("verified", "[verified]") for l in rows["org.mozilla.firefox"]),
                        f"Legacy Verified pill must be removed under F1, got {rows['org.mozilla.firefox']!r}",
                    )
                    self.assertTrue(
                        any("verified" in l.lower() for l in rows["org.mozilla.firefox"]),
                        f"Expected verified symbol a11y label on verified row, got {rows['org.mozilla.firefox']!r}",
                    )
                self.assertFalse(any(l.lower() in ("verified", "[verified]") for l in rows["copr-tool"]))
                self.assertFalse(any(l.lower() in ("verified", "[verified]") for l in rows["offline-pkg"]))

    def test_s8_unprivileged_user_delete_data_lifecycle_across_all_four_providers(self) -> None:
        """Scenario 8: Unprivileged user --delete-data across flatpak --user, appimage, tarball --user, github-releases preserving config/state/dotfolders."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5", "flatpak", "curl"])
            # Pre-populate config, state, and dotfolder that MUST survive
            for app in ("MyAppImage", "mytar", "myrepo"):
                for preserve in (env.xdg_config / app, env.xdg_state / app, env.home_dir / f".{app}"):
                    preserve.mkdir(parents=True, exist_ok=True)
                    (preserve / "keep.txt").write_text("precious", encoding="utf-8")
                for clean in (env.xdg_data / app, env.xdg_cache / app):
                    clean.mkdir(parents=True, exist_ok=True)
                    (clean / "cache.bin").write_text("trash", encoding="utf-8")

            # 1) AppImage
            ai = env.make_appimage("MyAppImage-1.0.AppImage")
            self.assertEqual(
                env.run_rpmx(["--output", "json", "--yes", "install", "--from", "appimage", str(ai)], extra_env={"RPMX_OSTREE_BOOTED": "0"}).returncode,
                0,
            )
            self.assertEqual(
                env.run_rpmx(["--output", "json", "--yes", "remove", "--from", "appimage", "--delete-data", "MyAppImage-1.0"], extra_env={"RPMX_OSTREE_BOOTED": "0"}).returncode,
                0,
            )

            # 2) Tarball --user
            tb, _ = env.make_fhs_tarball("mytar-1.0.tar.gz", bin_name="mytar")
            self.assertEqual(
                env.run_rpmx(["--output", "json", "--user", "--yes", "install", "--from", "tarball", str(tb)], extra_env={"RPMX_OSTREE_BOOTED": "0"}).returncode,
                0,
            )
            self.assertEqual(
                env.run_rpmx(["--output", "json", "--user", "--yes", "remove", "--from", "tarball", "--delete-data", "mytar"], extra_env={"RPMX_OSTREE_BOOTED": "0"}).returncode,
                0,
            )

            # 3) GitHub Releases
            gh_ai = env.make_appimage("myrepo-1.0.AppImage")
            gh_bytes = gh_ai.read_bytes()
            sha = hashlib.sha256(gh_bytes).hexdigest()
            env.set_scenario(
                {
                    "curl": {
                        "routes": {
                            "repos/org/myrepo/releases/latest": {
                                "tag_name": "v1.0.0",
                                "assets": [{"name": "myrepo-1.0-x86_64.AppImage", "browser_download_url": "https://github.com/org/myrepo/releases/download/v1.0.0/myrepo.AppImage", "size": len(gh_bytes)}],
                            },
                            "myrepo.AppImage": gh_ai.read_text(encoding="utf-8"),
                        }
                    }
                }
            )
            self.assertEqual(
                env.run_rpmx(["--output", "json", "--yes", "install", "--from", "github-releases", "--sha256", sha, "org/myrepo"], extra_env={"RPMX_OSTREE_BOOTED": "0"}).returncode,
                0,
            )
            self.assertEqual(
                env.run_rpmx(["--output", "json", "--yes", "remove", "--from", "github-releases", "--delete-data", "org/myrepo"], extra_env={"RPMX_OSTREE_BOOTED": "0"}).returncode,
                0,
            )

            # 4) Flatpak --user
            self.assertEqual(
                env.run_rpmx(["--output", "json", "--user", "--yes", "remove", "--from", "flatpak", "--delete-data", "org.example.MyApp"], extra_env={"RPMX_OSTREE_BOOTED": "0"}).returncode,
                0,
            )
            self.assertIn("--delete-data", env.read_invocations("flatpak")[-1]["argv"])

            for app in ("MyAppImage", "mytar", "myrepo"):
                self.assertFalse((env.xdg_data / app).exists())
                self.assertFalse((env.xdg_cache / app).exists())
                self.assertTrue((env.xdg_config / app / "keep.txt").is_file())
                self.assertTrue((env.xdg_state / app / "keep.txt").is_file())
                self.assertTrue((env.home_dir / f".{app}" / "keep.txt").is_file())

    def test_s9_graceful_offline_and_degraded_metadata_storm(self) -> None:
        """Scenario 9: Network/API curl fails, corrupt AppStream .xml.gz, dnf5 -C uncached, rpm-ostree missing uninstall."""
        # Part A: Workstation offline storm
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native", "flatpak"]\n\n[behavior]\noffline = true\n')
            env.write_appstream_xml("flathub", [], gzipped=True, corrupt=True)
            env.install_standard_mocks(
                ["dnf5", "flatpak", "curl"],
                {
                    "dnf5": {
                        "search_rows": [{"name": "ripgrep", "summary": "Cached RPM"}],
                        "offline_repoquery_exit": 1,
                    },
                    "flatpak": {
                        "search_rows": [{"id": "org.mozilla.firefox", "name": "Firefox", "remotes": "flathub"}]
                    },
                    "curl": {"fail_all": True},
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "ripgrep"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            pkgs = res.item_data("package")
            self.assertEqual(len(pkgs), 2)
            for p in pkgs:
                assert_verified_field(p, None)

        # Part B: Silverblue offline uninstall missing -> exit 15
        with IsolatedEnv("fedora-41-silverblue") as env2:
            env2.write_config('[sources]\nenabled = ["native", "flatpak"]\n\n[behavior]\noffline = true\n')
            env2.install_standard_mocks(
                ["rpm-ostree", "flatpak"],
                {
                    "rpm_ostree": {
                        "status_json": {"deployments": [{"id": "d1", "version": "41", "booted": True, "requested-packages": []}]},
                        "uninstall_exit": 1,
                        "uninstall_stderr": "error: Package 'ghost' is not currently requested\n",
                    }
                },
            )
            rm = env2.run_rpmx(
                ["--output", "json", "--yes", "remove", "ghost"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(rm.returncode, 15)

    @skip_if_pending_impl("M2", "End-to-end GUI polish, custom theme & full-color icon lifecycle pending M1+M2")
    def test_s10_end_to_end_gui_polish_custom_theme_and_full_color_icon_lifecycle(self) -> None:
        """Scenario 10: Desktop 1280x800 -> custom theme & OS logo -> verified symbol -> full-color icons -> 360px narrow reflow -> --reset-cache -> Preferences."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[ui]\ntheme = "system"\n[downloads]\nicons = true\n[behavior]\noffline = false\n')
            write_custom_gtk4_theme(
                env,
                accent_hex="#e01b24",
                bg_hex="#141820",
                icon_theme_name="s10-custom-theme",
                include_addon_symbolic=False,
                distro_logos=("distributor-logo-fedora", "fedora-logo-icon"),
            )
            icons_64 = env.xdg_data / "flatpak" / "appstream" / "flathub" / "x86_64" / "active" / "icons" / "64x64"
            write_cached_icon(icons_64, "org.mozilla.firefox.png", fmt="png")
            hicolor_apps = env.xdg_data / "icons" / "hicolor" / "scalable" / "apps"
            write_cached_icon(hicolor_apps, "org.gnome.Calculator.svg", fmt="svg")
            write_desktop_entry(env, "org.gnome.Calculator", "Calculator", "org.gnome.Calculator")

            png_bytes = make_valid_png_bytes(64, 64)
            with MockIconServer({"/remote-s10.png": (png_bytes, "image/png")}) as srv:
                env.write_mock(
                    "curl",
                    f'out=""\nprev=""\nfor a in "$@"; do\n  if [ "$prev" = "-o" ] || [ "$prev" = "--output" ]; then out="$a"; fi\n  prev="$a"\ndone\nexec "{os.sys.executable}" -c "import urllib.request; data=urllib.request.urlopen(\'{srv.base_url}/remote-s10.png\').read(); open(\'$out\', \'wb\').write(data)"\n',
                )
                env.write_appstream_xml(
                    "flathub",
                    [
                        {
                            "id": "org.mozilla.firefox",
                            "name": "Firefox",
                            "verified": True,
                            "icons": [{"type": "cached", "width": 64, "height": 64, "value": "org.mozilla.firefox.png"}],
                        },
                        {
                            "id": "org.example.RemoteS10",
                            "name": "Remote S10",
                            "icons": [{"type": "remote", "value": "https://mock.local/remote-s10.png"}],
                        },
                    ],
                )
                cli = _write_gui_mock_cli(
                    env,
                    distro_id="fedora",
                    distro_logo="fedora-logo-icon",
                    packages=[
                        {"name": "org.mozilla.firefox", "version": "132.0", "source": "flatpak", "installed": True, "summary": "Web", "verified": True},
                        {"name": "org.gnome.Calculator", "version": "47.0", "source": "native", "installed": True, "summary": "Calc", "verified": True},
                        {"name": "org.example.RemoteS10", "version": "1.0", "source": "flatpak", "installed": True, "summary": "Remote"},
                        {"name": "copr-cli-tool", "version": "0.9", "source": "copr", "installed": True, "summary": "CLI", "verified": False},
                    ],
                )

                # 1) Dashboard + 1280x800 single-line buttons + OS logo + System theme adherence
                with GtkMcpSession(
                    env,
                    ["--tab", "dashboard"],
                    extra_env={"RPMX_CLI_BIN": str(cli), "PATH": f"{env.mock_dir}:{os.environ.get('PATH', '')}"},
                    isolate_gsettings=True,
                ) as mcp:
                    mcp.resize_window(1280, 800)
                    self.assertNotEqual(mcp.inspect_settings().get("gtk", {}).get("gtk-icon-theme-name"), "Adwaita")
                    self.assertNotIn(
                        "rpmx-custom-accent",
                        mcp.inspect_style({"type_name": "AdwApplicationWindow"}).get("css_classes", []),
                    )
                    hero = find_hero_image_via_mcp(mcp)
                    self.assertNotEqual(hero.get("icon-name"), "emblem-system-symbolic")
                    btns = inspect_button_layouts_via_mcp(mcp, ("System Upgrade", "Check Updates", "Browse Packages"))
                    for lbl, info in btns.items():
                        self.assertLessEqual(info["allocation"].get("height", 999), 44, lbl)
                    # Narrow reflow <=360px
                    win_narrow = mcp.resize_window(340)
                    self.assertLessEqual(win_narrow["width"], 360)
                    audit = mcp.audit_layout(checks=["outside_parent", "overlapping_siblings"])
                    self.assertEqual(filter_real_layout_findings(audit), [], audit)

                # 2) Installed: verified symbols, full-color icons, CLI symbolic fallback, remote cache
                with GtkMcpSession(
                    env,
                    ["--tab", "installed"],
                    extra_env={"RPMX_CLI_BIN": str(cli), "PATH": f"{env.mock_dir}:{os.environ.get('PATH', '')}"},
                    isolate_gsettings=True,
                ) as mcp:
                    ff = inspect_package_row_via_mcp(mcp, "flatpak", "org.mozilla.firefox")
                    assert_gui_verified_symbol_contract(
                        ff["row_texts"], verified_widget=ff["verified_widget"], expect_verified=True
                    )
                    self.assertIn(ff["package_icon"].get("storage-type"), ("paintable", "file"))

                    calc = inspect_package_row_via_mcp(mcp, "native", "org.gnome.Calculator")
                    self.assertFalse(str(calc["package_icon"].get("icon-name") or "").endswith("-symbolic"))

                    copr = inspect_package_row_via_mcp(mcp, "copr", "copr-cli-tool")
                    assert_gui_verified_symbol_contract(
                        copr["row_texts"], verified_widget=copr["verified_widget"], expect_verified=False
                    )
                    self.assertTrue(str(copr["package_icon"].get("icon-name") or "").endswith("-symbolic"))

                    cache_dir = env.xdg_cache / "rpmx" / "icons"
                    for _ in range(25):
                        if cache_dir.is_dir() and any(cache_dir.iterdir()):
                            break
                        time.sleep(0.2)
                    self.assertTrue(cache_dir.is_dir() and any(cache_dir.iterdir()))

                # 3) --reset-cache clears downloaded icon cache
                rc = env.run_rpmx_gui(["--reset-cache", "--check-updates", "--offline"], extra_env={"RPMX_CLI_BIN": str(cli)})
                self.assertEqual(rc.returncode, 0)
                self.assertFalse((env.xdg_cache / "rpmx" / "icons").exists() and any((env.xdg_cache / "rpmx" / "icons").iterdir()))

                # 4) Activity copy without ellipsis
                with GtkMcpSession(
                    env, ["--offline", "--tab", "activity"], extra_env={"RPMX_CLI_BIN": str(cli)}
                ) as mcp:
                    self.assertEqual(len(mcp.query({"type_name": "GtkButton", "text": "Diagnostics & Feedback"}).get("matches", [])), 1)
                    self.assertEqual(len(mcp.query({"type_name": "GtkButton", "text": "Diagnostics & Feedback…"}).get("matches", [])), 0)

                # 5) Preferences preset -> System
                with GtkMcpSession(
                    env, ["--offline", "--settings"], extra_env={"RPMX_CLI_BIN": str(cli)}
                ) as mcp:
                    theme_target = {"type_name": "AdwComboRow", "text": "Theme"}
                    wf = mcp.wait_for({"target": theme_target, "condition": "exists"})
                    self.assertTrue(wf.get("satisfied", True))
                    self.assertEqual(mcp.get_property(theme_target, "selected"), 0)

    @skip_if_pending_impl("M1", "Documentation & live CLI/config parity pending M1")
    def test_s11_documentation_animated_svgs_and_live_cli_config_parity(self) -> None:
        """Scenario 11: Validate README.md, animated GitHub-safe SVGs, Mermaid diagrams & live binary parity."""
        res = validate_readme_and_svgs(PROJECT_ROOT, check_live_binaries=True)
        self.assertGreaterEqual(res["svg_count"], 4)
        self.assertGreaterEqual(res["mermaid_count"], 3)
        self.assertEqual(res["live_config"].get("ui.theme"), "system")

    def test_s12_real_world_non_dry_run_user_tx_tarball_appimage_and_diagnostics(self) -> None:
        """Scenario 12: Real non-dry-run user transactions (tarball v1->exec->v2->rollback->remove, appimage install/list/remove, redacted diagnostics) using real tools."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config(
                '[sources]\nenabled = ["tarball", "appimage"]\n'
                '[tarball]\nscope = "user"\n'
                '[appimage]\ndesktop_entry = true\n'
            )
            # 1) Real tarball v1 -> verify confirmation 10 -> --yes 0 -> exec installed binary
            tb1, sha1 = env.make_fhs_tarball(
                "v1/realtool.tar.gz",
                bin_name="realtool",
                bin_content="#!/bin/sh\necho realtool-v1\n",
            )
            plan1 = env.run_rpmx(["--output", "json", "--user", "install", "--from", "tarball", "--sha256", sha1, str(tb1)])
            self.assertEqual(plan1.returncode, 10)
            app1 = env.run_rpmx(["--output", "json", "--user", "--yes", "install", "--from", "tarball", "--sha256", sha1, str(tb1)])
            self.assertEqual(app1.returncode, 0, app1.stdout + app1.stderr)
            installed_bin = env.user_prefix / "bin" / "realtool"
            self.assertTrue(installed_bin.is_file())
            self.assertEqual(
                subprocess.run([str(installed_bin)], capture_output=True, text=True, check=True).stdout.strip(),
                "realtool-v1",
            )

            # 2) Real tarball v2 upgrade -> exec v2 -> rollback -> exec v1 -> remove
            tb2, sha2 = env.make_fhs_tarball(
                "v2/realtool.tar.gz",
                bin_name="realtool",
                bin_content="#!/bin/sh\necho realtool-v2\n",
            )
            app2 = env.run_rpmx(["--output", "json", "--user", "--yes", "install", "--from", "tarball", "--sha256", sha2, str(tb2)])
            self.assertEqual(app2.returncode, 0, app2.stdout + app2.stderr)
            self.assertEqual(
                subprocess.run([str(installed_bin)], capture_output=True, text=True, check=True).stdout.strip(),
                "realtool-v2",
            )
            rb = env.run_rpmx(["--output", "json", "--user", "--yes", "rollback", "--from", "tarball"])
            self.assertEqual(rb.returncode, 0, rb.stderr)
            self.assertEqual(
                subprocess.run([str(installed_bin)], capture_output=True, text=True, check=True).stdout.strip(),
                "realtool-v1",
            )
            rm_tb = env.run_rpmx(["--output", "json", "--user", "--yes", "remove", "--from", "tarball", "realtool"])
            self.assertEqual(rm_tb.returncode, 0, rm_tb.stderr)
            self.assertFalse(installed_bin.exists())

            # 3) Real AppImage install -> list --installed -> remove
            ai = env.make_appimage("RealApp-1.0.AppImage", content="#!/bin/sh\necho real-appimage\n")
            ai_in = env.run_rpmx(["--output", "json", "--yes", "install", "--from", "appimage", str(ai)])
            self.assertEqual(ai_in.returncode, 0, ai_in.stderr)
            lst = env.run_rpmx(["--output", "json", "list", "--installed"])
            self.assertEqual(lst.returncode, 0)
            self.assertTrue(any("RealApp" in p["name"] for p in lst.item_data("package")))
            ai_rm = env.run_rpmx(["--output", "json", "--yes", "remove", "--from", "appimage", "RealApp-1.0"])
            self.assertEqual(ai_rm.returncode, 0, ai_rm.stderr)

            # 4) Redacted diagnostics export
            (env.log_dir / "rpmx.log").write_text(
                f"2026-12-05T12:00:00Z INFO user=real_secret_user home={env.home_dir}/work token=ghp_RealSecretToken12345\n",
                encoding="utf-8",
            )
            diag_path = env.root / "s12-diag.md"
            diag = env.run_rpmx(
                ["--output", "json", "diagnostics", "--export", str(diag_path)],
                extra_env={"SUDO_USER": "real_secret_user"},
            )
            self.assertEqual(diag.returncode, 0, diag.stderr)
            exported = diag_path.read_text(encoding="utf-8")
            self.assertNotIn("real_secret_user", exported)
            self.assertNotIn("ghp_RealSecretToken12345", exported)

    @skip_if_pending_impl("M1", "Zero-auth GUI bug report journey pending M1")
    def test_s13_zero_auth_gui_bug_report_journey(self) -> None:
        """Scenario 13: Trigger GUI error -> Activity -> Diagnostics & Feedback -> preview redaction check -> Copy Redacted Bundle -> Open on GitHub fallback Copy Issue URL."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv("fedora-41-workstation") as env:
            secret_tok = "ghp_S13JourneySecret9876"
            (env.log_dir / "rpmx.log").write_text(
                f"2026-12-06T12:00:00Z ERROR user=s13_user uri=file:///home/s13_user/pkg.rpm token={secret_tok}\n",
                encoding="utf-8",
            )
            cli = _write_gui_feedback_mock_cli(
                env,
                fail_detect=True,
                error_message=f"Sync failed for file:///home/s13_user/Downloads/app.rpm token={secret_tok}",
                log_tail_lines=[
                    f"2026-12-06T12:00:00Z ERROR user=s13_user uri=file:///home/s13_user/pkg.rpm token={secret_tok}"
                ],
            )
            no_browser_env = isolate_no_browser_xdg(env)
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "dashboard"],
                extra_env={"RPMX_CLI_BIN": str(cli), "USER": "s13_user", **no_browser_env},
                isolate_gsettings=True,
            ) as mcp:
                # Navigate to Activity tab and wait briefly so the detect error lands in activity_logs.
                mcp.interact(
                    {
                        "target": {
                            "type_name": "GtkListBoxRow",
                            "ancestor": {"css_class": "rpmx-sidebar-list"},
                            "nth": 5,
                        },
                        "operation": "activate",
                    }
                )
                deadline = time.monotonic() + 3.0
                while time.monotonic() < deadline:
                    act_tv = mcp.query(
                        {"type_name": "GtkTextView", "automation_id": "rpmx-activity-log-tv", "state": {"visible": True}}
                    ).get("matches", [])
                    if act_tv:
                        act_txt = str(
                            mcp.call("inspect_text", {"target": act_tv[0]["ref"], "limit": 8192}).get("text") or ""
                        )
                        if "Sync failed" in act_txt:
                            break
                    mcp.settle(0.15)

                open_feedback_dialog_via_mcp(mcp)

                # Expand preview & verify redaction
                exp = mcp.query(
                    {
                        "type_name": "GtkExpander",
                        "ancestor": {"type_name": "AdwDialog"},
                        "state": {"visible": True, "mapped": True},
                    }
                ).get("matches", [])
                self.assertTrue(exp)
                mcp.set_property(exp[0]["ref"], "expanded", True)
                wf_tv = mcp.wait_for(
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
                self.assertTrue(wf_tv.get("satisfied", True))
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
                self.assertIn("Sync failed", preview)
                self.assertNotIn("s13_user", preview)
                self.assertNotIn(secret_tok, preview)
                self.assertNotIn(str(env.home_dir), preview)

                # Copy Redacted Bundle -> inline status
                btns = _find_dialog_buttons(mcp)
                self.assertTrue(mcp.get_property(btns["Save Redacted Bundle…"]["ref"], "sensitive"))
                mcp.interact({"target": btns["Copy Redacted Bundle"]["ref"], "operation": "activate"})
                mcp.settle(0.25)

                # Open on GitHub under ADW_DISABLE_PORTAL=1 -> visible fallback + Copy Issue URL
                mcp.interact({"target": btns["Open on GitHub"]["ref"], "operation": "activate"})
                wf_copy = mcp.wait_for(
                    {
                        "target": {
                            "type_name": "GtkButton",
                            "text": "Copy Issue URL",
                            "state": {"visible": True},
                        },
                        "condition": "exists",
                        "timeout_ms": 6000,
                    }
                )
                self.assertTrue(wf_copy.get("satisfied", True))
                mcp.interact(
                    {
                        "target": {
                            "type_name": "GtkButton",
                            "text": "Copy Issue URL",
                            "state": {"visible": True},
                        },
                        "operation": "activate",
                    }
                )

    @skip_if_pending_impl("M1", "CLI diagnostics --export - & newest-line URL truncation pending M1")
    def test_s14_cli_diagnostics_to_issue_template_alignment(self) -> None:
        """Scenario 14: Realistic CLI workflow -> `diagnostics --export -` & `--output json --tail 50 --export report.md` -> verify v1 NDJSON, <=4096B URL with newest lines & YAML parity."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "install_exit": 1,
                        "install_stderr": "error: S14_NEWEST_FAILURE_TRACE_LINE https://u:pass_s14@mirror.local/x\n",
                    }
                },
            )
            cfg = env.run_rpmx(["--output", "json", "config", "set", "ui.theme", "system"])
            self.assertEqual(cfg.returncode, 0)

            fail_tx = env.run_rpmx(
                ["--output", "json", "--yes", "install", "broken-s14-pkg"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(fail_tx.returncode, 13)

            dash_res = env.run_rpmx(
                ["--output", "text", "diagnostics", "--tail", "50", "--export", "-"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(dash_res.returncode, 0, dash_res.stderr)
            self.assertNotIn("pass_s14", dash_res.stdout)

            report_path = env.root / "rpmx-diagnostics.md"
            json_res = env.run_rpmx(
                ["--output", "json", "diagnostics", "--template", "bug", "--tail", "50", "--export", str(report_path)],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(json_res.returncode, 0, json_res.stderr)
            self.assertTrue(report_path.is_file())
            exported = report_path.read_text(encoding="utf-8")
            self.assertNotIn("pass_s14", exported)
            self.assertIn("S14_NEWEST_FAILURE_TRACE_LINE", exported)

            issue_url = str(json_res.item_data("diagnostics")[0]["issue_url"])
            self.assertLessEqual(len(issue_url.encode("utf-8")), 4096)
            qs = urllib.parse.parse_qs(urllib.parse.urlparse(issue_url).query)

            bug_tpl = _parse_issue_template_yaml(
                (PROJECT_ROOT / ".github" / "ISSUE_TEMPLATE" / "bug_report.yml").read_text(encoding="utf-8")
            )
            tpl_ids = {
                str(item["id"])
                for item in bug_tpl["body"]
                if isinstance(item, dict) and item.get("id")
            }
            self.assertEqual(qs.get("template"), ["bug_report.yml"])
            self.assertEqual(qs.get("labels"), bug_tpl["labels"])
            for field in ("rpmx_version", "distro", "diagnostics"):
                self.assertIn(field, tpl_ids)
                self.assertIn(field, qs)
            self.assertIn("S14_NEWEST_FAILURE_TRACE_LINE", "\n".join(qs["diagnostics"]))

    @skip_if_pending_impl("M2", "Full contributor & release readiness audit pending M1+M2")
    def test_s15_contributor_and_release_readiness_audit(self) -> None:
        """Scenario 15: Full opaque-box repo audit (README/SVGs, contribution docs, release/license metadata, live CLI/GUI --help)."""
        readme_res = validate_readme_and_svgs(PROJECT_ROOT, check_live_binaries=True)
        self.assertGreaterEqual(readme_res["svg_count"], 4)
        self.assertEqual(readme_res["live_config"].get("ui.theme"), "system")

        doc_violations = validate_contribution_docs(PROJECT_ROOT, check_live_binaries=True)
        self.assertEqual(doc_violations, [], f"Contribution doc violations: {doc_violations!r}")

        meta_violations = validate_release_and_license_metadata(PROJECT_ROOT, run_external_validators=True)
        self.assertEqual(meta_violations, [], f"Release/license metadata violations: {meta_violations!r}")


if __name__ == "__main__":
    unittest.main()
