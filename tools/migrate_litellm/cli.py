"""Convert a LiteLLM proxy config.yaml into starter config for ForgeBench Gateway.

Without --out, print the report and write nothing. With --out, write
gateway.env and MIGRATION.md into a new directory. Unmapped required controls
block the conversion unless you pass --allow-unmapped. The output never
contains secret values or prices.
"""

import argparse
import os
import shlex
import shutil
import sys
import tempfile
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from itertools import groupby
from pathlib import Path

from .assembly import SCHEMA, Assembly, GatewayConfig, KeySlot, PoolRoute, assemble
from .ledger import (
    MAX_BYTES, EnvRef, Finding, LiteralRef, MigrationError, OtherAuth, Status, open_ledger,
)

__all__ = ["migrate", "main", "Outcome", "Finding", "Status", "MigrationError"]

_OTHER_AUTH = {
    "aws": "Create an Amazon Bedrock API key. The gateway does not use AWS SigV4 credentials.",
    "gcp": "Supply an OAuth access token and replace it before it expires. "
           "The gateway does not read service account credentials.",
    "azure": "Supply an Azure API key. The gateway does not use Microsoft Entra credentials.",
}
_KEY_ATTRIBUTES = (
    ("key_alias or user_id", "--client-id"),
    ("models", "--model, once for each exact alias"),
    ("allowed_routes", "--operation, once for each path"),
    ("expires", "--expires-at in whole Unix seconds"),
    ("rpm_limit, tpm_limit", "client_limits"),
    ("model_rpm_limit, model_tpm_limit", "client_model_limits"),
    ("max_parallel_requests", "client_concurrency"),
    ("team_id", "client_teams"),
    ("max_budget, budget_duration", "client_budgets, see the budget worksheet"),
)
_DAILY_OR_MONTHLY = frozenset({"1d", "24h", "1mo"})


@dataclass(frozen=True, slots=True)
class Outcome:
    findings: tuple[Finding, ...]
    aliases: tuple[str, ...]
    report: str
    accepted: bool
    written: Path | None

    @property
    def unmapped(self) -> tuple[Finding, ...]:
        return tuple(f for f in self.findings if f.status in (Status.ADVISORY, Status.REQUIRED))


def migrate(text: str, out: str | os.PathLike | None = None, allow_unmapped: bool = False) -> Outcome:
    """Convert LiteLLM config text. Write files only when accepted and out is set."""
    ledger = open_ledger(text, SCHEMA)
    assembly = assemble(ledger)
    required = any(f.status is Status.REQUIRED for f in assembly.findings)
    accepted = assembly.config is not None and (allow_unmapped or not required)
    report = _render_report(assembly, accepted)
    files = {"MIGRATION.md": report}
    if assembly.config is not None:
        files["gateway.env"] = _render_env(assembly.config)
    ledger.forbid_secrets([*files.values(), *(f"{f.path} {f.detail}" for f in assembly.findings)])
    written = _publish(Path(out), files) if accepted and out is not None else None
    aliases = tuple(assembly.config.routes) if assembly.config else ()
    return Outcome(assembly.findings, aliases, report, accepted, written)


def _render_env(config: GatewayConfig) -> str:
    lines = ["# Starter config converted from LiteLLM. Read MIGRATION.md first."]
    lines += [f"export {name}={shlex.quote(value)}" for name, value in config.environment().items()]
    lines += ["", "# Supply these provider credentials from your secret store."]
    lines += [f"# {slot.env}" for slot in config.key_slots()]
    lines += ["", "# The gateway needs client authentication before it starts."]
    if config.needs_policy:
        lines.append("# Set FORGEBENCH_GATEWAY_POLICY to keep per-client keys and budgets.")
    else:
        lines.append("# Set FORGEBENCH_GATEWAY_POLICY for per-client keys, or FORGEBENCH_GATEWAY_TOKEN for development.")
    lines += [
        "",
        "# Optional settings for existing LiteLLM clients.",
        "# export FORGEBENCH_GATEWAY_UNVERSIONED_ROUTES=1",
        "# export FORGEBENCH_GATEWAY_LITELLM_CORRELATION=1",
    ]
    return "\n".join(lines) + "\n"


def _count(n: int, one: str, many: str) -> str:
    return f"{n} {one if n == 1 else many}"


def _findings(title: str, findings: Sequence[Finding], status: Status) -> list[str]:
    selected = [f for f in findings if f.status is status]
    if not selected:
        return []
    lines = [f"## {title}", ""]
    if status is Status.MAPPED:
        return lines + _table(("Source", "Gateway setting"), [(f"`{f.path}`", f.detail) for f in selected])
    for detail, run in groupby(selected, key=lambda f: f.detail):
        paths = ", ".join(f"`{f.path}`" for f in run)
        lines.append(f"- {paths}. {detail}")
    return [*lines, ""]


def _table(header: Sequence[str], rows) -> list[str]:
    def line(cells):
        return "| " + " | ".join(cells) + " |"
    return [line(header), line(["---"] * len(header)), *(line(r) for r in rows), ""]


def _rotate(literal: LiteralRef) -> str:
    return f"The LiteLLM config stores a credential in plain text at `{literal.path}`. Rotate it."


def _source(slot: KeySlot) -> str:
    source = slot.source
    if isinstance(source, OtherAuth):
        advice = [_OTHER_AUTH[source.kind]]
        advice += [_rotate(i) for i in source.identity if isinstance(i, LiteralRef)]
        return " ".join(advice)
    if slot.env == "VERTEX_ACCESS_TOKEN":
        advice = "Supply an OAuth access token and replace it before it expires."
        return f"{advice} {_rotate(source)}" if isinstance(source, LiteralRef) else advice
    if isinstance(source, EnvRef):
        if source.name == slot.env:
            return "LiteLLM reads the same variable."
        return f"Use the value of `{source.name}` from the LiteLLM environment."
    if isinstance(source, LiteralRef):
        return f"{_rotate(source)} Use the new key."
    return "The LiteLLM config names no key. Supply the key that LiteLLM read from its environment."


def _access(config: GatewayConfig) -> list[str]:
    models = " ".join(f"--model {shlex.quote(alias)}" for alias in config.routes)
    operations = " ".join(f"--operation {op}" for op in dict.fromkeys(map(config.operation, config.routes)))
    choice = (
        "Set `FORGEBENCH_GATEWAY_POLICY` to the absolute path of a version 1 policy. "
        "A shared token cannot enforce per-client keys or budgets."
        if config.needs_policy else
        "Set `FORGEBENCH_GATEWAY_POLICY` to the absolute path of a version 1 policy. "
        "For development only, you can set `FORGEBENCH_GATEWAY_TOKEN` instead and skip the remaining steps."
    )
    return [
        "## Recreate client access", "",
        "The starter config has no client authentication. The converter does not reuse `master_key` or LiteLLM keys.", "",
        f"1. {choice}",
        "2. List the virtual keys and teams in your LiteLLM deployment with `/key/list` and `/team/list`.",
        "3. Create one key for each client with the command below. Remove the aliases and operations that client does not need.",
        "4. Set the policy before you start the gateway. Copy each key's limits into it with the table below.",
        "5. Give each client its new key. Revoke the LiteLLM keys after cutover.", "",
        "```sh",
        'forgebench-gateway keys --db "$STATE/keys.db" \\',
        f"  create --client-id CLIENT_ID {models} \\",
        f'  {operations} --expires-at UNIX_SECONDS --out "$STATE/CLIENT_ID.key"',
        "```", "",
        *_table(("LiteLLM key attribute", "ForgeBench setting"), _KEY_ATTRIBUTES),
    ]


def _budgets(assembly: Assembly) -> list[str]:
    rows = []
    for row in assembly.price_rows():
        where = f"`model_prices.{row.upstream.family}.{row.upstream.model}`"
        aliases = ", ".join(f"`{a}`" for a in row.aliases)
        if row.price_fields is None:
            rows.append((where, aliases, f"none for {row.mode}", "n/a"))
            continue
        rows += [(where, aliases, f"`{name}`", "") for name in row.price_fields]
    lines = [
        "## Budget worksheet", "",
        "The converter sets no prices and no caps. Choose one whole-number unit for prices and caps. "
        "Fill in the blank cells, then copy them into a policy.", "",
        "Units per US dollar: ______", "",
        *_table(("Policy location", "Aliases", "Price field", "Your price"), rows),
    ]
    if assembly.costs:
        lines += ["LiteLLM prices in the source config, for reference only.", ""]
        lines += _table(("Source", "LiteLLM value"), [(f"`{c.path}`", c.observed) for c in assembly.costs])
    caps = []
    for cap in assembly.caps:
        if cap.duration is None:
            period = "not set"
        elif cap.duration in _DAILY_OR_MONTHLY:
            period = cap.duration
        else:
            period = f"{cap.duration} (no matching period)"
        caps.append((f"`{cap.path}`", cap.subject, cap.observed or "see source", period, "", ""))
    if not caps:
        caps.append(("your LiteLLM keys", "each client or team", "see LiteLLM", "see LiteLLM", "", ""))
    lines += [
        "Gateway budgets reset at UTC day and month boundaries. They apply to clients and teams only. "
        "The policy has no cap for the whole gateway, one provider, or one model.", "",
        *_table(("Source", "Applies to", "LiteLLM cap", "LiteLLM period", "daily", "monthly"), caps),
    ]
    return lines


def _render_report(assembly: Assembly, accepted: bool) -> str:
    config = assembly.config
    required = sum(f.status is Status.REQUIRED for f in assembly.findings)
    ready = _count(len(config.routes) if config else 0, "alias", "aliases")
    lines = ["# LiteLLM migration report", ""]
    if config is None:
        lines.append("Blocked. No alias could be converted.")
    elif not accepted:
        lines.append(f"Blocked. {ready} ready. Resolve the required controls below, or rerun with --allow-unmapped.")
    elif required:
        lines.append(f"Accepted with --allow-unmapped. {ready} ready. The required controls below are not enforced.")
    else:
        lines.append(f"Accepted. {ready} ready.")
    lines.append("")
    if config is not None:
        lines += ["The starter config has no client authentication until you set it.", ""]
        if config.needs_policy:
            lines += ["The LiteLLM config uses a key database or budgets. Configure `FORGEBENCH_GATEWAY_POLICY` "
                      "before you send traffic.", ""]
    lines += _findings("Required controls not mapped", assembly.findings, Status.REQUIRED)
    lines += _findings("Other settings not mapped", assembly.findings, Status.ADVISORY)
    lines += _findings("Tasks for you", assembly.findings, Status.HANDOFF)
    if config is None:
        return "\n".join(lines)
    if assembly.notes:
        lines += ["## Differences to expect", "", *(f"- {n}" for n in assembly.notes), ""]
    lines += ["## Routes", ""]
    lines += _table(("Alias", "Upstream", "Deployments", "Operation"), [
        (f"`{alias}`", f"`{route.upstream}`", str(len(route.members)) if isinstance(route, PoolRoute) else "1",
         f"`{config.operation(alias)}`")
        for alias, route in config.routes.items()
    ])
    lines += ["## Supply provider credentials", ""]
    lines += _table(("Gateway variable", "Source"), [(f"`{s.env}`", _source(s)) for s in config.key_slots()])
    lines += _access(config)
    lines += _budgets(assembly)
    lines += _findings("Mapped settings", assembly.findings, Status.MAPPED)
    return "\n".join(lines)


_CONFLICT = "The output path already exists with different contents. Choose a new directory."


def _already_published(out: Path, files: Mapping[str, bytes]) -> bool:
    if not os.path.lexists(out):
        return False
    if out.is_symlink() or not out.is_dir():
        raise MigrationError(_CONFLICT)
    present = {p.name: p for p in out.iterdir()}
    if not present:
        return False
    if present.keys() != files.keys() or any(
        p.is_symlink() or not p.is_file() or p.read_bytes() != files[name] for name, p in present.items()
    ):
        raise MigrationError(_CONFLICT)
    return True


def _publish(out: Path, files: Mapping[str, str]) -> Path:
    encoded = {name: text.encode() for name, text in files.items()}
    try:
        if _already_published(out, encoded):
            return out
        out.parent.mkdir(parents=True, exist_ok=True)
        staging = Path(tempfile.mkdtemp(prefix=".migrate-", dir=out.parent))
        try:
            for name, data in encoded.items():
                fd = os.open(staging / name, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
                with os.fdopen(fd, "wb") as handle:
                    handle.write(data)
                    handle.flush()
                    os.fsync(handle.fileno())
            try:
                os.rename(staging, out)
            except OSError:
                if not _already_published(out, encoded):
                    raise
        finally:
            shutil.rmtree(staging, ignore_errors=True)
    except OSError:
        raise MigrationError("Could not write the output directory.") from None
    return out


class _ArgumentParser(argparse.ArgumentParser):
    def error(self, message: str):
        # argparse includes unrecognized arguments and invalid values in errors.
        super().error("invalid arguments. Use --help for command usage.")


def _read(path: Path) -> str:
    try:
        if not path.is_file():
            raise OSError
        with path.open("rb") as handle:
            data = handle.read(MAX_BYTES + 1)
    except OSError:
        raise MigrationError("Could not read the config file.") from None
    if len(data) > MAX_BYTES:
        raise MigrationError("The config is larger than 4 MiB.")
    try:
        return data.decode("utf-8")
    except UnicodeDecodeError:
        raise MigrationError("The config file must be UTF-8 text.") from None


def main(argv: Sequence[str] | None = None) -> int:
    parser = _ArgumentParser(
        prog="python3 -m tools.migrate_litellm", description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter, allow_abbrev=False,
    )
    parser.add_argument("config", type=Path, metavar="CONFIG", help="Path to the LiteLLM config.yaml.")
    parser.add_argument("--out", type=Path, metavar="DIR", help="New directory for gateway.env and MIGRATION.md.")
    parser.add_argument("--allow-unmapped", action="store_true",
                        help="Accept the config even when required controls are not mapped.")
    args = parser.parse_args(argv)
    try:
        outcome = migrate(_read(args.config), args.out, allow_unmapped=args.allow_unmapped)
    except MigrationError as exc:
        print(f"migrate_litellm: {exc}", file=sys.stderr)
        return 3
    except KeyboardInterrupt:
        print("migrate_litellm: Interrupted.", file=sys.stderr)
        return 130
    except Exception:
        # An unexpected exception can quote a value from the config.
        print("migrate_litellm: Conversion failed.", file=sys.stderr)
        return 3
    sys.stdout.write(outcome.report)
    if outcome.written is not None:
        print(f"Wrote gateway.env and MIGRATION.md to {outcome.written}", file=sys.stderr)
    return 0 if outcome.accepted else 1


if __name__ == "__main__":
    raise SystemExit(main())
