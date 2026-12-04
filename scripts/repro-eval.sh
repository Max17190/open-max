#!/usr/bin/env bash
set -euo pipefail

if ! command -v docker >/dev/null 2>&1; then
  echo "error: docker is required on PATH" >&2
  exit 1
fi

if ! command -v python3 >/dev/null 2>&1; then
  echo "error: python3 (>= 3.9) is required on PATH" >&2
  exit 1
fi

if ! python3 -c 'import sys; raise SystemExit(0 if sys.version_info >= (3, 9) else 1)'; then
  echo "error: python3 >= 3.9 is required (found $(python3 --version 2>&1))" >&2
  exit 1
fi

ROOT=$(CDPATH="" cd -- "$(dirname -- "$0")/.." && pwd)
exec python3 "$ROOT/evals/repro/cli.py" "$@"
