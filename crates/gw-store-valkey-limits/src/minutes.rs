//! UTC-aligned request and token limits.
//!
//! The server's clock defines the minute. A committed charge ends with its minute. A hold
//! survives until it is committed or released, so a crash can leave one for an operator.
use crate::{
    blank, detached, hex,
    pyjson::{Value, compact},
    random,
    script::{Reply, Script, Scripts},
    sha256, tagged,
    types::*,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub const SCRIPT: &str = include_str!("scripts/minutes.lua");

/// Limits by client, `(client, alias)`, team and `(team, alias)`.
#[derive(Clone, Default, Debug)]
pub struct MinuteConfig {
    /// `None` leaves clients without their own window. An empty map denies every client.
    pub clients: Option<BTreeMap<String, Bounds>>,
    pub client_models: BTreeMap<(String, String), Bounds>,
    pub teams: BTreeMap<String, Bounds>,
    pub team_models: BTreeMap<(String, String), Bounds>,
    pub membership: BTreeMap<String, String>,
}

#[derive(Clone)]
struct Scope {
    name: String,
    bounds: Bounds,
}

#[derive(Clone, Copy, PartialEq)]
enum Charge {
    /// Counts until committed or released.
    Pending,
    /// Ends with the minute.
    Committed,
}

struct Core {
    scripts: Arc<dyn Scripts>,
    script: Script,
    keys: [String; 2],
    policy: String,
}

pub struct ValkeyMinutes {
    core: Arc<Core>,
    clients: Option<BTreeMap<String, Scope>>,
    client_models: BTreeMap<(String, String), Scope>,
    teams: BTreeMap<String, Scope>,
    team_models: BTreeMap<(String, String), Scope>,
    membership: BTreeMap<String, String>,
}

fn scope(kind: &str, parts: &[&str], bounds: Bounds) -> Result<Scope, ConfigError> {
    if parts.iter().any(|part| blank(part)) {
        return Err(ConfigError("Expected nonempty minute scope names"));
    }
    if bounds.rpm == Some(0) || bounds.tpm == Some(0) {
        return Err(ConfigError("rpm and tpm must be positive integers"));
    }
    let parts = [&[kind], parts].concat();
    let parts = Value::Array(parts.into_iter().map(Value::text).collect());
    let text = compact(&parts).map_err(|_| ConfigError("Invalid minute scope"))?;
    Ok(Scope { name: format!("s:{text}"), bounds })
}

fn scopes(
    kind: &str,
    limits: BTreeMap<String, Bounds>,
) -> Result<BTreeMap<String, Scope>, ConfigError> {
    limits
        .into_iter()
        .map(|(name, bounds)| {
            let scope = scope(kind, &[&name], bounds)?;
            Ok((name, scope))
        })
        .collect()
}

fn model_scopes(
    kind: &str,
    limits: BTreeMap<(String, String), Bounds>,
    owners: Option<&BTreeMap<String, Scope>>,
) -> Result<BTreeMap<(String, String), Scope>, ConfigError> {
    limits
        .into_iter()
        .map(|(key, bounds)| {
            if !owners.is_some_and(|owners| owners.contains_key(&key.0)) {
                return Err(ConfigError("Expected a configured ID and a model alias"));
            }
            let scope = scope(kind, &[&key.0, &key.1], bounds)?;
            Ok((key, scope))
        })
        .collect()
}

fn policy_digest<'a>(
    scopes: impl Iterator<Item = &'a Scope>,
    membership: &BTreeMap<String, String>,
) -> Result<String, ConfigError> {
    let bound = |n: Option<u64>| n.map_or(Value::Null, Value::int);
    let mut scopes: Vec<_> = scopes.collect();
    scopes.sort_by(|a, b| a.name.cmp(&b.name));
    let scopes = scopes.into_iter().map(|s| {
        Value::Array(vec![Value::text(&s.name), bound(s.bounds.rpm), bound(s.bounds.tpm)])
    });
    let members =
        membership.iter().map(|(c, t)| Value::Array(vec![Value::text(c), Value::text(t)]));
    let policy =
        Value::Array(vec![Value::Array(scopes.collect()), Value::Array(members.collect())]);
    let text = compact(&policy).map_err(|_| ConfigError("Invalid minute policy"))?;
    Ok(hex(&sha256(text.as_bytes())))
}

impl ValkeyMinutes {
    pub fn new(
        scripts: Arc<dyn Scripts>,
        namespace: &str,
        config: MinuteConfig,
    ) -> Result<Self, ConfigError> {
        let prefix = tagged("minutes", namespace)?;
        if config.clients.as_ref().is_none_or(BTreeMap::is_empty) && config.teams.is_empty() {
            return Err(ConfigError("Expected client or team limits"));
        }
        let clients = config.clients.map(|limits| scopes("client", limits)).transpose()?;
        let client_models = model_scopes("model", config.client_models, clients.as_ref())?;
        let teams = scopes("team", config.teams)?;
        let team_models = model_scopes("team_model", config.team_models, Some(&teams))?;
        let membership = if teams.is_empty() { BTreeMap::new() } else { config.membership };
        let used: BTreeSet<_> = membership.values().collect();
        if !teams.is_empty()
            && (used.is_empty() || used.iter().any(|team| !teams.contains_key(*team)))
        {
            return Err(ConfigError("Missing team rate limit"));
        }
        let all = clients.iter().flatten().map(|(_, scope)| scope);
        let all =
            all.chain(client_models.values()).chain(teams.values()).chain(team_models.values());
        let core = Core {
            scripts,
            script: Script::new(SCRIPT),
            keys: [format!("{prefix}:active"), format!("{prefix}:pending")],
            policy: policy_digest(all, &membership)?,
        };
        Ok(Self { core: Arc::new(core), clients, client_models, teams, team_models, membership })
    }

    /// The digest stored beside every counter. Both gateways must compute the same one.
    pub fn policy(&self) -> &str {
        &self.core.policy
    }

    /// Team, team alias, client, client alias. Python's order.
    fn applicable(&self, client: &str, alias: &str) -> Result<Vec<&Scope>, StoreError> {
        let team = self.membership.get(client);
        let team_scope = team.and_then(|team| self.teams.get(team));
        let own = self.clients.as_ref().and_then(|clients| clients.get(client));
        if (!self.teams.is_empty() && team_scope.is_none())
            || (self.clients.is_some() && own.is_none())
        {
            return Err(StoreError::Missing);
        }
        let team_alias =
            team.and_then(|team| self.team_models.get(&(team.clone(), alias.to_owned())));
        let own_alias = self.client_models.get(&(client.to_owned(), alias.to_owned()));
        Ok([team_scope, team_alias, own, own_alias].into_iter().flatten().collect())
    }

    /// Charge the current minute at once. For calls that need no budget.
    pub async fn admit(
        &self,
        client: &str,
        alias: &str,
        tokens: u64,
    ) -> Result<MinuteAnswer, StoreError> {
        self.reserve(client, alias, tokens, Charge::Committed).await
    }

    /// Take back a committed charge of the current minute. Only for a call that was never sent.
    pub async fn rollback(&self, receipt: &MinuteReceipt) -> Result<(), StoreError> {
        self.change("rollback", receipt, 0).await
    }

    async fn reserve(
        &self,
        client: &str,
        alias: &str,
        tokens: u64,
        charge: Charge,
    ) -> Result<MinuteAnswer, StoreError> {
        let scopes = self.applicable(client, alias)?;
        let bounds: Vec<_> = scopes.iter().map(|scope| scope.bounds).collect();
        if bounds.iter().all(|b| b.rpm.is_none() && b.tpm.is_none()) {
            let windows =
                bounds.into_iter().map(|bounds| Window { bounds, requests: 0, tokens: 0 });
            return Ok(MinuteAnswer::Held { receipt: None, windows: windows.collect() });
        }
        // The receipt carries the script arguments of its scopes. JSON text has no raw newline.
        let mut id: [u8; 16] = random()?;
        id[6] = id[6] & 0x0f | 0x40;
        id[8] = id[8] & 0x3f | 0x80;
        let mut receipt = format!("r:{}", hex(&id));
        let bound = |n: Option<u64>| n.map_or_else(String::new, |n| n.to_string());
        for Scope { name, bounds } in scopes {
            receipt += &format!("\n{name}\n{}\n{}", bound(bounds.rpm), bound(bounds.tpm));
        }
        let receipt = MinuteReceipt(receipt);
        let (operation, refund) = match charge {
            Charge::Pending => ("hold", "release"),
            Charge::Committed => ("admit", "rollback"),
        };
        let core = self.core.clone();
        let undo = self.core.clone();
        let work = async move {
            let reply = core.run(operation, &receipt, tokens).await?;
            decide(reply, receipt, &bounds, tokens).ok_or(StoreError::Unavailable)
        };
        detached::run(work, move |answer| {
            Box::pin(async move {
                if let MinuteAnswer::Held { receipt: Some(receipt), .. } = answer
                    && undo.change(refund, &receipt, 0).await.is_err()
                {
                    log::error!(
                        "Returning an unused minute charge failed. Reconcile pending holds."
                    );
                }
            })
        })
        .await
    }

    async fn change(
        &self,
        operation: &'static str,
        receipt: &MinuteReceipt,
        tokens: u64,
    ) -> Result<(), StoreError> {
        let (core, receipt) = (self.core.clone(), receipt.clone());
        detached::run(async move { core.change(operation, &receipt, tokens).await }, detached::keep)
            .await
    }
}

impl Core {
    async fn run(
        &self,
        operation: &str,
        receipt: &MinuteReceipt,
        tokens: u64,
    ) -> Result<Reply, StoreError> {
        let mut parts = receipt.0.split('\n').map(str::to_owned);
        let field = parts.next().unwrap_or_default();
        let mut args = vec![operation.to_owned(), self.policy.clone(), field, tokens.to_string()];
        args.extend(parts);
        if args.len() < 7 || args.len() % 3 != 1 {
            return Err(StoreError::Unavailable);
        }
        self.scripts.run(&self.script, &self.keys, &args).await.map_err(|_| StoreError::Unavailable)
    }

    async fn change(
        &self,
        operation: &str,
        receipt: &MinuteReceipt,
        tokens: u64,
    ) -> Result<(), StoreError> {
        match self.run(operation, receipt, tokens).await? {
            Reply::Int(1) => Ok(()),
            _ => Err(StoreError::Unavailable),
        }
    }
}

/// Check the script's decision against its own counters. `None` if they disagree.
fn decide(
    reply: Reply,
    receipt: MinuteReceipt,
    bounds: &[Bounds],
    tokens: u64,
) -> Option<MinuteAnswer> {
    let Reply::List(items) = reply else { return None };
    let [Reply::Int(accepted), Reply::Int(wait), counts @ ..] = items.as_slice() else {
        return None;
    };
    if counts.len() != 2 * bounds.len() {
        return None;
    }
    let mut exceeded = false;
    let mut windows = Vec::with_capacity(bounds.len());
    for (bounds, pair) in bounds.iter().zip(counts.chunks_exact(2)) {
        let (requests, used) = (decimal(&pair[0])?, decimal(&pair[1])?);
        exceeded |= bounds.rpm.is_some_and(|rpm| requests >= u128::from(rpm));
        exceeded |=
            bounds.tpm.is_some_and(|tpm| used.saturating_add(u128::from(tokens)) > u128::from(tpm));
        let clamp = |n: u128| u64::try_from(n).unwrap_or(u64::MAX);
        windows.push(Window { bounds: *bounds, requests: clamp(requests), tokens: clamp(used) });
    }
    match (accepted, wait) {
        (1, 0) if !exceeded => Some(MinuteAnswer::Held { receipt: Some(receipt), windows }),
        (0, -1) if exceeded => Some(MinuteAnswer::Refused { retry_after: None, windows }),
        (0, 1..=60) if exceeded => {
            Some(MinuteAnswer::Refused { retry_after: u64::try_from(*wait).ok(), windows })
        }
        _ => None,
    }
}

fn decimal(reply: &Reply) -> Option<u128> {
    let Reply::Text(text) = reply else { return None };
    if text.is_empty() || !text.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(text).ok()?.parse().ok()
}

impl MinuteStore for ValkeyMinutes {
    fn hold<'a>(
        &'a self,
        client: &'a str,
        alias: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        Box::pin(self.reserve(client, alias, tokens, Charge::Pending))
    }

    fn commit<'a>(&'a self, receipt: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(self.change("commit", receipt, 0))
    }

    fn release<'a>(&'a self, receipt: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(self.change("release", receipt, 0))
    }

    fn settle<'a>(
        &'a self,
        receipt: &'a MinuteReceipt,
        actual: u64,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            // Without a token limit there is nothing to correct.
            if receipt.0.split('\n').skip(3).step_by(3).all(str::is_empty) {
                return Ok(());
            }
            self.change("settle", receipt, actual).await
        })
    }
}
