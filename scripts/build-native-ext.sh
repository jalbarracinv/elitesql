#!/usr/bin/env bash
# Build the PyO3 extension (crates/elitesql-py, outside the workspace) and
# place it where the in-tree Python package imports it from, so the Python
# test suite exercises the native path that production uses.
#
#   bash scripts/build-native-ext.sh            # debug build
#   PROFILE=release bash scripts/build-native-ext.sh
set -euo pipefail
repo="$(cd "$(dirname "$0")/.." && pwd)"
python="${PYTHON:-python3}"
profile="${PROFILE:-debug}"

case "$(uname -s)" in
  Darwin) cdylib=lib_native.dylib ;;
  Linux) cdylib=lib_native.so ;;
  *) echo "unsupported platform: $(uname -s)" >&2; exit 1 ;;
esac

flags=(--locked)
[ "$profile" = release ] && flags+=(--release)
(cd "$repo/crates/elitesql-py" && PYO3_PYTHON="$python" cargo build "${flags[@]}")
cp "$repo/crates/elitesql-py/target/$profile/$cdylib" \
  "$repo/bindings/python/elitesql/_native.abi3.so"
