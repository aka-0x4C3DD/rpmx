"""Tier 4 Real-World Application Scenarios (S1–S9 from TEST_INFRA.md)."""

from __future__ import annotations

import hashlib
import os
import stat
import unittest

from tests.e2e.harness import (
    IsolatedEnv,
    assert_text_verified_badge,
    assert_verified_field,
)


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

            if env.atspi_available():
                rows = env.inspect_gui_rows_via_atspi(
                    tab="installed",
                    target_names=("org.mozilla.firefox", "copr-tool", "offline-pkg"),
                    extra_env={"RPMX_CLI_BIN": str(cli)},
                )
                self.assertTrue(any(l.lower() in ("verified", "[verified]") for l in rows["org.mozilla.firefox"]), f"Expected Verified pill on verified row, got {rows['org.mozilla.firefox']!r}")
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


if __name__ == "__main__":
    unittest.main()
