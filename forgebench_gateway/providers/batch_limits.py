"""Limits for the standalone batch routes."""

import os
from collections.abc import Mapping
from dataclasses import dataclass


@dataclass(frozen=True)
class BatchLimits:
    file_max_bytes: int
    max_lines: int

    @classmethod
    def from_env(cls, environ: Mapping[str, str] | None = None) -> "BatchLimits":
        if environ is None:
            environ = os.environ
        return cls(
            file_max_bytes=_positive_int(
                environ, "BATCH_FILE_MAX_BYTES", DEFAULT_LIMITS.file_max_bytes
            ),
            max_lines=_positive_int(environ, "BATCH_MAX_LINES", DEFAULT_LIMITS.max_lines),
        )


DEFAULT_LIMITS = BatchLimits(file_max_bytes=50 * 1024 * 1024, max_lines=50_000)


def _positive_int(environ: Mapping[str, str], name: str, default: int) -> int:
    raw = environ.get(name)
    if raw is None:
        return default
    try:
        value = int(raw)
    except ValueError:
        value = 0
    if value <= 0:
        raise ValueError(f"{name} must be a positive integer")
    return value
