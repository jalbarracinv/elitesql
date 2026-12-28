#!/usr/bin/env bash
# Publish the version at the tip of origin/main.
#
#   bash scripts/release.sh --check   # every check, no tag
#   bash scripts/release.sh           # the same, then push the tag
#
# GitHub tests every push to main on Linux. macOS is tested here, on the
# maintainer's Mac, against a clean copy of the exact commit: what is
# published is what passed, whatever the working tree holds. The tag starts
# the Wheels workflow, which builds the packages and uploads them to PyPI.
set -euo pipefail
cd "$(dirname "$0")/.."

toolchain=1.89.0   # the one wheels.yml builds the packages with
publish=1
case "${1:-}" in
  '') ;;
  --check) publish=0 ;;
  *) echo "usage: release.sh [--check]" >&2; exit 2 ;;
esac
fail() { echo "release: $*" >&2; exit 1; }

[ "$(uname -s)-$(uname -m)" = Darwin-arm64 ] || fail "run it on an Apple silicon Mac"
grep -q "RUST_TOOLCHAIN: $toolchain\$" .github/workflows/wheels.yml \
  || fail "wheels.yml no longer builds with Rust $toolchain; update this script"
# By path: a cargo from Homebrew comes first in PATH and ignores rustup.
cargo_path="$(rustup which --toolchain "$toolchain" cargo)" \
  || fail "missing: rustup toolchain install $toolchain --component rustfmt --component clippy"

git fetch --quiet --tags origin
commit="$(git rev-parse origin/main)"
version="$(git show "$commit:bindings/python/pyproject.toml" | sed -n 's/^version = "\(.*\)"/\1/p')"
[ -n "$version" ] || fail "no version in bindings/python/pyproject.toml"
tag="v$version"
echo "$tag = $(git log -1 --format='%h %s' "$commit")"
[ -z "$(git ls-remote --tags origin "refs/tags/$tag")" ] || fail "$tag is already published"
git show "$commit:CHANGELOG.md" | grep -q "^## .*(\`$version\` on PyPI) — [0-9]" \
  || fail "CHANGELOG.md has no dated entry for $version"

copy="$(mktemp -d "${TMPDIR:-/tmp}/elitesql-release.XXXXXX")"
trap 'git worktree remove --force "$copy/src" 2>/dev/null || true; rmdir "$copy" 2>/dev/null || true' EXIT
git worktree add --quiet --detach "$copy/src" "$commit"
echo "testing on this Mac with Rust $toolchain; log: $copy.log"
if ! (cd "$copy/src" && PATH="$(dirname "$cargo_path"):$PATH" bash scripts/acceptance.sh) >"$copy.log" 2>&1; then
  tail -40 "$copy.log" >&2
  fail "the tests failed on this Mac"
fi
grep -q "^release: $toolchain\$" "$copy.log" || fail "the tests did not run with Rust $toolchain"

# Last: GitHub had all this time, and gets half an hour more if it needs it.
linux=
for _ in $(seq 60); do
  linux="$(gh run list --workflow acceptance.yml --commit "$commit" --event push --limit 1 \
    --json status,conclusion --jq '.[0] | "\(.status) \(.conclusion)"')" || linux="unknown"
  case "$linux" in completed*) break ;; esac
  sleep 30
done
[ "$linux" = "completed success" ] || fail "Acceptance on GitHub is '$linux' for this commit"

if [ "$publish" = 0 ]; then
  echo "$tag can be published"
  exit 0
fi
git tag "$tag" "$commit"
git push --quiet origin "refs/tags/$tag"
echo "$tag pushed; follow it with: gh run watch \$(gh run list -w Wheels -L 1 --json databaseId --jq '.[0].databaseId')"
