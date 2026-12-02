"""Verify the tracked ``bin/sipi.exe`` advertises the same routes as the source build.

The tracked out-of-the-box executable is declared by the ``release-binary``
product-boundary rule as the default MIT composition only (no opt-in direct-port
feature). Its ``commands --json`` available route set is therefore a product
statement: when the source manifest gains or loses a route, or the tracked binary
is rebuilt under a different feature set, callers see a capability surface that
no longer matches the checkout. This gate turns that silent drift into an
explicit failure instead of letting a stale artifact ship.

The gate never rebuilds or replaces the tracked binary; it only reads it.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any, Callable, Iterable, Sequence

ROOT = Path(__file__).resolve().parents[1]
SCHEMA = "sipi.tracked-release-binary-routes.v1"
MANIFEST_SCHEMA = "sipi.command-manifest.v1"
ENVELOPE_SCHEMA = "sipi.cli.response.v1"
TRACKED_BINARY = Path("bin") / "sipi.exe"
# The gate builds its own default-feature CLI so it never mistakes an opt-in
# feature build in the shared `target/` directory for the product composition.
PARITY_TARGET_DIR = Path("target") / "release-binary-parity"
# Candidates for a default-feature source build, most specific first.
SOURCE_BINARY_CANDIDATES = (
    PARITY_TARGET_DIR / "debug" / "sipi.exe",
    PARITY_TARGET_DIR / "release" / "sipi.exe",
)

Route = tuple[str, ...]
Runner = Callable[..., Any]


class RouteParityError(RuntimeError):
    pass


def manifest_routes(payload: dict[str, Any]) -> set[Route]:
    """Available routes from one ``commands --json`` response envelope."""
    if payload.get("schema") != ENVELOPE_SCHEMA:
        raise RouteParityError("envelope_schema_mismatch")
    if payload.get("status") != "ok":
        raise RouteParityError("envelope_status_not_ok")
    result = payload.get("result")
    if not isinstance(result, dict) or result.get("schema") != MANIFEST_SCHEMA:
        raise RouteParityError("command_manifest_schema_mismatch")
    commands = result.get("commands")
    if not isinstance(commands, list):
        raise RouteParityError("command_manifest_commands_missing")
    routes: set[Route] = set()
    for command in commands:
        if not isinstance(command, dict):
            raise RouteParityError("command_descriptor_not_mapping")
        if command.get("availability") != "available":
            continue
        route = command.get("route")
        if not isinstance(route, list) or not route or not all(
            isinstance(token, str) for token in route
        ):
            raise RouteParityError("command_descriptor_route_invalid")
        routes.add(tuple(route))
    return routes


def compare(tracked: Iterable[Route], source: Iterable[Route]) -> dict[str, list[list[str]]]:
    """Route-level drift, split by direction so the report says what to rebuild."""
    tracked_set = set(tracked)
    source_set = set(source)
    return {
        "only_in_tracked_binary": [list(route) for route in sorted(tracked_set - source_set)],
        "only_in_source_build": [list(route) for route in sorted(source_set - tracked_set)],
    }


def read_routes(executable: Path, runner: Runner = subprocess.run) -> set[Route]:
    completed = runner(
        [str(executable), "commands", "--json"],
        capture_output=True,
        text=True,
        timeout=120,
    )
    if completed.returncode != 0:
        raise RouteParityError(f"commands_json_failed:{completed.returncode}")
    try:
        payload = json.loads(completed.stdout)
    except json.JSONDecodeError as error:
        raise RouteParityError("commands_json_not_json") from error
    return manifest_routes(payload)


def locate_source_binary(root: Path, explicit: Path | None = None) -> Path:
    if explicit is not None:
        if not explicit.is_file():
            raise RouteParityError(f"source_binary_missing:{explicit}")
        return explicit
    override = os.environ.get("SIPI_SOURCE_BINARY")
    if override:
        candidate = Path(override)
        if not candidate.is_file():
            raise RouteParityError(f"source_binary_missing:{candidate}")
        return candidate
    for relative in SOURCE_BINARY_CANDIDATES:
        candidate = root / relative
        if candidate.is_file():
            return candidate
    raise RouteParityError("source_binary_not_built")


def build_source_binary(root: Path = ROOT, runner: Runner = subprocess.run) -> Path:
    """Build the default-feature CLI, then return its executable.

    The gate compares the tracked artifact against the *default* composition,
    which is what the product-boundary rule claims the tracked binary is.
    """
    cargo = shutil.which("cargo")
    if cargo is None:
        raise RouteParityError("cargo_unavailable")
    completed = runner(
        [
            cargo,
            "build",
            "--locked",
            "-p",
            "sipi-cli",
            "--bin",
            "sipi",
            "--target-dir",
            str(root / PARITY_TARGET_DIR),
        ],
        cwd=root,
        capture_output=True,
        text=True,
        timeout=1800,
    )
    if completed.returncode != 0:
        raise RouteParityError(f"source_build_failed:{completed.returncode}")
    return locate_source_binary(root)


def validate(root: Path = ROOT, source_binary: Path | None = None) -> dict[str, Any]:
    tracked_binary = root / TRACKED_BINARY
    if not tracked_binary.is_file():
        raise RouteParityError("tracked_binary_missing")
    tracked = read_routes(tracked_binary)
    source_path = locate_source_binary(root, source_binary)
    source = read_routes(source_path)
    drift = compare(tracked, source)
    return {
        "valid": not drift["only_in_tracked_binary"] and not drift["only_in_source_build"],
        "tracked_binary": TRACKED_BINARY.as_posix(),
        "source_binary": source_path.relative_to(root).as_posix()
        if source_path.is_relative_to(root)
        else str(source_path),
        "tracked_available_routes": len(tracked),
        "source_available_routes": len(source),
        "drift": drift,
    }


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-binary", type=Path, default=None)
    parser.add_argument("--build", action="store_true", help="build the default-feature CLI first")
    arguments = parser.parse_args(argv)
    try:
        source_binary = arguments.source_binary
        if arguments.build and source_binary is None:
            source_binary = build_source_binary(ROOT)
        result = validate(ROOT, source_binary)
    except RouteParityError as error:
        print(json.dumps({"schema": SCHEMA, "valid": False, "reason": str(error)}, sort_keys=True))
        return 2
    print(json.dumps({"schema": SCHEMA, **result}, sort_keys=True))
    return 0 if result["valid"] else 1


if __name__ == "__main__":
    sys.exit(main())
