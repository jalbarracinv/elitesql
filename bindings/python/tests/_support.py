"""Shared helpers for the Python binding tests."""

import os
import unittest


def strict() -> bool:
    """True when missing build artifacts must fail the suite, not skip it.

    `scripts/acceptance.sh` and CI set ``ELITESQL_REQUIRE_NATIVE=1`` so the
    native PyO3 path, which production uses, can never silently go untested.
    """
    return os.environ.get("ELITESQL_REQUIRE_NATIVE") == "1"


def require(test: unittest.TestCase, available: bool, reason: str) -> None:
    if available:
        return
    if strict():
        test.fail(f"{reason} (ELITESQL_REQUIRE_NATIVE=1)")
    test.skipTest(reason)
