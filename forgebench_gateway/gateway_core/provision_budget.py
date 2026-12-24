"""Create a new standalone ledger offline and print the policy's budget_ledger_id."""

import argparse
import sqlite3
import sys

from .budget_policy import provision_budget_db
from .policy import _absolute_path, _private_directory


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(prog=f"python -m {__spec__.name}", description=__doc__, allow_abbrev=False)
    parser.add_argument("--db", required=True, help="New absolute path in a private state directory")
    args = parser.parse_args(argv)
    try:
        path = _absolute_path(args.db, "budget_db")
        _private_directory(path.parent)
        ledger_id = provision_budget_db(path)
    except (ValueError, OSError, sqlite3.Error):
        print("Cannot provision budget. Check the private directory and existing state.", file=sys.stderr)
        return 1
    print(ledger_id)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
