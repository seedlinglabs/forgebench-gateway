"""Which operations and models an authenticated standalone client may use.

Key grants and team grants must both allow a request. Every check is a pure
function of startup configuration and the caller's current ClientAccess, which
is None for the single configured token.
"""

from collections.abc import Container, Mapping, Set
from dataclasses import dataclass

from .client_keys import ClientAccess
from .results import PATH_RESPONSES_COMPACT


# An unrestricted key predates these billable operations. Require a listed grant.
_EXPLICIT_OPERATIONS = frozenset({PATH_RESPONSES_COMPACT})


def team_grants(
    name: str,
    grants: Mapping[str, frozenset[str]] | None,
    team_ids: Set[str],
    allowed: Set[str],
) -> dict[str, frozenset[str]] | None:
    """Snapshot one team grant mapping. Every team in use needs an entry."""
    if grants is None:
        return None
    if not isinstance(grants, Mapping):
        raise ValueError(f"Expected a mapping for {name}")
    configured = dict(grants)
    for team, entries in configured.items():
        if not isinstance(team, str) or not team.strip():
            raise ValueError(f"Expected a team identifier in {name}")
        if not isinstance(entries, frozenset) or any(not isinstance(entry, str) for entry in entries):
            raise ValueError(f"Expected a frozenset of strings in {name}")
        if entries - allowed:
            raise ValueError(f"Unknown grant in {name}")
    if not team_ids <= configured.keys():
        raise ValueError(f"Missing team grant in {name}")
    return configured


@dataclass(frozen=True, slots=True)
class AccessPolicy:
    """Validated team grants. None leaves that dimension to the key alone."""

    membership: Mapping[str, str] | None  # Client ID to team.
    models: Mapping[str, frozenset[str]] | None  # Team to public aliases.
    operations: Mapping[str, frozenset[str]] | None  # Team to registered paths.
    tagged: Mapping[str, Container[str]]  # Tagged alias to the teams granted one of its tags.

    def _team(self, access: ClientAccess | None) -> str | None:
        if self.membership is None or access is None:
            return None
        return self.membership.get(access.client_id)

    def lacks_team(self, access: ClientAccess | None) -> bool:
        return self.membership is not None and self._team(access) is None

    def operation_refusal(self, access: ClientAccess | None, path: str) -> str | None:
        granted = None if access is None else access.operations
        if granted is None and path in _EXPLICIT_OPERATIONS:
            return "Operation requires an explicit key grant"
        if granted is not None and path not in granted:
            return "Operation is not permitted"
        # Teams used only for limits do not restrict operations here.
        if self.models is not None or self.operations is not None or self.tagged:
            team = self._team(access)
            if team is None:
                return "Gateway team membership unavailable"
            if self.operations is not None and path not in self.operations[team]:
                return "Operation is not permitted"
        return None

    def member_refusal(self, access: ClientAccess | None, path: str) -> str | None:
        """Like operation_refusal, but require a team even when teams only set limits."""
        if self.lacks_team(access):
            return "Gateway team membership unavailable"
        return self.operation_refusal(access, path)

    def model_allowed(self, access: ClientAccess | None, alias: str) -> bool:
        if access is None:
            return self.membership is None
        if alias not in access.models:
            return False
        tagged_teams = self.tagged.get(alias)
        if self.models is None and tagged_teams is None:
            return True
        team = self._team(access)
        return (
            team is not None
            and (self.models is None or alias in self.models[team])
            and (tagged_teams is None or team in tagged_teams)
        )
