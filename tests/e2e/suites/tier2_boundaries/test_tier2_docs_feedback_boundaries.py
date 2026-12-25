"""Tier 2 Boundary, Privacy, Redaction & Negative Fault Cases for R1, R2, and R3."""

from __future__ import annotations

import http.server
import os
import pwd
import re
import shutil
import threading
import unittest
import urllib.parse
from pathlib import Path
from typing import Any

from tests.e2e.harness.harness import (
    PROJECT_ROOT,
    GtkMcpSession,
    IsolatedEnv,
    filter_real_layout_findings,
    isolate_no_browser_xdg,
    open_feedback_dialog_via_mcp,
    skip_if_pending_impl,
    validate_contribution_docs,
    validate_release_and_license_metadata,
)
from tests.e2e.suites.tier1_feature.test_tier1_docs_feedback_release import (
    _find_dialog_buttons,
    _write_gui_feedback_mock_cli,
)


class _RecordingHttpSink:
    """Offline loopback HTTP server recording every incoming request."""

    def __init__(self) -> None:
        """Start a local daemon HTTP server to capture outbound telemetry requests."""
        self.requests: list[tuple[str, str]] = []
        self._lock = threading.Lock()
        parent = self

        class _Handler(http.server.BaseHTTPRequestHandler):
            """Minimal HTTP request handler recording incoming request methods and paths."""

            def _record(self, method: str) -> None:
                """Record the incoming HTTP method/path and respond with an empty JSON object."""
                with parent._lock:
                    parent.requests.append((method, self.path))
                self.send_response(200)
                self.send_header("Content-Length", "2")
                self.end_headers()
                self.wfile.write(b"{}")

            def do_GET(self) -> None:  # noqa: N802
                """Handle HTTP GET requests."""
                self._record("GET")

            def do_POST(self) -> None:  # noqa: N802
                """Handle HTTP POST requests."""
                self._record("POST")

            def do_CONNECT(self) -> None:  # noqa: N802
                """Handle HTTP CONNECT requests."""
                self._record("CONNECT")

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                """Silence BaseHTTPRequestHandler stderr logging."""
                return

        self._server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        self.port = self._server.server_address[1]
        self.base_url = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def __enter__(self) -> _RecordingHttpSink:
        """Enter the context manager and return this HTTP sink."""
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        """Shut down and close the background HTTP server on exit."""
        self._server.shutdown()
        self._server.server_close()


def _copy_repo_metadata_subset(dest: Path) -> Path:
    """Copy a minimal subset of repo docs and packaging metadata into `dest`."""
    dest.mkdir(parents=True, exist_ok=True)
    for rel in (
        "README.md",
        "CONTRIBUTING.md",
        "SECURITY.md",
        "CHANGELOG.md",
        "AGENTS.md",
        "GEMINI.md",
        "cliff.toml",
        "deny.toml",
        "Cargo.toml",
        "LICENSE-MIT",
        "LICENSE-APACHE",
        "rust-toolchain.toml",
        "Cargo.lock",
    ):
        src = PROJECT_ROOT / rel
        if src.is_file():
            shutil.copy2(src, dest / rel)
    for dname in ("assets", "docs", "packaging", ".github", "scripts"):
        src_d = PROJECT_ROOT / dname
        if src_d.exists():
            shutil.copytree(
                src_d,
                dest / dname,
                ignore=shutil.ignore_patterns("target", "__pycache__", "*.pyc"),
            )
    # Create lightweight placeholders for crates/ targets referenced by markdown links
    for rel in (
        "crates/rpmx-core/src/adapter/mod.rs",
        "crates/rpmx-core/src/adapter/fedora/dnf.rs",
        "crates/rpmx-core/src/adapter/fedora/rpm_ostree.rs",
        "crates/rpmx-core/src/adapter/opensuse/transactional_update.rs",
        "crates/rpmx-core/src/adapter/opensuse/zypper.rs",
        "crates/rpmx-core/src/source/mod.rs",
        "crates/rpmx-core/src/source/artifacts/appimage.rs",
        "crates/rpmx-core/src/source/artifacts/github_releases.rs",
        "crates/rpmx-core/src/source/artifacts/tarball.rs",
        "crates/rpmx-core/src/platform/diagnostics.rs",
        "crates/rpmx-core/src/runtime/scheduler.rs",
        "crates/rpmx-core/src/platform/state.rs",
        "crates/rpmx-core/tests/adapters/adapter_contract.rs",
        "crates/rpmx-core/tests/resilience/property_and_stress.rs",
        "crates/rpmx/src/main.rs",
        "crates/rpmx/tests/workflows/cli_adapters.rs",
        "crates/rpmx-gui/src/state/model.rs",
        "crates/rpmx-gui/src/ui/views/dialogs.rs",
        "crates/rpmx-gui/src/ui/theme/themes.rs",
    ):
        p = dest / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text("// stub\n", encoding="utf-8")
    return dest


class TestTier2R1DocBoundaries(unittest.TestCase):
    """R1: Negative doc-consistency fault-injection boundaries in isolated temp repo copies."""

    def test_b_r1_rejects_broken_relative_markdown_link_across_docs(self) -> None:
        """Verify validation rejects broken relative markdown links across docs."""
        with IsolatedEnv() as env:
            repo = _copy_repo_metadata_subset(env.root / "repo_broken_link")
            arch = repo / "docs" / "architecture" / "architecture.md"
            arch.write_text(
                arch.read_text(encoding="utf-8") + "\nSee [Ghost Spec](nonexistent-spec.md).\n",
                encoding="utf-8",
            )
            violations = validate_contribution_docs(repo, check_live_binaries=False)
            self.assertTrue(
                any("nonexistent-spec.md" in v for v in violations),
                f"Expected broken link violation, got: {violations!r}",
            )

    def test_b_r1_rejects_stale_config_key_and_missing_ci_commands(self) -> None:
        """Verify release checklist validation catches stale config keys and missing CI commands."""
        with IsolatedEnv() as env:
            repo = _copy_repo_metadata_subset(env.root / "repo_stale_cfg")
            rc = repo / "docs" / "operations" / "release-checklist.md"
            rc.write_text(
                rc.read_text(encoding="utf-8")
                + "\nRun `rpmx config get downloads.zypp_max_concurrent_connections`.\n",
                encoding="utf-8",
            )
            pr = repo / ".github" / "PULL_REQUEST_TEMPLATE.md"
            pr.write_text("## Summary\n\nNo checks listed.\n", encoding="utf-8")
            violations = validate_contribution_docs(repo, check_live_binaries=False)
            self.assertTrue(any("downloads.zypp_max_concurrent_connections" in v for v in violations), violations)
            self.assertTrue(any("PULL_REQUEST_TEMPLATE.md" in v for v in violations), violations)

    def test_b_r1_rejects_stale_ref_prefix_and_missing_rollback_doc(self) -> None:
        """Verify docs checks catch stale ref prefixes and missing rollback instructions."""
        with IsolatedEnv() as env:
            repo = _copy_repo_metadata_subset(env.root / "repo_stale_ref")
            contrib = repo / "CONTRIBUTING.md"
            contrib.write_text(
                contrib.read_text(encoding="utf-8").replace("refactor(", "ref(") + "\nref(ui): example\n",
                encoding="utf-8",
            )
            arch = repo / "docs" / "architecture" / "architecture.md"
            arch.write_text(
                arch.read_text(encoding="utf-8").replace("|rollback", "").replace("rollback", ""),
                encoding="utf-8",
            )
            rc = repo / "docs" / "operations" / "release-checklist.md"
            rc.write_text(rc.read_text(encoding="utf-8") + "\nTested on openSUSE Leap 15.6.\n", encoding="utf-8")
            violations = validate_contribution_docs(repo, check_live_binaries=False)
            self.assertTrue(any("ref(" in v for v in violations), violations)
            self.assertTrue(any("rollback" in v for v in violations), violations)
            self.assertTrue(any("15.6" in v for v in violations), violations)

    def test_b_r1_rejects_legacy_split_tags_and_fc45_in_release_checklist(self) -> None:
        """Verify release checklist rejects legacy split tags and obsolete Fedora targets."""
        with IsolatedEnv() as env:
            repo = _copy_repo_metadata_subset(env.root / "repo_legacy_rc_tags")
            rc = repo / "docs" / "operations" / "release-checklist.md"
            rc.write_text(
                rc.read_text(encoding="utf-8") + "\nTag gui-v0.1.0 / cli-v* with .fc45 RPMs.\n",
                encoding="utf-8",
            )
            violations = validate_contribution_docs(repo, check_live_binaries=False)
            self.assertTrue(any("cli-v*/gui-v*" in v for v in violations), violations)
            self.assertTrue(any("fc45" in v for v in violations), violations)


class TestTier2R2RedactionAndBoundaries(unittest.TestCase):
    """R2: 4096-byte URL budget, redaction boundaries, invalid flags/paths, zero tokens & zero telemetry."""

    @skip_if_pending_impl("M1", "4096B GitHub issue URL newest-line preservation pending M1")
    def test_b_r2_issue_url_4096_byte_budget_preserves_newest_log_lines(self) -> None:
        """Verify GitHub issue URL truncation respects the 4096-byte budget and keeps newest logs."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            long_pad = "x" * 190
            lines = [
                f"2026-12-06T12:00:{i:02d}Z ERROR OLD_LINE_{i:03d} {long_pad}"
                for i in range(1, 30)
            ]
            lines.append(f"2026-12-06T12:00:59Z ERROR NEWEST_FATAL_LINE_030 {long_pad}")
            (env.log_dir / "rpmx.log").write_text("\n".join(lines) + "\n", encoding="utf-8")

            res = env.run_rpmx(
                ["--output", "json", "diagnostics", "--template", "bug"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            issue_url = str(res.item_data("diagnostics")[0]["issue_url"])
            self.assertLessEqual(len(issue_url.encode("utf-8")), 4096)
            qs = urllib.parse.parse_qs(urllib.parse.urlparse(issue_url).query)
            diag_param = "\n".join(qs.get("diagnostics", []))
            self.assertIn("NEWEST_FATAL_LINE_030", diag_param)
            self.assertNotIn("OLD_LINE_001", diag_param)

    @skip_if_pending_impl("M1", "file:///home/... redaction & --export - pending M1")
    def test_b_r2_redacts_home_file_uri_and_var_home_paths(self) -> None:
        """Verify diagnostics redacts home file URIs and `/var/home` user paths."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            (env.log_dir / "rpmx.log").write_text(
                "\n".join(
                    [
                        f"2026-12-06T12:00:00Z INFO local_home={env.home_dir}/proj/app.rpm",
                        "2026-12-06T12:00:01Z INFO uri=file:///home/alice_uri/Downloads/test.rpm",
                        "2026-12-06T12:00:02Z INFO ostree_home=/var/home/bob_var/work/tool.AppImage",
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            export_file = env.root / "uri-redacted.md"
            res_json = env.run_rpmx(
                ["--output", "json", "diagnostics", "--export", str(export_file)],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res_json.returncode, 0, res_json.stderr)
            res_dash = env.run_rpmx(
                ["--output", "text", "diagnostics", "--export", "-"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res_dash.returncode, 0, res_dash.stderr)

            combined = (
                export_file.read_text(encoding="utf-8")
                + "\n"
                + res_dash.stdout
                + "\n"
                + urllib.parse.unquote(str(res_json.item_data("diagnostics")[0]["issue_url"]))
            )
            for forbidden in (
                str(env.home_dir),
                "alice_uri",
                "file:///home/alice_uri",
                "bob_var",
                "/var/home/bob_var",
            ):
                self.assertNotIn(forbidden, combined)

    def test_b_r2_redacts_tokens_auth_headers_and_url_userinfo(self) -> None:
        """Verify diagnostics redacts bearer tokens, auth headers, and URL userinfo."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            secrets = [
                "".join(["gh", "p_", "AlphaBetaGammaDelta123456"]),
                "".join(["github", "_pat_", "11AAAAAA_SecretPayload999"]),
                "".join(["gl", "pat-", "GitLabSecretToken777"]),
                "BearerSecretToken888",
                "PrivateTokenSecret666",
                "s3cr3tUserInfoPass",
                "kvSecretValue555",
            ]
            (env.log_dir / "rpmx.log").write_text(
                "\n".join(
                    [
                        f"2026-12-06T12:00:00Z WARN tok1={secrets[0]} tok2={secrets[1]} tok3={secrets[2]}",
                        f"2026-12-06T12:00:01Z WARN Authorization: Bearer {secrets[3]}",
                        f"2026-12-06T12:00:02Z WARN Private-Token: {secrets[4]}",
                        f"2026-12-06T12:00:03Z WARN url=https://alice:{secrets[5]}@example.org/repo.tar.gz",
                        f"2026-12-06T12:00:04Z WARN token={secrets[6]}",
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            export_file = env.root / "secrets-redacted.md"
            res = env.run_rpmx(
                ["--output", "json", "diagnostics", "--template", "bug", "--export", str(export_file)],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            bundle = export_file.read_text(encoding="utf-8")
            issue_url = urllib.parse.unquote(str(res.item_data("diagnostics")[0]["issue_url"]))
            for sec in secrets:
                self.assertNotIn(sec, bundle)
                self.assertNotIn(sec, issue_url)
                self.assertNotIn(sec, res.stderr)

    def test_b_r2_redacts_user_sudo_user_and_pkexec_uid_identity(self) -> None:
        """Verify diagnostics redacts USER, SUDO_USER, and PKEXEC_UID identities."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            uid = os.getuid()
            try:
                pw_name = pwd.getpwuid(uid).pw_name
            except KeyError:
                pw_name = ""

            cases: list[tuple[str, str, dict[str, str | None], Path]] = [
                (
                    "user_only",
                    "b2_env_user",
                    {"USER": "b2_env_user", "SUDO_USER": None, "PKEXEC_UID": None, "PKEXEC_USER": None, "LOGNAME": None},
                    env.root / "id-user.md",
                ),
                (
                    "sudo_user_overrides_user",
                    "b2_sudo_user",
                    {"USER": "root", "SUDO_USER": "b2_sudo_user", "PKEXEC_UID": None, "PKEXEC_USER": None},
                    env.root / "id-sudo.md",
                ),
            ]
            if pw_name and pw_name != "root" and len(pw_name) >= 2:
                cases.append(
                    (
                        "pkexec_uid_overrides_sudo_and_user",
                        pw_name,
                        {"USER": "b2_env_user", "SUDO_USER": "b2_sudo_user", "PKEXEC_UID": str(uid)},
                        env.root / "id-pkexec.md",
                    )
                )

            for label, active_user, id_env, export_file in cases:
                with self.subTest(case=label):
                    (env.log_dir / "rpmx.log").write_text(
                        f"2026-12-06T12:00:00Z INFO actor={active_user} path=/home/{active_user}/work\n",
                        encoding="utf-8",
                    )
                    res = env.run_rpmx(
                        ["--output", "json", "diagnostics", "--template", "bug", "--export", str(export_file)],
                        extra_env={"RPMX_OSTREE_BOOTED": "0", **id_env},
                    )
                    self.assertEqual(res.returncode, 0, res.stderr)
                    bundle = export_file.read_text(encoding="utf-8")
                    issue_url = urllib.parse.unquote(str(res.item_data("diagnostics")[0]["issue_url"]))
                    combined = bundle + "\n" + issue_url
                    self.assertNotIn(active_user, combined)
                    self.assertIn("<USER>", bundle)

    @skip_if_pending_impl("M1", "Opt-out RPMX_LOG_DIR redaction pending M1")
    def test_b_r2_opt_out_rpmx_log_dir_path_is_redacted(self) -> None:
        """Verify custom `RPMX_LOG_DIR` override paths are redacted from diagnostics."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            custom_log_dir = env.home_dir / ".local" / "state" / "b2_logdir_user" / "custom_logs"
            custom_log_dir.mkdir(parents=True, exist_ok=True)
            (custom_log_dir / "rpmx.log").write_text(
                f"2026-12-06T12:00:00Z INFO log_dir={custom_log_dir}/rpmx.log\n",
                encoding="utf-8",
            )
            res = env.run_rpmx(
                ["--output", "text", "diagnostics", "--export", "-"],
                extra_env={
                    "RPMX_OSTREE_BOOTED": "0",
                    "RPMX_LOG_DIR": str(custom_log_dir),
                    "USER": "b2_logdir_user",
                    "SUDO_USER": None,
                    "PKEXEC_UID": None,
                    "PKEXEC_USER": None,
                },
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertNotIn(str(env.home_dir), res.stdout)
            self.assertNotIn("b2_logdir_user", res.stdout)
            self.assertIn("~/.local/state/<USER>/custom_logs", res.stdout)

    def test_b_r2_empty_or_missing_logs_produces_valid_diagnostics_bundle(self) -> None:
        """Verify diagnostics produces a valid bundle when logs directory is empty or missing."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            shutil.rmtree(env.log_dir)
            export_file = env.root / "empty-logs.md"
            res = env.run_rpmx(
                ["--output", "json", "diagnostics", "--template", "bug", "--export", str(export_file)],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertTrue(export_file.is_file())
            self.assertGreater(len(export_file.read_text(encoding="utf-8").strip()), 20)
            items = res.item_data("diagnostics")
            self.assertEqual(len(items), 1)
            self.assertTrue(str(items[0].get("issue_url", "")).startswith("https://github.com/aka-0x4C3DD/rpmx/issues/new"))

    def test_b_r2_invalid_template_bogus_exits_2(self) -> None:
        """Verify invalid diagnostics `--template bogus` exits with CLI usage code 2."""
        with IsolatedEnv("fedora-41-workstation") as env:
            res = env.run_rpmx(
                ["--output", "json", "diagnostics", "--template", "bogus"],
                check_v1=False,
            )
            self.assertEqual(res.returncode, 2)

    def test_b_r2_invalid_export_unwritable_path_exits_nonzero(self) -> None:
        """Verify unwritable diagnostics `--export` target exits with a non-zero status."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            blocker_file = env.root / "blocker_file"
            blocker_file.write_text("x", encoding="utf-8")
            bad_target = blocker_file / "diag.md"
            res = env.run_rpmx(
                ["--output", "json", "diagnostics", "--export", str(bad_target)],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertFalse(bad_target.exists())
            self.assertTrue(res.error_events())

    def test_b_r2_zero_stored_github_tokens_across_xdg_dirs(self) -> None:
        """Verify diagnostics writes no GitHub tokens anywhere under XDG state/config dirs."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            out_path = env.root / "zero-token-diag.md"
            res = env.run_rpmx(
                ["--output", "json", "diagnostics", "--template", "bug", "--export", str(out_path)],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0)
            for root_dir in (env.xdg_config, env.xdg_data, env.xdg_state, env.xdg_cache, env.home_dir):
                for fp in root_dir.rglob("*"):
                    if fp.is_file():
                        txt = fp.read_text(encoding="utf-8", errors="ignore")
                        for pat in ("ghp_", "github_pat_", "gho_", "ghu_", "ghs_"):
                            self.assertNotIn(pat, txt, f"Unexpected token pattern {pat!r} stored in {fp}")

    def test_b_r2_zero_silent_telemetry_http_sink_cli_and_gui(self) -> None:
        """Verify CLI and GUI diagnostics emit zero background HTTP requests."""
        with IsolatedEnv("fedora-41-workstation") as env, _RecordingHttpSink() as sink:
            env.install_standard_mocks(["dnf5"])
            (env.log_dir / "rpmx.log").write_text("2026-12-06T12:00:00Z INFO offline check\n", encoding="utf-8")
            out_path = env.root / "telemetry-check.md"
            sink_env = {
                "RPMX_OSTREE_BOOTED": "0",
                "HTTP_PROXY": sink.base_url,
                "HTTPS_PROXY": sink.base_url,
                "ALL_PROXY": sink.base_url,
                "RPMX_GITHUB_API": sink.base_url,
                "GITHUB_API": sink.base_url,
            }
            res = env.run_rpmx(
                ["--output", "json", "diagnostics", "--template", "bug", "--export", str(out_path)],
                extra_env=sink_env,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(sink.requests, [], f"CLI diagnostics emitted unexpected HTTP traffic: {sink.requests!r}")

            if GtkMcpSession.is_available():
                cli = _write_gui_feedback_mock_cli(env)
                with GtkMcpSession(
                    env,
                    ["--offline", "--tab", "activity"],
                    extra_env={"RPMX_CLI_BIN": str(cli), **sink_env},
                    isolate_gsettings=True,
                ) as mcp:
                    open_feedback_dialog_via_mcp(mcp)
                    exp = mcp.query(
                        {"type_name": "GtkExpander", "state": {"visible": True}}
                    ).get("matches", [])
                    if exp:
                        mcp.set_property(exp[0]["ref"], "expanded", True)
                    mcp.settle(0.25)
                self.assertEqual(
                    sink.requests, [], f"GUI Feedback dialog emitted silent telemetry: {sink.requests!r}"
                )


class TestTier2R2GuiFeedbackBoundaries(unittest.TestCase):
    """R2: Live GTK4 Feedback dialog edge states & UriLauncher error fallback."""

    @skip_if_pending_impl("M1", "Feedback dialog template switch sensitivity & Save/Copy independence pending M1")
    def test_b_r2_gui_feedback_feature_and_feedback_templates_toggle_state(self) -> None:
        """Verify toggling GUI feedback template type updates the rendered report state."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_feedback_mock_cli(env)
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "activity"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
                isolate_gsettings=True,
            ) as mcp:
                open_feedback_dialog_via_mcp(mcp)
                combo_matches = mcp.query(
                    {"type_name": "AdwComboRow", "state": {"visible": True, "mapped": True}}
                ).get("matches", [])
                if not combo_matches:
                    combo_matches = mcp.query(
                        {"type_name": "GtkDropDown", "state": {"visible": True, "mapped": True}}
                    ).get("matches", [])
                self.assertTrue(combo_matches, "Expected template selector (AdwComboRow/GtkDropDown)")
                combo_ref = combo_matches[0]["ref"]

                for idx in (1, 2):
                    mcp.set_property(combo_ref, "selected", idx)
                    mcp.settle(0.2)
                    rows = mcp.query(
                        {
                            "type_name": "AdwSwitchRow",
                            "text_contains": "Attach Redacted System Info",
                            "state": {"visible": True},
                        }
                    ).get("matches", [])
                    if rows:
                        sens = mcp.get_property(rows[0]["ref"], "sensitive")
                        act = mcp.get_property(rows[0]["ref"], "active")
                        self.assertTrue(
                            (not sens) or (not act),
                            f"Expected Attach switch disabled/off for template idx={idx}, got sensitive={sens}, active={act}",
                        )
                    else:
                        switches = mcp.query(
                            {"type_name": "GtkSwitch", "state": {"visible": True}}
                        ).get("matches", [])
                        self.assertTrue(switches)
                        sens = mcp.get_property(switches[-1]["ref"], "sensitive")
                        act = mcp.get_property(switches[-1]["ref"], "active")
                        self.assertTrue((not sens) or (not act))

                    btns = _find_dialog_buttons(mcp)
                    self.assertTrue(mcp.get_property(btns["Copy Redacted Bundle"]["ref"], "sensitive"))
                    self.assertTrue(mcp.get_property(btns["Save Redacted Bundle…"]["ref"], "sensitive"))

    @skip_if_pending_impl("M1", "Feedback dialog UriLauncher failure fallback + Copy Issue URL pending M1")
    def test_b_r2_gui_feedback_open_on_github_failure_fallback_stays_open_with_copy_url(self) -> None:
        """Verify GUI feedback keeps dialog open with copy-URL fallback if browser launch fails."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_feedback_mock_cli(env)
            no_browser_env = isolate_no_browser_xdg(env)
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "activity"],
                extra_env={"RPMX_CLI_BIN": str(cli), **no_browser_env},
                isolate_gsettings=True,
            ) as mcp:
                open_feedback_dialog_via_mcp(mcp)
                mcp.interact(
                    {
                        "target": {
                            "type_name": "GtkButton",
                            "text": "Open on GitHub",
                            "state": {"visible": True},
                        },
                        "operation": "activate",
                    }
                )
                wf_copy_url = mcp.wait_for(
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
                self.assertTrue(
                    wf_copy_url.get("satisfied", True),
                    f"Expected `Copy Issue URL` fallback button on UriLauncher failure: {wf_copy_url!r}",
                )
                btns = _find_dialog_buttons(mcp)
                self.assertIn("Open on GitHub", btns, "Dialog should stay open on launch failure")
                self.assertTrue(mcp.get_property(btns["Copy Issue URL"]["ref"], "sensitive"))
                mcp.interact({"target": btns["Copy Issue URL"]["ref"], "operation": "activate"})
                mcp.settle(0.2)

    @skip_if_pending_impl("M1", "Feedback dialog empty-logs preview pending M1")
    def test_b_r2_gui_feedback_dialog_preview_empty_logs_still_renders_system_info(self) -> None:
        """Verify GUI feedback preview still renders system info when log directory is empty."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            shutil.rmtree(env.log_dir)
            cli = _write_gui_feedback_mock_cli(env, log_tail_lines=[])
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "activity"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
                isolate_gsettings=True,
            ) as mcp:
                open_feedback_dialog_via_mcp(mcp)
                exp = mcp.query(
                    {
                        "type_name": "GtkExpander",
                        "ancestor": {"type_name": "AdwDialog"},
                        "state": {"visible": True, "mapped": True},
                    }
                ).get("matches", [])
                self.assertTrue(exp)
                mcp.set_property(exp[0]["ref"], "expanded", True)
                wf = mcp.wait_for(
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
                self.assertTrue(wf.get("satisfied", True))
                tv = mcp.query(
                    {
                        "type_name": "GtkTextView",
                        "ancestor": {"type_name": "AdwDialog"},
                        "state": {"visible": True, "mapped": True},
                    }
                ).get("matches", [])
                self.assertTrue(tv)
                txt = str(mcp.call("inspect_text", {"target": tv[0]["ref"], "limit": 8192}).get("text") or "")
                self.assertIn("YAPA Diagnostics Report", txt)
                self.assertIn("Redacted Config", txt)
                self.assertIn("Recent Logs", txt)

    @skip_if_pending_impl("M1", "Feedback dialog 320px narrow reflow pending M1")
    def test_b_r2_gui_feedback_dialog_320px_narrow_zero_overflow(self) -> None:
        """Verify GUI feedback dialog fits cleanly at 320px width with zero horizontal overflow."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_feedback_mock_cli(env)
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "activity"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
                isolate_gsettings=True,
            ) as mcp:
                mcp.resize_window(320)
                open_feedback_dialog_via_mcp(mcp)
                audit = mcp.audit_layout(checks=["outside_parent", "overlapping_siblings"])
                self.assertEqual(filter_real_layout_findings(audit), [], audit)


class TestTier2R3MetadataBoundaries(unittest.TestCase):
    """R3: Negative metadata & license compliance fault-injection boundaries."""

    def test_b_r3_rejects_corrupt_metainfo_xml_and_wrong_release_date(self) -> None:
        """Verify packaging check rejects corrupt AppStream metainfo XML and wrong release date."""
        with IsolatedEnv() as env:
            repo = _copy_repo_metadata_subset(env.root / "r3_meta_fault")
            meta = repo / "packaging" / "desktop" / "io.github.aka_0x4C3DD.rpmx.metainfo.xml"
            orig = meta.read_text(encoding="utf-8")

            meta.write_text(re.sub(r'date="[^"]+"', 'date="2025-01-01"', orig), encoding="utf-8")
            v_date = validate_release_and_license_metadata(repo, run_external_validators=False)
            self.assertTrue(any("metainfo.xml" in v and "2026-12-06" in v for v in v_date), v_date)

            meta.write_text("<component><unclosed></component>", encoding="utf-8")
            v_xml = validate_release_and_license_metadata(repo, run_external_validators=False)
            self.assertTrue(any("Malformed metainfo.xml" in v for v in v_xml), v_xml)

    def test_b_r3_rejects_corrupt_desktop_entry(self) -> None:
        """Verify `desktop-file-validate` rejects corrupt desktop entry metadata."""
        if not shutil.which("desktop-file-validate"):
            self.skipTest("desktop-file-validate not installed")
        with IsolatedEnv() as env:
            repo = _copy_repo_metadata_subset(env.root / "r3_desktop_fault")
            dt = repo / "packaging" / "desktop" / "io.github.aka_0x4C3DD.rpmx.desktop"
            dt.write_text("[Desktop Entry]\nName=Broken\n", encoding="utf-8")
            v = validate_release_and_license_metadata(repo, run_external_validators=True)
            self.assertTrue(any("desktop-file-validate" in x for x in v), v)

    def test_b_r3_rejects_flatpak_home_escape_and_missing_license_install(self) -> None:
        """Verify Flatpak manifest check rejects `--filesystem=home` escapes and missing license install."""
        with IsolatedEnv() as env:
            repo = _copy_repo_metadata_subset(env.root / "r3_fp_fault")
            fp = repo / "packaging" / "flatpak" / "io.github.aka_0x4C3DD.rpmx.yml"
            fp.write_text(
                "\n".join(
                    ln for ln in fp.read_text(encoding="utf-8").splitlines() if "LICENSE-MIT" not in ln
                )
                + "\n  - --filesystem=home\n",
                encoding="utf-8",
            )
            v = validate_release_and_license_metadata(repo, run_external_validators=False)
            self.assertTrue(any("--filesystem=home" in x for x in v), v)
            self.assertTrue(any("LICENSE-MIT" in x and "Flatpak" in x for x in v), v)

    def test_b_r3_rejects_rpm_spec_hardcoded_cli_tag_and_deny_toml_wildcard(self) -> None:
        """Verify spec/deny checks reject hardcoded CLI release tags and wildcard license allows."""
        with IsolatedEnv() as env:
            repo = _copy_repo_metadata_subset(env.root / "r3_spec_deny_fault")
            spec = repo / "packaging" / "rpm" / "rpmx.spec"
            spec.write_text(
                re.sub(r"v%\{(?:upstream_)?version\}", "cli-v%{version}", spec.read_text(encoding="utf-8")),
                encoding="utf-8",
            )
            deny = repo / "deny.toml"
            deny.write_text(
                deny.read_text(encoding="utf-8").replace('wildcards = "deny"', 'wildcards = "allow"'),
                encoding="utf-8",
            )
            v = validate_release_and_license_metadata(repo, run_external_validators=False)
            self.assertTrue(any("Source0" in x for x in v), v)
            self.assertTrue(any("wildcards" in x for x in v), v)

    def test_b_r2_rejects_gui_rpm_missing_bundled_cli_or_external_cli_requires(self) -> None:
        """Verify RPM spec check rejects GUI subpackages missing bundled CLI binary or mismatched requires."""
        with IsolatedEnv() as env:
            repo = _copy_repo_metadata_subset(env.root / "r2_spec_gui_fault")
            spec = repo / "packaging" / "rpm" / "rpmx.spec"
            orig = spec.read_text(encoding="utf-8")
            mutated = orig.replace(
                "%files -n yapa-gui\n%license LICENSE-MIT LICENSE-APACHE\n%doc README.md docs/specs/events.md\n%{_bindir}/rpmx\n",
                "%files -n yapa-gui\n%license LICENSE-MIT LICENSE-APACHE\n%doc README.md docs/specs/events.md\n",
            ).replace(
                "%package -n yapa-gui\n",
                "%package -n yapa-gui\nRequires:       rpmx = %{version}-%{release}\n",
            )
            self.assertNotEqual(orig, mutated)
            spec.write_text(mutated, encoding="utf-8")
            v = validate_release_and_license_metadata(repo, run_external_validators=False)
            self.assertTrue(any("%{_bindir}/rpmx`" in x for x in v), v)
            self.assertTrue(any("yapa-gui" in x and "Requires" in x for x in v), v)


if __name__ == "__main__":
    unittest.main()
