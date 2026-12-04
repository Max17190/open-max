#!/usr/bin/env python3
"""CLI entrypoint for the zero-secrets, one-command reproducible eval harness."""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import os
from pathlib import Path
import platform
import secrets
import subprocess
import sys
from typing import Dict, List, Optional, Sequence, Tuple

# Support direct execution (`python3 evals/repro/cli.py`) as well as `-m evals.repro.cli`.
_REPO_ROOT = Path(__file__).resolve().parents[2]
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))

from evals.repro import __version__
from evals.repro.adapters import resolve_arms, validate_arm_effort
from evals.repro.meter import MeterProxy, MockUpstreamServer, normalize_wire_api
from evals.repro.prices import normalize_model_name, require_price_for_run
from evals.repro.runner import run_eval_suite
from evals.repro.scorecard import emit_scorecard_bundle
from evals.repro.tasks import discover_tasks
from evals.repro.tools import PINNED_OPENMAX_TAG, detect_linux_arch

UPSTREAM_PRESETS: Dict[str, Dict[str, str]] = {
    "openai": {
        "base_url": "https://api.openai.com/v1",
        "api_key_env": "OPENAI_API_KEY",
        "wire_api": "responses",
    },
    "anthropic": {
        "base_url": "https://api.anthropic.com/v1",
        "api_key_env": "ANTHROPIC_API_KEY",
        "wire_api": "anthropic",
    },
    "openrouter": {
        "base_url": "https://openrouter.ai/api/v1",
        "api_key_env": "OPENROUTER_API_KEY",
        "wire_api": "chat",
    },
    "deepseek": {
        "base_url": "https://api.deepseek.com/v1",
        "api_key_env": "DEEPSEEK_API_KEY",
        "wire_api": "chat",
    },
    "custom": {
        "base_url": "",
        "api_key_env": "OPENAI_API_KEY",
        "wire_api": "chat",
    },
}


def infer_upstream_and_wire(
    model: str,
    upstream: Optional[str],
    base_url: Optional[str],
    wire_api: Optional[str],
    api_key_env: Optional[str],
) -> Tuple[str, str, str, str]:
    """Resolve (upstream_name, base_url, wire_api, api_key_env) deterministically."""
    norm = normalize_model_name(model)
    if upstream:
        up = upstream.strip().lower()
        if up not in UPSTREAM_PRESETS:
            raise ValueError(
                f"unknown --upstream {upstream!r}: expected one of {sorted(UPSTREAM_PRESETS)}"
            )
    elif base_url:
        low_url = base_url.lower()
        if "anthropic.com" in low_url:
            up = "anthropic"
        elif "openrouter.ai" in low_url:
            up = "openrouter"
        elif "deepseek.com" in low_url:
            up = "deepseek"
        elif "openai.com" in low_url:
            up = "openai"
        else:
            up = "custom"
    else:
        if norm.startswith("claude"):
            up = "anthropic"
        elif norm.startswith("deepseek"):
            up = "deepseek"
        elif norm.startswith("glm"):
            up = "openrouter"
        else:
            up = "openai"

    preset = UPSTREAM_PRESETS[up]
    resolved_base_url = (base_url or preset["base_url"]).strip()
    resolved_wire = normalize_wire_api(wire_api or preset["wire_api"])
    resolved_key_env = (api_key_env or preset["api_key_env"]).strip()
    return up, resolved_base_url, resolved_wire, resolved_key_env


def _docker_version() -> str:
    try:
        proc = subprocess.run(
            ["docker", "--version"],
            capture_output=True,
            text=True,
            timeout=5,
            check=False,
        )
        return proc.stdout.strip() or proc.stderr.strip() or "unknown"
    except Exception:
        return "unknown"


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        prog="repro-eval.sh",
        description="Zero-secrets, one-command reproducible eval harness for Open Max and rivals.",
    )
    p.add_argument(
        "--model",
        default="gpt-6.1",
        help="Model ID sent by every arm (default: gpt-6.1).",
    )
    p.add_argument(
        "--wire-api",
        choices=("responses", "chat", "chat_completions", "anthropic"),
        default=None,
        help="Wire protocol (default: auto-inferred from --upstream/--model).",
    )
    p.add_argument(
        "--upstream",
        choices=tuple(UPSTREAM_PRESETS.keys()),
        default=None,
        help="Upstream provider preset (openai, anthropic, openrouter, deepseek, custom).",
    )
    p.add_argument(
        "--base-url",
        default=None,
        help="Explicit upstream API base URL (overrides --upstream preset).",
    )
    p.add_argument(
        "--api-key-env",
        default=None,
        help="Host env var holding the upstream API key (never enters containers).",
    )
    p.add_argument(
        "--effort",
        default=None,
        help="Reasoning effort (default, none, minimal, low, medium, high, xhigh, max).",
    )
    p.add_argument(
        "--tasks",
        default="smoke",
        help="Task directory, single task dir, or 'smoke' (default: smoke).",
    )
    p.add_argument(
        "--task-filter",
        default=None,
        help="Glob or regex filter applied to task IDs.",
    )
    p.add_argument(
        "--limit",
        type=int,
        default=None,
        help="Run only the first N matched tasks.",
    )
    p.add_argument(
        "--vs",
        action="append",
        default=[],
        help="Rival arm(s) to compare (codex, pi, opencode, claude, optional @ver, or custom .json / inline JSON). Repeatable or comma-separated.",
    )
    p.add_argument(
        "--openmax",
        default=PINNED_OPENMAX_TAG,
        help=f"Open Max release tag (default: {PINNED_OPENMAX_TAG}) or 'local:/path/to/openmax'.",
    )
    p.add_argument(
        "--prices",
        default=None,
        help="Override USD/1M pricing as 'in,cached,out' or 'in,cached,out,write'.",
    )
    p.add_argument(
        "--cap-usd",
        type=float,
        default=25.0,
        help="Hard spend cap in USD (proxy returns HTTP 402 once reached; 0 disables; default: 25.0).",
    )
    p.add_argument(
        "--concurrency",
        type=int,
        default=2,
        help="Maximum parallel Docker trials (default: 2).",
    )
    p.add_argument(
        "--timeout",
        type=int,
        default=300,
        help="Host-enforced wall timeout per trial in seconds (default: 300).",
    )
    p.add_argument(
        "--offline",
        action="store_true",
        help="Run agent containers on --internal Docker networks (zero internet egress; loopback meter only).",
    )
    p.add_argument(
        "--out",
        default=None,
        help="Output directory for SCORECARD.md, per-trial.csv, audit.json, manifest.json (default: eval-out/<utc>).",
    )
    p.add_argument(
        "--strict-audit",
        action="store_true",
        help="Exit non-zero if any of the 5 integrity audit checks fails.",
    )
    p.add_argument(
        "--mock-upstream",
        action="store_true",
        help="Run against a local scripted SSE upstream server ($0.00 offline E2E verification).",
    )
    return p


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    if args.concurrency < 1:
        parser.error("--concurrency must be >= 1")
    if args.timeout < 1:
        parser.error("--timeout must be >= 1")
    if args.cap_usd < 0:
        parser.error("--cap-usd must be >= 0")

    started_utc = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    out_dir = (
        Path(args.out).expanduser().resolve()
        if args.out
        else (_REPO_ROOT / "eval-out" / datetime.now(timezone.utc).strftime("%Y%m%d-%H%M%S")).resolve()
    )
    cache_dir = (_REPO_ROOT / ".eval-cache").resolve()

    upstream_name, base_url, wire_api, api_key_env = infer_upstream_and_wire(
        model=args.model,
        upstream=args.upstream,
        base_url=args.base_url,
        wire_api=args.wire_api,
        api_key_env=args.api_key_env,
    )

    try:
        price = require_price_for_run(
            args.model,
            override=args.prices,
            allow_unpriced=bool(args.mock_upstream),
        )
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    if not args.mock_upstream and not base_url:
        parser.error("--base-url is required when --upstream=custom without --mock-upstream")

    tasks = discover_tasks(
        args.tasks,
        repo_root=_REPO_ROOT,
        task_filter=args.task_filter,
        limit=args.limit,
    )
    arms = resolve_arms(
        openmax_spec=args.openmax,
        vs_specs=args.vs,
        cache_dir=cache_dir,
        offline=args.offline,
    )

    for arm in arms:
        try:
            validate_arm_effort(arm, wire_api, args.effort)
        except ValueError as exc:
            print(f"error: {exc}", file=sys.stderr)
            return 1

    mock_server: Optional[MockUpstreamServer] = None
    if args.mock_upstream:
        mock_key = f"mock-upstream-{secrets.token_hex(16)}"
        mock_server = MockUpstreamServer(expected_api_key=mock_key)
        mock_server.start()
        upstream_url = mock_server.base_url
        upstream_api_key = mock_key
        upstream_name = "mock"
    else:
        upstream_url = base_url
        upstream_api_key = os.environ.get(api_key_env, "").strip()
        if not upstream_api_key:
            print(
                f"error: host environment variable {api_key_env} is not set "
                f"(pass --api-key-env <VAR> or use --mock-upstream for $0.00 E2E)",
                file=sys.stderr,
            )
            return 1

    out_dir.mkdir(parents=True, exist_ok=True)
    cap_usd = args.cap_usd if args.cap_usd > 0 else None
    meter = MeterProxy(
        upstream_base_url=upstream_url,
        upstream_api_key=upstream_api_key,
        out_dir=out_dir,
        wire_api=wire_api,
        price=price,
        price_override=args.prices,
        cap_usd=cap_usd,
        bind_host="0.0.0.0",
        bind_port=0,
        require_price=not args.mock_upstream,
    )

    def _log(msg: str) -> None:
        print(msg, file=sys.stderr, flush=True)

    _log(
        f"[repro-eval] arms={[a.name for a in arms]} tasks={len(tasks)} "
        f"model={args.model} wire={wire_api} effort={args.effort or 'default'} "
        f"offline={args.offline} mock={args.mock_upstream} out={out_dir}"
    )

    try:
        meter.start()
        trial_results = run_eval_suite(
            tasks=tasks,
            arms=arms,
            meter=meter,
            out_dir=out_dir,
            model=args.model,
            wire_api=wire_api,
            effort=args.effort,
            timeout_secs=args.timeout,
            concurrency=args.concurrency,
            offline=args.offline,
            progress_cb=_log,
        )
        known_secrets = meter.active_secrets()
    finally:
        meter.stop()
        if mock_server is not None:
            mock_server.stop()

    manifest = {
        "harness_version": __version__,
        "started_at_utc": started_utc,
        "finished_at_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "host": {
            "platform": sys.platform,
            "os": platform.platform(),
            "arch": detect_linux_arch(),
            "python": platform.python_version(),
            "docker": _docker_version(),
        },
        "model": args.model,
        "wire_api": wire_api,
        "upstream": upstream_name,
        "upstream_base_url": "<mock-local>" if args.mock_upstream else upstream_url,
        "api_key_env": None if args.mock_upstream else api_key_env,
        "effort": args.effort,
        "offline": bool(args.offline),
        "mock_upstream": bool(args.mock_upstream),
        "cap_usd": cap_usd,
        "concurrency": args.concurrency,
        "timeout_secs": args.timeout,
        "prices": price.to_dict() if price is not None else None,
        "arms": [a.to_manifest_dict() for a in arms],
        "tasks": [t.to_manifest_dict() for t in tasks],
    }

    audit = emit_scorecard_bundle(
        out_dir=out_dir,
        manifest=manifest,
        trials=[r.to_dict() for r in trial_results],
        expected_arms=[a.name for a in arms],
        expected_tasks=[t.task_id for t in tasks],
        known_secrets=known_secrets,
    )

    _log(
        f"[repro-eval] done: audit={'PASS (5/5)' if audit['all_passed'] else 'FAIL'} "
        f"total_usd=${meter.total_cost_usd:.4f} scorecard={out_dir / 'SCORECARD.md'}"
    )
    if args.strict_audit and not audit["all_passed"]:
        for chk in audit["checks"]:
            if not chk["passed"]:
                _log(f"[audit FAIL] {chk['name']}: {chk['details']} -> {chk['violations'][:3]}")
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
