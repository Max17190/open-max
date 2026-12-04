"""Arch-aware pinned Open Max release fetcher (strict sha256.sum) & disposable-container rival caching."""

from __future__ import annotations

from dataclasses import dataclass
import hashlib
import hmac
import json
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import subprocess
import tarfile
import tempfile
import time
from typing import Any, Dict, Optional
import urllib.request

PINNED_OPENMAX_TAG = "v2026.12.11"
OPENMAX_RELEASE_BASE = "https://github.com/Max17190/open-max/releases/download"

RIVAL_PINS: Dict[str, Dict[str, str]] = {
    "codex": {
        "package": "@openai/codex",
        "version": "0.121.0",
        "bin": "codex",
        "image": "node:22-slim",
    },
    "pi": {
        "package": "@mariozechner/pi-coding-agent",
        "version": "0.67.6",
        "bin": "pi",
        "image": "node:22-slim",
    },
    "opencode": {
        "package": "opencode-ai",
        "version": "1.2.15",
        "bin": "opencode",
        "image": "node:22-slim",
    },
    "claude": {
        "package": "@anthropic-ai/claude-code",
        "version": "2.1.104",
        "bin": "claude",
        "image": "node:22-slim",
    },
}

_SHA256_HEX_RE = re.compile(r"^[0-9a-fA-F]{64}$")


class ChecksumVerificationError(RuntimeError):
    """Fail-closed error raised whenever SHA-256 verification fails or is missing."""


@dataclass(frozen=True)
class ToolArtifact:
    name: str
    source: str
    host_path: Path
    mount_is_file: bool
    version: str
    sha256: str
    arch: str
    archive_sha256: Optional[str] = None

    def to_manifest_dict(self) -> Dict[str, Any]:
        return {
            "name": self.name,
            "source": self.source,
            "host_path": str(self.host_path),
            "version": self.version,
            "sha256": self.sha256,
            "archive_sha256": self.archive_sha256,
            "arch": self.arch,
        }


def detect_linux_arch(machine: Optional[str] = None) -> str:
    raw = (machine or platform.machine()).strip().lower()
    if raw in ("x86_64", "amd64"):
        return "x86_64"
    if raw in ("aarch64", "arm64"):
        return "aarch64"
    raise RuntimeError(
        f"unsupported host architecture {raw!r}: expected x86_64 or aarch64"
    )


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(65536)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def sha256_tree(root: Path) -> str:
    """Compute a deterministic SHA-256 digest over a directory tree (files + symlinks)."""
    h = hashlib.sha256()
    resolved = root.resolve()
    for dirpath, dirnames, filenames in os.walk(resolved):
        dirnames.sort()
        filenames.sort()
        for name in filenames:
            full = Path(dirpath) / name
            rel = full.relative_to(resolved).as_posix()
            h.update(rel.encode("utf-8"))
            h.update(b"\x00")
            if full.is_symlink():
                h.update(b"L:")
                h.update(os.readlink(full).encode("utf-8", errors="surrogateescape"))
            else:
                h.update(b"F:")
                h.update(sha256_file(full).encode("ascii"))
            h.update(b"\x00")
    return h.hexdigest()


def parse_sha256_sum(text: str) -> Dict[str, str]:
    """Parse standard `sha256.sum` output strictly; reject malformed lines."""
    entries: Dict[str, str] = {}
    for lineno, raw in enumerate(text.splitlines(), start=1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split(None, 1)
        if len(parts) != 2:
            raise ChecksumVerificationError(f"malformed sha256.sum line {lineno}: {raw!r}")
        digest, fname = parts[0].strip(), parts[1].strip()
        if not _SHA256_HEX_RE.match(digest):
            raise ChecksumVerificationError(
                f"invalid SHA-256 digest on line {lineno}: {digest!r}"
            )
        if fname.startswith("*"):
            fname = fname[1:]
        if fname.startswith("./"):
            fname = fname[2:]
        if not fname:
            raise ChecksumVerificationError(f"empty filename on sha256.sum line {lineno}")
        entries[fname] = digest.lower()
    if not entries:
        raise ChecksumVerificationError("sha256.sum contains no valid entries")
    return entries


def verify_file_against_sha256_sum(
    file_path: Path,
    expected_filename: str,
    sum_text: str,
) -> str:
    """Strictly verify `file_path` against `sum_text` (fail-closed on missing or mismatched hash)."""
    table = parse_sha256_sum(sum_text)
    expected = table.get(expected_filename) or table.get(Path(expected_filename).name)
    if expected is None:
        raise ChecksumVerificationError(
            f"sha256.sum does not contain an entry for {expected_filename!r}"
        )
    actual = sha256_file(file_path).lower()
    if not hmac.compare_digest(actual, expected):
        raise ChecksumVerificationError(
            f"SHA-256 mismatch for {expected_filename}: expected {expected}, got {actual}"
        )
    return actual


def probe_binary_version(binary_path: Path) -> str:
    try:
        proc = subprocess.run(
            [str(binary_path), "--version"],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        out = (proc.stdout or proc.stderr or "").strip()
        return out.splitlines()[0] if out else f"exit-{proc.returncode}"
    except Exception as exc:
        return f"unprobed ({exc.__class__.__name__})"


def _download_to_file(url: str, dest: Path, timeout: float = 120.0) -> None:
    req = urllib.request.Request(url, headers={"User-Agent": "openmax-repro-eval/1.0"})
    with urllib.request.urlopen(req, timeout=timeout) as resp, dest.open("wb") as fh:
        shutil.copyfileobj(resp, fh)


def _download_text(url: str, timeout: float = 60.0) -> str:
    req = urllib.request.Request(url, headers={"User-Agent": "openmax-repro-eval/1.0"})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return resp.read().decode("utf-8")


def _extract_openmax_from_tar_xz(archive_path: Path, dest_binary: Path) -> None:
    with tarfile.open(archive_path, mode="r:xz") as tf:
        target_member = None
        for member in tf.getmembers():
            # Reject any path traversal or unsafe archive entries.
            norm = Path(member.name)
            if norm.is_absolute() or ".." in norm.parts:
                raise ChecksumVerificationError(
                    f"unsafe tar entry path rejected: {member.name!r}"
                )
            if member.isfile() and norm.name == "openmax":
                target_member = member
                break
        if target_member is None:
            raise RuntimeError(f"archive {archive_path.name} does not contain an 'openmax' binary")
        extracted = tf.extractfile(target_member)
        if extracted is None:
            raise RuntimeError(f"failed to extract 'openmax' from {archive_path.name}")
        with dest_binary.open("wb") as out_fh:
            shutil.copyfileobj(extracted, out_fh)
    os.chmod(dest_binary, 0o755)


def resolve_openmax(
    spec: Optional[str],
    cache_dir: Path,
    offline: bool = False,
    release_base_url: str = OPENMAX_RELEASE_BASE,
    arch_override: Optional[str] = None,
) -> ToolArtifact:
    """Resolve Open Max binary from `local:<path>` or pinned GitHub release with strict `sha256.sum`."""
    arch = detect_linux_arch(arch_override)
    raw_spec = (spec or PINNED_OPENMAX_TAG).strip()

    if raw_spec.startswith("local:"):
        local_path = Path(raw_spec[len("local:") :]).expanduser().resolve()
        if not local_path.is_file():
            raise FileNotFoundError(f"--openmax local binary not found: {local_path}")
        if not os.access(local_path, os.X_OK):
            raise PermissionError(f"--openmax local binary is not executable: {local_path}")
        digest = sha256_file(local_path)
        version = probe_binary_version(local_path)
        return ToolArtifact(
            name="openmax",
            source=f"local:{local_path}",
            host_path=local_path,
            mount_is_file=True,
            version=version,
            sha256=digest,
            arch=arch,
        )

    tag = raw_spec[len("release:") :] if raw_spec.startswith("release:") else raw_spec
    if not tag.startswith("v"):
        tag = f"v{tag}"
    archive_name = f"openmax-{arch}-unknown-linux-musl.tar.xz"
    entry_dir = (cache_dir / "openmax" / tag / arch).resolve()
    bin_path = entry_dir / "openmax"
    meta_path = entry_dir / "artifact.json"

    if bin_path.is_file() and meta_path.is_file():
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
        actual_sha = sha256_file(bin_path)
        if hmac.compare_digest(actual_sha, str(meta.get("sha256", ""))):
            return ToolArtifact(
                name="openmax",
                source=str(meta.get("source", f"release:{tag}")),
                host_path=bin_path,
                mount_is_file=True,
                version=str(meta.get("version", tag)),
                sha256=actual_sha,
                arch=arch,
                archive_sha256=meta.get("archive_sha256"),
            )

    if offline:
        raise RuntimeError(
            f"Open Max release {tag} ({arch}) is not cached in {entry_dir} and --offline is set; "
            f"pre-fetch once without --offline or pass --openmax local:/path/to/openmax"
        )

    base = release_base_url.rstrip("/")
    sum_url = f"{base}/{tag}/sha256.sum"
    archive_url = f"{base}/{tag}/{archive_name}"

    entry_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="openmax-dl-", dir=str(entry_dir)) as tmp_str:
        tmp_dir = Path(tmp_str)
        archive_tmp = tmp_dir / archive_name
        bin_tmp = tmp_dir / "openmax"
        sum_text = _download_text(sum_url)
        _download_to_file(archive_url, archive_tmp)
        # Fail-closed verification BEFORE extracting anything.
        archive_sha = verify_file_against_sha256_sum(archive_tmp, archive_name, sum_text)
        _extract_openmax_from_tar_xz(archive_tmp, bin_tmp)
        bin_sha = sha256_file(bin_tmp)
        version = probe_binary_version(bin_tmp)
        os.replace(bin_tmp, bin_path)

    meta = {
        "name": "openmax",
        "source": f"release:{tag}",
        "archive_url": archive_url,
        "archive_sha256": archive_sha,
        "sha256": bin_sha,
        "version": version,
        "arch": arch,
        "cached_at": time.time(),
    }
    meta_path.write_text(json.dumps(meta, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    return ToolArtifact(
        name="openmax",
        source=f"release:{tag}",
        host_path=bin_path,
        mount_is_file=True,
        version=version,
        sha256=bin_sha,
        arch=arch,
        archive_sha256=archive_sha,
    )


_SAFE_BIN_RE = re.compile(r"^[A-Za-z0-9._-]+$")


def build_rival_install_script(pkg: str, bin_name: str) -> str:
    """Build POSIX shell script run in node:22-slim to install an npm rival plus portable Node runtime."""
    if not _SAFE_BIN_RE.match(bin_name):
        raise ValueError(f"unsafe rival binary name: {bin_name!r}")
    q_pkg = shlex.quote(pkg)
    return (
        "set -eu\n"
        f"npm install --prefix /out --no-audit --no-fund --loglevel=error {q_pkg}\n"
        "NODE_BIN=$(command -v node)\n"
        "mkdir -p /out/runtime/lib /out/bin\n"
        'cp -L "$NODE_BIN" /out/runtime/node\n'
        "chmod 755 /out/runtime/node\n"
        'ldd "$NODE_BIN" | while read -r col1 col2 col3 _rest; do\n'
        '  if [ "$col2" = "=>" ]; then\n'
        '    case "$col1" in */*) continue ;; esac\n'
        '    case "$col3" in /*) [ -r "$col3" ] && cp -L "$col3" "/out/runtime/lib/$col1" ;; esac\n'
        "  else\n"
        '    case "$col1" in /*) [ -r "$col1" ] && cp -L "$col1" /out/runtime/ld-linux && chmod 755 /out/runtime/ld-linux ;; esac\n'
        "  fi\n"
        "done\n"
        "cat > /out/bin/node <<'EOF'\n"
        "#!/bin/sh\n"
        'SELF_DIR=$(CDPATH="" cd -- "$(dirname -- "$0")/.." && pwd)\n'
        'if "$SELF_DIR/runtime/node" -v >/dev/null 2>&1; then\n'
        '  exec "$SELF_DIR/runtime/node" "$@"\n'
        "fi\n"
        'if [ -x "$SELF_DIR/runtime/ld-linux" ] && [ -d "$SELF_DIR/runtime/lib" ]; then\n'
        '  exec "$SELF_DIR/runtime/ld-linux" --library-path "$SELF_DIR/runtime/lib" "$SELF_DIR/runtime/node" "$@"\n'
        "fi\n"
        'exec "$SELF_DIR/runtime/node" "$@"\n'
        "EOF\n"
        "chmod 755 /out/bin/node\n"
        f"cat > /out/bin/{bin_name} <<'EOF'\n"
        "#!/bin/sh\n"
        'SELF_DIR=$(CDPATH="" cd -- "$(dirname -- "$0")/.." && pwd)\n'
        'export PATH="$SELF_DIR/bin:$PATH"\n'
        f'exec "$SELF_DIR/node_modules/.bin/{bin_name}" "$@"\n'
        "EOF\n"
        f"chmod 755 /out/bin/{bin_name}\n"
        f"/out/bin/{bin_name} --version\n"
    )


def resolve_rival(
    name: str,
    cache_dir: Path,
    offline: bool = False,
    version_override: Optional[str] = None,
    arch_override: Optional[str] = None,
) -> ToolArtifact:
    """Install a pinned rival CLI + portable Node runtime inside a disposable container and cache with SHA-256."""
    arch = detect_linux_arch(arch_override)
    key = name.strip().lower()
    if key not in RIVAL_PINS:
        raise ValueError(
            f"unknown rival arm {name!r}: expected one of {sorted(RIVAL_PINS)} or a custom JSON file"
        )
    pin = RIVAL_PINS[key]
    version_pinned = version_override or pin["version"]
    pkg = f"{pin['package']}@{version_pinned}"
    bin_name = pin["bin"]
    installer_image = pin["image"]

    entry_dir = (cache_dir / "rivals" / f"{key}-{version_pinned}-{arch}").resolve()
    bundle_dir = entry_dir / "prefix"
    meta_path = entry_dir / "artifact.json"

    if (
        bundle_dir.is_dir()
        and meta_path.is_file()
        and (bundle_dir / "bin" / "node").is_file()
        and (bundle_dir / "bin" / bin_name).is_file()
    ):
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
        actual_sha = sha256_tree(bundle_dir)
        if meta.get("bundled_node") is True and hmac.compare_digest(
            actual_sha, str(meta.get("sha256", ""))
        ):
            return ToolArtifact(
                name=key,
                source=f"npm:{pkg}",
                host_path=bundle_dir,
                mount_is_file=False,
                version=str(meta.get("version", version_pinned)),
                sha256=actual_sha,
                arch=arch,
            )

    if offline:
        raise RuntimeError(
            f"rival {key} ({pkg}, {arch}) is not cached in {entry_dir} and --offline is set; "
            f"pre-populate the cache without --offline first"
        )

    entry_dir.mkdir(parents=True, exist_ok=True)
    staging = Path(tempfile.mkdtemp(prefix=f"{key}-stage-", dir=str(entry_dir)))
    try:
        install_cmd = build_rival_install_script(pkg, bin_name)
        proc = subprocess.run(
            [
                "docker",
                "run",
                "--rm",
                "-v",
                f"{staging}:/out",
                installer_image,
                "sh",
                "-c",
                install_cmd,
            ],
            capture_output=True,
            text=True,
            timeout=300,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                f"failed to install rival {pkg} in disposable container: "
                f"{(proc.stderr or proc.stdout).strip()}"
            )
        lines = [ln.strip() for ln in proc.stdout.splitlines() if ln.strip()]
        version_out = lines[-1] if lines else version_pinned
        tree_sha = sha256_tree(staging)
        if bundle_dir.exists():
            shutil.rmtree(bundle_dir)
        os.replace(staging, bundle_dir)
    except Exception:
        shutil.rmtree(staging, ignore_errors=True)
        raise

    meta = {
        "name": key,
        "package": pkg,
        "version_pinned": version_pinned,
        "version": version_out,
        "sha256": tree_sha,
        "arch": arch,
        "installer_image": installer_image,
        "bundled_node": True,
        "cached_at": time.time(),
    }
    meta_path.write_text(json.dumps(meta, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    return ToolArtifact(
        name=key,
        source=f"npm:{pkg}",
        host_path=bundle_dir,
        mount_is_file=False,
        version=version_out,
        sha256=tree_sha,
        arch=arch,
    )
