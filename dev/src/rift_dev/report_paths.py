"""Find the base directory for test reports and instrumented builds."""

from __future__ import annotations

import json
import os
import shutil
from collections.abc import Mapping
from pathlib import Path

from rift_dev.commands import REPOSITORY, CargoCommand

REPORT_DIRECTORY_ENV = "RIFT_TEST_REPORT_DIRECTORY"


def output_directory(
    environment: Mapping[str, str] | None = None, *, allow_missing_cargo: bool = False
) -> Path:
    """Return the explicit report root or Cargo's configured target directory."""
    source = os.environ if environment is None else environment
    if configured := source.get(REPORT_DIRECTORY_ENV):
        return REPOSITORY / configured
    if allow_missing_cargo and shutil.which("cargo", path=source.get("PATH")) is None:
        return REPOSITORY / "target"
    metadata = json.loads(
        CargoCommand("metadata", "--no-deps", "--format-version", "1", "--locked")
        .with_environment(source)
        .output()
    )
    return Path(metadata["target_directory"])
