"""Entry point for ``python -m elitesql`` and the ``elitesql`` console script.

Executes the bundled ``elitesql`` binary shipped inside the wheel (or falls
back to ``target/release/elitesql`` / ``target/debug/elitesql`` in a source
checkout, or ``elitesql`` on ``PATH``).
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Iterable, Optional


def _binary_name() -> str:
    return "elitesql.exe" if os.name == "nt" else "elitesql"


def _candidate_binaries() -> Iterable[Path]:
    env = os.environ.get("ELITESQL_BIN")
    if env:
        yield Path(env)
    name = _binary_name()
    here = Path(__file__).resolve()
    yield here.parent / "bin" / name
    for base in here.parents:
        yield base / "target" / "release" / name
        yield base / "target" / "debug" / name
        if (base / "Cargo.toml").exists():
            break
    found = shutil.which(name)
    if found:
        p = Path(found).resolve()
        # Avoid recursing into this Python console script itself.
        if p != Path(sys.argv[0]).resolve():
            yield p


def find_cli_binary() -> Optional[Path]:
    for candidate in _candidate_binaries():
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    return None


def main(argv: Optional[list[str]] = None) -> int:
    binary = find_cli_binary()
    if binary is None:
        print(
            "elitesql: native CLI binary not found. Install a platform wheel, "
            "build with `cargo build --release -p elitesql-cli`, or set ELITESQL_BIN.",
            file=sys.stderr,
        )
        return 127
    args = sys.argv[1:] if argv is None else list(argv)
    if os.name != "nt" and argv is None:
        os.execv(str(binary), [str(binary), *args])
    completed = subprocess.run([str(binary), *args], check=False)
    return int(completed.returncode)


if __name__ == "__main__":
    raise SystemExit(main())
