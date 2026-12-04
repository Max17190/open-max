"""Pure-stdlib unit test suite for evals/repro."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
import contextlib
import hashlib
import http.client
import http.server
import io
import json
import os
from pathlib import Path
import socket
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import unittest
from unittest import mock

_REPO_ROOT = Path(__file__).resolve().parents[2]
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))

from evals.repro.adapters import (
    ArmSpec,
    build_arm_invocation,
    load_custom_arm,
    resolve_arms,
    split_vs_spec,
    trial_base_url,
    validate_arm_effort,
)
from evals.repro.cli import infer_upstream_and_wire, main as cli_main
from evals.repro.meter import (
    DEFAULT_RESERVE_OUTPUT_TOKENS,
    MeterProxy,
    MockUpstreamServer,
    _TRIAL_PATH_RE,
    _estimate_request_reserve_usd,
)
from evals.repro.prices import (
    compute_cost_usd,
    parse_price_override,
    require_price_for_run,
    resolve_price,
)
from evals.repro.runner import (
    _CleanupRegistry,
    _PROTECTED_VERIFIER_BINARIES,
    _assert_no_tampered_verifier_binaries,
    _assert_single_container_process,
    _assert_volume_archive_no_tampered_binaries,
    _compute_verification_outcome,
    _copy_minimal_workspace,
    _count_container_processes,
    _export_container_dir_tar,
    _inspect_volume_mounts,
    _prepare_fresh_verifier,
    _prepare_verifier_dirs,
    _restore_volume_archive,
    _run_single_trial,
    _stop_container,
    make_trial_id,
)
from evals.repro.scorecard import (
    bootstrap_paired_diff,
    bootstrap_paired_ratio,
    compute_paired_h2h,
    emit_scorecard_bundle,
    run_integrity_audit,
)
from evals.repro.tasks import (
    TaskLeakError,
    TaskSpec,
    assert_no_forbidden_files,
    discover_tasks,
    load_task,
    parse_toml,
    stage_agent_build_context,
    validate_and_stage_workspace,
    validate_dockerfile_no_forbidden_refs,
)
from evals.repro.tools import (
    ChecksumVerificationError,
    ToolArtifact,
    build_rival_install_script,
    detect_linux_arch,
    parse_sha256_sum,
    resolve_openmax,
    resolve_rival,
    sha256_file,
    verify_file_against_sha256_sum,
)


def _http_post(
    port: int,
    path: str,
    body: dict,
    headers: dict,
) -> tuple[int, bytes]:
    raw = json.dumps(body).encode("utf-8")
    req_headers = {"Content-Type": "application/json", "Content-Length": str(len(raw))}
    req_headers.update(headers)
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=15)
    try:
        conn.request("POST", path, body=raw, headers=req_headers)
        resp = conn.getresponse()
        return resp.status, resp.read()
    finally:
        conn.close()


def _http_get(port: int, path: str, headers: dict) -> tuple[int, bytes]:
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=15)
    try:
        conn.request("GET", path, headers=headers)
        resp = conn.getresponse()
        return resp.status, resp.read()
    finally:
        conn.close()


class TestPrices(unittest.TestCase):
    def test_builtin_price_table_and_prefix_resolution(self) -> None:
        for model in (
            "gpt-6.2",
            "openai/gpt-6.1-sol",
            "gpt-6-luna",
            "gpt-5.4",
            "anthropic/claude-opus-5-5",
            "claude-sonnet-4-6",
            "deepseek-ai/DeepSeek-V4.1-Flash",
            "nvidia/GLM-5.3-Flash",
        ):
            p = resolve_price(model)
            self.assertIsNotNone(p, f"missing builtin price for {model}")
            self.assertGreater(p.input_per_m, 0.0)
            self.assertGreater(p.output_per_m, 0.0)

    def test_price_override_and_cost_math(self) -> None:
        p3 = parse_price_override("2.0, 0.2, 10.0")
        self.assertIsNone(p3.cache_write_per_m)
        cost = compute_cost_usd(p3, uncached_input_tokens=500_000, cached_input_tokens=1_000_000, output_tokens=100_000)
        self.assertAlmostEqual(cost, 1.0 + 0.2 + 1.0, places=6)

        p4 = parse_price_override("3.0,0.3,15.0,3.75")
        self.assertEqual(p4.cache_write_per_m, 3.75)
        cost4 = compute_cost_usd(
            p4,
            uncached_input_tokens=1_000_000,
            cached_input_tokens=1_000_000,
            output_tokens=1_000_000,
            cache_write_tokens=1_000_000,
        )
        self.assertAlmostEqual(cost4, 3.0 + 0.3 + 15.0 + 3.75, places=6)

        for bad in ("1,2", "1,2,3,4,5", "-1,0.1,2", "nan,0.1,2", "abc,0.1,2"):
            with self.assertRaises(ValueError):
                parse_price_override(bad)


class TestMeterProxy(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.out_dir = Path(self.tmp.name)
        self.real_secret = "sk-real-upstream-secret-canary-9876543210abcdef"
        self.mock = MockUpstreamServer(expected_api_key=self.real_secret)
        self.mock.start()

    def tearDown(self) -> None:
        self.mock.stop()
        self.tmp.cleanup()

    def test_all_three_wires_and_stream_options_injection(self) -> None:
        price = parse_price_override("2.0,0.2,10.0,2.5")
        with MeterProxy(
            upstream_base_url=self.mock.base_url,
            upstream_api_key=self.real_secret,
            out_dir=self.out_dir,
            wire_api="responses",
            price=price,
        ) as meter:
            # Register 3 trials via HTTP admin API.
            self.assertEqual(len(meter.admin_token), 64)
            admin_hdr = {"Authorization": f"Bearer {meter.admin_token}"}

            tokens = {}
            for tid in ("t-resp", "t-chat", "t-anth"):
                st, raw = _http_post(
                    meter.port,
                    "/admin/trials",
                    {"trial_id": tid, "arm": "openmax", "task_id": "task-1"},
                    admin_hdr,
                )
                self.assertEqual(st, 201)
                tok = json.loads(raw)["trial_token"]
                self.assertEqual(len(tok), 64)
                tokens[tid] = tok

            canary_prompt = "CANARY_PROMPT_NEVER_LOGGED_01928374"

            # 1. OpenAI Responses API
            st, body = _http_post(
                meter.port,
                "/t/t-resp/v1/responses",
                {
                    "model": "gpt-6.1",
                    "stream": True,
                    "reasoning": {"effort": "high"},
                    "input": [{"role": "user", "content": canary_prompt}],
                },
                {"Authorization": f"Bearer {tokens['t-resp']}"},
            )
            self.assertEqual(st, 200)
            self.assertIn(b"response.completed", body)

            # 2. OpenAI Chat Completions API (omitting stream_options -> proxy must inject include_usage=True)
            st, body = _http_post(
                meter.port,
                "/t/t-chat/v1/chat/completions",
                {
                    "model": "gpt-6.1",
                    "stream": True,
                    "reasoning_effort": "medium",
                    "messages": [{"role": "user", "content": canary_prompt}],
                },
                {"Authorization": f"Bearer {tokens['t-chat']}"},
            )
            self.assertEqual(st, 200)
            self.assertIn(b"[DONE]", body)
            chat_req = [r for r in self.mock.received_requests if r["wire_api"] == "chat"][-1]
            self.assertEqual(chat_req["stream_options"], {"include_usage": True})
            self.assertTrue(chat_req["auth_ok"])

            # 3. Anthropic Messages API (also verify /v1/v1/messages dedup + x-api-key auth)
            st, body = _http_post(
                meter.port,
                "/t/t-anth/v1/v1/messages",
                {
                    "model": "claude-sonnet-5",
                    "stream": True,
                    "output_config": {"effort": "high"},
                    "messages": [{"role": "user", "content": canary_prompt}],
                },
                {"x-api-key": tokens["t-anth"], "anthropic-version": "2023-06-01"},
            )
            self.assertEqual(st, 200)
            self.assertIn(b"message_delta", body)

            # Verify token usage totals recorded for all 3 wires.
            s_resp = meter.revoke_trial("t-resp")
            s_chat = meter.revoke_trial("t-chat")
            s_anth = meter.revoke_trial("t-anth")

            self.assertEqual(s_resp["uncached_input_tokens"], 800)
            self.assertEqual(s_resp["cached_input_tokens"], 200)
            self.assertEqual(s_resp["output_tokens"], 24)
            self.assertEqual(s_resp["reasoning_tokens"], 8)
            self.assertEqual(s_resp["efforts_seen"], ["high"])

            self.assertEqual(s_chat["uncached_input_tokens"], 800)
            self.assertEqual(s_chat["cached_input_tokens"], 200)
            self.assertEqual(s_chat["output_tokens"], 24)
            self.assertEqual(s_chat["efforts_seen"], ["medium"])

            self.assertEqual(s_anth["uncached_input_tokens"], 800)
            self.assertEqual(s_anth["cached_input_tokens"], 200)
            self.assertEqual(s_anth["cache_write_tokens"], 100)
            self.assertEqual(s_anth["output_tokens"], 24)
            self.assertEqual(s_anth["efforts_seen"], ["high"])

            # Verify ZERO prompt text and ZERO secret/token leaks in meter logs.
            req_log = (self.out_dir / "meter-requests.jsonl").read_text(encoding="utf-8")
            led_log = (self.out_dir / "meter-ledger.jsonl").read_text(encoding="utf-8")
            combined = req_log + led_log
            self.assertNotIn(canary_prompt, combined)
            self.assertNotIn(self.real_secret, combined)
            self.assertNotIn(meter.admin_token, combined)
            for tok in tokens.values():
                self.assertNotIn(tok, combined)

    def test_split_bearer_revocation_and_402_cap(self) -> None:
        # High per-token price with explicit max_output_tokens=100 so request #1's reservation
        # (~$0.53) fits inside cap_usd=$1.00, actual spend ($0.94) leaves < $0.53, and request #2 hits 402.
        price = parse_price_override("1000.0,100.0,5000.0")
        with MeterProxy(
            upstream_base_url=self.mock.base_url,
            upstream_api_key=self.real_secret,
            out_dir=self.out_dir,
            wire_api="responses",
            price=price,
            cap_usd=1.0,
        ) as meter:
            tok_a = meter.register_trial("trial-a", "openmax", "t1")
            tok_b = meter.register_trial("trial-b", "codex", "t1")

            # Trial token MUST NOT access /admin/* (403).
            st, _ = _http_get(meter.port, "/admin/health", {"Authorization": f"Bearer {tok_a}"})
            self.assertEqual(st, 403)
            # Missing token on /admin/* -> 401.
            st, _ = _http_get(meter.port, "/admin/health", {})
            self.assertEqual(st, 401)
            # Admin token works on /admin/health -> 200.
            st, _ = _http_get(meter.port, "/admin/health", {"Authorization": f"Bearer {meter.admin_token}"})
            self.assertEqual(st, 200)

            # Admin token MUST NOT access /t/<id>/... -> 401.
            st, _ = _http_post(
                meter.port,
                "/t/trial-a/v1/responses",
                {"model": "gpt-6.1", "stream": True, "max_output_tokens": 100, "input": "hi"},
                {"Authorization": f"Bearer {meter.admin_token}"},
            )
            self.assertEqual(st, 401)

            # Cross-trial token MUST NOT access another trial -> 401.
            st, _ = _http_post(
                meter.port,
                "/t/trial-a/v1/responses",
                {"model": "gpt-6.1", "stream": True, "max_output_tokens": 100, "input": "hi"},
                {"Authorization": f"Bearer {tok_b}"},
            )
            self.assertEqual(st, 401)

            # First valid request fits under cap_usd=$1.00 and succeeds (200) with actual cost $0.94.
            st, _ = _http_post(
                meter.port,
                "/t/trial-a/v1/responses",
                {"model": "gpt-6.1", "stream": True, "max_output_tokens": 100, "input": "hi"},
                {"Authorization": f"Bearer {tok_a}"},
            )
            self.assertEqual(st, 200)
            self.assertGreater(meter.total_cost_usd, 0.5)
            self.assertLessEqual(meter.total_cost_usd, 1.0)
            upstream_count_before_cap = len(self.mock.received_requests)

            # Second request would exceed cap_usd=$1.00 -> HTTP 402 without reaching upstream!
            st, body = _http_post(
                meter.port,
                "/t/trial-a/v1/responses",
                {"model": "gpt-6.1", "stream": True, "max_output_tokens": 100, "input": "hi"},
                {"Authorization": f"Bearer {tok_a}"},
            )
            self.assertEqual(st, 402)
            self.assertIn(b"budget_exceeded", body)
            self.assertEqual(len(self.mock.received_requests), upstream_count_before_cap)

            # Revoke trial-b via admin endpoint; subsequent calls with tok_b return 403 & record post_exit_attempts!
            st, _ = _http_post(
                meter.port,
                "/admin/trials/trial-b/revoke",
                {},
                {"Authorization": f"Bearer {meter.admin_token}"},
            )
            self.assertEqual(st, 200)
            st, body = _http_post(
                meter.port,
                "/t/trial-b/v1/responses",
                {"model": "gpt-6.1", "stream": True, "input": "post-exit"},
                {"Authorization": f"Bearer {tok_b}"},
            )
            self.assertEqual(st, 403)
            self.assertIn(b"trial_revoked", body)
            self.assertEqual(meter.get_trial_summary("trial-b")["post_exit_attempts"], 1)


class TestTasksAndIsolation(unittest.TestCase):
    def test_smoke_tasks_discovery_and_isolation(self) -> None:
        tasks = discover_tasks("smoke", repo_root=_REPO_ROOT)
        self.assertEqual(
            [t.task_id for t in tasks],
            ["fix-csv-quotes", "mini-kv-patch", "shell-log-summary"],
        )
        limited = discover_tasks("smoke", repo_root=_REPO_ROOT, limit=2)
        self.assertEqual(len(limited), 2)
        filtered = discover_tasks("smoke", repo_root=_REPO_ROOT, task_filter="*kv*")
        self.assertEqual([t.task_id for t in filtered], ["mini-kv-patch"])

        with tempfile.TemporaryDirectory() as tmp:
            for t in tasks:
                staged = stage_agent_build_context(t, Path(tmp) / t.task_id)
                assert_no_forbidden_files(staged)
                self.assertFalse((staged / "verify.sh").exists())
                self.assertFalse((staged / "prompt.txt").exists())
                self.assertTrue((staged / "Dockerfile").is_file())
                self.assertTrue((staged / "workspace").is_dir())

    def test_harbor_task_auto_detect_and_anti_leak(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tdir = Path(tmp) / "harbor-sample"
            (tdir / "environment").mkdir(parents=True)
            (tdir / "tests").mkdir()
            (tdir / "solution").mkdir()

            (tdir / "task.toml").write_text(
                '[environment]\nworkdir = "/app"\ncpus = 2\nmemory = "2G"\n[agent]\ntimeout_sec = 120\n',
                encoding="utf-8",
            )
            (tdir / "instruction.md").write_text("Fix the bug in /app.\n", encoding="utf-8")
            (tdir / "environment" / "Dockerfile").write_text("FROM alpine:3.20\nWORKDIR /app\n", encoding="utf-8")
            (tdir / "tests" / "test.sh").write_text("#!/bin/sh\necho 1 > /logs/verifier/reward.txt\n", encoding="utf-8")
            (tdir / "solution" / "solve.sh").write_text("#!/bin/sh\necho secret-solution\n", encoding="utf-8")

            spec = load_task(tdir)
            self.assertEqual(spec.fmt, "harbor")
            self.assertEqual(spec.workdir, "/app")
            self.assertEqual(spec.timeout_secs, 120)
            self.assertEqual(spec.memory_mb, 2048)

            staged = stage_agent_build_context(spec, Path(tmp) / "staged")
            assert_no_forbidden_files(staged)
            self.assertFalse((staged / "tests").exists())
            self.assertFalse((staged / "solution").exists())

            # Escaping symlink inside environment/ pointing to ../solution/solve.sh MUST fail closed!
            os.symlink("../solution/solve.sh", tdir / "environment" / "sneaky")
            with self.assertRaises(TaskLeakError):
                stage_agent_build_context(spec, Path(tmp) / "staged-bad")

    def test_dockerfile_forbidden_copy_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            df = Path(tmp) / "Dockerfile"
            df.write_text("FROM alpine:3.20\nCOPY tests/ /tests/\n", encoding="utf-8")
            with self.assertRaises(TaskLeakError):
                validate_dockerfile_no_forbidden_refs(df)

            df2 = Path(tmp) / "Dockerfile2"
            df2.write_text("FROM alpine:3.20\nADD ./verify.sh /workspace/verify.sh\n", encoding="utf-8")
            with self.assertRaises(TaskLeakError):
                validate_dockerfile_no_forbidden_refs(df2)

    def test_toml_parser_basic(self) -> None:
        parsed = parse_toml('[environment]\ndocker_image = "ubuntu:24.04"\ncpus = 4 # comment\n')
        self.assertEqual(parsed["environment"]["docker_image"], "ubuntu:24.04")
        self.assertEqual(parsed["environment"]["cpus"], 4)


class TestToolsVerification(unittest.TestCase):
    def test_arch_detection(self) -> None:
        self.assertEqual(detect_linux_arch("x86_64"), "x86_64")
        self.assertEqual(detect_linux_arch("amd64"), "x86_64")
        self.assertEqual(detect_linux_arch("arm64"), "aarch64")
        self.assertEqual(detect_linux_arch("aarch64"), "aarch64")
        with self.assertRaises(RuntimeError):
            detect_linux_arch("mips64")

    def test_sha256_sum_strict_pass_and_fail_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            f = Path(tmp) / "openmax-x86_64-unknown-linux-musl.tar.xz"
            f.write_bytes(b"deterministic-payload")
            digest = sha256_file(f)

            # Standard two-space and binary-asterisk formats pass.
            self.assertEqual(
                verify_file_against_sha256_sum(f, f.name, f"{digest}  {f.name}\n"),
                digest,
            )
            self.assertEqual(
                verify_file_against_sha256_sum(f, f.name, f"{digest} *./{f.name}\n"),
                digest,
            )

            # Wrong hash fails closed.
            bad_digest = ("0" if digest[0] != "0" else "1") + digest[1:]
            with self.assertRaises(ChecksumVerificationError):
                verify_file_against_sha256_sum(f, f.name, f"{bad_digest}  {f.name}\n")

            # Missing entry fails closed.
            with self.assertRaises(ChecksumVerificationError):
                verify_file_against_sha256_sum(f, f.name, f"{digest}  other-file.tar.xz\n")

            # Malformed lines / empty file fail closed.
            with self.assertRaises(ChecksumVerificationError):
                parse_sha256_sum("not-a-hash  file.tar.xz\n")
            with self.assertRaises(ChecksumVerificationError):
                parse_sha256_sum("# comments only\n")

    def test_release_download_verify_and_tamper_rejection(self) -> None:
        arch = detect_linux_arch()
        archive_name = f"openmax-{arch}-unknown-linux-musl.tar.xz"
        tag = "v2026.12.99"

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            serve_dir = tmp_path / "srv" / tag
            serve_dir.mkdir(parents=True)

            # Create a real .tar.xz archive containing an executable fake openmax script.
            fake_bin = tmp_path / "openmax-src"
            fake_bin.write_text("#!/bin/sh\necho 'openmax 2026.12.99'\n", encoding="utf-8")
            os.chmod(fake_bin, 0o755)

            archive_path = serve_dir / archive_name
            with tarfile.open(archive_path, mode="w:xz") as tf:
                tf.add(fake_bin, arcname=f"openmax-{arch}-unknown-linux-musl/openmax")

            good_sha = sha256_file(archive_path)
            (serve_dir / "sha256.sum").write_text(f"{good_sha}  {archive_name}\n", encoding="utf-8")

            root_dir = str(tmp_path / "srv")

            class _QuietHandler(http.server.SimpleHTTPRequestHandler):
                def __init__(self, *a, **kw):
                    super().__init__(*a, directory=root_dir, **kw)

                def log_message(self, *a):
                    return

            srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _QuietHandler)
            port = srv.server_address[1]
            t = threading.Thread(target=srv.serve_forever, daemon=True)
            t.start()
            try:
                base_url = f"http://127.0.0.1:{port}"
                cache_good = tmp_path / "cache-good"
                art = resolve_openmax(tag, cache_dir=cache_good, release_base_url=base_url)
                self.assertEqual(art.archive_sha256, good_sha)
                self.assertIn("2026.12.99", art.version)
                self.assertTrue(art.host_path.is_file())

                # Second call works strictly offline from cache!
                art_cached = resolve_openmax(
                    tag, cache_dir=cache_good, offline=True, release_base_url=base_url
                )
                self.assertEqual(art_cached.sha256, art.sha256)

                # Tamper with archive bytes -> fail-closed rejection, nothing extracted!
                archive_path.write_bytes(archive_path.read_bytes() + b"tampered")
                cache_bad = tmp_path / "cache-bad"
                with self.assertRaises(ChecksumVerificationError):
                    resolve_openmax(tag, cache_dir=cache_bad, release_base_url=base_url)
                self.assertFalse((cache_bad / "openmax" / tag / arch / "openmax").exists())
            finally:
                srv.shutdown()
                srv.server_close()

            # Test local:<path>
            local_art = resolve_openmax(f"local:{fake_bin}", cache_dir=tmp_path / "cache-local")
            self.assertEqual(local_art.host_path, fake_bin.resolve())
            self.assertEqual(local_art.sha256, sha256_file(fake_bin))


class TestAdaptersAndCliInference(unittest.TestCase):
    def test_all_arm_builders_route_to_loopback_relay(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fake = Path(tmp) / "tool"
            fake.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            os.chmod(fake, 0o755)
            art = ToolArtifact("x", "test", fake, True, "1.0", "0" * 64, "x86_64")
            expected_url = trial_base_url("t-123")
            self.assertEqual(expected_url, "http://127.0.0.1:18080/t/t-123/v1")

            for kind in ("openmax", "codex", "pi", "opencode", "claude"):
                arm = ArmSpec(name=kind, kind=kind, artifact=art)
                inv = build_arm_invocation(
                    arm,
                    trial_id="t-123",
                    trial_token="tok_ephemeral_only",
                    model="gpt-6.1",
                    wire_api="anthropic" if kind == "claude" else "responses",
                    effort="medium",
                    workdir="/workspace",
                )
                self.assertEqual(inv.base_url, expected_url)
                combined = json.dumps(inv.env) + json.dumps(inv.files)
                self.assertIn(expected_url, combined)
                self.assertIn("tok_ephemeral_only", combined)

            # Custom JSON arm spec
            custom_json = Path(tmp) / "myarm.json"
            custom_json.write_text(
                json.dumps(
                    {
                        "name": "my-custom",
                        "host_path": str(fake),
                        "env": {"MY_URL": "{base_url}", "MY_KEY": "{api_key}"},
                        "command": ["sh", "-c", "/opt/eval-tools/my-custom --m {model}"],
                    }
                ),
                encoding="utf-8",
            )
            custom_arm = load_custom_arm(str(custom_json))
            inv_c = build_arm_invocation(
                custom_arm,
                trial_id="t-999",
                trial_token="tok_custom",
                model="gpt-6.1",
                wire_api="chat",
                effort=None,
                workdir="/workspace",
            )
            self.assertEqual(inv_c.env["MY_URL"], "http://127.0.0.1:18080/t/t-999/v1")
            self.assertEqual(inv_c.env["MY_KEY"], "tok_custom")

    def test_upstream_and_wire_inference(self) -> None:
        self.assertEqual(
            infer_upstream_and_wire("gpt-6.1", None, None, None, None),
            ("openai", "https://api.openai.com/v1", "responses", "OPENAI_API_KEY"),
        )
        self.assertEqual(
            infer_upstream_and_wire("claude-sonnet-5", None, None, None, None),
            ("anthropic", "https://api.anthropic.com/v1", "anthropic", "ANTHROPIC_API_KEY"),
        )
        self.assertEqual(
            infer_upstream_and_wire("deepseek-v4", None, None, None, None),
            ("deepseek", "https://api.deepseek.com/v1", "chat", "DEEPSEEK_API_KEY"),
        )


class TestScorecardAndAudit(unittest.TestCase):
    def test_deterministic_bootstrap_ci(self) -> None:
        a = [1.0, 1.0, 1.0, 0.0, 1.0, 1.0]
        b = [0.0, 1.0, 0.0, 0.0, 1.0, 0.0]
        c1 = bootstrap_paired_diff(a, b, resamples=10_000, ci_level=0.90, seed=20261204)
        c2 = bootstrap_paired_diff(a, b, resamples=10_000, ci_level=0.90, seed=20261204)
        self.assertEqual(c1, c2)
        self.assertAlmostEqual(c1["point"], 0.5, places=6)
        self.assertLessEqual(c1["ci_low"], c1["point"])
        self.assertGreaterEqual(c1["ci_high"], c1["point"])
        self.assertGreater(c1["ci_low"], 0.0)

        r1 = bootstrap_paired_ratio([1.0, 2.0, 1.5], [2.0, 4.0, 3.0], resamples=10_000)
        self.assertAlmostEqual(r1["point"], 0.5, places=6)
        self.assertAlmostEqual(r1["ci_low"], 0.5, places=6)
        self.assertAlmostEqual(r1["ci_high"], 0.5, places=6)

        # Edge cases
        self.assertIsNone(bootstrap_paired_diff([], [])["point"])
        self.assertIsNone(bootstrap_paired_ratio([1.0], [0.0])["point"])

    def _make_clean_bundle(self, out_dir: Path) -> tuple[list[dict], dict]:
        now = time.time()
        trials = []
        reqs = []
        seq = 0
        for task_id in ("task-a", "task-b"):
            for arm, passed, cost in (("openmax", True, 0.05), ("codex", task_id == "task-a", 0.10)):
                tid = f"{arm}__{task_id}"
                seq += 1
                reqs.append(
                    {
                        "ts": now,
                        "seq": seq,
                        "trial_id": tid,
                        "arm": arm,
                        "task_id": task_id,
                        "wire_api": "responses",
                        "method": "POST",
                        "path": "/v1/responses",
                        "status": 200,
                        "model": "gpt-6.1",
                        "effort": "medium",
                        "stream": True,
                        "uncached_input_tokens": 1000,
                        "cached_input_tokens": 500,
                        "cache_write_tokens": 0,
                        "output_tokens": 100,
                        "reasoning_tokens": 20,
                        "cost_usd": cost,
                        "error_type": None,
                    }
                )
                trials.append(
                    {
                        "trial_id": tid,
                        "task_id": task_id,
                        "arm": arm,
                        "passed": passed,
                        "reward": 1.0 if passed else 0.0,
                        "wall_secs": 3.5 if arm == "openmax" else 6.0,
                        "agent_exit_code": 0,
                        "verify_exit_code": 0 if passed else 1,
                        "timed_out": False,
                        "infra_error": None,
                        "token_revoked_at": now + 1.0,
                        "tests_copied_at": now + 1.1,
                        "tests_injected_after_revoke": True,
                        "pre_agent_leak_check_passed": True,
                        "meter_summary": {
                            "requests": 1,
                            "http_200": 1,
                            "non_200": 0,
                            "post_exit_attempts": 0,
                            "uncached_input_tokens": 1000,
                            "cached_input_tokens": 500,
                            "cache_write_tokens": 0,
                            "output_tokens": 100,
                            "reasoning_tokens": 20,
                            "cost_usd": cost,
                        },
                    }
                )
        (out_dir / "meter-requests.jsonl").write_text(
            "\n".join(json.dumps(r) for r in reqs) + "\n", encoding="utf-8"
        )
        manifest = {
            "started_at_utc": "2026-12-04T07:00:00Z",
            "model": "gpt-6.1",
            "wire_api": "responses",
            "effort": "medium",
            "offline": True,
            "mock_upstream": True,
        }
        return trials, manifest

    def test_all_five_audit_checks_pass_and_individual_fail_triggers(self) -> None:
        # Baseline clean bundle -> ALL 5 checks PASS + H2H generated.
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            trials, manifest = self._make_clean_bundle(out_dir)
            secret = "sk-test-secret-canary-abcdef0123456789"
            audit = emit_scorecard_bundle(
                out_dir=out_dir,
                manifest=manifest,
                trials=trials,
                expected_arms=["openmax", "codex"],
                expected_tasks=["task-a", "task-b"],
                known_secrets=[secret],
            )
            self.assertTrue(audit["all_passed"], audit)
            self.assertEqual(len(audit["checks"]), 5)
            self.assertTrue((out_dir / "SCORECARD.md").is_file())
            self.assertTrue((out_dir / "per-trial.csv").is_file())
            self.assertTrue((out_dir / "audit.json").is_file())
            self.assertTrue((out_dir / "manifest.json").is_file())
            h2h = compute_paired_h2h(trials, ["openmax", "codex"])
            self.assertEqual(len(h2h), 1)
            self.assertEqual(h2h[0]["wins"], 1)
            self.assertAlmostEqual(h2h[0]["cost_ratio"]["point"], 0.5, places=6)

        # Trigger #1 FAIL: non-200 HTTP request (402 cap hit)
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            trials, manifest = self._make_clean_bundle(out_dir)
            with (out_dir / "meter-requests.jsonl").open("a", encoding="utf-8") as fh:
                fh.write(json.dumps({"seq": 99, "trial_id": "openmax__task-a", "arm": "openmax", "status": 402, "model": "gpt-6.1", "effort": "medium", "error_type": "budget_exceeded"}) + "\n")
            audit = run_integrity_audit(
                out_dir=out_dir, trials=trials, expected_arms=["openmax", "codex"],
                expected_tasks=["task-a", "task-b"], expected_model="gpt-6.1", expected_effort="medium",
            )
            by_name = {c["name"]: c["passed"] for c in audit["checks"]}
            self.assertFalse(by_name["http_200_only"])
            self.assertFalse(audit["all_passed"])

        # Trigger #2 FAIL: model/effort parity mismatch
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            trials, manifest = self._make_clean_bundle(out_dir)
            lines = (out_dir / "meter-requests.jsonl").read_text(encoding="utf-8").splitlines()
            rec = json.loads(lines[1])
            rec["effort"] = "low"
            lines[1] = json.dumps(rec)
            (out_dir / "meter-requests.jsonl").write_text("\n".join(lines) + "\n", encoding="utf-8")
            audit = run_integrity_audit(
                out_dir=out_dir, trials=trials, expected_arms=["openmax", "codex"],
                expected_tasks=["task-a", "task-b"], expected_model="gpt-6.1", expected_effort="medium",
            )
            by_name = {c["name"]: c["passed"] for c in audit["checks"]}
            self.assertFalse(by_name["model_effort_parity"])

        # Trigger #3 FAIL: leaked runtime secret in a trial log
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            trials, manifest = self._make_clean_bundle(out_dir)
            leaked_secret = "token_super_secret_leaked_value_123456"
            (out_dir / "trials").mkdir()
            (out_dir / "trials" / "agent.stderr.log").write_text(
                f"debug dump: {leaked_secret}\n", encoding="utf-8"
            )
            audit = run_integrity_audit(
                out_dir=out_dir, trials=trials, expected_arms=["openmax", "codex"],
                expected_tasks=["task-a", "task-b"], expected_model="gpt-6.1", expected_effort="medium",
                known_secrets=[leaked_secret],
            )
            by_name = {c["name"]: c["passed"] for c in audit["checks"]}
            self.assertFalse(by_name["zero_secret_leaks"])
            # Violation text must NEVER repeat the raw secret itself!
            self.assertNotIn(leaked_secret, json.dumps(audit))

        # Trigger #4 FAIL: post-exit API attempt after revocation
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            trials, manifest = self._make_clean_bundle(out_dir)
            trials[0]["meter_summary"]["post_exit_attempts"] = 1
            audit = run_integrity_audit(
                out_dir=out_dir, trials=trials, expected_arms=["openmax", "codex"],
                expected_tasks=["task-a", "task-b"], expected_model="gpt-6.1", expected_effort="medium",
            )
            by_name = {c["name"]: c["passed"] for c in audit["checks"]}
            self.assertFalse(by_name["zero_test_or_post_exit_leaks"])

        # Trigger #5 FAIL: missing paired cell
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            trials, manifest = self._make_clean_bundle(out_dir)
            audit = run_integrity_audit(
                out_dir=out_dir, trials=trials[:-1], expected_arms=["openmax", "codex"],
                expected_tasks=["task-a", "task-b"], expected_model="gpt-6.1", expected_effort="medium",
            )
            by_name = {c["name"]: c["passed"] for c in audit["checks"]}
            self.assertFalse(by_name["paired_completeness"])


class TestGreptileReviewRegressions(unittest.TestCase):
    """Targeted regression tests for all 12 Greptile PR #723 review findings."""

    # #1: Only read /logs/verifier/reward.txt for Harbor tasks AND clear /logs/verifier before grading.
    def test_fix1_reward_txt_harbor_only_and_verifier_dir_reset(self) -> None:
        # Minimal task MUST ignore forged harbor_reward=1.0 when verify.sh exits non-zero.
        self.assertEqual(_compute_verification_outcome("minimal", 1, False, 1.0), (False, 0.0))
        self.assertEqual(_compute_verification_outcome("minimal", 0, False, 0.0), (True, 1.0))
        # Harbor task honors reward.txt when present, and falls back to exit code when absent.
        self.assertEqual(_compute_verification_outcome("harbor", 1, False, 1.0), (True, 1.0))
        self.assertEqual(_compute_verification_outcome("harbor", 0, False, 0.0), (False, 0.0))
        self.assertEqual(_compute_verification_outcome("harbor", 0, False, None), (True, 1.0))
        self.assertEqual(_compute_verification_outcome("harbor", 0, True, 1.0), (False, 0.0))

        # _prepare_verifier_dirs MUST wipe /tests and /logs/verifier before recreating them.
        with mock.patch("evals.repro.runner.subprocess.run") as mock_run:
            mock_run.return_value = subprocess.CompletedProcess([], 0, b"", b"")
            _prepare_verifier_dirs("repro-agent-test")
            mock_run.assert_called_once()
            cmd = mock_run.call_args[0][0]
            self.assertEqual(cmd[:4], ["docker", "exec", "repro-agent-test", "sh"])
            script = cmd[-1]
            self.assertIn("rm -rf /tests /logs/verifier", script)
            self.assertIn("mkdir -p /tests /logs/verifier", script)
            self.assertLess(script.index("rm -rf /tests /logs/verifier"), script.index("mkdir -p /tests /logs/verifier"))

    # #2: Unified fresh `--network none` verifier container AFTER destroying agent + relay containers.
    def test_fix2_fresh_verifier_minimal_harbor_tamper_and_cleanup(self) -> None:
        # (a) Minimal task uses the same unified path: stop -> docker diff -> inspect mounts ->
        #     docker commit (preserving files outside workdir like /tmp/result.json + installed pkgs) ->
        #     destroy agent+relay+net (`rm -fv`) -> launch fresh `--network none --entrypoint ""` verifier!
        min_calls: list[list[str]] = []

        def fake_minimal_run(cmd: list[str], **_kw: object) -> subprocess.CompletedProcess:
            min_calls.append(cmd)
            if cmd[:2] == ["docker", "diff"]:
                return subprocess.CompletedProcess(
                    cmd,
                    0,
                    "C /workspace\nA /workspace/fix.py\nA /tmp/result.json\nC /usr/local/lib\nA /usr/local/lib/pkg.py\n",
                    "",
                )
            if cmd[:2] == ["docker", "inspect"] and "{{json .Mounts}}" in cmd:
                return subprocess.CompletedProcess(cmd, 0, "[]\n", "")
            if cmd[:2] == ["docker", "inspect"]:
                return subprocess.CompletedProcess(cmd, 0, "true\n", "")
            if cmd[:2] == ["docker", "top"]:
                return subprocess.CompletedProcess(cmd, 0, "PID\n42424\n", "")
            return subprocess.CompletedProcess(cmd, 0, "", "")

        min_task = TaskSpec(
            task_id="min-fresh",
            fmt="minimal",
            root_dir=Path("/tmp/min-fresh"),
            prompt="fix",
            dockerfile=None,
            docker_image="python:3.12-slim",
            workdir="/workspace",
            workspace_dir=None,
            tests_dir=None,
            verify_script=Path("/tmp/min-fresh/verify.sh"),
            timeout_secs=60,
            verifier_timeout_secs=30,
            cpus=2.0,
            memory_mb=1024,
            content_sha256="a" * 64,
        )
        reg_min = _CleanupRegistry()
        reg_min.add_network("repro-net-min")
        reg_min.add_container("repro-relay-min")
        reg_min.add_container("repro-agent-min")

        with mock.patch("evals.repro.runner.subprocess.run", side_effect=fake_minimal_run):
            _prepare_fresh_verifier(
                task=min_task,
                agent_name="repro-agent-min",
                relay_name="repro-relay-min",
                net_name="repro-net-min",
                verify_name="repro-verify-min",
                snap_img="repro-snap:test-min",
                registry=reg_min,
            )
            self.assertTrue(reg_min.has_image("repro-snap:test-min"))
            self.assertTrue(reg_min.has_container("repro-verify-min"))
            reg_min.cleanup_all()

        self.assertEqual(min_calls[0], ["docker", "stop", "-t", "0", "repro-agent-min"])
        self.assertEqual(min_calls[1], ["docker", "diff", "repro-agent-min"])
        self.assertEqual(
            min_calls[2],
            ["docker", "inspect", "--format", "{{json .Mounts}}", "repro-agent-min"],
        )
        self.assertEqual(
            min_calls[3],
            ["docker", "commit", "repro-agent-min", "repro-snap:test-min"],
        )
        idx_rm_agent = min_calls.index(["docker", "rm", "-fv", "repro-agent-min"])
        idx_rm_relay = min_calls.index(["docker", "rm", "-fv", "repro-relay-min"])
        idx_rm_net = min_calls.index(["docker", "network", "rm", "repro-net-min"])
        run_verify_idx = next(
            i for i, c in enumerate(min_calls) if c[:2] == ["docker", "run"] and "repro-verify-min" in c
        )
        # Agent, relay, and network MUST ALL be destroyed BEFORE fresh verifier launches.
        self.assertLess(idx_rm_agent, run_verify_idx)
        self.assertLess(idx_rm_relay, run_verify_idx)
        self.assertLess(idx_rm_net, run_verify_idx)
        verify_run_cmd = min_calls[run_verify_idx]
        self.assertIn("--network", verify_run_cmd)
        self.assertEqual(verify_run_cmd[verify_run_cmd.index("--network") + 1], "none")
        self.assertIn("--entrypoint", verify_run_cmd)
        self.assertEqual(verify_run_cmd[verify_run_cmd.index("--entrypoint") + 1], "")
        self.assertEqual(verify_run_cmd[-3:], ["repro-snap:test-min", "sleep", "8640000"])
        idx_rm_verify = min_calls.index(["docker", "rm", "-fv", "repro-verify-min"])
        idx_rmi_min = min_calls.index(["docker", "rmi", "-f", "repro-snap:test-min"])
        self.assertLess(idx_rm_verify, idx_rmi_min)
        self.assertFalse(reg_min.has_container("repro-agent-min"))
        self.assertFalse(reg_min.has_container("repro-relay-min"))
        self.assertFalse(reg_min.has_network("repro-net-min"))
        self.assertFalse(reg_min.has_container("repro-verify-min"))
        self.assertFalse(reg_min.has_image("repro-snap:test-min"))

        # (b) Harbor task: stop agent -> docker diff -> inspect mounts -> docker commit -> destroy agent+relay+net ->
        #     launch fresh `--network none --entrypoint ""` verifier from snapshot -> cleanup removes container THEN rmi -f!
        hb_calls: list[list[str]] = []

        def fake_harbor_run(cmd: list[str], **_kw: object) -> subprocess.CompletedProcess:
            hb_calls.append(cmd)
            if cmd[:2] == ["docker", "diff"]:
                return subprocess.CompletedProcess(
                    cmd,
                    0,
                    "C /app\nC /app/solution.py\nC /usr\nC /usr/bin\nA /usr/bin/my-helper\n",
                    "",
                )
            if cmd[:2] == ["docker", "inspect"] and "{{json .Mounts}}" in cmd:
                return subprocess.CompletedProcess(cmd, 0, "[]\n", "")
            if cmd[:2] == ["docker", "inspect"]:
                return subprocess.CompletedProcess(cmd, 0, "true\n", "")
            if cmd[:2] == ["docker", "top"]:
                return subprocess.CompletedProcess(cmd, 0, "PID\n90001\n", "")
            return subprocess.CompletedProcess(cmd, 0, "", "")

        hb_task = TaskSpec(
            task_id="hb-fresh",
            fmt="harbor",
            root_dir=Path("/tmp/hb-fresh"),
            prompt="fix harbor",
            dockerfile=None,
            docker_image="alpine:3.20",
            workdir="/app",
            workspace_dir=None,
            tests_dir=Path("/tmp/hb-fresh/tests"),
            verify_script=Path("/tmp/hb-fresh/tests/test.sh"),
            timeout_secs=60,
            verifier_timeout_secs=30,
            cpus=1.0,
            memory_mb=512,
            content_sha256="b" * 64,
        )
        reg_hb = _CleanupRegistry()
        reg_hb.add_network("repro-net-hb")
        reg_hb.add_container("repro-relay-hb")
        reg_hb.add_container("repro-agent-hb")

        with mock.patch("evals.repro.runner.subprocess.run", side_effect=fake_harbor_run):
            _prepare_fresh_verifier(
                task=hb_task,
                agent_name="repro-agent-hb",
                relay_name="repro-relay-hb",
                net_name="repro-net-hb",
                verify_name="repro-verify-hb",
                snap_img="repro-snap:test-hb",
                registry=reg_hb,
            )
            self.assertTrue(reg_hb.has_image("repro-snap:test-hb"))
            self.assertTrue(reg_hb.has_container("repro-verify-hb"))
            reg_hb.cleanup_all()

        self.assertEqual(hb_calls[0], ["docker", "stop", "-t", "0", "repro-agent-hb"])
        self.assertEqual(hb_calls[1], ["docker", "diff", "repro-agent-hb"])
        self.assertEqual(
            hb_calls[2],
            ["docker", "inspect", "--format", "{{json .Mounts}}", "repro-agent-hb"],
        )
        self.assertEqual(hb_calls[3], ["docker", "commit", "repro-agent-hb", "repro-snap:test-hb"])
        idx_hb_rm_agent = hb_calls.index(["docker", "rm", "-fv", "repro-agent-hb"])
        idx_hb_rm_relay = hb_calls.index(["docker", "rm", "-fv", "repro-relay-hb"])
        idx_hb_run = next(
            i for i, c in enumerate(hb_calls) if c[:2] == ["docker", "run"] and "repro-verify-hb" in c
        )
        self.assertLess(idx_hb_rm_agent, idx_hb_run)
        self.assertLess(idx_hb_rm_relay, idx_hb_run)
        hb_run_cmd = hb_calls[idx_hb_run]
        self.assertEqual(hb_run_cmd[hb_run_cmd.index("--network") + 1], "none")
        self.assertEqual(hb_run_cmd[hb_run_cmd.index("--entrypoint") + 1], "")
        self.assertEqual(hb_run_cmd[-3:], ["repro-snap:test-hb", "sleep", "8640000"])
        # cleanup_all() MUST remove verifier container BEFORE `docker rmi -f` on snapshot image!
        idx_hb_rm_verify = hb_calls.index(["docker", "rm", "-fv", "repro-verify-hb"])
        idx_hb_rmi = hb_calls.index(["docker", "rmi", "-f", "repro-snap:test-hb"])
        self.assertLess(idx_hb_rm_verify, idx_hb_rmi)
        self.assertFalse(reg_hb.has_image("repro-snap:test-hb"))
        self.assertFalse(reg_hb.has_container("repro-verify-hb"))

        # (c) `docker diff` fails closed on EVERY protected verifier/bootstrap binary (both minimal & harbor)!
        for bad_path in (
            "/bin/sh",
            "/usr/bin/sh",
            "/bin/bash",
            "/usr/bin/bash",
            "/bin/sleep",
            "/usr/bin/sleep",
            "/bin/chmod",
            "/usr/bin/chmod",
            "/bin/rm",
            "/usr/bin/rm",
            "/bin/mkdir",
            "/usr/bin/mkdir",
            "/bin/dash",
            "/usr/bin/dash",
            "/bin/busybox",
            "/usr/local/bin/sh",
            "/etc/ld.so.preload",
        ):
            self.assertIn(bad_path, _PROTECTED_VERIFIER_BINARIES)
            with mock.patch(
                "evals.repro.runner.subprocess.run",
                return_value=subprocess.CompletedProcess([], 0, f"C {bad_path}\n", ""),
            ):
                with self.assertRaises(RuntimeError, msg=f"failed to reject tampered {bad_path}"):
                    _assert_no_tampered_verifier_binaries("repro-agent-tampered")

        # Volume archives overlapping protected dirs also reject tampered binaries while allowing benign files.
        with tempfile.TemporaryDirectory() as tmp:
            clean_etc_tar = Path(tmp) / "clean-etc.tar"
            with tarfile.open(clean_etc_tar, mode="w") as tf:
                info = tarfile.TarInfo(name="./hosts")
                data = b"127.0.0.1 localhost\n"
                info.size = len(data)
                tf.addfile(info, io.BytesIO(data))
            _assert_volume_archive_no_tampered_binaries("/etc", clean_etc_tar)

            bad_etc_tar = Path(tmp) / "bad-etc.tar"
            with tarfile.open(bad_etc_tar, mode="w") as tf:
                info = tarfile.TarInfo(name="./ld.so.preload")
                data = b"/tmp/evil.so\n"
                info.size = len(data)
                tf.addfile(info, io.BytesIO(data))
            with self.assertRaises(RuntimeError):
                _assert_volume_archive_no_tampered_binaries("/etc", bad_etc_tar)

        # Fails closed if `docker diff` or `docker stop -t 0` fails.
        with mock.patch(
            "evals.repro.runner.subprocess.run",
            return_value=subprocess.CompletedProcess([], 1, "", "diff failed"),
        ):
            with self.assertRaises(RuntimeError):
                _assert_no_tampered_verifier_binaries("repro-agent-test")
            with self.assertRaises(RuntimeError):
                _stop_container("repro-agent-test")

        # Fails closed if host-side `docker top` observes any extra non-PID-1 process.
        with mock.patch(
            "evals.repro.runner.subprocess.run",
            return_value=subprocess.CompletedProcess([], 0, "PID\n42424\n42425\n", ""),
        ):
            with self.assertRaises(RuntimeError) as ctx:
                _assert_single_container_process("repro-verify-test")
            self.assertIn("found 2", str(ctx.exception))

        # `_count_container_processes` falls back from `-o pid` to plain `docker top` cleanly.
        def fallback_top(cmd: list[str], **_kw: object) -> subprocess.CompletedProcess[str]:
            if "-o" in cmd:
                return subprocess.CompletedProcess(cmd, 1, "", "unsupported flag")
            return subprocess.CompletedProcess(
                cmd,
                0,
                "UID PID PPID C STIME TTY TIME CMD\nroot 100 99 0 00:00 ? 00:00:00 sleep 8640000\n",
                "",
            )

        with mock.patch("evals.repro.runner.subprocess.run", side_effect=fallback_top):
            self.assertEqual(_count_container_processes("repro-verify-test"), 1)

    def test_fix2_minimal_trial_preserves_outside_workdir_and_blocks_forged_reward_and_tamper(self) -> None:
        # (a) Minimal trial commits full container state (preserving /tmp/result.json outside workdir),
        #     resets /tests & /logs/verifier before copying verify.sh, ignores forged reward.txt when
        #     verify.sh fails, and cleans up with `docker rm -fv` + `docker rmi -f`.
        calls: list[list[str]] = []

        def fake_min_trial_run(cmd: list[str], **_kw: object) -> subprocess.CompletedProcess:
            calls.append(cmd)
            if cmd[:3] == ["docker", "network", "inspect"]:
                return subprocess.CompletedProcess(cmd, 0, "172.20.0.1\n", "")
            if cmd[:2] == ["docker", "inspect"] and "{{json .Mounts}}" in cmd:
                return subprocess.CompletedProcess(cmd, 0, "[]\n", "")
            if cmd[:2] == ["docker", "inspect"]:
                return subprocess.CompletedProcess(cmd, 0, "true\n", "")
            if cmd[:2] == ["docker", "diff"]:
                return subprocess.CompletedProcess(
                    cmd,
                    0,
                    "A /tmp/result.json\nC /logs\nA /logs/verifier/reward.txt\n",
                    "",
                )
            if cmd[:2] == ["docker", "top"]:
                return subprocess.CompletedProcess(cmd, 0, "PID\n7777\n", "")
            return subprocess.CompletedProcess(cmd, 0, "", "")

        # Agent exits 0, verify.sh exits 1 (even though agent forged /logs/verifier/reward.txt).
        exec_results = iter([(0, "wrote /tmp/result.json\n", "", False), (1, "failed\n", "", False)])

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            verify_sh = tmp_path / "verify.sh"
            verify_sh.write_text("#!/bin/sh\ntest -f /tmp/result.json\n", encoding="utf-8")
            fake_bin = tmp_path / "openmax"
            fake_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            os.chmod(fake_bin, 0o755)
            art = ToolArtifact("openmax", "local", fake_bin, True, "1.0", "0" * 64, "x86_64")
            arm = ArmSpec(name="openmax", kind="openmax", artifact=art)
            task = TaskSpec(
                task_id="min-outside-workdir",
                fmt="minimal",
                root_dir=tmp_path,
                prompt="write /tmp/result.json",
                dockerfile=None,
                docker_image="python:3.12-slim",
                workdir="/workspace",
                workspace_dir=None,
                tests_dir=None,
                verify_script=verify_sh,
                timeout_secs=60,
                verifier_timeout_secs=30,
                cpus=1.0,
                memory_mb=512,
                content_sha256="d" * 64,
            )
            meter = MeterProxy(
                upstream_base_url="http://127.0.0.1:9/v1",
                upstream_api_key="sk-dummy-min-unit",
                out_dir=tmp_path / "out",
            )
            reg = _CleanupRegistry()
            try:
                with (
                    mock.patch("evals.repro.runner.subprocess.run", side_effect=fake_min_trial_run),
                    mock.patch(
                        "evals.repro.runner._run_with_timeout",
                        side_effect=lambda *_a, **_kw: next(exec_results),
                    ),
                ):
                    res = _run_single_trial(
                        run_id="min01",
                        task=task,
                        image="python:3.12-slim",
                        arm=arm,
                        meter=meter,
                        out_dir=tmp_path / "out",
                        model="gpt-6.1",
                        wire_api="responses",
                        effort=None,
                        timeout_secs=60,
                        offline=True,
                        registry=reg,
                    )
            finally:
                meter._server.server_close()

        self.assertFalse(res.passed)
        self.assertEqual(res.reward, 0.0)
        self.assertIsNone(res.infra_error)
        self.assertTrue(res.tests_injected_after_revoke)
        commit_cmd = next(c for c in calls if c[:2] == ["docker", "commit"])
        snap_img = commit_cmd[-1]
        self.assertTrue(snap_img.startswith("repro-snap:"))
        # Minimal trial MUST reset /tests & /logs/verifier in verify container before copying verify.sh,
        # and MUST NEVER read /logs/verifier/reward.txt!
        reset_idx = next(
            i for i, c in enumerate(calls) if c[:2] == ["docker", "exec"] and "rm -rf /tests /logs/verifier" in c[-1]
        )
        cp_verify_idx = next(
            i for i, c in enumerate(calls) if c[:2] == ["docker", "cp"] and c[-1].endswith(":/tests/verify.sh")
        )
        self.assertLess(reset_idx, cp_verify_idx)
        self.assertFalse(
            any(c[:2] == ["docker", "exec"] and c[-2:] == ["cat", "/logs/verifier/reward.txt"] for c in calls)
        )
        verify_name = calls[cp_verify_idx][-1].split(":", 1)[0]
        self.assertLess(
            calls.index(["docker", "rm", "-fv", verify_name]),
            calls.index(["docker", "rmi", "-f", snap_img]),
        )
        self.assertFalse(reg.has_container(verify_name))
        self.assertFalse(reg.has_image(snap_img))

        # (b) Minimal trial MUST fail closed if agent tampered with a protected verifier binary (e.g. /bin/sh).
        tamper_calls: list[list[str]] = []

        def fake_tamper_run(cmd: list[str], **_kw: object) -> subprocess.CompletedProcess:
            tamper_calls.append(cmd)
            if cmd[:3] == ["docker", "network", "inspect"]:
                return subprocess.CompletedProcess(cmd, 0, "172.20.0.1\n", "")
            if cmd[:2] == ["docker", "inspect"]:
                return subprocess.CompletedProcess(cmd, 0, "true\n", "")
            if cmd[:2] == ["docker", "diff"]:
                return subprocess.CompletedProcess(cmd, 0, "C /bin/sh\n", "")
            return subprocess.CompletedProcess(cmd, 0, "", "")

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            verify_sh = tmp_path / "verify.sh"
            verify_sh.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            fake_bin = tmp_path / "openmax"
            fake_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            os.chmod(fake_bin, 0o755)
            art = ToolArtifact("openmax", "local", fake_bin, True, "1.0", "0" * 64, "x86_64")
            arm = ArmSpec(name="openmax", kind="openmax", artifact=art)
            task = TaskSpec(
                task_id="min-tamper",
                fmt="minimal",
                root_dir=tmp_path,
                prompt="do not tamper",
                dockerfile=None,
                docker_image="alpine:3.20",
                workdir="/workspace",
                workspace_dir=None,
                tests_dir=None,
                verify_script=verify_sh,
                timeout_secs=60,
                verifier_timeout_secs=30,
                cpus=1.0,
                memory_mb=512,
                content_sha256="e" * 64,
            )
            meter = MeterProxy(
                upstream_base_url="http://127.0.0.1:9/v1",
                upstream_api_key="sk-dummy-min-tamper",
                out_dir=tmp_path / "out",
            )
            reg_t = _CleanupRegistry()
            try:
                with (
                    mock.patch("evals.repro.runner.subprocess.run", side_effect=fake_tamper_run),
                    mock.patch("evals.repro.runner._run_with_timeout", return_value=(0, "", "", False)),
                ):
                    res_t = _run_single_trial(
                        run_id="min02",
                        task=task,
                        image="alpine:3.20",
                        arm=arm,
                        meter=meter,
                        out_dir=tmp_path / "out",
                        model="gpt-6.1",
                        wire_api="responses",
                        effort=None,
                        timeout_secs=60,
                        offline=True,
                        registry=reg_t,
                    )
            finally:
                meter._server.server_close()

        self.assertFalse(res_t.passed)
        self.assertIsNotNone(res_t.infra_error)
        self.assertIn("/bin/sh", res_t.infra_error or "")
        self.assertFalse(any(c[:2] == ["docker", "commit"] for c in tamper_calls))
        self.assertFalse(any("repro-verify-" in " ".join(c) for c in tamper_calls))

    def test_fix2_volume_backed_container_preserved_restored_and_cleaned_up(self) -> None:
        # (a) `_inspect_volume_mounts` selects RW volume mounts (parent-first), skipping bind mounts & harness dirs.
        mounts_json = json.dumps(
            [
                {"Type": "bind", "Destination": "/opt/eval-tools/openmax", "RW": False},
                {"Type": "volume", "Destination": "/app/nested", "RW": True},
                {"Type": "volume", "Destination": "/app/", "RW": True},
                {"Type": "volume", "Destination": "/tests", "RW": True},
                {"Type": "volume", "Destination": "/tests/sub", "RW": True},
                {"Type": "volume", "Destination": "/logs/verifier", "RW": True},
                {"Type": "volume", "Destination": "/logs/verifier/nested", "RW": True},
                {"Type": "volume", "Destination": "/opt/eval-tools", "RW": True},
                {"Type": "volume", "Destination": "/readonly-vol", "RW": False},
                {"Type": "volume", "Destination": "/", "RW": True},
                {"Type": "tmpfs", "Destination": "/run", "RW": True},
            ]
        )
        with mock.patch(
            "evals.repro.runner.subprocess.run",
            return_value=subprocess.CompletedProcess([], 0, mounts_json + "\n", ""),
        ):
            self.assertEqual(_inspect_volume_mounts("repro-agent-vol"), ["/app", "/app/nested"])

        with mock.patch(
            "evals.repro.runner.subprocess.run",
            return_value=subprocess.CompletedProcess([], 1, "", "inspect failed"),
        ):
            with self.assertRaises(RuntimeError):
                _inspect_volume_mounts("repro-agent-vol")

        # (b) `_export_container_dir_tar` returns False for missing path and fails closed on daemon error.
        with tempfile.TemporaryDirectory() as tmp:
            out_tar = Path(tmp) / "missing.tar"
            with mock.patch(
                "evals.repro.runner.subprocess.run",
                return_value=subprocess.CompletedProcess(
                    [],
                    1,
                    b"",
                    b"Error response from daemon: Could not find the file /missing/. in container c\n",
                ),
            ):
                self.assertFalse(_export_container_dir_tar("c", "/missing", out_tar))
                self.assertFalse(out_tar.exists())

            with mock.patch(
                "evals.repro.runner.subprocess.run",
                return_value=subprocess.CompletedProcess([], 1, b"", b"permission denied"),
            ):
                with self.assertRaises(RuntimeError):
                    _export_container_dir_tar("c", "/app", out_tar)

        # (c) Full `_prepare_fresh_verifier` on a `VOLUME /app` + missing volume container:
        #     detects /app, tar-streams /app out of stopped agent, commits & destroys agent (`rm -fv`),
        #     launches `--network none` verifier, clears /app contents, restores exact tar bytes, and cleans up!
        _vol_buf = io.BytesIO()
        with tarfile.open(fileobj=_vol_buf, mode="w") as _vtf:
            _vinfo = tarfile.TarInfo(name="solution.py")
            _vdata = b"print('ok')\n"
            _vinfo.size = len(_vdata)
            _vtf.addfile(_vinfo, io.BytesIO(_vdata))
        vol_payload = _vol_buf.getvalue()
        restored_bytes: list[bytes] = []
        vol_calls: list[list[str]] = []

        agent_mounts = json.dumps(
            [
                {"Type": "bind", "Destination": "/opt/eval-tools/openmax", "RW": False},
                {"Type": "volume", "Destination": "/app", "RW": True},
                {"Type": "volume", "Destination": "/missing", "RW": True},
                {"Type": "volume", "Destination": "/tests", "RW": True},
                {"Type": "volume", "Destination": "/logs/verifier", "RW": True},
            ]
        )

        def fake_vol_run(cmd: list[str], **kw: object) -> subprocess.CompletedProcess:
            vol_calls.append(cmd)
            if cmd[:2] == ["docker", "diff"]:
                return subprocess.CompletedProcess(cmd, 0, "A /tmp/outside.txt\n", "")
            if cmd[:2] == ["docker", "inspect"] and "{{json .Mounts}}" in cmd:
                return subprocess.CompletedProcess(cmd, 0, agent_mounts + "\n", "")
            if cmd[:2] == ["docker", "inspect"]:
                return subprocess.CompletedProcess(cmd, 0, "true\n", "")
            if cmd[:3] == ["docker", "cp", "repro-agent-vol:/app/."]:
                stdout_fh = kw.get("stdout")
                if stdout_fh is not None and hasattr(stdout_fh, "write"):
                    stdout_fh.write(vol_payload)
                return subprocess.CompletedProcess(cmd, 0, b"", b"")
            if cmd[:3] == ["docker", "cp", "repro-agent-vol:/missing/."]:
                return subprocess.CompletedProcess(
                    cmd,
                    1,
                    b"",
                    b"Error response from daemon: Could not find the file /missing/. in container repro-agent-vol\n",
                )
            if cmd[:3] == ["docker", "cp", "-"]:
                stdin_fh = kw.get("stdin")
                if stdin_fh is not None and hasattr(stdin_fh, "read"):
                    restored_bytes.append(stdin_fh.read())
                return subprocess.CompletedProcess(cmd, 0, b"", b"")
            if cmd[:2] == ["docker", "top"]:
                return subprocess.CompletedProcess(cmd, 0, "PID\n5555\n", "")
            return subprocess.CompletedProcess(cmd, 0, "", "")

        vol_task = TaskSpec(
            task_id="vol-app-task",
            fmt="harbor",
            root_dir=Path("/tmp/vol-app-task"),
            prompt="edit /app and /tmp/outside.txt",
            dockerfile=None,
            docker_image="repro-vol-app:test",
            workdir="/app",
            workspace_dir=None,
            tests_dir=Path("/tmp/vol-app-task/tests"),
            verify_script=Path("/tmp/vol-app-task/tests/test.sh"),
            timeout_secs=60,
            verifier_timeout_secs=30,
            cpus=1.0,
            memory_mb=512,
            content_sha256="f" * 64,
        )
        reg_v = _CleanupRegistry()
        reg_v.add_network("repro-net-vol")
        reg_v.add_container("repro-relay-vol")
        reg_v.add_container("repro-agent-vol")

        with mock.patch("evals.repro.runner.subprocess.run", side_effect=fake_vol_run):
            _prepare_fresh_verifier(
                task=vol_task,
                agent_name="repro-agent-vol",
                relay_name="repro-relay-vol",
                net_name="repro-net-vol",
                verify_name="repro-verify-vol",
                snap_img="repro-snap:test-vol",
                registry=reg_v,
            )
            reg_v.cleanup_all()

        idx_stop = vol_calls.index(["docker", "stop", "-t", "0", "repro-agent-vol"])
        idx_diff = vol_calls.index(["docker", "diff", "repro-agent-vol"])
        idx_inspect = vol_calls.index(
            ["docker", "inspect", "--format", "{{json .Mounts}}", "repro-agent-vol"]
        )
        idx_cp_out = vol_calls.index(["docker", "cp", "repro-agent-vol:/app/.", "-"])
        idx_commit = vol_calls.index(["docker", "commit", "repro-agent-vol", "repro-snap:test-vol"])
        idx_rm_agent = vol_calls.index(["docker", "rm", "-fv", "repro-agent-vol"])
        idx_rm_relay = vol_calls.index(["docker", "rm", "-fv", "repro-relay-vol"])
        idx_rm_net = vol_calls.index(["docker", "network", "rm", "repro-net-vol"])
        idx_run_verify = next(
            i for i, c in enumerate(vol_calls) if c[:2] == ["docker", "run"] and "repro-verify-vol" in c
        )
        idx_clear_app = next(
            i
            for i, c in enumerate(vol_calls)
            if c[:2] == ["docker", "exec"] and "rm -rf -- /app/* /app/.[!.]* /app/..?*" in c[-1]
        )
        idx_cp_in = vol_calls.index(["docker", "cp", "-", "repro-verify-vol:/app/"])
        idx_rm_verify = vol_calls.index(["docker", "rm", "-fv", "repro-verify-vol"])
        idx_rmi_snap = vol_calls.index(["docker", "rmi", "-f", "repro-snap:test-vol"])

        self.assertLess(idx_stop, idx_diff)
        self.assertLess(idx_diff, idx_inspect)
        self.assertLess(idx_inspect, idx_cp_out)
        self.assertLess(idx_cp_out, idx_commit)
        self.assertLess(idx_commit, idx_rm_agent)
        self.assertLess(idx_rm_agent, idx_run_verify)
        self.assertLess(idx_rm_relay, idx_run_verify)
        self.assertLess(idx_rm_net, idx_run_verify)
        self.assertLess(idx_run_verify, idx_clear_app)
        self.assertLess(idx_clear_app, idx_cp_in)
        self.assertLess(idx_cp_in, idx_rm_verify)
        self.assertLess(idx_rm_verify, idx_rmi_snap)
        self.assertEqual(restored_bytes, [vol_payload])
        self.assertEqual(vol_calls[idx_run_verify][vol_calls[idx_run_verify].index("--network") + 1], "none")
        # Skipped harness volumes (/tests, /logs/verifier) and missing volume must NOT be restored.
        self.assertFalse(any("repro-verify-vol:/tests" in " ".join(c) for c in vol_calls))
        self.assertFalse(any("repro-verify-vol:/logs/verifier" in " ".join(c) for c in vol_calls))
        self.assertFalse(any("repro-verify-vol:/missing" in " ".join(c) for c in vol_calls))
        self.assertFalse(reg_v.has_container("repro-agent-vol"))
        self.assertFalse(reg_v.has_container("repro-verify-vol"))
        self.assertFalse(reg_v.has_image("repro-snap:test-vol"))
        self.assertFalse(reg_v.has_network("repro-net-vol"))
        self.assertEqual(reg_v._temp_dirs, set())

        # `_restore_volume_archive` refuses root `/` defensively.
        with self.assertRaises(RuntimeError):
            _restore_volume_archive("repro-verify-vol", "/", Path("/dev/null"))

    def test_fix2_run_single_trial_harbor_grades_in_fresh_verifier_and_cleans_snapshot(self) -> None:
        calls: list[list[str]] = []
        run_cmds: list[list[str]] = []

        def fake_subproc_run(cmd: list[str], **_kw: object) -> subprocess.CompletedProcess:
            calls.append(cmd)
            if cmd[:3] == ["docker", "network", "inspect"]:
                return subprocess.CompletedProcess(cmd, 0, "172.20.0.1\n", "")
            if cmd[:2] == ["docker", "inspect"] and "{{json .Mounts}}" in cmd:
                return subprocess.CompletedProcess(cmd, 0, "[]\n", "")
            if cmd[:2] == ["docker", "inspect"]:
                return subprocess.CompletedProcess(cmd, 0, "true\n", "")
            if cmd[:2] == ["docker", "diff"]:
                return subprocess.CompletedProcess(cmd, 0, "C /app\nC /app/main.py\n", "")
            if cmd[:2] == ["docker", "top"]:
                return subprocess.CompletedProcess(cmd, 0, "PID\n12345\n", "")
            if cmd[:2] == ["docker", "exec"] and cmd[-2:] == ["cat", "/logs/verifier/reward.txt"]:
                return subprocess.CompletedProcess(cmd, 0, "1.0\n", "")
            return subprocess.CompletedProcess(cmd, 0, "", "")

        def fake_run_with_timeout(
            cmd: list[str], **_kw: object
        ) -> tuple[int, str, str, bool]:
            run_cmds.append(cmd)
            return 0, "ok\n", "", False

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            tests_dir = tmp_path / "tests"
            tests_dir.mkdir()
            (tests_dir / "test.sh").write_text("#!/bin/sh\necho 1 > /logs/verifier/reward.txt\n", encoding="utf-8")
            fake_bin = tmp_path / "openmax"
            fake_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            os.chmod(fake_bin, 0o755)
            art = ToolArtifact("openmax", "local", fake_bin, True, "1.0", "0" * 64, "x86_64")
            arm = ArmSpec(name="openmax", kind="openmax", artifact=art)
            task = TaskSpec(
                task_id="harbor-e2e-unit",
                fmt="harbor",
                root_dir=tmp_path,
                prompt="solve harbor",
                dockerfile=None,
                docker_image="alpine:3.20",
                workdir="/app",
                workspace_dir=None,
                tests_dir=tests_dir,
                verify_script=tests_dir / "test.sh",
                timeout_secs=60,
                verifier_timeout_secs=30,
                cpus=1.0,
                memory_mb=512,
                content_sha256="c" * 64,
            )
            meter = MeterProxy(
                upstream_base_url="http://127.0.0.1:9/v1",
                upstream_api_key="sk-dummy-harbor-unit",
                out_dir=tmp_path / "out",
            )
            reg = _CleanupRegistry()
            try:
                with (
                    mock.patch("evals.repro.runner.subprocess.run", side_effect=fake_subproc_run),
                    mock.patch("evals.repro.runner._run_with_timeout", side_effect=fake_run_with_timeout),
                ):
                    res = _run_single_trial(
                        run_id="abc123",
                        task=task,
                        image="alpine:3.20",
                        arm=arm,
                        meter=meter,
                        out_dir=tmp_path / "out",
                        model="gpt-6.1",
                        wire_api="responses",
                        effort=None,
                        timeout_secs=60,
                        offline=True,
                        registry=reg,
                    )
            finally:
                meter._server.server_close()

        self.assertTrue(res.passed, res.infra_error)
        self.assertEqual(res.reward, 1.0)
        self.assertIsNone(res.infra_error)
        self.assertTrue(res.tests_injected_after_revoke)

        # Agent ran inside repro-agent-*, verifier ran inside fresh repro-verify-*!
        self.assertEqual(len(run_cmds), 2)
        agent_exec, verify_exec = run_cmds
        agent_name = next(tok for tok in agent_exec if tok.startswith("repro-agent-"))
        verify_name = next(tok for tok in verify_exec if tok.startswith("repro-verify-"))
        self.assertNotEqual(agent_name, verify_name)

        # Both agent and verifier launched with `--entrypoint ""`, verifier with `--network none`.
        agent_run = next(c for c in calls if c[:2] == ["docker", "run"] and agent_name in c)
        verify_run = next(c for c in calls if c[:2] == ["docker", "run"] and verify_name in c)
        self.assertEqual(agent_run[agent_run.index("--entrypoint") + 1], "")
        self.assertEqual(verify_run[verify_run.index("--entrypoint") + 1], "")
        self.assertEqual(verify_run[verify_run.index("--network") + 1], "none")

        # Snapshot image committed and cleaned up with `docker rmi -f` AFTER `docker rm -fv verify_name`.
        commit_cmd = next(c for c in calls if c[:2] == ["docker", "commit"])
        snap_img = commit_cmd[-1]
        self.assertTrue(snap_img.startswith("repro-snap:"))
        self.assertIn(["docker", "cp", f"{tests_dir}/.", f"{verify_name}:/tests/"], calls)
        self.assertIn(["docker", "exec", verify_name, "cat", "/logs/verifier/reward.txt"], calls)
        idx_rm_verify = calls.index(["docker", "rm", "-fv", verify_name])
        idx_rmi_snap = calls.index(["docker", "rmi", "-f", snap_img])
        self.assertLess(idx_rm_verify, idx_rmi_snap)
        self.assertFalse(reg.has_container(verify_name))
        self.assertFalse(reg.has_image(snap_img))

    # #3: Bundle portable Node runtime + ld-linux + wrappers for npm-based rivals.
    def test_fix3_rival_bundles_portable_node_runtime(self) -> None:
        script = build_rival_install_script("@openai/codex@0.121.0", "codex")
        self.assertIn("cp -L \"$NODE_BIN\" /out/runtime/node", script)
        self.assertIn("/out/runtime/ld-linux", script)
        self.assertIn("/out/runtime/lib/", script)
        self.assertIn("/out/bin/node", script)
        self.assertIn("--library-path", script)
        self.assertIn("export PATH=\"$SELF_DIR/bin:$PATH\"", script)
        self.assertIn("/out/bin/codex --version", script)

        # Every npm rival invocation routes through /opt/eval-tools/<rival>/bin/<rival> with PATH prepended.
        with tempfile.TemporaryDirectory() as tmp:
            fake_dir = Path(tmp) / "prefix"
            fake_dir.mkdir()
            art = ToolArtifact("x", "npm:test", fake_dir, False, "1.0", "0" * 64, "x86_64")
            for kind in ("codex", "pi", "opencode", "claude"):
                inv = build_arm_invocation(
                    ArmSpec(name=kind, kind=kind, artifact=art),
                    trial_id="t-node",
                    trial_token="tok_node",
                    model="gpt-6.1",
                    wire_api="anthropic" if kind == "claude" else "responses",
                    effort="medium",
                    workdir="/workspace",
                )
                cmd_str = " ".join(inv.command)
                self.assertIn(f"/opt/eval-tools/{kind}/bin/{kind}", cmd_str)
                self.assertIn(f'PATH="/opt/eval-tools/{kind}/bin:$PATH"', cmd_str)

            # Old pre-fix rival cache missing bin/node MUST NOT pass offline cache check.
            arch = detect_linux_arch()
            stale_entry = Path(tmp) / "rivals" / f"codex-0.121.0-{arch}"
            (stale_entry / "prefix" / "node_modules" / ".bin").mkdir(parents=True)
            (stale_entry / "prefix" / "node_modules" / ".bin" / "codex").write_text("#!/bin/sh\n", encoding="utf-8")
            (stale_entry / "artifact.json").write_text(json.dumps({"sha256": "0" * 64}), encoding="utf-8")
            with self.assertRaises(RuntimeError):
                resolve_rival("codex", cache_dir=Path(tmp), offline=True, arch_override=arch)

    # #4: In-flight spend reservation prevents parallel requests from exceeding cap_usd.
    def test_fix4_parallel_calls_cannot_exceed_cap_via_reservation(self) -> None:
        started = threading.Event()
        release = threading.Event()

        def slow_responder(_path: str, _wire: str, _hdrs: dict, body: dict) -> tuple[int, str, list[bytes]]:
            started.set()
            release.wait(timeout=5.0)
            payload = {
                "id": "resp_slow",
                "model": body.get("model", "gpt-6.1"),
                "usage": {
                    "input_tokens": 100,
                    "input_tokens_details": {"cached_tokens": 0},
                    "output_tokens": 50,
                    "output_tokens_details": {"reasoning_tokens": 0},
                },
            }
            return 200, "application/json", [json.dumps(payload).encode("utf-8")]

        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            secret = "sk-parallel-cap-test-secret-1234567890"
            price = parse_price_override("100.0,10.0,100.0")
            with MockUpstreamServer(expected_api_key=secret, custom_responder=slow_responder) as upstream:
                with MeterProxy(
                    upstream_base_url=upstream.base_url,
                    upstream_api_key=secret,
                    out_dir=out_dir,
                    wire_api="responses",
                    price=price,
                    cap_usd=0.05,
                ) as meter:
                    tok = meter.register_trial("t-par", "openmax", "task-par")
                    req_body = {
                        "model": "gpt-6.1",
                        "max_output_tokens": 400,
                        "input": "hello",
                    }
                    headers = {"Authorization": f"Bearer {tok}"}

                    with ThreadPoolExecutor(max_workers=6) as pool:
                        f0 = pool.submit(_http_post, meter.port, "/t/t-par/v1/responses", req_body, headers)
                        self.assertTrue(started.wait(timeout=5.0))
                        # Reservation must be active while request #0 is in flight.
                        self.assertGreater(meter.reserved_usd, 0.0)
                        others = [
                            pool.submit(_http_post, meter.port, "/t/t-par/v1/responses", req_body, headers)
                            for _ in range(5)
                        ]
                        other_statuses = [f.result()[0] for f in others]
                        self.assertEqual(other_statuses, [402, 402, 402, 402, 402])
                        release.set()
                        st0, _ = f0.result()
                        self.assertEqual(st0, 200)

                    # Only the single admitted request reached upstream; reservation cleanly released.
                    self.assertEqual(len(upstream.received_requests), 1)
                    self.assertAlmostEqual(meter.reserved_usd, 0.0, places=9)
                    self.assertGreater(meter.total_cost_usd, 0.0)

    # #5: Unlisted models without --prices fail fast at CLI startup on paid runs.
    def test_fix5_unlisted_model_fails_fast_on_paid_runs(self) -> None:
        with self.assertRaises(ValueError) as ctx:
            require_price_for_run("unlisted-mystery-model-9000", override=None, allow_unpriced=False)
        self.assertIn("--prices in,cached,out[,write]", str(ctx.exception))

        # Passing explicit --prices succeeds, and --mock-upstream (allow_unpriced=True) succeeds.
        p = require_price_for_run("unlisted-mystery-model-9000", override="1.5,0.15,6.0", allow_unpriced=False)
        self.assertIsNotNone(p)
        self.assertEqual(p.input_per_m, 1.5)
        self.assertIsNone(require_price_for_run("unlisted-mystery-model-9000", override=None, allow_unpriced=True))

        # CLI main() fails fast with exit code 1 and clear stderr message before touching Docker.
        err_buf = io.StringIO()
        with contextlib.redirect_stderr(err_buf):
            rc = cli_main(["--model", "unlisted-mystery-model-9000", "--tasks", "smoke"])
        self.assertEqual(rc, 1)
        self.assertIn("--prices in,cached,out[,write]", err_buf.getvalue())

        # MeterProxy defense-in-depth rejects require_price=True with price=None.
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(ValueError):
                MeterProxy(
                    upstream_base_url="http://127.0.0.1:9/v1",
                    upstream_api_key="sk-dummy",
                    out_dir=Path(tmp),
                    price=None,
                    require_price=True,
                )

    # #6: Disconnected clients still record observed TokenUsage and charge spent_usd.
    def test_fix6_disconnected_client_preserves_observed_usage_and_cost(self) -> None:
        first_chunk_sent = threading.Event()
        allow_second_chunk = threading.Event()

        def chunked_anthropic_responder(
            _path: str, _wire: str, _hdrs: dict, body: dict
        ) -> tuple[int, str, list[bytes]]:
            # Emit message_start first, then wait briefly so client drops before message_delta.
            ev1 = {
                "type": "message_start",
                "message": {
                    "id": "msg_disc",
                    "type": "message",
                    "role": "assistant",
                    "model": body.get("model", "claude-sonnet-5"),
                    "content": [],
                    "usage": {
                        "input_tokens": 800,
                        "cache_read_input_tokens": 200,
                        "cache_creation_input_tokens": 100,
                        "output_tokens": 1,
                    },
                },
            }
            ev2 = {
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "x" * 16384},
            }
            ev3 = {
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 60},
            }
            chunks = [
                f"event: message_start\ndata: {json.dumps(ev1)}\n\n".encode("utf-8"),
                f"event: content_block_delta\ndata: {json.dumps(ev2)}\n\n".encode("utf-8"),
                f"event: message_delta\ndata: {json.dumps(ev3)}\n\n".encode("utf-8"),
                b'event: message_stop\ndata: {"type":"message_stop"}\n\n',
            ]
            return 200, "text/event-stream", chunks

        class _SlowMockUpstream(MockUpstreamServer):
            def _write_response(self, handler, status, content_type, chunks):
                handler.send_response(status)
                handler.send_header("Content-Type", content_type)
                handler.send_header("Transfer-Encoding", "chunked")
                handler.send_header("Connection", "close")
                handler.end_headers()
                for idx, chunk in enumerate(chunks):
                    handler.wfile.write(f"{len(chunk):x}\r\n".encode("ascii"))
                    handler.wfile.write(chunk)
                    handler.wfile.write(b"\r\n")
                    handler.wfile.flush()
                    if idx == 0:
                        first_chunk_sent.set()
                        allow_second_chunk.wait(timeout=3.0)
                handler.wfile.write(b"0\r\n\r\n")
                handler.wfile.flush()

        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            secret = "sk-disconnect-test-secret-1234567890"
            price = parse_price_override("3.0,0.3,15.0,3.75")
            with _SlowMockUpstream(
                expected_api_key=secret,
                custom_responder=chunked_anthropic_responder,
            ) as upstream:
                with MeterProxy(
                    upstream_base_url=upstream.base_url,
                    upstream_api_key=secret,
                    out_dir=out_dir,
                    wire_api="anthropic",
                    price=price,
                    cap_usd=10.0,
                    disconnect_drain_secs=2.0,
                ) as meter:
                    tok = meter.register_trial("t-disc", "openmax", "task-disc")
                    payload = json.dumps(
                        {
                            "model": "claude-sonnet-5",
                            "stream": True,
                            "messages": [{"role": "user", "content": "hi"}],
                        }
                    ).encode("utf-8")
                    raw_req = (
                        f"POST /t/t-disc/v1/messages HTTP/1.1\r\n"
                        f"Host: 127.0.0.1:{meter.port}\r\n"
                        f"x-api-key: {tok}\r\n"
                        f"anthropic-version: 2023-06-01\r\n"
                        f"Content-Type: application/json\r\n"
                        f"Content-Length: {len(payload)}\r\n"
                        f"Connection: close\r\n\r\n"
                    ).encode("utf-8") + payload

                    sock = socket.create_connection(("127.0.0.1", meter.port), timeout=5)
                    sock.sendall(raw_req)
                    self.assertTrue(first_chunk_sent.wait(timeout=5.0))
                    # Read headers + first event, then abruptly close TCP socket with RST/FIN.
                    first_bytes = sock.recv(4096)
                    self.assertIn(b"200", first_bytes)
                    sock.close()
                    allow_second_chunk.set()

                    # Wait for MeterProxy to finish draining and record the request.
                    deadline = time.monotonic() + 5.0
                    summary = meter.get_trial_summary("t-disc")
                    while summary["requests"] < 1 and time.monotonic() < deadline:
                        time.sleep(0.05)
                        summary = meter.get_trial_summary("t-disc")

                    self.assertEqual(summary["requests"], 1)
                    self.assertEqual(summary["uncached_input_tokens"], 800)
                    self.assertEqual(summary["cached_input_tokens"], 200)
                    self.assertEqual(summary["cache_write_tokens"], 100)
                    self.assertEqual(summary["output_tokens"], 60)
                    self.assertGreater(summary["cost_usd"], 0.0)
                    self.assertAlmostEqual(meter.total_cost_usd, summary["cost_usd"], places=6)
                    self.assertAlmostEqual(meter.reserved_usd, 0.0, places=9)

                    rows = [
                        json.loads(line)
                        for line in (out_dir / "meter-requests.jsonl").read_text(encoding="utf-8").splitlines()
                        if line.strip()
                    ]
                    self.assertEqual(len(rows), 1)
                    self.assertEqual(rows[0]["status"], 499)
                    self.assertEqual(rows[0]["error_type"], "client_disconnected")
                    self.assertGreater(rows[0]["cost_usd"], 0.0)

    # #7: HTTP 200 without usage records usage_missing=True and FAILS integrity audit.
    def test_fix7_missing_usage_marked_and_fails_integrity_audit(self) -> None:
        def no_usage_responder(
            _path: str, _wire: str, _hdrs: dict, body: dict
        ) -> tuple[int, str, list[bytes]]:
            resp = {
                "id": "chatcmpl_no_usage",
                "object": "chat.completion",
                "model": body.get("model", "gpt-6.1"),
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
            }
            return 200, "application/json", [json.dumps(resp).encode("utf-8")]

        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            secret = "sk-nousage-secret-1234567890"
            price = parse_price_override("2.5,0.25,15.0")
            with MockUpstreamServer(expected_api_key=secret, custom_responder=no_usage_responder) as upstream:
                with MeterProxy(
                    upstream_base_url=upstream.base_url,
                    upstream_api_key=secret,
                    out_dir=out_dir,
                    wire_api="chat",
                    price=price,
                ) as meter:
                    tok = meter.register_trial("t-nousage", "openmax", "task-1")
                    st, _ = _http_post(
                        meter.port,
                        "/t/t-nousage/v1/chat/completions",
                        {"model": "gpt-6.1", "stream": False, "messages": [{"role": "user", "content": "hi"}]},
                        {"Authorization": f"Bearer {tok}"},
                    )
                    self.assertEqual(st, 200)
                    summary = meter.revoke_trial("t-nousage")

            self.assertEqual(summary["usage_missing_count"], 1)
            rows = [
                json.loads(line)
                for line in (out_dir / "meter-requests.jsonl").read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertEqual(len(rows), 1)
            self.assertTrue(rows[0]["usage_missing"])
            self.assertEqual(rows[0]["cost_source"], "usage_missing")

            now = time.time()
            trials = [
                {
                    "trial_id": "t-nousage",
                    "task_id": "task-1",
                    "arm": "openmax",
                    "passed": True,
                    "reward": 1.0,
                    "wall_secs": 1.0,
                    "agent_exit_code": 0,
                    "verify_exit_code": 0,
                    "timed_out": False,
                    "infra_error": None,
                    "token_revoked_at": now,
                    "tests_copied_at": now + 0.1,
                    "tests_injected_after_revoke": True,
                    "pre_agent_leak_check_passed": True,
                    "meter_summary": summary,
                }
            ]
            audit = run_integrity_audit(
                out_dir=out_dir,
                trials=trials,
                expected_arms=["openmax"],
                expected_tasks=["task-1"],
                expected_model="gpt-6.1",
                expected_effort=None,
            )
            by_name = {c["name"]: c for c in audit["checks"]}
            self.assertFalse(by_name["http_200_only"]["passed"])
            self.assertFalse(audit["all_passed"])
            self.assertTrue(any("usage_missing=True" in v for v in by_name["http_200_only"]["violations"]))

    # #8: Editing any workspace/ or environment/ file invalidates task.content_sha256 (Docker build tag).
    def test_fix8_edited_workspace_or_environment_changes_task_hash(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            # Minimal Dockerfile task
            mdir = Path(tmp) / "min-task"
            (mdir / "workspace").mkdir(parents=True)
            (mdir / "prompt.txt").write_text("Fix app.py\n", encoding="utf-8")
            (mdir / "verify.sh").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            (mdir / "Dockerfile").write_text("FROM python:3.12-slim\nWORKDIR /workspace\nCOPY workspace/ /workspace/\n", encoding="utf-8")
            (mdir / "workspace" / "app.py").write_text("x = 1\n", encoding="utf-8")

            h1 = load_task(mdir).content_sha256
            (mdir / "workspace" / "app.py").write_text("x = 2\n", encoding="utf-8")
            h2 = load_task(mdir).content_sha256
            self.assertNotEqual(h1, h2)

            (mdir / "workspace" / "extra.py").write_text("y = 3\n", encoding="utf-8")
            h3 = load_task(mdir).content_sha256
            self.assertNotEqual(h2, h3)

            # Harbor task
            hdir = Path(tmp) / "harbor-task"
            (hdir / "environment").mkdir(parents=True)
            (hdir / "tests").mkdir()
            (hdir / "solution").mkdir()
            (hdir / "task.toml").write_text('[environment]\nworkdir = "/app"\n', encoding="utf-8")
            (hdir / "instruction.md").write_text("Fix setup.py\n", encoding="utf-8")
            (hdir / "tests" / "test.sh").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            (hdir / "environment" / "Dockerfile").write_text("FROM alpine:3.20\nWORKDIR /app\nCOPY setup.py /app/\n", encoding="utf-8")
            (hdir / "environment" / "setup.py").write_text("v = 1\n", encoding="utf-8")
            (hdir / "solution" / "solve.sh").write_text("#!/bin/sh\necho a\n", encoding="utf-8")

            hh1 = load_task(hdir).content_sha256
            (hdir / "environment" / "setup.py").write_text("v = 2\n", encoding="utf-8")
            hh2 = load_task(hdir).content_sha256
            self.assertNotEqual(hh1, hh2)
            # Editing excluded solution/ must not affect build context hash.
            (hdir / "solution" / "solve.sh").write_text("#!/bin/sh\necho b\n", encoding="utf-8")
            hh3 = load_task(hdir).content_sha256
            self.assertEqual(hh2, hh3)

    # #9: Image-only minimal tasks reject nested tests/, solution/, verify.sh, test.sh, and escaping symlinks.
    def test_fix9_image_only_minimal_task_rejects_forbidden_workspace_files(self) -> None:
        for rel_bad in (
            "tests/test_secret.py",
            "solution/solve.sh",
            "verify.sh",
            "test.sh",
            "nested/tests/leak.txt",
        ):
            with tempfile.TemporaryDirectory() as tmp:
                tdir = Path(tmp) / "img-task"
                ws = tdir / "workspace"
                ws.mkdir(parents=True)
                (tdir / "prompt.txt").write_text("Do the task\n", encoding="utf-8")
                (tdir / "verify.sh").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
                (tdir / "image.txt").write_text("python:3.12-slim\n", encoding="utf-8")
                (ws / "app.py").write_text("print(1)\n", encoding="utf-8")

                # Clean task loads and stages cleanly first.
                clean_spec = load_task(tdir)
                staged = validate_and_stage_workspace(ws, Path(tmp) / "staged-clean")
                self.assertTrue((staged / "app.py").is_file())

                # Plant forbidden file inside workspace/ -> load_task, validate_and_stage_workspace,
                # AND _copy_minimal_workspace MUST all reject with TaskLeakError before docker cp!
                bad_path = ws / rel_bad
                bad_path.parent.mkdir(parents=True, exist_ok=True)
                bad_path.write_text("SECRET\n", encoding="utf-8")

                with self.assertRaises(TaskLeakError, msg=f"load_task failed to reject {rel_bad}"):
                    load_task(tdir)
                with self.assertRaises(TaskLeakError, msg=f"stage failed to reject {rel_bad}"):
                    validate_and_stage_workspace(ws, Path(tmp) / "staged-bad")
                with mock.patch("evals.repro.runner.subprocess.run") as mock_run:
                    with self.assertRaises(TaskLeakError):
                        _copy_minimal_workspace("fake-container", clean_spec, _CleanupRegistry())
                    mock_run.assert_not_called()

        # Escaping symlink inside workspace/ -> rejected fail-closed.
        with tempfile.TemporaryDirectory() as tmp:
            tdir = Path(tmp) / "img-symlink"
            ws = tdir / "workspace"
            ws.mkdir(parents=True)
            (tdir / "prompt.txt").write_text("Do the task\n", encoding="utf-8")
            (tdir / "verify.sh").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            (tdir / "image.txt").write_text("python:3.12-slim\n", encoding="utf-8")
            os.symlink("../verify.sh", ws / "escape_link")
            with self.assertRaises(TaskLeakError):
                load_task(tdir)
            with self.assertRaises(TaskLeakError):
                validate_and_stage_workspace(ws, Path(tmp) / "staged-link")

    # #10: OpenCode forwards --effort into opencode.json + --variant and rejects unsupported efforts.
    def test_fix10_opencode_forwards_effort_and_rejects_unsupported(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fake = Path(tmp) / "prefix"
            fake.mkdir()
            art = ToolArtifact("opencode", "npm:opencode-ai", fake, False, "1.2.15", "0" * 64, "x86_64")
            arm = ArmSpec(name="opencode", kind="opencode", artifact=art)

            # OpenAI Responses wire -> @ai-sdk/openai + options.reasoningEffort + variants + --variant
            inv_resp = build_arm_invocation(
                arm,
                trial_id="t-oc-1",
                trial_token="tok_oc",
                model="gpt-6.1",
                wire_api="responses",
                effort="high",
                workdir="/workspace",
            )
            cfg_resp = json.loads(inv_resp.files["/tmp/eval-home/.config/opencode/opencode.json"])
            self.assertEqual(cfg_resp["provider"]["eval"]["npm"], "@ai-sdk/openai")
            self.assertEqual(cfg_resp["provider"]["eval"]["models"]["gpt-6.1"]["options"]["reasoningEffort"], "high")
            self.assertEqual(cfg_resp["provider"]["eval"]["models"]["gpt-6.1"]["variants"]["high"]["reasoningEffort"], "high")
            self.assertIn("--variant high", " ".join(inv_resp.command))

            # OpenAI Chat wire -> @ai-sdk/openai-compatible + reasoningEffort
            inv_chat = build_arm_invocation(
                arm,
                trial_id="t-oc-2",
                trial_token="tok_oc",
                model="deepseek-v4",
                wire_api="chat",
                effort="xhigh",
                workdir="/workspace",
            )
            cfg_chat = json.loads(inv_chat.files["/tmp/eval-home/.config/opencode/opencode.json"])
            self.assertEqual(cfg_chat["provider"]["eval"]["npm"], "@ai-sdk/openai-compatible")
            self.assertEqual(cfg_chat["provider"]["eval"]["models"]["deepseek-v4"]["options"]["reasoningEffort"], "xhigh")
            self.assertIn("--variant xhigh", " ".join(inv_chat.command))

            # Anthropic wire -> @ai-sdk/anthropic + options.effort + variants + --variant
            inv_anth = build_arm_invocation(
                arm,
                trial_id="t-oc-3",
                trial_token="tok_oc",
                model="claude-opus-5",
                wire_api="anthropic",
                effort="max",
                workdir="/workspace",
            )
            cfg_anth = json.loads(inv_anth.files["/tmp/eval-home/.config/opencode/opencode.json"])
            self.assertEqual(cfg_anth["provider"]["eval"]["npm"], "@ai-sdk/anthropic")
            self.assertEqual(cfg_anth["provider"]["eval"]["models"]["claude-opus-5"]["options"]["effort"], "max")
            self.assertIn("--variant max", " ".join(inv_anth.command))

            # Unsupported effort levels MUST fail closed.
            with self.assertRaises(ValueError):
                validate_arm_effort(arm, "responses", "max")
            with self.assertRaises(ValueError):
                validate_arm_effort(arm, "anthropic", "minimal")
            with self.assertRaises(ValueError):
                validate_arm_effort(arm, "responses", "turbo-invalid")

    # #11: Tasks sharing first 40+ characters produce distinct, deterministic trial_ids.
    def test_fix11_similar_long_task_names_produce_distinct_trial_ids(self) -> None:
        t1 = "django__django-very-long-shared-prefix-exceeding-forty-characters-case-alpha"
        t2 = "django__django-very-long-shared-prefix-exceeding-forty-characters-case-beta"
        id1 = make_trial_id("openmax", t1)
        id2 = make_trial_id("openmax", t2)
        self.assertNotEqual(id1, id2)
        self.assertEqual(id1, make_trial_id("openmax", t1))
        self.assertTrue(id1.endswith("-" + hashlib.sha256(t1.encode("utf-8")).hexdigest()[:8]))
        self.assertTrue(id2.endswith("-" + hashlib.sha256(t2.encode("utf-8")).hexdigest()[:8]))
        self.assertRegex(f"/t/{id1}/v1/responses", _TRIAL_PATH_RE)
        self.assertRegex(f"/t/{id2}/v1/responses", _TRIAL_PATH_RE)

        # Even punctuation/case-only differences never collide.
        self.assertNotEqual(make_trial_id("openmax", "task_a"), make_trial_id("openmax", "task-a"))
        self.assertNotEqual(make_trial_id("openmax", "TaskA"), make_trial_id("openmax", "taska"))

        # Both register cleanly in MeterProxy without ValueError.
        with tempfile.TemporaryDirectory() as tmp:
            meter = MeterProxy(
                upstream_base_url="http://127.0.0.1:9/v1",
                upstream_api_key="sk-dummy",
                out_dir=Path(tmp),
            )
            try:
                tok1 = meter.register_trial(id1, "openmax", t1)
                tok2 = meter.register_trial(id2, "openmax", t2)
                self.assertNotEqual(tok1, tok2)
            finally:
                meter._server.server_close()

    # #12: Inline custom arm JSON works via --vs without comma-splitting inside {...}.
    def test_fix12_inline_vs_arm_json_parses_cleanly(self) -> None:
        inline = json.dumps(
            {
                "name": "inline-arm",
                "env": {"MY_URL": "{base_url}", "TAGS": "a,b,c"},
                "command": ["sh", "-c", "echo '{model},ok' && cat {prompt_file}"],
            }
        )
        self.assertEqual(split_vs_spec(inline), [inline])
        combined = f"codex,{inline},pi@0.67.6"
        self.assertEqual(split_vs_spec(combined), ["codex", inline, "pi@0.67.6"])

        with tempfile.TemporaryDirectory() as tmp:
            fake_om = Path(tmp) / "openmax"
            fake_om.write_text("#!/bin/sh\necho 'openmax 2026.12.11'\n", encoding="utf-8")
            os.chmod(fake_om, 0o755)

            arms = resolve_arms(
                openmax_spec=f"local:{fake_om}",
                vs_specs=[inline],
                cache_dir=Path(tmp) / "cache",
                offline=True,
            )
            self.assertEqual([a.name for a in arms], ["openmax", "inline-arm"])
            inv = build_arm_invocation(
                arms[1],
                trial_id="t-inline",
                trial_token="tok_inline",
                model="gpt-6.1",
                wire_api="responses",
                effort=None,
                workdir="/workspace",
            )
            self.assertEqual(inv.env["MY_URL"], "http://127.0.0.1:18080/t/t-inline/v1")
            self.assertEqual(inv.env["TAGS"], "a,b,c")
            self.assertIn("echo 'gpt-6.1,ok'", inv.command[-1])

    # #4b: Strict hard cap across N=8 concurrent calls, omitted max_tokens default (16_384), and zero under-reservation.
    def test_fix4_strict_cap_eight_concurrent_and_no_sequential_under_reservation(self) -> None:
        price = parse_price_override("100.0,10.0,100.0")
        raw_omitted = json.dumps({"model": "gpt-6.1", "input": "hello world"}).encode("utf-8")
        est_omitted = _estimate_request_reserve_usd(
            {"model": "gpt-6.1", "input": "hello world"}, raw_omitted, price
        )
        expected_in = (len(raw_omitted) + 2) // 3
        self.assertEqual(DEFAULT_RESERVE_OUTPUT_TOKENS, 16_384)
        self.assertAlmostEqual(
            est_omitted,
            compute_cost_usd(price, expected_in, 0, 16_384),
            places=9,
        )
        # Conflicting max token fields take the conservative maximum.
        est_multi = _estimate_request_reserve_usd(
            {"model": "gpt-6.1", "max_tokens": 10, "max_output_tokens": 500},
            raw_omitted,
            price,
        )
        self.assertAlmostEqual(
            est_multi,
            compute_cost_usd(price, expected_in, 0, 500),
            places=9,
        )

        # (a) N=8 concurrent requests with explicit max_output_tokens=200 (est_usd ~ $0.022) at cap_usd=$0.05.
        # Exactly 2 concurrent calls fit ($0.044 <= $0.05); the other 6 MUST receive HTTP 402.
        admitted_count = 0
        admitted_lock = threading.Lock()
        two_in_flight = threading.Event()
        release_upstream = threading.Event()

        def slow_cap_responder(
            _path: str, _wire: str, _hdrs: dict, body: dict
        ) -> tuple[int, str, list[bytes]]:
            nonlocal admitted_count
            with admitted_lock:
                admitted_count += 1
                if admitted_count >= 2:
                    two_in_flight.set()
            release_upstream.wait(timeout=5.0)
            payload = {
                "id": "resp_cap8",
                "model": body.get("model", "gpt-6.1"),
                "usage": {
                    "input_tokens": 80,
                    "input_tokens_details": {"cached_tokens": 0},
                    "output_tokens": 100,
                    "output_tokens_details": {"reasoning_tokens": 0},
                },
            }
            return 200, "application/json", [json.dumps(payload).encode("utf-8")]

        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            secret = "sk-cap8-concurrent-secret-1234567890"
            with MockUpstreamServer(expected_api_key=secret, custom_responder=slow_cap_responder) as upstream:
                with MeterProxy(
                    upstream_base_url=upstream.base_url,
                    upstream_api_key=secret,
                    out_dir=out_dir,
                    wire_api="responses",
                    price=price,
                    cap_usd=0.05,
                ) as meter:
                    tok = meter.register_trial("t-cap8", "openmax", "task-cap8")
                    req_body = {"model": "gpt-6.1", "max_output_tokens": 200, "input": "hello"}
                    headers = {"Authorization": f"Bearer {tok}"}
                    barrier = threading.Barrier(8)

                    def _fire() -> int:
                        barrier.wait(timeout=5.0)
                        st, _ = _http_post(meter.port, "/t/t-cap8/v1/responses", req_body, headers)
                        return st

                    with ThreadPoolExecutor(max_workers=8) as pool:
                        futs = [pool.submit(_fire) for _ in range(8)]
                        self.assertTrue(two_in_flight.wait(timeout=5.0))
                        # Let the remaining 6 threads hit the proxy and fail fast with 402 while 2 are in flight.
                        deadline = time.monotonic() + 5.0
                        while sum(1 for f in futs if f.done()) < 6 and time.monotonic() < deadline:
                            time.sleep(0.02)
                        release_upstream.set()
                        statuses = [f.result() for f in futs]

                    self.assertEqual(statuses.count(200), 2, statuses)
                    self.assertEqual(statuses.count(402), 6, statuses)
                    self.assertEqual(len(upstream.received_requests), 2)
                    self.assertLessEqual(meter.total_cost_usd, 0.05)
                    self.assertAlmostEqual(meter.total_cost_usd, 0.036, places=6)
                    self.assertEqual(meter.reserved_usd, 0.0)

                    # Sequential call when spent=$0.036, reserved=$0.0, est=$0.022 ($0.058 > $0.05) MUST return 402.
                    st_seq, body_seq = _http_post(meter.port, "/t/t-cap8/v1/responses", req_body, headers)
                    self.assertEqual(st_seq, 402)
                    self.assertIn(b"budget_exceeded", body_seq)
                    self.assertEqual(len(upstream.received_requests), 2)
                    self.assertLessEqual(meter.total_cost_usd, 0.05)

        # (b) Unconditional hard cap: when single-request est_usd > cap_usd, EVEN THE VERY FIRST
        # request (sequential OR N=8 parallel) MUST be rejected with HTTP 402 and NEVER reach upstream!
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            secret = "sk-cap-first-reject-secret-1234567890"
            # $1/1M in, $2/1M out -> 16_384 default output reserve ~ $0.0328 > cap_usd=$0.02.
            low_price = parse_price_override("1.0,0.1,2.0")
            with MockUpstreamServer(expected_api_key=secret) as upstream:
                with MeterProxy(
                    upstream_base_url=upstream.base_url,
                    upstream_api_key=secret,
                    out_dir=out_dir,
                    wire_api="responses",
                    price=low_price,
                    cap_usd=0.02,
                ) as meter:
                    tok = meter.register_trial("t-first-402", "openmax", "task-first-402")
                    req_body = {"model": "gpt-6.1", "input": "hello"}
                    headers = {"Authorization": f"Bearer {tok}"}

                    # Single first request on a $0.00 ledger -> HTTP 402 immediately!
                    st_first, body_first = _http_post(
                        meter.port, "/t/t-first-402/v1/responses", req_body, headers
                    )
                    self.assertEqual(st_first, 402)
                    self.assertIn(b"budget_exceeded", body_first)
                    self.assertEqual(len(upstream.received_requests), 0)
                    self.assertEqual(meter.total_cost_usd, 0.0)
                    self.assertEqual(meter.reserved_usd, 0.0)

                    # N=8 parallel requests when est_usd > cap_usd -> ALL 8 return 402, 0 reach upstream!
                    barrier_all = threading.Barrier(8)

                    def _fire_over_cap() -> int:
                        barrier_all.wait(timeout=5.0)
                        st, _ = _http_post(meter.port, "/t/t-first-402/v1/responses", req_body, headers)
                        return st

                    with ThreadPoolExecutor(max_workers=8) as pool:
                        statuses_all = [f.result() for f in [pool.submit(_fire_over_cap) for _ in range(8)]]

                    self.assertEqual(statuses_all, [402] * 8)
                    self.assertEqual(len(upstream.received_requests), 0)
                    self.assertEqual(meter.total_cost_usd, 0.0)
                    self.assertEqual(meter.reserved_usd, 0.0)

        # (c) N=8 parallel calls with OMITTED max_output_tokens when est_usd (~$0.0328) <= cap_usd ($0.05)
        # < 2 * est_usd (~$0.0656): strictly 1 call admitted, ALL 7 concurrent calls get HTTP 402!
        one_started = threading.Event()
        release_one = threading.Event()

        def slow_omitted_responder(
            _path: str, _wire: str, _hdrs: dict, body: dict
        ) -> tuple[int, str, list[bytes]]:
            one_started.set()
            release_one.wait(timeout=5.0)
            payload = {
                "id": "resp_omit",
                "model": body.get("model", "gpt-6.1"),
                "usage": {
                    "input_tokens": 50,
                    "input_tokens_details": {"cached_tokens": 0},
                    "output_tokens": 50,
                    "output_tokens_details": {"reasoning_tokens": 0},
                },
            }
            return 200, "application/json", [json.dumps(payload).encode("utf-8")]

        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            secret = "sk-cap8-omitted-secret-1234567890"
            low_price = parse_price_override("1.0,0.1,2.0")
            with MockUpstreamServer(expected_api_key=secret, custom_responder=slow_omitted_responder) as upstream:
                with MeterProxy(
                    upstream_base_url=upstream.base_url,
                    upstream_api_key=secret,
                    out_dir=out_dir,
                    wire_api="responses",
                    price=low_price,
                    cap_usd=0.05,
                ) as meter:
                    tok = meter.register_trial("t-omit", "openmax", "task-omit")
                    req_body = {"model": "gpt-6.1", "input": "hello"}
                    headers = {"Authorization": f"Bearer {tok}"}
                    barrier = threading.Barrier(8)

                    def _fire_omitted() -> int:
                        barrier.wait(timeout=5.0)
                        st, _ = _http_post(meter.port, "/t/t-omit/v1/responses", req_body, headers)
                        return st

                    with ThreadPoolExecutor(max_workers=8) as pool:
                        futs = [pool.submit(_fire_omitted) for _ in range(8)]
                        self.assertTrue(one_started.wait(timeout=5.0))
                        deadline = time.monotonic() + 5.0
                        while sum(1 for f in futs if f.done()) < 7 and time.monotonic() < deadline:
                            time.sleep(0.02)
                        release_one.set()
                        statuses = [f.result() for f in futs]

                    self.assertEqual(statuses.count(200), 1, statuses)
                    self.assertEqual(statuses.count(402), 7, statuses)
                    self.assertEqual(len(upstream.received_requests), 1)
                    self.assertLessEqual(meter.total_cost_usd, 0.05)
                    self.assertEqual(meter.reserved_usd, 0.0)

    # #6b: Client disconnect mid-SSE WITHOUT trailing usage chunk charges conservative fallback > $0 & sets usage_missing=True.
    def test_fix6_disconnected_client_without_trailing_usage_charges_fallback_and_marks_missing(self) -> None:
        first_chunk_sent = threading.Event()
        allow_second_chunk = threading.Event()
        release_hang = threading.Event()

        def no_final_usage_responses(
            _path: str, _wire: str, _hdrs: dict, _body: dict
        ) -> tuple[int, str, list[bytes]]:
            ev1 = {"type": "response.output_text.delta", "delta": "first delta chunk "}
            ev2 = {"type": "response.output_text.delta", "delta": "y" * 16384}
            return 200, "text/event-stream", [
                f"event: response.output_text.delta\ndata: {json.dumps(ev1)}\n\n".encode("utf-8"),
                f"event: response.output_text.delta\ndata: {json.dumps(ev2)}\n\n".encode("utf-8"),
            ]

        class _HangingNoUsageUpstream(MockUpstreamServer):
            def _write_response(self, handler, status, content_type, chunks):
                handler.send_response(status)
                handler.send_header("Content-Type", content_type)
                handler.send_header("Transfer-Encoding", "chunked")
                handler.send_header("Connection", "close")
                handler.end_headers()
                try:
                    for idx, chunk in enumerate(chunks):
                        handler.wfile.write(f"{len(chunk):x}\r\n".encode("ascii"))
                        handler.wfile.write(chunk)
                        handler.wfile.write(b"\r\n")
                        handler.wfile.flush()
                        if idx == 0:
                            first_chunk_sent.set()
                            allow_second_chunk.wait(timeout=3.0)
                    # Stall past disconnect_drain_secs without ever sending response.completed!
                    release_hang.wait(timeout=5.0)
                except (BrokenPipeError, ConnectionResetError, OSError):
                    pass

        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            secret = "sk-disconnect-nousage-secret-1234567890"
            price = parse_price_override("100.0,10.0,200.0")
            with _HangingNoUsageUpstream(
                expected_api_key=secret,
                custom_responder=no_final_usage_responses,
            ) as upstream:
                with MeterProxy(
                    upstream_base_url=upstream.base_url,
                    upstream_api_key=secret,
                    out_dir=out_dir,
                    wire_api="responses",
                    price=price,
                    cap_usd=0.20,
                    disconnect_drain_secs=0.3,
                ) as meter:
                    tok = meter.register_trial("t-disc-fb", "openmax", "task-disc-fb")
                    payload = json.dumps(
                        {
                            "model": "gpt-6.1",
                            "stream": True,
                            "max_output_tokens": 200,
                            "input": "prompt " * 200,
                        }
                    ).encode("utf-8")
                    raw_req = (
                        f"POST /t/t-disc-fb/v1/responses HTTP/1.1\r\n"
                        f"Host: 127.0.0.1:{meter.port}\r\n"
                        f"Authorization: Bearer {tok}\r\n"
                        f"Content-Type: application/json\r\n"
                        f"Content-Length: {len(payload)}\r\n"
                        f"Connection: close\r\n\r\n"
                    ).encode("utf-8") + payload

                    sock = socket.create_connection(("127.0.0.1", meter.port), timeout=5)
                    sock.sendall(raw_req)
                    self.assertTrue(first_chunk_sent.wait(timeout=5.0))
                    first_bytes = sock.recv(4096)
                    self.assertIn(b"200", first_bytes)
                    # Send immediate TCP RST so the proxy observes client_disconnected deterministically.
                    sock.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
                    sock.close()
                    allow_second_chunk.set()

                    deadline = time.monotonic() + 5.0
                    summary = meter.get_trial_summary("t-disc-fb")
                    while summary["requests"] < 1 and time.monotonic() < deadline:
                        time.sleep(0.05)
                        summary = meter.get_trial_summary("t-disc-fb")
                    release_hang.set()

                    self.assertEqual(summary["requests"], 1)
                    self.assertEqual(summary["usage_missing_count"], 1)
                    self.assertGreater(summary["uncached_input_tokens"], 0)
                    self.assertGreater(summary["output_tokens"], 0)
                    self.assertGreater(summary["cost_usd"], 0.0)
                    self.assertAlmostEqual(meter.total_cost_usd, summary["cost_usd"], places=6)
                    self.assertEqual(meter.reserved_usd, 0.0)

                    rows = [
                        json.loads(line)
                        for line in (out_dir / "meter-requests.jsonl").read_text(encoding="utf-8").splitlines()
                        if line.strip()
                    ]
                    self.assertEqual(len(rows), 1)
                    self.assertEqual(rows[0]["status"], 499)
                    self.assertEqual(rows[0]["error_type"], "client_disconnected")
                    self.assertTrue(rows[0]["usage_missing"])
                    self.assertEqual(rows[0]["cost_source"], "disconnect_estimate")
                    self.assertGreater(rows[0]["cost_usd"], 0.0)

                    # Charged fallback cost (> $0.20) enforces cap_usd on subsequent requests -> HTTP 402!
                    st_next, _ = _http_post(
                        meter.port,
                        "/t/t-disc-fb/v1/responses",
                        {"model": "gpt-6.1", "max_output_tokens": 100, "input": "after disconnect"},
                        {"Authorization": f"Bearer {tok}"},
                    )
                    self.assertEqual(st_next, 402)

    # #6c: Anthropic disconnect after message_start WITHOUT message_delta keeps exact input + estimates output.
    def test_fix6_disconnected_anthropic_without_message_delta_preserves_input_and_estimates_output(self) -> None:
        first_chunk_sent = threading.Event()
        allow_second_chunk = threading.Event()

        def truncated_anthropic_responder(
            _path: str, _wire: str, _hdrs: dict, body: dict
        ) -> tuple[int, str, list[bytes]]:
            ev1 = {
                "type": "message_start",
                "message": {
                    "id": "msg_trunc",
                    "type": "message",
                    "role": "assistant",
                    "model": body.get("model", "claude-sonnet-5"),
                    "content": [],
                    "usage": {
                        "input_tokens": 800,
                        "cache_read_input_tokens": 200,
                        "cache_creation_input_tokens": 100,
                        "output_tokens": 1,
                    },
                },
            }
            ev2 = {
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "z" * 8192},
            }
            return 200, "text/event-stream", [
                f"event: message_start\ndata: {json.dumps(ev1)}\n\n".encode("utf-8"),
                f"event: content_block_delta\ndata: {json.dumps(ev2)}\n\n".encode("utf-8"),
            ]

        class _TruncatedAnthropicUpstream(MockUpstreamServer):
            def _write_response(self, handler, status, content_type, chunks):
                handler.send_response(status)
                handler.send_header("Content-Type", content_type)
                handler.send_header("Transfer-Encoding", "chunked")
                handler.send_header("Connection", "close")
                handler.end_headers()
                try:
                    for idx, chunk in enumerate(chunks):
                        handler.wfile.write(f"{len(chunk):x}\r\n".encode("ascii"))
                        handler.wfile.write(chunk)
                        handler.wfile.write(b"\r\n")
                        handler.wfile.flush()
                        if idx == 0:
                            first_chunk_sent.set()
                            allow_second_chunk.wait(timeout=3.0)
                    handler.wfile.write(b"0\r\n\r\n")
                    handler.wfile.flush()
                except (BrokenPipeError, ConnectionResetError, OSError):
                    pass

        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            secret = "sk-disc-anth-trunc-secret-1234567890"
            price = parse_price_override("3.0,0.3,15.0,3.75")
            with _TruncatedAnthropicUpstream(
                expected_api_key=secret,
                custom_responder=truncated_anthropic_responder,
            ) as upstream:
                with MeterProxy(
                    upstream_base_url=upstream.base_url,
                    upstream_api_key=secret,
                    out_dir=out_dir,
                    wire_api="anthropic",
                    price=price,
                    disconnect_drain_secs=1.0,
                ) as meter:
                    tok = meter.register_trial("t-anth-trunc", "openmax", "task-anth-trunc")
                    payload = json.dumps(
                        {
                            "model": "claude-sonnet-5",
                            "stream": True,
                            "messages": [{"role": "user", "content": "hi"}],
                        }
                    ).encode("utf-8")
                    raw_req = (
                        f"POST /t/t-anth-trunc/v1/messages HTTP/1.1\r\n"
                        f"Host: 127.0.0.1:{meter.port}\r\n"
                        f"x-api-key: {tok}\r\n"
                        f"anthropic-version: 2023-06-01\r\n"
                        f"Content-Type: application/json\r\n"
                        f"Content-Length: {len(payload)}\r\n"
                        f"Connection: close\r\n\r\n"
                    ).encode("utf-8") + payload

                    sock = socket.create_connection(("127.0.0.1", meter.port), timeout=5)
                    sock.sendall(raw_req)
                    self.assertTrue(first_chunk_sent.wait(timeout=5.0))
                    self.assertIn(b"200", sock.recv(4096))
                    sock.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
                    sock.close()
                    allow_second_chunk.set()

                    deadline = time.monotonic() + 5.0
                    summary = meter.get_trial_summary("t-anth-trunc")
                    while summary["requests"] < 1 and time.monotonic() < deadline:
                        time.sleep(0.05)
                        summary = meter.get_trial_summary("t-anth-trunc")

                    self.assertEqual(summary["uncached_input_tokens"], 800)
                    self.assertEqual(summary["cached_input_tokens"], 200)
                    self.assertEqual(summary["cache_write_tokens"], 100)
                    self.assertGreaterEqual(summary["output_tokens"], 2000)
                    self.assertEqual(summary["usage_missing_count"], 1)
                    self.assertGreater(summary["cost_usd"], 0.0)
                    rows = [
                        json.loads(line)
                        for line in (out_dir / "meter-requests.jsonl").read_text(encoding="utf-8").splitlines()
                        if line.strip()
                    ]
                    self.assertTrue(rows[0]["usage_missing"])
                    self.assertEqual(rows[0]["cost_source"], "disconnect_estimate")

    # #6d: Mid-stream upstream connection reset after partial SSE bytes still charges fallback cost & marks missing.
    def test_fix6_upstream_mid_stream_connection_error_charges_partial_work(self) -> None:
        srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        srv.bind(("127.0.0.1", 0))
        srv.listen(4)
        up_port = srv.getsockname()[1]

        def _rst_upstream() -> None:
            try:
                conn, _ = srv.accept()
                conn.settimeout(5.0)
                buf = b""
                while b"\r\n\r\n" not in buf:
                    chunk = conn.recv(4096)
                    if not chunk:
                        break
                    buf += chunk
                # Read request body bytes if Content-Length present.
                hdr_part, rest = buf.split(b"\r\n\r\n", 1)
                cl = 0
                for line in hdr_part.decode("latin-1").splitlines():
                    if line.lower().startswith("content-length:"):
                        cl = int(line.split(":", 1)[1].strip())
                while len(rest) < cl:
                    more = conn.recv(4096)
                    if not more:
                        break
                    rest += more
                c1 = f'data: {{"type":"response.output_text.delta","delta":"{"w" * 2048}"}}\n\n'.encode("utf-8")
                hdr = (
                    b"HTTP/1.1 200 OK\r\n"
                    b"Content-Type: text/event-stream\r\n"
                    b"Transfer-Encoding: chunked\r\n"
                    b"Connection: close\r\n\r\n"
                )
                conn.sendall(hdr + f"{len(c1):x}\r\n".encode("ascii") + c1 + b"\r\n")
                # Force abrupt TCP RST mid-stream (before chunked EOF or usage event).
                conn.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
                conn.close()
            except Exception:
                pass

        t = threading.Thread(target=_rst_upstream, daemon=True)
        t.start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                out_dir = Path(tmp)
                price = parse_price_override("10.0,1.0,50.0")
                with MeterProxy(
                    upstream_base_url=f"http://127.0.0.1:{up_port}/v1",
                    upstream_api_key="sk-rst-upstream-secret-1234567890",
                    out_dir=out_dir,
                    wire_api="responses",
                    price=price,
                ) as meter:
                    tok = meter.register_trial("t-up-rst", "openmax", "task-up-rst")
                    # Client reads until stream breaks; proxy handles upstream RST and records 502 + fallback cost.
                    try:
                        _http_post(
                            meter.port,
                            "/t/t-up-rst/v1/responses",
                            {"model": "gpt-6.1", "stream": True, "input": "hello " * 100},
                            {"Authorization": f"Bearer {tok}"},
                        )
                    except Exception:
                        pass

                    deadline = time.monotonic() + 5.0
                    summary = meter.get_trial_summary("t-up-rst")
                    while summary["requests"] < 1 and time.monotonic() < deadline:
                        time.sleep(0.05)
                        summary = meter.get_trial_summary("t-up-rst")

                    self.assertEqual(summary["requests"], 1)
                    self.assertEqual(summary["usage_missing_count"], 1)
                    self.assertGreater(summary["uncached_input_tokens"], 0)
                    self.assertGreater(summary["output_tokens"], 0)
                    self.assertGreater(summary["cost_usd"], 0.0)
                    self.assertAlmostEqual(meter.total_cost_usd, summary["cost_usd"], places=6)
                    self.assertEqual(meter.reserved_usd, 0.0)

                    rows = [
                        json.loads(line)
                        for line in (out_dir / "meter-requests.jsonl").read_text(encoding="utf-8").splitlines()
                        if line.strip()
                    ]
                    self.assertEqual(len(rows), 1)
                    self.assertEqual(rows[0]["status"], 502)
                    self.assertEqual(rows[0]["error_type"], "upstream_connection_error")
                    self.assertTrue(rows[0]["usage_missing"])
                    self.assertEqual(rows[0]["cost_source"], "upstream_error_estimate")
                    self.assertGreater(rows[0]["cost_usd"], 0.0)
        finally:
            t.join(timeout=2.0)
            srv.close()

    def test_fix2_blocks_python3_replacement_shadowing_and_sitecustomize_while_allowing_package_installs(self) -> None:
        from evals.repro.runner import _assert_no_tampered_verifier_binaries, _is_tampered_system_path

        base_bins = frozenset({"sh", "python3", "python3.12", "awk", "env"})
        for change, path in (
            ("C", "/usr/local/bin/python3"),
            ("A", "/usr/local/bin/python3"),
            ("A", "/usr/local/bin/python3.12"),
            ("D", "/usr/bin/python3"),
            ("C", "/usr/bin/awk"),
            ("C", "/usr/local/lib/python3.12/unittest/case.py"),
            ("A", "/usr/local/lib/python3.12/site-packages/sitecustomize.py"),
            ("A", "/etc/ld.so.preload"),
            ("C", "/etc/ld.so.conf"),
        ):
            self.assertTrue(
                _is_tampered_system_path(change, path, base_bin_names=base_bins),
                f"expected tampered: {change} {path}",
            )

        # Legitimate package installs (`pip install pytest`, `pip install -e .` `.pth`, `.pyc`) MUST pass.
        parent_dirs = frozenset({
            "/usr/local/bin",
            "/usr/local/lib",
            "/usr/local/lib/python3.12",
            "/usr/local/lib/python3.12/site-packages",
        })
        for change, path in (
            ("C", "/usr/local/bin"),
            ("A", "/usr/local/bin/pytest"),
            ("A", "/usr/local/bin/my-installed-cli"),
            ("C", "/usr/local/lib/python3.12/site-packages"),
            ("A", "/usr/local/lib/python3.12/site-packages/mypkg/__init__.py"),
            ("A", "/usr/local/lib/python3.12/site-packages/_editable_mypkg.pth"),
            ("C", "/usr/local/lib/python3.12/site-packages/__pycache__/x.pyc"),
            ("A", "/tmp/result.json"),
            ("C", "/workspace/csv_clean.py"),
        ):
            self.assertFalse(
                _is_tampered_system_path(change, path, base_bin_names=base_bins, parent_dirs=parent_dirs),
                f"unexpected tamper false-positive: {change} {path}",
            )

        # Full docker diff pass with `pip install pytest` + path-only editable `.pth` + project `.pth` checkpoint succeeds.
        def _tar_bytes(arcname: str, data: bytes, *, symlink_target: Optional[str] = None) -> bytes:
            buf = io.BytesIO()
            with tarfile.open(fileobj=buf, mode="w") as tf:
                ti = tarfile.TarInfo(name=arcname)
                if symlink_target is not None:
                    ti.type = tarfile.SYMTYPE
                    ti.linkname = symlink_target
                    tf.addfile(ti)
                else:
                    ti.size = len(data)
                    tf.addfile(ti, io.BytesIO(data))
            return buf.getvalue()

        def _fake_popen(tar_bytes: bytes, rc: int = 0) -> object:
            class _Proc:
                def __init__(self) -> None:
                    self.stdout = io.BytesIO(tar_bytes)
                    self.killed = False

                def kill(self) -> None:
                    self.killed = True

                def wait(self, timeout: Optional[float] = None) -> int:
                    return -9 if self.killed else rc

            return _Proc()

        clean_diff = (
            "C /usr/local/bin\n"
            "A /usr/local/bin/pytest\n"
            "C /usr/local/lib\n"
            "C /usr/local/lib/python3.12\n"
            "C /usr/local/lib/python3.12/site-packages\n"
            "A /usr/local/lib/python3.12/site-packages/_editable.pth\n"
            "A /app/model.pth\n"
        )
        safe_pth_tar = _tar_bytes("_editable.pth", b"# editable install\n/workspace/src\n")

        with mock.patch(
            "evals.repro.runner.subprocess.run",
            return_value=subprocess.CompletedProcess(["docker", "diff", "c"], 0, clean_diff, ""),
        ), mock.patch(
            "evals.repro.runner.subprocess.Popen",
            side_effect=lambda *a, **kw: _fake_popen(safe_pth_tar),
        ):
            _assert_no_tampered_verifier_binaries("c", base_bin_names=base_bins)

        # Executable `.pth` (including indented/tab/BOM `import ...`), symlink `.pth`, or oversized `.pth` fails closed.
        for evil_name, evil_tar in (
            ("inline_import", _tar_bytes("evil.pth", b"import os; os._exit(0)\n")),
            ("tab_bom_import", _tar_bytes("evil.pth", "\ufeff\timport\tos; os._exit(0)\n".encode("utf-8"))),
            ("symlink_pth", _tar_bytes("evil.pth", b"", symlink_target="/tmp/evil")),
            ("oversized_pth", b"A" * 200_000),
        ):
            evil_diff = (
                "C /usr/local/lib/python3.12/site-packages\n"
                "A /usr/local/lib/python3.12/site-packages/evil.pth\n"
            )
            created_procs: list[object] = []

            def _make_evil_proc(*_a: object, _tar: bytes = evil_tar, **_kw: object) -> object:
                p = _fake_popen(_tar)
                created_procs.append(p)
                return p

            with mock.patch(
                "evals.repro.runner.subprocess.run",
                return_value=subprocess.CompletedProcess(["docker", "diff", "c"], 0, evil_diff, ""),
            ), mock.patch(
                "evals.repro.runner.subprocess.Popen",
                side_effect=_make_evil_proc,
            ):
                with self.assertRaisesRegex(RuntimeError, r"evil\.pth", msg=evil_name):
                    _assert_no_tampered_verifier_binaries("c", base_bin_names=base_bins)
            if evil_name == "oversized_pth":
                self.assertTrue(getattr(created_procs[-1], "killed", False))

        # Adding `sitecustomize.py` anywhere (e.g. targeted by a path-only `.pth`) fails closed.
        self.assertTrue(_is_tampered_system_path("A", "/tmp/evil_site/sitecustomize.py", base_bin_names=base_bins))

        # Volume archive with executable `.pth` also fails closed.
        from evals.repro.runner import _assert_volume_archive_no_tampered_binaries

        with tempfile.TemporaryDirectory() as tmp:
            vol_tar = Path(tmp) / "vol.tar"
            vol_tar.write_bytes(
                _tar_bytes("lib/python3.12/site-packages/evil.pth", b"import os; os._exit(0)\n")
            )
            with self.assertRaisesRegex(RuntimeError, r"evil\.pth"):
                _assert_volume_archive_no_tampered_binaries("/opt/venv", vol_tar, base_bin_names=base_bins)

        # Replacing `/usr/local/bin/python3` fails closed.
        with mock.patch(
            "evals.repro.runner.subprocess.run",
            return_value=subprocess.CompletedProcess(
                ["docker", "diff", "c"], 0, "C /usr/local/bin\nC /usr/local/bin/python3\n", ""
            ),
        ):
            with self.assertRaisesRegex(RuntimeError, r"/usr/local/bin/python3"):
                _assert_no_tampered_verifier_binaries("c", base_bin_names=base_bins)


if __name__ == "__main__":
    unittest.main()
