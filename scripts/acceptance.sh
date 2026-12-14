#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

git rev-parse HEAD
rustc -Vv
node --version
python3 --version
bash scripts/check-versions.sh
cargo fmt --all -- --check
(cd crates/elitesql-py && cargo fmt -- --check)
cargo clippy --workspace --all-targets --locked -- -D warnings
(cd crates/elitesql-py && PYO3_PYTHON=python3 cargo clippy --all-targets --locked -- -D warnings)
cargo clippy --workspace --all-targets --locked --features elitesql-core/fault-injection,elitesql-cli/fault-injection -- -D warnings
cargo test --workspace --locked
cargo test --locked -p elitesql-core --features fault-injection --test fault_crash
cargo test --locked -p elitesql-cli --features fault-injection --test serve_robustness
cargo build --workspace --locked

# The native PyO3 extension is the path production uses: build it, and make
# the Python suite fail (not skip) if it, the C library or the CLI is missing.
bash scripts/build-native-ext.sh
export ELITESQL_REQUIRE_NATIVE=1
python3 -m unittest discover -s bindings/python/tests
# The ctypes fallback (Python 3.9/3.10, or ELITESQL_USE_CTYPES=1) must stay at parity.
# Pin the library just built: the loader prefers target/release, and a stale
# release build of the same version would otherwise be tested instead.
case "$(uname -s)" in
  Darwin) ffi_lib="$PWD/target/debug/libelitesql.dylib" ;;
  *) ffi_lib="$PWD/target/debug/libelitesql.so" ;;
esac
ELITESQL_LIB="$ffi_lib" ELITESQL_USE_CTYPES=1 python3 -m unittest discover -s bindings/python/tests
unset ELITESQL_REQUIRE_NATIVE
python3 -m unittest discover -s examples/saas_simulation/tests
node bindings/node/test.js
node bindings/node/test-integration.js

# Exercise external sort with a descriptor ceiling below the number of runs.
(
  ulimit -n 128
  cargo test --locked -p elitesql-core --test query_memory order_by_spills_under_a_tiny_budget_and_cleans_up
)
