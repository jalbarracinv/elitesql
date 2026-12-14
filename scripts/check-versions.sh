#!/usr/bin/env bash
# Every published artifact must carry the same version: the Rust workspace,
# the PyO3 crate (outside the workspace, so it cannot inherit it), the Python
# package (PEP 440 spelling) and the Node client.
set -euo pipefail
cd "$(dirname "$0")/.."

field() { sed -n "s/^version *= *\"\(.*\)\"/\1/p" "$1" | head -1; }
workspace="$(field Cargo.toml)"
pyo3="$(field crates/elitesql-py/Cargo.toml)"
python="$(field bindings/python/pyproject.toml)"
node="$(sed -n 's/^ *"version": *"\(.*\)".*/\1/p' bindings/node/package.json | head -1)"
python_module="$(sed -n 's/^__version__ = "\(.*\)"/\1/p' bindings/python/elitesql/__init__.py | head -1)"

# 0.2.0-beta.1 -> 0.2.0b1, 0.2.0-rc.2 -> 0.2.0rc2, 0.2.0-alpha.3 -> 0.2.0a3
pep440="$(printf '%s' "$workspace" | sed -e 's/-alpha\./a/' -e 's/-beta\./b/' -e 's/-rc\./rc/')"

status=0
[ "$pyo3" = "$workspace" ] || { echo "crates/elitesql-py: $pyo3 != workspace $workspace" >&2; status=1; }
[ "$node" = "$workspace" ] || { echo "bindings/node: $node != workspace $workspace" >&2; status=1; }
[ "$python" = "$pep440" ] || { echo "bindings/python: $python != $pep440 (workspace $workspace)" >&2; status=1; }
[ "$python_module" = "$pep440" ] || { echo "elitesql.__version__: $python_module != $pep440" >&2; status=1; }
[ "$status" -eq 0 ] && echo "versions consistent: $workspace ($pep440)"
exit "$status"
