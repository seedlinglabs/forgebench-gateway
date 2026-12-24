"""Resolve standalone model aliases to the deployment groups each team can use."""

from collections.abc import Mapping

from .gateway_core.client_keys import ClientAccess
from .providers.deployment_config import DeploymentGroup


class DeploymentGroups:
    """Tagged pools have no default group. Each team needs an explicit grant."""

    def __init__(
        self,
        pools: Mapping[str, Mapping[str | None, DeploymentGroup]],
        team_tags: Mapping[str, Mapping[str, str]] | None,
        membership: Mapping[str, str],
    ) -> None:
        self._pools = pools
        self._membership = membership
        self.tagged: dict[str, dict[str, DeploymentGroup]] = {
            alias: {} for alias, groups in pools.items() if None not in groups
        }
        if bool(self.tagged) != (team_tags is not None):
            raise ValueError("Configure tagged deployments together with team_deployment_tags")
        if self.tagged:
            from .gateway_core.policy import deployment_tag_grants

            for team, grants in deployment_tag_grants(team_tags, set(membership.values())).items():
                for alias, tag in grants.items():
                    if alias not in self.tagged or tag not in pools[alias]:
                        raise ValueError("Unknown tagged alias or routing_tag in team_deployment_tags")
                    self.tagged[alias][team] = pools[alias][tag]

    def tagged_group(self, access: ClientAccess | None, alias: str) -> DeploymentGroup:
        if access is None:
            raise PermissionError("Tagged deployments require a client identity")
        return self.tagged[alias][self._membership[access.client_id]]

    def select(self, access: ClientAccess | None, alias: str) -> DeploymentGroup | None:
        """Resolve an authorized alias. Only a direct route has no group."""
        if alias in self.tagged:
            return self.tagged_group(access, alias)
        return self._pools[alias][None] if alias in self._pools else None

    def all_cooling(self, access: ClientAccess | None, alias: str) -> bool:
        group = self.select(access, alias)
        return group is not None and group.selector.all_cooling()
