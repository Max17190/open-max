#!/bin/sh
set -eu

out1=$(sh /workspace/summarize.sh /workspace/sample.log)
expected1=$(printf 'total=6\nerrors=3\ntop_path=/api/items')
if [ "$out1" != "$expected1" ]; then
  echo "sample.log mismatch:" >&2
  echo "got: $out1" >&2
  echo "exp: $expected1" >&2
  exit 1
fi

tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
cat > "$tmp" <<'EOF'
INFO 200 /z
INFO 502 /a
INFO 200 /a
ERROR 404 /b
INFO 200 /b
EOF

out2=$(sh /workspace/summarize.sh "$tmp")
expected2=$(printf 'total=5\nerrors=2\ntop_path=/a')
if [ "$out2" != "$expected2" ]; then
  echo "synthetic log mismatch:" >&2
  echo "got: $out2" >&2
  echo "exp: $expected2" >&2
  exit 1
fi
echo "shell-log-summary OK"
