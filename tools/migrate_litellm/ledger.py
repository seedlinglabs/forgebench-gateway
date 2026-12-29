import enum
import json
import re
from collections.abc import Callable, Iterable, Mapping
from dataclasses import dataclass, field

MAX_BYTES = 4 * 1024 * 1024
_MAX_NODES = 200_000
_MAX_DEPTH = 40
_ENV_REF = re.compile(r"os\.environ/([A-Za-z_][A-Za-z0-9_]{0,127})")
_PLAIN_KEY = re.compile(r"[A-Za-z0-9_.-]{1,80}")
_SECRET_KEY = re.compile(
    r"(?i)(key|token|secret|password|passwd|credentials?|authorization|database_url|redis_url|dsn|webhook_url)$"
)
_MIN_SCANNED_SECRET = 8


class MigrationError(Exception):
    """Operator-facing failure. Messages name a path or line and never a value."""


class Status(enum.Enum):
    MAPPED = "mapped"
    HANDOFF = "handoff"
    ADVISORY = "advisory"
    REQUIRED = "required"


@dataclass(frozen=True, slots=True)
class Finding:
    """The fate of one source field. Carries no source value."""

    path: str
    status: Status
    detail: str


@dataclass(frozen=True, slots=True)
class EnvRef:
    name: str


@dataclass(frozen=True, slots=True)
class LiteralRef:
    ordinal: int
    path: str = field(compare=False)


@dataclass(frozen=True, slots=True)
class Ambient:
    pass


@dataclass(frozen=True, slots=True)
class OtherAuth:
    kind: str
    identity: tuple[EnvRef | LiteralRef, ...]


Credential = EnvRef | LiteralRef | Ambient | OtherAuth

ROOT, ROW, PARAMS, INFO = "", "model_list", "litellm_params", "model_info"
CREDENTIAL, CREDENTIAL_VALUES = "credential_list", "credential_values"
ROUTER, LITELLM, GENERAL, ENVIRONMENT = (
    "router_settings", "litellm_settings", "general_settings", "environment_variables",
)
_SECTIONS = (ROUTER, LITELLM, GENERAL, ENVIRONMENT)
_LISTS = {ROW: (PARAMS, INFO), CREDENTIAL: (CREDENTIAL_VALUES,)}


@dataclass(frozen=True, slots=True, eq=False)
class Field:
    section: str
    name: str
    parse: Callable[[object], object] | None = None
    leftover: Status = Status.REQUIRED
    reason: str = "The starter config has no equivalent for this setting."
    secret: bool = False
    also_in: tuple[str, ...] = ()


@dataclass(frozen=True, slots=True)
class Schema:
    fields: tuple[Field, ...]
    unknown: Mapping[str, tuple[Status, str]] = field(default_factory=dict)


@dataclass(frozen=True, slots=True)
class Scope:
    section: str
    path: str


class Invalid(Exception):
    def __init__(self, path: str):
        super().__init__(path)
        self.path = path


_UNKNOWN = (Status.REQUIRED, "The converter does not recognize this field. Review it before cutover.")
_EMPTY = (Status.ADVISORY, "This setting is empty.")
_BAD = object()


@dataclass(slots=True)
class _Leaf:
    path: str
    scope: str
    declared: Field | None
    value: object
    empty: bool
    fallback: tuple[Status, str]
    used: tuple[Status, str] | None = None
    declined: tuple[Status, str] | None = None
    abandoned: tuple[Status, str] | None = None

    def finding(self) -> Finding:
        if self.declined:
            status, detail = self.declined
        elif self.used:
            status, detail = self.used
        elif self.empty and self.declared:
            status, detail = _EMPTY
        else:
            status, detail = self.abandoned or self.fallback
        return Finding(self.path, status, detail)


def _is_empty(value: object) -> bool:
    return value is None or (isinstance(value, (str, list, dict)) and not value)


def _segment(key: str) -> str:
    if _PLAIN_KEY.fullmatch(key):
        return key
    return json.dumps(key[:80])


def _join(parent: str, key: str) -> str:
    return f"{parent}.{_segment(key)}" if parent else _segment(key)


def _decode(text: str) -> dict:
    try:
        import yaml
    except ImportError:
        raise MigrationError(
            "Reading YAML needs PyYAML. Run pip install -r tools/requirements-migrate.txt."
        ) from None

    def reject_duplicates(root):
        pending, visited = [root], set()
        while pending:
            node = pending.pop()
            if id(node) in visited:
                continue
            visited.add(id(node))
            if isinstance(node, yaml.SequenceNode):
                pending.extend(node.value)
            elif isinstance(node, yaml.MappingNode):
                seen = set()
                for key_node, value_node in node.value:
                    if not isinstance(key_node, yaml.ScalarNode):
                        raise yaml.MarkedYAMLError(problem_mark=key_node.start_mark)
                    if key_node.value in seen:
                        raise MigrationError(f"Duplicate YAML key at line {key_node.start_mark.line + 1}.")
                    seen.add(key_node.value)
                    pending.append(value_node)

    if len(text) > MAX_BYTES:
        raise MigrationError("The config is larger than 4 MiB.")
    try:
        loader = yaml.SafeLoader(text)
        try:
            root = loader.get_single_node()
            # Check before construction, which rewrites mappings that use merge keys.
            reject_duplicates(root)
            document = None if root is None else loader.construct_document(root)
        finally:
            loader.dispose()
    except yaml.MarkedYAMLError as exc:
        # PyYAML's own message quotes the source line, which can hold a secret.
        mark = exc.problem_mark or exc.context_mark
        where = f" at line {mark.line + 1}, column {mark.column + 1}" if mark else ""
        raise MigrationError(f"Invalid YAML{where}.") from None
    except (yaml.YAMLError, ValueError, TypeError, LookupError, AttributeError, RecursionError, OverflowError):
        raise MigrationError("Invalid YAML.") from None
    if not isinstance(document, dict):
        raise MigrationError("The config must be a YAML mapping.")
    return _bounded(document)


def _bounded(document: dict) -> dict:
    """Copy the tree so that YAML aliases cannot expand without limit."""
    budget = _MAX_NODES

    def copy(value, depth):
        nonlocal budget
        budget -= 1
        if budget < 0 or depth > _MAX_DEPTH:
            raise MigrationError("The config is too large or too deeply nested.")
        if isinstance(value, dict):
            result = {}
            for key, item in value.items():
                if type(key) not in (str, int):
                    raise MigrationError("Config keys must be strings.")
                if str(key) in result:
                    raise MigrationError("The config has duplicate keys.")
                result[str(key)] = copy(item, depth + 1)
            return result
        if isinstance(value, list):
            return [copy(item, depth + 1) for item in value]
        if isinstance(value, (set, bytes)):
            raise MigrationError("The config uses an unsupported YAML type.")
        return value

    return copy(document, 0)


class Ledger:
    def __init__(self, document: dict, schema: Schema):
        self._declared = {
            (section, f.name): f for f in schema.fields for section in (f.section, *f.also_in)
        }
        self._unknown = schema.unknown
        self._leaves: dict[tuple[str, str], _Leaf] = {}
        self._rows: dict[str, list[Scope]] = {name: [] for name in _LISTS}
        self._literals: dict[str, int] = {}
        self._scanned: set[str] = set()
        self._open = 0
        self._index(Scope(ROOT, ""), document)

    def _index(self, scope: Scope, mapping: dict) -> None:
        for key, value in mapping.items():
            path = _join(scope.path, key)
            declared = self._declared.get((scope.section, key))
            listed = scope.section == ROOT and key in _LISTS
            nested = key in (_SECTIONS if scope.section == ROOT else _LISTS.get(scope.section, ()))
            if declared is not None:
                self._declare(scope, key, path, declared, value)
            elif (listed or nested) and _is_empty(value):
                self._add(scope, key, path, None, None, True, _EMPTY)
            elif listed:
                if not isinstance(value, list):
                    raise MigrationError(f"{key} must be a list.")
                for index, item in enumerate(value):
                    row = Scope(key, f"{key}[{index}]")
                    if not isinstance(item, dict):
                        raise MigrationError(f"{row.path} must be a mapping.")
                    self._rows[key].append(row)
                    if item:
                        self._index(row, item)
                    else:
                        self._add(row, "", row.path, None, None, True, _UNKNOWN)
            elif nested:
                if not isinstance(value, dict):
                    raise MigrationError(f"{path} must be a mapping.")
                self._index(Scope(key, path), value)
            else:
                self._expand(scope, key, path, key, value)

    def _add(self, scope, key, path, declared, value, empty, fallback) -> None:
        self._leaves[scope.path, key] = _Leaf(path, scope.path, declared, value, empty, fallback)

    def _declare(self, scope, key, path, declared, value) -> None:
        empty = _is_empty(value)
        stored = None
        if not empty:
            if declared.secret:
                stored = self._intern(value, path)
            else:
                self._remember(key, value)
                if declared.parse is not None:
                    try:
                        stored = declared.parse(value)
                    except (ValueError, TypeError, OverflowError):
                        stored = _BAD
        self._add(scope, key, path, declared, stored, empty, (declared.leftover, declared.reason))

    def _expand(self, scope, key, path, name, value) -> None:
        self._remember(name, value)
        fallback = self._unknown.get(scope.section, _UNKNOWN)
        if isinstance(value, dict) and value:
            for child, item in value.items():
                self._expand(scope, f"{key}\0{child}", _join(path, child), child, item)
        elif isinstance(value, list) and value:
            for index, item in enumerate(value):
                self._expand(scope, f"{key}\0{index}", f"{path}[{index}]", name, item)
        else:
            self._add(scope, key, path, None, None, _is_empty(value), fallback)

    def _intern(self, value: object, path: str):
        if type(value) is int:
            value = str(value)
        if isinstance(value, str):
            if match := _ENV_REF.fullmatch(value):
                return EnvRef(match[1])
            if value.startswith("os.environ/"):
                return _BAD
        elif isinstance(value, dict):
            self._remember("credentials", value)
            value = json.dumps(value, sort_keys=True, default=str)
        else:
            return _BAD
        self._scan_for(value)
        return LiteralRef(self._literals.setdefault(value, len(self._literals)), path)

    def _remember(self, name: str, value: object) -> None:
        if isinstance(value, dict):
            for child, item in value.items():
                self._remember(child, item)
        elif isinstance(value, list):
            for item in value:
                self._remember(name, item)
        elif isinstance(value, str) and _SECRET_KEY.search(name) and not value.startswith("os.environ/"):
            self._scan_for(value)

    def _scan_for(self, value: str) -> None:
        if len(value) >= _MIN_SCANNED_SECRET:
            self._scanned.add(value)

    def rows(self, section: str) -> tuple[Scope, ...]:
        return tuple(self._rows[section])

    def _leaf(self, scope: Scope, f: Field) -> _Leaf | None:
        leaf = self._leaves.get((scope.path, f.name))
        return leaf if leaf is not None and leaf.declared is f and not leaf.empty else None

    def has(self, scope: Scope, f: Field) -> bool:
        return self._leaf(scope, f) is not None

    def path(self, scope: Scope, f: Field) -> str:
        return _join(scope.path, f.name)

    def read(self, scope: Scope, f: Field):
        leaf = self._leaf(scope, f)
        if leaf is None:
            return None
        if leaf.value is _BAD:
            raise Invalid(leaf.path)
        return leaf.value

    def peek(self, scope: Scope, f: Field):
        leaf = self._leaf(scope, f)
        return None if leaf is None or leaf.value is _BAD else leaf.value

    def attempt(self) -> "Attempt":
        self._open += 1
        return Attempt(self)

    def withdraw(self, reason: str, *scopes: Scope) -> None:
        for leaf in self._leaves.values():
            if any(leaf.scope == s.path or leaf.scope.startswith(s.path + ".") for s in scopes):
                leaf.abandoned = (Status.REQUIRED, reason)

    def release(self, reason: str, scope: Scope) -> None:
        for leaf in self._leaves.values():
            if leaf.declared and (leaf.scope == scope.path or leaf.scope.startswith(scope.path + ".")):
                leaf.fallback = (Status.ADVISORY, reason)

    def findings(self) -> tuple[Finding, ...]:
        if self._open:
            raise AssertionError("An attempt is still open")
        return tuple(leaf.finding() for leaf in self._leaves.values())

    def forbid_secrets(self, texts: Iterable[str]) -> None:
        for text in texts:
            if any(secret in text for secret in self._scanned):
                raise MigrationError(
                    "A literal secret from the config would appear in the output. "
                    "Replace literal secrets with os.environ/NAME references and rerun."
                )


class Attempt:
    def __init__(self, ledger: Ledger):
        self._ledger = ledger
        self._used: list[tuple[_Leaf, tuple[Status, str]]] = []
        self._declined: list[tuple[_Leaf, tuple[Status, str]]] = []

    def has(self, scope: Scope, f: Field) -> bool:
        return self._ledger.has(scope, f)

    def read(self, scope: Scope, f: Field):
        return self._ledger.read(scope, f)

    def use(self, scope: Scope, f: Field, target: str):
        value = self._ledger.read(scope, f)
        if (leaf := self._ledger._leaf(scope, f)) is not None:
            self._used.append((leaf, (Status.MAPPED, target)))
        return value

    def decline(self, scope: Scope, f: Field, reason: str, status: Status | None = None) -> None:
        if (leaf := self._ledger._leaf(scope, f)) is not None:
            self._declined.append((leaf, (status or f.leftover, reason)))

    def optional(self, scope: Scope, f: Field, reason: str, status: Status | None = None):
        try:
            return self.read(scope, f)
        except Invalid:
            self.decline(scope, f, reason, status)
            return None

    def commit(self) -> None:
        self._ledger._open -= 1
        for leaf, claim in self._used:
            leaf.used = leaf.used or claim
        for leaf, claim in self._declined:
            # A partial loss outranks other uses, and REQUIRED outranks ADVISORY.
            if leaf.declined is None or claim[0] is Status.REQUIRED:
                leaf.declined = claim

    def abandon(self, reason: str, *scopes: Scope) -> None:
        self._ledger._open -= 1
        self._ledger.withdraw(reason, *scopes)


def section(name: str) -> Scope:
    return Scope(name, name)


def child(scope: Scope, name: str) -> Scope:
    return Scope(name, f"{scope.path}.{name}")


def open_ledger(text: str, schema: Schema) -> Ledger:
    return Ledger(_decode(text), schema)
