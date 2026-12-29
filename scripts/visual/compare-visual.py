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
import shutil
import subprocess  # nosec B404
import sys
from pathlib import Path
from typing import Any

DEFAULT_CAIRO_MAX_RATIO = 0.0035
DEFAULT_GPU_MAX_RATIO = 0.01
DEFAULT_CHANNEL_FUZZ = 0.02


def default_max_ratio_for_renderer(renderer: str) -> float:
    """Return default changed-pixel ratio threshold for a GSK renderer."""
    if renderer.lower() in {"gl", "ngl", "vulkan"}:
        return DEFAULT_GPU_MAX_RATIO
    return DEFAULT_CAIRO_MAX_RATIO


def _find_im_tools() -> tuple[str | None, str | None, str | None]:
    """Return (magick_bin, convert_bin, compare_bin) available on PATH."""
    return (
        shutil.which("magick"),
        shutil.which("convert"),
        shutil.which("compare"),
    )


def _im_identify_size(path: Path, magick: str | None, convert: str | None) -> tuple[int, int]:
    """Read (width, height) of a PNG via ImageMagick identify."""
    if magick:
        cmd = [magick, "identify", "-format", "%w %h", str(path)]
    else:
        identify = shutil.which("identify") or convert
        if not identify:
            raise RuntimeError("No ImageMagick identify tool found")
        cmd = [identify, "-format", "%w %h", str(path)] if "identify" in Path(identify).name else [identify, str(path), "-format", "%w %h", "info:"]
    out = subprocess.check_output(cmd, text=True).strip()  # nosec B603
    w_s, h_s = out.split()[:2]
    return int(w_s), int(h_s)


def _im_count_diff_pixels(
    baseline: Path,
    actual: Path,
    channel_fuzz: float,
    magick: str | None,
    convert: str | None,
) -> tuple[int, int, int]:
    """Count pixels whose max RGBA channel delta exceeds `channel_fuzz` via ImageMagick."""
    fuzz_pct = f"{channel_fuzz * 100.0:.4f}%"
    tool = [magick] if magick else [convert]  # type: ignore[list-item]
    cmd = [
        *tool,
        str(baseline),
        "-colorspace",
        "sRGB",
        "-alpha",
        "On",
        str(actual),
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
    out = subprocess.check_output(cmd, text=True).strip()  # nosec B603
    parts = out.split()
    return int(float(parts[0])), int(parts[1]), int(parts[2])


def _im_render_diff_artifacts(
    baseline: Path,
    actual: Path,
    diff_png: Path,
    side_by_side_png: Path,
    channel_fuzz: float,
    magick: str | None,
    convert: str | None,
    compare: str | None,
) -> None:
    """Generate highlighted diff PNG and side-by-side comparison PNG via ImageMagick."""
    diff_png.parent.mkdir(parents=True, exist_ok=True)
    fuzz_pct = f"{channel_fuzz * 100.0:.4f}%"
    cmp_cmd = [magick, "compare"] if magick else [compare]  # type: ignore[list-item]
    subprocess.run(  # nosec B603
        [
            *cmp_cmd,
            "-fuzz",
            fuzz_pct,
            "-highlight-color",
            "red",
            "-lowlight-color",
            "rgba(0,0,0,0.25)",
            str(baseline),
            str(actual),
            str(diff_png),
        ],
        capture_output=True,
        check=False,
    )
    img_tool = [magick] if magick else [convert]  # type: ignore[list-item]
    if not diff_png.is_file():
        subprocess.run(  # nosec B603
            [
                *img_tool,
                str(baseline),
                str(actual),
                "-background",
                "#222222",
                "+append",
                str(side_by_side_png),
            ],
            capture_output=True,
            check=False,
        )
    else:
        subprocess.run(  # nosec B603
            [
                *img_tool,
                str(baseline),
                str(diff_png),
                str(actual),
                "-background",
                "#222222",
                "+append",
                str(side_by_side_png),
            ],
            capture_output=True,
            check=False,
        )


def _pil_compare(
    baseline: Path,
    actual: Path,
    channel_fuzz: float,
    write_artifacts: bool,
    diff_png: Path,
    side_by_side_png: Path,
) -> dict[str, Any]:
    """Compare PNGs using Pillow (+ optional NumPy) fallback."""
    from PIL import Image, ImageChops  # type: ignore[import-not-found]

    with Image.open(baseline) as b_raw, Image.open(actual) as a_raw:
        b_im = b_raw.convert("RGBA")
        a_im = a_raw.convert("RGBA")
        bw, bh = b_im.size
        aw, ah = a_im.size
        if (bw, bh) != (aw, ah):
            if write_artifacts:
                diff_png.parent.mkdir(parents=True, exist_ok=True)
                canvas = Image.new("RGBA", (bw + aw, max(bh, ah)), (34, 34, 34, 255))
                canvas.paste(b_im, (0, 0))
                canvas.paste(a_im, (bw, 0))
                canvas.save(side_by_side_png)
            return {
                "dimension_mismatch": True,
                "baseline_size": [bw, bh],
                "actual_size": [aw, ah],
                "changed_pixels": max(bw * bh, aw * ah),
                "total_pixels": max(bw * bh, aw * ah),
                "changed_ratio": 1.0,
            }

        tol = int(round(channel_fuzz * 255.0))
        try:
            import numpy as np  # type: ignore[import-not-found]

            arr_b = np.asarray(b_im, dtype=np.int16)
            arr_a = np.asarray(a_im, dtype=np.int16)
            max_delta = np.max(np.abs(arr_b - arr_a), axis=2)
            mask = max_delta > tol
            changed_pixels = int(np.count_nonzero(mask))
        except ImportError:
            diff = ImageChops.difference(b_im, a_im)
            raw = diff.tobytes()
            changed_pixels = 0
            for idx in range(0, len(raw), 4):
                if max(raw[idx], raw[idx + 1], raw[idx + 2], raw[idx + 3]) > tol:
                    changed_pixels += 1

        total_pixels = bw * bh
        changed_ratio = changed_pixels / total_pixels if total_pixels else 0.0

        if write_artifacts:
            diff_png.parent.mkdir(parents=True, exist_ok=True)
            diff = ImageChops.difference(b_im, a_im)
            raw = diff.tobytes()
            out_bytes = bytearray(len(raw))
            b_bytes = b_im.tobytes()
            for idx in range(0, len(raw), 4):
                if max(raw[idx], raw[idx + 1], raw[idx + 2], raw[idx + 3]) > tol:
                    out_bytes[idx : idx + 4] = b"\xff\x20\x20\xff"
                else:
                    out_bytes[idx] = b_bytes[idx] // 3
                    out_bytes[idx + 1] = b_bytes[idx + 1] // 3
                    out_bytes[idx + 2] = b_bytes[idx + 2] // 3
                    out_bytes[idx + 3] = 255
            d_im = Image.frombytes("RGBA", (bw, bh), bytes(out_bytes))
            d_im.save(diff_png)
            canvas = Image.new("RGBA", (bw * 3, bh), (34, 34, 34, 255))
            canvas.paste(b_im, (0, 0))
            canvas.paste(d_im, (bw, 0))
            canvas.paste(a_im, (bw * 2, 0))
            canvas.save(side_by_side_png)

        return {
            "dimension_mismatch": False,
            "baseline_size": [bw, bh],
            "actual_size": [aw, ah],
            "changed_pixels": changed_pixels,
            "total_pixels": total_pixels,
            "changed_ratio": changed_ratio,
        }


def compare_pair(
    scenario: str,
    baseline: Path,
    actual: Path,
    diffs_dir: Path,
    channel_fuzz: float,
    max_ratio: float,
    always_diff: bool,
) -> dict[str, Any]:
    """Compare one baseline/actual PNG pair and return a structured result dict."""
    if not baseline.is_file():
        return {
            "scenario": scenario,
            "status": "failed",
            "reason": "missing_baseline",
            "baseline_path": str(baseline),
            "actual_path": str(actual),
            "max_ratio": max_ratio,
            "diff_png": None,
            "side_by_side_png": None,
        }
    if not actual.is_file():
        return {
            "scenario": scenario,
            "status": "failed",
            "reason": "missing_actual",
            "baseline_path": str(baseline),
            "actual_path": str(actual),
            "max_ratio": max_ratio,
            "diff_png": None,
            "side_by_side_png": None,
        }

    diff_png = diffs_dir / f"{scenario}-diff.png"
    side_png = diffs_dir / f"{scenario}-side-by-side.png"
    magick, convert, compare = _find_im_tools()

    if magick or (convert and compare):
        bw, bh = _im_identify_size(baseline, magick, convert)
        aw, ah = _im_identify_size(actual, magick, convert)
        if (bw, bh) != (aw, ah):
            _im_render_diff_artifacts(
                baseline, actual, diff_png, side_png, channel_fuzz, magick, convert, compare
            )
            return {
                "scenario": scenario,
                "status": "failed",
                "reason": "dimension_mismatch",
                "baseline_path": str(baseline),
                "actual_path": str(actual),
                "baseline_size": [bw, bh],
                "actual_size": [aw, ah],
                "changed_pixels": max(bw * bh, aw * ah),
                "total_pixels": max(bw * bh, aw * ah),
                "changed_ratio": 1.0,
                "max_ratio": max_ratio,
                "diff_png": str(diff_png) if diff_png.is_file() else None,
                "side_by_side_png": str(side_png) if side_png.is_file() else None,
            }
        changed_pixels, w, h = _im_count_diff_pixels(baseline, actual, channel_fuzz, magick, convert)
        total_pixels = w * h
        changed_ratio = changed_pixels / total_pixels if total_pixels else 0.0
        passed = changed_ratio <= max_ratio
        if not passed or always_diff:
            _im_render_diff_artifacts(
                baseline, actual, diff_png, side_png, channel_fuzz, magick, convert, compare
            )
        return {
            "scenario": scenario,
            "status": "passed" if passed else "failed",
            "reason": None if passed else f"changed_ratio {changed_ratio:.6f} > {max_ratio:.6f}",
            "baseline_path": str(baseline),
            "actual_path": str(actual),
            "baseline_size": [bw, bh],
            "actual_size": [aw, ah],
            "changed_pixels": changed_pixels,
            "total_pixels": total_pixels,
            "changed_ratio": round(changed_ratio, 8),
            "max_ratio": max_ratio,
            "diff_png": str(diff_png) if (not passed or always_diff) and diff_png.is_file() else None,
            "side_by_side_png": str(side_png) if (not passed or always_diff) and side_png.is_file() else None,
        }

    # Pillow / NumPy fallback
    metrics = _pil_compare(
        baseline, actual, channel_fuzz, False, diff_png, side_png
    )
    passed = (not metrics["dimension_mismatch"]) and (metrics["changed_ratio"] <= max_ratio)
    if not passed or always_diff:
        metrics = _pil_compare(
            baseline, actual, channel_fuzz, True, diff_png, side_png
        )
    reason = None
    if metrics["dimension_mismatch"]:
        reason = "dimension_mismatch"
    elif not passed:
        reason = f"changed_ratio {metrics['changed_ratio']:.6f} > {max_ratio:.6f}"
    return {
        "scenario": scenario,
        "status": "passed" if passed else "failed",
        "reason": reason,
        "baseline_path": str(baseline),
        "actual_path": str(actual),
        "baseline_size": metrics["baseline_size"],
        "actual_size": metrics["actual_size"],
        "changed_pixels": metrics["changed_pixels"],
        "total_pixels": metrics["total_pixels"],
        "changed_ratio": round(metrics["changed_ratio"], 8),
        "max_ratio": max_ratio,
        "diff_png": str(diff_png) if (not passed or always_diff) and diff_png.is_file() else None,
        "side_by_side_png": str(side_png) if (not passed or always_diff) and side_png.is_file() else None,
    }


def main() -> int:
    """CLI entrypoint for visual regression diffing."""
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
    args = parser.parse_args()

    max_ratio = args.max_ratio if args.max_ratio is not None else default_max_ratio_for_renderer(args.renderer)
    out_dir: Path = args.out_dir
    diffs_dir = out_dir / "diffs"
    out_dir.mkdir(parents=True, exist_ok=True)
    report_path = args.report_json or (out_dir / "visual-report.json")

    pairs: list[tuple[str, Path, Path]] = []
    if args.baseline and args.actual:
        sc = args.scenario or args.baseline.stem
        pairs.append((sc, args.baseline, args.actual))
    elif args.baseline_dir and args.actual_dir:
        bdir: Path = args.baseline_dir
        adir: Path = args.actual_dir
        if args.expected_scenarios:
            names = list(args.expected_scenarios)
        else:
            b_stems = {p.stem for p in bdir.glob("*.png")} if bdir.is_dir() else set()
            a_stems = {p.stem for p in adir.glob("*.png")} if adir.is_dir() else set()
            names = sorted(b_stems | a_stems)
        if args.scenario:
            names = [n for n in names if n == args.scenario]
        for name in names:
            pairs.append((name, bdir / f"{name}.png", adir / f"{name}.png"))
    else:
        parser.error("Provide either (--baseline and --actual) or (--baseline-dir and --actual-dir)")

    if not pairs:
        print("error: no PNG scenarios found to compare", file=sys.stderr)
        return 2

    results = [
        compare_pair(sc, b, a, diffs_dir, args.channel_fuzz, max_ratio, args.always_diff)
        for sc, b, a in pairs
    ]
    passed_cnt = sum(1 for r in results if r["status"] == "passed")
    failed_cnt = sum(1 for r in results if r["status"] != "passed")
    report = {
        "tier": args.tier,
        "renderer": args.renderer,
        "channel_fuzz": args.channel_fuzz,
        "max_changed_ratio": max_ratio,
        "summary": {
            "total": len(results),
            "passed": passed_cnt,
            "failed": failed_cnt,
        },
        "results": results,
    }
    report_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    for r in results:
        tag = "PASS" if r["status"] == "passed" else "FAIL"
        ratio_s = f"{r.get('changed_ratio', 1.0) * 100:.4f}%"
        extra = f" ({r['reason']})" if r.get("reason") else ""
        print(f"[{tag}] {r['scenario']}: changed={ratio_s} max={max_ratio * 100:.2f}%{extra}")

    return 0 if failed_cnt == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
