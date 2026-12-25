"""Tier 2 Boundary & Corner Cases across Features F1–F14."""

from __future__ import annotations

import os
import signal
import subprocess
import time
import unittest

from tests.e2e.harness.harness import (
    IsolatedEnv,
    assert_text_verified_badge,
    assert_verified_field,
    validate_v1_ndjson,
)


def _silverblue_status(
    *,
    requested: list[str] | None = None,
    requested_local: list[str] | None = None,
    deployments: list[dict] | None = None,
) -> dict:
    """Build a mock rpm-ostree status payload for Fedora Silverblue deployments."""
    if deployments is not None:
        return {"deployments": deployments}
    return {
        "deployments": [
            {
                "id": "deploy-booted",
                "version": "41.20241101.0",
                "booted": True,
                "timestamp": 1730460000,
                "requested-packages": requested or [],
                "requested-local-packages": requested_local or [],
                "requested-local-fileoverride-packages": [],
            }
        ]
    }


class TestTier2Boundaries(unittest.TestCase):
    """Boundary and corner-case tests covering rpmx CLI and GUI features F1-F14."""

    # --- F1 boundaries ---

    def test_b_f1_multiline_stderr_with_not_currently_requested_on_last_line(self) -> None:
        """Verify not-requested phrase on the final stderr line still maps to exit 15."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"],
                {
                    "rpm_ostree": {
                        "status_json": _silverblue_status(),
                        "uninstall_exit": 1,
                        "uninstall_stderr": "Checking out tree...\nResolving...\nerror: Package 'foo' is not currently requested\n",
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "--yes", "remove", "foo"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 15)

    def test_b_f1_exit_0_not_overridden_even_if_stdout_mentions_phrase(self) -> None:
        """Verify exit 0 is preserved even when stdout mentions 'not currently requested'."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"],
                {
                    "rpm_ostree": {
                        "status_json": _silverblue_status(requested=["foo"]),
                        "uninstall_exit": 0,
                        "uninstall_stdout": "Note: something is not currently requested in optional weak deps\n",
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "--yes", "remove", "foo"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 0)

    def test_b_f1_missing_rpm_ostree_binary_returns_exit_15(self) -> None:
        """Verify missing rpm-ostree executable maps to exit 15."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            # No rpm-ostree executable in MOCK_BACKEND
            res = env.run_rpmx(
                ["--output", "json", "--yes", "remove", "foo"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 15)

    def test_b_f1_not_found_in_text_mode_preserves_exit_15(self) -> None:
        """Verify text-mode remove preserves exit 15 on not-requested errors."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"],
                {
                    "rpm_ostree": {
                        "status_json": _silverblue_status(),
                        "uninstall_exit": 1,
                        "uninstall_stderr": "error: Package 'missing' is not currently requested\n",
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "text", "--yes", "remove", "missing"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 15)

    def test_b_f1_unmatched_error_text_maps_to_exit_13(self) -> None:
        """Verify unrelated rpm-ostree stderr maps to exit 13 backend error."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"],
                {
                    "rpm_ostree": {
                        "status_json": _silverblue_status(requested=["htop"]),
                        "uninstall_exit": 1,
                        "uninstall_stderr": "error: D-Bus connection timed out\n",
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "--yes", "remove", "htop"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 13)

    # --- F2 boundaries ---

    def test_b_f2_config_set_offline_true_propagates_to_rpm_ostree(self) -> None:
        """Verify config set offline true propagates cache-only flags to rpm-ostree."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(["rpm-ostree"], {"rpm_ostree": {"check_exit": 77}})
            cfg_res = env.run_rpmx(
                ["--output", "json", "config", "set", "offline", "true"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(cfg_res.returncode, 0)
            res = env.run_rpmx(
                ["--output", "json", "list", "--updates"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 0)
            args = env.read_invocations("rpm-ostree")[-1]["argv"]
            self.assertTrue(any(f in args for f in ("-C", "--cache-only", "--cacheonly")))

    def test_b_f2_upgrade_check_exit_77_offline_returns_empty_exit_0(self) -> None:
        """Verify offline upgrade check exit 77 returns an empty update list with exit 0."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.write_config('[sources]\nenabled = ["native"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(["rpm-ostree"], {"rpm_ostree": {"check_exit": 77}})
            res = env.run_rpmx(
                ["--output", "json", "list", "--updates"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 0)
            self.assertEqual(res.item_data("package"), [])

    def test_b_f2_upgrade_preview_exit_77_offline_returns_exit_10(self) -> None:
        """Verify offline upgrade preview exit 77 still plans exit 10 with reboot_required."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.write_config('[sources]\nenabled = ["native"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(["rpm-ostree"], {"rpm_ostree": {"preview_exit": 77}})
            res = env.run_rpmx(
                ["--output", "json", "upgrade"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 10)
            self.assertTrue(res.done_event()["reboot_required"])

    def test_b_f2_offline_cache_miss_failure_maps_to_exit_13(self) -> None:
        """Verify offline cache-miss failures map to exit 13 backend_error."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.write_config('[sources]\nenabled = ["native"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(
                ["rpm-ostree"],
                {
                    "rpm_ostree": {
                        "check_exit": 1,
                        "check_stderr": "error: No cached metadata available in offline mode\n",
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "list", "--updates"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 13)
            self.assertEqual(res.error_events()[-1]["code"], "backend_error")

    def test_b_f2_config_comments_and_whitespace_around_offline_true(self) -> None:
        """Verify TOML comments and whitespace around offline=true parse cleanly."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.write_config(
                "# User config\n[behavior]\n  offline = true  # cache-only\n"
            )
            env.install_standard_mocks(["rpm-ostree"], {"rpm_ostree": {"check_exit": 77}})
            res = env.run_rpmx(
                ["--output", "json", "list", "--updates"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 0)
            args = env.read_invocations("rpm-ostree")[-1]["argv"]
            self.assertTrue(any(f in args for f in ("-C", "--cache-only", "--cacheonly")))

    # --- F3 boundaries ---

    def test_b_f3_status_empty_deployments_remove_exits_15(self) -> None:
        """Verify remove exits 15 when rpm-ostree status has no deployments."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"], {"rpm_ostree": {"status_json": {"deployments": []}}}
            )
            res = env.run_rpmx(
                ["--output", "json", "remove", "htop"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 15)

    def test_b_f3_status_malformed_json_returns_exit_1(self) -> None:
        """Verify malformed rpm-ostree status JSON returns exit 1."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"], {"rpm_ostree": {"status_raw": "{not-valid-json"}}
            )
            res = env.run_rpmx(
                ["--output", "json", "history"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 1)

    def test_b_f3_requested_local_packages_recognized_in_plan_remove(self) -> None:
        """Verify requested-local-packages entries are removable in plan mode."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"],
                {"rpm_ostree": {"status_json": _silverblue_status(requested_local=["custom-local"])}},
            )
            res = env.run_rpmx(
                ["--output", "json", "remove", "custom-local"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 10)

    def test_b_f3_rollback_flag_like_tx_id_rejected(self) -> None:
        """Verify flag-like rollback transaction IDs are rejected."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(["rpm-ostree"], {"rpm_ostree": {"status_json": _silverblue_status()}})
            res = env.run_rpmx(
                ["--output", "json", "rollback", "--", "-evil-flag"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertIn(res.returncode, (1, 2))

    def test_b_f3_rollback_whitespace_tx_id_rejected(self) -> None:
        """Verify whitespace-only rollback transaction IDs are rejected."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(["rpm-ostree"], {"rpm_ostree": {"status_json": _silverblue_status()}})
            res = env.run_rpmx(
                ["--output", "json", "rollback", "   "],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertIn(res.returncode, (1, 2, 15))

    # --- F4 boundaries ---

    def test_b_f4_non_executable_dnf5_gates_copr(self) -> None:
        """Verify non-executable dnf5 still gates COPR on Silverblue."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.write_config('[sources]\nenabled = ["native", "copr"]\n')
            env.install_standard_mocks(["rpm-ostree", "curl"])
            env.write_mock("dnf5", "exit 0", executable=False)
            res = env.run_rpmx(
                ["--output", "json", "sources", "list"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 1)
            self.assertEqual(res.error_events()[-1]["code"], "unsupported_operation")
            self.assertEqual(env.read_invocations("dnf5"), [])

            env.write_config('[sources]\nenabled = ["native", "flatpak", "copr"]\n')
            env.install_standard_mocks(["rpm-ostree", "flatpak", "curl"])
            res2 = env.run_rpmx(
                ["--output", "json", "sources", "list"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res2.returncode, 0)
            self.assertEqual(
                [s for s in res2.item_data("source") if s.get("source") == "copr"],
                [],
            )

    def test_b_f4_non_executable_dnf_gates_copr(self) -> None:
        """Verify non-executable dnf still gates COPR on Silverblue."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.write_config('[sources]\nenabled = ["native", "copr"]\n')
            env.install_standard_mocks(["rpm-ostree", "curl"])
            env.write_mock("dnf", "exit 0", executable=False)
            res = env.run_rpmx(
                ["--output", "json", "sources", "list"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 1)
            self.assertEqual(res.error_events()[-1]["code"], "unsupported_operation")
            self.assertEqual(env.read_invocations("dnf"), [])

    def test_b_f4_ostree_booted_override_gates_copr_on_workstation_os_release(self) -> None:
        """Verify RPMX_OSTREE_BOOTED=1 gates COPR even with Workstation os-release."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native", "flatpak", "copr"]\n')
            env.install_standard_mocks(["rpm-ostree", "flatpak", "curl"])
            res = env.run_rpmx(
                ["--output", "json", "sources", "list"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 0)
            self.assertEqual(
                [s for s in res.item_data("source") if s.get("source") == "copr"],
                [],
            )

    def test_b_f4_absent_curl_on_silverblue_does_not_break_flatpak_search(self) -> None:
        """Verify missing curl does not break offline Flatpak search on Silverblue."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.write_config('[sources]\nenabled = ["native", "flatpak", "copr"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(
                ["rpm-ostree", "flatpak"],
                {
                    "flatpak": {
                        "search_rows": [
                            {"id": "org.gnome.Calculator", "name": "Calculator", "remotes": "flathub"}
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "calculator"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 0)
            self.assertEqual(res.item_data("package")[0]["name"], "org.gnome.Calculator")

    def test_b_f4_explicit_from_native_search_on_silverblue_returns_exit_1(self) -> None:
        """Verify explicit --from native search on Silverblue exits 1 unsupported."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(["rpm-ostree"])
            res = env.run_rpmx(
                ["--output", "json", "search", "--from", "native", "vim"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 1)
            self.assertEqual(res.error_events()[-1]["code"], "unsupported_operation")

    # --- F5 boundaries ---

    def test_b_f5_sources_add_missing_uri_rejected(self) -> None:
        """Verify sources add without a URI argument is rejected."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.install_standard_mocks(["transactional-update", "zypper"])
            res = env.run_rpmx(["--output", "json", "sources", "add", "myrepo"])
            self.assertIn(res.returncode, (1, 2))

    def test_b_f5_sources_add_flag_like_name_rejected(self) -> None:
        """Verify sources add rejects flag-like repository names."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.install_standard_mocks(["transactional-update", "zypper"])
            res = env.run_rpmx(
                ["--output", "json", "sources", "add", "--", "-badname", "https://example.com/repo"]
            )
            self.assertIn(res.returncode, (1, 2))

    def test_b_f5_sources_disable_with_yes_still_exit_1(self) -> None:
        """Verify sources disable --yes exits 1 without invoking pkexec on MicroOS."""
        with IsolatedEnv("opensuse-microos") as env:
            env.install_standard_mocks(["transactional-update", "zypper", "pkexec"])
            res = env.run_rpmx(["--output", "json", "--yes", "sources", "disable", "myrepo"])
            self.assertEqual(res.returncode, 1)
            self.assertEqual(env.read_invocations("pkexec"), [])

    def test_b_f5_sources_remove_with_dry_run_still_exit_1(self) -> None:
        """Verify sources remove --dry-run still exits 1 on Aeon."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.install_standard_mocks(["transactional-update", "zypper"])
            res = env.run_rpmx(["--output", "json", "--dry-run", "sources", "remove", "myrepo"])
            self.assertEqual(res.returncode, 1)

    def test_b_f5_mutable_tumbleweed_with_root_ro_0_keeps_sources_add_plan_10(self) -> None:
        """Verify mutable Tumbleweed keeps sources add planning at exit 10."""
        with IsolatedEnv("opensuse-tumbleweed") as env:
            env.install_standard_mocks(["zypper"])
            res = env.run_rpmx(
                ["--output", "json", "sources", "add", "packman", "https://ftp.gwdg.de/pub/linux/misc/packman/suse/openSUSE_Tumbleweed/"],
                extra_env={"RPMX_ROOT_RO": "0"},
            )
            self.assertEqual(res.returncode, 10)

    # --- F6 boundaries ---

    def test_b_f6_zypper_dry_run_exit_5_root_required_still_passes_no_refresh_exits_10(self) -> None:
        """Verify zypper dry-run exit 5 still passes --no-refresh and returns plan exit 10."""
        with IsolatedEnv("opensuse-tumbleweed") as env:
            env.write_config('[sources]\nenabled = ["native"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(
                ["zypper"],
                {
                    "zypper": {
                        "dry_run_exit": 5,
                        "dry_run_stderr": "Root privileges are required to modify packages.\n",
                    }
                },
            )
            res = env.run_rpmx(["--output", "json", "install", "ripgrep"])
            self.assertEqual(res.returncode, 10)
            self.assertIn("--no-refresh", env.read_invocations("zypper")[-1]["argv"])

    def test_b_f6_zypper_search_offline_passes_no_refresh(self) -> None:
        """Verify offline zypper search passes --no-refresh."""
        with IsolatedEnv("opensuse-tumbleweed") as env:
            env.write_config('[sources]\nenabled = ["native"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(["zypper"], {"zypper": {"solvables": []}})
            res = env.run_rpmx(["--output", "json", "search", "ripgrep"])
            self.assertEqual(res.returncode, 0)
            self.assertTrue(
                any("--no-refresh" in inv["argv"] for inv in env.read_invocations("zypper"))
            )

    def test_b_f6_zypper_list_updates_offline_passes_no_refresh(self) -> None:
        """Verify offline zypper list --updates passes --no-refresh."""
        with IsolatedEnv("opensuse-leap-15.6") as env:
            env.write_config('[sources]\nenabled = ["native"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(["zypper"], {"zypper": {"updates": []}})
            res = env.run_rpmx(["--output", "json", "list", "--updates"])
            self.assertEqual(res.returncode, 0)
            self.assertIn("--no-refresh", env.read_invocations("zypper")[-1]["argv"])

    def test_b_f6_zypper_sources_list_offline_passes_no_refresh(self) -> None:
        """Verify offline zypper sources list passes --no-refresh."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.write_config('[sources]\nenabled = ["native"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(["transactional-update", "zypper"], {"zypper": {"repos": []}})
            res = env.run_rpmx(["--output", "json", "sources", "list"])
            self.assertEqual(res.returncode, 0)
            self.assertIn("--no-refresh", env.read_invocations("zypper")[-1]["argv"])

    def test_b_f6_transactional_update_upgrade_offline_plan_passes_no_refresh(self) -> None:
        """Verify offline transactional-update upgrade plan passes --no-refresh to zypper."""
        with IsolatedEnv("opensuse-microos") as env:
            env.write_config('[sources]\nenabled = ["native"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(["transactional-update", "zypper"])
            res = env.run_rpmx(["--output", "json", "upgrade"])
            self.assertEqual(res.returncode, 10)
            self.assertIn("--no-refresh", env.read_invocations("zypper")[-1]["argv"])

    # --- F7 boundaries ---

    def test_b_f7_snapper_only_snapshot_0_returns_exit_15(self) -> None:
        """Verify rollback exits 15 when snapper lists only snapshot 0."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.install_standard_mocks(
                ["transactional-update", "zypper", "snapper"],
                {"snapper": {"rows": [{"id": "0", "type": "single", "description": "current"}]}},
            )
            res = env.run_rpmx(["--output", "json", "rollback"])
            self.assertEqual(res.returncode, 15)

    def test_b_f7_snapper_missing_falls_back_to_rpmx_zypp_history(self) -> None:
        """Verify history falls back to RPMX_ZYPP_HISTORY when snapper is absent."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.install_standard_mocks(["transactional-update", "zypper"])
            zypp_hist = env.root / "zypp_history"
            zypp_hist.write_text(
                "2026-12-01 12:00:00|install|ripgrep|14.1.1-1.1|x86_64||\n",
                encoding="utf-8",
            )
            res = env.run_rpmx(
                ["--output", "json", "history"],
                extra_env={"RPMX_ZYPP_HISTORY": str(zypp_hist)},
            )
            self.assertEqual(res.returncode, 0)
            entries = res.item_data("history-entry")
            self.assertTrue(any("ripgrep" in e.get("command", "") for e in entries))

    def test_b_f7_transactional_update_rejects_range_or_non_numeric_rollback_id(self) -> None:
        """Verify transactional-update rejects range and non-numeric rollback IDs."""
        with IsolatedEnv("opensuse-microos") as env:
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
            r_range = env.run_rpmx(["--output", "json", "rollback", "11..12"])
            self.assertIn(r_range.returncode, (1, 2, 15))
            r_alpha = env.run_rpmx(["--output", "json", "rollback", "abc"])
            self.assertIn(r_alpha.returncode, (1, 2))

    def test_b_f7_transactional_update_rejects_flag_like_rollback_id(self) -> None:
        """Verify transactional-update rejects flag-like rollback IDs."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.install_standard_mocks(["transactional-update", "zypper", "snapper"])
            res = env.run_rpmx(["--output", "json", "rollback", "--", "-last"])
            self.assertIn(res.returncode, (1, 2))

    def test_b_f7_mutable_zypper_history_preserves_range_rollback_id(self) -> None:
        """Verify mutable Tumbleweed history retains pre..post range rollback IDs."""
        with IsolatedEnv("opensuse-tumbleweed") as env:
            env.install_standard_mocks(
                ["zypper", "snapper"],
                {
                    "snapper": {
                        "rows": [
                            {"id": "11", "type": "pre", "description": "zypp(zypper)"},
                            {"id": "12", "type": "post", "pre": "11", "description": "post"},
                        ]
                    }
                },
            )
            res = env.run_rpmx(["--output", "json", "history"])
            self.assertEqual(res.returncode, 0)
            entry12 = [e for e in res.item_data("history-entry") if e.get("id") == "12"]
            self.assertEqual(len(entry12), 1)
            self.assertEqual(entry12[0].get("rollback_id"), "11..12")

    # --- F8 boundaries ---

    def test_b_f8_elevated_worker_rejected_without_system(self) -> None:
        """Verify --elevated-worker is rejected with exit 2 unless --system is set."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            tb, _ = env.make_fhs_tarball("demo-1.0.tar.gz")
            res = env.run_rpmx(
                ["--elevated-worker", "--output", "json", "--yes", "install", "--from", "tarball", str(tb)],
                expect_start=False,
            )
            self.assertEqual(res.returncode, 2)
            self.assertEqual(res.error_events()[-1]["code"], "invalid_elevated_worker")

    def test_b_f8_elevated_worker_rejected_with_delete_data(self) -> None:
        """Verify --elevated-worker rejects --delete-data with exit 2."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            res = env.run_rpmx(
                [
                    "--elevated-worker",
                    "--output",
                    "json",
                    "--system",
                    "--yes",
                    "remove",
                    "--from",
                    "tarball",
                    "--delete-data",
                    "demo",
                ],
                expect_start=False,
            )
            self.assertEqual(res.returncode, 2)
            self.assertEqual(res.error_events()[-1]["code"], "invalid_elevated_worker")

    def test_b_f8_elevated_worker_rejected_with_from_native(self) -> None:
        """Verify --elevated-worker rejects --from native with exit 2."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            res = env.run_rpmx(
                ["--elevated-worker", "--output", "json", "--system", "--yes", "install", "--from", "native", "htop"],
                expect_start=False,
            )
            self.assertEqual(res.returncode, 2)
            self.assertEqual(res.error_events()[-1]["code"], "invalid_elevated_worker")

    def test_b_f8_elevated_worker_rejected_with_bad_sha256_and_dry_run(self) -> None:
        """Verify --elevated-worker rejects invalid --sha256 and --dry-run flags."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            tb, _ = env.make_fhs_tarball("demo-1.0.tar.gz")
            r_sha = env.run_rpmx(
                [
                    "--elevated-worker",
                    "--output",
                    "json",
                    "--system",
                    "--yes",
                    "install",
                    "--from",
                    "tarball",
                    "--sha256",
                    "not-hex",
                    str(tb),
                ],
                expect_start=False,
            )
            self.assertEqual(r_sha.returncode, 2)
            r_dry = env.run_rpmx(
                [
                    "--elevated-worker",
                    "--output",
                    "json",
                    "--system",
                    "--yes",
                    "--dry-run",
                    "install",
                    "--from",
                    "tarball",
                    str(tb),
                ],
                expect_start=False,
            )
            self.assertEqual(r_dry.returncode, 2)

    def test_b_f8_pkexec_exit_126_and_127_map_to_exit_12(self) -> None:
        """Verify pkexec exit codes 126 and 127 map to exit 12 elevation_failed."""
        for code in (126, 127):
            with IsolatedEnv("fedora-41-silverblue") as env:
                env.install_standard_mocks(
                    ["rpm-ostree", "pkexec"],
                    {"pkexec": {"exit": code, "stderr": "Not authorized\n"}},
                )
                res = env.run_rpmx(
                    ["--output", "json", "--yes", "install", "htop"],
                    extra_env={"RPMX_OSTREE_BOOTED": "1"},
                )
                self.assertEqual(res.returncode, 12)
                self.assertEqual(res.error_events()[-1]["code"], "elevation_failed")

    def test_b_f8_delete_data_refuses_symlink_and_preserves_protected_dirs(self) -> None:
        """Verify --delete-data refuses symlinked data paths and leaves target untouched."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            ai = env.make_appimage("SafeNotes-1.0.AppImage")
            self.assertEqual(
                env.run_rpmx(
                    ["--output", "json", "--yes", "install", "--from", "appimage", str(ai)],
                    extra_env={"RPMX_OSTREE_BOOTED": "0"},
                ).returncode,
                0,
            )
            secret_target = env.root / "secret-outside"
            secret_target.mkdir(parents=True, exist_ok=True)
            (secret_target / "token").write_text("keep", encoding="utf-8")
            (env.xdg_data / "SafeNotes").symlink_to(secret_target)

            res = env.run_rpmx(
                ["--output", "json", "--yes", "remove", "--from", "appimage", "--delete-data", "SafeNotes-1.0"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 1)
            self.assertTrue((secret_target / "token").is_file())
            self.assertTrue((env.appimage_dir / "SafeNotes-1.0.AppImage").is_file())

    def test_b_f8_missing_os_release_returns_exit_1(self) -> None:
        """Verify detect returns exit 1 when os-release is missing."""
        with IsolatedEnv("fedora-41-workstation") as env:
            (env.mock_dir / "os-release").unlink()
            res = env.run_rpmx(
                ["--output", "json", "detect"],
                extra_env={"RPMX_OS_RELEASE": str(env.root / "does-not-exist")},
            )
            self.assertEqual(res.returncode, 1)

    # --- F9 boundaries ---

    def test_b_f9_package_summary_omits_optional_version_and_summary_when_absent(self) -> None:
        """Verify package summaries omit version when absent and mark AppImages unverified."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            env.make_appimage("MinimalApp-1.0.AppImage")
            (env.appimage_dir / "MinimalApp-1.0.AppImage").write_text("#!/bin/sh\n", encoding="utf-8")
            os.chmod(env.appimage_dir / "MinimalApp-1.0.AppImage", 0o755)  # nosec B103
            res = env.run_rpmx(
                ["--output", "json", "search", "--from", "appimage", "MinimalApp"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            pkgs = res.item_data("package")
            self.assertEqual(len(pkgs), 1)
            self.assertNotIn("version", pkgs[0])
            assert_verified_field(pkgs[0], False)

    def test_b_f9_unicode_and_quotes_in_summary_preserve_valid_ndjson(self) -> None:
        """Verify UTF-8, quotes, and backslashes in summaries remain valid NDJSON."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "search_rows": [
                            {
                                "name": "ripgrep",
                                "summary": 'Fast "UTF-8" café 🚀 \\backslash search',
                                "repoid": "fedora",
                            }
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "ripgrep"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            self.assertIn("UTF-8", res.item_data("package")[0]["summary"])

    def test_b_f9_empty_search_results_emit_zero_items_and_exit_0(self) -> None:
        """Verify empty search results emit zero package items and exit 0."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(["dnf5"], {"dnf5": {"search_rows": []}})
            res = env.run_rpmx(
                ["--output", "json", "search", "zzzznonexistent"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            self.assertEqual(res.item_data("package"), [])

    def test_b_f9_broken_stdout_pipe_exits_0(self) -> None:
        """Verify closing stdout early produces exit 0 instead of a broken-pipe crash."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            rows = [
                {"name": f"pkg-{i}", "summary": "Long summary " * 5, "repoid": "fedora"}
                for i in range(40)
            ]
            env.install_standard_mocks(["dnf5"], {"dnf5": {"search_rows": rows}})
            proc = env.spawn_rpmx(
                ["--output", "json", "search", "pkg"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
                stderr=subprocess.DEVNULL,
            )
            assert proc.stdout is not None
            first_line = proc.stdout.readline()
            self.assertTrue(first_line)
            proc.stdout.close()
            rc = proc.wait(timeout=10)
            self.assertEqual(rc, 0)

    def test_b_f9_missing_explicit_rpmx_config_fails_with_exit_1(self) -> None:
        """Verify missing explicit RPMX_CONFIG exits 1."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.remove_config()
            res = env.run_rpmx(
                ["--output", "json", "list", "--installed"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 1)

    # --- F10 boundaries ---

    def test_b_f10_corrupt_xml_gz_degrades_gracefully_exit_0(self) -> None:
        """Verify corrupt gzipped AppStream XML omits verified and exits 0."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["flatpak"]\n\n[behavior]\noffline = true\n')
            env.write_appstream_xml("flathub", [], gzipped=True, corrupt=True)
            env.install_standard_mocks(
                ["dnf5", "flatpak"],
                {
                    "flatpak": {
                        "search_rows": [
                            {"id": "org.mozilla.firefox", "name": "Firefox", "remotes": "flathub"}
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "--from", "flatpak", "firefox"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            assert_verified_field(res.item_data("package")[0], None)

    def test_b_f10_truncated_xml_degrades_gracefully_exit_0(self) -> None:
        """Verify truncated AppStream XML does not emit verified=true and exits 0."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["flatpak"]\n\n[behavior]\noffline = true\n')
            env.write_appstream_xml(
                "flathub",
                [{"id": "org.mozilla.firefox", "name": "Firefox", "verified": True}],
                truncated=True,
            )
            env.install_standard_mocks(
                ["dnf5", "flatpak"],
                {
                    "flatpak": {
                        "search_rows": [
                            {"id": "org.mozilla.firefox", "name": "Firefox", "remotes": "flathub"}
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "--from", "flatpak", "firefox"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            self.assertNotEqual(res.item_data("package")[0].get("verified"), True)

    def test_b_f10_flathub_verification_verified_false_attr_emits_false(self) -> None:
        """Verify Flathub AppStream verified=false attribute emits boolean false."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["flatpak"]\n')
            env.write_appstream_xml(
                "flathub",
                [{"id": "org.example.FalseFlag", "name": "FalseFlag", "verified": False}],
            )
            env.install_standard_mocks(
                ["dnf5", "flatpak", "curl"],
                {
                    "flatpak": {
                        "search_rows": [
                            {"id": "org.example.FalseFlag", "name": "FalseFlag", "remotes": "flathub"}
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "--from", "flatpak", "falseflag"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            assert_verified_field(res.item_data("package")[0], False)

    def test_b_f10_remotes_flathub_beta_only_not_treated_as_flathub_verified(self) -> None:
        """Verify flathub-beta-only entries are not treated as verified by Flathub XML."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["flatpak"]\n\n[behavior]\noffline = true\n')
            env.write_appstream_xml(
                "flathub",
                [{"id": "org.mozilla.firefox", "name": "Firefox", "verified": True}],
            )
            env.install_standard_mocks(
                ["dnf5", "flatpak"],
                {
                    "flatpak": {
                        "search_rows": [
                            {"id": "org.mozilla.firefox", "name": "Firefox", "remotes": "flathub-beta"}
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "--from", "flatpak", "firefox"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            self.assertNotEqual(res.item_data("package")[0].get("verified"), True)

    def test_b_f10_flatpak_empty_search_falls_back_to_remote_ls_with_remotes(self) -> None:
        """Verify empty flatpak search falls back to remote-ls with remotes verification."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["flatpak"]\n')
            env.write_appstream_xml(
                "flathub",
                [{"id": "org.signal.Signal", "name": "Signal", "verified": True}],
            )
            env.install_standard_mocks(
                ["dnf5", "flatpak", "curl"],
                {
                    "flatpak": {
                        "search_rows": [],
                        "remote_ls_rows": [
                            {
                                "id": "org.signal.Signal",
                                "name": "Signal",
                                "version": "7.0",
                                "summary": "Private Messenger",
                                "remotes": "flathub",
                            }
                        ],
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "--from", "flatpak", "signal"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            pkgs = res.item_data("package")
            self.assertEqual(len(pkgs), 1)
            assert_verified_field(pkgs[0], True)

    def test_b_f10_flathub_api_http_error_or_bad_json_degrades_to_none(self) -> None:
        """Verify Flathub API failure degrades gracefully by omitting verified."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["flatpak"]\n')
            env.install_standard_mocks(
                ["dnf5", "flatpak", "curl"],
                {
                    "flatpak": {
                        "search_rows": [
                            {"id": "org.mozilla.firefox", "name": "Firefox", "remotes": "flathub"}
                        ]
                    },
                    "curl": {"fail_all": True},
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "--from", "flatpak", "firefox"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            assert_verified_field(res.item_data("package")[0], None)

    # --- F11 boundaries ---

    def test_b_f11_repoquery_failure_degrades_to_omitted_verified_exit_0(self) -> None:
        """Verify dnf5 repoquery failure omits verified and exits 0."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "search_rows": [{"name": "ripgrep", "summary": "Fast grep"}],
                        "repoquery_exit": 1,
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "ripgrep"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            assert_verified_field(res.item_data("package")[0], None)

    def test_b_f11_fedora_modular_and_updates_modular_verified_true(self) -> None:
        """Verify fedora-modular and updates-modular repos emit verified=true."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["dnf"],
                {
                    "dnf": {
                        "search_rows": [
                            {"name": "nodejs", "summary": "JS runtime", "repoid": "fedora-modular"},
                            {"name": "postgresql", "summary": "DB", "repoid": "updates-modular"},
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "runtime"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            by_name = {p["name"]: p for p in res.item_data("package")}
            assert_verified_field(by_name["nodejs"], True)
            assert_verified_field(by_name["postgresql"], True)

    def test_b_f11_installed_at_system_prefix_repo_handled_cleanly(self) -> None:
        """Verify dnf5 @System repoid entries parse cleanly without error."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "search_rows": [
                            {"name": "bash", "summary": "Shell", "repoid": "@System"}
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "bash"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            self.assertEqual(len(res.item_data("package")), 1)

    def test_b_f11_third_party_google_chrome_repo_verified_false(self) -> None:
        """Verify third-party google-chrome repo emits verified=false."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "search_rows": [
                            {"name": "google-chrome-stable", "summary": "Browser", "repoid": "google-chrome"}
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "chrome"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            assert_verified_field(res.item_data("package")[0], False)

    def test_b_f11_leading_whitespace_flag_query_rejected_cleanly(self) -> None:
        """Verify leading-whitespace flag-like search queries are rejected before dnf5 runs."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(["dnf5"])
            res = env.run_rpmx(
                ["--output", "json", "search", " -evil-flag"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertEqual(env.read_invocations("dnf5"), [])

    # --- F12 boundaries ---

    def test_b_f12_obs_url_sharing_download_opensuse_org_host_must_be_false(self) -> None:
        """Verify OBS /repositories/ paths on download.opensuse.org emit verified=false."""
        with IsolatedEnv("opensuse-tumbleweed") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["zypper"],
                {
                    "zypper": {
                        "repos": [
                            {
                                "alias": "shells_fish",
                                "url": "https://download.opensuse.org/repositories/shells:/fish:/release:/3/openSUSE_Tumbleweed/",
                            }
                        ],
                        "solvables": [
                            {"name": "fish", "repository": "shells_fish", "summary": "Fish shell"}
                        ],
                    }
                },
            )
            res = env.run_rpmx(["--output", "json", "search", "fish"])
            self.assertEqual(res.returncode, 0)
            assert_verified_field(res.item_data("package")[0], False)

    def test_b_f12_opensuse_leap_15_6_distribution_url_verified_true(self) -> None:
        """Verify official Leap 15.6 distribution repository URL emits verified=true."""
        with IsolatedEnv("opensuse-leap-15.6") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["zypper"],
                {
                    "zypper": {
                        "repos": [
                            {
                                "alias": "repo-oss",
                                "url": "https://download.opensuse.org/distribution/leap/15.6/repo/oss/",
                            }
                        ],
                        "solvables": [
                            {"name": "htop", "repository": "repo-oss", "summary": "Process viewer"}
                        ],
                    }
                },
            )
            res = env.run_rpmx(["--output", "json", "search", "htop"])
            self.assertEqual(res.returncode, 0)
            assert_verified_field(res.item_data("package")[0], True)

    def test_b_f12_opensuse_slowroll_url_verified_true(self) -> None:
        """Verify official openSUSE Slowroll repository URL emits verified=true."""
        with IsolatedEnv("opensuse-tumbleweed") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["zypper"],
                {
                    "zypper": {
                        "repos": [
                            {
                                "alias": "base-oss",
                                "url": "https://download.opensuse.org/slowroll/repo/oss/",
                            }
                        ],
                        "solvables": [
                            {"name": "ripgrep", "repository": "base-oss", "summary": "Search"}
                        ],
                    }
                },
            )
            res = env.run_rpmx(["--output", "json", "search", "ripgrep"])
            self.assertEqual(res.returncode, 0)
            assert_verified_field(res.item_data("package")[0], True)

    def test_b_f12_opensuse_leap_16_ris_alias_verified_true(self) -> None:
        """Verify official openSUSE Leap 16 RIS repository alias emits verified=true."""
        with IsolatedEnv("opensuse-leap-15.6") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["zypper"],
                {
                    "zypper": {
                        "repos": [
                            {
                                "alias": "openSUSE:repo-non-oss",
                                "url": "https://cdn.opensuse.org/distribution/leap/16.0/repo/non-oss/",
                            }
                        ],
                        "solvables": [
                            {"name": "unrar", "repository": "openSUSE:repo-non-oss", "summary": "Unarchiver"}
                        ],
                    }
                },
            )
            res = env.run_rpmx(["--output", "json", "search", "unrar"])
            self.assertEqual(res.returncode, 0)
            assert_verified_field(res.item_data("package")[0], True)

    def test_b_f12_zypper_se_exit_106_with_solvable_list_succeeds(self) -> None:
        """Verify zypper search exit 106 with solvables still succeeds and verifies entries."""
        with IsolatedEnv("opensuse-tumbleweed") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["zypper"],
                {
                    "zypper": {
                        "se_exit": 106,
                        "repos": [
                            {
                                "alias": "repo-oss",
                                "url": "https://download.opensuse.org/tumbleweed/repo/oss/",
                            }
                        ],
                        "solvables": [
                            {"name": "ripgrep", "repository": "repo-oss", "summary": "Cached"}
                        ],
                    }
                },
            )
            res = env.run_rpmx(["--output", "json", "search", "ripgrep"])
            self.assertEqual(res.returncode, 0)
            assert_verified_field(res.item_data("package")[0], True)

    def test_b_f12_github_releases_delete_data_preserves_owner_and_dotdirs(self) -> None:
        """Verify github-releases --delete-data removes repo data while keeping owner and dotfiles."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5", "curl"])
            ai = env.make_appimage("mygh-1.0.AppImage")
            ai_bytes = ai.read_bytes()
            import hashlib

            sha = hashlib.sha256(ai_bytes).hexdigest()
            env.set_scenario(
                {
                    "curl": {
                        "routes": {
                            "repos/acme/mygh/releases/latest": {
                                "tag_name": "v1.0.0",
                                "body": "Release 1.0",
                                "assets": [
                                    {
                                        "name": "mygh-1.0-x86_64.AppImage",
                                        "browser_download_url": "https://github.com/acme/mygh/releases/download/v1.0.0/mygh-1.0-x86_64.AppImage",
                                        "size": len(ai_bytes),
                                    }
                                ],
                            },
                            "mygh-1.0-x86_64.AppImage": ai.read_text(encoding="utf-8"),
                        }
                    }
                }
            )
            inst = env.run_rpmx(
                [
                    "--output",
                    "json",
                    "--yes",
                    "install",
                    "--from",
                    "github-releases",
                    "--sha256",
                    sha,
                    "acme/mygh",
                ],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(inst.returncode, 0, inst.stderr)
            repo_data = env.xdg_data / "mygh"
            owner_data = env.xdg_data / "acme"
            dot_dir = env.home_dir / ".mygh"
            for d in (repo_data, owner_data, dot_dir):
                d.mkdir(parents=True, exist_ok=True)
                (d / "f").write_text("x", encoding="utf-8")

            rm = env.run_rpmx(
                ["--output", "json", "--yes", "remove", "--from", "github-releases", "--delete-data", "acme/mygh"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(rm.returncode, 0)
            self.assertFalse(repo_data.exists())
            self.assertTrue(owner_data.exists())
            self.assertTrue(dot_dir.exists())

    # --- F13 boundaries ---

    def test_b_f13_text_output_with_brackets_in_summary_no_false_verified(self) -> None:
        """Verify bracketed text inside summaries does not trigger a false [verified] match."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "search_rows": [
                            {
                                "name": "community-tool",
                                "summary": "Community [unofficial] tool",
                                "repoid": "rpmfusion-free",
                            }
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "text", "search", "community-tool"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            assert_text_verified_badge(res.stdout, "community-tool", False)

    def test_b_f13_search_from_unknown_source_returns_exit_15(self) -> None:
        """Verify search --from an unknown provider returns exit 15 unknown_source."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            res = env.run_rpmx(
                ["--output", "json", "search", "--from", "no-such-source", "ripgrep"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 15)
            self.assertEqual(res.error_events()[-1]["code"], "unknown_source")

    def test_b_f13_multi_provider_skips_rpm_ostree_unsupported_op(self) -> None:
        """Verify multi-source search skips unsupported rpm-ostree search and returns Flatpak."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.write_config('[sources]\nenabled = ["native", "flatpak"]\n')
            env.write_appstream_xml(
                "flathub", [{"id": "org.kde.krita", "name": "Krita", "verified": True}]
            )
            env.install_standard_mocks(
                ["rpm-ostree", "flatpak", "curl"],
                {
                    "flatpak": {
                        "search_rows": [
                            {"id": "org.kde.krita", "name": "Krita", "remotes": "flathub"}
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "krita"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 0)
            pkgs = res.item_data("package")
            self.assertEqual(len(pkgs), 1)
            assert_verified_field(pkgs[0], True)

    def test_b_f13_sigterm_cancels_cleanly_with_exit_14(self) -> None:
        """Verify SIGTERM terminates search cleanly with exit 14 and valid NDJSON."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["dnf5"],
                {"dnf5": {"sleep_secs": 10}},
            )
            proc = env.spawn_rpmx(
                ["--output", "json", "search", "ripgrep"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            time.sleep(0.35)
            os.killpg(proc.pid, signal.SIGTERM)
            stdout, _ = proc.communicate(timeout=10)
            self.assertEqual(proc.returncode, 14)
            lines = [ln for ln in stdout.splitlines() if ln.strip()]
            if lines:
                events = validate_v1_ndjson(
                    stdout,
                    proc.returncode,
                    expect_done=False,
                    expect_start=True,
                )
                dones = [e for e in events if e.get("type") == "done"]
                if dones:
                    self.assertEqual(len(dones), 1)
                    self.assertEqual(events[-1].get("type"), "done")
                    self.assertEqual(dones[0].get("exit_code"), 14)
                    self.assertFalse(dones[0].get("ok"))

    def test_b_f13_ambiguous_ask_scope_without_user_or_system_exits_2(self) -> None:
        """Verify flatpak scope=ask without --user or --system exits 2 ambiguous_scope."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[flatpak]\nscope = "ask"\n')
            env.install_standard_mocks(["dnf5", "flatpak"])
            res = env.run_rpmx(
                ["--output", "json", "--yes", "install", "--from", "flatpak", "org.example.App"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 2)
            self.assertEqual(res.error_events()[-1]["code"], "ambiguous_scope")

    # --- F14 boundaries ---

    def test_b_f14_gui_missing_rpmx_cli_bin_check_updates_exits_1(self) -> None:
        """Verify rpmx-gui --check-updates exits 1 when RPMX_CLI_BIN is missing."""
        with IsolatedEnv() as env:
            import shutil
            from tests.e2e.harness.harness import resolve_rpmx_gui_bin

            isolated_dir = env.root / "isolated-gui"
            isolated_dir.mkdir(parents=True, exist_ok=True)
            isolated_gui = isolated_dir / "rpmx-gui"
            shutil.copy2(resolve_rpmx_gui_bin(), isolated_gui)
            res = env.run_rpmx_gui(
                ["--check-updates"],
                bin_path=isolated_gui,
                extra_env={
                    "RPMX_CLI_BIN": str(env.root / "missing-rpmx"),
                    "PATH": str(env.root / "empty-path"),
                },
            )
            self.assertEqual(res.returncode, 1)

    def test_b_f14_gui_propagates_nonzero_exit_from_mock_rpmx(self) -> None:
        """Verify rpmx-gui --check-updates propagates nonzero exit codes from rpmx."""
        with IsolatedEnv() as env:
            cli = env.make_mock_rpmx(
                """#!/bin/sh
echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"start","command":"list","dry_run":false,"elevated":false}'
echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"error","code":"backend_error","message":"dnf failed"}'
echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"done","ok":false,"exit_code":13,"staged":false,"reboot_required":false}'
exit 13
"""
            )
            res = env.run_rpmx_gui(["--check-updates"], extra_env={"RPMX_CLI_BIN": str(cli)})
            self.assertEqual(res.returncode, 13)

    def test_b_f14_gui_check_updates_parses_all_three_verified_states(self) -> None:
        """Verify --check-updates counts items with verified true, false, and omitted."""
        with IsolatedEnv() as env:
            cli = env.make_mock_rpmx(
                """#!/bin/sh
echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"start","command":"list","dry_run":false,"elevated":false}'
echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"package","data":{"name":"a","version":"1","source":"flatpak","installed":false,"verified":true}}'
echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"package","data":{"name":"b","version":"1","source":"copr","installed":false,"verified":false}}'
echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"package","data":{"name":"c","version":"1","source":"native","installed":false}}'
echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}'
"""
            )
            res = env.run_rpmx_gui(["--check-updates"], extra_env={"RPMX_CLI_BIN": str(cli)})
            self.assertEqual(res.returncode, 0)
            self.assertIn("3 updates available.", res.stdout)

    def test_b_f14_gui_invalid_tab_arg_exits_2(self) -> None:
        """Verify invalid --tab argument exits 2."""
        with IsolatedEnv() as env:
            res = env.run_rpmx_gui(["--tab", "nonexistent-tab"])
            self.assertEqual(res.returncode, 2)

    def test_b_f14_gui_reset_cache_and_check_updates_succeeds(self) -> None:
        """Verify --reset-cache combined with --check-updates reports up-to-date exit 0."""
        with IsolatedEnv() as env:
            cli = env.make_mock_rpmx(
                """#!/bin/sh
echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"start","command":"list","dry_run":false,"elevated":false}'
echo '{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}'
"""
            )
            res = env.run_rpmx_gui(
                ["--reset-cache", "--check-updates"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
            )
            self.assertEqual(res.returncode, 0)
            self.assertIn("System is up to date.", res.stdout)


def load_tests(
    loader: unittest.TestLoader,
    standard_tests: unittest.TestSuite,
    pattern: str | None,
) -> unittest.TestSuite:
    """Include GUI polish boundary tests when unittest discovers this module without a pattern."""
    if pattern is None:
        from tests.e2e.suites.tier2_boundaries import test_tier2_gui_polish_boundaries

        standard_tests.addTests(loader.loadTestsFromModule(test_tier2_gui_polish_boundaries))
    return standard_tests


if __name__ == "__main__":
    unittest.main()
