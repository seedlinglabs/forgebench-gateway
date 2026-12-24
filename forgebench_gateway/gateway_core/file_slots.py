"""Single-host concurrency for small limits on local Linux/macOS filesystems.

Use one private, pre-existing directory per gateway, shared by all workers.
Never replace or unlink files while workers run. To change caps, stop all
workers and use a fresh directory. Fork workers before serving requests:
a fork during a request can inherit the descriptor and prolong its lock.
Only the OS lock denotes occupancy. Empty files need no crash recovery.
"""

import json
import os
import sys
from collections.abc import Callable, Mapping
from functools import partial
from hashlib import sha256
from pathlib import Path
from tempfile import NamedTemporaryFile

from .errors import ConfigurationError


def _publish(path: Path, value: bytes) -> None:
    # Publish complete immutable state even on concurrent startup.
    with NamedTemporaryFile(dir=path.parent) as temporary:
        temporary.write(value)
        temporary.flush()
        try:
            os.link(temporary.name, path)
        except FileExistsError:
            if path.read_bytes() != value:
                raise ConfigurationError(
                    "Concurrency differs from persisted caps. Restore the previous policy or stop all "
                    "workers before using a fresh concurrency directory."
                )


def bind_slot_policy(
    directory: Path,
    clients: Mapping[str, "FileSlots"] | None,
    teams: Mapping[str, "FileSlots"] | None,
    membership: dict[str, str],
) -> None:
    # Per-ID caps alone cannot detect dropped scopes or reassigned members.
    # Persist only a digest, keeping identities out of the slot directory.
    def caps(slots):
        return None if slots is None else {key: slot.count for key, slot in slots.items()}

    policy = [caps(clients), caps(teams), membership if teams is not None else None]
    encoded = json.dumps(policy, sort_keys=True, separators=(",", ":")).encode()
    _publish(directory / "concurrency.policy", sha256(encoded).digest())


class FileSlots:
    def __init__(self, directory: Path, client_id: str, count: int, *, team: bool = False):
        if sys.platform not in ("linux", "darwin"):
            raise ValueError("Shared concurrency requires Linux or macOS")
        if not directory.is_absolute() or not directory.is_dir():
            raise ValueError("Expected an existing absolute concurrency directory")
        info = directory.stat()
        if info.st_uid != os.geteuid() or info.st_mode & 0o077:
            raise ValueError("Use a private concurrency directory (0700)")
        # Preserve existing client lock names and isolate equal team/client IDs.
        prefix = "team-" if team else ""
        self.prefix = directory / (prefix + sha256(client_id.encode()).hexdigest())
        self.count = count
        _publish(self.prefix.with_suffix(".cap"), str(count).encode())

    def try_acquire(self) -> Callable[[], None] | None:
        import fcntl

        # Separate opens contend even within one worker. Never wait for a slot.
        for index in range(self.count):
            path = self.prefix.with_suffix(f".{index}.lock")
            fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                os.close(fd)
                continue
            except BaseException:
                os.close(fd)
                raise
            return partial(os.close, fd)
        return None
