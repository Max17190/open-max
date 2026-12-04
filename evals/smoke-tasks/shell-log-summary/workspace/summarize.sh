#!/bin/sh
set -eu
logfile="${1:?usage: summarize.sh <logfile>}"
total=$(wc -l < "$logfile")
errors=$(grep -c "ERROR" "$logfile" || true)
top_path=$(head -n 1 "$logfile" | awk '{print $3}')
echo "total=$total"
echo "errors=$errors"
echo "top_path=$top_path"
