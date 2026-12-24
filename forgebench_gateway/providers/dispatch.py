"""Compose provider requests separately from the network send and credential lookup."""

from __future__ import annotations

from dataclasses import dataclass


@dataclass(frozen=True, slots=True, repr=False)
class Dispatch:
    """An encoded provider request. Bind the live credential only at dispatch."""

    url: str
    headers: tuple[tuple[str, str], ...]
    content: bytes
    model: str | None
    pin: str | None = None


class Composed:
    """Keep prepared bytes for the first attempt on one target.

    Consume the slot even on a miss. Retries and fallbacks must compose their
    own request and cannot retain the previous payload for a stream's lifetime.
    """

    __slots__ = ("_target", "_dispatch")

    def __init__(self) -> None:
        self._target: object = None
        self._dispatch: Dispatch | None = None

    def put(self, target: object, dispatch: Dispatch | None) -> None:
        self._target, self._dispatch = target, dispatch

    def take(self, target: object) -> Dispatch | None:
        found = self._dispatch if self._target == target else None
        self._target = self._dispatch = None
        return found
