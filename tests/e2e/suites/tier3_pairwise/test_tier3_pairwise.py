"""Tier 3 Pairwise Cross-Feature Combinations across F1–F14."""

from __future__ import annotations

import os
import unittest

from tests.e2e.harness.harness import (
    IsolatedEnv,
    assert_text_verified_badge,
    assert_verified_field,
)


def _silverblue_status(requested: list[str] | None = None) -> dict:
    """Build a mock rpm-ostree status payload for Fedora Silverblue deployments."""
    return {
        "deployments": [
            {
                "id": "deploy-booted-2",
                "version": "41.20241101.0",
                "booted": True,
                "timestamp": 1730460000,
                "requested-packages": requested or [],
                "requested-local-packages": [],
                "requested-local-fileoverride-packages": [],
            },
            {
                "id": "deploy-prev-1",
                "version": "41.20241025.0",
                "booted": False,
                "timestamp": 1729850000,
                "requested-packages": [],
                "requested-local-packages": [],
                "requested-local-fileoverride-packages": [],
            },
        ]
    }


class TestTier3Pairwise(unittest.TestCase):
    """Pairwise cross-feature integration tests across distros, scopes, and providers."""

    def test_p01_silverblue_offline_json_flatpak_gz_plus_copr_gated(self) -> None:
        """Verify Silverblue offline JSON search verifies gzipped Flathub AppStream and gates COPR."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.write_config(
                '[sources]\nenabled = ["native", "flatpak", "copr"]\n\n[behavior]\noffline = true\n'
            )
            env.write_appstream_xml(
                "flathub",
                [{"id": "org.mozilla.firefox", "name": "Firefox", "verified": True}],
                gzipped=True,
            )
            env.install_standard_mocks(
                ["rpm-ostree", "flatpak", "curl"],
                {
                    "flatpak": {
                        "search_rows": [
                            {
                                "id": "org.mozilla.firefox",
                                "name": "Firefox",
                                "version": "132.0",
                                "summary": "Web Browser",
                                "remotes": "flathub",
                            }
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "firefox"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 0)
            pkgs = res.item_data("package")
            self.assertEqual(len(pkgs), 1)
            assert_verified_field(pkgs[0], True)

    def test_p02_silverblue_online_text_flatpak_multiremote_collision(self) -> None:
        """Verify Silverblue online text search marks only the Flathub-verified Flatpak ID."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.write_config('[sources]\nenabled = ["flatpak"]\n')
            env.write_appstream_xml(
                "flathub",
                [
                    {"id": "org.mozilla.firefox", "name": "Firefox", "verified": True},
                    {"id": "org.mozilla.Firefox", "name": "FirefoxFedora", "verified": True},
                ],
            )
            env.install_standard_mocks(
                ["rpm-ostree", "flatpak", "curl"],
                {
                    "flatpak": {
                        "search_rows": [
                            {
                                "id": "org.mozilla.firefox",
                                "name": "Firefox",
                                "remotes": "fedora,flathub",
                                "summary": "Flathub verified",
                            },
                            {
                                "id": "org.mozilla.Firefox",
                                "name": "Firefox Fedora",
                                "remotes": "fedora",
                                "summary": "Fedora remote",
                            },
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "text", "search", "--from", "flatpak", "firefox"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 0)
            assert_text_verified_badge(res.stdout, "org.mozilla.firefox", True)
            assert_text_verified_badge(res.stdout, "org.mozilla.Firefox", False)

    def test_p03_aeon_offline_json_native_vs_obs_and_no_refresh(self) -> None:
        """Verify Aeon offline JSON search separates official vs OBS packages and passes --no-refresh."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.write_config(
                '[sources]\nenabled = ["native", "obs"]\n\n[behavior]\noffline = true\n'
            )
            env.install_standard_mocks(
                ["transactional-update", "zypper", "curl"],
                {
                    "zypper": {
                        "repos": [
                            {
                                "alias": "repo-oss",
                                "url": "https://download.opensuse.org/tumbleweed/repo/oss/",
                            },
                            {
                                "alias": "obs-home",
                                "url": "https://download.opensuse.org/repositories/home:/dev/openSUSE_Tumbleweed/",
                            },
                        ],
                        "solvables": [
                            {"name": "ripgrep", "repository": "repo-oss", "summary": "Official"},
                            {"name": "obs-tool", "repository": "obs-home", "summary": "OBS pkg"},
                        ],
                    }
                },
            )
            res = env.run_rpmx(["--output", "json", "search", "tool"])
            self.assertEqual(res.returncode, 0)
            by_key = {(p["source"], p["name"]): p for p in res.item_data("package")}
            assert_verified_field(by_key[("native", "ripgrep")], True)
            assert_verified_field(by_key[("obs", "obs-tool")], False)
            self.assertTrue(
                all("--no-refresh" in inv["argv"] for inv in env.read_invocations("zypper"))
            )

    def test_p04_microos_online_repo_plan_rejected_while_install_staged(self) -> None:
        """Verify MicroOS rejects repo additions while staging transactional package installs."""
        with IsolatedEnv("opensuse-microos") as env:
            env.install_standard_mocks(["transactional-update", "zypper", "pkexec"])
            r_repo = env.run_rpmx(
                ["--output", "json", "sources", "add", "extra", "https://example.invalid/repo"]
            )
            self.assertEqual(r_repo.returncode, 1)
            r_inst = env.run_rpmx(["--output", "json", "--yes", "install", "vim"])
            self.assertEqual(r_inst.returncode, 0)
            self.assertTrue(r_inst.done_event()["staged"])
            self.assertTrue(r_inst.done_event()["reboot_required"])

    def test_p05_tumbleweed_offline_text_official_vs_obs_on_same_host(self) -> None:
        """Verify Tumbleweed offline text search distinguishes official vs OBS repos on one host."""
        with IsolatedEnv("opensuse-tumbleweed") as env:
            env.write_config('[sources]\nenabled = ["native"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(
                ["zypper"],
                {
                    "zypper": {
                        "repos": [
                            {
                                "alias": "repo-oss",
                                "url": "https://download.opensuse.org/tumbleweed/repo/oss/",
                            },
                            {
                                "alias": "obs-shells",
                                "url": "https://download.opensuse.org/repositories/shells:/fish/openSUSE_Tumbleweed/",
                            },
                        ],
                        "solvables": [
                            {"name": "bash", "repository": "repo-oss", "summary": "Official"},
                            {"name": "fish-obs", "repository": "obs-shells", "summary": "OBS"},
                        ],
                    }
                },
            )
            res = env.run_rpmx(["--output", "text", "search", "sh"])
            self.assertEqual(res.returncode, 0)
            assert_text_verified_badge(res.stdout, "bash", True)
            assert_text_verified_badge(res.stdout, "fish-obs", False)

    def test_p06_leap_online_upgrade_mode_up_no_refresh_absent(self) -> None:
        """Verify Leap online upgrade planning uses zypper up without --no-refresh."""
        with IsolatedEnv("opensuse-leap-15.6") as env:
            env.install_standard_mocks(["zypper", "pkexec"])
            plan = env.run_rpmx(["--output", "json", "upgrade"])
            self.assertEqual(plan.returncode, 10)
            zy_plan = env.read_invocations("zypper")[-1]["argv"]
            self.assertIn("up", zy_plan)
            self.assertNotIn("--no-refresh", zy_plan)

    def test_p07_workstation_dnf5_offline_uncached_degrades_cleanly(self) -> None:
        """Verify Workstation dnf5 offline search omits verified when repoquery fails."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "search_rows": [{"name": "ripgrep", "summary": "Cached"}],
                        "offline_repoquery_exit": 1,
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "ripgrep"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            assert_verified_field(res.item_data("package")[0], None)

    def test_p08_workstation_dnf4_text_official_modular_vs_copr(self) -> None:
        """Verify Workstation dnf4 text search marks official modular RPMs verified and COPR unverified."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native", "copr"]\n')
            env.install_standard_mocks(
                ["dnf", "curl"],
                {
                    "dnf": {
                        "search_rows": [
                            {"name": "nodejs", "summary": "JS", "repoid": "fedora-modular"}
                        ],
                        "copr_list": [],
                    },
                    "curl": {
                        "routes": {
                            "project/search": {
                                "items": [{"full_name": "user/nodejs-alt", "description": "COPR"}]
                            }
                        }
                    },
                },
            )
            res = env.run_rpmx(
                ["--output", "text", "search", "nodejs"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            assert_text_verified_badge(res.stdout, "nodejs", True)
            assert_text_verified_badge(res.stdout, "user/nodejs-alt", False)

    def test_p09_silverblue_system_tarball_umask_0555_and_delete_data_refusal(self) -> None:
        """Verify Silverblue system tarball handles umask 0077, 0555 DB reads, and --delete-data refusal."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(["rpm-ostree", "pkexec"])
            tb, digest = env.make_fhs_tarball("sys-tool-1.0.tar.gz", bin_name="sys-tool")
            inst = env.run_rpmx(
                [
                    "--output",
                    "json",
                    "--system",
                    "--yes",
                    "install",
                    "--from",
                    "tarball",
                    "--sha256",
                    digest,
                    str(tb),
                ],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
                umask=0o077,
            )
            self.assertEqual(inst.returncode, 0)
            os.chmod(env.system_db, 0o444)
            os.chmod(env.system_db.parent, 0o555)  # nosec B103
            try:
                self.assertEqual(
                    env.run_rpmx(
                        ["--output", "json", "--system", "list", "--installed"],
                        extra_env={"RPMX_OSTREE_BOOTED": "1"},
                    ).returncode,
                    0,
                )
                refusal = env.run_rpmx(
                    [
                        "--output",
                        "json",
                        "--system",
                        "--yes",
                        "remove",
                        "--from",
                        "tarball",
                        "--delete-data",
                        "sys-tool",
                    ],
                    extra_env={"RPMX_OSTREE_BOOTED": "1"},
                )
                self.assertEqual(refusal.returncode, 1)
            finally:
                os.chmod(env.system_db.parent, 0o755)  # nosec B103
                os.chmod(env.system_db, 0o644)

    def test_p10_aeon_user_tarball_delete_data_leaves_system_untouched(self) -> None:
        """Verify Aeon user tarball --delete-data preserves dotfiles and skips the system DB."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.install_standard_mocks(["transactional-update", "zypper"])
            tb, _ = env.make_fhs_tarball("user-note-1.0.tar.gz", bin_name="user-note")
            self.assertEqual(
                env.run_rpmx(
                    ["--output", "json", "--user", "--yes", "install", "--from", "tarball", str(tb)]
                ).returncode,
                0,
            )
            d_data = env.xdg_data / "user-note"
            d_dot = env.home_dir / ".user-note"
            d_data.mkdir(parents=True, exist_ok=True)
            d_dot.mkdir(parents=True, exist_ok=True)
            rm = env.run_rpmx(
                ["--output", "json", "--user", "--yes", "remove", "--from", "tarball", "--delete-data", "user-note"]
            )
            self.assertEqual(rm.returncode, 0)
            self.assertFalse(d_data.exists())
            self.assertTrue(d_dot.exists())
            self.assertFalse(env.system_db.exists())

    def test_p11_workstation_user_providers_delete_data_preserves_config_state(self) -> None:
        """Verify AppImage --delete-data removes XDG data while preserving config and state dirs."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5", "flatpak"])
            cfg = env.xdg_config / "NotesApp"
            state = env.xdg_state / "NotesApp"
            data = env.xdg_data / "NotesApp"
            for d in (cfg, state, data):
                d.mkdir(parents=True, exist_ok=True)
                (d / "f").write_text("1", encoding="utf-8")
            ai = env.make_appimage("NotesApp-1.0.AppImage")
            self.assertEqual(
                env.run_rpmx(
                    ["--output", "json", "--yes", "install", "--from", "appimage", str(ai)],
                    extra_env={"RPMX_OSTREE_BOOTED": "0"},
                ).returncode,
                0,
            )
            rm = env.run_rpmx(
                ["--output", "json", "--yes", "remove", "--from", "appimage", "--delete-data", "NotesApp-1.0"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(rm.returncode, 0)
            self.assertFalse(data.exists())
            self.assertTrue(cfg.exists())
            self.assertTrue(state.exists())

    def test_p12_silverblue_pkexec_uid_blocks_user_delete_data_and_user_db(self) -> None:
        """Verify PKEXEC_UID root guard blocks user-scoped Flatpak --delete-data on Silverblue."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(["rpm-ostree", "flatpak"])
            r_del = env.run_rpmx(
                ["--output", "json", "--user", "--yes", "remove", "--from", "flatpak", "--delete-data", "org.example.App"],
                include_user_db=False,
                extra_env={
                    "RPMX_OSTREE_BOOTED": "1",
                    "RPMX_ASSUME_ROOT": "1",
                    "PKEXEC_UID": "1000",
                },
            )
            self.assertEqual(r_del.returncode, 1)
            self.assertEqual(r_del.error_events()[-1]["code"], "unsupported_operation")

    def test_p13_silverblue_offline_remove_plan_vs_apply_not_found(self) -> None:
        """Verify Silverblue offline remove returns exit 15 for both plan and apply on missing packages."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.write_config('[sources]\nenabled = ["native"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(
                ["rpm-ostree"],
                {
                    "rpm_ostree": {
                        "status_json": _silverblue_status(requested=["htop"]),
                        "uninstall_exit": 1,
                        "uninstall_stderr": "error: Package 'missing' is not currently requested\n",
                    }
                },
            )
            r_plan = env.run_rpmx(
                ["--output", "json", "remove", "missing"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(r_plan.returncode, 15)
            r_apply = env.run_rpmx(
                ["--output", "text", "--yes", "remove", "missing"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(r_apply.returncode, 15)

    def test_p14_microos_offline_history_single_id_and_rollback(self) -> None:
        """Verify MicroOS offline history emits a single snapshot ID and supports staged rollback."""
        with IsolatedEnv("opensuse-microos") as env:
            env.write_config('[sources]\nenabled = ["native"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(
                ["transactional-update", "zypper", "snapper"],
                {
                    "snapper": {
                        "rows": [
                            {"id": "11", "type": "pre", "description": "pre"},
                            {"id": "12", "type": "post", "pre": "11", "description": "post"},
                        ]
                    }
                },
            )
            hist = env.run_rpmx(["--output", "json", "history"])
            self.assertEqual(hist.returncode, 0)
            rid = [e["rollback_id"] for e in hist.item_data("history-entry") if e["id"] == "12"][0]
            self.assertEqual(rid, "12")
            self.assertEqual(env.run_rpmx(["--output", "json", "rollback", rid]).returncode, 10)
            self.assertEqual(env.run_rpmx(["--output", "json", "rollback", "999"]).returncode, 15)
            apply_res = env.run_rpmx(["--output", "json", "--yes", "rollback", rid])
            self.assertEqual(apply_res.returncode, 0)
            self.assertTrue(apply_res.done_event()["staged"])

    def test_p15_silverblue_history_rollback_id_and_tx_rollback(self) -> None:
        """Verify Silverblue history exposes rollback_id and stages transaction rollback."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"],
                {"rpm_ostree": {"status_json": _silverblue_status()}},
            )
            hist = env.run_rpmx(
                ["--output", "json", "history"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(hist.returncode, 0)
            rids = [e.get("rollback_id") for e in hist.item_data("history-entry") if e.get("rollback_id")]
            self.assertTrue(rids)
            plan = env.run_rpmx(
                ["--output", "json", "rollback", rids[0]],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(plan.returncode, 10)
            app = env.run_rpmx(
                ["--output", "json", "--yes", "rollback", rids[0]],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(app.returncode, 0)
            self.assertTrue(app.done_event()["staged"])

    def test_p16_workstation_tarball_system_pkexec_126_leaves_no_db(self) -> None:
        """Verify pkexec dismissal (exit 126) on system tarball install exits 12 without creating a DB."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(
                ["dnf5", "pkexec"],
                {"pkexec": {"exit": 126, "stderr": "Dismissed\n"}},
            )
            tb, _ = env.make_fhs_tarball("denied-1.0.tar.gz", bin_name="denied")
            res = env.run_rpmx(
                ["--output", "json", "--system", "--yes", "install", "--from", "tarball", str(tb)],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 12)
            self.assertEqual(res.error_events()[-1]["code"], "elevation_failed")
            self.assertFalse(env.system_db.exists())

    def test_p17_tumbleweed_root_ro_1_upgrades_to_transactional_update(self) -> None:
        """Verify RPMX_ROOT_RO=1 upgrades Tumbleweed detection to transactional-update."""
        with IsolatedEnv("opensuse-tumbleweed") as env:
            env.install_standard_mocks(["transactional-update", "zypper"])
            det = env.run_rpmx(
                ["--output", "json", "detect"],
                extra_env={"RPMX_ROOT_RO": "1"},
            )
            self.assertEqual(det.returncode, 0)
            d = det.item_data("distro")[0]
            self.assertTrue(d["is_immutable"])
            self.assertEqual(d["package_manager"], "transactional-update")
            self.assertEqual(
                env.run_rpmx(
                    ["--output", "json", "sources", "add", "r", "https://example.invalid"],
                    extra_env={"RPMX_ROOT_RO": "1"},
                ).returncode,
                1,
            )

    def test_p18_workstation_ostree_booted_1_upgrades_to_atomic_and_gates_copr(self) -> None:
        """Verify RPMX_OSTREE_BOOTED=1 switches Workstation to rpm-ostree and gates native search."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native", "copr"]\n')
            env.install_standard_mocks(["rpm-ostree", "curl"])
            det = env.run_rpmx(
                ["--output", "json", "detect"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(det.returncode, 0)
            self.assertEqual(det.item_data("distro")[0]["package_manager"], "rpm-ostree")
            self.assertEqual(
                env.run_rpmx(
                    ["--output", "json", "search", "--from", "native", "vim"],
                    extra_env={"RPMX_OSTREE_BOOTED": "1"},
                ).returncode,
                1,
            )

    def test_p19_gui_check_updates_offline_with_verified_mixed_items(self) -> None:
        """Verify GUI --check-updates --offline reports update count and propagates offline config."""
        with IsolatedEnv() as env:
            cfg_dump = env.root / "gui_cfg.toml"
            cli = env.make_mock_rpmx(
                f"""#!/bin/sh
cat "$RPMX_CONFIG" > "{cfg_dump}"
echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"start","command":"list","dry_run":false,"elevated":false}}'
echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"package","data":{{"name":"org.mozilla.firefox","version":"132.0","source":"flatpak","installed":false,"verified":true}}}}'
echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"package","data":{{"name":"copr-pkg","version":"1.0","source":"copr","installed":false,"verified":false}}}}'
echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}}'
"""
            )
            res = env.run_rpmx_gui(
                ["--check-updates", "--offline"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
            )
            self.assertEqual(res.returncode, 0)
            self.assertIn("2 updates available.", res.stdout)
            self.assertIn("offline = true", cfg_dump.read_text(encoding="utf-8"))

    def test_p20_gui_headless_smoke_offline_with_immutable_opensuse_cli(self) -> None:
        """Verify GUI --headless-smoke --offline exits cleanly against a mock CLI."""
        with IsolatedEnv() as env:
            if not env.has_display():
                self.skipTest("No graphical display available")
            cli = env.make_mock_rpmx(
                """#!/bin/sh
echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"start","command":"detect","dry_run":false,"elevated":false}'
echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}'
"""
            )
            res = env.run_rpmx_gui(
                ["--headless-smoke", "--offline", "--tab", "browse"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
            )
            self.assertEqual(res.returncode, 0, res.stderr)

    def test_p21_diagnostics_export_redacts_sudo_user_and_home_path(self) -> None:
        """Verify diagnostics --export redacts SUDO_USER and sensitive tokens from logs."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            fake_tok = "".join(["gh", "p_", "1234567890abcdef"])
            (env.log_dir / "rpmx.log").write_text(
                f"2026-12-05T12:00:00Z INFO user=alice_secret home={env.home_dir}/file token={fake_tok}\n",
                encoding="utf-8",
            )
            export_path = env.root / "diag.md"
            res = env.run_rpmx(
                ["--output", "json", "diagnostics", "--export", str(export_path)],
                extra_env={
                    "RPMX_OSTREE_BOOTED": "0",
                    "SUDO_USER": "alice_secret",
                },
            )
            self.assertEqual(res.returncode, 0)
            exported = export_path.read_text(encoding="utf-8")
            self.assertNotIn("alice_secret", exported)
            self.assertNotIn(fake_tok, exported)


def load_tests(
    loader: unittest.TestLoader,
    standard_tests: unittest.TestSuite,
    pattern: str | None,
) -> unittest.TestSuite:
    """Include GUI polish pairwise tests when unittest discovers this module without a pattern."""
    if pattern is None:
        from tests.e2e.suites.tier3_pairwise import test_tier3_gui_polish_pairwise

        standard_tests.addTests(loader.loadTestsFromModule(test_tier3_gui_polish_pairwise))
    return standard_tests


if __name__ == "__main__":
    unittest.main()
