"""Tier 1 Feature Coverage for Uninstall Lifecycle (`#1`–`#6`)."""

from __future__ import annotations

import os
import unittest
from pathlib import Path

from tests.e2e.harness.harness import IsolatedEnv


def _write_elf_appimage(path: Path, marker: str = "demo") -> Path:
    """Create a minimal ELF-headed `.AppImage` file without executing anything."""
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(b"\x7fELF\x02\x01\x01\x00" + marker.encode("utf-8"))
    os.chmod(path, 0o755)  # nosec B103
    return path


class TestUninstallLifecycle(unittest.TestCase):
    """Covers Wave 1/Wave 2 uninstall lifecycle CLI contracts (`#1`–`#6`)."""

    def test_1_protected_system_packages_and_cascade_blocked(self) -> None:
        """#1: Direct & cascade removal of critical packages blocked across DNF and Zypper."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(
                ["dnf5", "pkexec"],
                {
                    "dnf5": {
                        "list_lines": [
                            "systemd.x86_64 256.8-1.fc41 @System",
                            "glibc.x86_64 2.40-1.fc41 @System",
                            "ripgrep.x86_64 14.1.1-1.fc41 @updates",
                        ],
                        "plan_stdout": (
                            "Removing:\n"
                            " desktop-applet x86_64 1.0-1.fc41 updates 1.0 MiB\n"
                            "Removing dependent packages:\n"
                            " gnome-shell x86_64 47.0-1.fc41 updates 12.0 MiB\n"
                            "Operation aborted.\n"
                        ),
                        "plan_exit": 1,
                    }
                },
            )
            env.write_config('[sources]\nenabled = ["native"]\n')

            meta_res = env.run_rpmx(
                ["--output", "json", "list", "--installed", "--include-meta"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(meta_res.returncode, 0)
            meta = meta_res.item_data("installed-meta")[0]
            self.assertEqual(meta["protected_native"], ["glibc", "systemd"])

            direct = env.run_rpmx(
                ["--output", "json", "--yes", "remove", "systemd"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(direct.returncode, 1)
            self.assertEqual(direct.error_events()[-1]["code"], "unsupported_operation")
            self.assertEqual(env.read_invocations("pkexec"), [])

            cascade = env.run_rpmx(
                ["--output", "json", "--yes", "remove", "desktop-applet"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(cascade.returncode, 1)
            self.assertIn("gnome-shell", cascade.error_events()[-1]["message"])
            self.assertEqual(env.read_invocations("pkexec"), [])

    def test_2_user_installed_metadata_dnf_and_zypper_and_bare_list_unchanged(self) -> None:
        """#2: `list --installed --include-meta` populates user_installed_native; bare `list` unchanged."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "list_lines": [
                            "ripgrep.x86_64 14.1.1-1.fc41 @updates",
                            "libdep.x86_64 1.0-1.fc41 @fedora",
                        ],
                        "userinstalled_rows": [{"name": "ripgrep"}],
                    }
                },
            )
            env.write_config('[sources]\nenabled = ["native"]\n')

            bare = env.run_rpmx(
                ["--output", "json", "list", "--installed"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(bare.returncode, 0)
            self.assertEqual(len(bare.items("package")), 2)
            self.assertEqual(bare.items("installed-meta"), [])

            with_meta = env.run_rpmx(
                ["--output", "json", "list", "--installed", "--include-meta"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(with_meta.returncode, 0)
            self.assertEqual(with_meta.items()[-1]["kind"], "installed-meta")
            meta = with_meta.item_data("installed-meta")[0]
            self.assertTrue(meta["user_installed_known"])
            self.assertEqual(meta["user_installed_native"], ["ripgrep"])

        with IsolatedEnv("opensuse-tumbleweed") as env:
            env.install_standard_mocks(
                ["zypper"],
                {
                    "zypper": {
                        "solvables": [
                            {"name": "bat", "status": "installed", "edition": "0.24-1.1"},
                            {"name": "glibc", "status": "installed", "edition": "2.40-1.1"},
                        ],
                        "packages_installed_stdout": (
                            "S | Name | Type | Version | Arch | Repository\n"
                            "--+------+------+---------+------+-----------\n"
                            "i+ | bat | package | 0.24-1.1 | x86_64 | Main\n"
                            "i  | glibc | package | 2.40-1.1 | x86_64 | Main\n"
                        ),
                    }
                },
            )
            env.write_config('[sources]\nenabled = ["native"]\n')
            zy_meta_res = env.run_rpmx(["--output", "json", "list", "--installed", "--include-meta"])
            self.assertEqual(zy_meta_res.returncode, 0)
            zy_meta = zy_meta_res.item_data("installed-meta")[0]
            self.assertTrue(zy_meta["user_installed_known"])
            self.assertEqual(zy_meta["user_installed_native"], ["bat"])
            self.assertEqual(zy_meta["protected_native"], ["glibc"])

    def test_3_multi_package_batch_remove_native_flatpak_and_mixed(self) -> None:
        """#3: Batch `rpmx remove pkg1 pkg2` handles native, Flatpak, mixed sources, and worker denial."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(
                ["dnf5", "flatpak", "pkexec"],
                {
                    "dnf5": {
                        "info_lines": ["Name : ripgrep", "Version : 14.1.1"],
                        "plan_stdout": (
                            "Removing:\n"
                            " ripgrep x86_64 14.1.1-1 updates 4 M\n"
                            "Transaction Summary\n"
                            "Remove 1 Package\n"
                            "Freed space: 4.0 M\n"
                            "Operation aborted.\n"
                        ),
                        "plan_exit": 1,
                    },
                    "flatpak": {
                        "installed_rows": [
                            {"id": "org.example.App", "name": "Example", "version": "1.0", "scope": "user"}
                        ]
                    },
                },
            )
            env.write_config('[sources]\nenabled = ["native", "flatpak"]\n')

            plan = env.run_rpmx(
                ["--output", "json", "remove", "ripgrep", "org.example.App"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(plan.returncode, 10)
            confirm = plan.confirm_event()
            self.assertIsNotNone(confirm)
            self.assertEqual(confirm["action"], "remove")
            self.assertEqual(confirm["source"], "mixed")
            self.assertTrue(confirm["requires_elevation"])

            apply = env.run_rpmx(
                ["--output", "json", "--yes", "remove", "ripgrep", "org.example.App"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(apply.returncode, 0)
            self.assertTrue(any("remove -y ripgrep" in " ".join(i["argv"]) for i in env.read_invocations("pkexec")))
            self.assertTrue(
                any(
                    "uninstall --noninteractive -y org.example.App" in " ".join(i["argv"])
                    for i in env.read_invocations("flatpak")
                )
            )

            worker_bad = env.run_rpmx(
                [
                    "--output",
                    "json",
                    "--elevated-worker",
                    "--system",
                    "--yes",
                    "remove",
                    "--from",
                    "tarball",
                    "a",
                    "b",
                ],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
                expect_start=False,
            )
            self.assertEqual(worker_bad.returncode, 2)

    def test_4_cleanup_subcommand_native_flatpak_and_immutable_fallback(self) -> None:
        """#4: `rpmx cleanup` previews/applies native+Flatpak and degrades cleanly on `rpm-ostree`."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(
                ["dnf5", "flatpak", "pkexec"],
                {
                    "dnf5": {
                        "autoremove_plan_stdout": (
                            "Removing unused dependencies:\n"
                            " liborphan x86_64 1.0-1 fedora 500 KiB\n"
                            "Transaction Summary:\n"
                            " Removing: 1 package\n"
                            "After this operation, 500 KiB will be freed.\n"
                        ),
                        "autoremove_plan_exit": 1,
                    },
                    "flatpak": {"unused_stdout": "1. org.freedesktop.Platform.GL.default 24.08 r\n"},
                },
            )
            env.write_config('[sources]\nenabled = ["native", "flatpak"]\n')

            plan = env.run_rpmx(
                ["--output", "json", "cleanup"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(plan.returncode, 10)
            confirm = plan.confirm_event()
            self.assertEqual(confirm["action"], "cleanup")
            self.assertEqual(confirm["source"], "mixed")
            self.assertEqual(len(confirm["changes"]), 2)

            dry = env.run_rpmx(
                ["--output", "json", "--dry-run", "cleanup"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(dry.returncode, 0)
            self.assertTrue(dry.done_event()["summary"].startswith("[dry-run]"))

            yes = env.run_rpmx(
                ["--output", "json", "--yes", "cleanup"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(yes.returncode, 0)
            self.assertTrue(any("autoremove -y" in " ".join(i["argv"]) for i in env.read_invocations("pkexec")))

        with IsolatedEnv("fedora-41-silverblue") as sb_env:
            sb_env.install_standard_mocks(
                ["rpm-ostree", "flatpak"],
                {"flatpak": {"unused_stdout": "Nothing unused to uninstall\n"}},
            )
            sb_env.write_config('[sources]\nenabled = ["native", "flatpak"]\n')

            sb_ok = sb_env.run_rpmx(
                ["--output", "json", "--dry-run", "cleanup"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(sb_ok.returncode, 0)

            sb_native = sb_env.run_rpmx(
                ["--output", "json", "--dry-run", "cleanup", "--from", "native"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(sb_native.returncode, 1)

    def test_5_external_appimage_meta_adopt_and_xdg_trash_removal(self) -> None:
        """#5: External AppImage meta discovery, guarded unadopted remove, `rpmx adopt`, and XDG Trash."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            env.write_config('[sources]\nenabled = ["native", "appimage"]\n')

            ext_dir = env.home_dir / "Downloads"
            ext_bin = _write_elf_appimage(ext_dir / "NoteApp-2.0.AppImage", "noteapp")
            desktop = env.applications_dir / "noteapp.desktop"
            desktop.write_text(
                f'[Desktop Entry]\nType=Application\nName=NoteApp\nExec="{ext_bin}"\n',
                encoding="utf-8",
            )
            extra = {"RPMX_OSTREE_BOOTED": "0", "RPMX_EXTERNAL_APPIMAGE_DIRS": str(ext_dir)}

            meta_res = env.run_rpmx(
                ["--output", "json", "list", "--installed", "--include-meta"],
                extra_env=extra,
            )
            self.assertEqual(meta_res.returncode, 0)
            exts = meta_res.item_data("installed-meta")[0]["external_appimages"]
            self.assertEqual(len(exts), 1)
            self.assertEqual(exts[0]["id"], "NoteApp-2.0")
            self.assertEqual(exts[0]["binary_path"], str(ext_bin))
            self.assertEqual(exts[0]["desktop_paths"], [str(desktop)])

            # Root simulation degrades external_appimages gracefully without failing list.
            root_res = env.run_rpmx(
                ["--output", "json", "list", "--installed", "--include-meta"],
                extra_env={**extra, "RPMX_ASSUME_ROOT": "1"},
            )
            self.assertEqual(root_res.returncode, 0)
            self.assertEqual(root_res.item_data("installed-meta")[0]["external_appimages"], [])

            # Unadopted external AppImage removal is guarded with `rpmx adopt` guidance.
            unadopted_rm = env.run_rpmx(
                ["--output", "json", "--yes", "remove", "NoteApp-2.0"],
                extra_env=extra,
            )
            self.assertEqual(unadopted_rm.returncode, 1)
            self.assertIn("adopt", unadopted_rm.error_events()[-1]["message"].lower())
            self.assertTrue(ext_bin.exists())

            # Two-phase adopt -> confirm (10) -> apply (0) keeps file in place.
            adopt_plan = env.run_rpmx(["--output", "json", "adopt", str(ext_bin)], extra_env=extra)
            self.assertEqual(adopt_plan.returncode, 10)
            self.assertEqual(adopt_plan.confirm_event()["action"], "adopt")
            self.assertEqual(adopt_plan.confirm_event()["source"], "appimage")

            adopt_yes = env.run_rpmx(["--output", "json", "--yes", "adopt", str(ext_bin)], extra_env=extra)
            self.assertEqual(adopt_yes.returncode, 0)
            self.assertTrue(ext_bin.exists())

            # Post-adoption remove trashes binary + .desktop into XDG Trash.
            rm_yes = env.run_rpmx(["--output", "json", "--yes", "remove", "NoteApp-2.0"], extra_env=extra)
            self.assertEqual(rm_yes.returncode, 0)
            self.assertFalse(ext_bin.exists())
            self.assertFalse(desktop.exists())
            self.assertTrue((env.xdg_data / "Trash" / "files").is_dir())

    def test_6_ostree_overrides_meta_commands_and_aeon_continue_flag(self) -> None:
        """#6: Silverblue `ostree_overrides`, `rpmx ostree-override`, and Aeon `--continue` handling."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.install_standard_mocks(
                ["rpm-ostree", "rpm", "pkexec"],
                {
                    "rpm_ostree": {
                        "status_json": {
                            "deployments": [
                                {
                                    "id": "dep-staged",
                                    "version": "41.20250102.0",
                                    "booted": False,
                                    "staged": True,
                                },
                                {
                                    "id": "dep-booted",
                                    "version": "41.20250101.0",
                                    "booted": True,
                                    "staged": False,
                                    "requested-packages": ["vim"],
                                    "base-removals": ["nano"],
                                },
                            ]
                        }
                    },
                    "rpm": {
                        "qa_stdout": "systemd\t256-1\tInit\n",
                        "q_stdout": "nano-8.0\n",
                        "qp_stdout": "nano-custom\n",
                    },
                },
            )
            env.write_config('[sources]\nenabled = ["native"]\n')
            sb_env = {"RPMX_OSTREE_BOOTED": "1"}

            meta_res = env.run_rpmx(
                ["--output", "json", "list", "--installed", "--include-meta"],
                extra_env=sb_env,
            )
            self.assertEqual(meta_res.returncode, 0)
            ov = meta_res.item_data("installed-meta")[0]["ostree_overrides"]
            self.assertEqual(ov["layered_packages"], ["vim"])
            self.assertEqual(ov["base_removals"], ["nano"])
            self.assertTrue(ov["staged_pending"])

            text_res = env.run_rpmx(
                ["--output", "text", "list", "--installed", "--include-meta"],
                extra_env=sb_env,
            )
            self.assertEqual(text_res.returncode, 0)
            self.assertIn("Ostree overrides:", text_res.stdout)

            rpm_path = env.root / "nano-custom-1.0-1.fc41.x86_64.rpm"
            rpm_path.write_bytes(b"rpm")

            for args, action in [
                (["--output", "json", "ostree-override", "remove", "nano"], "ostree-override-remove"),
                (["--output", "json", "ostree-override", "replace", str(rpm_path)], "ostree-override-replace"),
                (["--output", "json", "ostree-override", "reset", "nano"], "ostree-override-reset"),
            ]:
                plan = env.run_rpmx(args, extra_env=sb_env)
                self.assertEqual(plan.returncode, 10)
                c_ev = plan.confirm_event()
                self.assertEqual(c_ev["action"], action)
                self.assertTrue(c_ev["reboot_required"])
                self.assertTrue(c_ev["requires_elevation"])

            reset_yes = env.run_rpmx(
                ["--output", "json", "--yes", "ostree-override", "reset", "nano"],
                extra_env=sb_env,
            )
            self.assertEqual(reset_yes.returncode, 0)
            self.assertTrue(reset_yes.done_event()["staged"])
            self.assertTrue(reset_yes.done_event()["reboot_required"])

            prot_override = env.run_rpmx(
                ["--output", "json", "--yes", "ostree-override", "remove", "systemd"],
                extra_env=sb_env,
            )
            self.assertEqual(prot_override.returncode, 1)

        with IsolatedEnv("opensuse-aeon") as aeon:
            aeon.install_standard_mocks(
                ["transactional-update", "zypper", "snapper", "pkexec"],
                {
                    "zypper": {
                        "rm_dry_run_xml": '<stream><to-remove><solvable name="vim" edition="9.1"/></to-remove></stream>'
                    },
                    "snapper": {
                        "csv": "number,default,active\n0,no,no\n11,no,yes\n12,yes,no\n"
                    },
                },
            )
            aeon.write_config('[sources]\nenabled = ["native"]\n')
            tu_rm = aeon.run_rpmx(["--output", "json", "--yes", "remove", "vim", "nano"])
            self.assertEqual(tu_rm.returncode, 0)
            self.assertTrue(tu_rm.done_event()["staged"])
            tu_invs = aeon.read_invocations("transactional-update")
            self.assertTrue(tu_invs)
            self.assertIn("--continue", tu_invs[-1]["argv"])
