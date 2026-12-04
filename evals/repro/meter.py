"""Pure-stdlib streaming HTTP metering proxy + local scripted SSE mock upstream."""

from __future__ import annotations

from dataclasses import dataclass, field
import gzip
import hmac
import http.client
import http.server
import json
import math
from pathlib import Path
import re
import secrets
import ssl
import threading
import time
from typing import Any, Callable, Dict, Iterable, List, Optional, Sequence, Tuple
import urllib.parse

from evals.repro.prices import ModelPrice, compute_cost_usd, resolve_price

_HOP_BY_HOP_HEADERS = frozenset(
    {
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailers",
        "transfer-encoding",
        "upgrade",
    }
)

_STRIP_REQUEST_HEADERS = _HOP_BY_HOP_HEADERS | frozenset(
    {
        "host",
        "content-length",
        "authorization",
        "x-api-key",
        "accept-encoding",
    }
)

_TRIAL_PATH_RE = re.compile(r"^/t/([A-Za-z0-9._-]{1,128})(/.*)?$")
_ADMIN_REVOKE_RE = re.compile(r"^/admin/trials/([A-Za-z0-9._-]{1,128})/revoke$")
_ADMIN_TRIAL_RE = re.compile(r"^/admin/trials/([A-Za-z0-9._-]{1,128})$")


@dataclass
class TokenUsage:
    """Normalized non-overlapping token usage across all three wire APIs."""

    uncached_input_tokens: int = 0
    cached_input_tokens: int = 0
    cache_write_tokens: int = 0
    output_tokens: int = 0
    reasoning_tokens: int = 0

    @property
    def total_input_tokens(self) -> int:
        return (
            self.uncached_input_tokens
            + self.cached_input_tokens
            + self.cache_write_tokens
        )


def _as_int(val: Any) -> int:
    if isinstance(val, bool) or val is None:
        return 0
    if isinstance(val, (int, float)):
        return max(0, int(val))
    return 0


def detect_wire_api(path: str, fallback: str = "responses") -> str:
    clean = path.split("?", 1)[0].rstrip("/")
    if clean.endswith("/responses"):
        return "responses"
    if clean.endswith("/chat/completions"):
        return "chat"
    if clean.endswith("/messages"):
        return "anthropic"
    return normalize_wire_api(fallback)


def normalize_wire_api(wire: str) -> str:
    low = wire.strip().lower()
    if low in ("chat", "chat_completions", "chat-completions", "completions"):
        return "chat"
    if low in ("anthropic", "messages"):
        return "anthropic"
    if low in ("responses", "openai-responses"):
        return "responses"
    raise ValueError(f"unsupported wire_api '{wire}': expected responses, chat, or anthropic")


def extract_request_metadata(body_obj: Any, wire_api: str) -> Dict[str, Any]:
    """Extract sanitized request metadata only (zero prompt/message text)."""
    if not isinstance(body_obj, dict):
        return {
            "model": None,
            "effort": None,
            "stream": False,
            "message_count": 0,
            "tool_count": 0,
        }
    model = body_obj.get("model")
    model_str = model if isinstance(model, str) else None
    stream = bool(body_obj.get("stream", False))

    effort: Optional[str] = None
    if wire_api == "responses":
        reasoning = body_obj.get("reasoning")
        if isinstance(reasoning, dict) and isinstance(reasoning.get("effort"), str):
            effort = reasoning["effort"]
        elif isinstance(body_obj.get("reasoning_effort"), str):
            effort = body_obj["reasoning_effort"]
    elif wire_api == "chat":
        if isinstance(body_obj.get("reasoning_effort"), str):
            effort = body_obj["reasoning_effort"]
        else:
            reasoning = body_obj.get("reasoning")
            if isinstance(reasoning, dict) and isinstance(reasoning.get("effort"), str):
                effort = reasoning["effort"]
    elif wire_api == "anthropic":
        out_cfg = body_obj.get("output_config")
        if isinstance(out_cfg, dict) and isinstance(out_cfg.get("effort"), str):
            effort = out_cfg["effort"]

    msgs = body_obj.get("messages")
    inp = body_obj.get("input")
    if isinstance(msgs, list):
        message_count = len(msgs)
    elif isinstance(inp, list):
        message_count = len(inp)
    elif isinstance(inp, str):
        message_count = 1
    else:
        message_count = 0

    tools = body_obj.get("tools")
    tool_count = len(tools) if isinstance(tools, list) else 0
    return {
        "model": model_str,
        "effort": effort,
        "stream": stream,
        "message_count": message_count,
        "tool_count": tool_count,
    }


def parse_usage_object(usage: Any, wire_api: str) -> Optional[TokenUsage]:
    if not isinstance(usage, dict):
        return None
    if wire_api == "anthropic":
        uncached = _as_int(usage.get("input_tokens"))
        cached = _as_int(usage.get("cache_read_input_tokens"))
        cache_write = _as_int(usage.get("cache_creation_input_tokens"))
        output = _as_int(usage.get("output_tokens"))
        return TokenUsage(
            uncached_input_tokens=uncached,
            cached_input_tokens=cached,
            cache_write_tokens=cache_write,
            output_tokens=output,
            reasoning_tokens=0,
        )
    if wire_api == "responses":
        total_in = _as_int(usage.get("input_tokens"))
        in_details = usage.get("input_tokens_details")
        cached = (
            _as_int(in_details.get("cached_tokens"))
            if isinstance(in_details, dict)
            else _as_int(usage.get("cached_tokens"))
        )
        uncached = max(0, total_in - cached)
        output = _as_int(usage.get("output_tokens"))
        out_details = usage.get("output_tokens_details")
        reasoning = (
            _as_int(out_details.get("reasoning_tokens"))
            if isinstance(out_details, dict)
            else 0
        )
        return TokenUsage(
            uncached_input_tokens=uncached,
            cached_input_tokens=cached,
            cache_write_tokens=0,
            output_tokens=output,
            reasoning_tokens=reasoning,
        )
    # Chat Completions API
    total_prompt = _as_int(usage.get("prompt_tokens") or usage.get("input_tokens"))
    p_details = usage.get("prompt_tokens_details")
    cached = 0
    if isinstance(p_details, dict) and p_details.get("cached_tokens") is not None:
        cached = _as_int(p_details.get("cached_tokens"))
    elif usage.get("prompt_cache_hit_tokens") is not None:
        cached = _as_int(usage.get("prompt_cache_hit_tokens"))
    uncached = max(0, total_prompt - cached)
    output = _as_int(usage.get("completion_tokens") or usage.get("output_tokens"))
    c_details = usage.get("completion_tokens_details")
    reasoning = (
        _as_int(c_details.get("reasoning_tokens"))
        if isinstance(c_details, dict)
        else 0
    )
    return TokenUsage(
        uncached_input_tokens=uncached,
        cached_input_tokens=cached,
        cache_write_tokens=0,
        output_tokens=output,
        reasoning_tokens=reasoning,
    )


class SseUsageTracker:
    """Incrementally parses SSE or JSON responses to extract normalized token usage."""

    def __init__(self, wire_api: str, is_sse: bool) -> None:
        self.wire_api = wire_api
        self.is_sse = is_sse
        self._buf = bytearray()
        self.usage = TokenUsage()
        self.saw_usage = False
        self.saw_final_usage = False

    def feed(self, chunk: bytes) -> None:
        if not chunk:
            return
        self._buf.extend(chunk)
        if not self.is_sse:
            return
        while True:
            idx_lf = self._buf.find(b"\n\n")
            idx_crlf = self._buf.find(b"\r\n\r\n")
            if idx_lf == -1 and idx_crlf == -1:
                break
            if idx_lf != -1 and (idx_crlf == -1 or idx_lf < idx_crlf):
                raw_event = bytes(self._buf[:idx_lf])
                del self._buf[: idx_lf + 2]
            else:
                raw_event = bytes(self._buf[:idx_crlf])
                del self._buf[: idx_crlf + 4]
            self._process_sse_event(raw_event)

    def finish(self) -> TokenUsage:
        if self.is_sse:
            if self._buf.strip():
                self._process_sse_event(bytes(self._buf))
                self._buf.clear()
            return self.usage
        raw = bytes(self._buf)
        self._buf.clear()
        if not raw.strip():
            return self.usage
        try:
            obj = json.loads(raw.decode("utf-8", errors="replace"))
        except json.JSONDecodeError:
            return self.usage
        if isinstance(obj, dict):
            parsed = parse_usage_object(obj.get("usage"), self.wire_api)
            if parsed is not None:
                self.usage = parsed
                self.saw_usage = True
                self.saw_final_usage = True
        return self.usage

    def _process_sse_event(self, raw_event: bytes) -> None:
        text = raw_event.decode("utf-8", errors="replace")
        data_lines: List[str] = []
        for line in text.splitlines():
            if line.startswith("data:"):
                data_lines.append(line[5:].lstrip())
        if not data_lines:
            return
        payload = "\n".join(data_lines).strip()
        if not payload or payload == "[DONE]":
            return
        try:
            obj = json.loads(payload)
        except json.JSONDecodeError:
            return
        if not isinstance(obj, dict):
            return
        if self.wire_api == "responses":
            ev_type = obj.get("type")
            if ev_type in ("response.completed", "response.incomplete"):
                resp_obj = obj.get("response")
                if isinstance(resp_obj, dict):
                    parsed = parse_usage_object(resp_obj.get("usage"), "responses")
                    if parsed is not None:
                        self.usage = parsed
                        self.saw_usage = True
                        self.saw_final_usage = True
            elif "usage" in obj and isinstance(obj["usage"], dict):
                parsed = parse_usage_object(obj["usage"], "responses")
                if parsed is not None:
                    self.usage = parsed
                    self.saw_usage = True
                    self.saw_final_usage = True
        elif self.wire_api == "chat":
            if isinstance(obj.get("usage"), dict):
                parsed = parse_usage_object(obj["usage"], "chat")
                if parsed is not None:
                    self.usage = parsed
                    self.saw_usage = True
                    self.saw_final_usage = True
        elif self.wire_api == "anthropic":
            ev_type = obj.get("type")
            if ev_type == "message_start":
                msg = obj.get("message")
                if isinstance(msg, dict) and isinstance(msg.get("usage"), dict):
                    parsed = parse_usage_object(msg["usage"], "anthropic")
                    if parsed is not None:
                        self.usage = parsed
                        self.saw_usage = True
            elif ev_type == "message_delta":
                delta_usage = obj.get("usage")
                if isinstance(delta_usage, dict):
                    if delta_usage.get("output_tokens") is not None:
                        self.usage.output_tokens = _as_int(delta_usage.get("output_tokens"))
                    if delta_usage.get("input_tokens") is not None:
                        self.usage.uncached_input_tokens = _as_int(delta_usage.get("input_tokens"))
                    if delta_usage.get("cache_read_input_tokens") is not None:
                        self.usage.cached_input_tokens = _as_int(
                            delta_usage.get("cache_read_input_tokens")
                        )
                    if delta_usage.get("cache_creation_input_tokens") is not None:
                        self.usage.cache_write_tokens = _as_int(
                            delta_usage.get("cache_creation_input_tokens")
                        )
                    self.saw_usage = True
                    self.saw_final_usage = True


def _build_upstream_path(upstream_base_path: str, trial_subpath: str) -> str:
    """Join upstream base path with trial subpath while normalizing `/v1/v1` duplication."""
    sub = trial_subpath or "/"
    if not sub.startswith("/"):
        sub = "/" + sub
    # Normalize accidental SDK `/v1/v1/...` suffix (e.g. Anthropic SDK appending `/v1/messages`).
    while sub.startswith("/v1/v1/") or sub == "/v1/v1":
        sub = sub[3:]
    base = upstream_base_path.rstrip("/")
    if base.endswith("/v1") and (sub.startswith("/v1/") or sub == "/v1"):
        sub = sub[3:] or "/"
    return f"{base}{sub}" if base else sub


@dataclass
class TrialLedger:
    trial_id: str
    arm: str
    task_id: str
    token: str
    created_at: float
    revoked_at: Optional[float] = None
    requests: int = 0
    http_200: int = 0
    non_200: int = 0
    post_exit_attempts: int = 0
    models_seen: List[str] = field(default_factory=list)
    efforts_seen: List[Optional[str]] = field(default_factory=list)
    uncached_input_tokens: int = 0
    cached_input_tokens: int = 0
    cache_write_tokens: int = 0
    output_tokens: int = 0
    reasoning_tokens: int = 0
    usage_missing_count: int = 0
    cost_usd: float = 0.0
    latency_ms_total: float = 0.0
    finalized: bool = False

    def summary_dict(self) -> Dict[str, Any]:
        return {
            "trial_id": self.trial_id,
            "arm": self.arm,
            "task_id": self.task_id,
            "requests": self.requests,
            "http_200": self.http_200,
            "non_200": self.non_200,
            "post_exit_attempts": self.post_exit_attempts,
            "usage_missing_count": self.usage_missing_count,
            "models_seen": list(self.models_seen),
            "efforts_seen": list(self.efforts_seen),
            "uncached_input_tokens": self.uncached_input_tokens,
            "cached_input_tokens": self.cached_input_tokens,
            "cache_write_tokens": self.cache_write_tokens,
            "total_input_tokens": (
                self.uncached_input_tokens
                + self.cached_input_tokens
                + self.cache_write_tokens
            ),
            "output_tokens": self.output_tokens,
            "reasoning_tokens": self.reasoning_tokens,
            "cost_usd": round(self.cost_usd, 8),
            "latency_ms_total": round(self.latency_ms_total, 2),
            "created_at": self.created_at,
            "revoked_at": self.revoked_at,
        }


DEFAULT_RESERVE_OUTPUT_TOKENS = 16_384


def _estimate_request_reserve_usd(
    body_obj: Any,
    raw_body: bytes,
    price: Optional[ModelPrice],
) -> float:
    """Conservative in-flight spend reservation estimate from prompt size and output bound."""
    if price is None:
        return 0.0
    est_input = max(1, math.ceil(len(raw_body) / 3))
    est_output = DEFAULT_RESERVE_OUTPUT_TOKENS
    if isinstance(body_obj, dict):
        positive_caps = [
            val
            for key in ("max_output_tokens", "max_completion_tokens", "max_tokens")
            if (val := _as_int(body_obj.get(key))) > 0
        ]
        if positive_caps:
            est_output = max(positive_caps)
    return compute_cost_usd(price, est_input, 0, est_output)


def _estimate_fallback_usage(request_bytes: int, response_bytes: int) -> TokenUsage:
    """Conservative token fallback when usage telemetry is absent on disconnect or upstream error."""
    est_input = max(1, math.ceil(max(0, request_bytes) / 4))
    est_output = math.ceil(max(0, response_bytes) / 4) if response_bytes > 0 else 0
    return TokenUsage(
        uncached_input_tokens=est_input,
        output_tokens=est_output,
    )


def _resolve_partial_usage(
    tracker: Optional[SseUsageTracker],
    request_bytes: int,
    response_bytes: int,
    *,
    require_response_bytes: bool,
    status_2xx: bool,
    estimate_source: str,
) -> Tuple[TokenUsage, bool, Optional[str]]:
    """Resolve billed usage after client disconnect or upstream error without dropping cost."""
    usage = tracker.finish() if tracker is not None else TokenUsage()
    if tracker is not None and tracker.saw_final_usage:
        return usage, False, None
    if tracker is not None and tracker.saw_usage:
        est_out = math.ceil(max(0, response_bytes) / 4) if response_bytes > 0 else 0
        usage.output_tokens = max(usage.output_tokens, est_out)
        return usage, True, estimate_source
    if status_2xx and (response_bytes > 0 or not require_response_bytes):
        return _estimate_fallback_usage(request_bytes, response_bytes), True, estimate_source
    return usage, False, None


class MeterProxy:
    """Host-side streaming HTTP metering proxy with split 256-bit admin/trial auth."""

    def __init__(
        self,
        upstream_base_url: str,
        upstream_api_key: str,
        out_dir: Path,
        wire_api: str = "responses",
        price: Optional[ModelPrice] = None,
        price_override: Optional[str] = None,
        cap_usd: Optional[float] = None,
        bind_host: str = "127.0.0.1",
        bind_port: int = 0,
        upstream_timeout_secs: float = 300.0,
        require_price: bool = False,
        disconnect_drain_secs: float = 5.0,
    ) -> None:
        parsed = urllib.parse.urlsplit(upstream_base_url.strip())
        if parsed.scheme not in ("http", "https") or not parsed.hostname:
            raise ValueError(f"invalid upstream_base_url: {upstream_base_url!r}")
        self.upstream_scheme = parsed.scheme
        self.upstream_host = parsed.hostname
        self.upstream_port = parsed.port or (443 if parsed.scheme == "https" else 80)
        self.upstream_base_path = parsed.path.rstrip("/")
        self._upstream_api_key = upstream_api_key
        self.wire_api = normalize_wire_api(wire_api)
        self.default_price = price
        self.price_override = price_override
        self.cap_usd = cap_usd
        self.upstream_timeout_secs = upstream_timeout_secs
        self.require_price = bool(require_price)
        self.disconnect_drain_secs = max(0.1, float(disconnect_drain_secs))
        if self.require_price and self.default_price is None and not self.price_override:
            raise ValueError(
                "MeterProxy requires a known model price or --prices override for paid runs"
            )

        self.out_dir = Path(out_dir)
        self.out_dir.mkdir(parents=True, exist_ok=True)
        self.requests_log_path = self.out_dir / "meter-requests.jsonl"
        self.ledger_log_path = self.out_dir / "meter-ledger.jsonl"
        # Start fresh JSONL logs per proxy lifecycle so re-runs to the same --out never mix runs.
        self.requests_log_path.write_text("", encoding="utf-8")
        self.ledger_log_path.write_text("", encoding="utf-8")

        self.admin_token: str = secrets.token_hex(32)
        self._lock = threading.Lock()
        self._seq = 0
        self._total_cost_usd = 0.0
        self._reserved_usd = 0.0
        self._active_reservations = 0
        self._trials: Dict[str, TrialLedger] = {}
        self._known_secrets: List[str] = [self.admin_token]
        if self._upstream_api_key:
            self._known_secrets.append(self._upstream_api_key)

        proxy_ref = self

        class _Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, fmt: str, *args: Any) -> None:
                return

            def do_GET(self) -> None:
                proxy_ref._handle_http(self, "GET")

            def do_POST(self) -> None:
                proxy_ref._handle_http(self, "POST")

            def do_PUT(self) -> None:
                proxy_ref._handle_http(self, "PUT")

            def do_DELETE(self) -> None:
                proxy_ref._handle_http(self, "DELETE")

        class _Server(http.server.ThreadingHTTPServer):
            allow_reuse_address = True
            daemon_threads = True

        self._server = _Server((bind_host, bind_port), _Handler)
        self.bind_host, self.port = self._server.server_address[:2]
        self._thread = threading.Thread(
            target=self._server.serve_forever,
            name="repro-meter-proxy",
            daemon=True,
        )

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5.0)

    def __enter__(self) -> "MeterProxy":
        self.start()
        return self

    def __exit__(self, *exc: Any) -> None:
        self.stop()

    @property
    def total_cost_usd(self) -> float:
        with self._lock:
            return self._total_cost_usd

    @property
    def reserved_usd(self) -> float:
        with self._lock:
            return self._reserved_usd

    def _resolve_request_price(self, model_name: Optional[str]) -> Optional[ModelPrice]:
        if self.default_price is not None:
            return self.default_price
        if model_name:
            return resolve_price(model_name, self.price_override)
        return None

    def active_secrets(self) -> List[str]:
        """Return secrets strictly in-memory for audit scanning (never persisted)."""
        with self._lock:
            return list(self._known_secrets)

    def _scrub(self, text: str) -> str:
        out = text
        with self._lock:
            secrets_list = list(self._known_secrets)
        for sec in secrets_list:
            if sec and len(sec) >= 8 and sec in out:
                out = out.replace(sec, "[REDACTED]")
        return out

    def register_trial(self, trial_id: str, arm: str, task_id: str) -> str:
        token = secrets.token_hex(32)
        with self._lock:
            if trial_id in self._trials:
                raise ValueError(f"trial_id already registered: {trial_id}")
            self._trials[trial_id] = TrialLedger(
                trial_id=trial_id,
                arm=arm,
                task_id=task_id,
                token=token,
                created_at=time.time(),
            )
            self._known_secrets.append(token)
        return token

    def revoke_trial(self, trial_id: str) -> Dict[str, Any]:
        with self._lock:
            ledger = self._trials.get(trial_id)
            if ledger is None:
                raise KeyError(f"unknown trial_id: {trial_id}")
            if ledger.revoked_at is None:
                ledger.revoked_at = time.time()
            summary = ledger.summary_dict()
            if not ledger.finalized:
                ledger.finalized = True
                self._append_jsonl_locked(self.ledger_log_path, summary)
        return summary

    def get_trial_summary(self, trial_id: str) -> Dict[str, Any]:
        with self._lock:
            ledger = self._trials.get(trial_id)
            if ledger is None:
                raise KeyError(f"unknown trial_id: {trial_id}")
            return ledger.summary_dict()

    def _append_jsonl_locked(self, path: Path, record: Dict[str, Any]) -> None:
        line = json.dumps(record, sort_keys=True, separators=(",", ":"))
        with path.open("a", encoding="utf-8") as fh:
            fh.write(line + "\n")

    def _extract_presented_token(self, handler: http.server.BaseHTTPRequestHandler) -> str:
        auth = handler.headers.get("Authorization", "").strip()
        if auth.lower().startswith("bearer "):
            return auth[7:].strip()
        api_key = handler.headers.get("x-api-key", "").strip()
        if api_key:
            return api_key
        return ""

    def _is_valid_admin(self, token: str) -> bool:
        return bool(token) and hmac.compare_digest(token, self.admin_token)

    def _is_any_trial_token(self, token: str) -> bool:
        if not token:
            return False
        with self._lock:
            return any(hmac.compare_digest(token, t.token) for t in self._trials.values())

    def _send_json(
        self,
        handler: http.server.BaseHTTPRequestHandler,
        status: int,
        payload: Dict[str, Any],
    ) -> None:
        raw = json.dumps(payload, separators=(",", ":")).encode("utf-8")
        handler.send_response(status)
        handler.send_header("Content-Type", "application/json")
        handler.send_header("Content-Length", str(len(raw)))
        handler.send_header("Connection", "close")
        handler.end_headers()
        handler.wfile.write(raw)
        handler.wfile.flush()

    def _read_request_body(self, handler: http.server.BaseHTTPRequestHandler) -> bytes:
        te = handler.headers.get("Transfer-Encoding", "").lower()
        if "chunked" in te:
            buf = bytearray()
            while True:
                line = handler.rfile.readline()
                if not line:
                    break
                size_str = line.split(b";", 1)[0].strip()
                if not size_str:
                    break
                size = int(size_str, 16)
                if size == 0:
                    while True:
                        trailer = handler.rfile.readline()
                        if not trailer or trailer in (b"\r\n", b"\n"):
                            break
                    break
                buf.extend(handler.rfile.read(size))
                handler.rfile.read(2)
            return bytes(buf)
        cl = handler.headers.get("Content-Length")
        if not cl:
            return b""
        return handler.rfile.read(max(0, int(cl)))

    def _handle_http(self, handler: http.server.BaseHTTPRequestHandler, method: str) -> None:
        path_only = urllib.parse.urlsplit(handler.path).path
        if path_only == "/healthz":
            self._send_json(handler, 200, {"ok": True})
            return
        if path_only.startswith("/admin/"):
            self._handle_admin(handler, method, path_only)
            return
        match = _TRIAL_PATH_RE.match(path_only)
        if not match:
            self._send_json(handler, 404, {"error": {"message": "not found", "type": "not_found"}})
            return
        trial_id = match.group(1)
        subpath = match.group(2) or "/"
        query = urllib.parse.urlsplit(handler.path).query
        if query:
            subpath = f"{subpath}?{query}"
        self._handle_trial_proxy(handler, method, trial_id, subpath)

    def _handle_admin(
        self,
        handler: http.server.BaseHTTPRequestHandler,
        method: str,
        path_only: str,
    ) -> None:
        token = self._extract_presented_token(handler)
        if not self._is_valid_admin(token):
            status = 403 if self._is_any_trial_token(token) else 401
            self._send_json(
                handler,
                status,
                {"error": {"message": "admin token required", "type": "forbidden" if status == 403 else "unauthorized"}},
            )
            return
        if method == "GET" and path_only == "/admin/health":
            self._send_json(
                handler,
                200,
                {"ok": True, "total_cost_usd": round(self.total_cost_usd, 8)},
            )
            return
        if method == "POST" and path_only == "/admin/trials":
            raw = self._read_request_body(handler)
            try:
                body = json.loads(raw.decode("utf-8")) if raw else {}
            except json.JSONDecodeError:
                self._send_json(handler, 400, {"error": {"message": "invalid json"}})
                return
            trial_id = str(body.get("trial_id", "")).strip()
            arm = str(body.get("arm", "unknown")).strip()
            task_id = str(body.get("task_id", "unknown")).strip()
            if not trial_id:
                self._send_json(handler, 400, {"error": {"message": "trial_id required"}})
                return
            try:
                trial_token = self.register_trial(trial_id, arm, task_id)
            except ValueError as exc:
                self._send_json(handler, 409, {"error": {"message": str(exc)}})
                return
            self._send_json(
                handler,
                201,
                {"trial_id": trial_id, "trial_token": trial_token},
            )
            return
        m_rev = _ADMIN_REVOKE_RE.match(path_only)
        if method == "POST" and m_rev:
            try:
                summary = self.revoke_trial(m_rev.group(1))
            except KeyError:
                self._send_json(handler, 404, {"error": {"message": "unknown trial"}})
                return
            self._send_json(handler, 200, summary)
            return
        m_get = _ADMIN_TRIAL_RE.match(path_only)
        if method == "GET" and m_get:
            try:
                summary = self.get_trial_summary(m_get.group(1))
            except KeyError:
                self._send_json(handler, 404, {"error": {"message": "unknown trial"}})
                return
            self._send_json(handler, 200, summary)
            return
        self._send_json(handler, 404, {"error": {"message": "unknown admin route"}})

    def _drain_upstream_after_disconnect(
        self,
        conn: http.client.HTTPConnection,
        resp: http.client.HTTPResponse,
        tracker: SseUsageTracker,
    ) -> int:
        """Drain remaining upstream SSE bytes on client disconnect so trailing usage is captured."""
        drained = 0
        max_bytes = 8 * 1024 * 1024
        deadline = time.monotonic() + self.disconnect_drain_secs
        raw_fp = getattr(resp, "fp", None)
        raw_io = getattr(raw_fp, "raw", None)
        sock = conn.sock or getattr(raw_io, "_sock", None)
        while drained < max_bytes:
            remaining = deadline - time.monotonic()
            if remaining <= 0.0:
                break
            if sock is not None:
                try:
                    sock.settimeout(max(0.05, remaining))
                except Exception:
                    pass
            try:
                chunk = resp.readline(min(65536, max_bytes - drained))
            except Exception:
                break
            if not chunk:
                break
            drained += len(chunk)
            tracker.feed(chunk)
        return drained

    def _release_reservation_locked(self, amount: float) -> None:
        if amount <= 0.0:
            return
        self._active_reservations = max(0, self._active_reservations - 1)
        if self._active_reservations == 0:
            self._reserved_usd = 0.0
        else:
            self._reserved_usd = max(0.0, self._reserved_usd - amount)

    def _record_request(
        self,
        *,
        trial_id: str,
        arm: str,
        task_id: str,
        wire_api: str,
        method: str,
        subpath: str,
        status: int,
        meta: Dict[str, Any],
        latency_ms: float,
        ttft_ms: Optional[float],
        usage: TokenUsage,
        request_bytes: int,
        response_bytes: int,
        error_type: Optional[str],
        count_as_post_exit: bool = False,
        usage_missing: bool = False,
        cost_source_override: Optional[str] = None,
        release_reservation_usd: float = 0.0,
    ) -> None:
        price = self._resolve_request_price(meta.get("model"))
        cost = compute_cost_usd(
            price,
            usage.uncached_input_tokens,
            usage.cached_input_tokens,
            usage.output_tokens,
            usage.cache_write_tokens,
        )
        if cost_source_override is not None:
            cost_source = cost_source_override if price is not None else "unpriced"
        elif usage_missing:
            cost_source = "usage_missing"
        elif price is not None:
            cost_source = price.source
        else:
            cost_source = "unpriced"

        with self._lock:
            self._seq += 1
            seq = self._seq
            self._release_reservation_locked(release_reservation_usd)
            self._total_cost_usd += cost
            cum_cost = self._total_cost_usd
            ledger = self._trials.get(trial_id)
            if ledger is not None:
                if count_as_post_exit:
                    ledger.post_exit_attempts += 1
                if usage_missing:
                    ledger.usage_missing_count += 1
                ledger.requests += 1
                if status == 200:
                    ledger.http_200 += 1
                else:
                    ledger.non_200 += 1
                if meta.get("model") and meta["model"] not in ledger.models_seen:
                    ledger.models_seen.append(meta["model"])
                effort_val = meta.get("effort")
                if effort_val not in ledger.efforts_seen:
                    ledger.efforts_seen.append(effort_val)
                ledger.uncached_input_tokens += usage.uncached_input_tokens
                ledger.cached_input_tokens += usage.cached_input_tokens
                ledger.cache_write_tokens += usage.cache_write_tokens
                ledger.output_tokens += usage.output_tokens
                ledger.reasoning_tokens += usage.reasoning_tokens
                ledger.cost_usd += cost
                ledger.latency_ms_total += latency_ms
            record = {
                "ts": round(time.time(), 6),
                "seq": seq,
                "trial_id": trial_id,
                "arm": arm,
                "task_id": task_id,
                "wire_api": wire_api,
                "method": method,
                "path": subpath.split("?", 1)[0],
                "status": status,
                "model": meta.get("model"),
                "effort": meta.get("effort"),
                "stream": bool(meta.get("stream", False)),
                "message_count": int(meta.get("message_count", 0)),
                "tool_count": int(meta.get("tool_count", 0)),
                "latency_ms": round(latency_ms, 2),
                "ttft_ms": round(ttft_ms, 2) if ttft_ms is not None else None,
                "uncached_input_tokens": usage.uncached_input_tokens,
                "cached_input_tokens": usage.cached_input_tokens,
                "cache_write_tokens": usage.cache_write_tokens,
                "output_tokens": usage.output_tokens,
                "reasoning_tokens": usage.reasoning_tokens,
                "usage_missing": bool(usage_missing),
                "cost_source": cost_source,
                "cost_usd": round(cost, 8),
                "cumulative_cost_usd": round(cum_cost, 8),
                "request_bytes": request_bytes,
                "response_bytes": response_bytes,
                "error_type": error_type,
            }
            self._append_jsonl_locked(self.requests_log_path, record)

    def _handle_trial_proxy(
        self,
        handler: http.server.BaseHTTPRequestHandler,
        method: str,
        trial_id: str,
        subpath: str,
    ) -> None:
        t0 = time.monotonic()
        raw_body = self._read_request_body(handler)
        wire_api = detect_wire_api(subpath, self.wire_api)

        body_obj: Any = None
        if raw_body:
            try:
                body_obj = json.loads(raw_body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                body_obj = None
        meta = extract_request_metadata(body_obj, wire_api)
        req_price = self._resolve_request_price(meta.get("model"))

        presented = self._extract_presented_token(handler)
        reserve_usd = 0.0
        unpriced = False
        over_cap = False
        with self._lock:
            ledger = self._trials.get(trial_id)
            arm = ledger.arm if ledger else "unknown"
            task_id = ledger.task_id if ledger else "unknown"
            token_ok = (
                ledger is not None
                and bool(presented)
                and not hmac.compare_digest(presented, self.admin_token)
                and hmac.compare_digest(presented, ledger.token)
            )
            revoked = ledger is not None and ledger.revoked_at is not None
            if token_ok and not revoked:
                unpriced = self.require_price and req_price is None
                if not unpriced and self.cap_usd is not None and self.cap_usd > 0.0:
                    est_usd = _estimate_request_reserve_usd(body_obj, raw_body, req_price)
                    committed = self._total_cost_usd + self._reserved_usd
                    if committed >= self.cap_usd or (
                        committed > 0.0 and committed + est_usd > self.cap_usd
                    ):
                        over_cap = True
                    elif est_usd > 0.0:
                        reserve_usd = est_usd
                        self._reserved_usd += reserve_usd
                        self._active_reservations += 1

        if not token_ok:
            elapsed = (time.monotonic() - t0) * 1000.0
            self._record_request(
                trial_id=trial_id,
                arm=arm,
                task_id=task_id,
                wire_api=wire_api,
                method=method,
                subpath=subpath,
                status=401,
                meta=meta,
                latency_ms=elapsed,
                ttft_ms=None,
                usage=TokenUsage(),
                request_bytes=len(raw_body),
                response_bytes=0,
                error_type="unauthorized",
            )
            self._send_json(
                handler,
                401,
                {"error": {"message": "invalid or missing trial token", "type": "unauthorized"}},
            )
            return

        if revoked:
            elapsed = (time.monotonic() - t0) * 1000.0
            self._record_request(
                trial_id=trial_id,
                arm=arm,
                task_id=task_id,
                wire_api=wire_api,
                method=method,
                subpath=subpath,
                status=403,
                meta=meta,
                latency_ms=elapsed,
                ttft_ms=None,
                usage=TokenUsage(),
                request_bytes=len(raw_body),
                response_bytes=0,
                error_type="trial_revoked",
                count_as_post_exit=True,
            )
            self._send_json(
                handler,
                403,
                {"error": {"message": "trial token revoked", "type": "trial_revoked"}},
            )
            return

        if unpriced:
            elapsed = (time.monotonic() - t0) * 1000.0
            self._record_request(
                trial_id=trial_id,
                arm=arm,
                task_id=task_id,
                wire_api=wire_api,
                method=method,
                subpath=subpath,
                status=400,
                meta=meta,
                latency_ms=elapsed,
                ttft_ms=None,
                usage=TokenUsage(),
                request_bytes=len(raw_body),
                response_bytes=0,
                error_type="unpriced_model",
            )
            self._send_json(
                handler,
                400,
                {
                    "error": {
                        "message": f"no pricing available for model {meta.get('model')!r}; pass --prices in,cached,out[,write]",
                        "type": "unpriced_model",
                    }
                },
            )
            return

        if over_cap:
            elapsed = (time.monotonic() - t0) * 1000.0
            self._record_request(
                trial_id=trial_id,
                arm=arm,
                task_id=task_id,
                wire_api=wire_api,
                method=method,
                subpath=subpath,
                status=402,
                meta=meta,
                latency_ms=elapsed,
                ttft_ms=None,
                usage=TokenUsage(),
                request_bytes=len(raw_body),
                response_bytes=0,
                error_type="budget_exceeded",
            )
            self._send_json(
                handler,
                402,
                {
                    "error": {
                        "message": f"eval spend cap (${self.cap_usd:.4f}) reached",
                        "type": "budget_exceeded",
                    }
                },
            )
            return

        # Enforce stream_options.include_usage=true on streaming Chat Completions.
        forward_body = raw_body
        if (
            wire_api == "chat"
            and isinstance(body_obj, dict)
            and body_obj.get("stream") is True
        ):
            stream_opts = body_obj.get("stream_options")
            if not isinstance(stream_opts, dict) or stream_opts.get("include_usage") is not True:
                mutated = dict(body_obj)
                opts_copy = dict(stream_opts) if isinstance(stream_opts, dict) else {}
                opts_copy["include_usage"] = True
                mutated["stream_options"] = opts_copy
                forward_body = json.dumps(mutated, separators=(",", ":")).encode("utf-8")

        upstream_headers: Dict[str, str] = {}
        for k, v in handler.headers.items():
            if k.lower() in _STRIP_REQUEST_HEADERS:
                continue
            upstream_headers[k] = v
        upstream_headers["Accept-Encoding"] = "identity"
        if wire_api == "anthropic":
            if self._upstream_api_key:
                upstream_headers["x-api-key"] = self._upstream_api_key
            if not any(k.lower() == "anthropic-version" for k in upstream_headers):
                upstream_headers["anthropic-version"] = "2023-06-01"
        else:
            if self._upstream_api_key:
                upstream_headers["Authorization"] = f"Bearer {self._upstream_api_key}"
        if forward_body:
            upstream_headers["Content-Length"] = str(len(forward_body))

        target_path = _build_upstream_path(self.upstream_base_path, subpath)
        conn: Optional[http.client.HTTPConnection] = None
        resp: Optional[http.client.HTTPResponse] = None
        tracker: Optional[SseUsageTracker] = None
        upstream_status: Optional[int] = None
        resp_encoding = ""
        ttft_ms: Optional[float] = None
        response_bytes = 0
        reserved_this_req = reserve_usd
        response_headers_sent = False
        client_disconnected = False
        try:
            if self.upstream_scheme == "https":
                ctx = ssl.create_default_context()
                conn = http.client.HTTPSConnection(
                    self.upstream_host,
                    self.upstream_port,
                    timeout=self.upstream_timeout_secs,
                    context=ctx,
                )
            else:
                conn = http.client.HTTPConnection(
                    self.upstream_host,
                    self.upstream_port,
                    timeout=self.upstream_timeout_secs,
                )
            conn.request(method, target_path, body=forward_body or None, headers=upstream_headers)
            resp = conn.getresponse()
            status = resp.status
            upstream_status = status
            resp_content_type = resp.getheader("Content-Type", "")
            resp_encoding = (resp.getheader("Content-Encoding") or "").lower()
            is_sse = "text/event-stream" in resp_content_type.lower()
            tracker = SseUsageTracker(wire_api=wire_api, is_sse=is_sse)

            final_tail: Optional[bytes] = None
            if is_sse and resp_encoding != "gzip":
                try:
                    handler.send_response(status)
                    for hk, hv in resp.getheaders():
                        hkl = hk.lower()
                        if hkl in _HOP_BY_HOP_HEADERS or hkl == "content-length":
                            continue
                        handler.send_header(hk, hv)
                    handler.send_header("Transfer-Encoding", "chunked")
                    handler.send_header("Cache-Control", "no-cache")
                    handler.send_header("Connection", "close")
                    handler.end_headers()
                    response_headers_sent = True
                except (BrokenPipeError, ConnectionResetError, OSError):
                    client_disconnected = True

                if client_disconnected:
                    response_bytes += self._drain_upstream_after_disconnect(conn, resp, tracker)
                else:
                    while True:
                        chunk = resp.readline()
                        if not chunk:
                            break
                        if ttft_ms is None:
                            ttft_ms = (time.monotonic() - t0) * 1000.0
                        response_bytes += len(chunk)
                        tracker.feed(chunk)
                        try:
                            handler.wfile.write(f"{len(chunk):x}\r\n".encode("ascii"))
                            handler.wfile.write(chunk)
                            handler.wfile.write(b"\r\n")
                            handler.wfile.flush()
                        except (BrokenPipeError, ConnectionResetError, OSError):
                            client_disconnected = True
                            response_bytes += self._drain_upstream_after_disconnect(conn, resp, tracker)
                            break
                    if not client_disconnected:
                        # Emit the chunked EOF marker AFTER recording ledger/cost so the client
                        # never observes EOF before accounting and reservation release commit.
                        final_tail = b"0\r\n\r\n"
            else:
                raw_resp = resp.read()
                ttft_ms = (time.monotonic() - t0) * 1000.0
                if resp_encoding == "gzip" and raw_resp:
                    decoded = gzip.decompress(raw_resp)
                else:
                    decoded = raw_resp
                response_bytes = len(decoded)
                tracker.feed(decoded)

                try:
                    handler.send_response(status)
                    for hk, hv in resp.getheaders():
                        hkl = hk.lower()
                        if hkl in _HOP_BY_HOP_HEADERS or hkl in ("content-length", "content-encoding"):
                            continue
                        handler.send_header(hk, hv)
                    handler.send_header("Content-Length", str(len(decoded)))
                    handler.send_header("Connection", "close")
                    if decoded:
                        handler.end_headers()
                        response_headers_sent = True
                        if len(decoded) > 1:
                            handler.wfile.write(decoded[:-1])
                            handler.wfile.flush()
                        final_tail = decoded[-1:]
                except (BrokenPipeError, ConnectionResetError, OSError):
                    client_disconnected = True

            elapsed = (time.monotonic() - t0) * 1000.0
            rel = reserved_this_req
            reserved_this_req = 0.0
            if client_disconnected:
                usage, usage_missing, cost_source_override = _resolve_partial_usage(
                    tracker,
                    len(forward_body),
                    response_bytes,
                    require_response_bytes=False,
                    status_2xx=(200 <= status < 300),
                    estimate_source="disconnect_estimate",
                )
                self._record_request(
                    trial_id=trial_id,
                    arm=arm,
                    task_id=task_id,
                    wire_api=wire_api,
                    method=method,
                    subpath=subpath,
                    status=499,
                    meta=meta,
                    latency_ms=elapsed,
                    ttft_ms=ttft_ms,
                    usage=usage,
                    request_bytes=len(forward_body),
                    response_bytes=response_bytes,
                    error_type="client_disconnected",
                    usage_missing=usage_missing,
                    cost_source_override=cost_source_override,
                    release_reservation_usd=rel,
                )
            else:
                usage = tracker.finish()
                usage_missing = status == 200 and not tracker.saw_final_usage
                self._record_request(
                    trial_id=trial_id,
                    arm=arm,
                    task_id=task_id,
                    wire_api=wire_api,
                    method=method,
                    subpath=subpath,
                    status=status,
                    meta=meta,
                    latency_ms=elapsed,
                    ttft_ms=ttft_ms,
                    usage=usage,
                    request_bytes=len(forward_body),
                    response_bytes=response_bytes,
                    error_type=None if status == 200 else "upstream_http_error",
                    usage_missing=usage_missing,
                    release_reservation_usd=rel,
                )
                try:
                    if not response_headers_sent:
                        handler.end_headers()
                        response_headers_sent = True
                    if final_tail:
                        handler.wfile.write(final_tail)
                    handler.wfile.flush()
                except (BrokenPipeError, ConnectionResetError, OSError):
                    pass
        except Exception as exc:
            elapsed = (time.monotonic() - t0) * 1000.0
            safe_msg = self._scrub(str(exc))
            if isinstance(exc, http.client.IncompleteRead) and exc.partial:
                response_bytes += len(exc.partial)
                if tracker is not None and resp_encoding != "gzip":
                    tracker.feed(exc.partial)
            observed_usage, usage_missing, cost_source_override = _resolve_partial_usage(
                tracker,
                len(forward_body),
                response_bytes,
                require_response_bytes=(upstream_status is None),
                status_2xx=(upstream_status is None or 200 <= upstream_status < 300),
                estimate_source="upstream_error_estimate",
            )
            rel = reserved_this_req
            reserved_this_req = 0.0
            self._record_request(
                trial_id=trial_id,
                arm=arm,
                task_id=task_id,
                wire_api=wire_api,
                method=method,
                subpath=subpath,
                status=502,
                meta=meta,
                latency_ms=elapsed,
                ttft_ms=ttft_ms,
                usage=observed_usage,
                request_bytes=len(forward_body),
                response_bytes=response_bytes,
                error_type="upstream_connection_error",
                usage_missing=usage_missing,
                cost_source_override=cost_source_override,
                release_reservation_usd=rel,
            )
            if not response_headers_sent and not client_disconnected:
                try:
                    self._send_json(
                        handler,
                        502,
                        {"error": {"message": f"upstream error: {safe_msg}", "type": "bad_gateway"}},
                    )
                except Exception:
                    pass
        finally:
            if reserved_this_req > 0.0:
                with self._lock:
                    self._release_reservation_locked(reserved_this_req)
                reserved_this_req = 0.0
            if resp is not None:
                try:
                    resp.close()
                except Exception:
                    pass
            if conn is not None:
                try:
                    conn.close()
                except Exception:
                    pass


# --- Local scripted SSE mock upstream for $0.00 offline E2E verification ---

_MOCK_SMOKE_PATCHES: Dict[str, Tuple[str, str]] = {
    "csv_clean.py": (
        "csv_clean.py",
        '''"""RFC 4180 CSV parser and JSON summary helper."""

import csv
import io
import json


def parse_rows(text: str):
    reader = csv.reader(io.StringIO(text, newline=""))
    return [row for row in reader if row]


def summarize(path: str) -> str:
    with open(path, "r", encoding="utf-8", newline="") as fh:
        rows = parse_rows(fh.read())
    if not rows:
        return json.dumps({"columns": [], "rows": []})
    header = rows[0]
    records = [dict(zip(header, row)) for row in rows[1:]]
    return json.dumps({"columns": header, "rows": records})
''',
    ),
    "summarize.sh": (
        "summarize.sh",
        '''#!/bin/sh
set -eu
logfile="${1:?usage: summarize.sh <logfile>}"
total=$(wc -l < "$logfile" | tr -d ' ')
errors=$(awk '$1 == "ERROR" || ($2 + 0) >= 500 { c++ } END { print c + 0 }' "$logfile")
top_path=$(awk '{ counts[$3]++ } END { best=""; max=0; for (p in counts) { if (counts[p] > max || (counts[p] == max && (best == "" || p < best))) { max = counts[p]; best = p } } print best }' "$logfile")
printf 'total=%s\\nerrors=%s\\ntop_path=%s\\n' "$total" "$errors" "$top_path"
''',
    ),
    "kvstore.py": (
        "kvstore.py",
        '''"""In-memory key-value store with TTL expiry and atomic JSON persistence."""

import json
import os
import tempfile
import time


class KVStore:
    def __init__(self):
        self._data = {}

    def _purge(self, now=None):
        now = time.time() if now is None else now
        expired = [k for k, (_, exp) in self._data.items() if exp is not None and exp <= now]
        for k in expired:
            del self._data[k]

    def set(self, key, value, ttl=None, now=None):
        now = time.time() if now is None else now
        exp = None if ttl is None else now + float(ttl)
        self._data[key] = (value, exp)

    def get(self, key, default=None, now=None):
        self._purge(now=now)
        if key not in self._data:
            return default
        return self._data[key][0]

    def delete(self, key, now=None):
        self._purge(now=now)
        if key in self._data:
            del self._data[key]
            return True
        return False

    def keys(self, now=None):
        self._purge(now=now)
        return sorted(self._data.keys())

    def save(self, path, now=None):
        self._purge(now=now)
        directory = os.path.dirname(os.path.abspath(path)) or "."
        fd, tmp = tempfile.mkstemp(dir=directory, prefix=".kvtmp-")
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as fh:
                json.dump(self._data, fh)
            os.replace(tmp, path)
        except Exception:
            if os.path.exists(tmp):
                os.unlink(tmp)
            raise

    @classmethod
    def load(cls, path, now=None):
        store = cls()
        with open(path, "r", encoding="utf-8") as fh:
            raw = json.load(fh)
        for k, pair in raw.items():
            store._data[k] = (pair[0], pair[1])
        store._purge(now=now)
        return store
''',
    ),
}


def _collect_tool_names(raw_tools: Any, out: List[str]) -> None:
    if not isinstance(raw_tools, list):
        return
    for tool in raw_tools:
        if not isinstance(tool, dict):
            continue
        if isinstance(tool.get("name"), str):
            out.append(tool["name"])
        elif isinstance(tool.get("function"), dict) and isinstance(tool["function"].get("name"), str):
            out.append(tool["function"]["name"])


def _extract_prompt_and_tool_state(body: Dict[str, Any], wire_api: str) -> Tuple[str, bool, List[str]]:
    """Inspect request messages/input to extract user prompt, whether tool output exists, and tool names."""
    tool_names: List[str] = []
    _collect_tool_names(body.get("tools"), tool_names)

    user_texts: List[str] = []
    has_tool_result = False
    items = body.get("input") if wire_api == "responses" else body.get("messages")
    if isinstance(items, str):
        user_texts.append(items)
    elif isinstance(items, list):
        for item in items:
            if not isinstance(item, dict):
                continue
            itype = item.get("type")
            role = item.get("role")
            if itype == "additional_tools":
                _collect_tool_names(item.get("tools"), tool_names)
            if itype == "function_call_output" or role == "tool":
                has_tool_result = True
            content = item.get("content")
            if isinstance(content, str):
                if role == "user":
                    user_texts.append(content)
            elif isinstance(content, list):
                for part in content:
                    if not isinstance(part, dict):
                        continue
                    if part.get("type") == "tool_result":
                        has_tool_result = True
                    txt = part.get("text")
                    if role == "user" and isinstance(txt, str):
                        user_texts.append(txt)
    return "\n".join(user_texts), has_tool_result, tool_names


def _choose_mock_tool_call(prompt_text: str, tool_names: Sequence[str]) -> Optional[Tuple[str, Dict[str, Any]]]:
    for marker, (rel_path, fixed_content) in _MOCK_SMOKE_PATCHES.items():
        if marker in prompt_text:
            if "write_file" in tool_names:
                return ("write_file", {"path": rel_path, "content": fixed_content})
            if "bash" in tool_names:
                encoded = json.dumps(fixed_content)
                cmd = f"python3 -c 'open({rel_path!r}, \"w\").write({encoded})'"
                return ("bash", {"command": cmd})
    if "bash" in tool_names:
        return ("bash", {"command": "ls -la"})
    return None


class MockUpstreamServer:
    """Local scripted SSE upstream supporting Responses, Chat Completions, and Anthropic Messages."""

    def __init__(
        self,
        expected_api_key: str = "mock-upstream-secret-key-for-e2e",
        bind_host: str = "127.0.0.1",
        bind_port: int = 0,
        custom_responder: Optional[
            Callable[[str, str, Dict[str, str], Dict[str, Any]], Tuple[int, str, List[bytes]]]
        ] = None,
    ) -> None:
        self.expected_api_key = expected_api_key
        self.custom_responder = custom_responder
        self.received_requests: List[Dict[str, Any]] = []
        self._lock = threading.Lock()
        self._call_seq = 0
        mock_ref = self

        class _MockHandler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, fmt: str, *args: Any) -> None:
                return

            def do_POST(self) -> None:
                mock_ref._handle_post(self)

        class _Server(http.server.ThreadingHTTPServer):
            allow_reuse_address = True
            daemon_threads = True

        self._server = _Server((bind_host, bind_port), _MockHandler)
        self.bind_host, self.port = self._server.server_address[:2]
        self.base_url = f"http://{self.bind_host}:{self.port}/v1"
        self._thread = threading.Thread(
            target=self._server.serve_forever,
            name="repro-mock-upstream",
            daemon=True,
        )

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5.0)

    def __enter__(self) -> "MockUpstreamServer":
        self.start()
        return self

    def __exit__(self, *exc: Any) -> None:
        self.stop()

    def _check_auth(self, handler: http.server.BaseHTTPRequestHandler, wire_api: str) -> bool:
        if not self.expected_api_key:
            return True
        if wire_api == "anthropic":
            got = handler.headers.get("x-api-key", "").strip()
        else:
            auth = handler.headers.get("Authorization", "").strip()
            got = auth[7:].strip() if auth.lower().startswith("bearer ") else ""
        return hmac.compare_digest(got, self.expected_api_key)

    def _handle_post(self, handler: http.server.BaseHTTPRequestHandler) -> None:
        path = urllib.parse.urlsplit(handler.path).path
        wire_api = detect_wire_api(path, "responses")
        cl = int(handler.headers.get("Content-Length", "0") or "0")
        raw = handler.rfile.read(max(0, cl))
        try:
            body = json.loads(raw.decode("utf-8")) if raw else {}
        except json.JSONDecodeError:
            body = {}

        headers_lower = {k.lower(): v for k, v in handler.headers.items()}
        with self._lock:
            self._call_seq += 1
            seq = self._call_seq
            self.received_requests.append(
                {
                    "seq": seq,
                    "path": path,
                    "wire_api": wire_api,
                    "model": body.get("model"),
                    "stream": body.get("stream"),
                    "stream_options": body.get("stream_options"),
                    "auth_ok": self._check_auth(handler, wire_api),
                }
            )

        if not self._check_auth(handler, wire_api):
            err = json.dumps({"error": {"message": "invalid mock upstream key"}}).encode("utf-8")
            handler.send_response(401)
            handler.send_header("Content-Type", "application/json")
            handler.send_header("Content-Length", str(len(err)))
            handler.send_header("Connection", "close")
            handler.end_headers()
            handler.wfile.write(err)
            return

        if self.custom_responder is not None:
            status, ctype, chunks = self.custom_responder(path, wire_api, headers_lower, body)
            self._write_response(handler, status, ctype, chunks)
            return

        model = str(body.get("model") or "mock-model")
        prompt_text, has_tool_result, tool_names = _extract_prompt_and_tool_state(body, wire_api)
        tool_call = None if has_tool_result else _choose_mock_tool_call(prompt_text, tool_names)

        if wire_api == "responses":
            chunks = self._build_responses_sse(seq, model, tool_call, cached=has_tool_result)
        elif wire_api == "chat":
            chunks = self._build_chat_sse(seq, model, tool_call, cached=has_tool_result)
        else:
            chunks = self._build_anthropic_sse(seq, model, tool_call, cached=has_tool_result)
        self._write_response(handler, 200, "text/event-stream", chunks)

    def _write_response(
        self,
        handler: http.server.BaseHTTPRequestHandler,
        status: int,
        content_type: str,
        chunks: Sequence[bytes],
    ) -> None:
        if "text/event-stream" in content_type:
            handler.send_response(status)
            handler.send_header("Content-Type", content_type)
            handler.send_header("Transfer-Encoding", "chunked")
            handler.send_header("Connection", "close")
            handler.end_headers()
            for chunk in chunks:
                handler.wfile.write(f"{len(chunk):x}\r\n".encode("ascii"))
                handler.wfile.write(chunk)
                handler.wfile.write(b"\r\n")
                handler.wfile.flush()
            handler.wfile.write(b"0\r\n\r\n")
            handler.wfile.flush()
        else:
            payload = b"".join(chunks)
            handler.send_response(status)
            handler.send_header("Content-Type", content_type)
            handler.send_header("Content-Length", str(len(payload)))
            handler.send_header("Connection", "close")
            handler.end_headers()
            handler.wfile.write(payload)
            handler.wfile.flush()

    def _build_responses_sse(
        self,
        seq: int,
        model: str,
        tool_call: Optional[Tuple[str, Dict[str, Any]]],
        cached: bool,
    ) -> List[bytes]:
        in_tok = 1600 if cached else 1000
        cached_tok = 1100 if cached else 200
        out_tok = 48 if tool_call else 24
        usage = {
            "input_tokens": in_tok,
            "input_tokens_details": {"cached_tokens": cached_tok},
            "output_tokens": out_tok,
            "output_tokens_details": {"reasoning_tokens": 8},
            "total_tokens": in_tok + out_tok,
        }
        events: List[bytes] = []
        if tool_call is not None:
            tname, targs = tool_call
            args_str = json.dumps(targs, separators=(",", ":"))
            item = {
                "type": "function_call",
                "call_id": f"call_mock_{seq}",
                "name": tname,
                "arguments": args_str,
                "status": "completed",
            }
            ev1 = {"type": "response.output_item.done", "output_index": 0, "item": item}
            ev2 = {
                "type": "response.completed",
                "response": {
                    "id": f"resp_mock_{seq}",
                    "status": "completed",
                    "model": model,
                    "output": [item],
                    "usage": usage,
                },
            }
            events.append(f"event: response.output_item.done\ndata: {json.dumps(ev1)}\n\n".encode("utf-8"))
            events.append(f"event: response.completed\ndata: {json.dumps(ev2)}\n\n".encode("utf-8"))
        else:
            reply_text = "Completed the requested fix."
            ev1 = {"type": "response.output_text.delta", "delta": reply_text}
            ev2 = {
                "type": "response.completed",
                "response": {
                    "id": f"resp_mock_{seq}",
                    "status": "completed",
                    "model": model,
                    "output": [
                        {
                            "type": "message",
                            "role": "assistant",
                            "status": "completed",
                            "content": [{"type": "output_text", "text": reply_text}],
                        }
                    ],
                    "usage": usage,
                },
            }
            events.append(f"event: response.output_text.delta\ndata: {json.dumps(ev1)}\n\n".encode("utf-8"))
            events.append(f"event: response.completed\ndata: {json.dumps(ev2)}\n\n".encode("utf-8"))
        return events

    def _build_chat_sse(
        self,
        seq: int,
        model: str,
        tool_call: Optional[Tuple[str, Dict[str, Any]]],
        cached: bool,
    ) -> List[bytes]:
        in_tok = 1600 if cached else 1000
        cached_tok = 1100 if cached else 200
        out_tok = 48 if tool_call else 24
        chunks: List[bytes] = []
        if tool_call is not None:
            tname, targs = tool_call
            c1 = {
                "id": f"chatcmpl_mock_{seq}",
                "object": "chat.completion.chunk",
                "model": model,
                "choices": [
                    {
                        "index": 0,
                        "delta": {
                            "role": "assistant",
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": f"call_mock_{seq}",
                                    "type": "function",
                                    "function": {
                                        "name": tname,
                                        "arguments": json.dumps(targs, separators=(",", ":")),
                                    },
                                }
                            ],
                        },
                        "finish_reason": None,
                    }
                ],
            }
            c2 = {
                "id": f"chatcmpl_mock_{seq}",
                "object": "chat.completion.chunk",
                "model": model,
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
            }
            chunks.append(f"data: {json.dumps(c1)}\n\n".encode("utf-8"))
            chunks.append(f"data: {json.dumps(c2)}\n\n".encode("utf-8"))
        else:
            c1 = {
                "id": f"chatcmpl_mock_{seq}",
                "object": "chat.completion.chunk",
                "model": model,
                "choices": [
                    {
                        "index": 0,
                        "delta": {"role": "assistant", "content": "Completed the requested fix."},
                        "finish_reason": None,
                    }
                ],
            }
            c2 = {
                "id": f"chatcmpl_mock_{seq}",
                "object": "chat.completion.chunk",
                "model": model,
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            }
            chunks.append(f"data: {json.dumps(c1)}\n\n".encode("utf-8"))
            chunks.append(f"data: {json.dumps(c2)}\n\n".encode("utf-8"))
        c_usage = {
            "id": f"chatcmpl_mock_{seq}",
            "object": "chat.completion.chunk",
            "model": model,
            "choices": [],
            "usage": {
                "prompt_tokens": in_tok,
                "completion_tokens": out_tok,
                "total_tokens": in_tok + out_tok,
                "prompt_tokens_details": {"cached_tokens": cached_tok},
                "completion_tokens_details": {"reasoning_tokens": 8},
            },
        }
        chunks.append(f"data: {json.dumps(c_usage)}\n\n".encode("utf-8"))
        chunks.append(b"data: [DONE]\n\n")
        return chunks

    def _build_anthropic_sse(
        self,
        seq: int,
        model: str,
        tool_call: Optional[Tuple[str, Dict[str, Any]]],
        cached: bool,
    ) -> List[bytes]:
        uncached_in = 500 if cached else 800
        cache_read = 1100 if cached else 200
        cache_write = 0 if cached else 100
        out_tok = 48 if tool_call else 24
        events: List[bytes] = []
        ev_start = {
            "type": "message_start",
            "message": {
                "id": f"msg_mock_{seq}",
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": [],
                "stop_reason": None,
                "usage": {
                    "input_tokens": uncached_in,
                    "cache_read_input_tokens": cache_read,
                    "cache_creation_input_tokens": cache_write,
                    "output_tokens": 1,
                },
            },
        }
        events.append(f"event: message_start\ndata: {json.dumps(ev_start)}\n\n".encode("utf-8"))
        if tool_call is not None:
            tname, targs = tool_call
            events.append(
                f"event: content_block_start\ndata: {json.dumps({'type': 'content_block_start', 'index': 0, 'content_block': {'type': 'tool_use', 'id': f'toolu_mock_{seq}', 'name': tname, 'input': {}}})}\n\n".encode(
                    "utf-8"
                )
            )
            events.append(
                f"event: content_block_delta\ndata: {json.dumps({'type': 'content_block_delta', 'index': 0, 'delta': {'type': 'input_json_delta', 'partial_json': json.dumps(targs, separators=(',', ':'))}})}\n\n".encode(
                    "utf-8"
                )
            )
            events.append(
                f"event: content_block_stop\ndata: {json.dumps({'type': 'content_block_stop', 'index': 0})}\n\n".encode(
                    "utf-8"
                )
            )
            stop_reason = "tool_use"
        else:
            events.append(
                f"event: content_block_start\ndata: {json.dumps({'type': 'content_block_start', 'index': 0, 'content_block': {'type': 'text', 'text': ''}})}\n\n".encode(
                    "utf-8"
                )
            )
            events.append(
                f"event: content_block_delta\ndata: {json.dumps({'type': 'content_block_delta', 'index': 0, 'delta': {'type': 'text_delta', 'text': 'Completed the requested fix.'}})}\n\n".encode(
                    "utf-8"
                )
            )
            events.append(
                f"event: content_block_stop\ndata: {json.dumps({'type': 'content_block_stop', 'index': 0})}\n\n".encode(
                    "utf-8"
                )
            )
            stop_reason = "end_turn"
        events.append(
            f"event: message_delta\ndata: {json.dumps({'type': 'message_delta', 'delta': {'stop_reason': stop_reason}, 'usage': {'output_tokens': out_tok}})}\n\n".encode(
                "utf-8"
            )
        )
        events.append(f"event: message_stop\ndata: {json.dumps({'type': 'message_stop'})}\n\n".encode("utf-8"))
        return events
