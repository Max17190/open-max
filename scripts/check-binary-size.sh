#!/bin/sh
# Fail when a release binary is larger than its target's size budget.
#
# Usage: scripts/check-binary-size.sh <target-triple> <binary>
#
# The Release build workflow runs this on the release-profile build of every
# target a tag publishes (dist builds with a profile that inherits release
# unchanged), on every push to main, every night and every merge group, so a
# dependency, feature or profile change that bloats a shipped binary fails
# main's run of the merge that lands it, on the target it bloats. That run is
# the only check: a tag builds with dist and reads no budget. A warning would
# not do: nothing stops a binary drifting past a limit that only warns.
#
# Each budget is that target's measured size plus 10% headroom. Every size
# started as the target's v2026.10.0 release binary; a raise replaces it with
# a CI measurement, so a size that changed since comes from the commit that
# last changed it. The headroom absorbs ordinary growth and the drift between
# compiler releases (neither CI nor the release pins one). Past it, trim the
# binary or raise the budget deliberately: replace the target's size below
# with the size this script reports for it in that target's CI job, in the
# commit that needs the room, and say there why the binary grew.
set -eu

[ $# -eq 2 ] || { echo "usage: $0 <target-triple> <binary>" >&2; exit 2; }
target=$1
binary=$2

# Measured on CI Release build at v2026.12.8 (after image codecs + Apex core features);
# Apex v4.2 trims ~50 KB further by purging dead critic.rs while keeping 10% headroom.
case "$target" in
  aarch64-apple-darwin)       measured=8318336 ;;
  x86_64-apple-darwin)        measured=8876504 ;;
  aarch64-unknown-linux-gnu)  measured=8480536 ;;
  x86_64-unknown-linux-gnu)   measured=9487896 ;;
  aarch64-unknown-linux-musl) measured=8246528 ;;
  x86_64-unknown-linux-musl)  measured=9623344 ;;
  *)
    echo "error: no size budget for $target; add its measured size to $0" >&2
    exit 1
    ;;
esac
budget=$((measured + measured / 10))

[ -f "$binary" ] || { echo "error: $binary is not a file" >&2; exit 1; }
size=$(wc -c < "$binary" | tr -d ' ')

if [ "$size" -gt "$budget" ]; then
  # In GitHub Actions the prefix makes the line an error annotation.
  echo "${GITHUB_ACTIONS:+::error::}openmax for $target is $size bytes," \
    "$((size - budget)) over its $budget-byte budget"
  exit 1
fi
permille=$((size * 1000 / budget))
echo "openmax for $target is $size bytes," \
  "$((permille / 10)).$((permille % 10))% of its $budget-byte budget"
