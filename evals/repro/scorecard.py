"""Scorecard generator: per-arm metrics, paired H2H with deterministic 10k 90% bootstrap CI, and 5-point integrity audit."""

from __future__ import annotations

import csv
import json
import math
from pathlib import Path
import random
import re
import statistics
from typing import Any, Dict, Iterable, List, Optional, Sequence, Tuple

BOOTSTRAP_RESAMPLES = 10_000
BOOTSTRAP_CI_LEVEL = 0.90
BOOTSTRAP_SEED = 20261204

_FORBIDDEN_REQUEST_LOG_KEYS = frozenset(
    {
        "messages",
        "input",
        "prompt",
        "system",
        "content",
        "authorization",
        "x-api-key",
        "api_key",
        "headers",
    }
)

_SECRET_PATTERNS: List[Tuple[str, re.Pattern[str]]] = [
    ("openai_key_pattern", re.compile(r"\bsk-(?:proj-|live-|test-)?[A-Za-z0-9_-]{20,}\b")),
    ("anthropic_key_pattern", re.compile(r"\bsk-ant-[A-Za-z0-9_-]{20,}\b")),
    ("auth_bearer_header", re.compile(r"(?i)authorization\s*:\s*bearer\s+[A-Za-z0-9._-]{16,}")),
    ("x_api_key_header", re.compile(r"(?i)x-api-key\s*:\s*[A-Za-z0-9._-]{16,}")),
]


def _percentile(sorted_vals: Sequence[float], q: float) -> float:
    if not sorted_vals:
        return 0.0
    if len(sorted_vals) == 1:
        return float(sorted_vals[0])
    pos = q * (len(sorted_vals) - 1)
    lo = int(math.floor(pos))
    hi = int(math.ceil(pos))
    if lo == hi:
        return float(sorted_vals[lo])
    frac = pos - lo
    return float(sorted_vals[lo] * (1.0 - frac) + sorted_vals[hi] * frac)


def bootstrap_paired_diff(
    a_vals: Sequence[float],
    b_vals: Sequence[float],
    *,
    resamples: int = BOOTSTRAP_RESAMPLES,
    ci_level: float = BOOTSTRAP_CI_LEVEL,
    seed: int = BOOTSTRAP_SEED,
) -> Dict[str, Optional[float]]:
    """Deterministic paired bootstrap CI for mean(A - B)."""
    n = min(len(a_vals), len(b_vals))
    if n == 0:
        return {"point": None, "ci_low": None, "ci_high": None, "resamples": resamples}
    diffs = [float(a_vals[i]) - float(b_vals[i]) for i in range(n)]
    point = sum(diffs) / n
    if n == 1:
        return {"point": point, "ci_low": point, "ci_high": point, "resamples": resamples}
    rng = random.Random(seed)
    randrange = rng.randrange
    samples: List[float] = []
    inv_n = 1.0 / n
    for _ in range(resamples):
        acc = 0.0
        for _ in range(n):
            acc += diffs[randrange(n)]
        samples.append(acc * inv_n)
    samples.sort()
    alpha = (1.0 - ci_level) / 2.0
    return {
        "point": point,
        "ci_low": _percentile(samples, alpha),
        "ci_high": _percentile(samples, 1.0 - alpha),
        "resamples": resamples,
    }


def bootstrap_paired_ratio(
    a_vals: Sequence[float],
    b_vals: Sequence[float],
    *,
    resamples: int = BOOTSTRAP_RESAMPLES,
    ci_level: float = BOOTSTRAP_CI_LEVEL,
    seed: int = BOOTSTRAP_SEED,
) -> Dict[str, Optional[float]]:
    """Deterministic paired bootstrap CI for sum(A) / sum(B)."""
    n = min(len(a_vals), len(b_vals))
    if n == 0:
        return {"point": None, "ci_low": None, "ci_high": None, "resamples": resamples}
    sum_a = sum(float(a_vals[i]) for i in range(n))
    sum_b = sum(float(b_vals[i]) for i in range(n))
    if sum_b <= 0.0:
        return {"point": None, "ci_low": None, "ci_high": None, "resamples": resamples}
    point = sum_a / sum_b
    if n == 1:
        return {"point": point, "ci_low": point, "ci_high": point, "resamples": resamples}
    av = [float(a_vals[i]) for i in range(n)]
    bv = [float(b_vals[i]) for i in range(n)]
    rng = random.Random(seed)
    randrange = rng.randrange
    samples: List[float] = []
    for _ in range(resamples):
        sa = 0.0
        sb = 0.0
        for _ in range(n):
            idx = randrange(n)
            sa += av[idx]
            sb += bv[idx]
        if sb > 0.0:
            samples.append(sa / sb)
    if not samples:
        return {"point": point, "ci_low": None, "ci_high": None, "resamples": resamples}
    samples.sort()
    alpha = (1.0 - ci_level) / 2.0
    return {
        "point": point,
        "ci_low": _percentile(samples, alpha),
        "ci_high": _percentile(samples, 1.0 - alpha),
        "resamples": resamples,
    }


def compute_arm_metrics(trials: Sequence[Dict[str, Any]], arm_order: Sequence[str]) -> List[Dict[str, Any]]:
    by_arm: Dict[str, List[Dict[str, Any]]] = {a: [] for a in arm_order}
    for t in trials:
        by_arm.setdefault(str(t["arm"]), []).append(t)

    rows: List[Dict[str, Any]] = []
    for arm in list(arm_order) + [a for a in by_arm if a not in arm_order]:
        items = by_arm.get(arm, [])
        n = len(items)
        passed = sum(1 for x in items if x.get("passed"))
        timeouts = sum(1 for x in items if x.get("timed_out"))
        infra_errors = sum(1 for x in items if x.get("infra_error"))
        total_cost = sum(float((x.get("meter_summary") or {}).get("cost_usd", 0.0)) for x in items)
        total_reqs = sum(int((x.get("meter_summary") or {}).get("requests", 0)) for x in items)
        uncached_in = sum(int((x.get("meter_summary") or {}).get("uncached_input_tokens", 0)) for x in items)
        cached_in = sum(int((x.get("meter_summary") or {}).get("cached_input_tokens", 0)) for x in items)
        cache_write = sum(int((x.get("meter_summary") or {}).get("cache_write_tokens", 0)) for x in items)
        output_tok = sum(int((x.get("meter_summary") or {}).get("output_tokens", 0)) for x in items)
        total_in = uncached_in + cached_in + cache_write
        walls = [float(x.get("wall_secs", 0.0)) for x in items]
        rows.append(
            {
                "arm": arm,
                "tasks": n,
                "passed": passed,
                "pass_rate": (passed / n) if n else 0.0,
                "total_cost_usd": total_cost,
                "cost_per_task_usd": (total_cost / n) if n else 0.0,
                "cost_per_solved_usd": (total_cost / passed) if passed else None,
                "total_requests": total_reqs,
                "mean_requests": (total_reqs / n) if n else 0.0,
                "uncached_input_tokens": uncached_in,
                "cached_input_tokens": cached_in,
                "cache_write_tokens": cache_write,
                "total_input_tokens": total_in,
                "output_tokens": output_tok,
                "cache_hit_rate": (cached_in / total_in) if total_in else 0.0,
                "median_wall_secs": statistics.median(walls) if walls else 0.0,
                "mean_wall_secs": (sum(walls) / n) if n else 0.0,
                "timeouts": timeouts,
                "infra_errors": infra_errors,
            }
        )
    return rows


def compute_paired_h2h(
    trials: Sequence[Dict[str, Any]],
    arm_order: Sequence[str],
    *,
    resamples: int = BOOTSTRAP_RESAMPLES,
    ci_level: float = BOOTSTRAP_CI_LEVEL,
    seed: int = BOOTSTRAP_SEED,
) -> List[Dict[str, Any]]:
    if len(arm_order) < 2:
        return []
    primary = arm_order[0]
    by_arm_task: Dict[Tuple[str, str], Dict[str, Any]] = {
        (str(t["arm"]), str(t["task_id"])): t for t in trials
    }
    all_tasks = sorted({str(t["task_id"]) for t in trials})
    comparisons: List[Dict[str, Any]] = []

    for rival in arm_order[1:]:
        paired_tasks = [
            tid
            for tid in all_tasks
            if (primary, tid) in by_arm_task and (rival, tid) in by_arm_task
        ]
        a_pass = [1.0 if by_arm_task[(primary, tid)].get("passed") else 0.0 for tid in paired_tasks]
        b_pass = [1.0 if by_arm_task[(rival, tid)].get("passed") else 0.0 for tid in paired_tasks]
        a_cost = [
            float((by_arm_task[(primary, tid)].get("meter_summary") or {}).get("cost_usd", 0.0))
            for tid in paired_tasks
        ]
        b_cost = [
            float((by_arm_task[(rival, tid)].get("meter_summary") or {}).get("cost_usd", 0.0))
            for tid in paired_tasks
        ]
        a_wall = [float(by_arm_task[(primary, tid)].get("wall_secs", 0.0)) for tid in paired_tasks]
        b_wall = [float(by_arm_task[(rival, tid)].get("wall_secs", 0.0)) for tid in paired_tasks]

        wins = sum(1 for a, b in zip(a_pass, b_pass) if a > b)
        losses = sum(1 for a, b in zip(a_pass, b_pass) if a < b)
        both_pass = sum(1 for a, b in zip(a_pass, b_pass) if a == 1.0 and b == 1.0)
        both_fail = sum(1 for a, b in zip(a_pass, b_pass) if a == 0.0 and b == 0.0)

        pass_diff_ci = bootstrap_paired_diff(
            a_pass, b_pass, resamples=resamples, ci_level=ci_level, seed=seed
        )
        cost_diff_ci = bootstrap_paired_diff(
            a_cost, b_cost, resamples=resamples, ci_level=ci_level, seed=seed + 1
        )
        cost_ratio_ci = bootstrap_paired_ratio(
            a_cost, b_cost, resamples=resamples, ci_level=ci_level, seed=seed + 2
        )
        wall_ratio_ci = bootstrap_paired_ratio(
            a_wall, b_wall, resamples=resamples, ci_level=ci_level, seed=seed + 3
        )
        comparisons.append(
            {
                "primary": primary,
                "rival": rival,
                "paired_tasks": len(paired_tasks),
                "wins": wins,
                "ties_pass": both_pass,
                "ties_fail": both_fail,
                "losses": losses,
                "pass_rate_delta": pass_diff_ci,
                "cost_delta_usd": cost_diff_ci,
                "cost_ratio": cost_ratio_ci,
                "wall_ratio": wall_ratio_ci,
            }
        )
    return comparisons


def _read_jsonl(path: Path) -> List[Dict[str, Any]]:
    if not path.is_file():
        return []
    out: List[Dict[str, Any]] = []
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        s = line.strip()
        if not s:
            continue
        try:
            obj = json.loads(s)
            if isinstance(obj, dict):
                out.append(obj)
        except json.JSONDecodeError:
            out.append({"_parse_error": True})
    return out


def _scan_files_for_secrets(
    out_dir: Path,
    known_secrets: Sequence[str],
    exclude_names: Iterable[str] = ("audit.json",),
) -> List[str]:
    violations: List[str] = []
    excluded = set(exclude_names)
    masked_secrets = [s for s in known_secrets if s and len(s) >= 8]

    for file_path in sorted(out_dir.rglob("*")):
        if not file_path.is_file() or file_path.name in excluded:
            continue
        rel = file_path.relative_to(out_dir).as_posix()
        try:
            text = file_path.read_text(encoding="utf-8", errors="replace")
        except Exception:
            continue
        for lineno, line in enumerate(text.splitlines(), start=1):
            for idx, sec in enumerate(masked_secrets):
                if sec in line:
                    violations.append(f"{rel}:{lineno}: leaked runtime secret #{idx + 1}")
            for label, pat in _SECRET_PATTERNS:
                if pat.search(line):
                    violations.append(f"{rel}:{lineno}: matched {label}")
    return violations


def run_integrity_audit(
    *,
    out_dir: Path,
    trials: Sequence[Dict[str, Any]],
    expected_arms: Sequence[str],
    expected_tasks: Sequence[str],
    expected_model: Optional[str],
    expected_effort: Optional[str],
    known_secrets: Sequence[str] = (),
) -> Dict[str, Any]:
    """Run the 5-point automated integrity audit."""
    requests_log = _read_jsonl(out_dir / "meter-requests.jsonl")
    norm_effort = (
        expected_effort.strip().lower()
        if isinstance(expected_effort, str) and expected_effort.strip()
        else None
    )
    if norm_effort == "default":
        norm_effort = None

    # 1. 100% HTTP 200 with complete usage metering
    http_violations: List[str] = []
    if trials and not requests_log:
        http_violations.append("no requests recorded in meter-requests.jsonl")
    for rec in requests_log:
        if rec.get("_parse_error"):
            http_violations.append("corrupt JSON line in meter-requests.jsonl")
            continue
        status = rec.get("status")
        if status != 200:
            http_violations.append(
                f"seq={rec.get('seq')} trial={rec.get('trial_id')} status={status} error={rec.get('error_type')}"
            )
        elif rec.get("usage_missing") is True or rec.get("cost_source") == "usage_missing":
            http_violations.append(
                f"seq={rec.get('seq')} trial={rec.get('trial_id')} status=200 usage_missing=True"
            )
    for t in trials:
        ms = t.get("meter_summary") or {}
        if int(ms.get("requests", 0)) < 1:
            http_violations.append(f"trial={t.get('trial_id')} made 0 metered requests")
        if int(ms.get("usage_missing_count", 0)) > 0:
            http_violations.append(
                f"trial={t.get('trial_id')} recorded {int(ms['usage_missing_count'])} HTTP 200 request(s) with usage_missing=True"
            )
    check_http_200 = {
        "name": "http_200_only",
        "passed": len(http_violations) == 0,
        "details": f"{len(requests_log)} requests inspected; {len(http_violations)} non-200/missing-usage",
        "violations": http_violations[:50],
    }

    # 2. Model & effort parity
    parity_violations: List[str] = []
    arm_models: Dict[str, set] = {a: set() for a in expected_arms}
    arm_efforts: Dict[str, set] = {a: set() for a in expected_arms}
    for rec in requests_log:
        if rec.get("_parse_error"):
            continue
        arm = str(rec.get("arm") or "unknown")
        req_model = rec.get("model")
        req_effort = rec.get("effort")
        if isinstance(req_effort, str):
            req_effort_norm: Optional[str] = req_effort.strip().lower() or None
        else:
            req_effort_norm = None
        arm_models.setdefault(arm, set()).add(req_model)
        arm_efforts.setdefault(arm, set()).add(req_effort_norm)

        if expected_model and req_model != expected_model:
            parity_violations.append(
                f"seq={rec.get('seq')} arm={arm} model={req_model!r} != expected {expected_model!r}"
            )
        if norm_effort is not None and req_effort_norm != norm_effort:
            parity_violations.append(
                f"seq={rec.get('seq')} arm={arm} effort={req_effort_norm!r} != expected {norm_effort!r}"
            )

    active_arms = [a for a in expected_arms if arm_models.get(a)]
    if len(active_arms) >= 2:
        ref_arm = active_arms[0]
        for other in active_arms[1:]:
            if arm_models[other] != arm_models[ref_arm]:
                parity_violations.append(
                    f"model mismatch across arms: {ref_arm}={sorted(map(str, arm_models[ref_arm]))} "
                    f"vs {other}={sorted(map(str, arm_models[other]))}"
                )
            if arm_efforts[other] != arm_efforts[ref_arm]:
                parity_violations.append(
                    f"effort mismatch across arms: {ref_arm}={sorted(map(str, arm_efforts[ref_arm]))} "
                    f"vs {other}={sorted(map(str, arm_efforts[other]))}"
                )
    check_parity = {
        "name": "model_effort_parity",
        "passed": len(parity_violations) == 0,
        "details": (
            f"expected model={expected_model!r}, effort={norm_effort!r}; "
            f"{len(parity_violations)} parity violation(s)"
        ),
        "violations": parity_violations[:50],
    }

    # 3. Zero secret leaks & zero prompt/auth fields in meter logs
    secret_violations = _scan_files_for_secrets(out_dir, known_secrets)
    for idx, rec in enumerate(requests_log, start=1):
        bad_keys = sorted(set(rec.keys()) & _FORBIDDEN_REQUEST_LOG_KEYS)
        if bad_keys:
            secret_violations.append(
                f"meter-requests.jsonl:{idx}: forbidden unsanitized key(s): {bad_keys}"
            )
    check_secrets = {
        "name": "zero_secret_leaks",
        "passed": len(secret_violations) == 0,
        "details": f"{len(secret_violations)} secret or unsanitized-payload violation(s)",
        "violations": secret_violations[:50],
    }

    # 4. Zero test or post-exit leaks
    leak_violations: List[str] = []
    for t in trials:
        tid = t.get("trial_id")
        if not t.get("pre_agent_leak_check_passed", False):
            leak_violations.append(f"trial={tid}: pre-agent container leak check failed")
        if not t.get("tests_injected_after_revoke", False):
            leak_violations.append(f"trial={tid}: tests were not strictly injected after token revocation")
        ms = t.get("meter_summary") or {}
        post_exit = int(ms.get("post_exit_attempts", 0))
        if post_exit > 0:
            leak_violations.append(f"trial={tid}: {post_exit} post-exit API attempt(s) after token revoke")
    for rec in requests_log:
        if rec.get("error_type") == "trial_revoked":
            leak_violations.append(
                f"seq={rec.get('seq')} trial={rec.get('trial_id')}: post-revocation request attempted"
            )
    check_leaks = {
        "name": "zero_test_or_post_exit_leaks",
        "passed": len(leak_violations) == 0,
        "details": f"{len(trials)} trial(s) checked; {len(leak_violations)} leak violation(s)",
        "violations": leak_violations[:50],
    }

    # 5. Paired completeness
    comp_violations: List[str] = []
    expected_cells = [(arm, task) for task in expected_tasks for arm in expected_arms]
    seen_counts: Dict[Tuple[str, str], int] = {}
    for t in trials:
        cell = (str(t.get("arm")), str(t.get("task_id")))
        seen_counts[cell] = seen_counts.get(cell, 0) + 1
        if t.get("infra_error"):
            comp_violations.append(f"trial={t.get('trial_id')}: infra_error={t.get('infra_error')}")
    for arm, task in expected_cells:
        cnt = seen_counts.get((arm, task), 0)
        if cnt == 0:
            comp_violations.append(f"missing trial cell ({arm}, {task})")
        elif cnt > 1:
            comp_violations.append(f"duplicate trial cell ({arm}, {task}) count={cnt}")
    check_completeness = {
        "name": "paired_completeness",
        "passed": len(comp_violations) == 0 and len(expected_cells) > 0,
        "details": (
            f"{len(trials)}/{len(expected_cells)} expected (arm, task) cell(s) complete; "
            f"{len(comp_violations)} issue(s)"
        ),
        "violations": comp_violations[:50],
    }

    checks = [
        check_http_200,
        check_parity,
        check_secrets,
        check_leaks,
        check_completeness,
    ]
    return {
        "all_passed": all(c["passed"] for c in checks),
        "checks": checks,
    }


def write_per_trial_csv(path: Path, trials: Sequence[Dict[str, Any]]) -> None:
    fieldnames = [
        "trial_id",
        "task_id",
        "arm",
        "passed",
        "reward",
        "cost_usd",
        "requests",
        "http_200",
        "non_200",
        "post_exit_attempts",
        "uncached_input_tokens",
        "cached_input_tokens",
        "cache_write_tokens",
        "output_tokens",
        "reasoning_tokens",
        "cache_hit_rate",
        "wall_secs",
        "agent_exit_code",
        "verify_exit_code",
        "timed_out",
        "infra_error",
    ]
    with path.open("w", encoding="utf-8", newline="") as fh:
        writer = csv.DictWriter(fh, fieldnames=fieldnames)
        writer.writeheader()
        for t in trials:
            ms = t.get("meter_summary") or {}
            uncached = int(ms.get("uncached_input_tokens", 0))
            cached = int(ms.get("cached_input_tokens", 0))
            write = int(ms.get("cache_write_tokens", 0))
            total_in = uncached + cached + write
            writer.writerow(
                {
                    "trial_id": t.get("trial_id"),
                    "task_id": t.get("task_id"),
                    "arm": t.get("arm"),
                    "passed": bool(t.get("passed", False)),
                    "reward": t.get("reward", 0.0),
                    "cost_usd": f"{float(ms.get('cost_usd', 0.0)):.6f}",
                    "requests": int(ms.get("requests", 0)),
                    "http_200": int(ms.get("http_200", 0)),
                    "non_200": int(ms.get("non_200", 0)),
                    "post_exit_attempts": int(ms.get("post_exit_attempts", 0)),
                    "uncached_input_tokens": uncached,
                    "cached_input_tokens": cached,
                    "cache_write_tokens": write,
                    "output_tokens": int(ms.get("output_tokens", 0)),
                    "reasoning_tokens": int(ms.get("reasoning_tokens", 0)),
                    "cache_hit_rate": f"{(cached / total_in):.4f}" if total_in else "0.0000",
                    "wall_secs": f"{float(t.get('wall_secs', 0.0)):.3f}",
                    "agent_exit_code": t.get("agent_exit_code"),
                    "verify_exit_code": t.get("verify_exit_code"),
                    "timed_out": bool(t.get("timed_out", False)),
                    "infra_error": t.get("infra_error") or "",
                }
            )


def _fmt_usd(val: Optional[float]) -> str:
    if val is None:
        return "N/A"
    return f"${val:.4f}"


def _fmt_ci_pp(ci: Dict[str, Optional[float]]) -> str:
    if ci.get("point") is None:
        return "N/A"
    p = float(ci["point"]) * 100.0
    lo = float(ci["ci_low"]) * 100.0 if ci.get("ci_low") is not None else p
    hi = float(ci["ci_high"]) * 100.0 if ci.get("ci_high") is not None else p
    return f"{p:+.1f} pp (90% CI [{lo:+.1f}, {hi:+.1f}])"


def _fmt_ci_ratio(ci: Dict[str, Optional[float]]) -> str:
    if ci.get("point") is None:
        return "N/A"
    p = float(ci["point"])
    lo = ci.get("ci_low")
    hi = ci.get("ci_high")
    if lo is None or hi is None:
        return f"{p:.3f}x"
    return f"{p:.3f}x (90% CI [{lo:.3f}x, {hi:.3f}x])"


def render_scorecard_markdown(
    *,
    manifest: Dict[str, Any],
    arm_metrics: Sequence[Dict[str, Any]],
    h2h: Sequence[Dict[str, Any]],
    audit: Dict[str, Any],
    trials: Sequence[Dict[str, Any]],
) -> str:
    lines: List[str] = []
    lines.append("# Reproducible Evaluation Scorecard")
    lines.append("")
    lines.append(
        f"- **Model**: `{manifest.get('model')}` | **Wire**: `{manifest.get('wire_api')}` "
        f"| **Effort**: `{manifest.get('effort') or 'default'}` | **Offline**: `{manifest.get('offline')}` "
        f"| **Mock upstream**: `{manifest.get('mock_upstream')}`"
    )
    price_info = manifest.get("prices")
    if isinstance(price_info, dict):
        lines.append(
            f"- **Pricing (USD/1M)**: in=`{price_info.get('input_per_m')}`, "
            f"cached=`{price_info.get('cached_per_m')}`, out=`{price_info.get('output_per_m')}` "
            f"(`{price_info.get('source')}`)"
        )
    lines.append(
        f"- **Integrity Audit**: **{'PASS (5/5)' if audit.get('all_passed') else 'FAIL'}** "
        f"| **Run UTC**: `{manifest.get('started_at_utc')}`"
    )
    lines.append("")

    lines.append("## Per-Arm Metrics")
    lines.append("")
    lines.append(
        "| Arm | Passed | Pass % | Total USD | USD/Task | USD/Solved | Reqs (Mean) | Cache Hit % | Output Tok | Median Wall | Timeouts |"
    )
    lines.append(
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    )
    for m in arm_metrics:
        lines.append(
            f"| `{m['arm']}` | {m['passed']}/{m['tasks']} | {m['pass_rate']*100:.1f}% "
            f"| {_fmt_usd(m['total_cost_usd'])} | {_fmt_usd(m['cost_per_task_usd'])} "
            f"| {_fmt_usd(m['cost_per_solved_usd'])} | {m['total_requests']} ({m['mean_requests']:.1f}) "
            f"| {m['cache_hit_rate']*100:.1f}% | {m['output_tokens']:,} "
            f"| {m['median_wall_secs']:.1f}s | {m['timeouts']} |"
        )
    lines.append("")

    lines.append("## Paired Head-to-Head (10,000-Resample 90% Bootstrap CI)")
    lines.append("")
    if not h2h:
        lines.append("_Single-arm run. Pass `--vs <rival>` (e.g. `--vs codex`) for paired head-to-head comparison._")
        lines.append("")
    else:
        lines.append(
            "| Matchup | N | W-T(pass/fail)-L | Pass Delta | Cost Ratio | Wall Ratio |"
        )
        lines.append("| --- | ---: | :---: | --- | --- | --- |")
        for row in h2h:
            wtl = f"{row['wins']}-{row['ties_pass']}/{row['ties_fail']}-{row['losses']}"
            lines.append(
                f"| `{row['primary']}` vs `{row['rival']}` | {row['paired_tasks']} | {wtl} "
                f"| {_fmt_ci_pp(row['pass_rate_delta'])} | {_fmt_ci_ratio(row['cost_ratio'])} "
                f"| {_fmt_ci_ratio(row['wall_ratio'])} |"
            )
        lines.append("")

    lines.append("## 5-Point Automated Integrity Audit")
    lines.append("")
    lines.append("| # | Check | Result | Details |")
    lines.append("| ---: | --- | :---: | --- |")
    for idx, chk in enumerate(audit.get("checks", []), start=1):
        badge = "PASS" if chk.get("passed") else "FAIL"
        lines.append(f"| {idx} | `{chk['name']}` | **{badge}** | {chk.get('details', '')} |")
    lines.append("")

    lines.append("## Per-Task Results")
    lines.append("")
    arm_names = [m["arm"] for m in arm_metrics]
    task_ids = sorted({str(t["task_id"]) for t in trials})
    lookup = {(str(t["arm"]), str(t["task_id"])): t for t in trials}
    header = "| Task | " + " | ".join(f"`{a}`" for a in arm_names) + " |"
    sep = "| --- | " + " | ".join("---" for _ in arm_names) + " |"
    lines.append(header)
    lines.append(sep)
    for tid in task_ids:
        cells = []
        for a in arm_names:
            t = lookup.get((a, tid))
            if t is None:
                cells.append("MISSING")
            else:
                ms = t.get("meter_summary") or {}
                cost = float(ms.get("cost_usd", 0.0))
                wall = float(t.get("wall_secs", 0.0))
                tag = "PASS" if t.get("passed") else ("TIMEOUT" if t.get("timed_out") else "FAIL")
                if t.get("infra_error"):
                    tag = "ERR"
                cells.append(f"{tag} (${cost:.4f}, {wall:.1f}s)")
        lines.append(f"| `{tid}` | " + " | ".join(cells) + " |")
    lines.append("")
    return "\n".join(lines)


def emit_scorecard_bundle(
    *,
    out_dir: Path,
    manifest: Dict[str, Any],
    trials: Sequence[Dict[str, Any]],
    expected_arms: Sequence[str],
    expected_tasks: Sequence[str],
    known_secrets: Sequence[str] = (),
) -> Dict[str, Any]:
    """Write manifest.json, per-trial.csv, audit.json, and SCORECARD.md into `out_dir`."""
    out_dir.mkdir(parents=True, exist_ok=True)
    manifest_path = out_dir / "manifest.json"
    csv_path = out_dir / "per-trial.csv"
    audit_path = out_dir / "audit.json"
    md_path = out_dir / "SCORECARD.md"

    manifest_path.write_text(
        json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    write_per_trial_csv(csv_path, trials)

    arm_metrics = compute_arm_metrics(trials, expected_arms)
    h2h = compute_paired_h2h(trials, expected_arms)
    audit = run_integrity_audit(
        out_dir=out_dir,
        trials=trials,
        expected_arms=expected_arms,
        expected_tasks=expected_tasks,
        expected_model=manifest.get("model"),
        expected_effort=manifest.get("effort"),
        known_secrets=known_secrets,
    )

    md_text = render_scorecard_markdown(
        manifest=manifest,
        arm_metrics=arm_metrics,
        h2h=h2h,
        audit=audit,
        trials=trials,
    )
    md_path.write_text(md_text, encoding="utf-8")

    # Re-scan SCORECARD.md as well so secret leak guarantee covers every emitted file.
    extra_secret_hits = _scan_files_for_secrets(
        out_dir, known_secrets, exclude_names=("audit.json",)
    )
    if extra_secret_hits:
        for chk in audit["checks"]:
            if chk["name"] == "zero_secret_leaks":
                merged = sorted(set(chk["violations"]) | set(extra_secret_hits))
                chk["violations"] = merged[:50]
                chk["passed"] = False
                chk["details"] = f"{len(merged)} secret or unsanitized-payload violation(s)"
        audit["all_passed"] = all(c["passed"] for c in audit["checks"])
        md_path.write_text(
            render_scorecard_markdown(
                manifest=manifest,
                arm_metrics=arm_metrics,
                h2h=h2h,
                audit=audit,
                trials=trials,
            ),
            encoding="utf-8",
        )

    audit_path.write_text(
        json.dumps(audit, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    return audit
