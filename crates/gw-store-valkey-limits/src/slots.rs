//! Concurrency tickets that never expire.
//!
//! A crash or a lost reply can leave a ticket held. Only an operator may return it, after
//! confirming that its owner has stopped.
use crate::{
    blank, detached, hex,
    pyjson::{Value, canonical},
    random,
    script::{Reply, Script, Scripts},
    sha256, tagged,
    types::*,
};
use std::{collections::BTreeMap, sync::Arc};

pub const SCRIPT: &str = include_str!("scripts/slots.lua");

/// Caps by client and team. `None` leaves that side open. An empty map denies every client.
#[derive(Clone, Default, Debug)]
pub struct SlotConfig {
    pub clients: Option<BTreeMap<String, u64>>,
    pub teams: Option<BTreeMap<String, u64>>,
    pub membership: BTreeMap<String, String>,
}

impl SlotConfig {
    pub(crate) fn check(&self) -> Result<(), ConfigError> {
        if self.clients.is_none() && self.teams.is_none() {
            return Err(ConfigError("Expected a client or team limit"));
        }
        for (name, cap) in self.clients.iter().chain(&self.teams).flatten() {
            if blank(name) {
                return Err(ConfigError("Expected a nonempty concurrency identifier"));
            }
            if *cap == 0 {
                return Err(ConfigError("Concurrency must be a positive integer"));
            }
        }
        if let Some(teams) = &self.teams
            && self.membership.values().any(|team| !teams.contains_key(team))
        {
            return Err(ConfigError("Unknown concurrency team"));
        }
        Ok(())
    }

    pub(crate) fn client(&self, client: &str) -> Result<Option<(&str, u64)>, StoreError> {
        lookup(self.clients.as_ref(), Some(client))
    }

    pub(crate) fn team(&self, client: &str) -> Result<Option<(&str, u64)>, StoreError> {
        lookup(self.teams.as_ref(), self.membership.get(client).map(String::as_str))
    }

    fn policy(&self) -> Result<String, ConfigError> {
        let caps = |caps: &Option<BTreeMap<String, u64>>| match caps {
            None => Value::Null,
            // Python hands the shared store (ID, cap) pairs, and pins them as such.
            Some(caps) => Value::Object(
                caps.iter()
                    .map(|(name, cap)| {
                        (name.clone(), Value::Array(vec![Value::text(name), Value::int(*cap)]))
                    })
                    .collect(),
            ),
        };
        let members = self.membership.iter().map(|(c, t)| (c.clone(), Value::text(t))).collect();
        let members = if self.teams.is_some() { Value::Object(members) } else { Value::Null };
        let policy = Value::Array(vec![caps(&self.clients), caps(&self.teams), members]);
        let text = canonical(&policy).map_err(|_| ConfigError("Invalid concurrency policy"))?;
        Ok(hex(&sha256(text.as_bytes())))
    }
}

/// `Ok(None)` if this side has no caps at all.
fn lookup<'a>(
    caps: Option<&'a BTreeMap<String, u64>>,
    name: Option<&str>,
) -> Result<Option<(&'a str, u64)>, StoreError> {
    let Some(caps) = caps else { return Ok(None) };
    let entry = name.and_then(|name| caps.get_key_value(name));
    entry.map(|(name, cap)| Some((name.as_str(), *cap))).ok_or(StoreError::Missing)
}

struct Core {
    scripts: Arc<dyn Scripts>,
    script: Script,
    keys: [String; 1],
}

pub struct ValkeySlots {
    core: Arc<Core>,
    config: SlotConfig,
    policy: String,
}

impl ValkeySlots {
    pub fn new(
        scripts: Arc<dyn Scripts>,
        namespace: &str,
        config: SlotConfig,
    ) -> Result<Self, ConfigError> {
        let key = tagged("slots", namespace)?;
        config.check()?;
        if config.clients.iter().chain(&config.teams).flatten().any(|(_, cap)| *cap >= 1 << 32) {
            return Err(ConfigError("Concurrency limit out of range"));
        }
        let policy = config.policy()?;
        let core = Arc::new(Core { scripts, script: Script::new(SCRIPT), keys: [key] });
        Ok(Self { core, config, policy })
    }

    /// The digest pinned by the first admission. Both gateways must compute the same one.
    pub fn policy(&self) -> &str {
        &self.policy
    }

    /// Remove exactly this ticket. `false` means it was already gone.
    pub async fn try_release(&self, ticket: &SlotTicket) -> Result<bool, StoreError> {
        let (core, ticket) = (self.core.clone(), ticket.0.clone());
        detached::run(async move { core.release(ticket).await }, detached::keep).await
    }

    /// Up to `limit` ticket IDs in order, at most 1,000. For offline reconciliation: a
    /// ticket's age never proves that its owner stopped.
    pub async fn pending(&self, limit: u16) -> Result<Vec<SlotTicket>, StoreError> {
        if !(1..=1000).contains(&limit) {
            return Err(StoreError::Overflow);
        }
        let args = ["pending".to_owned(), limit.to_string()];
        let reply = self.core.scripts.run(&self.core.script, &self.core.keys, &args).await;
        let Ok(Reply::List(items)) = reply else { return Err(StoreError::Unavailable) };
        let mut tickets = Vec::with_capacity(items.len());
        for item in items {
            let Reply::Text(text) = item else { return Err(StoreError::Unavailable) };
            let text = String::from_utf8(text).map_err(|_| StoreError::Unavailable)?;
            if !is_ticket(&text) {
                return Err(StoreError::Unavailable);
            }
            tickets.push(SlotTicket(text));
        }
        if tickets.len() > usize::from(limit) || !tickets.is_sorted_by(|a, b| a.0 < b.0) {
            return Err(StoreError::Unavailable);
        }
        Ok(tickets)
    }
}

fn is_ticket(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl Core {
    async fn change(&self, args: &[String]) -> Result<bool, StoreError> {
        match self.scripts.run(&self.script, &self.keys, args).await {
            Ok(Reply::Int(0)) => Ok(false),
            Ok(Reply::Int(1)) => Ok(true),
            // The primary may have applied the command. Never compensate.
            _ => Err(StoreError::Unavailable),
        }
    }

    async fn release(&self, ticket: String) -> Result<bool, StoreError> {
        if !is_ticket(&ticket) {
            return Err(StoreError::Unavailable);
        }
        self.change(&["release".to_owned(), ticket]).await
    }

    async fn release_or_log(&self, ticket: String) {
        // Never fail a finished response over this. The ticket stays for reconciliation.
        if self.release(ticket).await.is_err() {
            log::error!("Concurrency release failed. Reconcile pending tickets.");
        }
    }
}

impl SlotStore for ValkeySlots {
    fn acquire<'a>(
        &'a self,
        client: &'a str,
    ) -> BoxFuture<'a, Result<Option<SlotTicket>, StoreError>> {
        Box::pin(async move {
            let scope = |kind: &str, cap: Option<(&str, u64)>| match cap {
                None => [String::new(), String::new()],
                Some((name, cap)) => {
                    [format!("{kind}{}", hex(&sha256(name.as_bytes()))), cap.to_string()]
                }
            };
            let own = scope("c", self.config.client(client)?);
            let team = scope("t", self.config.team(client)?);
            let ticket = hex(&random::<32>()?);
            let mut args = vec!["acquire".to_owned(), ticket.clone()];
            args.extend(own.into_iter().chain(team));
            args.push(self.policy.clone());
            let (core, undo) = (self.core.clone(), self.core.clone());
            let work = async move { Ok(core.change(&args).await?.then_some(SlotTicket(ticket))) };
            detached::run(work, move |ticket| {
                Box::pin(async move {
                    if let Some(SlotTicket(ticket)) = ticket {
                        undo.release_or_log(ticket).await;
                    }
                })
            })
            .await
        })
    }

    fn release<'a>(&'a self, ticket: SlotTicket) -> BoxFuture<'a, ()> {
        let core = self.core.clone();
        Box::pin(async move {
            let work = async move {
                core.release_or_log(ticket.0).await;
                Ok(())
            };
            let _ = detached::run(work, detached::keep).await;
        })
    }
}
