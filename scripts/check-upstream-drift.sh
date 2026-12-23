#!/usr/bin/env bash
# Check single-source-of-truth parity for Flatpak runtimes, MSRV, Dependabot,
# GitHub integration configs, and SHA-pinned GitHub Actions, plus live Flathub
# EOL & newer-stable-branch detection under `--online`.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

exec python3 - "$REPO_ROOT" "$@" <<'PY'
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

LEGACY_NODE20_SHAS = (
    "11d5960a326750d5838078e36cf38b85af677262",  # actions/checkout v4
    "ea165f8d65b6e75b540449e92b4886f43607fa02",  # actions/upload-artifact v4.6.2
    "95815c38cf2ff2164869cbab79da8d1f422bc89e",  # actions/download-artifact v4.2.1
    "5a3ec84eff668545956fd18022155c47e93e2684",  # actions/cache v4.2.3
)


def parse_manifest(repo_root: Path) -> tuple[str, str, str]:
    manifest = repo_root / "dist" / "flatpak" / "io.github.aka_0x4C3DD.rpmx.yml"
    if not manifest.is_file():
        raise RuntimeError(f"Missing Flatpak manifest: {manifest}")
    text = manifest.read_text(encoding="utf-8")
    rt_m = re.search(r"(?m)^runtime:\s*['\"]?([A-Za-z0-9._-]+)['\"]?\s*$", text)
    ver_m = re.search(r"(?m)^runtime-version:\s*['\"]?([0-9][0-9.]*)['\"]?\s*$", text)
    sdk_m = re.search(r"(?m)^sdk:\s*['\"]?([A-Za-z0-9._-]+)['\"]?\s*$", text)
    if not (rt_m and ver_m and sdk_m):
        raise RuntimeError("Flatpak manifest missing runtime, runtime-version, or sdk")
    return rt_m.group(1), ver_m.group(1), sdk_m.group(1)


def check_static_parity(repo_root: Path) -> tuple[str, str, str, str, list[str]]:
    errors: list[str] = []
    runtime, runtime_version, sdk = parse_manifest(repo_root)
    if runtime != "org.gnome.Platform":
        errors.append(f"Expected Flatpak runtime org.gnome.Platform, got {runtime!r}")
    if sdk != "org.gnome.Sdk":
        errors.append(f"Expected Flatpak sdk org.gnome.Sdk, got {sdk!r}")
    if not runtime_version.isdigit() or int(runtime_version) < 51:
        errors.append(f"Expected Flatpak runtime-version >= 51, got {runtime_version!r}")

    cargo = tomllib.loads((repo_root / "Cargo.toml").read_text(encoding="utf-8"))
    msrv = str(cargo["workspace"]["package"]["rust-version"])

    dep_path = repo_root / ".github" / "dependabot.yml"
    if not dep_path.is_file():
        errors.append("Missing .github/dependabot.yml")
    else:
        dep_text = dep_path.read_text(encoding="utf-8")
        if 'package-ecosystem: "cargo"' not in dep_text and "package-ecosystem: cargo" not in dep_text:
            errors.append(".github/dependabot.yml missing cargo ecosystem")
        if (
            'package-ecosystem: "github-actions"' not in dep_text
            and "package-ecosystem: github-actions" not in dep_text
        ):
            errors.append(".github/dependabot.yml missing github-actions ecosystem")

    for req_cfg in (".aikido", "codecov.yml", ".codacy.yml"):
        if not (repo_root / req_cfg).is_file():
            errors.append(f"Missing GitHub integration config: {req_cfg}")

    readme_text = (repo_root / "README.md").read_text(encoding="utf-8")
    expected_ref = f"{runtime}//{runtime_version}"
    if expected_ref not in readme_text:
        errors.append(f"README.md missing expected runtime reference {expected_ref!r}")
    found_rt_refs = re.findall(rf"{re.escape(runtime)}//([0-9][0-9.]*)", readme_text)
    stale_refs = [v for v in found_rt_refs if v != runtime_version]
    if stale_refs:
        errors.append(f"README.md contains stale {runtime} runtime version(s): {stale_refs}")
    if not re.search(rf"Rust-{re.escape(msrv)}(?:%2B|\+)", readme_text):
        errors.append(f"README.md Rust badge missing MSRV {msrv}")

    ssot_consumers = (
        repo_root / "scripts" / "flatpak-integration.sh",
        repo_root / ".github" / "workflows" / "gui-ci.yml",
        repo_root / ".github" / "workflows" / "release.yml",
    )
    for consumer in ssot_consumers:
        rel = consumer.relative_to(repo_root)
        text = consumer.read_text(encoding="utf-8")
        if "dist/flatpak/io.github.aka_0x4C3DD.rpmx.yml" not in text:
            errors.append(f"{rel} must read runtime-version from dist/flatpak/io.github.aka_0x4C3DD.rpmx.yml")
        for forbidden in (
            "org.gnome.Platform//49",
            "org.gnome.Platform/x86_64/49",
            "org.freedesktop.Sdk/x86_64/25.08",
        ):
            if forbidden in text:
                errors.append(f"{rel} contains hardcoded legacy runtime reference {forbidden!r}")

    workflows_dir = repo_root / ".github" / "workflows"
    wf_paths = sorted(workflows_dir.glob("*.yml"))
    if not wf_paths:
        errors.append("No workflow files found under .github/workflows")
    for wf_path in wf_paths:
        content = wf_path.read_text(encoding="utf-8")
        for sha in LEGACY_NODE20_SHAS:
            if sha in content:
                errors.append(f"{wf_path.name} references legacy Node 20 action SHA {sha}")
        for uses_ref in re.findall(r"(?m)^\s*-?\s*uses:\s*([^\s#]+)", content):
            if not re.match(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_./-]+@[0-9a-f]{40}$", uses_ref):
                errors.append(f"{wf_path.name} uses unpinned action reference: {uses_ref}")

    ci_text = (workflows_dir / "ci.yml").read_text(encoding="utf-8")
    gui_ci_text = (workflows_dir / "gui-ci.yml").read_text(encoding="utf-8")
    if not re.search(rf'(?m)^\s*RUSTUP_TOOLCHAIN:\s*"{re.escape(msrv)}(?:\.\d+)?"\s*$', ci_text):
        errors.append(f"ci.yml MSRV RUSTUP_TOOLCHAIN does not match Cargo.toml rust-version {msrv}")
    if f'"{msrv}' not in gui_ci_text:
        errors.append(f"gui-ci.yml does not reference MSRV {msrv}")

    return runtime, runtime_version, sdk, msrv, errors


def check_flathub_online(runtime: str, sdk: str, runtime_version: str) -> tuple[str | None, bool, str | None, list[str]]:
    if not shutil.which("flatpak"):
        return None, False, None, ["flatpak CLI is required for --online checks"]

    online_errors: list[str] = []
    eol_detected = False
    eol_reasons: list[str] = []
    latest_stable: str | None = None

    tmp_dir = tempfile.mkdtemp(prefix="fp-drift.")
    try:
        env = os.environ.copy()
        env["FLATPAK_USER_DIR"] = str(Path(tmp_dir) / "flatpak")

        add_proc = subprocess.run(
            [
                "flatpak",
                "--user",
                "remote-add",
                "--if-not-exists",
                "flathub",
                "https://dl.flathub.org/repo/flathub.flatpakrepo",
            ],
            env=env,
            capture_output=True,
            text=True,
            timeout=60,
        )
        if add_proc.returncode != 0:
            online_errors.append(f"flatpak remote-add flathub failed: {add_proc.stderr.strip() or add_proc.stdout.strip()}")
            return None, False, None, online_errors

        for ref_id in (runtime, sdk):
            info_proc = subprocess.run(
                ["flatpak", "--user", "remote-info", "flathub", f"runtime/{ref_id}/x86_64/{runtime_version}"],
                env=env,
                capture_output=True,
                text=True,
                timeout=60,
            )
            combined = "\n".join(part for part in (info_proc.stdout, info_proc.stderr) if part)
            eol_m = re.search(r"(?im)^\s*End-of-life(?:-rebase)?\s*:\s*(.+)$", combined)
            if eol_m:
                eol_detected = True
                eol_reasons.append(f"{ref_id}//{runtime_version}: {eol_m.group(1).strip()}")
            elif info_proc.returncode != 0:
                online_errors.append(
                    f"{ref_id}//{runtime_version} remote-info failed (exit {info_proc.returncode}): "
                    f"{(info_proc.stderr or info_proc.stdout).strip()}"
                )

        ls_proc = subprocess.run(
            ["flatpak", "--user", "remote-ls", "--runtime", "flathub", "--columns=application,branch"],
            env=env,
            capture_output=True,
            text=True,
            timeout=60,
        )
        if ls_proc.returncode != 0:
            online_errors.append(f"flatpak remote-ls flathub failed: {ls_proc.stderr.strip() or ls_proc.stdout.strip()}")
        else:
            branches: list[int] = []
            for line in ls_proc.stdout.splitlines():
                parts = line.split()
                if len(parts) >= 2 and parts[0] == runtime and parts[1].isdigit():
                    branches.append(int(parts[1]))
            if not branches:
                online_errors.append(f"No numeric {runtime} branches found in Flathub remote-ls output")
            else:
                latest_stable = str(max(branches))
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)

    eol_reason = "; ".join(eol_reasons) if eol_reasons else None
    return latest_stable, eol_detected, eol_reason, online_errors


def main() -> int:
    repo_root = Path(sys.argv[1])
    parser = argparse.ArgumentParser(description="Check rpmx upstream runtime & workflow parity")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--offline", action="store_true", help="Run offline SSOT & workflow parity checks (default)")
    mode.add_argument("--online", action="store_true", help="Also query Flathub for EOL and newer runtime branches")
    parser.add_argument("--report-json", help="Optional path to write JSON summary report")
    parser.add_argument("--fail-on-newer", action="store_true", help="Exit non-zero if a newer stable runtime exists")
    args = parser.parse_args(sys.argv[2:])

    runtime, runtime_version, sdk, msrv, errors = check_static_parity(repo_root)
    latest_stable: str | None = None
    eol_detected = False
    eol_reason: str | None = None
    newer_available = False

    if args.online:
        latest_stable, eol_detected, eol_reason, online_errors = check_flathub_online(
            runtime, sdk, runtime_version
        )
        errors.extend(online_errors)
        if latest_stable is not None and runtime_version.isdigit() and int(latest_stable) > int(runtime_version):
            newer_available = True

    status = (
        "eol"
        if eol_detected
        else ("error" if errors else ("newer_available" if newer_available else "ok"))
    )
    report = {
        "runtime": runtime,
        "sdk": sdk,
        "current_version": runtime_version,
        "latest_stable_version": latest_stable,
        "eol_detected": eol_detected,
        "eol_reason": eol_reason,
        "newer_runtime_available": newer_available,
        "msrv": msrv,
        "static_errors": errors,
        "status": status,
    }
    if args.report_json:
        out_path = Path(args.report_json)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    if errors:
        for err in errors:
            print(f"ERROR: {err}", file=sys.stderr)
        return 1
    if eol_detected:
        print(f"ERROR: Flatpak runtime EOL detected: {eol_reason}", file=sys.stderr)
        return 1
    if newer_available:
        print(
            f"DRIFT_ADVISORY: Newer {runtime} branch {latest_stable} available (manifest pins {runtime_version})"
        )
        if args.fail_on_newer:
            return 1
        return 0

    print(f"UPSTREAM_DRIFT_OK ({runtime}//{runtime_version}, {sdk}//{runtime_version}, MSRV {msrv})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
PY
