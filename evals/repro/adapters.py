"""Arm command builders for openmax, codex, pi, opencode, claude, and custom JSON arm specs."""

from __future__ import annotations

from dataclasses import dataclass, field
import json
from pathlib import Path
import shlex
from typing import Any, Dict, List, Optional, Tuple

from evals.repro.meter import normalize_wire_api
from evals.repro.tools import (
    RIVAL_PINS,
    ToolArtifact,
    detect_linux_arch,
    probe_binary_version,
    resolve_openmax,
    resolve_rival,
    sha256_file,
    sha256_tree,
)

RELAY_PORT = 18080
EVAL_HOME = "/tmp/eval-home"
PROMPT_FILE = "/tmp/eval-prompt.txt"

SUPPORTED_EFFORTS = frozenset({"none", "minimal", "low", "medium", "high", "xhigh", "max"})
_OPENCODE_OPENAI_EFFORTS = frozenset({"none", "minimal", "low", "medium", "high", "xhigh"})
_OPENCODE_ANTHROPIC_EFFORTS = frozenset({"low", "medium", "high", "max"})


@dataclass(frozen=True)
class ArmSpec:
    name: str
    kind: str  # "openmax" | "codex" | "pi" | "opencode" | "claude" | "custom"
    artifact: Optional[ToolArtifact] = None
    custom_config: Optional[Dict[str, Any]] = None

    def to_manifest_dict(self) -> Dict[str, Any]:
        out: Dict[str, Any] = {"name": self.name, "kind": self.kind}
        if self.artifact is not None:
            out["artifact"] = self.artifact.to_manifest_dict()
        elif self.custom_config is not None:
            out["custom_config_keys"] = sorted(self.custom_config.keys())
        return out


@dataclass(frozen=True)
class ArmInvocation:
    base_url: str
    env: Dict[str, str]
    files: Dict[str, str]
    command: List[str]
    mounts: List[Tuple[Path, str, bool]] = field(default_factory=list)


def trial_base_url(trial_id: str) -> str:
    return f"http://127.0.0.1:{RELAY_PORT}/t/{trial_id}/v1"


def _openmax_wire_name(wire_api: str) -> str:
    w = normalize_wire_api(wire_api)
    if w == "chat":
        return "chat_completions"
    return w


def _pi_wire_name(wire_api: str) -> str:
    w = normalize_wire_api(wire_api)
    if w == "responses":
        return "openai-responses"
    if w == "anthropic":
        return "anthropic-messages"
    return "openai-completions"


def load_custom_arm(spec_str: str) -> ArmSpec:
    """Load a custom JSON arm specification from a file path or inline JSON."""
    raw = spec_str.strip()
    if raw.startswith("{"):
        cfg = json.loads(raw)
        source_label = "inline-json"
    else:
        path = Path(raw).expanduser().resolve()
        if not path.is_file():
            raise FileNotFoundError(f"custom arm JSON not found: {path}")
        cfg = json.loads(path.read_text(encoding="utf-8"))
        source_label = f"custom:{path}"

    if not isinstance(cfg, dict):
        raise ValueError("custom arm spec must be a JSON object")
    name = str(cfg.get("name", "")).strip()
    if not name:
        raise ValueError("custom arm spec requires a non-empty 'name'")
    cmd = cfg.get("command")
    if not isinstance(cmd, list) or not cmd or not all(isinstance(x, str) for x in cmd):
        raise ValueError("custom arm spec requires 'command' as a non-empty list of strings")

    artifact: Optional[ToolArtifact] = None
    host_path_raw = cfg.get("host_path")
    if isinstance(host_path_raw, str) and host_path_raw.strip():
        hp = Path(host_path_raw).expanduser().resolve()
        if not hp.exists():
            raise FileNotFoundError(f"custom arm host_path not found: {hp}")
        is_file = hp.is_file()
        digest = sha256_file(hp) if is_file else sha256_tree(hp)
        version = probe_binary_version(hp) if is_file else str(cfg.get("version", "custom"))
        artifact = ToolArtifact(
            name=name,
            source=source_label,
            host_path=hp,
            mount_is_file=is_file,
            version=version,
            sha256=digest,
            arch=detect_linux_arch(),
        )
    return ArmSpec(name=name, kind="custom", artifact=artifact, custom_config=cfg)


def split_vs_spec(entry: str) -> List[str]:
    """Split a comma-separated `--vs` spec without splitting inside `{...}` JSON objects."""
    raw = entry.strip()
    if not raw:
        return []
    items: List[str] = []
    buf: List[str] = []
    depth = 0
    in_string = False
    escaped = False
    for ch in raw:
        if in_string:
            buf.append(ch)
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_string = False
            continue
        if ch == '"' and depth > 0:
            in_string = True
            buf.append(ch)
        elif ch == "{":
            depth += 1
            buf.append(ch)
        elif ch == "}":
            depth = max(0, depth - 1)
            buf.append(ch)
        elif ch == "," and depth == 0:
            tok = "".join(buf).strip()
            if tok:
                items.append(tok)
            buf.clear()
        else:
            buf.append(ch)
    tail = "".join(buf).strip()
    if tail:
        items.append(tail)
    return items


def validate_arm_effort(arm: ArmSpec, wire_api: str, effort: Optional[str]) -> Optional[str]:
    """Normalize and validate `--effort` for `arm` + `wire_api`, raising ValueError if unsupported."""
    eff = effort.strip().lower() if isinstance(effort, str) and effort.strip() else None
    if eff is None or eff == "default":
        return None
    if eff not in SUPPORTED_EFFORTS:
        raise ValueError(
            f"unsupported --effort {effort!r}: expected 'default' or one of {sorted(SUPPORTED_EFFORTS)}"
        )
    wire = normalize_wire_api(wire_api)
    if arm.kind == "opencode":
        allowed = _OPENCODE_ANTHROPIC_EFFORTS if wire == "anthropic" else _OPENCODE_OPENAI_EFFORTS
        if eff not in allowed:
            raise ValueError(
                f"opencode on {wire} wire does not support --effort {eff!r}; "
                f"expected one of {sorted(allowed)}"
            )
    return eff


def resolve_arms(
    openmax_spec: Optional[str],
    vs_specs: List[str],
    cache_dir: Path,
    offline: bool = False,
) -> List[ArmSpec]:
    """Resolve Open Max plus any `--vs` rival or custom JSON arms."""
    arms: List[ArmSpec] = []
    om_artifact = resolve_openmax(openmax_spec, cache_dir=cache_dir, offline=offline)
    arms.append(ArmSpec(name="openmax", kind="openmax", artifact=om_artifact))

    seen = {"openmax"}
    for entry in vs_specs:
        for tok in split_vs_spec(entry):
            if tok.startswith("{") or tok.endswith(".json") or Path(tok).is_file():
                arm = load_custom_arm(tok)
            else:
                if "@" in tok:
                    rival_name, ver_override = tok.split("@", 1)
                    rival_name = rival_name.strip().lower()
                    ver_override = ver_override.strip() or None
                else:
                    rival_name, ver_override = tok.lower(), None
                if rival_name not in RIVAL_PINS:
                    raise ValueError(
                        f"unknown --vs arm {tok!r}: expected one of {sorted(RIVAL_PINS)} "
                        f"(optionally with @version) or a custom .json file / inline JSON"
                    )
                art = resolve_rival(
                    rival_name,
                    cache_dir=cache_dir,
                    offline=offline,
                    version_override=ver_override,
                )
                arm = ArmSpec(name=rival_name, kind=rival_name, artifact=art)
            if arm.name in seen:
                raise ValueError(f"duplicate arm name: {arm.name}")
            seen.add(arm.name)
            arms.append(arm)
    return arms


def _render_template(template: str, variables: Dict[str, str]) -> str:
    out = template
    for k, v in variables.items():
        out = out.replace("{" + k + "}", v)
    return out


def build_arm_invocation(
    arm: ArmSpec,
    *,
    trial_id: str,
    trial_token: str,
    model: str,
    wire_api: str,
    effort: Optional[str],
    workdir: str,
) -> ArmInvocation:
    """Build container mounts, config files, env, and command for an arm trial."""
    base_url = trial_base_url(trial_id)
    wire = normalize_wire_api(wire_api)
    eff = validate_arm_effort(arm, wire, effort)

    common_env = {
        "HOME": EVAL_HOME,
        "NO_COLOR": "1",
        "TERM": "dumb",
    }

    if arm.kind == "openmax":
        assert arm.artifact is not None
        providers_json = {
            "providers": {
                "eval": {
                    "base_url": base_url,
                    "wire_api": _openmax_wire_name(wire),
                    "api_key_env": "EVAL_TRIAL_TOKEN",
                    "models": [
                        {
                            "id": model,
                            "context_tokens": 200000,
                        }
                    ],
                }
            }
        }
        settings_json: Dict[str, Any] = {
            "provider": "eval",
            "model": model,
            "context_tokens": 200000,
            "approval_mode": "auto",
        }
        if eff is not None:
            settings_json["reasoning_effort"] = eff

        cmd_parts = [
            "/opt/eval-tools/openmax",
            "--trust-project",
            "--permissions",
            "auto",
            "--provider",
            "eval",
            "-m",
            model,
        ]
        if eff is not None:
            cmd_parts.extend(["--effort", eff])
        cmd_parts.append("-p")
        shell_cmd = f"{' '.join(shlex.quote(p) for p in cmd_parts)} < {shlex.quote(PROMPT_FILE)}"
        env = dict(common_env)
        env["EVAL_TRIAL_TOKEN"] = trial_token
        env["OPENMAX_HUMAN_ATTEST"] = "1"
        files = {
            f"{EVAL_HOME}/.openmax/providers.json": json.dumps(providers_json, indent=2) + "\n",
            f"{EVAL_HOME}/.openmax/settings.json": json.dumps(settings_json, indent=2) + "\n",
        }
        return ArmInvocation(
            base_url=base_url,
            env=env,
            files=files,
            command=["sh", "-c", shell_cmd],
            mounts=[(arm.artifact.host_path, "/opt/eval-tools/openmax", True)],
        )

    if arm.kind == "codex":
        assert arm.artifact is not None
        wire_toml = "responses" if wire == "responses" else "chat"
        lines = [
            f'model = {json.dumps(model)}',
            'model_provider = "eval"',
        ]
        if eff is not None:
            lines.append(f'model_reasoning_effort = {json.dumps(eff)}')
        lines.extend(
            [
                "",
                "[model_providers.eval]",
                'name = "Eval Meter"',
                f'base_url = {json.dumps(base_url)}',
                'env_key = "OPENAI_API_KEY"',
                f'wire_api = {json.dumps(wire_toml)}',
            ]
        )
        cmd_parts = [
            "/opt/eval-tools/codex/bin/codex",
            "exec",
            "--dangerously-bypass-approvals-and-sandbox",
            "--skip-git-repo-check",
            "--model",
            model,
        ]
        if eff is not None:
            cmd_parts.extend(["-c", f"model_reasoning_effort={eff}"])
        cmd_parts.append("-")
        shell_cmd = (
            'PATH="/opt/eval-tools/codex/bin:$PATH" '
            f"{' '.join(shlex.quote(p) for p in cmd_parts)} < {shlex.quote(PROMPT_FILE)}"
        )
        env = dict(common_env)
        env["OPENAI_BASE_URL"] = base_url
        env["OPENAI_API_KEY"] = trial_token
        env["CODEX_HOME"] = f"{EVAL_HOME}/.codex"
        files = {f"{EVAL_HOME}/.codex/config.toml": "\n".join(lines) + "\n"}
        return ArmInvocation(
            base_url=base_url,
            env=env,
            files=files,
            command=["sh", "-c", shell_cmd],
            mounts=[(arm.artifact.host_path, "/opt/eval-tools/codex", True)],
        )

    if arm.kind == "pi":
        assert arm.artifact is not None
        models_cfg = {
            "providers": {
                "eval": {
                    "baseUrl": base_url,
                    "api": _pi_wire_name(wire),
                    "apiKey": "EVAL_TRIAL_TOKEN",
                    "models": [{"id": model}],
                }
            }
        }
        cmd_parts = [
            "/opt/eval-tools/pi/bin/pi",
            "-p",
            "--no-session",
            "--provider",
            "eval",
            "--model",
            model,
        ]
        if eff is not None:
            cmd_parts.extend(["--thinking", eff])
        shell_cmd = (
            'PATH="/opt/eval-tools/pi/bin:$PATH" '
            f"{' '.join(shlex.quote(p) for p in cmd_parts)} < {shlex.quote(PROMPT_FILE)}"
        )
        env = dict(common_env)
        env["EVAL_TRIAL_TOKEN"] = trial_token
        env["OPENAI_BASE_URL"] = base_url
        env["OPENAI_API_KEY"] = trial_token
        env["ANTHROPIC_BASE_URL"] = base_url
        env["ANTHROPIC_API_KEY"] = trial_token
        files = {f"{EVAL_HOME}/.pi/agent/models.json": json.dumps(models_cfg, indent=2) + "\n"}
        return ArmInvocation(
            base_url=base_url,
            env=env,
            files=files,
            command=["sh", "-c", shell_cmd],
            mounts=[(arm.artifact.host_path, "/opt/eval-tools/pi", True)],
        )

    if arm.kind == "opencode":
        assert arm.artifact is not None
        if wire == "anthropic":
            npm_pkg = "@ai-sdk/anthropic"
        elif wire == "responses":
            npm_pkg = "@ai-sdk/openai"
        else:
            npm_pkg = "@ai-sdk/openai-compatible"
        model_cfg: Dict[str, Any] = {"name": model}
        if eff is not None:
            if wire == "anthropic":
                model_cfg["options"] = {"effort": eff}
                model_cfg["variants"] = {eff: {"effort": eff}}
            else:
                model_cfg["options"] = {"reasoningEffort": eff}
                model_cfg["variants"] = {eff: {"reasoningEffort": eff}}
        oc_cfg = {
            "$schema": "https://opencode.ai/config.json",
            "provider": {
                "eval": {
                    "npm": npm_pkg,
                    "options": {
                        "baseURL": base_url,
                        "apiKey": "{env:EVAL_TRIAL_TOKEN}",
                    },
                    "models": {
                        model: model_cfg,
                    },
                }
            },
            "model": f"eval/{model}",
        }
        cmd_parts = [
            "/opt/eval-tools/opencode/bin/opencode",
            "run",
            "--model",
            f"eval/{model}",
        ]
        if eff is not None:
            cmd_parts.extend(["--variant", eff])
        shell_cmd = (
            'PATH="/opt/eval-tools/opencode/bin:$PATH" '
            f"{' '.join(shlex.quote(p) for p in cmd_parts)} "
            f'"$(cat {shlex.quote(PROMPT_FILE)})"'
        )
        env = dict(common_env)
        env["EVAL_TRIAL_TOKEN"] = trial_token
        env["OPENAI_BASE_URL"] = base_url
        env["OPENAI_API_KEY"] = trial_token
        env["ANTHROPIC_BASE_URL"] = base_url
        env["ANTHROPIC_API_KEY"] = trial_token
        env["XDG_CONFIG_HOME"] = f"{EVAL_HOME}/.config"
        files = {f"{EVAL_HOME}/.config/opencode/opencode.json": json.dumps(oc_cfg, indent=2) + "\n"}
        return ArmInvocation(
            base_url=base_url,
            env=env,
            files=files,
            command=["sh", "-c", shell_cmd],
            mounts=[(arm.artifact.host_path, "/opt/eval-tools/opencode", True)],
        )

    if arm.kind == "claude":
        assert arm.artifact is not None
        cmd_parts = [
            "/opt/eval-tools/claude/bin/claude",
            "-p",
            "--dangerously-skip-permissions",
            "--model",
            model,
        ]
        if eff is not None:
            cmd_parts.extend(["--effort", eff])
        shell_cmd = (
            'PATH="/opt/eval-tools/claude/bin:$PATH" '
            f"{' '.join(shlex.quote(p) for p in cmd_parts)} < {shlex.quote(PROMPT_FILE)}"
        )
        env = dict(common_env)
        env["ANTHROPIC_BASE_URL"] = base_url
        env["ANTHROPIC_API_KEY"] = trial_token
        env["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"] = "1"
        env["DISABLE_AUTOUPDATER"] = "1"
        return ArmInvocation(
            base_url=base_url,
            env=env,
            files={},
            command=["sh", "-c", shell_cmd],
            mounts=[(arm.artifact.host_path, "/opt/eval-tools/claude", True)],
        )

    if arm.kind == "custom":
        assert arm.custom_config is not None
        cfg = arm.custom_config
        variables = {
            "base_url": base_url,
            "api_key": trial_token,
            "model": model,
            "effort": eff or "",
            "prompt_file": PROMPT_FILE,
            "workdir": workdir,
            "trial_id": trial_id,
            "wire_api": wire,
        }
        env = dict(common_env)
        env["OPENAI_BASE_URL"] = base_url
        env["OPENAI_API_KEY"] = trial_token
        env["ANTHROPIC_BASE_URL"] = base_url
        env["ANTHROPIC_API_KEY"] = trial_token
        for k, v in (cfg.get("env") or {}).items():
            env[str(k)] = _render_template(str(v), variables)
        files: Dict[str, str] = {}
        for k, v in (cfg.get("files") or {}).items():
            files[_render_template(str(k), variables)] = _render_template(str(v), variables)
        cmd = [_render_template(part, variables) for part in cfg["command"]]
        mounts: List[Tuple[Path, str, bool]] = []
        if arm.artifact is not None:
            mount_path = str(cfg.get("mount_path") or f"/opt/eval-tools/{arm.name}")
            mounts.append((arm.artifact.host_path, mount_path, True))
        return ArmInvocation(
            base_url=base_url,
            env=env,
            files=files,
            command=cmd,
            mounts=mounts,
        )

    raise ValueError(f"unsupported arm kind: {arm.kind!r}")
