"""Tier 1 Feature Coverage for R1: Immutable Distributions & Elevation/Split-State (F1–F8)."""

from __future__ import annotations

import os
import stat
import unittest
from pathlib import Path

from tests.e2e.harness.harness import IsolatedEnv


def _silverblue_status(
    *,
    requested: list[str] | None = None,
    requested_local: list[str] | None = None,
    booted_id: str = "fedora-41-booted-deploy-111",
    rollback_id: str = "fedora-41-prev-deploy-000",
    with_rollback: bool = True,
) -> dict:
    """Build a mock rpm-ostree status payload for Fedora Silverblue deployments."""
    deployments = [
        {
            "id": booted_id,
            "version": "41.20241101.0",
            "booted": True,
            "timestamp": 1730460000,
            "requested-packages": requested or [],
            "requested-local-packages": requested_local or [],
            "requested-local-fileoverride-packages": [],
        }
    ]
    if with_rollback:
        deployments.append(
            {
                "id": rollback_id,
                "version": "41.20241025.0",
                "booted": False,
                "timestamp": 1729850000,
                "requested-packages": [],
                "requested-local-packages": [],
                "requested-local-fileoverride-packages": [],
            }
        )
    return {"deployments": deployments}


class TestFeature1RpmOstreeNotFound(unittest.TestCase):
    """F1: rpm-ostree 'is not currently requested' maps to exit 15 (NotFound)."""

    def test_f1_uninstall_not_requested_json_returns_exit_15(self) -> None:
        """Verify JSON remove returns exit 15 not_found when rpm-ostree reports not requested."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"],
                {
                    "rpm_ostree": {
                        "status_json": _silverblue_status(),
                        "uninstall_exit": 1,
                        "uninstall_stderr": "error: Package/capability 'ghostpkg' is not currently requested\n",
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "--yes", "remove", "ghostpkg"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 15)
            errs = res.error_events()
            self.assertTrue(errs)
            self.assertEqual(errs[-1]["code"], "not_found")

    def test_f1_uninstall_not_requested_text_returns_exit_15(self) -> None:
        """Verify text remove returns exit 15 when rpm-ostree reports not requested."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"],
                {
                    "rpm_ostree": {
                        "status_json": _silverblue_status(),
                        "uninstall_exit": 1,
                        "uninstall_stderr": "error: Package/capability 'ghostpkg' is not currently requested\n",
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "text", "--yes", "remove", "ghostpkg"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 15)
            self.assertIn("not currently requested", res.stderr.lower())

    def test_f1_uninstall_not_requested_case_insensitive_variant(self) -> None:
        """Verify not-requested error detection is case-insensitive."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"],
                {
                    "rpm_ostree": {
                        "status_json": _silverblue_status(),
                        "uninstall_exit": 1,
                        "uninstall_stderr": "Error: Package 'Vim' Is Not Currently Requested.\n",
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "--yes", "remove", "Vim"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 15)
            self.assertEqual(res.error_events()[-1]["code"], "not_found")

    def test_f1_uninstall_not_requested_stdout_only_returns_exit_15(self) -> None:
        """Verify not-requested message on stdout alone maps to exit 15."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"],
                {
                    "rpm_ostree": {
                        "status_json": _silverblue_status(),
                        "uninstall_exit": 1,
                        "uninstall_stdout": "Package 'htop' is not currently requested\n",
                        "uninstall_stderr": "",
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "--yes", "remove", "htop"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 15)
            self.assertEqual(res.error_events()[-1]["code"], "not_found")

    def test_f1_uninstall_generic_backend_failure_remains_exit_13(self) -> None:
        """Verify unrelated rpm-ostree uninstall failures keep exit code 13."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"],
                {
                    "rpm_ostree": {
                        "status_json": _silverblue_status(requested=["htop"]),
                        "uninstall_exit": 1,
                        "uninstall_stderr": "error: Transaction failed: GPG verification error\n",
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "--yes", "remove", "htop"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 13)
            self.assertEqual(res.error_events()[-1]["code"], "backend_error")


class TestFeature2RpmOstreeOfflinePropagation(unittest.TestCase):
    """F2: rpm-ostree offline propagation (-C / --cache-only)."""

    def _enable_offline(self, env: IsolatedEnv, offline: bool = True) -> None:
        """Write isolated rpmx config enabling only native source with offline toggle."""
        env.write_config(
            "[sources]\n"
            'enabled = ["native"]\n\n'
            "[behavior]\n"
            f"offline = {'true' if offline else 'false'}\n"
        )

    def test_f2_list_updates_offline_passes_cache_flag(self) -> None:
        """Verify list --updates passes cache-only flag to rpm-ostree when offline."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            self._enable_offline(env, True)
            env.install_standard_mocks(
                ["rpm-ostree"],
                {"rpm_ostree": {"check_stdout": "Version: 41.20241110.0\n", "check_exit": 0}},
            )
            res = env.run_rpmx(
                ["--output", "json", "list", "--updates"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 0)
            inv = env.read_invocations("rpm-ostree")
            self.assertTrue(inv)
            args = inv[-1]["argv"]
            self.assertTrue(
                any(f in args for f in ("-C", "--cache-only", "--cacheonly")),
                f"Expected offline cache flag in rpm-ostree args, got {args!r}",
            )

    def test_f2_plan_upgrade_offline_passes_cache_flag(self) -> None:
        """Verify upgrade plan passes cache-only flag to rpm-ostree when offline."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            self._enable_offline(env, True)
            env.install_standard_mocks(
                ["rpm-ostree"],
                {"rpm_ostree": {"preview_exit": 77}},
            )
            res = env.run_rpmx(
                ["--output", "json", "upgrade"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 10)
            inv = env.read_invocations("rpm-ostree")
            self.assertTrue(inv)
            args = inv[-1]["argv"]
            self.assertTrue(
                any(f in args for f in ("-C", "--cache-only", "--cacheonly")),
                f"Expected offline cache flag in rpm-ostree upgrade --preview args, got {args!r}",
            )

    def test_f2_apply_upgrade_offline_passes_cache_flag_and_staged(self) -> None:
        """Verify offline upgrade apply passes cache-only flag and reports staged reboot."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            self._enable_offline(env, True)
            env.install_standard_mocks(
                ["rpm-ostree"],
                {"rpm_ostree": {"upgrade_exit": 0}},
            )
            res = env.run_rpmx(
                ["--output", "json", "--yes", "upgrade"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 0)
            done = res.done_event()
            self.assertTrue(done["staged"])
            self.assertTrue(done["reboot_required"])
            inv = env.read_invocations("rpm-ostree")
            args = inv[-1]["argv"]
            self.assertTrue(
                any(f in args for f in ("-C", "--cache-only", "--cacheonly")),
                f"Expected offline cache flag in rpm-ostree apply upgrade args, got {args!r}",
            )

    def test_f2_apply_install_offline_propagates_cache_flag(self) -> None:
        """Verify offline install apply propagates cache-only flag to rpm-ostree."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            self._enable_offline(env, True)
            env.install_standard_mocks(["rpm-ostree"], {"rpm_ostree": {"install_exit": 0}})
            res = env.run_rpmx(
                ["--output", "json", "--yes", "install", "htop"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 0)
            done = res.done_event()
            self.assertTrue(done["staged"])
            self.assertTrue(done["reboot_required"])
            inv = [r for r in env.read_invocations("rpm-ostree") if "install" in r["argv"]]
            self.assertTrue(inv)
            args = inv[-1]["argv"]
            self.assertTrue(
                any(f in args for f in ("-C", "--cache-only", "--cacheonly")),
                f"Expected offline cache flag in rpm-ostree install args, got {args!r}",
            )

    def test_f2_online_mode_omits_cache_flag(self) -> None:
        """Verify online rpm-ostree update check omits cache-only flags."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            self._enable_offline(env, False)
            env.install_standard_mocks(
                ["rpm-ostree"],
                {"rpm_ostree": {"check_exit": 77}},
            )
            res = env.run_rpmx(
                ["--output", "json", "list", "--updates"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 0)
            inv = env.read_invocations("rpm-ostree")
            self.assertTrue(inv)
            args = inv[-1]["argv"]
            self.assertFalse(
                any(f in args for f in ("-C", "--cache-only", "--cacheonly")),
                f"Did not expect offline flag in online mode, got {args!r}",
            )


class TestFeature3RpmOstreePlanRemoveHistoryRollbackInfo(unittest.TestCase):
    """F3: rpm-ostree plan(Remove), history().rollback_id, Rollback tx_id, info()."""

    def test_f3_plan_remove_unlayered_package_exits_15(self) -> None:
        """Verify planning removal of an unlayered package exits 15 not_found."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"],
                {"rpm_ostree": {"status_json": _silverblue_status(requested=["htop"])}},
            )
            res = env.run_rpmx(
                ["--output", "json", "remove", "notlayered"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 15)
            self.assertEqual(res.error_events()[-1]["code"], "not_found")

    def test_f3_plan_remove_layered_package_exits_10(self) -> None:
        """Verify planning removal of a layered package exits 10 requiring elevation and reboot."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"],
                {"rpm_ostree": {"status_json": _silverblue_status(requested=["htop"])}},
            )
            res = env.run_rpmx(
                ["--output", "json", "remove", "htop"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 10)
            confirm = res.confirm_event()
            self.assertIsNotNone(confirm)
            self.assertTrue(confirm["reboot_required"])
            self.assertTrue(confirm["requires_elevation"])

    def test_f3_history_populates_rollback_id(self) -> None:
        """Verify rpm-ostree history entries expose rollback_id values."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"],
                {
                    "rpm_ostree": {
                        "status_json": _silverblue_status(
                            booted_id="deploy-booted-1",
                            rollback_id="deploy-prev-0",
                            with_rollback=True,
                        )
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "history"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 0)
            entries = res.item_data("history-entry")
            self.assertGreaterEqual(len(entries), 2)
            rollback_ids = [e.get("rollback_id") for e in entries if e.get("rollback_id")]
            self.assertTrue(
                rollback_ids,
                f"Expected at least one rpm-ostree history entry with rollback_id, got {entries!r}",
            )

    def test_f3_rollback_valid_tx_id_plans_10_and_applies_0(self) -> None:
        """Verify valid deployment tx_id plans exit 10 and applies as staged exit 0."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"],
                {
                    "rpm_ostree": {
                        "status_json": _silverblue_status(
                            booted_id="deploy-booted-1",
                            rollback_id="deploy-prev-0",
                            with_rollback=True,
                        )
                    }
                },
            )
            plan = env.run_rpmx(
                ["--output", "json", "rollback", "deploy-prev-0"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(plan.returncode, 10)
            self.assertTrue(plan.done_event()["reboot_required"])

            apply_res = env.run_rpmx(
                ["--output", "json", "--yes", "rollback", "deploy-prev-0"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(apply_res.returncode, 0)
            done = apply_res.done_event()
            self.assertTrue(done["staged"])
            self.assertTrue(done["reboot_required"])

    def test_f3_rollback_invalid_tx_id_returns_exit_15(self) -> None:
        """Verify nonexistent rpm-ostree deployment ID exits 15 not_found."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"],
                {"rpm_ostree": {"status_json": _silverblue_status()}},
            )
            res = env.run_rpmx(
                ["--output", "json", "rollback", "nonexistent-deploy-id"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 15)
            self.assertEqual(res.error_events()[-1]["code"], "not_found")

    def test_f3_info_layered_package_succeeds_and_missing_exits_15(self) -> None:
        """Verify info succeeds for layered packages and exits 15 for missing ones."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree"],
                {"rpm_ostree": {"status_json": _silverblue_status(requested=["htop"])}},
            )
            ok = env.run_rpmx(
                ["--output", "json", "info", "htop"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(ok.returncode, 0)
            infos = ok.item_data("package-info")
            self.assertEqual(len(infos), 1)
            self.assertEqual(infos[0]["name"], "htop")
            self.assertTrue(infos[0]["installed"])

            miss = env.run_rpmx(
                ["--output", "json", "info", "definitely-missing-pkg"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(miss.returncode, 15)


class TestFeature4CoprGatingOnAtomic(unittest.TestCase):
    """F4: CoprProvider gated when dnf/dnf5 absent on Fedora Atomic (rpm-ostree)."""

    def test_f4_silverblue_sources_list_does_not_expose_copr_as_usable(self) -> None:
        """Verify Silverblue sources list omits COPR when dnf/dnf5 are unavailable."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.write_config(
                "[sources]\n"
                'enabled = ["native", "flatpak", "copr"]\n'
            )
            env.install_standard_mocks(["rpm-ostree", "flatpak", "curl"])
            res = env.run_rpmx(
                ["--output", "json", "sources", "list"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            # No dnf/dnf5 in MOCK_BACKEND -> copr must NOT execute `dnf copr list` and fail with NotFound
            self.assertEqual(res.returncode, 0)
            copr_sources = [
                s for s in res.item_data("source") if s.get("source") == "copr"
            ]
            self.assertEqual(
                copr_sources,
                [],
                f"CoprProvider should not be auto-usable on Atomic without dnf/dnf5: {copr_sources!r}",
            )

    def test_f4_silverblue_multi_search_with_copr_enabled_succeeds(self) -> None:
        """Verify Silverblue multi-source search still returns Flatpak when COPR is gated."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.write_config(
                "[sources]\n"
                'enabled = ["native", "flatpak", "copr"]\n'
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
                    },
                    "curl": {"routes": {"copr": {"items": []}}},
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "firefox"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 0)
            pkgs = res.item_data("package")
            self.assertTrue(any(p["name"] == "org.mozilla.firefox" for p in pkgs))

    def test_f4_workstation_with_dnf5_keeps_copr_auto_usable(self) -> None:
        """Verify Fedora Workstation with dnf5 keeps COPR active in multi-source search."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config(
                "[sources]\n"
                'enabled = ["native", "copr"]\n'
            )
            env.install_standard_mocks(
                ["dnf5", "curl"],
                {
                    "dnf5": {
                        "search_rows": [{"name": "lazygit", "summary": "Git TUI", "repoid": "fedora"}],
                        "copr_list": [],
                    },
                    "curl": {
                        "routes": {
                            "project/search": {
                                "items": [
                                    {"full_name": "atim/lazygit", "description": "COPR lazygit"}
                                ]
                            }
                        }
                    },
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "lazygit"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            sources = {p["source"] for p in res.item_data("package")}
            self.assertIn("copr", sources)

    def test_f4_silverblue_explicit_from_copr_search_does_not_crash(self) -> None:
        """Verify explicit --from copr search on Silverblue returns a structured error."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(["rpm-ostree", "curl"])
            res = env.run_rpmx(
                ["--output", "json", "search", "--from", "copr", "lazygit"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertIn(res.returncode, (1, 15))
            self.assertTrue(res.error_events())

    def test_f4_silverblue_explicit_from_copr_install_never_spawns_pkexec(self) -> None:
        """Verify explicit --from copr install on Silverblue fails without invoking pkexec."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(["rpm-ostree", "pkexec"])
            res = env.run_rpmx(
                ["--output", "json", "--yes", "install", "--from", "copr", "atim/lazygit"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertEqual(env.read_invocations("pkexec"), [])


class TestFeature5TransactionalUpdatePlanParity(unittest.TestCase):
    """F5: transactional-update plan() rejects SourceAdd/Disable/Remove with UnsupportedOp (exit 1)."""

    def test_f5_plan_source_add_exits_1_unsupported(self) -> None:
        """Verify transactional-update rejects sources add planning with exit 1."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.install_standard_mocks(["transactional-update", "zypper"])
            res = env.run_rpmx(
                ["--output", "json", "sources", "add", "myrepo", "https://example.com/repo"]
            )
            self.assertEqual(res.returncode, 1)
            self.assertEqual(res.error_events()[-1]["code"], "unsupported_operation")

    def test_f5_plan_source_disable_exits_1_unsupported(self) -> None:
        """Verify transactional-update rejects sources disable planning with exit 1."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.install_standard_mocks(["transactional-update", "zypper"])
            res = env.run_rpmx(["--output", "json", "sources", "disable", "myrepo"])
            self.assertEqual(res.returncode, 1)
            self.assertEqual(res.error_events()[-1]["code"], "unsupported_operation")

    def test_f5_plan_source_remove_exits_1_unsupported(self) -> None:
        """Verify transactional-update rejects sources remove planning with exit 1."""
        with IsolatedEnv("opensuse-microos") as env:
            env.install_standard_mocks(["transactional-update", "zypper"])
            res = env.run_rpmx(["--output", "json", "sources", "remove", "myrepo"])
            self.assertEqual(res.returncode, 1)
            self.assertEqual(res.error_events()[-1]["code"], "unsupported_operation")

    def test_f5_apply_source_add_matches_plan_unsupported_without_pkexec(self) -> None:
        """Verify applying sources add fails unsupported without invoking pkexec or tu."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.install_standard_mocks(["transactional-update", "zypper", "pkexec"])
            res = env.run_rpmx(
                ["--output", "json", "--yes", "sources", "add", "myrepo", "https://example.com/repo"]
            )
            self.assertEqual(res.returncode, 1)
            self.assertEqual(res.error_events()[-1]["code"], "unsupported_operation")
            self.assertEqual(env.read_invocations("pkexec"), [])
            self.assertEqual(env.read_invocations("transactional-update"), [])

    def test_f5_sources_list_remains_supported_via_zypper(self) -> None:
        """Verify sources list continues working via zypper on transactional-update hosts."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.install_standard_mocks(
                ["transactional-update", "zypper"],
                {
                    "zypper": {
                        "repos": [
                            {
                                "alias": "repo-oss",
                                "name": "Main Repository",
                                "url": "https://download.opensuse.org/tumbleweed/repo/oss/",
                            }
                        ]
                    }
                },
            )
            res = env.run_rpmx(["--output", "json", "sources", "list"])
            self.assertEqual(res.returncode, 0)
            native_sources = [s for s in res.item_data("source") if s.get("source") == "native"]
            self.assertEqual(len(native_sources), 1)


class TestFeature6ZypperPlanOfflineNoRefresh(unittest.TestCase):
    """F6: ZypperAdapter::plan() propagates --no-refresh when offline = true."""

    def _set_offline(self, env: IsolatedEnv, offline: bool) -> None:
        """Write isolated rpmx config enabling only native source with offline mode."""
        env.write_config(
            "[sources]\n"
            'enabled = ["native"]\n\n'
            "[behavior]\n"
            f"offline = {'true' if offline else 'false'}\n"
        )

    def test_f6_zypper_plan_install_offline_passes_no_refresh(self) -> None:
        """Verify offline zypper install planning passes --no-refresh."""
        with IsolatedEnv("opensuse-tumbleweed") as env:
            self._set_offline(env, True)
            env.install_standard_mocks(["zypper"])
            res = env.run_rpmx(["--output", "json", "install", "ripgrep"])
            self.assertEqual(res.returncode, 10)
            inv = env.read_invocations("zypper")
            self.assertTrue(inv)
            self.assertIn("--no-refresh", inv[-1]["argv"])

    def test_f6_zypper_plan_remove_offline_passes_no_refresh(self) -> None:
        """Verify offline zypper remove planning passes --no-refresh."""
        with IsolatedEnv("opensuse-leap-15.6") as env:
            self._set_offline(env, True)
            env.install_standard_mocks(["zypper"])
            res = env.run_rpmx(["--output", "json", "remove", "ripgrep"])
            self.assertEqual(res.returncode, 10)
            inv = env.read_invocations("zypper")
            self.assertTrue(inv)
            self.assertIn("--no-refresh", inv[-1]["argv"])

    def test_f6_zypper_plan_upgrade_offline_passes_no_refresh(self) -> None:
        """Verify offline zypper upgrade planning passes --no-refresh."""
        with IsolatedEnv("opensuse-tumbleweed") as env:
            self._set_offline(env, True)
            env.install_standard_mocks(["zypper"])
            res = env.run_rpmx(["--output", "json", "upgrade"])
            self.assertEqual(res.returncode, 10)
            inv = env.read_invocations("zypper")
            self.assertTrue(inv)
            self.assertIn("--no-refresh", inv[-1]["argv"])

    def test_f6_transactional_update_plan_install_offline_passes_no_refresh(self) -> None:
        """Verify offline transactional-update install planning passes --no-refresh to zypper."""
        with IsolatedEnv("opensuse-aeon") as env:
            self._set_offline(env, True)
            env.install_standard_mocks(["transactional-update", "zypper"])
            res = env.run_rpmx(["--output", "json", "install", "ripgrep"])
            self.assertEqual(res.returncode, 10)
            self.assertTrue(res.done_event()["reboot_required"])
            inv = env.read_invocations("zypper")
            self.assertTrue(inv)
            self.assertIn("--no-refresh", inv[-1]["argv"])

    def test_f6_zypper_plan_online_omits_no_refresh(self) -> None:
        """Verify online zypper install planning omits --no-refresh."""
        with IsolatedEnv("opensuse-tumbleweed") as env:
            self._set_offline(env, False)
            env.install_standard_mocks(["zypper"])
            res = env.run_rpmx(["--output", "json", "install", "ripgrep"])
            self.assertEqual(res.returncode, 10)
            inv = env.read_invocations("zypper")
            self.assertTrue(inv)
            self.assertNotIn("--no-refresh", inv[-1]["argv"])


class TestFeature7TransactionalUpdateRollbackAndDocs(unittest.TestCase):
    """F7: transactional-update single snapshot IDs, snapper validation, rollback apply."""

    def _snapper_rows(self) -> list[dict]:
        """Return sample snapper pre/post rows for transactional-update rollback tests."""
        return [
            {"id": "0", "type": "single", "pre": "", "description": "current"},
            {"id": "11", "type": "pre", "pre": "", "description": "zypp(transactional-update)"},
            {"id": "12", "type": "post", "pre": "11", "description": "after update"},
        ]

    def test_f7_history_emits_single_snapshot_id_in_rollback_id(self) -> None:
        """Verify transactional-update history emits a single snapshot ID in rollback_id."""
        with IsolatedEnv("opensuse-microos") as env:
            env.install_standard_mocks(
                ["transactional-update", "zypper", "snapper"],
                {"snapper": {"rows": self._snapper_rows()}},
            )
            res = env.run_rpmx(["--output", "json", "history"])
            self.assertEqual(res.returncode, 0)
            entries = res.item_data("history-entry")
            entry12 = [e for e in entries if e.get("id") == "12"]
            self.assertEqual(len(entry12), 1)
            self.assertEqual(
                entry12[0].get("rollback_id"),
                "12",
                f"Expected single snapshot ID '12', not range: {entry12[0]!r}",
            )

    def test_f7_plan_rollback_valid_snapshot_exits_10(self) -> None:
        """Verify rollback planning for a valid snapper snapshot exits 10 with reboot_required."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.install_standard_mocks(
                ["transactional-update", "zypper", "snapper"],
                {"snapper": {"rows": self._snapper_rows()}},
            )
            res = env.run_rpmx(["--output", "json", "rollback", "12"])
            self.assertEqual(res.returncode, 10)
            confirm = res.confirm_event()
            self.assertIsNotNone(confirm)
            self.assertTrue(confirm["reboot_required"])

    def test_f7_plan_rollback_nonexistent_snapshot_exits_15(self) -> None:
        """Verify rollback planning for a missing snapper snapshot exits 15 not_found."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.install_standard_mocks(
                ["transactional-update", "zypper", "snapper"],
                {"snapper": {"rows": self._snapper_rows()}},
            )
            res = env.run_rpmx(["--output", "json", "rollback", "999"])
            self.assertEqual(res.returncode, 15)
            self.assertEqual(res.error_events()[-1]["code"], "not_found")

    def test_f7_apply_rollback_passes_single_id_to_transactional_update(self) -> None:
        """Verify applying rollback forwards the single snapshot ID to transactional-update."""
        with IsolatedEnv("opensuse-microos") as env:
            env.install_standard_mocks(
                ["transactional-update", "zypper", "snapper"],
                {"snapper": {"rows": self._snapper_rows()}},
            )
            res = env.run_rpmx(["--output", "json", "--yes", "rollback", "12"])
            self.assertEqual(res.returncode, 0)
            done = res.done_event()
            self.assertTrue(done["staged"])
            self.assertTrue(done["reboot_required"])
            tu_inv = env.read_invocations("transactional-update")
            self.assertTrue(tu_inv)
            self.assertEqual(tu_inv[-1]["argv"], ["--non-interactive", "rollback", "12"])

    def test_f7_apply_rollback_default_passes_last(self) -> None:
        """Verify applying rollback without an ID forwards 'last' to transactional-update."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.install_standard_mocks(
                ["transactional-update", "zypper", "snapper"],
                {"snapper": {"rows": self._snapper_rows()}},
            )
            res = env.run_rpmx(["--output", "json", "--yes", "rollback"])
            self.assertEqual(res.returncode, 0)
            tu_inv = env.read_invocations("transactional-update")
            self.assertTrue(tu_inv)
            self.assertEqual(tu_inv[-1]["argv"], ["--non-interactive", "rollback", "last"])

    def test_f7_plan_rollback_empty_snapper_returns_15(self) -> None:
        """Verify rollback planning exits 15 when snapper returns no snapshots."""
        with IsolatedEnv("opensuse-microos") as env:
            env.install_standard_mocks(
                ["transactional-update", "zypper", "snapper"],
                {"snapper": {"rows": []}},
            )
            res = env.run_rpmx(["--output", "json", "rollback"])
            self.assertEqual(res.returncode, 15)
            self.assertEqual(res.error_events()[-1]["code"], "not_found")

    def test_f7_apply_install_and_upgrade_omit_continue_flag(self) -> None:
        """Verify transactional-update install and upgrade omit the --continue flag."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.install_standard_mocks(["transactional-update", "zypper", "pkexec"])
            res_in = env.run_rpmx(["--output", "json", "--yes", "install", "ripgrep"])
            self.assertEqual(res_in.returncode, 0)
            tu_in = env.read_invocations("transactional-update")
            self.assertTrue(tu_in)
            self.assertNotIn("--continue", tu_in[-1]["argv"])

            env.clear_invocations()
            res_up = env.run_rpmx(["--output", "json", "--yes", "upgrade"])
            self.assertEqual(res_up.returncode, 0)
            tu_up = env.read_invocations("transactional-update")
            self.assertTrue(tu_up)
            self.assertNotIn("--continue", tu_up[-1]["argv"])


class TestFeature8SplitStateElevationAndDeleteData(unittest.TestCase):
    """F8: Split-state 0o555, umask 0077, tarball --system pkexec, PKEXEC_UID, --delete-data."""

    def test_f8_readonly_0555_system_db_queries_succeed_without_sidecars(self) -> None:
        """Verify read-only queries succeed against a 0555 system DB dir with no WAL/SHM files."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(["rpm-ostree", "pkexec"])
            tb, digest = env.make_fhs_tarball("demotool-1.0.0.tar.gz", bin_name="demotool")
            install_res = env.run_rpmx(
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
            )
            self.assertEqual(install_res.returncode, 0)

            sys_db_dir = env.system_db.parent
            os.chmod(env.system_db, 0o444)
            os.chmod(sys_db_dir, 0o555)  # nosec B103
            try:
                for cmd in (
                    ["--output", "json", "--system", "list", "--installed"],
                    ["--output", "json", "history"],
                    ["--output", "json", "--system", "info", "--from", "tarball", "demotool"],
                ):
                    q = env.run_rpmx(cmd, extra_env={"RPMX_OSTREE_BOOTED": "1"})
                    self.assertEqual(q.returncode, 0, f"Read-only query failed for {cmd}: {q.stderr}")
                self.assertFalse(Path(f"{env.system_db}-wal").exists())
                self.assertFalse(Path(f"{env.system_db}-shm").exists())
            finally:
                os.chmod(sys_db_dir, 0o755)  # nosec B103
                os.chmod(env.system_db, 0o644)

    def test_f8_umask_0077_normalizes_system_db_and_binary_modes(self) -> None:
        """Verify system tarball installs normalize dir, DB, and binary modes under umask 0077."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(["rpm-ostree", "pkexec"])
            tb, digest = env.make_fhs_tarball("demotool-1.0.0.tar.gz", bin_name="demotool")
            res = env.run_rpmx(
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
            self.assertEqual(res.returncode, 0)
            self.assertEqual(stat.S_IMODE(env.system_db.parent.stat().st_mode), 0o755)
            self.assertEqual(stat.S_IMODE(env.system_db.stat().st_mode), 0o644)
            installed_bin = env.system_prefix / "bin" / "demotool"
            self.assertTrue(installed_bin.is_file())
            self.assertEqual(stat.S_IMODE(installed_bin.stat().st_mode), 0o755)

    def test_f8_tarball_system_uses_pkexec_elevated_worker_with_single_start(self) -> None:
        """Verify system tarball install invokes pkexec --elevated-worker with one start event."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.install_standard_mocks(["transactional-update", "zypper", "pkexec"])
            tb, _ = env.make_fhs_tarball("demotool-1.0.0.tar.gz", bin_name="demotool")
            res = env.run_rpmx(
                ["--output", "json", "--system", "--yes", "install", "--from", "tarball", str(tb)]
            )
            self.assertEqual(res.returncode, 0)
            pk_inv = env.read_invocations("pkexec")
            self.assertEqual(len(pk_inv), 1)
            self.assertIn("--elevated-worker", pk_inv[0]["argv"])
            starts = [e for e in res.events if e.get("type") == "start"]
            self.assertEqual(len(starts), 1)

    def test_f8_pkexec_uid_guard_blocks_user_db_write_under_root(self) -> None:
        """Verify PKEXEC_UID root guard blocks writing the user state DB."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            tb, _ = env.make_fhs_tarball("my-cli-tool-1.0.0.tar.gz", bin_name="my-cli-tool")
            res = env.run_rpmx(
                ["--output", "json", "--user", "--yes", "install", "--from", "tarball", str(tb)],
                include_user_db=False,
                extra_env={
                    "RPMX_OSTREE_BOOTED": "0",
                    "RPMX_ASSUME_ROOT": "1",
                    "PKEXEC_UID": "1000",
                },
            )
            self.assertNotEqual(res.returncode, 0)
            default_user_db = env.xdg_data / "rpmx" / "state.db"
            self.assertFalse(default_user_db.exists())

    def test_f8_delete_data_refused_on_immutable_native_and_system_scopes(self) -> None:
        """Verify --delete-data is rejected on immutable native and system-scoped removals."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree", "flatpak", "pkexec"],
                {"rpm_ostree": {"status_json": _silverblue_status(requested=["htop"])}},
            )
            r_native = env.run_rpmx(
                ["--output", "json", "remove", "--delete-data", "htop"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(r_native.returncode, 1)
            self.assertEqual(r_native.error_events()[-1]["code"], "unsupported_operation")

            r_fp_sys = env.run_rpmx(
                ["--output", "json", "--system", "remove", "--from", "flatpak", "--delete-data", "org.example.App"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(r_fp_sys.returncode, 1)
            self.assertEqual(r_fp_sys.error_events()[-1]["code"], "unsupported_operation")

            r_tb_sys = env.run_rpmx(
                ["--output", "json", "--system", "remove", "--from", "tarball", "--delete-data", "demotool"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(r_tb_sys.returncode, 1)
            self.assertEqual(r_tb_sys.error_events()[-1]["code"], "unsupported_operation")

        with IsolatedEnv("opensuse-aeon") as env2:
            env2.install_standard_mocks(["transactional-update", "zypper", "pkexec"])
            r_tu = env2.run_rpmx(["--output", "json", "remove", "--delete-data", "vim"])
            self.assertEqual(r_tu.returncode, 1)
            self.assertEqual(r_tu.error_events()[-1]["code"], "unsupported_operation")

    def test_f8_delete_data_accepted_on_user_flatpak_and_tarball_preserving_dotdirs(self) -> None:
        """Verify user tarball and Flatpak --delete-data preserve config, state, and dotfiles."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(["rpm-ostree", "flatpak"])
            # 1) User tarball install & remove --delete-data
            tb, _ = env.make_fhs_tarball("my-notes-1.0.0.tar.gz", bin_name="my-notes")
            self.assertEqual(
                env.run_rpmx(
                    ["--output", "json", "--user", "--yes", "install", "--from", "tarball", str(tb)],
                    extra_env={"RPMX_OSTREE_BOOTED": "1"},
                ).returncode,
                0,
            )
            data_dir = env.xdg_data / "my-notes"
            cache_dir = env.xdg_cache / "my-notes"
            cfg_dir = env.xdg_config / "my-notes"
            state_dir = env.xdg_state / "my-notes"
            dot_dir = env.home_dir / ".my-notes"
            for d in (data_dir, cache_dir, cfg_dir, state_dir, dot_dir):
                d.mkdir(parents=True, exist_ok=True)
                (d / "file.txt").write_text("keep-or-clean", encoding="utf-8")

            rm_tb = env.run_rpmx(
                ["--output", "json", "--user", "--yes", "remove", "--from", "tarball", "--delete-data", "my-notes"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(rm_tb.returncode, 0)
            self.assertFalse(data_dir.exists())
            self.assertFalse(cache_dir.exists())
            self.assertTrue(cfg_dir.exists())
            self.assertTrue(state_dir.exists())
            self.assertTrue(dot_dir.exists())

            # 2) User flatpak --delete-data forwards --delete-data to flatpak --user uninstall
            env.clear_invocations()
            rm_fp = env.run_rpmx(
                ["--output", "json", "--user", "--yes", "remove", "--from", "flatpak", "--delete-data", "org.example.Notes"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(rm_fp.returncode, 0)
            fp_inv = env.read_invocations("flatpak")
            self.assertTrue(fp_inv)
            self.assertIn("--user", fp_inv[-1]["argv"])
            self.assertIn("--delete-data", fp_inv[-1]["argv"])

    def test_f8_delete_data_accepted_on_appimage_and_github_releases(self) -> None:
        """Verify AppImage --delete-data clears data/cache while preserving user dotfiles."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5", "curl"])
            ai_src = env.make_appimage("AcmeNotes-1.0.AppImage")
            self.assertEqual(
                env.run_rpmx(
                    ["--output", "json", "--yes", "install", "--from", "appimage", str(ai_src)],
                    extra_env={"RPMX_OSTREE_BOOTED": "0"},
                ).returncode,
                0,
            )
            ai_data = env.xdg_data / "AcmeNotes"
            ai_cache = env.xdg_cache / "AcmeNotes"
            ai_dot = env.home_dir / ".AcmeNotes"
            for d in (ai_data, ai_cache, ai_dot):
                d.mkdir(parents=True, exist_ok=True)
                (d / "note.txt").write_text("x", encoding="utf-8")

            rm_ai = env.run_rpmx(
                ["--output", "json", "--yes", "remove", "--from", "appimage", "--delete-data", "AcmeNotes-1.0"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(rm_ai.returncode, 0)
            self.assertFalse(ai_data.exists())
            self.assertFalse(ai_cache.exists())
            self.assertTrue(ai_dot.exists())


if __name__ == "__main__":
    unittest.main()
