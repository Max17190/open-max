#!/usr/bin/env bash
# Cut a release without choosing a version number.
#
# Cargo, Homebrew and the git tag all require a version, and cargo-dist refuses
# any tag that does not equal the workspace version (`--tag=v2026.9.0` against a
# 0.2.0 manifest is rejected outright). A version therefore has to exist. What
# does not have to exist is a human deciding what it should be.
#
# So the date decides: YYYY.M.N, where N counts releases already cut this month.
# The month is unpadded because semver rejects a leading zero ("2026.09.0" is a
# hard cargo error), and N restarts each month so two releases on one day are
# just .0 and .1.
#
# Usage:
#   scripts/release.sh              cut and push a release
#   scripts/release.sh --dry-run    print what it would do, touch nothing
set -euo pipefail

cd "$(dirname "$0")/.."

DRY_RUN=false
[ "${1:-}" = "--dry-run" ] && DRY_RUN=true

# Pushing a tag publishes binaries under this project's name, so refuse to do it
# from a tree that does not match what has been reviewed.
branch=$(git rev-parse --abbrev-ref HEAD)
[ "$branch" = "main" ] || { echo "error: on '$branch'; releases are cut from main" >&2; exit 1; }
# Only tracked changes matter: untracked files never reach the commit a tag builds.
git diff --quiet && git diff --cached --quiet || {
  echo "error: uncommitted changes to tracked files" >&2; exit 1; }

git fetch --quiet --tags origin
[ "$(git rev-parse HEAD)" = "$(git rev-parse origin/main)" ] || {
  echo "error: local main differs from origin/main; pull or push first" >&2; exit 1; }

# %-m drops the zero padding that semver forbids.
month=$(date -u +%Y.%-m)
count=$(git tag -l "v${month}.*" | wc -l | tr -d ' ')
version="${month}.${count}"
tag="v${version}"

git rev-parse -q --verify "refs/tags/${tag}" >/dev/null 2>&1 && {
  echo "error: tag ${tag} already exists" >&2; exit 1; }

echo "  version: ${version}   (was $(grep -m1 '^version = ' Cargo.toml | cut -d'"' -f2))"
echo "  tag:     ${tag}"
echo "  commit:  $(git rev-parse --short HEAD) $(git log -1 --format=%s)"
# The section the release workflow adds to the notes. The tag goes on a child
# of this commit, so the release before it is the latest one this commit
# descends from.
echo
previous=$(git describe --tags --abbrev=0 --match 'v[0-9]*' HEAD 2>/dev/null) || previous=
scripts/prompt-record.sh ${previous:+--since "$previous"} HEAD

if $DRY_RUN; then
  echo
  echo "dry run: nothing changed."
  exit 0
fi

echo
printf 'This publishes a release to GitHub, crates.io, npm, the Homebrew tap and the install URL. Continue? [y/N] '
read -r reply
[ "$reply" = "y" ] || [ "$reply" = "Y" ] || { echo "aborted."; exit 1; }

# One version lives in [workspace.package]; both crates inherit it, and the
# workspace dependency pin on open-max-core tracks the same version for crates.io.
perl -0pi -e "s/^version = \"[^\"]*\"/version = \"${version}\"/m; s/^open-max-core = \{ version = \"[^\"]*\", path = \"crates\/core\" \}/open-max-core = { version = \"${version}\", path = \"crates\/core\" }/m" Cargo.toml
cargo update -w --quiet

git add Cargo.toml Cargo.lock
git commit -qm "release: ${version}"
git tag -a "${tag}" -m "${version}"
# --atomic or neither ref moves. A plain multi-ref push is not atomic: if the
# branch is rejected (someone pushed to main in the window since the check
# above) the tag still lands, and a tag is what starts a release, so the
# published binaries would come from a commit that never reached main.
if ! git push --quiet --atomic origin main "${tag}"; then
  # A failed push may have lost its acknowledgement after publishing. Keep
  # the exact commit and tag so either outcome can be inspected and recovered.
  echo "push reported an error; publication status is unknown." >&2
  echo "local release commit and ${tag} were kept." >&2
  echo "inspect 'git ls-remote --tags origin refs/tags/${tag}' and the release workflow before retrying." >&2
  exit 1
fi

echo "pushed ${tag}. The release workflow builds and publishes it:"
echo "  https://github.com/Max17190/open-max/actions"
