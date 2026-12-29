//! Resolve model aliases to the deployment groups each team can use.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};

use gw_types::text::is_blank;

use crate::{
    pool::{Pool, PoolConfig, RandomSource, validate_routing_tag},
    types::{Clock, ConfigError},
};

/// Replicas that share a routing tag, or all of them if the alias has no tags.
#[derive(Clone)]
pub struct DeploymentGroup {
    pub tag: Option<String>,
    pub pool: Pool,
    pub retry_on_429: bool,
    /// `members[lease.index()]` is the position in the alias's target list.
    pub members: Vec<usize>,
}

impl PoolConfig {
    /// Keep targets and limits aligned in each disjoint group.
    pub fn bind(
        &self,
        clock: &Arc<dyn Clock>,
        random: &Arc<dyn RandomSource>,
    ) -> Result<Vec<DeploymentGroup>, ConfigError> {
        let mut members: BTreeMap<Option<&str>, Vec<usize>> = BTreeMap::new();
        for (i, replica) in self.replicas.iter().enumerate() {
            if let Some(tag) = &replica.routing_tag {
                validate_routing_tag(tag)?;
            }
            members
                .entry(replica.routing_tag.as_deref())
                .or_default()
                .push(i);
        }
        let tagged = members.keys().any(Option::is_some);
        if tagged && members.contains_key(&None) {
            return Err(ConfigError(
                "Configure routing_tag on every deployment or none".into(),
            ));
        }
        if !(2..=32).contains(&self.replicas.len()) {
            return Err(ConfigError("Expected 2 to 32 deployments".into()));
        }
        members
            .into_iter()
            .map(|(tag, members)| {
                let part = PoolConfig {
                    replicas: members.iter().map(|&i| self.replicas[i].clone()).collect(),
                    ..self.clone()
                };
                Ok(DeploymentGroup {
                    tag: tag.map(str::to_owned),
                    pool: Pool::new(&part, tagged, clock.clone(), random.clone())?,
                    retry_on_429: self.retry_on_429,
                    members,
                })
            })
            .collect()
    }
}

/// The caller may not use this tagged alias. Access checks normally answer
/// first, with the 404 of an unknown alias.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GroupError {
    NoClient,
    NotGranted,
}

enum Alias {
    Plain(DeploymentGroup),
    /// Team to group. There is no default group.
    Tagged(BTreeMap<String, DeploymentGroup>),
}

pub struct DeploymentGroups {
    aliases: BTreeMap<String, Alias>,
    membership: HashMap<String, String>,
}

impl DeploymentGroups {
    /// `team_tags` maps each team to its alias and tag pairs. `membership` maps
    /// clients to teams.
    pub fn new(
        pools: BTreeMap<String, Vec<DeploymentGroup>>,
        team_tags: Option<&BTreeMap<String, BTreeMap<String, String>>>,
        membership: HashMap<String, String>,
    ) -> Result<Self, ConfigError> {
        let refuse = |message: &str| Err(ConfigError(message.into()));
        let any_tagged = pools
            .values()
            .any(|groups| groups.iter().all(|group| group.tag.is_some()));
        if any_tagged != team_tags.is_some() {
            return refuse("Configure tagged deployments together with team_deployment_tags");
        }
        let grants = team_tags.unwrap_or(const { &BTreeMap::new() });
        if any_tagged {
            check_grants(grants, &membership)?;
        }
        let mut aliases = BTreeMap::new();
        let mut used = 0;
        for (alias, groups) in pools {
            if let Some(plain) = groups.iter().find(|group| group.tag.is_none()) {
                aliases.insert(alias, Alias::Plain(plain.clone()));
                continue;
            }
            let mut teams = BTreeMap::new();
            for (team, tags) in grants {
                let Some(tag) = tags.get(&alias) else {
                    continue;
                };
                let Some(group) = groups.iter().find(|g| g.tag.as_ref() == Some(tag)) else {
                    return refuse("Unknown tagged alias or routing_tag in team_deployment_tags");
                };
                teams.insert(team.clone(), group.clone());
                used += 1;
            }
            aliases.insert(alias, Alias::Tagged(teams));
        }
        // A grant left over names an alias without tags.
        if used != grants.values().map(BTreeMap::len).sum::<usize>() {
            return refuse("Unknown tagged alias or routing_tag in team_deployment_tags");
        }
        Ok(Self {
            aliases,
            membership,
        })
    }

    /// Resolve an authorized alias. `None` means a direct route without a pool.
    pub fn select(
        &self,
        client: Option<&str>,
        alias: &str,
    ) -> Result<Option<&DeploymentGroup>, GroupError> {
        match self.aliases.get(alias) {
            None => Ok(None),
            Some(Alias::Plain(group)) => Ok(Some(group)),
            Some(Alias::Tagged(teams)) => self
                .membership
                .get(client.ok_or(GroupError::NoClient)?)
                .and_then(|team| teams.get(team))
                .map(Some)
                .ok_or(GroupError::NotGranted),
        }
    }

    /// Whether the alias needs an explicit grant for the caller's team.
    pub fn tagged(&self, alias: &str) -> bool {
        matches!(self.aliases.get(alias), Some(Alias::Tagged(_)))
    }

    pub fn all_cooling(&self, client: Option<&str>, alias: &str) -> Result<bool, GroupError> {
        Ok(self
            .select(client, alias)?
            .is_some_and(|group| group.pool.all_cooling()))
    }
}

fn check_grants(
    grants: &BTreeMap<String, BTreeMap<String, String>>,
    membership: &HashMap<String, String>,
) -> Result<(), ConfigError> {
    let teams: BTreeSet<&String> = membership.values().collect();
    if teams.is_empty() || !teams.iter().copied().eq(grants.keys()) {
        return Err(ConfigError(
            "Expected team_deployment_tags for exactly the teams in client_teams".into(),
        ));
    }
    let exact = |name: &str| !is_blank(name) && !name.contains(['\0', '*']);
    for (team, tags) in grants {
        if !exact(team) {
            return Err(ConfigError(
                "Expected a team mapped to an alias object in team_deployment_tags".into(),
            ));
        }
        if !tags.keys().all(|alias| exact(alias)) {
            return Err(ConfigError(
                "Expected exact aliases in team_deployment_tags".into(),
            ));
        }
        tags.values()
            .try_for_each(|tag| validate_routing_tag(tag))?;
    }
    Ok(())
}
