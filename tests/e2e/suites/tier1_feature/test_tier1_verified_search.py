"""Tier 1 Feature Coverage for R2: Verified Search Tag in Core, CLI & GUI (F9–F14)."""

from __future__ import annotations

import unittest

from tests.e2e.harness.harness import (
    GtkMcpSession,
    IsolatedEnv,
    assert_atspi_verified_symbol,
    assert_gui_verified_symbol_contract,
    assert_text_verified_badge,
    assert_verified_field,
    inspect_package_row_via_mcp,
    is_pending_impl_skipped,
)


class TestFeature9PackageSummaryVerifiedField(unittest.TestCase):
    """F9: PackageSummary additive `verified` field in v1 NDJSON & backward compatibility."""

    def test_f9_verified_true_emits_bool_and_preserves_v1_fields(self) -> None:
        """Verify verified=true emits a boolean while preserving required v1 fields."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "search_rows": [
                            {"name": "ripgrep", "summary": "Fast search", "repoid": "fedora"}
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "ripgrep"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            pkgs = res.item_data("package")
            self.assertEqual(len(pkgs), 1)
            for req in ("name", "source", "installed"):
                self.assertIn(req, pkgs[0])
            assert_verified_field(pkgs[0], True)

    def test_f9_verified_false_emits_bool_false(self) -> None:
        """Verify third-party COPR search results emit boolean verified=false."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["copr"]\n')
            env.install_standard_mocks(
                ["dnf5", "curl"],
                {
                    "dnf5": {"copr_list": []},
                    "curl": {
                        "routes": {
                            "project/search": {
                                "items": [{"full_name": "atim/lazygit", "description": "COPR"}]
                            }
                        }
                    },
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "--from", "copr", "lazygit"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            pkgs = res.item_data("package")
            self.assertEqual(len(pkgs), 1)
            assert_verified_field(pkgs[0], False)

    def test_f9_verified_none_omits_key_never_null(self) -> None:
        """Verify unknown verification status omits the verified key rather than emitting null."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "search_rows": [{"name": "ripgrep", "summary": "Fast search"}],
                        "offline_repoquery_exit": 1,
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "ripgrep"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            pkgs = res.item_data("package")
            self.assertEqual(len(pkgs), 1)
            assert_verified_field(pkgs[0], None)

    def test_f9_list_installed_preserves_v1_compatibility(self) -> None:
        """Verify list --installed retains v1 package summary compatibility."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(
                ["dnf5"],
                {"dnf5": {"list_lines": ["ripgrep.x86_64 14.1.1-1.fc41 @System"]}},
            )
            res = env.run_rpmx(
                ["--output", "json", "list", "--installed"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            pkgs = res.item_data("package")
            self.assertEqual(len(pkgs), 1)
            self.assertEqual(pkgs[0]["name"], "ripgrep")
            self.assertTrue(pkgs[0]["installed"])

    def test_f9_search_event_order_and_exit_code_unchanged(self) -> None:
        """Verify search NDJSON emits start before done with matching exit code 0."""
        with IsolatedEnv("opensuse-tumbleweed") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["zypper"],
                {
                    "zypper": {
                        "repos": [
                            {
                                "alias": "repo-oss",
                                "url": "https://download.opensuse.org/tumbleweed/repo/oss/",
                            }
                        ],
                        "solvables": [
                            {
                                "name": "ripgrep",
                                "edition": "14.1.1-1.1",
                                "repository": "repo-oss",
                                "summary": "Fast grep",
                            }
                        ],
                    }
                },
            )
            res = env.run_rpmx(["--output", "json", "search", "ripgrep"])
            self.assertEqual(res.returncode, 0)
            self.assertEqual(res.events[0]["type"], "start")
            self.assertEqual(res.events[-1]["type"], "done")
            self.assertEqual(res.events[-1]["exit_code"], 0)


class TestFeature10FlatpakFlathubVerification(unittest.TestCase):
    """F10: Flatpak / Flathub verified-publisher signal via AppStream XML/.gz + remotes:f."""

    def test_f10_flatpak_requests_remotes_and_verifies_uncompressed_xml(self) -> None:
        """Verify Flatpak search requests remotes and verifies uncompressed Flathub XML."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["flatpak"]\n')
            env.write_appstream_xml(
                "flathub",
                [{"id": "org.mozilla.firefox", "name": "Firefox", "verified": True}],
                gzipped=False,
            )
            env.install_standard_mocks(
                ["dnf5", "flatpak", "curl"],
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
                ["--output", "json", "search", "--from", "flatpak", "firefox"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            pkgs = res.item_data("package")
            self.assertEqual(len(pkgs), 1)
            assert_verified_field(pkgs[0], True)
            fp_inv = [r for r in env.read_invocations("flatpak") if "search" in r["argv"]]
            self.assertTrue(fp_inv)
            cols_arg = " ".join(fp_inv[-1]["argv"])
            self.assertIn("remotes", cols_arg)

    def test_f10_flatpak_verifies_compressed_xml_gz(self) -> None:
        """Verify Flatpak search verifies gzipped Flathub AppStream XML."""
        with IsolatedEnv("fedora-41-silverblue") as env:
            env.write_config('[sources]\nenabled = ["flatpak"]\n')
            env.write_appstream_xml(
                "flathub",
                [{"id": "org.gimp.GIMP", "name": "GIMP", "verified": True}],
                gzipped=True,
            )
            env.install_standard_mocks(
                ["rpm-ostree", "flatpak", "curl"],
                {
                    "flatpak": {
                        "search_rows": [
                            {
                                "id": "org.gimp.GIMP",
                                "name": "GIMP",
                                "version": "2.10",
                                "summary": "Image Editor",
                                "remotes": "flathub",
                            }
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "--from", "flatpak", "gimp"],
                extra_env={"RPMX_OSTREE_BOOTED": "1"},
            )
            self.assertEqual(res.returncode, 0)
            assert_verified_field(res.item_data("package")[0], True)

    def test_f10_flatpak_multi_remote_fedora_only_not_marked_verified(self) -> None:
        """Verify Fedora-only Flatpak entries are not marked verified from Flathub XML."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["flatpak"]\n\n[behavior]\noffline = true\n')
            env.write_appstream_xml(
                "flathub",
                [
                    {"id": "org.mozilla.firefox", "name": "Firefox", "verified": True},
                    {"id": "org.mozilla.Firefox", "name": "Firefox Fedora", "verified": True},
                ],
                gzipped=False,
            )
            env.write_appstream_xml(
                "fedora",
                [{"id": "org.mozilla.Firefox", "name": "Firefox Fedora"}],
                gzipped=False,
            )
            env.install_standard_mocks(
                ["dnf5", "flatpak", "curl"],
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
                                "name": "Firefox (Fedora)",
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

    def test_f10_flatpak_unverified_flathub_entry_is_false(self) -> None:
        """Verify Flathub AppStream entries without verification emit verified=false."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["flatpak"]\n')
            env.write_appstream_xml(
                "flathub",
                [{"id": "org.example.Unverified", "name": "Unverified App"}],
                gzipped=False,
            )
            env.install_standard_mocks(
                ["dnf5", "flatpak", "curl"],
                {
                    "flatpak": {
                        "search_rows": [
                            {
                                "id": "org.example.Unverified",
                                "name": "Unverified App",
                                "version": "1.0",
                                "summary": "Community package",
                                "remotes": "flathub",
                            }
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "--from", "flatpak", "unverified"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            assert_verified_field(res.item_data("package")[0], False)

    def test_f10_flatpak_offline_missing_appstream_omits_verified_exits_0(self) -> None:
        """Verify offline Flatpak search without AppStream omits verified and exits 0."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["flatpak"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(
                ["dnf5", "flatpak", "curl"],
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
                    "curl": {"fail_all": True},
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "--from", "flatpak", "firefox"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            assert_verified_field(res.item_data("package")[0], None)

    def test_f10_flatpak_online_api_fallback_verifies_when_appstream_absent(self) -> None:
        """Verify online Flatpak search falls back to the Flathub API when AppStream is absent."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["flatpak"]\n\n[behavior]\noffline = false\n')
            env.install_standard_mocks(
                ["dnf5", "flatpak", "curl"],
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
                    "curl": {
                        "routes": {
                            "org.mozilla.firefox": {"verified": True},
                        }
                    },
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "--from", "flatpak", "firefox"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            assert_verified_field(res.item_data("package")[0], True)

    def test_f10_flatpak_sources_list_parses_uri_and_disabled_options(self) -> None:
        """Verify flatpak sources list parses remote URIs and disabled flags."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["flatpak"]\n')
            env.install_standard_mocks(
                ["dnf5", "flatpak"],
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
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "sources", "list", "--from", "flatpak"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            by_id = {s["id"]: s for s in res.item_data("source")}
            self.assertEqual(by_id["flathub"]["uri"], "https://dl.flathub.org/repo/")
            self.assertTrue(by_id["flathub"]["enabled"])
            self.assertEqual(by_id["fedora"]["uri"], "oci+https://registry.fedoraproject.org")
            self.assertFalse(by_id["fedora"]["enabled"])


class TestFeature11FedoraRepoVerification(unittest.TestCase):
    """F11: Fedora native dnf/dnf5 official repo verification vs third-party."""

    def test_f11_fedora_dnf5_official_repos_verified_true(self) -> None:
        """Verify dnf5 results from official Fedora repos emit verified=true."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "search_rows": [
                            {"name": "ripgrep", "summary": "Line search", "repoid": "fedora"},
                            {"name": "htop", "summary": "Process viewer", "repoid": "updates"},
                            {
                                "name": "openh264",
                                "summary": "Codec",
                                "repoid": "fedora-cisco-openh264",
                            },
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "tool"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            by_name = {p["name"]: p for p in res.item_data("package")}
            for name in ("ripgrep", "htop", "openh264"):
                assert_verified_field(by_name[name], True)

    def test_f11_fedora_dnf4_official_repo_verified_true(self) -> None:
        """Verify dnf4 results from updates-testing emit verified=true."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["dnf"],
                {
                    "dnf": {
                        "search_rows": [
                            {"name": "jq", "summary": "JSON processor", "repoid": "updates-testing"}
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "jq"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            assert_verified_field(res.item_data("package")[0], True)

    def test_f11_fedora_copr_and_rpmfusion_repos_verified_false(self) -> None:
        """Verify dnf5 results from COPR and RPM Fusion emit verified=false."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "search_rows": [
                            {
                                "name": "lazygit",
                                "summary": "COPR git TUI",
                                "repoid": "copr:copr.fedorainfracloud.org:atim:lazygit",
                            },
                            {
                                "name": "ffmpeg",
                                "summary": "Multimedia framework",
                                "repoid": "rpmfusion-free",
                            },
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "media"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            by_name = {p["name"]: p for p in res.item_data("package")}
            assert_verified_field(by_name["lazygit"], False)
            assert_verified_field(by_name["ffmpeg"], False)

    def test_f11_fedora_offline_uncached_degrades_gracefully(self) -> None:
        """Verify offline dnf5 repoquery failure omits verified and exits 0."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "search_rows": [{"name": "ripgrep", "summary": "Cached search result"}],
                        "offline_repoquery_exit": 1,
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "ripgrep"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            pkgs = res.item_data("package")
            self.assertEqual(len(pkgs), 1)
            assert_verified_field(pkgs[0], None)

    def test_f11_fedora_mixed_official_and_third_party_in_same_search(self) -> None:
        """Verify mixed official and third-party dnf5 search results classify accurately."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "search_rows": [
                            {"name": "ripgrep", "summary": "Official", "repoid": "fedora"},
                            {
                                "name": "steam",
                                "summary": "Third-party",
                                "repoid": "rpmfusion-nonfree-steam",
                            },
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "json", "search", "app"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            by_name = {p["name"]: p for p in res.item_data("package")}
            assert_verified_field(by_name["ripgrep"], True)
            assert_verified_field(by_name["steam"], False)


class TestFeature12OpenSuseAndThirdPartyExclusion(unittest.TestCase):
    """F12: openSUSE official repo verification & third-party provider exclusion."""

    def test_f12_opensuse_tumbleweed_official_urls_verified_true(self) -> None:
        """Verify official Tumbleweed repository URLs emit verified=true."""
        with IsolatedEnv("opensuse-tumbleweed") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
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
                                "alias": "repo-update",
                                "url": "https://download.opensuse.org/update/tumbleweed/",
                            },
                        ],
                        "solvables": [
                            {"name": "ripgrep", "repository": "repo-oss", "summary": "Official"},
                            {"name": "htop", "repository": "repo-update", "summary": "Update"},
                        ],
                    }
                },
            )
            res = env.run_rpmx(["--output", "json", "search", "tool"])
            self.assertEqual(res.returncode, 0)
            by_name = {p["name"]: p for p in res.item_data("package")}
            assert_verified_field(by_name["ripgrep"], True)
            assert_verified_field(by_name["htop"], True)

    def test_f12_opensuse_leap16_cdn_and_codecs_verified_true(self) -> None:
        """Verify official openSUSE CDN and codecs repository URLs emit verified=true."""
        with IsolatedEnv("opensuse-leap-15.6") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["zypper"],
                {
                    "zypper": {
                        "repos": [
                            {
                                "alias": "openSUSE:repo-oss",
                                "url": "https://cdn.opensuse.org/distribution/leap/16.0/repo/oss/",
                            },
                            {
                                "alias": "openSUSE:repo-openh264",
                                "url": "https://codecs.opensuse.org/openh264/openSUSE_Leap/",
                            },
                        ],
                        "solvables": [
                            {
                                "name": "vim",
                                "repository": "openSUSE:repo-oss",
                                "summary": "Editor",
                            },
                            {
                                "name": "gstreamer-plugin-openh264",
                                "repository": "openSUSE:repo-openh264",
                                "summary": "OpenH264",
                            },
                        ],
                    }
                },
            )
            res = env.run_rpmx(["--output", "json", "search", "pkg"])
            self.assertEqual(res.returncode, 0)
            by_name = {p["name"]: p for p in res.item_data("package")}
            assert_verified_field(by_name["vim"], True)
            assert_verified_field(by_name["gstreamer-plugin-openh264"], True)

    def test_f12_opensuse_obs_repositories_and_packman_verified_false(self) -> None:
        """Verify OBS community and Packman repositories emit verified=false."""
        with IsolatedEnv("opensuse-tumbleweed") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["zypper"],
                {
                    "zypper": {
                        "repos": [
                            {
                                "alias": "home_user",
                                "url": "https://download.opensuse.org/repositories/home:/user/openSUSE_Tumbleweed/",
                            },
                            {
                                "alias": "packman",
                                "url": "https://ftp.gwdg.de/pub/linux/misc/packman/suse/openSUSE_Tumbleweed/",
                            },
                        ],
                        "solvables": [
                            {
                                "name": "custom-tool",
                                "repository": "home_user",
                                "summary": "OBS community",
                            },
                            {
                                "name": "ffmpeg-full",
                                "repository": "packman",
                                "summary": "Packman repo",
                            },
                        ],
                    }
                },
            )
            res = env.run_rpmx(["--output", "json", "search", "tool"])
            self.assertEqual(res.returncode, 0)
            by_name = {p["name"]: p for p in res.item_data("package")}
            assert_verified_field(by_name["custom-tool"], False)
            assert_verified_field(by_name["ffmpeg-full"], False)

    def test_f12_opensuse_offline_unknown_repo_omits_verified_exits_0(self) -> None:
        """Verify offline openSUSE search with unknown repo metadata omits verified."""
        with IsolatedEnv("opensuse-aeon") as env:
            env.write_config('[sources]\nenabled = ["native"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(
                ["transactional-update", "zypper"],
                {
                    "zypper": {
                        "lr_exit": 1,
                        "solvables": [
                            {"name": "ripgrep", "repository": "unknown-repo", "summary": "Grep"}
                        ],
                    }
                },
            )
            res = env.run_rpmx(["--output", "json", "search", "ripgrep"])
            self.assertEqual(res.returncode, 0)
            assert_verified_field(res.item_data("package")[0], None)

    def test_f12_third_party_network_providers_always_verified_false(self) -> None:
        """Verify copr, obs, cargo-binstall, and github-releases always emit verified=false."""
        # Test copr on Fedora, obs on openSUSE, plus cargo-binstall and github-releases
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(
                ["dnf5", "curl", "cargo-binstall"],
                {
                    "dnf5": {"copr_list": []},
                    "curl": {
                        "routes": {
                            "project/search": {
                                "items": [{"full_name": "atim/starship", "description": "Prompt"}]
                            },
                            "/crates?": {
                                "crates": [
                                    {"id": "starship", "max_stable_version": "1.21.0", "description": "Prompt"}
                                ]
                            },
                            "search/repositories": {
                                "items": [{"full_name": "starship/starship", "description": "Prompt"}]
                            },
                        }
                    },
                },
            )
            for src in ("copr", "cargo-binstall", "github-releases"):
                res = env.run_rpmx(
                    ["--output", "json", "search", "--from", src, "starship"],
                    extra_env={"RPMX_OSTREE_BOOTED": "0"},
                )
                self.assertEqual(res.returncode, 0, f"{src} failed: {res.stderr}")
                pkgs = res.item_data("package")
                self.assertTrue(pkgs, f"Expected search result for {src}")
                for p in pkgs:
                    assert_verified_field(p, False)

        with IsolatedEnv("opensuse-tumbleweed") as env2:
            env2.install_standard_mocks(
                ["zypper", "curl"],
                {
                    "zypper": {
                        "repos": [
                            {
                                "alias": "obs-home",
                                "url": "https://download.opensuse.org/repositories/shells:/zsh-users/openSUSE_Tumbleweed/",
                            }
                        ],
                        "solvables": [
                            {"name": "starship", "repository": "obs-home", "summary": "OBS pkg"}
                        ],
                    }
                },
            )
            res_obs = env2.run_rpmx(["--output", "json", "search", "--from", "obs", "starship"])
            self.assertEqual(res_obs.returncode, 0)
            for p in res_obs.item_data("package"):
                assert_verified_field(p, False)

    def test_f12_local_providers_appimage_and_tarball_always_verified_false(self) -> None:
        """Verify local AppImage and tarball providers always emit verified=false."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            ai = env.make_appimage("LocalNotes-1.0.AppImage")
            self.assertEqual(
                env.run_rpmx(
                    ["--output", "json", "--yes", "install", "--from", "appimage", str(ai)],
                    extra_env={"RPMX_OSTREE_BOOTED": "0"},
                ).returncode,
                0,
            )
            tb, _ = env.make_fhs_tarball("localtar-1.0.0.tar.gz", bin_name="localtar")
            self.assertEqual(
                env.run_rpmx(
                    ["--output", "json", "--user", "--yes", "install", "--from", "tarball", str(tb)],
                    extra_env={"RPMX_OSTREE_BOOTED": "0"},
                ).returncode,
                0,
            )
            res_ai = env.run_rpmx(
                ["--output", "json", "search", "--from", "appimage", "LocalNotes"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res_ai.returncode, 0)
            assert_verified_field(res_ai.item_data("package")[0], False)

            res_tb = env.run_rpmx(
                ["--output", "json", "search", "--from", "tarball", "localtar"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res_tb.returncode, 0)
            assert_verified_field(res_tb.item_data("package")[0], False)


class TestFeature13CliSearchTextAndJson(unittest.TestCase):
    """F13: CLI `rpmx search` text output badge & JSON agreement."""

    def test_f13_text_output_marks_verified_true_visibly(self) -> None:
        """Verify text search output appends [verified] for official packages."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "search_rows": [
                            {"name": "ripgrep", "summary": "Fast grep", "repoid": "fedora"}
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "text", "search", "ripgrep"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            assert_text_verified_badge(res.stdout, "ripgrep", True)

    def test_f13_text_output_omits_badge_on_verified_false(self) -> None:
        """Verify text search output omits [verified] for third-party packages."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "search_rows": [
                            {
                                "name": "lazygit",
                                "summary": "COPR git UI",
                                "repoid": "copr:copr.fedorainfracloud.org:atim:lazygit",
                            }
                        ]
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "text", "search", "lazygit"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            assert_text_verified_badge(res.stdout, "lazygit", False)

    def test_f13_text_output_omits_badge_on_verified_none(self) -> None:
        """Verify text search output omits [verified] when verification is unknown."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n\n[behavior]\noffline = true\n')
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "search_rows": [{"name": "ripgrep", "summary": "Offline result"}],
                        "offline_repoquery_exit": 1,
                    }
                },
            )
            res = env.run_rpmx(
                ["--output", "text", "search", "ripgrep"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            assert_text_verified_badge(res.stdout, "ripgrep", False)

    def test_f13_text_and_json_agree_on_mixed_results(self) -> None:
        """Verify text and JSON search outputs agree on mixed verified and unverified results."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native", "flatpak"]\n')
            env.write_appstream_xml(
                "flathub",
                [
                    {"id": "org.mozilla.firefox", "name": "Firefox", "verified": True},
                    {"id": "org.example.Plain", "name": "PlainApp"},
                ],
            )
            env.install_standard_mocks(
                ["dnf5", "flatpak", "curl"],
                {
                    "dnf5": {
                        "search_rows": [
                            {"name": "firefox", "summary": "Official RPM", "repoid": "updates"}
                        ]
                    },
                    "flatpak": {
                        "search_rows": [
                            {
                                "id": "org.mozilla.firefox",
                                "name": "Firefox",
                                "version": "132.0",
                                "summary": "Flathub verified",
                                "remotes": "flathub",
                            },
                            {
                                "id": "org.example.Plain",
                                "name": "PlainApp",
                                "version": "1.0",
                                "summary": "Flathub unverified",
                                "remotes": "flathub",
                            },
                        ]
                    },
                },
            )
            res_json = env.run_rpmx(
                ["--output", "json", "search", "firefox"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            res_text = env.run_rpmx(
                ["--output", "text", "search", "firefox"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res_json.returncode, 0)
            self.assertEqual(res_text.returncode, 0)
            by_name = {p["name"]: p for p in res_json.item_data("package")}
            assert_verified_field(by_name["firefox"], True)
            assert_verified_field(by_name["org.mozilla.firefox"], True)
            assert_verified_field(by_name["org.example.Plain"], False)
            assert_text_verified_badge(res_text.stdout, "org.mozilla.firefox", True)
            assert_text_verified_badge(res_text.stdout, "org.example.Plain", False)

    def test_f13_search_provides_and_file_flags_preserve_v1_schema(self) -> None:
        """Verify search --provides and --file preserve v1 NDJSON schema compliance."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.write_config('[sources]\nenabled = ["native"]\n')
            env.install_standard_mocks(
                ["dnf5"],
                {
                    "dnf5": {
                        "provides_rows": [
                            {"nevra": "ripgrep-14.1.1-1.fc41.x86_64", "summary": "Fast grep"}
                        ],
                        "repoquery_rows": [
                            {"name": "ripgrep", "repoid": "fedora", "version": "14.1.1-1.fc41"}
                        ],
                    }
                },
            )
            res_prov = env.run_rpmx(
                ["--output", "json", "search", "--provides", "rg"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res_prov.returncode, 0)
            self.assertTrue(res_prov.item_data("package"))

            res_file = env.run_rpmx(
                ["--output", "json", "search", "--file", "/usr/bin/rg"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res_file.returncode, 0)
            self.assertTrue(res_file.item_data("package"))


class TestFeature14GuiVerifiedSearchBadge(unittest.TestCase):
    """F14: `rpmx-gui` opaque-box checks via `RPMX_CLI_BIN`, `--offline`, `--headless-smoke`, AT-SPI."""

    def _mock_cli_script(self, env: IsolatedEnv) -> str:
        """Build a shell mock rpmx script that logs calls and emits mixed verified items."""
        log_file = env.root / "gui_cli_calls.log"
        return f"""#!/bin/sh
echo "$@" >> "{log_file}"
if [ -n "${{RPMX_CONFIG:-}}" ] && [ -f "$RPMX_CONFIG" ]; then
  cat "$RPMX_CONFIG" > "{env.root}/last_gui_rpmx_config.toml"
fi
cmd=""
for a in "$@"; do
  case "$a" in
    detect|list|sources|history|search) cmd="$a"; break ;;
  esac
done
case "$cmd" in
  detect)
    echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"start","command":"detect","dry_run":false,"elevated":false}}'
    echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"distro","data":{{"id":"fedora","name":"Fedora Linux","family":"fedora","package_manager":"dnf5","upgrade_mode":"upgrade","is_immutable":false}}}}'
    echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}}'
    ;;
  list)
    echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"start","command":"list","dry_run":false,"elevated":false}}'
    echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"package","data":{{"name":"org.mozilla.firefox","version":"132.0","source":"flatpak","installed":true,"summary":"Web Browser","verified":true}}}}'
    echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"package","data":{{"name":"unverified-copr","version":"1.0","source":"copr","installed":true,"summary":"COPR app","verified":false}}}}'
    echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"item","kind":"package","data":{{"name":"unknown-meta-pkg","version":"2.0","source":"native","installed":true,"summary":"Unknown verification"}}}}'
    echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false,"summary":"Listed 3 updates"}}'
    ;;
  *)
    echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"start","command":"'"$cmd"'","dry_run":false,"elevated":false}}'
    echo '{{"event":"v1","ts":"2026-12-05T12:00:00Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}}'
    ;;
esac
"""

    def test_f14_gui_help_and_version_exit_zero(self) -> None:
        """Verify rpmx-gui --help and --version exit 0."""
        with IsolatedEnv() as env:
            h = env.run_rpmx_gui(["--help"])
            self.assertEqual(h.returncode, 0)
            self.assertIn("rpmx-gui", h.stdout)
            v = env.run_rpmx_gui(["--version"])
            self.assertEqual(v.returncode, 0)

    def test_f14_gui_check_updates_uses_rpmx_cli_bin_and_prints_count(self) -> None:
        """Verify --check-updates invokes RPMX_CLI_BIN list --updates and prints the count."""
        with IsolatedEnv() as env:
            cli = env.make_mock_rpmx(self._mock_cli_script(env))
            res = env.run_rpmx_gui(
                ["--check-updates"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("3 updates available.", res.stdout)
            calls = (env.root / "gui_cli_calls.log").read_text(encoding="utf-8")
            self.assertIn("list --updates", calls)

    def test_f14_gui_offline_flag_propagates_offline_config_to_rpmx(self) -> None:
        """Verify rpmx-gui --offline propagates offline=true in RPMX_CONFIG to rpmx."""
        with IsolatedEnv() as env:
            cli = env.make_mock_rpmx(self._mock_cli_script(env))
            res = env.run_rpmx_gui(
                ["--check-updates", "--offline"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            cfg_copy = env.root / "last_gui_rpmx_config.toml"
            self.assertTrue(cfg_copy.is_file())
            self.assertIn("offline = true", cfg_copy.read_text(encoding="utf-8"))

    def test_f14_gui_headless_smoke_tab_browse_succeeds(self) -> None:
        """Verify rpmx-gui --headless-smoke --offline --tab browse exits 0."""
        with IsolatedEnv() as env:
            if not env.has_display():
                self.skipTest("No graphical display available for GTK4 headless-smoke")
            cli = env.make_mock_rpmx(self._mock_cli_script(env))
            res = env.run_rpmx_gui(
                ["--headless-smoke", "--offline", "--tab", "browse"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
            )
            self.assertEqual(res.returncode, 0, res.stderr)

    def test_f14_gui_live_verified_badge_distinguishes_verified_vs_unverified(self) -> None:
        """Verify live GUI rows display verified symbols only for verified packages."""
        with IsolatedEnv() as env:
            if not env.atspi_available() and not GtkMcpSession.is_available():
                self.skipTest("AT-SPI / gtk-mcp display unavailable for live widget inspection")
            cli = env.make_mock_rpmx(self._mock_cli_script(env))
            if not is_pending_impl_skipped() and GtkMcpSession.is_available():
                with GtkMcpSession(
                    env,
                    ["--offline", "--tab", "installed"],
                    extra_env={"RPMX_CLI_BIN": str(cli)},
                ) as mcp:
                    ver_row = inspect_package_row_via_mcp(mcp, "flatpak", "org.mozilla.firefox")
                    unv_row = inspect_package_row_via_mcp(mcp, "copr", "unverified-copr")
                    unk_row = inspect_package_row_via_mcp(mcp, "native", "unknown-meta-pkg")
                    assert_gui_verified_symbol_contract(
                        ver_row["row_texts"],
                        verified_widget=ver_row["verified_widget"],
                        expect_verified=True,
                    )
                    assert_gui_verified_symbol_contract(
                        unv_row["row_texts"],
                        verified_widget=unv_row["verified_widget"],
                        expect_verified=False,
                    )
                    assert_gui_verified_symbol_contract(
                        unk_row["row_texts"],
                        verified_widget=unk_row["verified_widget"],
                        expect_verified=False,
                    )
                return

            if not env.atspi_available():
                self.skipTest("AT-SPI / graphical display unavailable for live widget inspection")
            rows = env.inspect_gui_rows_via_atspi(
                tab="installed",
                target_names=("org.mozilla.firefox", "unverified-copr", "unknown-meta-pkg"),
                extra_env={"RPMX_CLI_BIN": str(cli)},
            )
            self.assertIn("org.mozilla.firefox", rows)
            self.assertIn("unverified-copr", rows)
            self.assertIn("unknown-meta-pkg", rows)
            assert_atspi_verified_symbol(rows["org.mozilla.firefox"], verified=True)
            assert_atspi_verified_symbol(rows["unverified-copr"], verified=False)
            assert_atspi_verified_symbol(rows["unknown-meta-pkg"], verified=False)


def load_tests(
    loader: unittest.TestLoader,
    standard_tests: unittest.TestSuite,
    pattern: str | None,
) -> unittest.TestSuite:
    """Include GUI polish tests when unittest discovers this module without a pattern."""
    if pattern is None:
        from tests.e2e.suites.tier1_feature import test_tier1_gui_polish

        standard_tests.addTests(loader.loadTestsFromModule(test_tier1_gui_polish))
    return standard_tests


if __name__ == "__main__":
    unittest.main()
