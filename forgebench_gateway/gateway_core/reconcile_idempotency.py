"""Offline inspection only. Stop every worker and back up the database first.

For inspect, pipe {"path":"/absolute/replay.db"} on stdin.

Active claims have an owner and no expiry. Uncertain markers have no owner
and are reported only until expiry. Row numbers are local to this snapshot
and can be reused. Neither state proves whether a request was sent or billed.
Verify provider and billing records independently. This tool cannot settle
claims. Use a cleanly closed database without journal or WAL sidecars.
"""

import os
import sqlite3
import stat
import sys
import time
from contextlib import closing
from pathlib import Path

from .reconcile_budget import _run_cli


def _inspect(path):
    path = Path(path)
    if not path.is_absolute():
        raise ValueError
    for info, check in ((path.parent.stat(), stat.S_ISDIR), (path.lstat(), stat.S_ISREG)):
        if not check(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o077:
            raise ValueError

    # Immutable reads skip recovery and locking. Refuse potentially stale snapshots.
    for suffix in ("-journal", "-wal", "-shm"):
        try:
            Path(str(path) + suffix).lstat()
        except FileNotFoundError:
            continue
        raise ValueError

    uri = path.as_uri() + "?mode=ro&immutable=1"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        db.execute("PRAGMA query_only=ON")
        db.execute("PRAGMA trusted_schema=OFF")
        db.execute("BEGIN")
        if db.execute("PRAGMA user_version").fetchone() != (1,):
            raise ValueError
        if db.execute(
            "SELECT occupied = (SELECT count(*) FROM replay) FROM replay_config WHERE id=1"
        ).fetchone() != (1,):
            raise ValueError
        result = {"active": 0, "uncertain": 0, "claims": []}
        rows = db.execute("""
            SELECT rowid, owner IS NOT NULL, expires IS NULL, status IS NULL
            FROM replay WHERE expires IS NULL OR expires > ? ORDER BY rowid
        """, (time.time(),))
        for row, owned, permanent, unresolved in rows:
            if type(row) is not int or owned != permanent or (owned and not unresolved):
                raise ValueError
            if unresolved:
                state = "active" if owned else "uncertain"
                result[state] += 1
                result["claims"].append({"rowid": row, "status": state})
        return result


def _inspect_request(action, data):
    if data.keys() != {"path"}:
        raise ValueError
    return _inspect(data["path"])


def main():
    return _run_cli(_inspect_request, __spec__.name, __doc__, actions=("inspect",))


if __name__ == "__main__":
    sys.exit(main())
