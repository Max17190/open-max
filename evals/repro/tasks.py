"""Task auto-detection (Harbor/TB-2.1/DeepSWE + minimal custom) and anti-leak isolation."""

from __future__ import annotations

from dataclasses import dataclass
import fnmatch
import hashlib
import os
from pathlib import Path
import re
import shutil
from typing import Any, Dict, List, Optional, Tuple

try:
    import tomllib as _tomllib
except ModuleNotFoundError:  # Python 3.9 / 3.10 stdlib fallback
    _tomllib = None

FORBIDDEN_AGENT_NAMES = frozenset(
    {
        "tests",
        "solution",
        "solutions",
        "verify.sh",
        "test.sh",
        "expected",
        "gold",
        "answers",
    }
)

_MINIMAL_NON_BUILD_NAMES = FORBIDDEN_AGENT_NAMES | frozenset(
    {
        "prompt.txt",
        "instruction.md",
        "task.toml",
        "image.txt",
    }
)

_DOCKER_COPY_RE = re.compile(r"^\s*(?:COPY|ADD)\s+(.+)$", re.IGNORECASE)


class TaskLeakError(RuntimeError):
    """Raised when forbidden test/solution files could enter an agent container."""


@dataclass(frozen=True)
class TaskSpec:
    task_id: str
    fmt: str  # "harbor" or "minimal"
    root_dir: Path
    prompt: str
    dockerfile: Optional[Path]
    docker_image: Optional[str]
    workdir: str
    workspace_dir: Optional[Path]
    tests_dir: Optional[Path]
    verify_script: Path
    timeout_secs: Optional[int]
    verifier_timeout_secs: int
    cpus: Optional[float]
    memory_mb: Optional[int]
    content_sha256: str

    def to_manifest_dict(self) -> Dict[str, Any]:
        return {
            "task_id": self.task_id,
            "format": self.fmt,
            "root_dir": str(self.root_dir),
            "dockerfile": str(self.dockerfile) if self.dockerfile else None,
            "docker_image": self.docker_image,
            "workdir": self.workdir,
            "timeout_secs": self.timeout_secs,
            "verifier_timeout_secs": self.verifier_timeout_secs,
            "content_sha256": self.content_sha256,
        }


def _strip_toml_comment(line: str) -> str:
    in_single = False
    in_double = False
    escaped = False
    for idx, ch in enumerate(line):
        if escaped:
            escaped = False
            continue
        if ch == "\\" and in_double:
            escaped = True
            continue
        if ch == "'" and not in_double:
            in_single = not in_single
        elif ch == '"' and not in_single:
            in_double = not in_double
        elif ch == "#" and not in_single and not in_double:
            return line[:idx]
    return line


def _parse_toml_value(raw: str) -> Any:
    val = raw.strip()
    if not val:
        return ""
    if (val.startswith('"') and val.endswith('"')) or (val.startswith("'") and val.endswith("'")):
        inner = val[1:-1]
        if val.startswith('"'):
            return bytes(inner, "utf-8").decode("unicode_escape")
        return inner
    if val == "true":
        return True
    if val == "false":
        return False
    if val.startswith("[") and val.endswith("]"):
        inner = val[1:-1].strip()
        if not inner:
            return []
        return [_parse_toml_value(part) for part in inner.split(",") if part.strip()]
    try:
        return int(val.replace("_", ""))
    except ValueError:
        pass
    try:
        return float(val.replace("_", ""))
    except ValueError:
        return val


def parse_toml(text: str) -> Dict[str, Any]:
    """Parse TOML using stdlib `tomllib` (3.11+) or compact 3.9/3.10 fallback."""
    if _tomllib is not None:
        return _tomllib.loads(text)
    root: Dict[str, Any] = {}
    current = root
    for raw_line in text.splitlines():
        line = _strip_toml_comment(raw_line).strip()
        if not line:
            continue
        if line.startswith("[") and line.endswith("]"):
            sec_path = [part.strip().strip('"').strip("'") for part in line[1:-1].split(".")]
            cursor = root
            for part in sec_path:
                nxt = cursor.get(part)
                if not isinstance(nxt, dict):
                    nxt = {}
                    cursor[part] = nxt
                cursor = nxt
            current = cursor
            continue
        if "=" in line:
            key, val_raw = line.split("=", 1)
            key = key.strip().strip('"').strip("'")
            current[key] = _parse_toml_value(val_raw)
    return root


def _parse_memory_mb(val: Any) -> Optional[int]:
    if val is None:
        return None
    if isinstance(val, (int, float)):
        return max(64, int(val))
    s = str(val).strip().upper()
    m = re.match(r"^(\d+(?:\.\d+)?)\s*([KMG]?)I?B?$", s)
    if not m:
        return None
    num = float(m.group(1))
    unit = m.group(2)
    if unit == "G":
        return int(num * 1024)
    if unit == "K":
        return max(64, int(num / 1024))
    return int(num)


def _compute_task_hash(parts: List[Tuple[str, bytes]]) -> str:
    h = hashlib.sha256()
    for label, data in sorted(parts, key=lambda p: p[0]):
        h.update(label.encode("utf-8"))
        h.update(b"\x00")
        h.update(data)
        h.update(b"\x00")
    return h.hexdigest()


def _collect_context_hash_parts(
    root: Path,
    *,
    top_exclude: frozenset,
    prefix: str,
) -> List[Tuple[str, bytes]]:
    """Hash all files, symlinks, modes, and directories in a staged build context."""
    parts: List[Tuple[str, bytes]] = []
    base = root.resolve()

    def _walk(cur: Path, exclude: frozenset) -> None:
        for entry in sorted(cur.iterdir(), key=lambda p: p.name):
            if entry.name in exclude:
                continue
            rel = entry.relative_to(base).as_posix()
            label = f"{prefix}/{rel}"
            if entry.is_symlink():
                target = os.readlink(entry).encode("utf-8", errors="surrogateescape")
                parts.append((f"L:{label}", target))
            elif entry.is_dir():
                parts.append((f"D:{label}", b""))
                _walk(entry, FORBIDDEN_AGENT_NAMES)
            elif entry.is_file():
                mode_bits = entry.stat().st_mode & 0o777
                parts.append((f"F:{label}", f"{mode_bits:o}\0".encode("ascii") + entry.read_bytes()))

    if base.is_dir():
        _walk(base, top_exclude)
    return parts


def _detect_workdir_from_dockerfile(dockerfile: Optional[Path], default: str = "/workspace") -> str:
    if dockerfile is None or not dockerfile.is_file():
        return default
    workdir = default
    for line in dockerfile.read_text(encoding="utf-8", errors="replace").splitlines():
        m = re.match(r"^\s*WORKDIR\s+(\S+)", line, re.IGNORECASE)
        if m:
            workdir = m.group(1).strip().strip('"').strip("'")
    return workdir


def validate_dockerfile_no_forbidden_refs(dockerfile: Path) -> None:
    """Fail closed if a Dockerfile attempts to COPY/ADD tests, solution, or verify.sh."""
    text = dockerfile.read_text(encoding="utf-8", errors="replace")
    for lineno, line in enumerate(text.splitlines(), start=1):
        stripped = line.split("#", 1)[0].strip()
        m = _DOCKER_COPY_RE.match(stripped)
        if not m:
            continue
        tokens = [tok for tok in m.group(1).split() if not tok.startswith("--")]
        # All tokens except the final destination are sources.
        sources = tokens[:-1] if len(tokens) >= 2 else tokens
        for src in sources:
            clean = src.strip("\"'").lstrip("./")
            first = clean.split("/", 1)[0]
            if first in FORBIDDEN_AGENT_NAMES or clean in FORBIDDEN_AGENT_NAMES:
                raise TaskLeakError(
                    f"{dockerfile}:{lineno} references forbidden path {src!r}"
                )


def load_task(task_dir: Path) -> TaskSpec:
    """Auto-detect and load a Harbor/TB-2.1/DeepSWE task or minimal custom task."""
    root = task_dir.resolve()
    if not root.is_dir():
        raise FileNotFoundError(f"task directory does not exist: {root}")
    task_id = root.name

    # Format 1: Harbor / TB-2.1 / DeepSWE (`task.toml` + `instruction.md` + `tests/test.sh`)
    task_toml_path = root / "task.toml"
    instruction_path = root / "instruction.md"
    harbor_test_sh = root / "tests" / "test.sh"
    if task_toml_path.is_file() and instruction_path.is_file():
        if not harbor_test_sh.is_file():
            raise ValueError(f"Harbor task '{task_id}' is missing tests/test.sh")
        cfg = parse_toml(task_toml_path.read_text(encoding="utf-8"))
        env_cfg = cfg.get("environment") if isinstance(cfg.get("environment"), dict) else {}
        agent_cfg = cfg.get("agent") if isinstance(cfg.get("agent"), dict) else {}
        ver_cfg = cfg.get("verifier") if isinstance(cfg.get("verifier"), dict) else {}

        env_dockerfile = root / "environment" / "Dockerfile"
        dockerfile = env_dockerfile if env_dockerfile.is_file() else None
        docker_image = env_cfg.get("docker_image") or cfg.get("docker_image")
        if isinstance(docker_image, str):
            docker_image = docker_image.strip() or None
        else:
            docker_image = None
        if dockerfile is None and docker_image is None:
            raise ValueError(
                f"Harbor task '{task_id}' needs environment/Dockerfile or docker_image in task.toml"
            )
        if dockerfile is not None:
            validate_dockerfile_no_forbidden_refs(dockerfile)

        workdir = str(
            env_cfg.get("workdir")
            or _detect_workdir_from_dockerfile(dockerfile, default="/app")
        )
        timeout_raw = agent_cfg.get("timeout_sec") or cfg.get("timeout_sec")
        timeout_secs = int(float(timeout_raw)) if timeout_raw is not None else None
        ver_timeout_raw = ver_cfg.get("timeout_sec")
        verifier_timeout = int(float(ver_timeout_raw)) if ver_timeout_raw is not None else 180
        cpus_raw = env_cfg.get("cpus")
        cpus = float(cpus_raw) if cpus_raw is not None else None
        memory_mb = _parse_memory_mb(env_cfg.get("memory_mb") or env_cfg.get("memory"))

        prompt = instruction_path.read_text(encoding="utf-8")
        hash_parts = [
            ("task.toml", task_toml_path.read_bytes()),
            ("instruction.md", instruction_path.read_bytes()),
            ("tests/test.sh", harbor_test_sh.read_bytes()),
        ]
        env_dir = root / "environment"
        if env_dir.is_dir():
            hash_parts.extend(
                _collect_context_hash_parts(
                    env_dir,
                    top_exclude=FORBIDDEN_AGENT_NAMES,
                    prefix="environment",
                )
            )
        elif dockerfile is not None:
            hash_parts.append(("environment/Dockerfile", dockerfile.read_bytes()))
        return TaskSpec(
            task_id=task_id,
            fmt="harbor",
            root_dir=root,
            prompt=prompt,
            dockerfile=dockerfile,
            docker_image=docker_image,
            workdir=workdir,
            workspace_dir=None,
            tests_dir=root / "tests",
            verify_script=harbor_test_sh,
            timeout_secs=timeout_secs,
            verifier_timeout_secs=verifier_timeout,
            cpus=cpus,
            memory_mb=memory_mb,
            content_sha256=_compute_task_hash(hash_parts),
        )

    # Format 2: Minimal custom (`prompt.txt` + (`Dockerfile` | `image.txt`) + optional `workspace/` + `verify.sh`)
    prompt_path = root / "prompt.txt"
    verify_path = root / "verify.sh"
    min_dockerfile = root / "Dockerfile"
    image_txt = root / "image.txt"
    if prompt_path.is_file() and verify_path.is_file():
        dockerfile = min_dockerfile if min_dockerfile.is_file() else None
        docker_image: Optional[str] = None
        if image_txt.is_file():
            docker_image = image_txt.read_text(encoding="utf-8").strip() or None
        if dockerfile is None and docker_image is None:
            raise ValueError(
                f"Minimal task '{task_id}' needs Dockerfile or image.txt"
            )
        if dockerfile is not None:
            validate_dockerfile_no_forbidden_refs(dockerfile)

        workdir = _detect_workdir_from_dockerfile(dockerfile, default="/workspace")
        ws_dir = root / "workspace"
        workspace_dir = ws_dir if ws_dir.is_dir() else None
        if dockerfile is None and workspace_dir is not None:
            validate_workspace_no_forbidden_paths(workspace_dir)
        prompt = prompt_path.read_text(encoding="utf-8")
        hash_parts = [
            ("prompt.txt", prompt_path.read_bytes()),
            ("verify.sh", verify_path.read_bytes()),
        ]
        if dockerfile is not None:
            hash_parts.extend(
                _collect_context_hash_parts(
                    root,
                    top_exclude=_MINIMAL_NON_BUILD_NAMES,
                    prefix="context",
                )
            )
        elif docker_image is not None:
            hash_parts.append(("image.txt", docker_image.encode("utf-8")))
            if workspace_dir is not None:
                hash_parts.extend(
                    _collect_context_hash_parts(
                        workspace_dir,
                        top_exclude=FORBIDDEN_AGENT_NAMES,
                        prefix="workspace",
                    )
                )
        return TaskSpec(
            task_id=task_id,
            fmt="minimal",
            root_dir=root,
            prompt=prompt,
            dockerfile=dockerfile,
            docker_image=docker_image,
            workdir=workdir,
            workspace_dir=workspace_dir,
            tests_dir=None,
            verify_script=verify_path,
            timeout_secs=None,
            verifier_timeout_secs=180,
            cpus=None,
            memory_mb=None,
            content_sha256=_compute_task_hash(hash_parts),
        )

    raise ValueError(
        f"unrecognized task layout in {root}: expected Harbor (task.toml + instruction.md + tests/test.sh) "
        f"or minimal (prompt.txt + Dockerfile/image.txt + verify.sh)"
    )


def _is_task_dir(path: Path) -> bool:
    if not path.is_dir():
        return False
    is_harbor = (path / "task.toml").is_file() and (path / "instruction.md").is_file()
    is_minimal = (path / "prompt.txt").is_file() and (path / "verify.sh").is_file()
    return is_harbor or is_minimal


def discover_tasks(
    tasks_arg: str,
    repo_root: Path,
    task_filter: Optional[str] = None,
    limit: Optional[int] = None,
) -> List[TaskSpec]:
    """Resolve `--tasks` (literal `smoke`, single task dir, or suite dir) with optional filter & limit."""
    if tasks_arg.strip() == "smoke":
        base = (repo_root / "evals" / "smoke-tasks").resolve()
    else:
        base = Path(tasks_arg).expanduser().resolve()

    if not base.exists():
        raise FileNotFoundError(f"tasks path not found: {base}")

    candidates: List[Path] = []
    if _is_task_dir(base):
        candidates.append(base)
    else:
        for child in sorted(base.iterdir(), key=lambda p: p.name):
            if child.name.startswith("."):
                continue
            if _is_task_dir(child):
                candidates.append(child)

    if not candidates:
        raise ValueError(f"no valid tasks found under {base}")

    tasks = [load_task(c) for c in candidates]
    if task_filter:
        pat = task_filter.strip()
        try:
            rx = re.compile(pat)
        except re.error:
            rx = None
        filtered: List[TaskSpec] = []
        for t in tasks:
            if fnmatch.fnmatch(t.task_id, pat) or (rx is not None and rx.search(t.task_id)):
                filtered.append(t)
        tasks = filtered

    if limit is not None:
        if limit < 1:
            raise ValueError("--limit must be >= 1")
        tasks = tasks[:limit]

    if not tasks:
        raise ValueError(f"no tasks matched filter {task_filter!r} under {base}")
    return tasks


def assert_no_forbidden_files(directory: Path) -> None:
    """Assert recursively that no `tests/`, `solution/`, `verify.sh`, or `test.sh` exists in `directory`."""
    root = directory.resolve()
    for dirpath, dirnames, filenames in os.walk(root):
        for name in list(dirnames) + list(filenames):
            if name in FORBIDDEN_AGENT_NAMES:
                raise TaskLeakError(f"forbidden path detected in agent context: {Path(dirpath) / name}")


def validate_workspace_no_forbidden_paths(workspace_dir: Path) -> None:
    """Fail closed if `workspace_dir` contains forbidden paths or escaping symlinks."""
    root = workspace_dir.resolve()
    if not root.is_dir():
        raise FileNotFoundError(f"workspace directory does not exist: {root}")
    for dirpath, dirnames, filenames in os.walk(root):
        cur = Path(dirpath)
        for name in list(dirnames) + list(filenames):
            entry = cur / name
            if name in FORBIDDEN_AGENT_NAMES:
                raise TaskLeakError(f"forbidden path detected in workspace: {entry}")
            if entry.is_symlink():
                target = entry.resolve(strict=False)
                try:
                    rel_target = target.relative_to(root)
                except ValueError as exc:
                    raise TaskLeakError(
                        f"symlink {entry} escapes workspace to {target}"
                    ) from exc
                for part in rel_target.parts:
                    if part in FORBIDDEN_AGENT_NAMES:
                        raise TaskLeakError(
                            f"symlink {entry} points into forbidden path {target}"
                        )


def _copy_safe_tree(src: Path, dst: Path, allowed_root: Path, exclude_names: frozenset) -> None:
    """Copy a directory tree while refusing forbidden names and escaping symlinks."""
    dst.mkdir(parents=True, exist_ok=True)
    allowed_resolved = allowed_root.resolve()
    for entry in sorted(src.iterdir(), key=lambda p: p.name):
        if entry.name in exclude_names:
            continue
        if entry.is_symlink():
            target = entry.resolve(strict=False)
            try:
                target.relative_to(allowed_resolved)
            except ValueError as exc:
                raise TaskLeakError(
                    f"symlink {entry} escapes allowed agent context to {target}"
                ) from exc
            for part in target.relative_to(allowed_resolved).parts:
                if part in FORBIDDEN_AGENT_NAMES:
                    raise TaskLeakError(f"symlink {entry} points into forbidden path {target}")
        target_dst = dst / entry.name
        if entry.is_dir():
            _copy_safe_tree(entry, target_dst, allowed_root, FORBIDDEN_AGENT_NAMES)
        else:
            shutil.copy2(entry, target_dst)


def validate_and_stage_workspace(workspace_dir: Path, dest_dir: Path) -> Path:
    """Validate and stage a minimal `image.txt` workspace guaranteed free of forbidden files/symlinks."""
    src = workspace_dir.resolve()
    validate_workspace_no_forbidden_paths(src)
    dst = dest_dir.resolve()
    if dst.exists():
        shutil.rmtree(dst)
    _copy_safe_tree(src, dst, allowed_root=src, exclude_names=frozenset())
    assert_no_forbidden_files(dst)
    return dst


def stage_agent_build_context(task: TaskSpec, dest_dir: Path) -> Path:
    """Create a clean Docker build context guaranteed free of `tests/`, `solution/`, and `verify.sh`."""
    if task.dockerfile is None:
        raise ValueError(f"task '{task.task_id}' has no Dockerfile to stage")
    validate_dockerfile_no_forbidden_refs(task.dockerfile)

    ctx = dest_dir.resolve()
    if ctx.exists():
        shutil.rmtree(ctx)
    ctx.mkdir(parents=True, exist_ok=True)

    if task.fmt == "harbor":
        env_dir = task.root_dir / "environment"
        _copy_safe_tree(env_dir, ctx, allowed_root=env_dir, exclude_names=FORBIDDEN_AGENT_NAMES)
    else:
        _copy_safe_tree(
            task.root_dir,
            ctx,
            allowed_root=task.root_dir,
            exclude_names=_MINIMAL_NON_BUILD_NAMES,
        )

    assert_no_forbidden_files(ctx)
    return ctx
