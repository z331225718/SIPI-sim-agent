"""Tests for the tracked-release-binary route parity gate.

The parity test at the end is the D4 guard: it compares the tracked
``bin/sipi.exe`` against a default-feature source build. It is expected to fail
while the tracked artifact is older/differently configured than the checkout,
which is exactly the drift the gate exists to surface.
"""

from __future__ import annotations

import json
import os
import shutil
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT / "tools") not in sys.path:
    sys.path.insert(0, str(ROOT / "tools"))

import verify_tracked_release_binary_routes as GATE


def envelope(routes, availability="available"):
    return {
        "schema": GATE.ENVELOPE_SCHEMA,
        "protocol": 1,
        "command": "commands",
        "request_id": None,
        "status": "ok",
        "result": {
            "schema": GATE.MANIFEST_SCHEMA,
            "commands": [
                {
                    "id": ".".join(route),
                    "route": list(route),
                    "availability": availability,
                    "transport": "none",
                    "request_schema": None,
                    "response_schema": None,
                    "unavailable_reason": None,
                    "nonclaim": "test",
                }
                for route in routes
            ],
        },
        "diagnostic_count": 0,
    }


class ManifestRouteTests(unittest.TestCase):
    def test_available_routes_are_collected_and_unavailable_are_ignored(self):
        payload = envelope([("version",), ("channel", "run")])
        payload["result"]["commands"].append({
            "id": "ami.run",
            "route": ["ami", "run"],
            "availability": "unavailable",
            "transport": "none",
            "request_schema": None,
            "response_schema": None,
            "unavailable_reason": "feature_gate",
            "nonclaim": "test",
        })
        self.assertEqual(
            GATE.manifest_routes(payload),
            {("version",), ("channel", "run")},
        )

    def test_a_non_manifest_payload_is_rejected_instead_of_read_as_empty(self):
        for payload in (
            {"schema": "other", "status": "ok", "result": {}},
            {"schema": GATE.ENVELOPE_SCHEMA, "status": "failed", "result": None},
            {"schema": GATE.ENVELOPE_SCHEMA, "status": "ok", "result": {"schema": "other"}},
            {"schema": GATE.ENVELOPE_SCHEMA, "status": "ok", "result": {"schema": GATE.MANIFEST_SCHEMA}},
        ):
            with self.assertRaises(GATE.RouteParityError):
                GATE.manifest_routes(payload)

    def test_drift_is_reported_in_both_directions(self):
        drift = GATE.compare(
            [("version",), ("channel", "simulate"), ("ami", "run")],
            [("version",), ("channel", "run")],
        )
        self.assertEqual(drift["only_in_tracked_binary"], [["ami", "run"], ["channel", "simulate"]])
        self.assertEqual(drift["only_in_source_build"], [["channel", "run"]])

    def test_equal_route_sets_are_not_drift(self):
        routes = [("version",), ("channel", "run")]
        self.assertEqual(
            GATE.compare(routes, routes),
            {"only_in_tracked_binary": [], "only_in_source_build": []},
        )


class TrackedBinaryParityTest(unittest.TestCase):
    """D4 guard: the tracked exe must match the default-feature source build.

    Building the comparison binary is opt-in via ``SIPI_TRACKED_BINARY_PARITY=1``
    because the default Python test gate has no Rust toolchain. The CI job that
    owns the release artifact sets it (see the ``native-cli-source-smoke`` job).
    """

    @classmethod
    def setUpClass(cls):
        cls.tracked = ROOT / GATE.TRACKED_BINARY
        if not cls.tracked.is_file():
            raise unittest.SkipTest("tracked bin/sipi.exe is not present")
        if os.environ.get("SIPI_TRACKED_BINARY_PARITY") != "1":
            raise unittest.SkipTest("set SIPI_TRACKED_BINARY_PARITY=1 to compare against a source build")
        if shutil.which("cargo") is None:
            raise unittest.SkipTest("cargo is required to build the comparison binary")
        cls.source_binary = GATE.build_source_binary(ROOT)

    def test_tracked_binary_available_routes_match_the_source_build(self):
        tracked = GATE.read_routes(self.tracked)
        source = GATE.read_routes(self.source_binary)
        drift = GATE.compare(tracked, source)
        self.assertEqual(
            drift,
            {"only_in_tracked_binary": [], "only_in_source_build": []},
            "the tracked bin/sipi.exe and the default-feature source build disagree: "
            + json.dumps(drift, sort_keys=True)
            + "; rebuild bin/sipi.exe from the locked toolchain with the default "
            "composition (or correct the product-boundary release-binary claim) "
            "instead of shipping an artifact that advertises other routes",
        )


if __name__ == "__main__":
    unittest.main()
