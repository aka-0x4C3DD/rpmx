#!/usr/bin/env python3
"""Visual regression image comparator for rpmx-gui screenshots.

Compares captured PNG screenshots against approved baseline PNGs using
ImageMagick (`magick`/`convert` + `compare`) or Pillow/NumPy fallback.

Enforces:
- Immediate fail on dimension mismatch
- Per-channel fuzz tolerance (default: <= 2% delta)
- Changed-pixel ratio threshold (default: <= 0.35% for cairo, <= 1.0% for gl/ngl/vulkan)
- Diff PNG (<out>/diffs/<scenario>-diff.png), side-by-side PNG
  (<out>/diffs/<scenario>-side-by-side.png), and <out>/visual-report.json
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess  # nosec B404
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import Any

_SCENARIO_RE = re.compile(r"^[A-Za-z0-9._-]+$")

DEFAULT_CAIRO_MAX_RATIO = 0.0035
DEFAULT_GPU_MAX_RATIO = 0.01
DEFAULT_CHANNEL_FUZZ = 0.02


@dataclass(frozen=True)
class CompareOptions:
    """Comparison tolerance and diff output flags."""

    channel_fuzz: float
    max_ratio: float
    always_diff: bool


@dataclass(frozen=True)
class CompareJob:
    """Paths and scenario identity for a single screenshot comparison."""

    scenario: str
    baseline: Path
    actual: Path
    diff_png: Path
    side_png: Path


@dataclass(frozen=True)
class ImTools:
    """Resolved ImageMagick executable paths."""

    magick: str | None
    convert: str | None
    compare: str | None


def default_max_ratio_for_renderer(renderer: str) -> float:
    """Return default changed-pixel ratio threshold for a GSK renderer."""
    if renderer.lower() in {"gl", "ngl", "vulkan"}:
        return DEFAULT_GPU_MAX_RATIO
    return DEFAULT_CAIRO_MAX_RATIO


def _find_im_tools() -> ImTools:
    """Discover ImageMagick binaries available on PATH."""
    return ImTools(
        magick=shutil.which("magick"),
        convert=shutil.which("convert"),
        compare=shutil.which("compare"),
    )


def _run_im_cmd(cmd: list[str], *, check: bool = True) -> subprocess.CompletedProcess[str]:
    """Run a resolved ImageMagick command with shell disabled."""
    return subprocess.run(  # nosec B603 # nosemgrep: python.lang.security.audit.dangerous-subprocess-use-audit.dangerous-subprocess-use-audit
        cmd,
        capture_output=True,
        text=True,
        check=check,
    )


def _im_identify_size(path: Path, tools: ImTools) -> tuple[int, int]:
    """Read (width, height) of a PNG via ImageMagick identify."""
    if tools.magick:
        cmd = [tools.magick, "identify", "-format", "%w %h", str(path)]
    else:
        identify = shutil.which("identify") or tools.convert
        if not identify:
            raise RuntimeError("No ImageMagick identify tool found")
        if "identify" in Path(identify).name:
            cmd = [identify, "-format", "%w %h", str(path)]
        else:
            cmd = [identify, str(path), "-format", "%w %h", "info:"]
    out = _run_im_cmd(cmd).stdout.strip()
    w_s, h_s = out.split()[:2]
    return int(w_s), int(h_s)


def _im_count_diff_pixels(job: CompareJob, channel_fuzz: float, tools: ImTools) -> tuple[int, int, int]:
    """Count pixels whose max RGBA channel delta exceeds `channel_fuzz` via ImageMagick."""
    fuzz_pct = f"{channel_fuzz * 100.0:.4f}%"
    tool = tools.magick or tools.convert
    if not tool:
        raise RuntimeError("No ImageMagick binary found")
    cmd = [
        tool,
        str(job.baseline),
        "-colorspace",
        "sRGB",
        "-alpha",
        "On",
        str(job.actual),
        "-colorspace",
        "sRGB",
        "-alpha",
        "On",
        "-compose",
        "Difference",
        "-composite",
        "-separate",
        "-evaluate-sequence",
        "Max",
        "-threshold",
        fuzz_pct,
        "-format",
        "%[fx:round(mean*w*h)] %w %h",
        "info:",
    ]
    parts = _run_im_cmd(cmd).stdout.strip().split()
    return int(float(parts[0])), int(parts[1]), int(parts[2])


def _im_render_diff_artifacts(job: CompareJob, channel_fuzz: float, tools: ImTools) -> None:
    """Generate highlighted diff PNG and side-by-side comparison PNG via ImageMagick."""
    job.diff_png.parent.mkdir(parents=True, exist_ok=True)
    fuzz_pct = f"{channel_fuzz * 100.0:.4f}%"
    cmp_cmd = [tools.magick, "compare"] if tools.magick else [str(tools.compare)]
    _run_im_cmd(
        [
            *cmp_cmd,
            "-fuzz",
            fuzz_pct,
            "-highlight-color",
            "red",
            "-lowlight-color",
            "rgba(0,0,0,0.25)",
            str(job.baseline),
            str(job.actual),
            str(job.diff_png),
        ],
        check=False,
    )
    img_tool = tools.magick or str(tools.convert)
    inputs = (
        [str(job.baseline), str(job.diff_png), str(job.actual)]
        if job.diff_png.is_file()
        else [str(job.baseline), str(job.actual)]
    )
    _run_im_cmd(
        [img_tool, *inputs, "-background", "#222222", "+append", str(job.side_png)],
        check=False,
    )


def _pil_handle_mismatch(job: CompareJob, b_im: Any, a_im: Any, write_artifacts: bool) -> dict[str, Any]:
    """Build dimension mismatch metrics and optional side-by-side diagnostic."""
    from PIL import Image  # type: ignore[import-not-found]

    bw, bh = b_im.size
    aw, ah = a_im.size
    if write_artifacts:
        job.diff_png.parent.mkdir(parents=True, exist_ok=True)
        canvas = Image.new("RGBA", (bw + aw, max(bh, ah)), (34, 34, 34, 255))
        canvas.paste(b_im, (0, 0))
        canvas.paste(a_im, (bw, 0))
        canvas.save(job.side_png)
    area = max(bw * bh, aw * ah)
    return {
        "dimension_mismatch": True,
        "baseline_size": [bw, bh],
        "actual_size": [aw, ah],
        "changed_pixels": area,
        "total_pixels": area,
        "changed_ratio": 1.0,
    }


def _pil_count_changed(b_im: Any, a_im: Any, tol: int) -> int:
    """Count RGBA pixels exceeding `tol` via NumPy or Pillow."""
    from PIL import ImageChops  # type: ignore[import-not-found]

    try:
        import numpy as np  # type: ignore[import-not-found]

        arr_b = np.asarray(b_im, dtype=np.int16)
        arr_a = np.asarray(a_im, dtype=np.int16)
        return int(np.count_nonzero(np.max(np.abs(arr_b - arr_a), axis=2) > tol))
    except ImportError:
        raw = ImageChops.difference(b_im, a_im).tobytes()
        return sum(
            1
            for idx in range(0, len(raw), 4)
            if max(raw[idx], raw[idx + 1], raw[idx + 2], raw[idx + 3]) > tol
        )


def _pil_write_diffs(job: CompareJob, b_im: Any, a_im: Any, tol: int) -> None:
    """Write red diff overlay and side-by-side PNG using Pillow."""
    from PIL import Image, ImageChops  # type: ignore[import-not-found]

    bw, bh = b_im.size
    job.diff_png.parent.mkdir(parents=True, exist_ok=True)
    raw = ImageChops.difference(b_im, a_im).tobytes()
    b_bytes = b_im.tobytes()
    out_bytes = bytearray(len(raw))
    for idx in range(0, len(raw), 4):
        if max(raw[idx], raw[idx + 1], raw[idx + 2], raw[idx + 3]) > tol:
            out_bytes[idx : idx + 4] = b"\xff\x20\x20\xff"
        else:
            out_bytes[idx : idx + 4] = bytes((b_bytes[idx] // 3, b_bytes[idx + 1] // 3, b_bytes[idx + 2] // 3, 255))
    d_im = Image.frombytes("RGBA", (bw, bh), bytes(out_bytes))
    d_im.save(job.diff_png)
    canvas = Image.new("RGBA", (bw * 3, bh), (34, 34, 34, 255))
    canvas.paste(b_im, (0, 0))
    canvas.paste(d_im, (bw, 0))
    canvas.paste(a_im, (bw * 2, 0))
    canvas.save(job.side_png)


def _pil_compare(job: CompareJob, channel_fuzz: float, write_artifacts: bool) -> dict[str, Any]:
    """Compare PNGs using Pillow (+ optional NumPy) fallback."""
    from PIL import Image  # type: ignore[import-not-found]

    with Image.open(job.baseline) as b_raw, Image.open(job.actual) as a_raw:
        b_im = b_raw.convert("RGBA")
        a_im = a_raw.convert("RGBA")
        bw, bh = b_im.size
        aw, ah = a_im.size
        if (bw, bh) != (aw, ah):
            return _pil_handle_mismatch(job, b_im, a_im, write_artifacts)

        tol = round(channel_fuzz * 255.0)
        changed_pixels = _pil_count_changed(b_im, a_im, tol)
        total_pixels = bw * bh
        changed_ratio = changed_pixels / total_pixels if total_pixels else 0.0
        if write_artifacts:
            _pil_write_diffs(job, b_im, a_im, tol)
        return {
            "dimension_mismatch": False,
            "baseline_size": [bw, bh],
            "actual_size": [aw, ah],
            "changed_pixels": changed_pixels,
            "total_pixels": total_pixels,
            "changed_ratio": changed_ratio,
        }


def _missing_result(job: CompareJob, reason: str, max_ratio: float) -> dict[str, Any]:
    """Return a structured failure record when a baseline or actual PNG is absent."""
    return {
        "scenario": job.scenario,
        "status": "failed",
        "reason": reason,
        "baseline_path": str(job.baseline),
        "actual_path": str(job.actual),
        "max_ratio": max_ratio,
        "diff_png": None,
        "side_by_side_png": None,
    }


def _format_failure_reason(mismatch: bool, passed: bool, ratio: float, max_ratio: float) -> str | None:
    """Return a concise failure reason string or None when passed."""
    if mismatch:
        return "dimension_mismatch"
    if passed:
        return None
    return f"changed_ratio {ratio:.6f} > {max_ratio:.6f}"


def _build_compare_result(
    job: CompareJob,
    metrics: dict[str, Any],
    max_ratio: float,
    wrote_diffs: bool,
) -> dict[str, Any]:
    """Format a normalized comparison dictionary."""
    mismatch = bool(metrics["dimension_mismatch"])
    ratio = float(metrics["changed_ratio"])
    passed = (not mismatch) and (ratio <= max_ratio)
    diff_str = str(job.diff_png) if (wrote_diffs and job.diff_png.is_file()) else None
    side_str = str(job.side_png) if (wrote_diffs and job.side_png.is_file()) else None
    return {
        "scenario": job.scenario,
        "status": "passed" if passed else "failed",
        "reason": _format_failure_reason(mismatch, passed, ratio, max_ratio),
        "baseline_path": str(job.baseline),
        "actual_path": str(job.actual),
        "baseline_size": metrics["baseline_size"],
        "actual_size": metrics["actual_size"],
        "changed_pixels": metrics["changed_pixels"],
        "total_pixels": metrics["total_pixels"],
        "changed_ratio": round(ratio, 8),
        "max_ratio": max_ratio,
        "diff_png": diff_str,
        "side_by_side_png": side_str,
    }


def _compare_with_im(job: CompareJob, opts: CompareOptions, tools: ImTools) -> dict[str, Any]:
    """Execute comparison using ImageMagick tools."""
    bw, bh = _im_identify_size(job.baseline, tools)
    aw, ah = _im_identify_size(job.actual, tools)
    if (bw, bh) != (aw, ah):
        _im_render_diff_artifacts(job, opts.channel_fuzz, tools)
        area = max(bw * bh, aw * ah)
        metrics = {
            "dimension_mismatch": True,
            "baseline_size": [bw, bh],
            "actual_size": [aw, ah],
            "changed_pixels": area,
            "total_pixels": area,
            "changed_ratio": 1.0,
        }
        return _build_compare_result(job, metrics, opts.max_ratio, True)

    changed_pixels, w, h = _im_count_diff_pixels(job, opts.channel_fuzz, tools)
    total_pixels = w * h
    changed_ratio = changed_pixels / total_pixels if total_pixels else 0.0
    wrote_diffs = opts.always_diff or (changed_ratio > opts.max_ratio)
    if wrote_diffs:
        _im_render_diff_artifacts(job, opts.channel_fuzz, tools)
    metrics = {
        "dimension_mismatch": False,
        "baseline_size": [bw, bh],
        "actual_size": [aw, ah],
        "changed_pixels": changed_pixels,
        "total_pixels": total_pixels,
        "changed_ratio": changed_ratio,
    }
    return _build_compare_result(job, metrics, opts.max_ratio, wrote_diffs)


def _compare_with_pil(job: CompareJob, opts: CompareOptions) -> dict[str, Any]:
    """Execute comparison using Pillow (+ optional NumPy) fallback."""
    metrics = _pil_compare(job, opts.channel_fuzz, False)
    mismatch = bool(metrics["dimension_mismatch"])
    over_ratio = float(metrics["changed_ratio"]) > opts.max_ratio
    wrote_diffs = opts.always_diff or mismatch or over_ratio
    if wrote_diffs:
        metrics = _pil_compare(job, opts.channel_fuzz, True)
    return _build_compare_result(job, metrics, opts.max_ratio, wrote_diffs)


def compare_pair(job: CompareJob, opts: CompareOptions) -> dict[str, Any]:
    """Compare one baseline/actual PNG pair and return a structured result dict."""
    if not job.baseline.is_file():
        return _missing_result(job, "missing_baseline", opts.max_ratio)
    if not job.actual.is_file():
        return _missing_result(job, "missing_actual", opts.max_ratio)

    tools = _find_im_tools()
    if tools.magick or (tools.convert and tools.compare):
        return _compare_with_im(job, opts, tools)
    return _compare_with_pil(job, opts)


def _parse_args() -> tuple[argparse.ArgumentParser, argparse.Namespace]:
    """Parse CLI arguments for visual regression diffing."""
    parser = argparse.ArgumentParser(description="Compare rpmx-gui screenshots against approved baselines")
    parser.add_argument("--baseline-dir", type=Path, help="Directory of approved baseline PNGs")
    parser.add_argument("--actual-dir", type=Path, help="Directory of captured actual PNGs")
    parser.add_argument("--baseline", type=Path, help="Single baseline PNG (pair mode)")
    parser.add_argument("--actual", type=Path, help="Single actual PNG (pair mode)")
    parser.add_argument("--scenario", help="Scenario name in pair mode or filter in directory mode")
    parser.add_argument("--out-dir", type=Path, required=True, help="Output directory for diffs and visual-report.json")
    parser.add_argument("--renderer", default=os.environ.get("GSK_RENDERER", "cairo"), help="GSK renderer name")
    parser.add_argument("--tier", default=os.environ.get("RPMX_VISUAL_TIER", "pr"), help="Suite tier label")
    parser.add_argument("--channel-fuzz", type=float, default=DEFAULT_CHANNEL_FUZZ, help="Per-channel tolerance (default 0.02)")
    parser.add_argument("--max-ratio", type=float, default=None, help="Override changed-pixel ratio threshold")
    parser.add_argument("--always-diff", action="store_true", help="Write diff & side-by-side PNGs even when passing")
    parser.add_argument("--expected-scenarios", nargs="*", default=None, help="Explicit scenario list (without .png)")
    parser.add_argument("--report-json", type=Path, default=None, help="Optional path for JSON report")
    return parser, parser.parse_args()


def _validate_scenario_name(name: str) -> str:
    """Validate that a scenario or report filename contains no path separators or traversal."""
    if not name or name in {".", ".."} or not _SCENARIO_RE.fullmatch(name):
        raise ValueError(f"Invalid scenario or filename: {name!r}")
    return name


def _safe_child_path(base_dir: Path, filename: str) -> Path:
    """Resolve `filename` inside canonical `base_dir` and enforce containment."""
    base_real = Path(os.path.realpath(str(base_dir)))
    candidate = Path(os.path.realpath(str(base_real / filename)))
    if not candidate.is_relative_to(base_real):
        raise ValueError(f"Refusing path outside {base_real}: {filename!r}")
    return candidate


def _png_stems(directory: Path) -> set[str]:
    """Return sorted stems of `.png` files directly inside `directory`."""
    if not directory.is_dir():
        return set()
    return {p.stem for p in directory.glob("*.png")}


def _discover_scenario_names(
    bdir: Path,
    adir: Path,
    expected_scenarios: list[str] | None,
    scenario_filter: str | None,
) -> list[str]:
    """Discover scenario names from CLI filter, explicit list, or directory PNGs."""
    names = list(expected_scenarios) if expected_scenarios else sorted(_png_stems(bdir) | _png_stems(adir))
    if scenario_filter:
        names = [n for n in names if n == scenario_filter]
    return [_validate_scenario_name(n) for n in names]


def _make_job(scenario: str, baseline: Path, actual: Path, diffs_dir: Path) -> CompareJob:
    """Create a validated `CompareJob` with contained diff output paths."""
    sc = _validate_scenario_name(scenario)
    return CompareJob(
        scenario=sc,
        baseline=baseline,
        actual=actual,
        diff_png=_safe_child_path(diffs_dir, f"{sc}-diff.png"),
        side_png=_safe_child_path(diffs_dir, f"{sc}-side-by-side.png"),
    )


def _collect_jobs(parser: argparse.ArgumentParser, args: argparse.Namespace, diffs_dir: Path) -> list[CompareJob]:
    """Resolve list of `CompareJob` items from CLI flags."""
    if args.baseline and args.actual:
        sc = _validate_scenario_name(args.scenario or args.baseline.stem)
        base_file = Path(os.path.realpath(str(args.baseline)))
        act_file = Path(os.path.realpath(str(args.actual)))
        return [_make_job(sc, base_file, act_file, diffs_dir)]
    if not (args.baseline_dir and args.actual_dir):
        parser.error("Provide either (--baseline and --actual) or (--baseline-dir and --actual-dir)")
    bdir = Path(os.path.realpath(str(args.baseline_dir)))
    adir = Path(os.path.realpath(str(args.actual_dir)))
    names = _discover_scenario_names(bdir, adir, args.expected_scenarios, args.scenario)
    return [
        _make_job(name, _safe_child_path(bdir, f"{name}.png"), _safe_child_path(adir, f"{name}.png"), diffs_dir)
        for name in names
    ]


def _format_report(
    args: argparse.Namespace,
    max_ratio: float,
    results: list[dict[str, Any]],
) -> tuple[str, int]:
    """Serialize machine-readable JSON report, print summary, and return exit code."""
    passed_cnt = sum(1 for r in results if r["status"] == "passed")
    failed_cnt = len(results) - passed_cnt
    report = {
        "tier": args.tier,
        "renderer": args.renderer,
        "channel_fuzz": args.channel_fuzz,
        "max_changed_ratio": max_ratio,
        "summary": {"total": len(results), "passed": passed_cnt, "failed": failed_cnt},
        "results": results,
    }
    for r in results:
        tag = "PASS" if r["status"] == "passed" else "FAIL"
        ratio_s = f"{r.get('changed_ratio', 1.0) * 100:.4f}%"
        extra = f" ({r['reason']})" if r.get("reason") else ""
        print(f"[{tag}] {r['scenario']}: changed={ratio_s} max={max_ratio * 100:.2f}%{extra}")
    return json.dumps(report, indent=2) + "\n", (0 if failed_cnt == 0 else 1)


def _trusted_bases() -> tuple[Path, ...]:
    """Return canonical non-tainted base directories permitted for output files."""
    return (
        Path.cwd().resolve(),
        Path(tempfile.gettempdir()).resolve(),
        Path.home().resolve(),
        Path("/out").resolve(),
    )


def _resolve_out_dir(parser: argparse.ArgumentParser, raw_out_dir: Path) -> Path:
    """Anchor `--out-dir` to a trusted base directory and forbid `..` traversal."""
    if ".." in raw_out_dir.parts:
        parser.error(f"Refusing parent-traversal --out-dir: {raw_out_dir!r}")
    resolved = raw_out_dir.resolve()
    for base in _trusted_bases():
        if resolved.is_relative_to(base):
            rel = resolved.relative_to(base)
            return base / rel
    parser.error(f"--out-dir must reside under cwd, temp, home, or /out: {raw_out_dir!r}")


def _validate_rel_parts(parser: argparse.ArgumentParser, rel: Path) -> Path:
    """Validate every segment of `rel` and return `rel` or raise `parser.error`."""
    try:
        for part in rel.parts:
            _validate_scenario_name(part)
    except ValueError as exc:
        parser.error(str(exc))
    return rel


def _resolve_report_target(parser: argparse.ArgumentParser, out_dir: Path, report_json: Path | None) -> Path:
    """Resolve and strictly contain `--report-json` inside `out_dir`."""
    if report_json is None:
        return out_dir / "visual-report.json"
    if ".." in report_json.parts:
        parser.error(f"Refusing parent-traversal --report-json: {report_json!r}")
    if not report_json.is_absolute() and len(report_json.parts) == 1:
        return out_dir / _validate_rel_parts(parser, Path(report_json.name))
    candidate = report_json.resolve()
    if not candidate.is_relative_to(out_dir) or candidate == out_dir:
        parser.error(f"--report-json must resolve inside --out-dir ({out_dir}): {report_json!r}")
    return out_dir / _validate_rel_parts(parser, candidate.relative_to(out_dir))


def main() -> int:
    """CLI entrypoint for visual regression diffing."""
    parser, args = _parse_args()
    out_dir = _resolve_out_dir(parser, args.out_dir)
    report_path = _resolve_report_target(parser, out_dir, args.report_json)
    diffs_dir = _safe_child_path(out_dir, "diffs")
    try:
        jobs = _collect_jobs(parser, args, diffs_dir)
    except ValueError as exc:
        parser.error(str(exc))
    if not jobs:
        print("error: no PNG scenarios found to compare", file=sys.stderr)
        return 2

    max_ratio = args.max_ratio if args.max_ratio is not None else default_max_ratio_for_renderer(args.renderer)
    opts = CompareOptions(channel_fuzz=args.channel_fuzz, max_ratio=max_ratio, always_diff=args.always_diff)
    out_dir.mkdir(parents=True, exist_ok=True)
    report_path.parent.mkdir(parents=True, exist_ok=True)
    results = [compare_pair(job, opts) for job in jobs]
    payload, rc = _format_report(args, max_ratio, results)
    report_path.write_text(payload, encoding="utf-8")
    return rc


if __name__ == "__main__":
    raise SystemExit(main())
