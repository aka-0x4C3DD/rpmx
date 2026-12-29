"""Tier 1 Feature Coverage for R1 (Contribution Docs), R2 (Diagnostics & Feedback), and R3 (Licensing & Packaging)."""

from __future__ import annotations

import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import tomllib
import unittest
import urllib.parse
import xml.etree.ElementTree as ET
from pathlib import Path
from typing import Any

from tests.e2e.harness.harness import (
    PROJECT_ROOT,
    GtkMcpSession,
    IsolatedEnv,
    _parse_issue_template_yaml,
    filter_real_layout_findings,
    open_feedback_dialog_via_mcp,
    resolve_rpmx_bin,
    resolve_rpmx_gui_bin,
    skip_if_pending_impl,
    validate_contribution_docs,
    validate_release_and_license_metadata,
)


def _write_gui_feedback_mock_cli(
    env: IsolatedEnv,
    *,
    fail_detect: bool = False,
    error_message: str = "Mock backend sync failed",
    log_tail_lines: list[str] | None = None,
) -> Path:
    """Create a mock `rpmx` CLI wrapper for GUI Feedback & About tests."""
    payload = {
        "fail_detect": fail_detect,
        "error_message": error_message,
        "log_tail": log_tail_lines or [],
    }
    payload_file = env.root / "gui_feedback_payload.json"
    payload_file.write_text(json.dumps(payload), encoding="utf-8")

    script = f"""#!{sys.executable}
import json, os, sys

with open({str(payload_file)!r}, "r", encoding="utf-8") as fh:
    data = json.load(fh)

argv = sys.argv[1:]
cmd = ""
for a in argv:
    if a in ("detect", "list", "search", "sources", "history", "info", "diagnostics"):
        cmd = a
        break

def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\\n")

is_json = "--output" in argv and (
    argv[argv.index("--output") + 1] == "json" if argv.index("--output") + 1 < len(argv) else False
)

if cmd == "diagnostics":
    export_target = None
    if "--export" in argv:
        idx = argv.index("--export")
        if idx + 1 < len(argv):
            export_target = argv[idx + 1]
    bundle = "# rpmX Redacted Diagnostics\\n\\n- Version: 0.1.0\\n- Distro: Fedora Linux 41\\n"
    if data["log_tail"]:
        bundle += "\\n## Recent Logs\\n```text\\n" + "\\n".join(data["log_tail"]) + "\\n```\\n"
    if export_target and export_target != "-":
        with open(export_target, "w", encoding="utf-8") as out_f:
            out_f.write(bundle)
    if is_json:
        emit({{"event": "v1", "ts": "2026-12-06T12:00:00Z", "type": "start", "command": "diagnostics", "dry_run": False, "elevated": False}})
        emit({{"event": "v1", "ts": "2026-12-06T12:00:00Z", "type": "item", "kind": "diagnostics", "data": {{"issue_url": "https://github.com/aka-0x4C3DD/rpmx/issues/new?template=bug_report.yml&labels=bug&rpmx_version=0.1.0&distro=Fedora+Linux+41", "report_markdown": bundle, "tail_lines": data["log_tail"]}}}})
        emit({{"event": "v1", "ts": "2026-12-06T12:00:00Z", "type": "done", "ok": True, "exit_code": 0, "staged": False, "reboot_required": False}})
    else:
        if export_target == "-":
            sys.stdout.write(bundle)
        else:
            sys.stdout.write("https://github.com/aka-0x4C3DD/rpmx/issues/new?template=bug_report.yml\\n")
    sys.exit(0)

emit({{"event": "v1", "ts": "2026-12-06T12:00:00Z", "type": "start", "command": cmd or "unknown", "dry_run": False, "elevated": False}})
if cmd == "detect":
    if data["fail_detect"]:
        emit({{"event": "v1", "ts": "2026-12-06T12:00:00Z", "type": "error", "code": "backend_error", "message": data["error_message"]}})
        emit({{"event": "v1", "ts": "2026-12-06T12:00:00Z", "type": "done", "ok": False, "exit_code": 13, "staged": False, "reboot_required": False}})
        sys.exit(13)
    emit({{"event": "v1", "ts": "2026-12-06T12:00:00Z", "type": "item", "kind": "distro", "data": {{"id": "fedora", "name": "Fedora Linux", "pretty_name": "Fedora Linux 41", "family": "fedora", "package_manager": "dnf5", "upgrade_mode": "upgrade", "is_immutable": False, "supports_rollback": True, "logo": "fedora-logo-icon"}}}})
elif cmd == "list":
    if data["fail_detect"]:
        emit({{"event": "v1", "ts": "2026-12-06T12:00:00Z", "type": "error", "code": "backend_error", "message": data["error_message"]}})
        emit({{"event": "v1", "ts": "2026-12-06T12:00:00Z", "type": "done", "ok": False, "exit_code": 13, "staged": False, "reboot_required": False}})
        sys.exit(13)
emit({{"event": "v1", "ts": "2026-12-06T12:00:00Z", "type": "done", "ok": True, "exit_code": 0, "staged": False, "reboot_required": False}})
"""
    return env.make_mock_rpmx(script, name="mock-rpmx-gui-feedback")


def _find_dialog_buttons(mcp: GtkMcpSession) -> dict[str, dict[str, Any]]:
    """Return visible dialog buttons keyed by their trimmed label text."""
    matches = mcp.query(
        {
            "type_name": "GtkButton",
            "ancestor": {"type_name": "AdwDialog"},
            "state": {"visible": True, "mapped": True},
        }
    ).get("matches", [])
    by_text: dict[str, dict[str, Any]] = {}
    for m in matches:
        txt = (m.get("text") or "").strip()
        if not txt:
            lbl = mcp.get_property(m["ref"], "label")
            if isinstance(lbl, str):
                txt = lbl.strip()
        if txt:
            by_text[txt] = m
    return by_text


def _list_scope_actions(mcp: GtkMcpSession, scope: str) -> list[dict[str, object]]:
    """Return available GTK actions for the requested scope, or an empty list when unavailable."""
    try:
        ok, actions = mcp.try_call("list_actions", {"scope": scope})
    except (RuntimeError, OSError, KeyError, ValueError, TypeError):
        return []
    if not ok or not isinstance(actions, dict):
        return []
    raw_actions = actions.get("actions", [])
    return raw_actions if isinstance(raw_actions, list) else []


def _try_activate_about(mcp: GtkMcpSession, aname: str, scope: str) -> bool:
    """Attempt to activate a discovered about action; return False if unsupported or unavailable."""
    try:
        ok, _ = mcp.try_call("activate_action", {"name": aname, "scope": scope})
    except (RuntimeError, OSError, KeyError, ValueError, TypeError):
        return False
    return ok


class TestTier1R1ContributionDocs(unittest.TestCase):
    """R1: Contribution documentation, templates, links, config keys, and CI command parity."""

    @skip_if_pending_impl("M2", "R1 contribution doc fixes pending M2")
    def test_r1_contribution_docs_all_relative_links_and_ci_parity(self) -> None:
        """Verify contribution docs have valid relative links and match CI commands."""
        violations = validate_contribution_docs(PROJECT_ROOT, check_live_binaries=True)
        self.assertEqual(violations, [], f"Contribution doc violations: {violations!r}")

    @skip_if_pending_impl("M2", "PR template --all-features & rpmx-gui --no-default-features pending M2")
    def test_r1_pr_template_contains_all_ci_verification_commands(self) -> None:
        """Verify the PR template lists all required CI check commands and MSRV."""
        pr_text = (PROJECT_ROOT / ".github" / "PULL_REQUEST_TEMPLATE.md").read_text(encoding="utf-8")
        for cmd in (
            "cargo fmt --all -- --check",
            "cargo clippy --workspace --all-targets --all-features -- -D warnings",
            "cargo clippy -p rpmx --no-default-features -- -D warnings",
            "cargo clippy -p rpmx-gui --no-default-features -- -D warnings",
            "cargo test --workspace --all-features",
            "cargo test -p rpmx-core --no-default-features",
            "cargo-deny --offline --all-features check",
            "1.93.0",
        ):
            self.assertIn(cmd, pr_text)

    @skip_if_pending_impl("M2", "CONTRIBUTING.md & AGENTS.md alignment pending M2")
    def test_r1_contributing_and_agents_match_cliff_and_branch_policy(self) -> None:
        """Verify CONTRIBUTING, AGENTS, SECURITY, and CHANGELOG align with cliff.toml and policy."""
        cliff = tomllib.loads((PROJECT_ROOT / "cliff.toml").read_text(encoding="utf-8"))
        parsers = cliff.get("git", {}).get("commit_parsers", [])
        self.assertTrue(any("refactor" in str(p.get("message", "")) for p in parsers))

        contrib = (PROJECT_ROOT / "CONTRIBUTING.md").read_text(encoding="utf-8")
        self.assertIn("refactor(", contrib)
        self.assertIsNone(re.search(r"(?<![A-Za-z0-9_-])ref\(", contrib))
        self.assertIn("cargo clippy -p rpmx-gui --no-default-features -- -D warnings", contrib)
        self.assertTrue("gtk4-devel" in contrib or "libgtk-4-dev" in contrib)
        self.assertTrue("libadwaita-devel" in contrib or "libadwaita-1-dev" in contrib)
        self.assertTrue("pkgconf" in contrib or "pkg-config" in contrib)
        for token in (
            "MOCK_BACKEND",
            "tests/e2e/",
            "AGENTS.md",
            "GEMINI.md",
            "docs/design/DESIGN.md",
            "docs/operations/journal.md",
            "SECURITY.md",
            "CHANGELOG.md",
        ):
            self.assertIn(token, contrib)

        agents = (PROJECT_ROOT / "AGENTS.md").read_text(encoding="utf-8")
        self.assertIn("cargo clippy -p rpmx-gui --no-default-features -- -D warnings", agents)
        self.assertIn("SECURITY.md", agents)
        self.assertIn("CHANGELOG.md", agents)
        self.assertRegex(agents, r"\bmain\b")

        sec = (PROJECT_ROOT / "SECURITY.md").read_text(encoding="utf-8")
        self.assertIn("https://github.com/aka-0x4C3DD/rpmx/security/advisories/new", sec)
        self.assertIn("--elevated-worker", sec)
        self.assertRegex(sec, r"v0\.1\.(?:x|0|1)")
        self.assertIsNone(re.search(r"(?<![A-Za-z0-9_-])(?:cli|gui)-v", sec))

        changelog = (PROJECT_ROOT / "CHANGELOG.md").read_text(encoding="utf-8")
        self.assertIn("Keep a Changelog", changelog)
        self.assertIn("## [Unreleased]", changelog)
        self.assertIn("## [0.1.0] - 2026-12-06", changelog)
        self.assertIn("yapa-cli", changelog)
        self.assertIn("yapa-gui", changelog)
        self.assertIn("releases/tag/v0.1.0", changelog)
        self.assertIsNone(re.search(r"(?<![A-Za-z0-9_-])(?:cli|gui)-v", changelog))

    @skip_if_pending_impl("M2", "bug_report.yml rpmx-diagnostics.md alignment pending M2")
    def test_r1_issue_templates_structure_and_diagnostics_filename(self) -> None:
        """Verify GitHub issue template config and diagnostics attachment fields."""
        tpl_dir = PROJECT_ROOT / ".github" / "ISSUE_TEMPLATE"
        cfg = _parse_issue_template_yaml((tpl_dir / "config.yml").read_text(encoding="utf-8"))
        self.assertIs(cfg.get("blank_issues_enabled"), False)

        bug_raw = (tpl_dir / "bug_report.yml").read_text(encoding="utf-8")
        bug = _parse_issue_template_yaml(bug_raw)
        bug_ids = [item.get("id") for item in bug["body"] if isinstance(item, dict) and item.get("id")]
        self.assertIn("diagnostics", bug_ids)
        self.assertIn("rpmx-diagnostics.md", bug_raw)

        feat = _parse_issue_template_yaml((tpl_dir / "feature_request.yml").read_text(encoding="utf-8"))
        feat_ids = [item.get("id") for item in feat["body"] if isinstance(item, dict) and item.get("id")]
        self.assertNotIn("diagnostics", feat_ids)

        fb = _parse_issue_template_yaml((tpl_dir / "feedback.yml").read_text(encoding="utf-8"))
        fb_ids = [item.get("id") for item in fb["body"] if isinstance(item, dict) and item.get("id")]
        self.assertNotIn("diagnostics", fb_ids)

    @skip_if_pending_impl("M2", "architecture.md rollback & release-checklist.md fixes pending M2")
    def test_r1_architecture_and_release_checklist_consistency(self) -> None:
        """Verify architecture docs and release checklist match supported commands and configs."""
        arch = (PROJECT_ROOT / "docs" / "architecture" / "architecture.md").read_text(encoding="utf-8")
        arch_norm = re.sub(r"\s+", " ", arch)
        self.assertIsNone(re.search(r"install\s*\|\s*remove(?!\s*\|\s*rollback)", arch_norm))
        self.assertTrue(
            any(
                "--from tarball" in p and "install" in p and "remove" in p and "rollback" in p
                for p in (re.sub(r"\s+", " ", para) for para in arch.split("\n\n"))
            )
        )

        rc = (PROJECT_ROOT / "docs" / "operations" / "release-checklist.md").read_text(encoding="utf-8")
        self.assertNotIn("15.6", rc)
        self.assertNotIn("fc45", rc.lower())
        self.assertIn("v*", rc)
        self.assertIsNone(re.search(r"(?<![A-Za-z0-9_-])(?:cli|gui)-v", rc))
        self.assertIn("system.zypp.max_concurrent_connections", rc)
        self.assertNotIn("downloads.zypp_max_concurrent_connections", rc)
        rc_low = rc.lower()
        self.assertIn("obs", rc_low)
        self.assertIn("copr", rc_low)
        self.assertIn("skip", rc_low)


class TestTier1R2CliDiagnostics(unittest.TestCase):
    """R2: CLI `diagnostics` (`--template`, `--export`, `--export -`, `--tail`, `v1` NDJSON)."""

    def test_r2_cli_diagnostics_json_v1_template_bug_issue_url(self) -> None:
        """Verify CLI bug diagnostics JSON emits a bounded GitHub issue URL with diagnostics."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            res = env.run_rpmx(
                ["--output", "json", "diagnostics", "--template", "bug"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            items = res.item_data("diagnostics")
            self.assertEqual(len(items), 1, res.events)
            issue_url = str(items[0].get("issue_url", ""))
            self.assertLessEqual(len(issue_url.encode("utf-8")), 4096)
            parsed = urllib.parse.urlparse(issue_url)
            self.assertEqual(parsed.scheme, "https")
            self.assertEqual(parsed.netloc, "github.com")
            self.assertEqual(parsed.path, "/aka-0x4C3DD/rpmx/issues/new")
            qs = urllib.parse.parse_qs(parsed.query)
            self.assertEqual(qs.get("template"), ["bug_report.yml"])
            self.assertEqual(qs.get("labels"), ["bug"])
            self.assertTrue(qs.get("rpmx_version"))
            self.assertTrue(qs.get("distro"))
            self.assertIn("diagnostics", qs)

    def test_r2_cli_diagnostics_json_v1_templates_feature_and_feedback(self) -> None:
        """Verify feature and feedback diagnostics templates omit raw diagnostics payloads."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            for tpl_arg, expected_file, expected_label in (
                ("feature", "feature_request.yml", "enhancement"),
                ("feedback", "feedback.yml", "feedback"),
            ):
                res = env.run_rpmx(
                    ["--output", "json", "diagnostics", "--template", tpl_arg],
                    extra_env={"RPMX_OSTREE_BOOTED": "0"},
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                items = res.item_data("diagnostics")
                self.assertEqual(len(items), 1)
                qs = urllib.parse.parse_qs(urllib.parse.urlparse(items[0]["issue_url"]).query)
                self.assertEqual(qs.get("template"), [expected_file])
                self.assertEqual(qs.get("labels"), [expected_label])
                self.assertTrue(qs.get("rpmx_version"))
                self.assertTrue(qs.get("distro"))
                self.assertNotIn("diagnostics", qs)

    def test_r2_cli_diagnostics_export_file_and_tail_count(self) -> None:
        """Verify file export writes private permissions and honors the --tail line limit."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            log_lines = [f"2026-12-06T12:00:{i:02d}Z INFO marker-line-{i:03d}" for i in range(1, 101)]
            (env.log_dir / "rpmx.log").write_text("\n".join(log_lines) + "\n", encoding="utf-8")

            out_path = env.root / "rpmx-diagnostics.md"
            res = env.run_rpmx(
                ["--output", "json", "diagnostics", "--tail", "10", "--export", str(out_path)],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertTrue(out_path.is_file())
            mode = stat.S_IMODE(out_path.stat().st_mode)
            self.assertEqual(mode & 0o077, 0, f"Exported diagnostics file should be private, got {oct(mode)}")

            body = out_path.read_text(encoding="utf-8")
            for idx in range(91, 101):
                self.assertIn(f"marker-line-{idx:03d}", body)
            for idx in range(1, 91):
                self.assertNotIn(f"marker-line-{idx:03d}", body)

    @skip_if_pending_impl("M1", "`rpmx diagnostics --export -` stdout export pending M1")
    def test_r2_cli_diagnostics_export_dash_text_stdout(self) -> None:
        """Verify text-mode --export - streams redacted Markdown diagnostics to stdout."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            (env.log_dir / "rpmx.log").write_text(
                "2026-12-06T12:00:00Z INFO stdout-tail-check-line\n", encoding="utf-8"
            )
            res = env.run_rpmx(
                ["--output", "text", "diagnostics", "--tail", "5", "--export", "-"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("stdout-tail-check-line", res.stdout)
            self.assertIn("#", res.stdout)

    @skip_if_pending_impl("M1", "`rpmx --output json diagnostics --export -` v1 NDJSON preservation pending M1")
    def test_r2_cli_diagnostics_export_dash_json_preserves_v1_ndjson(self) -> None:
        """Verify JSON-mode --export - never leaks raw Markdown onto v1 NDJSON stdout."""
        with IsolatedEnv("fedora-41-workstation") as env:
            env.install_standard_mocks(["dnf5"])
            (env.log_dir / "rpmx.log").write_text(
                "2026-12-06T12:00:00Z INFO json-dash-export-line\n", encoding="utf-8"
            )
            res = env.run_rpmx(
                ["--output", "json", "diagnostics", "--tail", "5", "--export", "-"],
                extra_env={"RPMX_OSTREE_BOOTED": "0"},
            )
            self.assertIn(res.returncode, (0, 2), res.stderr)
            self.assertFalse(
                any(ln.lstrip().startswith("#") for ln in res.stdout.splitlines()),
                f"Raw Markdown leaked onto JSON stdout: {res.stdout!r}",
            )
            if res.returncode == 2:
                errs = res.error_events()
                self.assertTrue(
                    any(ev.get("code") == "invalid_export_target" for ev in errs),
                    f"Expected invalid_export_target error event, got {res.events!r}",
                )
                done = res.done_event()
                self.assertIsNotNone(done)
                assert done is not None
                self.assertFalse(done["ok"])
                self.assertEqual(done["exit_code"], 2)
            else:
                items = res.item_data("diagnostics")
                self.assertEqual(len(items), 1)


class TestTier1R2GuiFeedbackDialog(unittest.TestCase):
    """R2: Live GTK4 `present_feedback_dialog` UX via `GtkMcpSession`."""

    @skip_if_pending_impl("M1", "Feedback dialog Copy/Save/Preview UX pending M1")
    def test_r2_gui_feedback_dialog_opens_from_activity_with_action_buttons(self) -> None:
        """Verify the Feedback dialog opens with Copy, Save, Open, and preview controls."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_feedback_mock_cli(env)
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "dashboard"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
                isolate_gsettings=True,
            ) as mcp:
                open_feedback_dialog_via_mcp(mcp)
                btns = _find_dialog_buttons(mcp)
                for req in ("Copy Redacted Bundle", "Save Redacted Bundle…", "Open on GitHub"):
                    self.assertIn(req, btns, f"Missing button {req!r} in {list(btns)!r}")
                    self.assertTrue(mcp.get_property(btns[req]["ref"], "sensitive"), req)
                expanders = mcp.query(
                    {"type_name": "GtkExpander", "state": {"visible": True, "mapped": True}}
                ).get("matches", [])
                self.assertTrue(expanders, "Expected collapsible GtkExpander preview in Feedback dialog")

    @skip_if_pending_impl("M1", "Feedback dialog collapsible redacted preview pending M1")
    def test_r2_gui_feedback_dialog_expander_shows_readonly_monospace_redacted_preview(self) -> None:
        """Verify the expanded diagnostics preview is read-only, monospace, and redacted."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            secret_tok = "ghp" + chr(95) + "Tier1FeedbackSecretToken999"
            (env.log_dir / "rpmx.log").write_text(
                f"2026-12-06T12:00:00Z ERROR user=tier1_secret_user home={env.home_dir}/work token={secret_tok}\n",
                encoding="utf-8",
            )
            cli = _write_gui_feedback_mock_cli(
                env,
                log_tail_lines=[
                    f"2026-12-06T12:00:00Z ERROR user=tier1_secret_user home={env.home_dir}/work token={secret_tok}"
                ],
            )
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "activity"],
                extra_env={"RPMX_CLI_BIN": str(cli), "USER": "tier1_secret_user"},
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
                self.assertFalse(mcp.get_property(tv[0]["ref"], "editable"))
                self.assertTrue(mcp.get_property(tv[0]["ref"], "monospace"))
                txt_info = mcp.call("inspect_text", {"target": tv[0]["ref"], "limit": 16384})
                preview_text = str(txt_info.get("text") or "")
                self.assertIn("YAPA Diagnostics Report", preview_text)
                self.assertIn("Redacted Config", preview_text)
                self.assertNotIn(secret_tok, preview_text)
                self.assertNotIn("tier1_secret_user", preview_text)
                self.assertNotIn(str(env.home_dir), preview_text)

    @skip_if_pending_impl("M1", "Feedback dialog Copy Redacted Bundle action pending M1")
    def test_r2_gui_feedback_dialog_copy_redacted_bundle_updates_inline_status(self) -> None:
        """Verify activating Copy Redacted Bundle displays an inline confirmation label."""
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
                mcp.interact(
                    {
                        "target": {
                            "type_name": "GtkButton",
                            "text": "Copy Redacted Bundle",
                            "state": {"visible": True},
                        },
                        "operation": "activate",
                    }
                )
                mcp.settle(0.25)
                labels = mcp.query(
                    {"type_name": "GtkLabel", "state": {"visible": True, "mapped": True}}
                ).get("matches", [])
                joined = "\n".join(str(m.get("text") or "") for m in labels).lower()
                self.assertTrue(
                    "copied" in joined or "clipboard" in joined,
                    f"Expected inline copy confirmation status label, got labels: {joined!r}",
                )

    @skip_if_pending_impl("M1", "Feedback dialog Save Redacted Bundle… button layout pending M1")
    def test_r2_gui_feedback_dialog_save_button_present_sensitive_and_aligned(self) -> None:
        """Verify the Save Redacted Bundle button is sensitive and free of layout defects."""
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
                btns = _find_dialog_buttons(mcp)
                self.assertIn("Save Redacted Bundle…", btns)
                save_ref = btns["Save Redacted Bundle…"]["ref"]
                self.assertTrue(mcp.get_property(save_ref, "sensitive"))
                layout = mcp.inspect_layout(save_ref)
                self.assertGreater(layout.get("allocation", {}).get("width", 0), 40)
                audit = mcp.audit_layout(checks=["outside_parent", "overlapping_siblings"])
                self.assertEqual(filter_real_layout_findings(audit), [], audit)

    @skip_if_pending_impl("M1", "Feedback dialog Attach Redacted System Info and Logs switch pending M1")
    def test_r2_gui_feedback_dialog_attach_switch_active_for_bug_report(self) -> None:
        """Verify the attach-diagnostics switch is active and sensitive for bug reports."""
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
                rows = mcp.query(
                    {
                        "type_name": "AdwSwitchRow",
                        "text_contains": "Attach Redacted System Info",
                        "state": {"visible": True},
                    }
                ).get("matches", [])
                if rows:
                    self.assertTrue(mcp.get_property(rows[0]["ref"], "sensitive"))
                    self.assertTrue(mcp.get_property(rows[0]["ref"], "active"))
                else:
                    switches = mcp.query(
                        {"type_name": "GtkSwitch", "state": {"visible": True}}
                    ).get("matches", [])
                    self.assertTrue(switches, "Expected Attach Redacted System Info and Logs switch")
                    self.assertTrue(mcp.get_property(switches[-1]["ref"], "sensitive"))
                    self.assertTrue(mcp.get_property(switches[-1]["ref"], "active"))


class TestTier1R3LicensesAndPackaging(unittest.TestCase):
    """R3: License compliance, packaging manifests, validators, and `AdwAboutDialog`."""

    def test_r3_license_files_and_workspace_metadata_valid(self) -> None:
        """Verify dual-license texts, Cargo.toml metadata, and deny.toml policy rules."""
        for fname in ("LICENSE-MIT", "LICENSE-APACHE"):
            p = PROJECT_ROOT / fname
            self.assertTrue(p.is_file(), f"Missing {fname}")
            self.assertGreater(p.stat().st_size, 100)
        mit_text = (PROJECT_ROOT / "LICENSE-MIT").read_text(encoding="utf-8")
        self.assertTrue(mit_text.startswith("MIT License\n\nCopyright (c) 2026 aka-0x4C3DD\n\n"))
        cargo = tomllib.loads((PROJECT_ROOT / "Cargo.toml").read_text(encoding="utf-8"))
        self.assertEqual(cargo["workspace"]["package"]["license"], "MIT OR Apache-2.0")

        deny = tomllib.loads((PROJECT_ROOT / "deny.toml").read_text(encoding="utf-8"))
        self.assertEqual(deny["advisories"]["ignore"], [])
        self.assertTrue(
            {"MIT", "Apache-2.0", "Apache-2.0 WITH LLVM-exception", "Unicode-3.0"}.issubset(
                set(deny["licenses"]["allow"])
            )
        )
        self.assertEqual(deny["bans"]["wildcards"], "deny")
        self.assertEqual(deny["sources"]["unknown-registry"], "deny")
        self.assertEqual(deny["sources"]["unknown-git"], "deny")

    def test_r3_polkit_and_desktop_entry_valid(self) -> None:
        """Verify Polkit policy least-privilege defaults and desktop entry validation."""
        polkit_root = ET.parse(  # nosec B314
            PROJECT_ROOT / "packaging" / "policies" / "io.github.aka_0x4C3DD.rpmx.policy"
        ).getroot()
        act = polkit_root.find("./action[@id='io.github.aka_0x4C3DD.rpmx.pkexec']")
        self.assertIsNotNone(act)
        assert act is not None
        self.assertEqual((act.findtext("./defaults/allow_any") or "").strip(), "no")
        self.assertEqual((act.findtext("./defaults/allow_inactive") or "").strip(), "no")
        self.assertEqual((act.findtext("./defaults/allow_active") or "").strip(), "auth_admin_keep")
        self.assertEqual(
            (act.findtext("./annotate[@key='org.freedesktop.policykit.exec.path']") or "").strip(),
            "/usr/bin/rpmx",
        )
        self.assertEqual(
            (act.findtext("./annotate[@key='org.freedesktop.policykit.exec.argv1']") or "").strip(),
            "--elevated-worker",
        )

        desktop_path = PROJECT_ROOT / "packaging" / "desktop" / "io.github.aka_0x4C3DD.rpmx.desktop"
        self.assertTrue(desktop_path.is_file())
        dfv = shutil.which("desktop-file-validate")
        if dfv:
            import subprocess

            proc = subprocess.run([dfv, str(desktop_path)], capture_output=True, text=True, timeout=15)
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)

    @skip_if_pending_impl("M2", "metainfo.xml 2026-12-06 release date pending M2")
    def test_r3_metainfo_appstream_and_release_date_valid(self) -> None:
        """Verify AppStream metainfo ID, licenses, launchable, and current release entry."""
        meta_path = PROJECT_ROOT / "packaging" / "desktop" / "io.github.aka_0x4C3DD.rpmx.metainfo.xml"
        root = ET.parse(meta_path).getroot()  # nosec B314
        self.assertEqual((root.findtext("./id") or "").strip(), "io.github.aka_0x4C3DD.rpmx")
        self.assertEqual((root.findtext("./metadata_license") or "").strip(), "MIT")
        self.assertEqual((root.findtext("./project_license") or "").strip(), "MIT OR Apache-2.0")
        self.assertEqual(
            (root.findtext("./launchable[@type='desktop-id']") or "").strip(),
            "io.github.aka_0x4C3DD.rpmx.desktop",
        )
        cargo_version = tomllib.loads((PROJECT_ROOT / "Cargo.toml").read_text(encoding="utf-8"))[
            "workspace"
        ]["package"]["version"]
        self.assertTrue(
            any(
                r.attrib.get("version") == cargo_version
                and (r.attrib.get("date") or "") >= "2026-12-06"
                for r in root.findall("./releases/release")
            )
        )
        appstreamcli = shutil.which("appstreamcli")
        if appstreamcli:
            import subprocess

            proc = subprocess.run(
                [appstreamcli, "validate", "--no-net", str(meta_path)],
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)

    @skip_if_pending_impl("M2", "rpmx.spec Source0/date & Flatpak LICENSE install pending M2")
    def test_r3_rpm_spec_flatpak_and_release_workflow_valid(self) -> None:
        """Verify RPM spec, Flatpak manifest, and release workflow metadata parity."""
        violations = validate_release_and_license_metadata(PROJECT_ROOT, run_external_validators=True)
        self.assertEqual(violations, [], f"Release/license metadata violations: {violations!r}")

    @skip_if_pending_impl("M1", "AdwAboutDialog dual license MIT OR Apache-2.0 pending M1")
    def test_r3_gui_about_dialog_displays_dual_license_mit_or_apache(self) -> None:
        """Verify the GTK AdwAboutDialog renders the MIT OR Apache-2.0 license string."""
        if not GtkMcpSession.is_available():
            self.skipTest("gtk-mcp / display unavailable")
        with IsolatedEnv() as env:
            cli = _write_gui_feedback_mock_cli(env)
            with GtkMcpSession(
                env,
                ["--offline", "--tab", "dashboard"],
                extra_env={"RPMX_CLI_BIN": str(cli)},
                isolate_gsettings=True,
            ) as mcp:
                # Try win./app. about action first; fall back to menu button popup.
                opened = False
                for scope in ("window", "app"):
                    for act in _list_scope_actions(mcp, scope):
                        aname = str(act.get("name") or "")
                        if (aname == "about" or aname.endswith(".about")) and _try_activate_about(
                            mcp, aname, scope
                        ):
                            opened = True
                            break
                    if opened:
                        break
                if not opened:
                    menus = mcp.query(
                        {"type_name": "GtkMenuButton", "state": {"visible": True}}
                    ).get("matches", [])
                    if menus:
                        mcp.interact({"target": menus[-1]["ref"], "operation": "popup"})
                        mcp.settle(0.2)
                        about_btn = mcp.query(
                            {"text_contains": "About", "state": {"visible": True}}
                        ).get("matches", [])
                        if about_btn:
                            mcp.interact({"target": about_btn[0]["ref"], "operation": "activate"})

                wf = mcp.wait_for(
                    {
                        "target": {"type_name": "AdwAboutDialog"},
                        "condition": "exists",
                        "timeout_ms": 6000,
                    }
                )
                self.assertTrue(wf.get("satisfied", True), f"AdwAboutDialog did not open: {wf!r}")
                props = mcp.get_property(
                    {"type_name": "AdwAboutDialog"},
                    ["application-name", "license", "license-type"],
                )
                lic_str = str(props.get("license") or "")
                labels = mcp.query(
                    {
                        "type_name": "GtkLabel",
                        "ancestor": {"type_name": "AdwAboutDialog"},
                        "state": {"visible": True},
                    }
                ).get("matches", [])
                all_text = lic_str + "\n" + "\n".join(str(m.get("text") or "") for m in labels)
                self.assertIn("MIT OR Apache-2.0", all_text)

    @staticmethod
    def _manifest_flatpak_runtime_info() -> tuple[str, str, str]:
        """Parse runtime, runtime-version, and sdk from the Flatpak manifest."""
        fp_text = (
            PROJECT_ROOT / "packaging" / "flatpak" / "io.github.aka_0x4C3DD.rpmx.yml"
        ).read_text(encoding="utf-8")
        rt_m = re.search(r"(?m)^runtime:\s*['\"]?([A-Za-z0-9._-]+)['\"]?\s*$", fp_text)
        ver_m = re.search(r"(?m)^runtime-version:\s*['\"]?([0-9][0-9.]*)['\"]?\s*$", fp_text)
        sdk_m = re.search(r"(?m)^sdk:\s*['\"]?([A-Za-z0-9._-]+)['\"]?\s*$", fp_text)
        if not (rt_m and ver_m and sdk_m):
            raise AssertionError("Flatpak manifest missing runtime, runtime-version, or sdk")
        return rt_m.group(1), ver_m.group(1), sdk_m.group(1)

    @classmethod
    def _flatpak_runtime_available(cls) -> bool:
        """Return True when Flatpak tooling and the manifest runtime are installed."""
        if not (shutil.which("flatpak") and shutil.which("ostree") and shutil.which("dbus-run-session")):
            return False
        runtime, runtime_version, _ = cls._manifest_flatpak_runtime_info()
        proc = subprocess.run(
            ["flatpak", "list", "--runtime", "--columns=application,branch"],
            capture_output=True,
            text=True,
            timeout=15,
        )
        return proc.returncode == 0 and any(
            ln.strip().startswith(runtime) and runtime_version in ln.split()
            for ln in proc.stdout.splitlines()
        )

    @staticmethod
    def _unmounted_doc_portal_env(fake_xdg: Path, tmp_root: Path) -> dict[str, str]:
        """Build an isolated environment simulating an unmounted XDG document portal."""
        fake_xdg.mkdir(parents=True, exist_ok=True)
        os.chmod(fake_xdg, 0o700)
        (fake_xdg / "doc").mkdir(exist_ok=True)
        os.chmod(fake_xdg / "doc", 0o700)
        tmp_root.mkdir(parents=True, exist_ok=True)

        old_xdg = os.environ.get("XDG_RUNTIME_DIR", f"/run/user/{os.getuid()}")
        wl_name = os.environ.get("WAYLAND_DISPLAY", "wayland-0")
        outer_wl = Path(wl_name) if wl_name.startswith("/") else Path(old_xdg) / wl_name
        if outer_wl.is_socket():
            (fake_xdg / outer_wl.name).symlink_to(outer_wl)

        env = os.environ.copy()
        env.pop("RPMX_FLATPAK_ISOLATED_SESSION", None)
        env.pop("RPMX_REAL_FLATPAK_SYSTEMD_TEST", None)
        env.pop("FLATPAK_USER_DIR", None)
        env["XDG_RUNTIME_DIR"] = str(fake_xdg)
        env["DBUS_SESSION_BUS_ADDRESS"] = "unix:path=/nonexistent/rpmx-stale-session-bus"
        env["TMPDIR"] = str(tmp_root)
        return env

    def test_r3_flatpak_integration_isolates_unmounted_doc_portal_session(self) -> None:
        """Verify flatpak-integration.sh isolates unmounted doc portals and cleans TMPDIR."""
        if not self._flatpak_runtime_available():
            self.skipTest("flatpak / ostree / dbus-run-session / org.gnome.Platform//49 unavailable")
        rpmx_bin = resolve_rpmx_bin()
        gui_bin = resolve_rpmx_gui_bin()
        self.assertTrue(rpmx_bin.is_file() and os.access(rpmx_bin, os.X_OK), f"Missing {rpmx_bin}")
        self.assertTrue(gui_bin.is_file() and os.access(gui_bin, os.X_OK), f"Missing {gui_bin}")

        with tempfile.TemporaryDirectory(prefix="fp-tdd-") as td:
            root = Path(td)
            stage = root / "stage"
            stage.mkdir()
            shutil.copy2(rpmx_bin, stage / "rpmx")
            shutil.copy2(gui_bin, stage / "rpmx-gui")
            os.chmod(stage / "rpmx", 0o755)  # nosec B103
            os.chmod(stage / "rpmx-gui", 0o755)  # nosec B103
            for name in ("app", "repo"):
                (stage / name).mkdir()
                (stage / name / "keep").write_text("existing", encoding="utf-8")

            tmp_root = root / "tmp"
            env = self._unmounted_doc_portal_env(root / "xdg", tmp_root)
            proc = subprocess.run(
                ["sh", str(PROJECT_ROOT / "scripts" / "integration" / "flatpak-integration.sh"), str(stage)],
                cwd=PROJECT_ROOT,
                env=env,
                capture_output=True,
                text=True,
                timeout=180,
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertIn("FLATPAK_INTEGRATION_OK", proc.stdout)
            for name in ("app", "repo"):
                self.assertEqual((stage / name / "keep").read_text(encoding="utf-8"), "existing")
            self.assertEqual(list(tmp_root.iterdir()), [], "Expected isolated TMPDIR artifacts cleaned up")

    def test_r3_flatpak_integration_bundle_mode_and_release_workflow_gate(self) -> None:
        """Verify release.yml gates Flatpak bundles with flatpak-integration.sh --bundle."""
        rel_text = (PROJECT_ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
        fp_job = re.search(r"(?ms)^  build-flatpak:\s*(.*?)(?=^  [A-Za-z0-9_-]+:|\Z)", rel_text)
        self.assertIsNotNone(fp_job, "release.yml missing build-flatpak job")
        assert fp_job is not None
        fp_body = fp_job.group(1)
        for pkg in ("dbus-x11", "xdg-desktop-portal", "fuse3", "xvfb"):
            self.assertIn(pkg, fp_body, f"release.yml build-flatpak missing apt package {pkg!r}")
        self.assertRegex(
            fp_body,
            r"sh\s+scripts/integration/flatpak-integration\.sh\s+--bundle\b",
            "release.yml build-flatpak missing post-bundle live smoke gate",
        )

        if not self._flatpak_runtime_available():
            return
        rpmx_bin = resolve_rpmx_bin()
        gui_bin = resolve_rpmx_gui_bin()
        self.assertTrue(rpmx_bin.is_file() and os.access(rpmx_bin, os.X_OK), f"Missing {rpmx_bin}")
        self.assertTrue(gui_bin.is_file() and os.access(gui_bin, os.X_OK), f"Missing {gui_bin}")

        with tempfile.TemporaryDirectory(prefix="fp-bndl-") as td:
            root = Path(td)
            app_dir = root / "app"
            repo_dir = root / "repo"
            bundle_path = root / "yapa-gui-test.flatpak"
            for sub in (
                "files/bin",
                "files/share/applications",
                "files/share/metainfo",
                "files/share/icons/hicolor/scalable/apps",
                "files/share/licenses/io.github.aka_0x4C3DD.rpmx",
            ):
                (app_dir / sub).mkdir(parents=True, exist_ok=True)
            repo_dir.mkdir()

            shutil.copy2(gui_bin, app_dir / "files/bin/rpmx-gui")
            os.chmod(app_dir / "files/bin/rpmx-gui", 0o755)  # nosec B103
            wrapper = app_dir / "files/bin/rpmx-via-host"
            wrapper.write_text('#!/bin/sh\nexec flatpak-spawn --host rpmx "$@"\n', encoding="utf-8")
            os.chmod(wrapper, 0o755)  # nosec B103
            shutil.copy2(
                PROJECT_ROOT / "packaging/desktop/io.github.aka_0x4C3DD.rpmx.desktop",
                app_dir / "files/share/applications/",
            )
            shutil.copy2(
                PROJECT_ROOT / "packaging/desktop/io.github.aka_0x4C3DD.rpmx.metainfo.xml",
                app_dir / "files/share/metainfo/",
            )
            shutil.copy2(
                PROJECT_ROOT / "assets/app/icon.svg",
                app_dir / "files/share/icons/hicolor/scalable/apps/io.github.aka_0x4C3DD.rpmx.svg",
            )
            for lic in ("LICENSE-MIT", "LICENSE-APACHE"):
                shutil.copy2(PROJECT_ROOT / lic, app_dir / "files/share/licenses/io.github.aka_0x4C3DD.rpmx/")
            runtime, runtime_version, sdk = self._manifest_flatpak_runtime_info()
            (app_dir / "metadata").write_text(
                "[Application]\n"
                "name=io.github.aka_0x4C3DD.rpmx\n"
                f"runtime={runtime}/x86_64/{runtime_version}\n"
                f"sdk={sdk}/x86_64/{runtime_version}\n"
                "command=rpmx-gui\n",
                encoding="utf-8",
            )
            subprocess.run(["ostree", f"--repo={repo_dir}", "init", "--mode=archive-z2"], check=True, timeout=30)
            subprocess.run(
                [
                    "flatpak",
                    "build-finish",
                    str(app_dir),
                    "--socket=wayland",
                    "--socket=fallback-x11",
                    "--device=dri",
                    "--share=ipc",
                    "--share=network",
                    "--talk-name=org.freedesktop.Flatpak",
                    "--command=rpmx-gui",
                ],
                check=True,
                capture_output=True,
                timeout=30,
            )
            subprocess.run(
                ["flatpak", "build-export", str(repo_dir), str(app_dir)],
                check=True,
                capture_output=True,
                timeout=60,
            )
            subprocess.run(
                ["flatpak", "build-bundle", str(repo_dir), str(bundle_path), "io.github.aka_0x4C3DD.rpmx"],
                check=True,
                capture_output=True,
                timeout=60,
            )

            tmp_root = root / "tmp"
            env = self._unmounted_doc_portal_env(root / "xdg", tmp_root)
            proc = subprocess.run(
                [
                    "sh",
                    str(PROJECT_ROOT / "scripts" / "integration" / "flatpak-integration.sh"),
                    "--bundle",
                    str(bundle_path),
                    str(rpmx_bin),
                ],
                cwd=PROJECT_ROOT,
                env=env,
                capture_output=True,
                text=True,
                timeout=180,
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertIn("FLATPAK_INTEGRATION_OK", proc.stdout)
            self.assertEqual(list(tmp_root.iterdir()), [], "Expected isolated TMPDIR artifacts cleaned up")

    def _validate_workflow_action_pins(self, workflow_texts: dict[str, str]) -> list[str]:
        """Validate that every `uses:` action in every workflow uses a verified 40-char SHA,
        and every `actions/*` or `github/codeql-action/*` uses the Node 24 allowlist.
        """
        allowed_action_shas = {
            "actions/checkout": "3d3c42e5aac5ba805825da76410c181273ba90b1",  # v7.0.1
            "actions/upload-artifact": "cf430e030ddbb5b0abf93d22962f4752f3646cd9",  # v7.0.2
            "actions/download-artifact": "9000827ccba6bdab643e8b6fd33ac0654aef8333",  # v8.0.2
            "actions/cache": "55cc8345863c7cc4c66a329aec7e433d2d1c52a9",  # v6.1.0
            "actions/dependency-review-action": "bbc44d14a204704ccc493733616cd1e93a0321ec",  # v5.0.1
            "actions/attest-build-provenance": "4d101475d8b20a2381f78447822ac1eab6504dd8",  # v4.2.2
        }
        uses_re = re.compile(r"^\s*(?:-\s*)?uses:\s*([^\s#]+)")
        sha_re = re.compile(r"^[0-9a-f]{40}$")
        violations: list[str] = []

        for wf, content in sorted(workflow_texts.items()):
            for lineno, line in enumerate(content.splitlines(), start=1):
                match = uses_re.match(line)
                if not match:
                    continue
                target = match.group(1).strip("'\"")
                if target.startswith("./") or target.startswith("docker://"):
                    continue
                if "@" not in target:
                    violations.append(f"{wf}:{lineno}: action reference missing '@ref': {target}")
                    continue
                action, ref = target.rsplit("@", 1)
                if not sha_re.match(ref):
                    violations.append(
                        f"{wf}:{lineno}: action {action} uses non-40-hex-SHA ref '{ref}'"
                    )
                    continue
                if action.startswith("actions/") or action.startswith("github/codeql-action/"):
                    expected_sha = allowed_action_shas.get(action)
                    if expected_sha is None:
                        violations.append(
                            f"{wf}:{lineno}: unlisted action {action}@{ref} not in Node 24 allowlist"
                        )
                    elif ref != expected_sha:
                        violations.append(
                            f"{wf}:{lineno}: {action} pinned to {ref}, expected Node 24 SHA {expected_sha}"
                        )
        return violations

    def test_r3_workflows_use_node24_actions_and_ci_runs_polkit_verification(self) -> None:
        """Verify workflow inventory, Node 24 SHA pins, Polkit CI, and helper scripts."""
        workflows_dir = PROJECT_ROOT / ".github" / "workflows"
        expected_workflows = {
            "ci.yml",
            "gui-ci.yml",
            "nightly.yml",
            "containers.yml",
            "vm-immutable.yml",
            "release.yml",
            "coverage.yml",
            "dependency-review.yml",
            "upstream-watch.yml",
        }
        texts = {
            p.name: p.read_text(encoding="utf-8")
            for p in sorted(workflows_dir.glob("*.yml"))
        }
        self.assertEqual(
            set(texts.keys()),
            expected_workflows,
            "Workflow files must match expected set (no duplicate custom codeql.yml conflicting with GitHub Default CodeQL Setup)",
        )
        violations = self._validate_workflow_action_pins(texts)
        self.assertEqual(violations, [], "\n".join(violations))

        # Negative assertions: unpinned @v4 tags or unlisted 40-char SHAs must be caught
        bad_tag_violations = self._validate_workflow_action_pins(
            {"ci.yml": "      - uses: actions/checkout@v4\n"}
        )
        self.assertTrue(
            any("non-40-hex-SHA" in v for v in bad_tag_violations),
            f"Expected @v4 tag violation, got {bad_tag_violations}",
        )
        bad_sha_violations = self._validate_workflow_action_pins(
            {
                "gui-ci.yml": (
                    "      - uses: actions/upload-artifact@"
                    "ea165f8d65b6e75b540449e92b4886f43607fa02\n"
                )
            }
        )
        self.assertTrue(
            any("expected Node 24 SHA" in v for v in bad_sha_violations),
            f"Expected outdated upload-artifact SHA violation, got {bad_sha_violations}",
        )
        unlisted_action_violations = self._validate_workflow_action_pins(
            {
                "gui-ci.yml": (
                    "      - uses: actions/setup-node@"
                    "49933ea5288caeca8642d1e84afbd3f7d6820020\n"
                )
            }
        )
        self.assertTrue(
            any("not in Node 24 allowlist" in v for v in unlisted_action_violations),
            f"Expected unlisted actions/* violation, got {unlisted_action_violations}",
        )

        # Required workflows must still reference the core Node 24 actions
        checkout_n24 = "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1"
        upload_n24 = "actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9"
        download_n24 = "actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333"
        cache_n24 = "actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9"
        for wf in expected_workflows:
            self.assertIn(checkout_n24, texts[wf], f"{wf} must use Node 24 actions/checkout SHA")
        for wf in ("release.yml", "vm-immutable.yml"):
            self.assertIn(upload_n24, texts[wf], f"{wf} must use Node 24 actions/upload-artifact SHA")
            self.assertIn(download_n24, texts[wf], f"{wf} must use Node 24 actions/download-artifact SHA")
        self.assertIn(cache_n24, texts["vm-immutable.yml"], "vm-immutable.yml must use Node 24 actions/cache SHA")

        polkit_job = re.search(
            r"(?ms)^  pkexec-polkit-container:\s*(.*?)(?=^  [A-Za-z0-9_-]+:|\Z)",
            texts["ci.yml"],
        )
        self.assertIsNotNone(polkit_job, "ci.yml missing pkexec-polkit-container job")
        assert polkit_job is not None
        polkit_body = polkit_job.group(1)
        self.assertIn("podman", polkit_body)
        self.assertRegex(
            polkit_body,
            r"bash\s+scripts/verification/verify-pkexec-container\.sh\b",
            "ci.yml pkexec-polkit-container must execute verify-pkexec-container.sh",
        )
        self.assertRegex(
            polkit_body,
            r"bash\s+scripts/verification/verify-polkit-interactive-container\.sh\b",
            "ci.yml pkexec-polkit-container must execute verify-polkit-interactive-container.sh",
        )

        # Verification scripts hardening checks (PR #2 & PR #3 review threads)
        script_text = (
            PROJECT_ROOT / "scripts" / "verification" / "verify-polkit-interactive-container.sh"
        ).read_text(encoding="utf-8")
        self.assertIn("AUTH_ADMIN_KEEP", script_text)
        self.assertIn("io.github.aka_0x4C3DD.rpmx.pkexec", script_text)
        self.assertIn("os.WNOHANG", script_text)
        self.assertIn("reap_pid(pid, deadline, timed_out)", script_text)
        self.assertIn("max(deadline,", script_text)
        self.assertLess(
            script_text.index("max(deadline,"),
            script_text.index("signal.SIGTERM"),
            "reap_pid must wait until max(deadline, ...) before sending SIGTERM",
        )
        self.assertIn("signal.SIGTERM", script_text)
        self.assertIn("signal.SIGKILL", script_text)
        self.assertLess(
            script_text.index("signal.SIGTERM"),
            script_text.index("signal.SIGKILL"),
            "reap_pid must escalate from SIGTERM to SIGKILL",
        )
        polkit_py_match = re.search(
            r'(?sm)DEMOTOOL_SHA="\$DEMOTOOL_SHA"\s+python3\s+-\s+<<"PY"\n(.*?)\n[ \t]*PY[ \t]*$',
            script_text,
        )
        self.assertIsNotNone(
            polkit_py_match,
            "verify-polkit-interactive-container.sh missing embedded Python PTY heredoc",
        )
        assert polkit_py_match is not None
        polkit_py = polkit_py_match.group(1)
        self.assertNotIn(
            "'",
            polkit_py,
            "Embedded Python heredoc inside single-quoted bash -c must contain zero single quotes",
        )
        pty_funcs_match = re.search(
            r"(?s)(def reap_pid\(.*?return rc, decoded, acted)",
            polkit_py,
        )
        self.assertIsNotNone(
            pty_funcs_match,
            "verify-polkit-interactive-container.sh missing reap_pid/run_pty definitions",
        )
        assert pty_funcs_match is not None
        pty_harness = (
            "import os, pty, select, signal, sys, time\n"
            + pty_funcs_match.group(1)
            + "\n"
            + "rc, out, _ = run_pty(\n"
            + "    [sys.executable, '-c', \"import os, time\\nif os.fork() == 0:\\n    time.sleep(0.6)\\n    os._exit(0)\\nprint('pty-child-ok', flush=True)\\n\"],\n"
            + "    timeout_sec=0.3,\n"
            + ")\n"
            + "assert rc == 0 and 'pty-child-ok' in out, (rc, out)\n"
            + "try:\n"
            + "    run_pty([sys.executable, '-c', 'import time; time.sleep(5)'], timeout_sec=0.3)\n"
            + "except TimeoutError:\n"
            + "    pass\n"
            + "else:\n"
            + "    raise AssertionError('expected TimeoutError for hung PTY child')\n"
        )
        pty_proc = subprocess.run(
            [sys.executable, "-c", pty_harness],
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(
            pty_proc.returncode,
            0,
            f"run_pty behavioral check failed: stdout={pty_proc.stdout!r} stderr={pty_proc.stderr!r}",
        )

        swap_script = (PROJECT_ROOT / "scripts" / "verification" / "verify-rpm-upgrade-swap.sh").read_text(
            encoding="utf-8"
        )
        self.assertNotRegex(
            swap_script,
            r"(?m)^\s*!\s*rpm\s+-q\b",
            "Use explicit if rpm -q failure",
        )
        self.assertNotRegex(
            swap_script,
            r"if\s+rpm\s+-q\s+yapa-[^\n]*2>&1",
            "Use >/dev/null 2>/dev/null instead of 2>&1 on if rpm -q yapa-*",
        )
        self.assertRegex(
            swap_script,
            r"if\s+rpm\s+-q\s+yapa-cli\s+>/dev/null\s+2>/dev/null\s*;",
            "Expected >/dev/null 2>/dev/null on if rpm -q yapa-cli",
        )
        self.assertRegex(
            swap_script,
            r"if\s+rpm\s+-q\s+yapa-gui\s+>/dev/null\s+2>/dev/null\s*;",
            "Expected >/dev/null 2>/dev/null on if rpm -q yapa-gui",
        )

        fp_script = (PROJECT_ROOT / "scripts" / "integration" / "flatpak-integration.sh").read_text(
            encoding="utf-8"
        )
        self.assertNotIn('grep -Fq "$USER"', fp_script)
        py_match = re.search(r"(?s)python3\s+-\s+<<'PY'\n(.*?)\nPY(?:\n|\Z)", fp_script)
        self.assertIsNotNone(
            py_match,
            "flatpak-integration.sh missing embedded Python diagnostics leak-checker heredoc",
        )
        assert py_match is not None
        py_code = py_match.group(1)

        def make_diag_ndjson(
            *,
            distro: str = "Fedora Linux 41",
            log_dir: str = "~/.local/state/rpmx/logs",
            redacted_config: str = '[ui]\ntheme = "system"\n',
            recent_logs: list[str] | None = None,
            issue_url: str = (
                "https://github.com/aka-0x4C3DD/rpmx/issues/new"
                "?template=bug_report.yml&labels=bug&rpmx_version=0.1.5"
                "&distro=Fedora"
                "&diagnostics=backend%3Ddnf5%0Asources%3Dnative%0Aapplication%20ready%0A"
            ),
        ) -> str:
            """Build a synthetic diagnostics NDJSON line for leak-checker tests."""
            entry = {
                "type": "item",
                "kind": "diagnostics",
                "data": {
                    "report": {
                        "distro": distro,
                        "log_dir": log_dir,
                        "redacted_config": redacted_config,
                        "recent_logs": (
                            ["application ready"] if recent_logs is None else recent_logs
                        ),
                    },
                    "issue_url": issue_url,
                },
            }
            return json.dumps(entry) + "\n"

        clean_payload = make_diag_ndjson()
        leak_log_dir_payload = make_diag_ndjson(log_dir="/srv/alice/rpmx")
        leak_issue_diag_payload = make_diag_ndjson(
            issue_url=(
                "https://github.com/aka-0x4C3DD/rpmx/issues/new"
                "?template=bug_report.yml&labels=bug&rpmx_version=0.1.5"
                "&distro=Fedora"
                "&diagnostics=backend%3Ddnf5%0Asources%3Dnative%0Auser%20alice%20failed%0A"
            )
        )
        leak_cases = [
            ("clean_app_tmp_home", clean_payload, "app", "/" + "tmp/rpmx-fp-home", 0),
            ("clean_root_home", clean_payload, "root", "/root", 0),
            ("leak_log_dir_alice", leak_log_dir_payload, "alice", "/home/other", 1),
            ("leak_issue_diag_alice", leak_issue_diag_payload, "alice", "/home/other", 1),
            ("clean_home_prefix_no_false_positive", leak_log_dir_payload, "otheruser", "/srv/al", 0),
            ("leak_home_boundary_hit", leak_log_dir_payload, "otheruser", "/srv/alice", 1),
        ]
        for case_name, payload, check_user, check_home, expected_rc in leak_cases:
            proc = subprocess.run(
                [sys.executable, "-c", py_code],
                env={
                    **os.environ,
                    "ISSUE_JSON": payload,
                    "CHECK_USER": check_user,
                    "CHECK_HOME": check_home,
                },
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(
                proc.returncode,
                expected_rc,
                f"flatpak leak checker case {case_name!r} returned {proc.returncode}, "
                f"expected {expected_rc}: stdout={proc.stdout!r} stderr={proc.stderr!r}",
            )

    @staticmethod
    def _run_drift_script(
        drift_script: Path,
        *args: str,
        env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        """Run check-upstream-drift.sh using an absolute bash executable path."""
        bash_bin = shutil.which("bash") or "/usr/bin/bash"
        # Fixed test script path and allowlisted CLI flags; never user-controlled input.
        # nosemgrep: python.lang.security.audit.dangerous-subprocess-use-audit.dangerous-subprocess-use-audit
        return subprocess.run(  # nosec B603
            [bash_bin, str(drift_script), *args],
            cwd=PROJECT_ROOT,
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )

    @staticmethod
    def _write_fake_flatpak_cli(fake_bin: Path, runtime: str, runtime_version: str) -> None:
        """Write a fake flatpak CLI supporting eol, transient_err, and ok modes."""
        fake_flatpak = fake_bin / "flatpak"
        fake_flatpak.write_text(
            f"""#!/bin/sh
cmd=""
for arg in "$@"; do
  case "$arg" in
    remote-add|remote-info|remote-ls) cmd="$arg"; break ;;
  esac
done
case "$cmd" in
  remote-add) exit 0 ;;
  remote-info)
    if [ "${{FAKE_FLATPAK_MODE:-}}" = "eol" ]; then
      echo "            ID: {runtime}"
      echo "        Branch: 49"
      echo "   End-of-life: The GNOME 49 runtime is no longer supported as of October 18, 2026"
    elif [ "${{FAKE_FLATPAK_MODE:-}}" = "transient_err" ]; then
      echo "error: Server returned status 503: Service Unavailable" >&2
      exit 1
    else
      echo "            ID: {runtime}"
      echo "        Branch: {runtime_version}"
    fi
    exit 0
    ;;
  remote-ls)
    printf '%s\\t{runtime_version}\\n' "{runtime}"
    printf '%s\\t99\\n' "{runtime}"
    exit 0
    ;;
  *) exit 2 ;;
esac
""",
            encoding="utf-8",
        )
        fake_flatpak.chmod(0o755)

    def _assert_yaml_integration_configs(self, codacy_text: str, dep_text: str, cc_text: str, al_text: str) -> None:
        """Validate GitHub integration YAML configs structurally with PyYAML."""
        import yaml  # type: ignore[import-not-found]

        dep_data = yaml.safe_load(dep_text)
        ecosystems = {
            item.get("package-ecosystem"): item
            for item in (dep_data or {}).get("updates", [])
            if isinstance(item, dict)
        }
        for eco in ("cargo", "github-actions"):
            self.assertIn(eco, ecosystems)
            self.assertEqual((ecosystems[eco].get("schedule") or {}).get("interval"), "weekly")

        cc_data = yaml.safe_load(cc_text)
        self.assertIn("coverage", cc_data)
        self.assertIn("component_management", cc_data)
        self.assertIn("exclude_paths", yaml.safe_load(codacy_text))
        labels = (yaml.safe_load(al_text).get("self-hosted-runner") or {}).get("labels") or []
        self.assertIn("rpmx-native", labels)

    def _assert_anchored_integration_configs(self, codacy_text: str, dep_text: str, cc_text: str, al_text: str) -> None:
        """Validate GitHub integration YAML structure via anchored regex when PyYAML is absent."""
        self.assertRegex(codacy_text, r"(?m)^exclude_paths:\s*$")
        self.assertRegex(cc_text, r"(?m)^coverage:\s*$")
        self.assertRegex(cc_text, r"(?m)^component_management:\s*$")
        for eco in ("cargo", "github-actions"):
            block_pat = rf'(?ms)^\s*-\s*package-ecosystem:\s*"{eco}"\s*\n.*?(?=^\s*-\s*package-ecosystem:|\Z)'
            match = re.search(block_pat, dep_text)
            self.assertIsNotNone(match, f"dependabot.yml missing {eco} block")
            assert match is not None
            self.assertRegex(match.group(0), r'(?m)^\s+interval:\s*"weekly"\s*$')
        self.assertRegex(al_text, r'(?m)^\s*-\s*["\']?rpmx-native["\']?\s*$')

    def _assert_aikido_yaml(self, data: dict[str, object]) -> None:
        """Validate parsed .aikido YAML exclude paths and AGENTS.md context."""
        exclude = data.get("exclude") if isinstance(data.get("exclude"), dict) else {}
        paths = exclude.get("paths") if isinstance(exclude.get("paths"), list) else []
        self.assertIn("target/", paths)
        self.assertFalse(
            any("*" in str(p) for p in paths),
            ".aikido exclude.paths does not support wildcards",
        )
        autofix = data.get("autofix") if isinstance(data.get("autofix"), dict) else {}
        ctx = autofix.get("fix_context") if isinstance(autofix.get("fix_context"), list) else []
        self.assertTrue(any(isinstance(e, dict) and e.get("path") == "AGENTS.md" for e in ctx))

    def _assert_aikido_regex_fallback(self, aikido_text: str) -> None:
        """Validate .aikido structure via anchored regex when PyYAML is unavailable."""
        self.assertRegex(aikido_text, r"(?m)^exclude:\s*$")
        self.assertRegex(aikido_text, r"(?m)^\s*-\s*target/\s*$")
        self.assertRegex(aikido_text, r"(?m)^\s*-\s*path:\s*AGENTS\.md\s*$")
        paths_block = re.search(r"(?ms)^exclude:\s*\n\s*paths:\s*\n((?:\s*-\s*.*\n?)+)", aikido_text)
        self.assertIsNotNone(paths_block, ".aikido missing exclude.paths block")
        assert paths_block is not None
        self.assertNotIn("*", paths_block.group(1), ".aikido exclude.paths does not support wildcards")

    def _assert_aikido_config(self, aikido_text: str) -> None:
        """Validate .aikido YAML structure and non-wildcard exclude.paths."""
        try:
            import yaml  # type: ignore[import-not-found]
        except ImportError:
            self._assert_aikido_regex_fallback(aikido_text)
            return
        self._assert_aikido_yaml(yaml.safe_load(aikido_text) or {})

    def _assert_github_integration_configs(self) -> None:
        """Verify required GitHub integration YAML configs exist and pass structural checks."""
        required_configs = (
            ".aikido",
            ".github/dependabot.yml",
            "codecov.yml",
            ".codacy.yml",
            ".github/actionlint.yaml",
            ".github/copilot-instructions.md",
        )
        for rel in required_configs:
            self.assertTrue((PROJECT_ROOT / rel).is_file(), f"Missing {rel}")

        self._assert_aikido_config((PROJECT_ROOT / ".aikido").read_text(encoding="utf-8"))
        codacy_text = (PROJECT_ROOT / ".codacy.yml").read_text(encoding="utf-8")
        self.assertTrue(codacy_text.startswith("---\n"), ".codacy.yml must begin with '---'")
        dep_text = (PROJECT_ROOT / ".github" / "dependabot.yml").read_text(encoding="utf-8")
        cc_text = (PROJECT_ROOT / "codecov.yml").read_text(encoding="utf-8")
        al_text = (PROJECT_ROOT / ".github" / "actionlint.yaml").read_text(encoding="utf-8")
        try:
            self._assert_yaml_integration_configs(codacy_text, dep_text, cc_text, al_text)
        except ImportError:
            self._assert_anchored_integration_configs(codacy_text, dep_text, cc_text, al_text)

    def test_r3_github_integrations_dependabot_coverage_codacy_and_drift_watch(self) -> None:
        """Verify GitHub integration configs, workflows, and offline drift parity."""
        runtime, runtime_version, _ = self._manifest_flatpak_runtime_info()
        self._assert_github_integration_configs()

        workflows_dir = PROJECT_ROOT / ".github" / "workflows"
        for wf in ("ci.yml", "gui-ci.yml", "coverage.yml", "upstream-watch.yml"):
            content = (workflows_dir / wf).read_text(encoding="utf-8")
            self.assertRegex(content, r"(?m)^\s+schedule:\s*$", f"{wf} missing weekly schedule trigger")

        cov_text = (workflows_dir / "coverage.yml").read_text(encoding="utf-8")
        self.assertIn("use_oidc: true", cov_text)
        self.assertIn("id-token: write", cov_text)
        self.assertIn("codecov/codecov-action@303a32d7a59b442fa8d48b6a1cc6825c09c847a5", cov_text)

        dep_rev_text = (workflows_dir / "dependency-review.yml").read_text(encoding="utf-8")
        self.assertIn(
            "actions/dependency-review-action@bbc44d14a204704ccc493733616cd1e93a0321ec",
            dep_rev_text,
        )

        ci_text = (workflows_dir / "ci.yml").read_text(encoding="utf-8")
        self.assertRegex(ci_text, r"bash\s+scripts/ci/check-upstream-drift\.sh\s+--offline\b")

        readme_text = (PROJECT_ROOT / "README.md").read_text(encoding="utf-8")
        self.assertIn(f"{runtime}//{runtime_version}", readme_text)
        self.assertNotIn(f"{runtime}//49", readme_text)

        drift_script = PROJECT_ROOT / "scripts" / "ci" / "check-upstream-drift.sh"
        self.assertTrue(drift_script.is_file(), "Missing scripts/ci/check-upstream-drift.sh")
        off_proc = self._run_drift_script(drift_script, "--offline")
        self.assertEqual(off_proc.returncode, 0, off_proc.stdout + off_proc.stderr)
        self.assertIn("UPSTREAM_DRIFT_OK", off_proc.stdout)

    def test_r3_upstream_drift_script_online_eol_newer_and_transient_error(self) -> None:
        """Verify online drift detection handles EOL, newer branches, and HTTP 503 errors."""
        runtime, runtime_version, _ = self._manifest_flatpak_runtime_info()
        drift_script = PROJECT_ROOT / "scripts" / "ci" / "check-upstream-drift.sh"

        with tempfile.TemporaryDirectory(prefix="drift-tdd-") as td:
            root = Path(td)
            fake_bin = root / "bin"
            fake_bin.mkdir()
            self._write_fake_flatpak_cli(fake_bin, runtime, runtime_version)
            env_base = {**os.environ, "PATH": f"{fake_bin}:{os.environ.get('PATH', '')}"}

            eol_proc = self._run_drift_script(drift_script, "--online", env={**env_base, "FAKE_FLATPAK_MODE": "eol"})
            self.assertNotEqual(eol_proc.returncode, 0, eol_proc.stdout + eol_proc.stderr)
            self.assertIn("EOL", eol_proc.stderr)

            newer_proc = self._run_drift_script(drift_script, "--online", env={**env_base, "FAKE_FLATPAK_MODE": "ok"})
            self.assertEqual(newer_proc.returncode, 0, newer_proc.stdout + newer_proc.stderr)
            self.assertIn("DRIFT_ADVISORY", newer_proc.stdout)

            fail_newer_proc = self._run_drift_script(
                drift_script, "--online", "--fail-on-newer", env={**env_base, "FAKE_FLATPAK_MODE": "ok"}
            )
            self.assertNotEqual(fail_newer_proc.returncode, 0, fail_newer_proc.stdout + fail_newer_proc.stderr)

            err_report_path = root / "transient-err-report.json"
            err_proc = self._run_drift_script(
                drift_script,
                "--online",
                "--report-json",
                str(err_report_path),
                env={**env_base, "FAKE_FLATPAK_MODE": "transient_err"},
            )
            self.assertNotEqual(err_proc.returncode, 0, err_proc.stdout + err_proc.stderr)
            err_report = json.loads(err_report_path.read_text(encoding="utf-8"))
            self.assertIs(err_report["eol_detected"], False, err_report)
            self.assertEqual(err_report["status"], "error", err_report)
            self.assertIn("remote-info failed", "\n".join(err_report["static_errors"]))

    def test_r3_upstream_drift_script_emits_error_report_on_missing_manifest(self) -> None:
        """Verify offline drift check writes a JSON error report when manifest files are missing."""
        drift_script = PROJECT_ROOT / "scripts" / "ci" / "check-upstream-drift.sh"
        with tempfile.TemporaryDirectory(prefix="drift-missing-") as td:
            empty_root = Path(td)
            report_path = empty_root / "error-report.json"
            proc = self._run_drift_script(
                drift_script, "--offline", "--report-json", str(report_path)
            )
            # Run directly with python3 against empty_root to exercise missing manifest handling.
            py_exe = shutil.which("python3") or "/usr/bin/python3"
            script_text = drift_script.read_text(encoding="utf-8")
            py_body = script_text.split("<<'PY'\n", 1)[1].rsplit("\nPY", 1)[0]
            missing_proc = subprocess.run(  # nosec B603 # nosemgrep: python.lang.security.audit.dangerous-subprocess-use-audit.dangerous-subprocess-use-audit
                [py_exe, "-", str(empty_root), "--offline", "--report-json", str(report_path)],
                input=py_body,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertNotEqual(missing_proc.returncode, 0)
            self.assertTrue(report_path.is_file(), "expected JSON report on missing manifest")
            report = json.loads(report_path.read_text(encoding="utf-8"))
            self.assertEqual(report["status"], "error", report)
            self.assertTrue(report["static_errors"], report)


if __name__ == "__main__":
    unittest.main()
