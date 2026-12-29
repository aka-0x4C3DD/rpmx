#!/usr/bin/env python3
"""Generate deterministic CycloneDX 1.5, SPDX 2.3, and SLSA v1 provenance manifests."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess  # nosec B404 - fixed argv without shell=True for git/cargo metadata
import tomllib
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

TOOL_NAME = "rpmx-generate-sbom"
TOOL_VERSION = "1.0.0"
REPO_URL = "https://github.com/aka-0x4C3DD/rpmx"


@dataclass(frozen=True)
class SbomContext:
    """Normalized metadata shared across CycloneDX, SPDX, and SLSA generators."""

    tag: str
    version: str
    ws_license: str
    epoch: int
    epoch_iso: str
    git_commit: str
    lock_sha256: str
    seed_bytes: bytes


def _run_git(repo_root: Path, git_args: list[str]) -> str:
    """Run a fixed read-only git query and return trimmed stdout or empty string."""
    git_bin = shutil.which("git")
    if not git_bin or not (repo_root / ".git").exists():
        return ""
    proc = subprocess.run(  # nosec B603 # nosemgrep: python.lang.security.audit.dangerous-subprocess-use-audit.dangerous-subprocess-use-audit
        [git_bin, "-C", str(repo_root), *git_args],
        capture_output=True,
        text=True,
        timeout=10,
        check=False,
    )
    return proc.stdout.strip() if proc.returncode == 0 else ""


def _resolve_source_date_epoch(repo_root: Path, explicit: str | None) -> int:
    """Resolve SOURCE_DATE_EPOCH from CLI, environment, or latest git commit."""
    raw = explicit or os.environ.get("SOURCE_DATE_EPOCH", "").strip()
    if raw:
        return int(raw)
    git_epoch = _run_git(repo_root, ["log", "-1", "--format=%ct"])
    return int(git_epoch) if git_epoch.isdigit() else 0


def _resolve_git_commit(repo_root: Path) -> str:
    """Return the current git commit SHA or 'unknown' when git metadata is absent."""
    return _run_git(repo_root, ["rev-parse", "HEAD"]) or os.environ.get("GITHUB_SHA", "unknown")


def _deterministic_uuid(seed_bytes: bytes) -> str:
    """Derive a deterministic UUID string from a SHA-256 digest."""
    digest = hashlib.sha256(seed_bytes).hexdigest()
    return (
        f"{digest[0:8]}-{digest[8:12]}-5{digest[13:16]}-"
        f"8{digest[17:20]}-{digest[20:32]}"
    )


def _sha256_file(path: Path) -> str:
    """Compute lowercase SHA-256 hex digest for a file."""
    hasher = hashlib.sha256()
    with path.open("rb") as handle:
        while chunk := handle.read(65536):
            hasher.update(chunk)
    return hasher.hexdigest()


def _load_workspace_meta(repo_root: Path) -> tuple[str, str, set[str]]:
    """Read workspace version, license, and member crate names from Cargo.toml."""
    cargo = tomllib.loads((repo_root / "Cargo.toml").read_text(encoding="utf-8"))
    pkg = cargo.get("workspace", {}).get("package", {})
    version = str(pkg.get("version", "0.0.0"))
    license_expr = str(pkg.get("license", "MIT OR Apache-2.0"))
    members = {Path(m).name for m in cargo.get("workspace", {}).get("members", [])}
    return version, license_expr, members


def _load_cargo_metadata_licenses(repo_root: Path) -> dict[tuple[str, str], str]:
    """Optionally enrich crate licenses using offline cargo metadata when available."""
    cargo_bin = shutil.which("cargo")
    if not cargo_bin:
        return {}
    proc = subprocess.run(  # nosec B603 # nosemgrep: python.lang.security.audit.dangerous-subprocess-use-audit.dangerous-subprocess-use-audit
        [cargo_bin, "metadata", "--format-version", "1", "--locked", "--offline", "--all-features"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    if proc.returncode != 0:
        return {}
    try:
        meta = json.loads(proc.stdout)
    except json.JSONDecodeError:
        return {}
    return {
        (str(p["name"]), str(p["version"])): str(p["license"])
        for p in meta.get("packages", [])
        if p.get("name") and p.get("version") and p.get("license")
    }


def _resolve_dep_purls(dep_entries: list[Any], by_name: dict[str, list[dict[str, Any]]]) -> list[str]:
    """Resolve Cargo.lock dependency strings into sorted PURL identifiers."""
    resolved: set[str] = set()
    for dep_str in dep_entries:
        parts = str(dep_str).split()
        dep_name = parts[0]
        dep_ver = parts[1] if len(parts) >= 2 else None
        if not dep_ver:
            cands = by_name.get(dep_name, [])
            dep_ver = str(cands[0]["version"]) if cands else None
        if dep_ver:
            resolved.add(f"pkg:cargo/{dep_name}@{dep_ver}")
    return sorted(resolved)


def _load_lock_packages(
    lock_path: Path,
    workspace_members: set[str],
    workspace_license: str,
    licenses_map: dict[tuple[str, str], str],
) -> tuple[list[dict[str, Any]], dict[str, list[str]]]:
    """Load Cargo.lock packages sorted deterministically by (name, version)."""
    raw_pkgs = tomllib.loads(lock_path.read_text(encoding="utf-8")).get("package", [])
    by_name: dict[str, list[dict[str, Any]]] = {}
    for entry in raw_pkgs:
        by_name.setdefault(str(entry["name"]), []).append(entry)

    packages: list[dict[str, Any]] = []
    deps_map: dict[str, list[str]] = {}
    for entry in sorted(raw_pkgs, key=lambda p: (str(p["name"]), str(p["version"]))):
        name, version = str(entry["name"]), str(entry["version"])
        purl = f"pkg:cargo/{name}@{version}"
        is_ws = name in workspace_members and "source" not in entry
        packages.append(
            {
                "name": name,
                "version": version,
                "purl": purl,
                "checksum": str(entry.get("checksum", "")),
                "source": str(entry.get("source", "")),
                "is_workspace": is_ws,
                "license": workspace_license if is_ws else licenses_map.get((name, version), ""),
            }
        )
        deps_map[purl] = _resolve_dep_purls(entry.get("dependencies", []), by_name)
    return packages, deps_map


def _build_cdx_component(pkg: dict[str, Any]) -> dict[str, Any]:
    """Convert an internal package record to a CycloneDX 1.5 component dict."""
    comp: dict[str, Any] = {
        "type": "application" if pkg["is_workspace"] else "library",
        "bom-ref": pkg["purl"],
        "name": pkg["name"],
        "version": pkg["version"],
        "purl": pkg["purl"],
        "scope": "required",
    }
    if pkg["checksum"]:
        comp["hashes"] = [{"alg": "SHA-256", "content": pkg["checksum"]}]
    if pkg["license"]:
        comp["licenses"] = [{"expression": pkg["license"]}]
    return comp


def build_cyclonedx(
    ctx: SbomContext,
    packages: list[dict[str, Any]],
    deps_map: dict[str, list[str]],
) -> dict[str, Any]:
    """Construct a deterministic CycloneDX 1.5 BOM document."""
    root_purl = f"pkg:cargo/rpmx@{ctx.version}"
    return {
        "$schema": "http://cyclonedx.org/schema/bom-1.5.schema.json",
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "serialNumber": f"urn:uuid:{_deterministic_uuid(ctx.seed_bytes)}",
        "version": 1,
        "metadata": {
            "timestamp": ctx.epoch_iso,
            "tools": {
                "components": [
                    {"type": "application", "name": TOOL_NAME, "version": TOOL_VERSION}
                ]
            },
            "component": {
                "type": "application",
                "bom-ref": root_purl,
                "name": "yapa",
                "version": ctx.version,
                "purl": root_purl,
                "licenses": [{"expression": ctx.ws_license}],
                "properties": [{"name": "rpmx:release-tag", "value": ctx.tag}],
            },
        },
        "components": [_build_cdx_component(pkg) for pkg in packages if pkg["purl"] != root_purl],
        "dependencies": [
            {"ref": purl, "dependsOn": deps_map[purl]}
            for purl in sorted(deps_map.keys())
        ],
    }


def _spdx_id(name: str, version: str) -> str:
    """Create a valid SPDXRef identifier for a crate."""
    safe = re.sub(r"[^A-Za-z0-9.-]", "-", f"{name}-{version}")
    return f"SPDXRef-Package-{safe}"


def _build_spdx_package(pkg: dict[str, Any]) -> dict[str, Any]:
    """Convert an internal package record to an SPDX 2.3 package entry."""
    lic = pkg["license"] or "NOASSERTION"
    download_loc = (
        f"https://crates.io/api/v1/crates/{pkg['name']}/{pkg['version']}/download"
        if pkg["source"]
        else REPO_URL
    )
    entry: dict[str, Any] = {
        "SPDXID": _spdx_id(pkg["name"], pkg["version"]),
        "name": pkg["name"],
        "versionInfo": pkg["version"],
        "downloadLocation": download_loc,
        "filesAnalyzed": False,
        "licenseConcluded": lic,
        "licenseDeclared": lic,
        "copyrightText": "NOASSERTION",
        "externalRefs": [
            {
                "referenceCategory": "PACKAGE-MANAGER",
                "referenceType": "purl",
                "referenceLocator": pkg["purl"],
            }
        ],
    }
    if pkg["checksum"]:
        entry["checksums"] = [{"algorithm": "SHA256", "checksumValue": pkg["checksum"]}]
    return entry


def build_spdx(
    ctx: SbomContext,
    packages: list[dict[str, Any]],
    deps_map: dict[str, list[str]],
) -> dict[str, Any]:
    """Construct a deterministic SPDX 2.3 BOM document."""
    purl_to_spdx = {pkg["purl"]: _spdx_id(pkg["name"], pkg["version"]) for pkg in packages}
    root_spdx = _spdx_id("rpmx", ctx.version)
    doc_digest = hashlib.sha256(ctx.seed_bytes).hexdigest()[:16]
    relationships: list[dict[str, str]] = [
        {
            "spdxElementId": "SPDXRef-DOCUMENT",
            "relationshipType": "DESCRIBES",
            "relatedSpdxElement": root_spdx,
        }
    ]
    for purl in sorted(deps_map.keys()):
        src_id = purl_to_spdx[purl]
        relationships.extend(
            {
                "spdxElementId": src_id,
                "relationshipType": "DEPENDS_ON",
                "relatedSpdxElement": purl_to_spdx[dep_purl],
            }
            for dep_purl in deps_map[purl]
            if dep_purl in purl_to_spdx
        )
    return {
        "spdxVersion": "SPDX-2.3",
        "dataLicense": "CC0-1.0",
        "SPDXID": "SPDXRef-DOCUMENT",
        "name": f"yapa-{ctx.tag}",
        "documentNamespace": f"{REPO_URL}/spdx/{ctx.tag}-{doc_digest}",
        "creationInfo": {
            "created": ctx.epoch_iso,
            "creators": [
                f"Tool: {TOOL_NAME}-{TOOL_VERSION}",
                "Organization: aka-0x4C3DD",
            ],
        },
        "documentDescribes": [root_spdx],
        "packages": [_build_spdx_package(pkg) for pkg in packages],
        "relationships": relationships,
    }


def _collect_subjects(artifacts_dir: Path | None) -> list[dict[str, Any]]:
    """Collect sorted in-toto subjects from an artifact directory."""
    if not artifacts_dir or not artifacts_dir.is_dir():
        return []
    skip_names = {"SHA256SUMS", "SHA256SUMS.txt", "SOURCE-SHA256SUMS"}
    skip_suffixes = (".cdx.json", ".spdx.json", "-provenance.json", ".sha256")
    return [
        {"name": item.name, "digest": {"sha256": _sha256_file(item)}}
        for item in sorted(artifacts_dir.iterdir(), key=lambda p: p.name)
        if item.is_file() and item.name not in skip_names and not item.name.endswith(skip_suffixes)
    ]


def build_provenance(ctx: SbomContext, subjects: list[dict[str, Any]]) -> dict[str, Any]:
    """Construct a deterministic SLSA v1 in-toto provenance statement."""
    inv_id = _deterministic_uuid(
        f"{ctx.tag}:{ctx.git_commit}:{ctx.epoch}:{ctx.lock_sha256}".encode()
    )
    return {
        "_type": "https://in-toto.io/Statement/v1",
        "subject": subjects,
        "predicateType": "https://slsa.dev/provenance/v1",
        "predicate": {
            "buildDefinition": {
                "buildType": f"{REPO_URL}/packaging/slsa/v1",
                "externalParameters": {
                    "repository": REPO_URL,
                    "tag": ctx.tag,
                    "version": ctx.version,
                    "git_commit": ctx.git_commit,
                    "source_date_epoch": ctx.epoch,
                },
                "resolvedDependencies": [
                    {
                        "uri": f"{REPO_URL}/blob/{ctx.git_commit}/Cargo.lock",
                        "digest": {"sha256": ctx.lock_sha256},
                    }
                ],
            },
            "runDetails": {
                "builder": {"id": f"{REPO_URL}/actions/workflows/release.yml"},
                "metadata": {
                    "invocationId": f"urn:uuid:{inv_id}",
                    "startedOn": ctx.epoch_iso,
                    "finishedOn": ctx.epoch_iso,
                },
            },
        },
    }


def parse_args() -> argparse.Namespace:
    """Parse CLI arguments for deterministic SBOM and provenance generation."""
    parser = argparse.ArgumentParser(description="Generate CycloneDX, SPDX, and SLSA provenance files")
    parser.add_argument("--repo-root", default=".", help="Repository root containing Cargo.toml and Cargo.lock")
    parser.add_argument("--out-dir", required=True, help="Output directory for generated SBOM/provenance files")
    parser.add_argument("--artifacts-dir", help="Directory containing staged artifacts for provenance subjects")
    parser.add_argument("--tag", help="Release tag (defaults to v<Cargo.toml version>)")
    parser.add_argument("--prefix", help="Output filename prefix (defaults to yapa-<tag>)")
    parser.add_argument("--source-date-epoch", help="Override SOURCE_DATE_EPOCH")
    parser.add_argument("--enrich-licenses", action="store_true", help="Enrich licenses via offline cargo metadata")
    return parser.parse_args()


def _build_sbom_context(
    args: argparse.Namespace, repo_root: Path, lock_path: Path
) -> tuple[SbomContext, str, set[str]]:
    """Build normalized SBOM metadata context from repository and CLI inputs."""
    version, ws_license, ws_members = _load_workspace_meta(repo_root)
    tag = args.tag or f"v{version}"
    prefix = args.prefix or f"yapa-{tag}"
    epoch = _resolve_source_date_epoch(repo_root, args.source_date_epoch)
    epoch_iso = datetime.fromtimestamp(epoch, tz=UTC).strftime("%Y-%m-%dT%H:%M:%SZ")
    lock_sha256 = _sha256_file(lock_path)
    ctx = SbomContext(
        tag=tag,
        version=version,
        ws_license=ws_license,
        epoch=epoch,
        epoch_iso=epoch_iso,
        git_commit=_resolve_git_commit(repo_root),
        lock_sha256=lock_sha256,
        seed_bytes=f"{tag}:{version}:{epoch}:{lock_sha256}".encode(),
    )
    return ctx, prefix, ws_members


def _validate_cyclonedx(cdx: dict[str, Any]) -> None:
    """Validate CycloneDX bom-ref uniqueness and dependency closure."""
    bom_refs = [cdx["metadata"]["component"]["bom-ref"], *(c["bom-ref"] for c in cdx["components"])]
    if len(bom_refs) != len(set(bom_refs)):
        raise ValueError("Duplicate CycloneDX bom-ref detected")
    known_refs = set(bom_refs)
    for dep in cdx["dependencies"]:
        if dep["ref"] not in known_refs or not set(dep["dependsOn"]).issubset(known_refs):
            raise ValueError(f"Unresolved CycloneDX dependency ref: {dep['ref']}")


def main() -> int:
    """Generate CycloneDX 1.5, SPDX 2.3, and SLSA provenance JSON files."""
    args = parse_args()
    repo_root = Path(args.repo_root).resolve()
    out_dir = Path(args.out_dir).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    artifacts_dir = Path(args.artifacts_dir).resolve() if args.artifacts_dir else None

    lock_path = repo_root / "Cargo.lock"
    ctx, prefix, ws_members = _build_sbom_context(args, repo_root, lock_path)
    licenses_map = _load_cargo_metadata_licenses(repo_root) if args.enrich_licenses else {}
    packages, deps_map = _load_lock_packages(lock_path, ws_members, ctx.ws_license, licenses_map)
    subjects = _collect_subjects(artifacts_dir)

    cdx = build_cyclonedx(ctx, packages, deps_map)
    _validate_cyclonedx(cdx)
    (out_dir / f"{prefix}.cdx.json").write_text(
        json.dumps(cdx, indent=2) + "\n", encoding="utf-8"
    )
    (out_dir / f"{prefix}.spdx.json").write_text(
        json.dumps(build_spdx(ctx, packages, deps_map), indent=2) + "\n", encoding="utf-8"
    )
    (out_dir / f"{prefix}-provenance.json").write_text(
        json.dumps(build_provenance(ctx, subjects), indent=2) + "\n", encoding="utf-8"
    )
    print(f"SBOM_OK prefix={prefix} packages={len(packages)} subjects={len(subjects)} epoch={ctx.epoch}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
