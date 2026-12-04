"""Docker lifecycle runner with alpine/socat loopback relay, wall timeouts, token revocation, and guaranteed cleanup."""

from __future__ import annotations

import atexit
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass
import hashlib
import io
import json
from pathlib import Path
import posixpath
import re
import secrets
import shlex
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from typing import Any, Callable, Dict, FrozenSet, List, Optional, Set, Tuple

from evals.repro.adapters import (
    EVAL_HOME,
    PROMPT_FILE,
    RELAY_PORT,
    ArmInvocation,
    ArmSpec,
    build_arm_invocation,
)
from evals.repro.meter import MeterProxy
from evals.repro.tasks import (
    TaskSpec,
    stage_agent_build_context,
    validate_and_stage_workspace,
)

SOCAT_IMAGE = "alpine/socat"

_PROTECTED_BIN_DIRS = (
    "/bin",
    "/sbin",
    "/usr/bin",
    "/usr/sbin",
    "/usr/local/bin",
    "/usr/local/sbin",
)
_CORE_BOOTSTRAP_BIN_NAMES = frozenset(
    {
        "sh",
        "dash",
        "bash",
        "busybox",
        "sleep",
        "chmod",
        "rm",
        "mkdir",
        "cat",
    }
)
_PROTECTED_VERIFIER_BINARIES = frozenset(
    {f"{d}/{name}" for d in _PROTECTED_BIN_DIRS for name in _CORE_BOOTSTRAP_BIN_NAMES}
    | {"/etc/ld.so.preload", "/etc/ld.so.conf"}
)
_PROTECTED_LIB_PREFIXES = ("/lib/", "/lib64/", "/usr/lib/", "/usr/lib64/", "/usr/local/lib/")
_SKIPPED_VOLUME_DESTS = ("/tests", "/logs/verifier", "/opt/eval-tools")
_MAX_PTH_BYTES = 65536
_MAX_PTH_TAR_BYTES = _MAX_PTH_BYTES + 16384
_PTH_IMPORT_RE = re.compile(r"^import(\s|$)")
_CUSTOMIZE_NAMES = frozenset(
    {
        "sitecustomize.py",
        "usercustomize.py",
        "sitecustomize.pyc",
        "usercustomize.pyc",
        "sitecustomize.pyo",
        "usercustomize.pyo",
        "sitecustomize",
        "usercustomize",
    }
)


def _in_python_lib_dir(norm_path: str) -> bool:
    return (
        any(norm_path.startswith(pfx) for pfx in _PROTECTED_LIB_PREFIXES)
        or "/site-packages/" in norm_path
        or "/dist-packages/" in norm_path
    )


def _is_python_startup_pth(norm_path: str) -> bool:
    """Return True for `.pth` files in Python site/lib locations (not project `.pth` checkpoints)."""
    return norm_path.endswith(".pth") and _in_python_lib_dir(norm_path)


def _is_safe_pth_content(raw: bytes) -> bool:
    """Allow plain path-only `.pth` files (e.g. editable installs) and reject executable `import` lines."""
    if len(raw) > _MAX_PTH_BYTES or b"\x00" in raw:
        return False
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        return False
    for line in text.splitlines():
        stripped = line.lstrip("\ufeff \t")
        if not stripped or stripped.startswith("#"):
            continue
        if _PTH_IMPORT_RE.match(stripped):
            return False
    return True


def _inspect_container_pth_safe(container: str, norm_path: str) -> bool:
    """Stream an added `.pth` file from stopped `container` with a strict memory cap and verify it is path-only."""
    try:
        proc = subprocess.Popen(
            ["docker", "cp", f"{container}:{norm_path}", "-"],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
    except OSError:
        return False
    buf = bytearray()
    exceeded = False
    try:
        assert proc.stdout is not None
        while True:
            chunk = proc.stdout.read(min(8192, _MAX_PTH_TAR_BYTES + 1 - len(buf)))
            if not chunk:
                break
            buf.extend(chunk)
            if len(buf) > _MAX_PTH_TAR_BYTES:
                exceeded = True
                break
    finally:
        if proc.stdout is not None:
            proc.stdout.close()
        if exceeded:
            proc.kill()
        try:
            rc = proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
            return False
    if exceeded or rc != 0 or not buf:
        return False
    try:
        with tarfile.open(fileobj=io.BytesIO(bytes(buf)), mode="r:*") as tf:
            members = tf.getmembers()
            if len(members) != 1 or not members[0].isfile() or members[0].size > _MAX_PTH_BYTES:
                return False
            fh = tf.extractfile(members[0])
            if fh is None:
                return False
            return _is_safe_pth_content(fh.read(_MAX_PTH_BYTES + 1))
    except (tarfile.TarError, OSError):
        return False

_BASE_IMAGE_BIN_LOCK = threading.Lock()
_BASE_IMAGE_BIN_CACHE: Dict[str, FrozenSet[str]] = {}


def _list_base_image_bin_names(image: str) -> FrozenSet[str]:
    """Return executable basenames present in `_PROTECTED_BIN_DIRS` of immutable `image`."""
    with _BASE_IMAGE_BIN_LOCK:
        cached = _BASE_IMAGE_BIN_CACHE.get(image)
        if cached is not None:
            return cached
    script = (
        "for d in /bin /sbin /usr/bin /usr/sbin /usr/local/bin /usr/local/sbin; do "
        "[ -d \"$d\" ] && ls -1A \"$d\" 2>/dev/null || true; "
        "done"
    )
    proc = subprocess.run(
        ["docker", "run", "--rm", "--network", "none", "--entrypoint", "", image, "sh", "-c", script],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"failed to inspect base image executables for {image}: "
            f"{(proc.stderr or proc.stdout).strip()}"
        )
    names = frozenset(line.strip() for line in proc.stdout.splitlines() if line.strip())
    with _BASE_IMAGE_BIN_LOCK:
        _BASE_IMAGE_BIN_CACHE[image] = names
    return names


def _is_tampered_system_path(
    change: str,
    norm_path: str,
    *,
    base_bin_names: FrozenSet[str] = frozenset(),
    parent_dirs: FrozenSet[str] = frozenset(),
) -> bool:
    """Return True if a container diff entry threatens base-image verifier/interpreter integrity.

    Derived dynamically from the immutable base image rather than a static tool denylist:
    - Legitimate installs (`pip install pytest`, `pip install -e .` `.pth`, `apt-get install`)
      add (`A`) new non-shadowing tools/packages and update parent directory mtimes (`C` on a dir).
    - Fails closed on modifying (`C`) or deleting (`D`) any pre-existing file in system bin/lib
      dirs (e.g. replacing `/usr/local/bin/python3` or base stdlib modules, excluding `.pyc`/`.pyo`
      and parent directories), adding (`A`) a `$PATH`-shadowing executable whose basename already
      exists in the base image's bin dirs (or core bootstrap tools), or touching dynamic-linker
      preload/config (`/etc/ld.so.preload`, `/etc/ld.so.conf*`) or `sitecustomize.py`/`usercustomize.py`.
    """
    if norm_path in _PROTECTED_BIN_DIRS:
        return change == "D"
    if norm_path in ("/etc/ld.so.preload", "/etc/ld.so.conf") or norm_path.startswith("/etc/ld.so.conf.d/"):
        return True
    parent, name = posixpath.split(norm_path)
    if parent in _PROTECTED_BIN_DIRS and name:
        if change in ("C", "D"):
            return not (change == "C" and norm_path in parent_dirs)
        if change == "A":
            return name in _CORE_BOOTSTRAP_BIN_NAMES or name in base_bin_names
        return False
    if (
        name in _CUSTOMIZE_NAMES
        or "/sitecustomize/" in norm_path
        or "/usercustomize/" in norm_path
    ):
        return True
    if any(norm_path.startswith(pfx) for pfx in _PROTECTED_LIB_PREFIXES):
        if change in ("C", "D"):
            if norm_path in parent_dirs:
                return False
            if name.endswith((".pyc", ".pyo")) or "/__pycache__/" in norm_path or name == "__pycache__":
                return False
            return True
    return False


@dataclass
class TrialResult:
    trial_id: str
    task_id: str
    arm: str
    passed: bool
    reward: float
    wall_secs: float
    agent_exit_code: Optional[int]
    verify_exit_code: Optional[int]
    timed_out: bool
    infra_error: Optional[str]
    token_revoked_at: Optional[float]
    tests_copied_at: Optional[float]
    tests_injected_after_revoke: bool
    pre_agent_leak_check_passed: bool
    meter_summary: Dict[str, Any]

    def to_dict(self) -> Dict[str, Any]:
        return {
            "trial_id": self.trial_id,
            "task_id": self.task_id,
            "arm": self.arm,
            "passed": self.passed,
            "reward": self.reward,
            "wall_secs": round(self.wall_secs, 3),
            "agent_exit_code": self.agent_exit_code,
            "verify_exit_code": self.verify_exit_code,
            "timed_out": self.timed_out,
            "infra_error": self.infra_error,
            "token_revoked_at": self.token_revoked_at,
            "tests_copied_at": self.tests_copied_at,
            "tests_injected_after_revoke": self.tests_injected_after_revoke,
            "pre_agent_leak_check_passed": self.pre_agent_leak_check_passed,
            "meter_summary": self.meter_summary,
        }


class _CleanupRegistry:
    """Tracks live Docker containers, temporary snapshot images, networks, and temp dirs."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._containers: Set[str] = set()
        self._images: Set[str] = set()
        self._networks: Set[str] = set()
        self._temp_dirs: Set[Path] = set()
        self.stop_event = threading.Event()

    def add_container(self, name: str) -> None:
        with self._lock:
            self._containers.add(name)

    def has_container(self, name: str) -> bool:
        with self._lock:
            return name in self._containers

    def remove_container(self, name: str) -> None:
        _docker_rm_f(name)
        with self._lock:
            self._containers.discard(name)

    def add_image(self, image: str) -> None:
        with self._lock:
            self._images.add(image)

    def has_image(self, image: str) -> bool:
        with self._lock:
            return image in self._images

    def remove_image(self, image: str) -> None:
        _docker_rmi_f(image)
        with self._lock:
            self._images.discard(image)

    def add_network(self, name: str) -> None:
        with self._lock:
            self._networks.add(name)

    def has_network(self, name: str) -> bool:
        with self._lock:
            return name in self._networks

    def remove_network(self, name: str) -> None:
        _docker_network_rm(name)
        with self._lock:
            self._networks.discard(name)

    def add_temp_dir(self, path: Path) -> None:
        with self._lock:
            self._temp_dirs.add(path)

    def remove_temp_dir(self, path: Path) -> None:
        shutil.rmtree(path, ignore_errors=True)
        with self._lock:
            self._temp_dirs.discard(path)

    def cleanup_all(self) -> None:
        self.stop_event.set()
        with self._lock:
            containers = list(self._containers)
            images = list(self._images)
            networks = list(self._networks)
            temp_dirs = list(self._temp_dirs)
        for c in containers:
            _docker_rm_f(c)
        for img in images:
            _docker_rmi_f(img)
        for n in networks:
            _docker_network_rm(n)
        for d in temp_dirs:
            shutil.rmtree(d, ignore_errors=True)
        with self._lock:
            self._containers.clear()
            self._images.clear()
            self._networks.clear()
            self._temp_dirs.clear()


def _docker_rm_f(name: str) -> None:
    subprocess.run(
        ["docker", "rm", "-fv", name],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )


def _docker_rmi_f(image: str) -> None:
    subprocess.run(
        ["docker", "rmi", "-f", image],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )


def _docker_network_rm(name: str) -> None:
    subprocess.run(
        ["docker", "network", "rm", name],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )


def _slug(text: str, max_len: int = 36) -> str:
    cleaned = re.sub(r"[^a-zA-Z0-9_.-]+", "-", text).strip("-").lower()
    return (cleaned or "x")[:max_len]


def make_trial_id(arm_name: str, task_id: str) -> str:
    """Build a deterministic, collision-free trial_id with an 8-char SHA-256 task suffix."""
    arm_slug = _slug(arm_name, 20)
    if arm_slug != arm_name.lower():
        arm_hash = hashlib.sha256(arm_name.encode("utf-8")).hexdigest()[:6]
        arm_part = f"{_slug(arm_name, 13)}-{arm_hash}"
    else:
        arm_part = arm_slug
    task_hash = hashlib.sha256(task_id.encode("utf-8")).hexdigest()[:8]
    return f"{arm_part}__{_slug(task_id, 32)}-{task_hash}"


def _scrub_text(text: str, secrets_to_mask: List[str]) -> str:
    out = text
    for sec in secrets_to_mask:
        if sec and len(sec) >= 8 and sec in out:
            out = out.replace(sec, "[REDACTED]")
    return out


def _make_tar_bytes(files: Dict[str, bytes]) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as tf:
        for abs_path, content in files.items():
            arcname = abs_path.lstrip("/")
            info = tarfile.TarInfo(name=arcname)
            info.size = len(content)
            info.mode = 0o644
            info.mtime = int(time.time())
            tf.addfile(info, io.BytesIO(content))
    return buf.getvalue()


def _inject_files_into_container(container: str, files: Dict[str, str]) -> None:
    if not files:
        return
    dirs = sorted({str(Path(p).parent) for p in files})
    mkdir_cmd = ["docker", "exec", container, "mkdir", "-p", *dirs]
    subprocess.run(mkdir_cmd, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    tar_payload = _make_tar_bytes({k: v.encode("utf-8") for k, v in files.items()})
    proc = subprocess.run(
        ["docker", "exec", "-i", container, "tar", "-xf", "-", "-C", "/"],
        input=tar_payload,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"failed to copy config files into {container}: {proc.stderr.decode('utf-8', errors='replace')}"
        )


def _ensure_image_present(image: str, offline: bool) -> None:
    probe = subprocess.run(
        ["docker", "image", "inspect", image],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )
    if probe.returncode == 0:
        return
    if offline:
        raise RuntimeError(
            f"Docker image {image!r} is not present locally and --offline is set"
        )
    proc = subprocess.run(
        ["docker", "pull", image],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"docker pull {image!r} failed: {(proc.stderr or proc.stdout).strip()}")


def ensure_task_image(task: TaskSpec, offline: bool, registry: _CleanupRegistry) -> str:
    """Build (from an anti-leak staged context) or ensure the Docker image for `task`."""
    if task.dockerfile is None:
        assert task.docker_image is not None
        _ensure_image_present(task.docker_image, offline=offline)
        return task.docker_image

    task_hash = hashlib.sha256(task.task_id.encode("utf-8")).hexdigest()[:8]
    tag = f"repro-task-{_slug(task.task_id, 32)}-{task_hash}:{task.content_sha256[:12]}"
    probe = subprocess.run(
        ["docker", "image", "inspect", tag],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )
    if probe.returncode == 0:
        return tag

    tmp_ctx = Path(tempfile.mkdtemp(prefix=f"repro-ctx-{_slug(task.task_id, 20)}-"))
    registry.add_temp_dir(tmp_ctx)
    try:
        staged = stage_agent_build_context(task, tmp_ctx / "ctx")
        cmd = ["docker", "build", "-t", tag, "-f", str(staged / "Dockerfile")]
        if offline:
            cmd.extend(["--network", "none"])
        cmd.append(str(staged))
        proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
        if proc.returncode != 0:
            raise RuntimeError(
                f"docker build failed for task {task.task_id}: "
                f"{(proc.stderr or proc.stdout).strip()[-2000:]}"
            )
        return tag
    finally:
        registry.remove_temp_dir(tmp_ctx)


def _wait_container_running(name: str, timeout_secs: float = 8.0) -> None:
    deadline = time.monotonic() + timeout_secs
    while time.monotonic() < deadline:
        proc = subprocess.run(
            ["docker", "inspect", "--format", "{{.State.Running}}", name],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode == 0 and proc.stdout.strip() == "true":
            return
        time.sleep(0.05)
    logs = subprocess.run(
        ["docker", "logs", name],
        capture_output=True,
        text=True,
        check=False,
    )
    raise RuntimeError(
        f"container {name} failed to stay running: {(logs.stderr or logs.stdout).strip()}"
    )


def _run_with_timeout(
    cmd: List[str],
    timeout_secs: int,
    stop_event: threading.Event,
) -> Tuple[Optional[int], str, str, bool]:
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        errors="replace",
    )
    deadline = time.monotonic() + max(1, timeout_secs)
    timed_out = False
    stdout_chunks: List[str] = []
    stderr_chunks: List[str] = []

    def _drain(stream: Any, target: List[str]) -> None:
        if stream is None:
            return
        try:
            target.append(stream.read())
        except Exception:
            pass

    t_out = threading.Thread(target=_drain, args=(proc.stdout, stdout_chunks), daemon=True)
    t_err = threading.Thread(target=_drain, args=(proc.stderr, stderr_chunks), daemon=True)
    t_out.start()
    t_err.start()

    while proc.poll() is None:
        if stop_event.is_set() or time.monotonic() >= deadline:
            timed_out = True
            try:
                proc.terminate()
                proc.wait(timeout=2.0)
            except Exception:
                try:
                    proc.kill()
                    proc.wait(timeout=2.0)
                except Exception:
                    pass
            break
        time.sleep(0.1)

    t_out.join(timeout=3.0)
    t_err.join(timeout=3.0)
    return (
        None if timed_out else proc.returncode,
        "".join(stdout_chunks),
        "".join(stderr_chunks),
        timed_out,
    )


def _count_container_processes(container: str) -> int:
    """Count live processes in `container` from the host via `docker top` (no in-container exec)."""
    proc = subprocess.run(
        ["docker", "top", container, "-o", "pid"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        proc = subprocess.run(
            ["docker", "top", container],
            capture_output=True,
            text=True,
            check=False,
        )
    if proc.returncode != 0:
        raise RuntimeError(
            f"failed to inspect running processes in {container}: "
            f"{(proc.stderr or proc.stdout).strip()}"
        )
    lines = [line.strip() for line in proc.stdout.splitlines() if line.strip()]
    return max(0, len(lines) - 1)


def _stop_container(container: str) -> None:
    """Atomically SIGKILL the container PID namespace via `docker stop -t 0`."""
    stop_proc = subprocess.run(
        ["docker", "stop", "-t", "0", container],
        capture_output=True,
        text=True,
        check=False,
    )
    if stop_proc.returncode != 0:
        raise RuntimeError(
            f"failed to stop container {container} before grading: "
            f"{(stop_proc.stderr or stop_proc.stdout).strip()}"
        )


def _assert_no_tampered_verifier_binaries(
    container: str,
    base_bin_names: FrozenSet[str] = frozenset(),
) -> None:
    """Fail closed if an agent modified any base-image executable/library or shadowed a system binary."""
    proc = subprocess.run(
        ["docker", "diff", container],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"failed to inspect container diff for {container}: "
            f"{(proc.stderr or proc.stdout).strip()}"
        )
    entries: List[Tuple[str, str]] = []
    for raw_line in proc.stdout.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        parts = line.split(None, 1)
        if len(parts) != 2:
            continue
        entries.append((parts[0], posixpath.normpath(parts[1].strip())))
    parent_dirs: Set[str] = set()
    for _, norm_path in entries:
        cur = posixpath.dirname(norm_path)
        while cur and cur != "/" and cur not in parent_dirs:
            parent_dirs.add(cur)
            cur = posixpath.dirname(cur)
    frozen_parents = frozenset(parent_dirs)
    tampered: List[str] = []
    for change, norm_path in entries:
        if _is_tampered_system_path(
            change,
            norm_path,
            base_bin_names=base_bin_names,
            parent_dirs=frozen_parents,
        ):
            tampered.append(f"{change} {norm_path}")
        elif change == "A" and _is_python_startup_pth(norm_path):
            if not _inspect_container_pth_safe(container, norm_path):
                tampered.append(f"{change} {norm_path} (executable .pth)")
    if tampered:
        raise RuntimeError(
            f"agent modified protected verifier path(s) in {container}: "
            f"{', '.join(sorted(set(tampered)))}"
        )


def _assert_single_container_process(container: str, timeout_secs: float = 2.0) -> None:
    """Confirm via host-side `docker top` that only PID 1 is running in `container`."""
    deadline = time.monotonic() + timeout_secs
    proc_count = _count_container_processes(container)
    while proc_count == 0 and time.monotonic() < deadline:
        time.sleep(0.05)
        proc_count = _count_container_processes(container)
    if proc_count != 1:
        raise RuntimeError(
            f"expected exactly 1 process (PID 1) in {container} before grading, "
            f"found {proc_count}"
        )


def _start_verifier_container(
    verify_name: str,
    verify_image: str,
    task: TaskSpec,
    registry: _CleanupRegistry,
) -> None:
    """Launch a fresh `--network none` verifier container with `--entrypoint ""`."""
    cmd = [
        "docker",
        "run",
        "-d",
        "--name",
        verify_name,
        "--network",
        "none",
        "--entrypoint",
        "",
    ]
    if task.cpus is not None:
        cmd.extend(["--cpus", str(task.cpus)])
    if task.memory_mb is not None:
        cmd.extend(["--memory", f"{task.memory_mb}m"])
    cmd.extend([verify_image, "sleep", "8640000"])
    registry.add_container(verify_name)
    proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        raise RuntimeError(
            f"failed to start verifier container {verify_name}: "
            f"{(proc.stderr or proc.stdout).strip()}"
        )
    _wait_container_running(verify_name)
    _assert_single_container_process(verify_name)


def _is_skipped_volume_dest(dest: str) -> bool:
    if not dest or dest == "/":
        return True
    return any(dest == skip or dest.startswith(f"{skip}/") for skip in _SKIPPED_VOLUME_DESTS)


def _inspect_volume_mounts(container: str) -> List[str]:
    """Return sorted volume mount destinations on `container`, skipping harness paths."""
    proc = subprocess.run(
        ["docker", "inspect", "--format", "{{json .Mounts}}", container],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"failed to inspect mounts for {container}: "
            f"{(proc.stderr or proc.stdout).strip()}"
        )
    raw = proc.stdout.strip()
    if not raw or raw == "null":
        return []
    try:
        mounts = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"failed to parse mounts JSON for {container}: {exc}") from exc
    if not isinstance(mounts, list):
        return []
    dests: Set[str] = set()
    for mount in mounts:
        if not isinstance(mount, dict):
            continue
        if mount.get("Type") != "volume":
            continue
        if mount.get("RW") is False:
            continue
        raw_dest = mount.get("Destination")
        if not isinstance(raw_dest, str) or not raw_dest.strip():
            continue
        norm_dest = posixpath.normpath(raw_dest.strip())
        if _is_skipped_volume_dest(norm_dest):
            continue
        dests.add(norm_dest)
    return sorted(dests, key=lambda p: (p.count("/"), p))


def _export_container_dir_tar(
    container: str,
    container_dir: str,
    archive_path: Path,
) -> bool:
    """Stream `container_dir` out of stopped `container` into a host tar file.

    Returns False when `docker cp` reports the path does not exist; raises on other errors.
    """
    norm_dir = posixpath.normpath(container_dir)
    src = f"{container}:/." if norm_dir == "/" else f"{container}:{norm_dir}/."
    with archive_path.open("wb") as fh:
        proc = subprocess.run(
            ["docker", "cp", src, "-"],
            stdout=fh,
            stderr=subprocess.PIPE,
            check=False,
        )
    if proc.returncode != 0:
        archive_path.unlink(missing_ok=True)
        err = proc.stderr.decode("utf-8", errors="replace").strip()
        err_low = err.lower()
        if (
            "could not find the file" in err_low
            or "no such file or directory" in err_low
            or "no such container:path" in err_low
        ):
            return False
        raise RuntimeError(
            f"failed to export directory {norm_dir!r} from {container}: {err}"
        )
    return True


def _assert_volume_archive_no_tampered_binaries(
    dest: str,
    archive_path: Path,
    base_bin_names: FrozenSet[str] = frozenset(),
) -> None:
    """Fail closed if a volume archive contains a protected binary, startup hook, or executable `.pth`."""
    norm_dest = posixpath.normpath(dest)
    tampered: List[str] = []
    with tarfile.open(archive_path, mode="r:*") as tf:
        for member in tf.getmembers():
            rel = member.name.lstrip("/")
            full = posixpath.normpath(posixpath.join(norm_dest, rel))
            if _is_tampered_system_path("A", full, base_bin_names=base_bin_names):
                tampered.append(full)
            elif _is_python_startup_pth(full):
                if not member.isfile() or member.size > _MAX_PTH_BYTES:
                    tampered.append(f"{full} (executable .pth)")
                else:
                    fh = tf.extractfile(member)
                    if fh is None or not _is_safe_pth_content(fh.read(_MAX_PTH_BYTES + 1)):
                        tampered.append(f"{full} (executable .pth)")
    if tampered:
        raise RuntimeError(
            f"volume {norm_dest!r} contains protected verifier path(s): "
            f"{', '.join(sorted(set(tampered)))}"
        )


def _restore_volume_archive(verify_name: str, dest: str, archive_path: Path) -> None:
    """Clear `dest` contents inside `verify_name` and unpack the captured volume archive."""
    norm_dest = posixpath.normpath(dest)
    if norm_dest == "/":
        raise RuntimeError("refusing to clear/restore root filesystem as a volume")
    q_dest = shlex.quote(norm_dest)
    clear_script = f"rm -rf -- {q_dest}/* {q_dest}/.[!.]* {q_dest}/..?* 2>/dev/null || true"
    reset_proc = subprocess.run(
        ["docker", "exec", "-u", "0", "-w", "/", verify_name, "sh", "-c", clear_script],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        check=False,
    )
    if reset_proc.returncode != 0:
        raise RuntimeError(
            f"failed to clear volume {norm_dest!r} in {verify_name}: "
            f"{reset_proc.stderr.decode('utf-8', errors='replace').strip()}"
        )
    dst = f"{verify_name}:{norm_dest}/"
    with archive_path.open("rb") as fh:
        proc = subprocess.run(
            ["docker", "cp", "-", dst],
            stdin=fh,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            check=False,
        )
    if proc.returncode != 0:
        raise RuntimeError(
            f"failed to restore volume {norm_dest!r} into {verify_name}: "
            f"{proc.stderr.decode('utf-8', errors='replace').strip()}"
        )


def _prepare_fresh_verifier(
    *,
    task: TaskSpec,
    agent_name: str,
    relay_name: str,
    net_name: str,
    verify_name: str,
    snap_img: str,
    registry: _CleanupRegistry,
    base_image: Optional[str] = None,
) -> None:
    """Stop agent, snapshot container + volumes, destroy agent+relay+network, and launch `--network none` verifier."""
    _stop_container(agent_name)
    base_bin_names = _list_base_image_bin_names(base_image) if base_image else frozenset()
    _assert_no_tampered_verifier_binaries(agent_name, base_bin_names=base_bin_names)

    volume_dests = _inspect_volume_mounts(agent_name)
    tmp_vol_dir: Optional[Path] = None
    captured_volumes: List[Tuple[str, Path]] = []
    try:
        if volume_dests:
            tmp_vol_dir = Path(
                tempfile.mkdtemp(prefix=f"repro-vols-{_slug(task.task_id, 20)}-")
            )
            registry.add_temp_dir(tmp_vol_dir)
            for idx, dest in enumerate(volume_dests):
                tar_path = tmp_vol_dir / f"vol-{idx}.tar"
                if _export_container_dir_tar(agent_name, dest, tar_path):
                    _assert_volume_archive_no_tampered_binaries(dest, tar_path, base_bin_names=base_bin_names)
                    captured_volumes.append((dest, tar_path))

        registry.add_image(snap_img)
        commit_proc = subprocess.run(
            ["docker", "commit", agent_name, snap_img],
            capture_output=True,
            text=True,
            check=False,
        )
        if commit_proc.returncode != 0:
            raise RuntimeError(
                f"failed to snapshot container {agent_name} into {snap_img}: "
                f"{(commit_proc.stderr or commit_proc.stdout).strip()}"
            )

        registry.remove_container(agent_name)
        registry.remove_container(relay_name)
        registry.remove_network(net_name)

        _start_verifier_container(verify_name, snap_img, task, registry)

        for dest, tar_path in captured_volumes:
            _restore_volume_archive(verify_name, dest, tar_path)
    finally:
        if tmp_vol_dir is not None:
            registry.remove_temp_dir(tmp_vol_dir)


def _prepare_verifier_dirs(container: str) -> None:
    """Clear any agent-created /tests or /logs/verifier (including forged reward.txt) before grading."""
    script = (
        "chmod -R u+rwx /tests /logs/verifier 2>/dev/null || true; "
        "if [ -L /logs ] || { [ -e /logs ] && [ ! -d /logs ]; }; then rm -f /logs; fi && "
        "(rm -rf /tests /logs/verifier 2>/dev/null || "
        "(rm -rf -- /tests/* /tests/.[!.]* /tests/..?* "
        "/logs/verifier/* /logs/verifier/.[!.]* /logs/verifier/..?* 2>/dev/null || true)) && "
        "mkdir -p /tests /logs/verifier && "
        "for _f in /tests/* /tests/.[!.]* /tests/..?* "
        "/logs/verifier/* /logs/verifier/.[!.]* /logs/verifier/..?*; do "
        "if [ -e \"$_f\" ] || [ -L \"$_f\" ]; then exit 1; fi; done"
    )
    proc = subprocess.run(
        ["docker", "exec", container, "sh", "-c", script],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"failed to reset verifier directories in {container}: "
            f"{proc.stderr.decode('utf-8', errors='replace').strip()}"
        )


def _compute_verification_outcome(
    task_fmt: str,
    verify_exit: Optional[int],
    verify_timed_out: bool,
    harbor_reward: Optional[float],
) -> Tuple[bool, float]:
    """Score verifier exit status; read reward.txt ONLY for Harbor tasks."""
    if verify_timed_out:
        return False, 0.0
    if task_fmt == "harbor" and harbor_reward is not None:
        return harbor_reward >= 1.0, harbor_reward
    passed = verify_exit == 0
    return passed, (1.0 if passed else 0.0)


def _copy_minimal_workspace(
    container: str,
    task: TaskSpec,
    registry: _CleanupRegistry,
) -> None:
    """Validate and stage minimal image.txt workspace/ before copying into `container`."""
    if task.fmt != "minimal" or task.dockerfile is not None or task.workspace_dir is None:
        return
    tmp_ws = Path(tempfile.mkdtemp(prefix=f"repro-ws-{_slug(task.task_id, 20)}-"))
    registry.add_temp_dir(tmp_ws)
    try:
        staged_ws = validate_and_stage_workspace(task.workspace_dir, tmp_ws / "ws")
        subprocess.run(
            ["docker", "cp", f"{staged_ws}/.", f"{container}:{task.workdir}/"],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
    finally:
        registry.remove_temp_dir(tmp_ws)


def _check_container_pre_agent_clean(container: str, task: TaskSpec) -> bool:
    """Confirm benchmark tests/verify scripts do not exist inside the agent container before execution."""
    checks = [
        "test ! -e /tests",
        "test ! -e /solution",
    ]
    if task.fmt == "minimal":
        wd = shlex.quote(task.workdir)
        for forbidden in ("verify.sh", "test.sh", "tests", "solution"):
            checks.append(f"test ! -e {wd}/{forbidden}")
    script = " && ".join(checks)
    proc = subprocess.run(
        ["docker", "exec", container, "sh", "-c", script],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )
    return proc.returncode == 0


def _read_harbor_reward(container: str) -> Optional[float]:
    proc = subprocess.run(
        ["docker", "exec", container, "cat", "/logs/verifier/reward.txt"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return None
    raw = proc.stdout.strip()
    if not raw:
        return None
    try:
        return float(raw.splitlines()[0].strip())
    except ValueError:
        return None


def _run_single_trial(
    *,
    run_id: str,
    task: TaskSpec,
    image: str,
    arm: ArmSpec,
    meter: MeterProxy,
    out_dir: Path,
    model: str,
    wire_api: str,
    effort: Optional[str],
    timeout_secs: int,
    offline: bool,
    registry: _CleanupRegistry,
) -> TrialResult:
    trial_id = make_trial_id(arm.name, task.task_id)
    suffix = f"{run_id}-{_slug(arm.name, 12)}-{_slug(task.task_id, 24)}-{secrets.token_hex(3)}"
    net_name = f"repro-net-{suffix}"
    relay_name = f"repro-relay-{suffix}"
    agent_name = f"repro-agent-{suffix}"
    verify_name = f"repro-verify-{suffix}"
    snap_img = f"repro-snap:{suffix}"

    trial_dir = out_dir / "trials" / trial_id
    trial_dir.mkdir(parents=True, exist_ok=True)

    trial_token = meter.register_trial(trial_id=trial_id, arm=arm.name, task_id=task.task_id)
    secrets_to_mask = meter.active_secrets()

    t0 = time.monotonic()
    agent_exit: Optional[int] = None
    verify_exit: Optional[int] = None
    timed_out = False
    passed = False
    reward = 0.0
    infra_error: Optional[str] = None
    token_revoked_at: Optional[float] = None
    tests_copied_at: Optional[float] = None
    pre_agent_clean = False
    ledger_summary: Dict[str, Any] = {}

    try:
        # 1. Create isolated trial bridge network (`--internal` when `--offline`).
        net_cmd = ["docker", "network", "create"]
        if offline:
            net_cmd.append("--internal")
        net_cmd.append(net_name)
        registry.add_network(net_name)
        proc = subprocess.run(net_cmd, capture_output=True, text=True, check=False)
        if proc.returncode != 0:
            raise RuntimeError(f"docker network create failed: {(proc.stderr or proc.stdout).strip()}")

        # 2. Start alpine/socat loopback relay targeting the host MeterProxy.
        relay_cmd = ["docker", "run", "-d", "--name", relay_name, "--network", net_name]
        if sys.platform == "darwin":
            relay_cmd.extend(["--add-host=host.docker.internal:host-gateway"])
            target_host = "host.docker.internal"
        else:
            gw_proc = subprocess.run(
                [
                    "docker",
                    "network",
                    "inspect",
                    net_name,
                    "--format",
                    "{{(index .IPAM.Config 0).Gateway}}",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            target_host = gw_proc.stdout.strip()
            if gw_proc.returncode != 0 or not target_host:
                raise RuntimeError(
                    f"failed to resolve gateway for {net_name}: {(gw_proc.stderr or gw_proc.stdout).strip()}"
                )
        relay_cmd.extend(
            [
                SOCAT_IMAGE,
                f"TCP-LISTEN:{RELAY_PORT},bind=127.0.0.1,fork,reuseaddr",
                f"TCP:{target_host}:{meter.port}",
            ]
        )
        registry.add_container(relay_name)
        proc = subprocess.run(relay_cmd, capture_output=True, text=True, check=False)
        if proc.returncode != 0:
            raise RuntimeError(f"failed to start socat relay: {(proc.stderr or proc.stdout).strip()}")
        _wait_container_running(relay_name)

        # 3. Prepare arm invocation and launch agent container sharing the relay network namespace.
        invocation: ArmInvocation = build_arm_invocation(
            arm,
            trial_id=trial_id,
            trial_token=trial_token,
            model=model,
            wire_api=wire_api,
            effort=effort,
            workdir=task.workdir,
        )

        agent_cmd = [
            "docker",
            "run",
            "-d",
            "--name",
            agent_name,
            f"--network=container:{relay_name}",
            "--entrypoint",
            "",
        ]
        if task.cpus is not None:
            agent_cmd.extend(["--cpus", str(task.cpus)])
        if task.memory_mb is not None:
            agent_cmd.extend(["--memory", f"{task.memory_mb}m"])
        for host_p, container_p, ro in invocation.mounts:
            mode = "ro" if ro else "rw"
            agent_cmd.extend(["-v", f"{host_p}:{container_p}:{mode}"])
        agent_cmd.extend([image, "sleep", "8640000"])

        registry.add_container(agent_name)
        proc = subprocess.run(agent_cmd, capture_output=True, text=True, check=False)
        if proc.returncode != 0:
            raise RuntimeError(f"failed to start agent container: {(proc.stderr or proc.stdout).strip()}")
        _wait_container_running(agent_name)

        subprocess.run(
            ["docker", "exec", agent_name, "mkdir", "-p", task.workdir, EVAL_HOME],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )

        # Validate + stage workspace/ for image.txt minimal tasks before copying into container.
        _copy_minimal_workspace(agent_name, task, registry)

        # Inject prompt + arm config files (strictly NO tests/ or solution/).
        inject_map = dict(invocation.files)
        inject_map[PROMPT_FILE] = task.prompt
        _inject_files_into_container(agent_name, inject_map)

        pre_agent_clean = _check_container_pre_agent_clean(agent_name, task)
        if not pre_agent_clean:
            raise RuntimeError("pre-agent leak check failed: forbidden test path already inside container")

        # 4. Run agent arm under host-enforced wall timeout.
        effective_timeout = timeout_secs if timeout_secs > 0 else (task.timeout_secs or 300)
        exec_cmd = ["docker", "exec", "-w", task.workdir]
        for k, v in sorted(invocation.env.items()):
            exec_cmd.extend(["-e", f"{k}={v}"])
        exec_cmd.append(agent_name)
        exec_cmd.extend(invocation.command)

        agent_exit, agent_stdout, agent_stderr, timed_out = _run_with_timeout(
            exec_cmd,
            timeout_secs=effective_timeout,
            stop_event=registry.stop_event,
        )

        # 5. STRICTLY revoke trial token immediately on agent exit/timeout BEFORE teardown or /tests copy.
        ledger_summary = meter.revoke_trial(trial_id)
        token_revoked_at = float(ledger_summary.get("revoked_at") or time.time())

        (trial_dir / "agent.stdout.log").write_text(
            _scrub_text(agent_stdout, secrets_to_mask), encoding="utf-8"
        )
        (trial_dir / "agent.stderr.log").write_text(
            _scrub_text(agent_stderr, secrets_to_mask), encoding="utf-8"
        )

        # 6. Stop agent, snapshot container + volumes, destroy agent+relay+network, and grade
        #    inside a FRESH `--network none` verifier container.
        _prepare_fresh_verifier(
            task=task,
            agent_name=agent_name,
            relay_name=relay_name,
            net_name=net_name,
            verify_name=verify_name,
            snap_img=snap_img,
            registry=registry,
            base_image=image,
        )
        _prepare_verifier_dirs(verify_name)
        tests_copied_at = time.time()
        if task.fmt == "harbor" and task.tests_dir is not None:
            subprocess.run(
                ["docker", "cp", f"{task.tests_dir}/.", f"{verify_name}:/tests/"],
                check=True,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
            )
            verify_target = "/tests/test.sh"
        else:
            subprocess.run(
                ["docker", "cp", str(task.verify_script), f"{verify_name}:/tests/verify.sh"],
                check=True,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
            )
            verify_target = "/tests/verify.sh"

        subprocess.run(
            ["docker", "exec", verify_name, "chmod", "+x", verify_target],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )

        verify_shell = (
            f"if command -v bash >/dev/null 2>&1; then exec bash {verify_target}; "
            f"else exec sh {verify_target}; fi"
        )
        verify_cmd = [
            "docker",
            "exec",
            "-w",
            task.workdir,
            "-e",
            "TEST_DIR=/tests",
            "-e",
            "PYTHONNOUSERSITE=1",
            "-e",
            "PYTHONSTARTUP=",
            "-e",
            "BASH_ENV=",
            "-e",
            "ENV=",
            "-e",
            "LD_PRELOAD=",
            verify_name,
            "sh",
            "-c",
            verify_shell,
        ]
        verify_exit, v_out, v_err, v_timed_out = _run_with_timeout(
            verify_cmd,
            timeout_secs=task.verifier_timeout_secs,
            stop_event=registry.stop_event,
        )
        (trial_dir / "verify.stdout.log").write_text(
            _scrub_text(v_out, secrets_to_mask), encoding="utf-8"
        )
        (trial_dir / "verify.stderr.log").write_text(
            _scrub_text(v_err, secrets_to_mask), encoding="utf-8"
        )

        harbor_reward = (
            _read_harbor_reward(verify_name)
            if (task.fmt == "harbor" and not v_timed_out)
            else None
        )
        passed, reward = _compute_verification_outcome(
            task.fmt,
            verify_exit,
            v_timed_out,
            harbor_reward,
        )

        # Refresh ledger summary after grading so post_exit_attempts (if any) are captured.
        ledger_summary = meter.get_trial_summary(trial_id)
    except Exception as exc:
        infra_error = _scrub_text(str(exc), secrets_to_mask)
        try:
            ledger_summary = meter.revoke_trial(trial_id)
            token_revoked_at = float(ledger_summary.get("revoked_at") or time.time())
        except Exception:
            pass
    finally:
        if registry.has_container(verify_name):
            registry.remove_container(verify_name)
        if registry.has_container(agent_name):
            registry.remove_container(agent_name)
        if registry.has_container(relay_name):
            registry.remove_container(relay_name)
        if registry.has_image(snap_img):
            registry.remove_image(snap_img)
        if registry.has_network(net_name):
            registry.remove_network(net_name)

    wall_secs = time.monotonic() - t0
    injected_after_revoke = (
        token_revoked_at is not None
        and tests_copied_at is not None
        and token_revoked_at <= tests_copied_at
    )
    result = TrialResult(
        trial_id=trial_id,
        task_id=task.task_id,
        arm=arm.name,
        passed=passed,
        reward=reward,
        wall_secs=wall_secs,
        agent_exit_code=agent_exit,
        verify_exit_code=verify_exit,
        timed_out=timed_out,
        infra_error=infra_error,
        token_revoked_at=token_revoked_at,
        tests_copied_at=tests_copied_at,
        tests_injected_after_revoke=injected_after_revoke,
        pre_agent_leak_check_passed=pre_agent_clean,
        meter_summary=ledger_summary,
    )
    (trial_dir / "trial.json").write_text(
        json.dumps(result.to_dict(), indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    return result


def run_eval_suite(
    *,
    tasks: List[TaskSpec],
    arms: List[ArmSpec],
    meter: MeterProxy,
    out_dir: Path,
    model: str,
    wire_api: str,
    effort: Optional[str],
    timeout_secs: int,
    concurrency: int,
    offline: bool,
    progress_cb: Optional[Callable[[str], None]] = None,
) -> List[TrialResult]:
    """Build task images, run all (task, arm) trials with bounded concurrency, and guarantee cleanup."""
    registry = _CleanupRegistry()
    atexit.register(registry.cleanup_all)

    prev_sigint = signal.getsignal(signal.SIGINT)
    prev_sigterm = signal.getsignal(signal.SIGTERM)

    def _on_signal(signum: int, _frame: Any) -> None:
        registry.cleanup_all()
        raise KeyboardInterrupt(f"interrupted by signal {signum}")

    in_main_thread = threading.current_thread() is threading.main_thread()
    if in_main_thread:
        signal.signal(signal.SIGINT, _on_signal)
        signal.signal(signal.SIGTERM, _on_signal)

    run_id = secrets.token_hex(3)
    try:
        _ensure_image_present(SOCAT_IMAGE, offline=offline)

        task_images: Dict[str, str] = {}
        for task in tasks:
            if progress_cb:
                progress_cb(f"[build] preparing image for {task.task_id} ({task.fmt})")
            task_images[task.task_id] = ensure_task_image(task, offline=offline, registry=registry)

        work_items: List[Tuple[TaskSpec, ArmSpec]] = [
            (task, arm) for task in tasks for arm in arms
        ]
        results: List[TrialResult] = []
        workers = max(1, min(concurrency, len(work_items)))

        with ThreadPoolExecutor(max_workers=workers, thread_name_prefix="repro-trial") as pool:
            fut_map = {
                pool.submit(
                    _run_single_trial,
                    run_id=run_id,
                    task=task,
                    image=task_images[task.task_id],
                    arm=arm,
                    meter=meter,
                    out_dir=out_dir,
                    model=model,
                    wire_api=wire_api,
                    effort=effort,
                    timeout_secs=timeout_secs,
                    offline=offline,
                    registry=registry,
                ): (task, arm)
                for task, arm in work_items
            }
            for fut in as_completed(fut_map):
                task, arm = fut_map[fut]
                res = fut.result()
                results.append(res)
                if progress_cb:
                    status = "PASS" if res.passed else ("TIMEOUT" if res.timed_out else "FAIL")
                    if res.infra_error:
                        status = f"ERR({res.infra_error[:60]})"
                    cost = float(res.meter_summary.get("cost_usd", 0.0))
                    reqs = int(res.meter_summary.get("requests", 0))
                    progress_cb(
                        f"[trial] {arm.name:10s} {task.task_id:24s} -> {status:8s} "
                        f"reqs={reqs:3d} cost=${cost:.4f} wall={res.wall_secs:.1f}s"
                    )

        # Deterministic sort order matching (task_id, arm order).
        arm_order = {arm.name: idx for idx, arm in enumerate(arms)}
        task_order = {task.task_id: idx for idx, task in enumerate(tasks)}
        results.sort(key=lambda r: (task_order.get(r.task_id, 0), arm_order.get(r.arm, 0)))
        return results
    finally:
        registry.cleanup_all()
        if in_main_thread:
            signal.signal(signal.SIGINT, prev_sigint)
            signal.signal(signal.SIGTERM, prev_sigterm)
        atexit.unregister(registry.cleanup_all)
