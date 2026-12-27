//! Which windows exist, and the text SQLite keeps to detect a changed policy.

use gw_types::{Bounds, ConfigError, PyStyle, Value, py_dumps};
use std::collections::{BTreeMap, HashMap};

/// Minute limits per client and team, as the policy file states them.
///
/// `None` clients means only teams are limited. An empty map denies every client.
#[derive(Clone, Debug, Default)]
pub struct MinuteLimits {
    /// `client_limits`.
    pub clients: Option<BTreeMap<String, Bounds>>,
    /// `client_model_limits`, by client and public alias.
    pub client_models: BTreeMap<(String, String), Bounds>,
    /// `team_limits`.
    pub teams: Option<BTreeMap<String, Bounds>>,
    /// `team_model_limits`, by team and public alias.
    pub team_models: BTreeMap<(String, String), Bounds>,
    /// `client_teams`: client to team.
    pub membership: BTreeMap<String, String>,
}

impl MinuteLimits {
    /// Refuse the settings that Python refuses.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let empty = BTreeMap::new();
        let clients = self.clients.as_ref().unwrap_or(&empty);
        let teams = self.teams.as_ref().unwrap_or(&empty);
        if self.clients.is_none() && self.teams.is_none() {
            return Err(error("Expected client or team minute limits"));
        }
        if clients.keys().any(|id| is_blank(id)) {
            return Err(error("Expected nonempty client IDs in client_limits"));
        }
        if self.teams.is_some() {
            if teams.is_empty() || teams.keys().any(|id| is_blank(id)) {
                return Err(error("Expected nonempty team limits"));
            }
            if self.membership.is_empty()
                || !self.membership.values().all(|team| teams.contains_key(team))
            {
                return Err(error("Missing team rate limit"));
            }
        }
        for (scopes, owners, kind) in
            [(&self.client_models, clients, "client"), (&self.team_models, teams, "team")]
        {
            if scopes.keys().any(|(owner, alias)| is_blank(alias) || !owners.contains_key(owner)) {
                return Err(error(&format!("Expected (configured {kind} ID, model alias)")));
            }
        }
        let zero = |bounds: &Bounds| bounds.rpm == Some(0) || bounds.tpm == Some(0);
        if clients.values().chain(teams.values()).any(zero)
            || self.client_models.values().chain(self.team_models.values()).any(zero)
        {
            return Err(error("rpm and tpm must be positive integers"));
        }
        Ok(())
    }

    /// Every per-model limit must name a configured public alias.
    pub fn require_known_aliases(&self, known: impl Fn(&str) -> bool) -> Result<(), ConfigError> {
        for (name, scopes) in
            [("client_model_limits", &self.client_models), ("team_model_limits", &self.team_models)]
        {
            if scopes.keys().any(|(_, alias)| !known(alias)) {
                return Err(error(&format!("Unknown model alias in {name}")));
            }
        }
        Ok(())
    }

    /// `json.dumps` of the policy, exactly as Python stores and compares it.
    pub(crate) fn stored_text(&self) -> Result<String, ConfigError> {
        let owners = |map: &Option<BTreeMap<String, Bounds>>| {
            list(map.iter().flatten().map(|(id, b)| list([id.as_str().into(), bounds(b)])))
        };
        let models = |map: &BTreeMap<(String, String), Bounds>| {
            list(map.iter().map(|((owner, alias), b)| {
                list([list([owner.as_str().into(), alias.as_str().into()]), bounds(b)])
            }))
        };
        let mut parts = vec![owners(&self.clients), models(&self.client_models)];
        if self.teams.is_some() {
            parts.push(owners(&self.teams));
            let member = |(client, team): (&String, &String)| {
                list([client.as_str().into(), team.as_str().into()])
            };
            parts.push(list(self.membership.iter().map(member)));
        }
        if !self.team_models.is_empty() {
            parts.push(models(&self.team_models));
        }
        dumps(&parts.into(), PyStyle::Default)
    }
}

/// The windows of one client, found with one lookup.
#[derive(Debug, Default)]
pub(crate) struct Member<W> {
    pub(crate) client: Option<W>,
    pub(crate) models: HashMap<String, W>,
    pub(crate) team: Option<(String, W)>,
}

/// Team, then alias.
pub(crate) type ByModel<W> = HashMap<String, HashMap<String, W>>;

/// Clients that may call at all. A missing entry is Python's 403.
///
/// `window` is called once per limit and returns its handle.
pub(crate) fn members<W: Clone>(
    limits: &MinuteLimits,
    mut window: impl FnMut(Bounds) -> W,
) -> (HashMap<String, Member<W>>, ByModel<W>) {
    let teams: HashMap<&String, W> =
        limits.teams.iter().flatten().map(|(id, bounds)| (id, window(*bounds))).collect();
    let mut team_models: ByModel<W> = HashMap::new();
    for ((team, alias), bounds) in &limits.team_models {
        team_models.entry(team.clone()).or_default().insert(alias.clone(), window(*bounds));
    }
    let team_of = |client: &String| {
        let team = limits.membership.get(client)?;
        teams.get(team).map(|handle| (team.clone(), handle.clone()))
    };
    let mut members: HashMap<String, Member<W>> = HashMap::new();
    match &limits.clients {
        Some(clients) => {
            for (id, bounds) in clients {
                let team = team_of(id);
                if limits.teams.is_some() && team.is_none() {
                    continue;
                }
                let client = Some(window(*bounds));
                members.insert(id.clone(), Member { client, models: HashMap::new(), team });
            }
            for ((id, alias), bounds) in &limits.client_models {
                if let Some(member) = members.get_mut(id) {
                    member.models.insert(alias.clone(), window(*bounds));
                }
            }
        }
        None => {
            for id in limits.membership.keys() {
                let member = Member { client: None, models: HashMap::new(), team: team_of(id) };
                members.insert(id.clone(), member);
            }
        }
    }
    (members, team_models)
}

pub(crate) fn error(text: &str) -> ConfigError {
    ConfigError(text.to_owned())
}

/// `not text.strip()`. Python also strips the four ASCII separators.
pub(crate) fn is_blank(text: &str) -> bool {
    text.chars().all(|c| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

fn list(items: impl IntoIterator<Item = Value>) -> Value {
    Value::Array(items.into_iter().collect())
}

fn bounds(value: &Bounds) -> Value {
    list([value.rpm, value.tpm].map(|limit| limit.map_or(Value::Null, Value::from)))
}

pub(crate) fn dumps(value: &Value, style: PyStyle) -> Result<String, ConfigError> {
    py_dumps(value, style).map_err(|_| error("Unable to write the limits as JSON"))
}
