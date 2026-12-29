from __future__ import annotations

from dataclasses import asdict, dataclass


STATUSES = ("pass", "fail", "blocked")


@dataclass(frozen=True, slots=True)
class Cell:
    client: str
    scenario: str
    build: str
    mode: str
    status: str
    detail: str

    def __post_init__(self) -> None:
        if self.status not in STATUSES:
            raise ValueError(f"unknown status {self.status}")


def passed(client: str, scenario: str, build: str, mode: str, detail: str) -> Cell:
    return Cell(client, scenario, build, mode, "pass", detail)


def failed(client: str, scenario: str, build: str, mode: str, detail: str) -> Cell:
    return Cell(client, scenario, build, mode, "fail", detail)


def blocked(client: str, scenario: str, build: str, mode: str, detail: str) -> Cell:
    return Cell(client, scenario, build, mode, "blocked", detail)


def as_rows(cells: list[Cell]) -> list[dict]:
    return [asdict(cell) for cell in cells]
