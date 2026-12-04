"""Pure-stdlib unit test suite for evals/repro."""

from __future__ import annotations

import http.client
import http.server
import io
import json
import os
from pathlib import Path
import stat
import sys
import tarfile
import tempfile
import threading
import time
import unittest

_REPO_ROOT = Path(__file__).resolve().parents[2]
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))

from evals.repro.adapters import ArmSpec, build_arm_invocation, load_custom_arm, trial_base_url
from evals.repro.cli import infer_upstream_and_wire
from evals.repro.meter import MeterProxy, MockUpstreamServer
from evals.repro.prices import compute_cost_usd, parse_price_override, resolve_price
from evals.repro.scorecard import (
    bootstrap_paired_diff,
    bootstrap_paired_ratio,
    compute_paired_h2h,
    emit_scorecard_bundle,
    run_integrity_audit,
)
from evals.repro.tasks import (
    TaskLeakError,
    assert_no_forbidden_files,
    discover_tasks,
    load_task,
    parse_toml,
    stage_agent_build_context,
    validate_dockerfile_no_forbidden_refs,
)
from evals.repro.tools import (
    ChecksumVerificationError,
    ToolArtifact,
    detect_linux_arch,
    parse_sha256_sum,
    resolve_openmax,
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
        # High per-token price so first request exceeds cap_usd=0.001.
        price = parse_price_override("1000.0,100.0,5000.0")
        with MeterProxy(
            upstream_base_url=self.mock.base_url,
            upstream_api_key=self.real_secret,
            out_dir=self.out_dir,
            wire_api="responses",
            price=price,
            cap_usd=0.001,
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
                {"model": "gpt-6.1", "stream": True, "input": "hi"},
                {"Authorization": f"Bearer {meter.admin_token}"},
            )
            self.assertEqual(st, 401)

            # Cross-trial token MUST NOT access another trial -> 401.
            st, _ = _http_post(
                meter.port,
                "/t/trial-a/v1/responses",
                {"model": "gpt-6.1", "stream": True, "input": "hi"},
                {"Authorization": f"Bearer {tok_b}"},
            )
            self.assertEqual(st, 401)

            # First valid request succeeds (200) and pushes cumulative spend above cap_usd=0.001.
            st, _ = _http_post(
                meter.port,
                "/t/trial-a/v1/responses",
                {"model": "gpt-6.1", "stream": True, "input": "hi"},
                {"Authorization": f"Bearer {tok_a}"},
            )
            self.assertEqual(st, 200)
            self.assertGreaterEqual(meter.total_cost_usd, 0.001)
            upstream_count_before_cap = len(self.mock.received_requests)

            # Second request hits hard cap -> HTTP 402 without reaching upstream!
            st, body = _http_post(
                meter.port,
                "/t/trial-a/v1/responses",
                {"model": "gpt-6.1", "stream": True, "input": "hi"},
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


if __name__ == "__main__":
    unittest.main()
