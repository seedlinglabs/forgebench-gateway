r"""Manage client keys in a local SQLite registry.

Run `%(prog)s --db /absolute/private/keys.db`
followed by one of these commands:

  create --client-id reports --model summary --operation /v1/chat/completions \
         --expires-at 1800000000 --out /absolute/private/reports.key
  list
  info --key-id ID
  block --key-id ID
  unblock --key-id ID
  rotate --key-id ID --out /absolute/private/reports-new.key
  update --key-id ID --model summary --operation /v1/chat/completions \
         --expires-at 1800000000
  revoke --key-id ID

Create initializes the registry if needed and prints the new key ID. Use that
ID for later commands. List and info return JSON with grants and block status.
Rotate preserves the ID, grants and block status. Revoke retires the key.

Create and update require a complete grant specification. Repeat --model and
--operation for exact model aliases and gateway paths. Use --no-models or
--no-operations for empty grants and --no-expiry for a key without an expiration.
--all-operations covers endpoints that allow wildcard grants. Compaction
requires --operation /v1/responses/compact. --expires-at takes
whole Unix seconds. Update preserves the client ID.

Create and rotate generate the credential and put it in a new mode-0600 file
at --out. Choose a trusted output directory and a new filename for each key.
"""

import argparse
from collections.abc import Iterator, Sequence
from contextlib import contextmanager
import json
import os
from pathlib import Path
import secrets
import sys
from unicodedata import normalize

from .client_keys import ClientAccess
from .sqlite_client_keys import KeyInfo, SQLiteClientKeys


class _CommandError(Exception):
    """An operator-facing error with no credential content."""


class _ArgumentParser(argparse.ArgumentParser):
    def error(self, message: str) -> None:
        # argparse includes unrecognized arguments and invalid values in errors.
        super().error("invalid arguments. Use --help for command usage.")


def _absolute_path(value: str) -> Path:
    path = Path(value)
    if not path.is_absolute():
        raise argparse.ArgumentTypeError("expected an absolute path")
    return path


def _grant_arguments(parser: argparse.ArgumentParser) -> None:
    models = parser.add_mutually_exclusive_group(required=True)
    models.add_argument(
        "--model", action="append", help="Exact model alias. Repeat for multiple aliases.",
    )
    models.add_argument("--no-models", action="store_true", help="Grant access to zero models.")

    operations = parser.add_mutually_exclusive_group(required=True)
    operations.add_argument(
        "--operation", action="append", help="Exact gateway path. Repeat for multiple paths.",
    )
    operations.add_argument("--no-operations", action="store_true", help="Deny access to every endpoint.")
    operations.add_argument("--all-operations", action="store_true", help="Grant all operations that allow wildcard access.")

    expiry = parser.add_mutually_exclusive_group(required=True)
    expiry.add_argument("--expires-at", type=int, help="Expiration in whole Unix seconds.")
    expiry.add_argument("--no-expiry", action="store_true", help="Set no expiration.")


def _parser() -> argparse.ArgumentParser:
    parser = _ArgumentParser(
        prog=f"python -m {__package__}.manage_keys",
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
        allow_abbrev=False,
    )
    parser.add_argument(
        "--db", required=True, type=_absolute_path, help="Absolute path to the private registry.",
    )
    commands = parser.add_subparsers(dest="command", required=True)

    create = commands.add_parser("create", help="Create a key and print its ID.", allow_abbrev=False)
    create.add_argument("--client-id", required=True)
    _grant_arguments(create)
    commands.add_parser("list", help="List registered keys.", allow_abbrev=False)

    for command, help_text in (
        ("info", "Show the grants and block status for a key."),
        ("block", "Suspend a key."),
        ("unblock", "Restore a suspended key."),
        ("rotate", "Replace a key's credential."),
        ("update", "Replace a key's grants and expiration."),
        ("revoke", "Retire a key."),
    ):
        subparser = commands.add_parser(command, help=help_text, allow_abbrev=False)
        subparser.add_argument("--key-id", required=True)
        if command == "rotate":
            _output_argument(subparser)
        if command == "update":
            _grant_arguments(subparser)
    _output_argument(create)
    return parser


def _output_argument(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("--out", required=True, type=_absolute_path, help="Absolute path for the new key file.")


def _access(args: argparse.Namespace, client_id: str) -> ClientAccess:
    try:
        return ClientAccess(
            client_id=client_id,
            models=frozenset(args.model or ()),
            operations=None if args.all_operations else frozenset(args.operation or ()),
            expires_at=args.expires_at,
        )
    except ValueError:
        raise _CommandError("Invalid client ID or grants.") from None


def _check_output_path(db: Path, output: Path) -> None:
    db = db.resolve()
    output = output.resolve()
    # SQLite can create or remove sidecars during a mutation. Protect their
    # names on filesystems with case-insensitive or normalization-aware lookup.
    db_name = normalize("NFC", db.name).casefold()
    output_name = normalize("NFC", output.name).casefold()
    reserved = {db_name + suffix for suffix in ("", "-wal", "-shm", "-journal")}
    if output_name in reserved and output.parent.samefile(db.parent):
        raise _CommandError("The key output path belongs to the SQLite registry.")


def _remove_output(directory_fd: int, name: str, created: os.stat_result) -> None:
    try:
        current = os.stat(name, dir_fd=directory_fd, follow_symlinks=False)
        if os.path.samestat(current, created):
            os.unlink(name, dir_fd=directory_fd)
    except FileNotFoundError:
        pass
    except OSError:
        raise _CommandError("Could not remove the key output file after failure.") from None


@contextmanager
def _key_output(path: Path) -> Iterator[str]:
    key = secrets.token_urlsafe(32)
    directory_fd = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        try:
            fd = os.open(
                path.name,
                os.O_WRONLY | os.O_CREAT | os.O_EXCL,
                0o600,
                dir_fd=directory_fd,
            )
        except FileExistsError:
            raise _CommandError("The key output file already exists.") from None

        created = None
        try:
            try:
                created = os.fstat(fd)
                os.fchmod(fd, 0o600)
                encoded = key.encode("ascii")
                if os.write(fd, encoded) != len(encoded):
                    raise _CommandError("Could not write the complete key output file.")
                os.fsync(fd)
            finally:
                os.close(fd)
            os.fsync(directory_fd)
        except BaseException:
            if created is not None:
                _remove_output(directory_fd, path.name, created)
            raise

        try:
            yield key
        except Exception:
            _remove_output(directory_fd, path.name, created)
            raise
        # An interruption during a transaction can leave its outcome unknown.
        # Preserve the file in that case so a committed key is recoverable.
    finally:
        os.close(directory_fd)


def _metadata(info: KeyInfo) -> dict:
    access = info.access
    return {
        "key_id": info.key_id,
        "client_id": access.client_id,
        "models": sorted(access.models),
        "operations": None if access.operations is None else sorted(access.operations),
        "expires_at": access.expires_at,
        "blocked": info.blocked,
    }


def _require_key(found: bool) -> None:
    if not found:
        raise _CommandError("Unknown key ID.")


def _run(args: argparse.Namespace) -> None:
    db = args.db
    if args.command != "create" and not db.is_file():
        raise _CommandError("The registry file does not exist.")

    if args.command in {"create", "rotate"}:
        _check_output_path(db, args.out)
        if args.command == "create":
            access = _access(args, args.client_id)
            with _key_output(args.out) as key:
                key_id = SQLiteClientKeys(db).register(key, access)
            print(key_id)
        else:
            with _key_output(args.out) as key:
                _require_key(SQLiteClientKeys(db, create=False).rotate_id(args.key_id, key))
        return

    registry = SQLiteClientKeys(db, create=False)
    if args.command == "list":
        print(json.dumps([_metadata(info) for info in registry.keys()]))
        return
    if args.command in {"block", "unblock"}:
        _require_key(registry.set_blocked(args.key_id, args.command == "block"))
        return
    if args.command == "revoke":
        _require_key(registry.revoke_id(args.key_id))
        return

    info = registry.describe(args.key_id)
    if info is None:
        raise _CommandError("Unknown key ID.")
    if args.command == "info":
        print(json.dumps(_metadata(info)))
    elif args.command == "update":
        _require_key(registry.update(args.key_id, _access(args, info.access.client_id)))


def main(argv: Sequence[str] | None = None) -> int:
    args = _parser().parse_args(argv)
    try:
        _run(args)
    except _CommandError as exc:
        print(f"manage_keys: {exc}", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        print("manage_keys: Interrupted.", file=sys.stderr)
        return 130
    except Exception:
        # Registry and filesystem exceptions can include their input values.
        print(f"manage_keys: {args.command} failed.", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
