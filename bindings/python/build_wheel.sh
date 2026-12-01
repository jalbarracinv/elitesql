#!/usr/bin/env bash
# Build a self-contained platform wheel of the Python binding containing:
#   - `_native.abi3.so`: native PyO3 extension (Python 3.11+, zero-JSON + float32 buffer protocol)
#   - `libelitesql.{dylib,so}`: C ABI fallback (Python 3.9/3.10 or ELITESQL_USE_CTYPES=1)
#   - `bin/elitesql`: CLI and `elitesql serve` sidecar binary (no Rust required at runtime)
#
#   bash bindings/python/build_wheel.sh            # builds all three artifacts
#   ELITESQL_LIB=/path/libelitesql.so ELITESQL_PY_EXT=/path/_native.abi3.so \
#     ELITESQL_BIN=/path/elitesql bash bindings/python/build_wheel.sh
#   ELITESQL_WHEEL_PLATFORM=manylinux_2_28_x86_64 bash bindings/python/build_wheel.sh
#
# Output: bindings/python/dist/elitesql-<version>-py3-none-<platform>.whl
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
python="${PYTHON:-python3}"

case "$(uname -s)" in
  Darwin)
    lib_name=libelitesql.dylib
    py_cdylib=lib_native.dylib
    ;;
  Linux)
    lib_name=libelitesql.so
    py_cdylib=lib_native.so
    ;;
  *)
    echo "unsupported platform: $(uname -s)" >&2
    exit 1
    ;;
esac

if [ -z "${ELITESQL_LIB:-}" ] || [ -z "${ELITESQL_BIN:-}" ]; then
  (cd "$repo" && cargo build --release --locked -p elitesql-ffi -p elitesql-cli)
  ELITESQL_LIB="${ELITESQL_LIB:-$repo/target/release/$lib_name}"
  ELITESQL_BIN="${ELITESQL_BIN:-$repo/target/release/elitesql}"
fi
test -f "$ELITESQL_LIB" || { echo "missing $ELITESQL_LIB" >&2; exit 1; }
test -f "$ELITESQL_BIN" || { echo "missing $ELITESQL_BIN" >&2; exit 1; }

if [ -z "${ELITESQL_PY_EXT:-}" ]; then
  (cd "$repo/crates/elitesql-py" && PYO3_PYTHON="$python" cargo build --release)
  ELITESQL_PY_EXT="$repo/crates/elitesql-py/target/release/$py_cdylib"
fi
test -f "$ELITESQL_PY_EXT" || { echo "missing $ELITESQL_PY_EXT" >&2; exit 1; }

if [ -z "${ELITESQL_WHEEL_PLATFORM:-}" ]; then
  case "$(uname -s)" in
    Darwin)
      arch="$(uname -m)"
      [ "$arch" = arm64 ] && ELITESQL_WHEEL_PLATFORM=macosx_11_0_arm64 || ELITESQL_WHEEL_PLATFORM=macosx_10_15_x86_64 ;;
    Linux)
      ELITESQL_WHEEL_PLATFORM="linux_$(uname -m)" ;;
  esac
fi

package="$here/elitesql"
had_native=0
[ -f "$package/_native.abi3.so" ] && had_native=1

cp "$ELITESQL_LIB" "$package/$lib_name"
cp "$ELITESQL_PY_EXT" "$package/_native.abi3.so"
mkdir -p "$package/bin"
cp "$ELITESQL_BIN" "$package/bin/elitesql"
chmod +x "$package/bin/elitesql"

cleanup() {
  rm -f "$package/$lib_name"
  rm -rf "$package/bin"
  if [ "$had_native" -eq 0 ]; then
    rm -f "$package/_native.abi3.so"
  fi
}
trap cleanup EXIT

rm -rf "$here/dist" "$here/build"
(cd "$here" && "$python" -m build --wheel --outdir dist >/dev/null)
pure="$(ls "$here"/dist/elitesql-*-py3-none-any.whl)"
(cd "$here/dist" && "$python" -m wheel tags --remove --platform-tag "$ELITESQL_WHEEL_PLATFORM" "$(basename "$pure")" >/dev/null)
rm -rf "$here/build"
ls -lh "$here"/dist/*.whl
