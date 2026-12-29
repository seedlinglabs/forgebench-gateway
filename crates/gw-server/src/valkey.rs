//! The Valkey connections that all shared stores use, and the limit stores behind the shared traits.
//!
//! `gw-store-valkey-limits` still has its own copies of the types in `gw-types`. This file goes away
//! when it adopts them.

use gw_policy_config::{ValkeyAddress, ValkeyConfig};
use gw_store_valkey_limits as limits;
use gw_store_valkey_money as money;
use gw_types::{
    Bounds, BoxFuture, Claim, ClaimAnswer, ClaimEnd, MinuteAnswer, MinuteReceipt, MinuteStore,
    ReplayStore, Shortage, SlotStore, SlotTicket, StoreError, StoredReply, Window,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

pub(crate) fn endpoint(config: &ValkeyConfig) -> money::Endpoint {
    let address = match &config.address {
        ValkeyAddress::Tcp { host, port, tls } => {
            money::Address::Tcp { host: host.clone(), port: *port, tls: *tls }
        }
        ValkeyAddress::Unix { path } => money::Address::Unix(path.to_string_lossy().into_owned()),
    };
    money::Endpoint {
        address,
        username: config.username.as_ref().map(|name| name.expose().to_owned()),
        password: config.password.clone(),
        database: config.database,
    }
}

/// Runs the scripts of the limit stores on the connections of the money store.
pub(crate) struct Shared {
    client: Arc<money::Client>,
    scripts: Mutex<HashMap<String, Arc<money::Script>>>,
}

impl Shared {
    pub fn new(client: Arc<money::Client>) -> Self {
        Self { client, scripts: Mutex::default() }
    }

    fn script(&self, script: &limits::Script) -> Arc<money::Script> {
        let mut known = self.scripts.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(found) = known.get(&script.sha1) {
            return found.clone();
        }
        let made = Arc::new(money::Script::new(script.source));
        known.insert(script.sha1.clone(), made.clone());
        made
    }
}

fn reply(reply: money::Reply) -> Result<limits::Reply, limits::ScriptError> {
    Ok(match reply {
        money::Reply::Int(value) => limits::Reply::Int(value),
        money::Reply::Text(text) => limits::Reply::Text(text),
        money::Reply::Nil => limits::Reply::Nil,
        money::Reply::List(items) => {
            limits::Reply::List(items.into_iter().map(self::reply).collect::<Result<_, _>>()?)
        }
        money::Reply::Error(text) => {
            let text = String::from_utf8_lossy(&text).into_owned();
            return Err(limits::ScriptError::Refused(text));
        }
    })
}

impl limits::Scripts for Shared {
    fn run<'a>(
        &'a self,
        script: &'a limits::Script,
        keys: &'a [String],
        args: &'a [String],
    ) -> BoxFuture<'a, Result<limits::Reply, limits::ScriptError>> {
        let script = self.script(script);
        Box::pin(async move {
            let bytes = |all: &'a [String]| all.iter().map(|s| s.as_bytes()).collect::<Vec<_>>();
            let answer = script.eval(&*self.client, &bytes(keys), &bytes(args)).await;
            reply(answer.map_err(|_| limits::ScriptError::Lost)?)
        })
    }
}

fn failed(error: limits::StoreError) -> StoreError {
    match error {
        limits::StoreError::Exceeded => StoreError::Exceeded(Shortage::Spent),
        limits::StoreError::Conflict => StoreError::Conflict,
        limits::StoreError::Missing => StoreError::Missing,
        limits::StoreError::Overflow => StoreError::Overflow,
        limits::StoreError::Unavailable => StoreError::Unavailable,
    }
}

pub(crate) fn bounds(bounds: &Bounds) -> limits::Bounds {
    limits::Bounds { rpm: bounds.rpm, tpm: bounds.tpm }
}

fn answer(answer: limits::MinuteAnswer) -> MinuteAnswer {
    let all = |windows: Vec<limits::Window>| {
        let one = |w: limits::Window| Window {
            bounds: Bounds { rpm: w.bounds.rpm, tpm: w.bounds.tpm },
            requests: w.requests,
            tokens: w.tokens,
        };
        windows.into_iter().map(one).collect()
    };
    match answer {
        limits::MinuteAnswer::Held { receipt, windows } => MinuteAnswer::Held {
            receipt: receipt.map(|r| MinuteReceipt(r.0)),
            windows: all(windows),
        },
        limits::MinuteAnswer::Refused { retry_after, windows } => {
            MinuteAnswer::Refused { retry_after, windows: all(windows) }
        }
    }
}

/// Minute limits in Valkey.
pub(crate) struct Minutes(pub limits::ValkeyMinutes);

fn own(receipt: &MinuteReceipt) -> limits::MinuteReceipt {
    limits::MinuteReceipt(receipt.0.clone())
}

impl MinuteStore for Minutes {
    fn hold<'a>(
        &'a self,
        client: &'a str,
        alias: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        Box::pin(async move {
            let held = limits::MinuteStore::hold(&self.0, client, alias, tokens).await;
            held.map(answer).map_err(failed)
        })
    }
    fn commit<'a>(&'a self, receipt: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            limits::MinuteStore::commit(&self.0, &own(receipt)).await.map_err(failed)
        })
    }
    fn release<'a>(&'a self, receipt: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            limits::MinuteStore::release(&self.0, &own(receipt)).await.map_err(failed)
        })
    }
    fn settle<'a>(
        &'a self,
        receipt: &'a MinuteReceipt,
        actual: u64,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            limits::MinuteStore::settle(&self.0, &own(receipt), actual).await.map_err(failed)
        })
    }

    fn charge<'a>(
        &'a self,
        client: &'a str,
        alias: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        Box::pin(
            async move { self.0.admit(client, alias, tokens).await.map(answer).map_err(failed) },
        )
    }
}

/// Concurrency slots, in Valkey or in memory.
pub(crate) struct Slots<S>(pub S);

impl<S: limits::SlotStore> SlotStore for Slots<S> {
    fn acquire<'a>(
        &'a self,
        client: &'a str,
    ) -> BoxFuture<'a, Result<Option<SlotTicket>, StoreError>> {
        Box::pin(async move {
            let ticket = self.0.acquire(client).await.map_err(failed)?;
            Ok(ticket.map(|ticket| SlotTicket(ticket.0)))
        })
    }
    fn release(&self, ticket: SlotTicket) -> BoxFuture<'_, ()> {
        self.0.release(limits::SlotTicket(ticket.0))
    }
}

/// Idempotency keys in Valkey.
pub(crate) struct Replay(pub limits::ValkeyReplay);

impl ReplayStore for Replay {
    fn claim<'a>(
        &'a self,
        scope: &'a str,
        key: &'a str,
        fingerprint: &'a str,
    ) -> BoxFuture<'a, Result<ClaimAnswer, StoreError>> {
        Box::pin(async move {
            let answer = limits::ReplayStore::claim(&self.0, scope, key, fingerprint).await;
            Ok(match answer.map_err(failed)? {
                limits::ClaimAnswer::Claimed(claim) => ClaimAnswer::Claimed(Claim {
                    key: claim.key,
                    owner: claim.owner,
                    fingerprint: claim.fingerprint,
                }),
                limits::ClaimAnswer::Replay(reply) => ClaimAnswer::Replay(StoredReply {
                    status: reply.status,
                    mime: reply.mime,
                    body: reply.body,
                }),
                limits::ClaimAnswer::Refused { status, code, message } => {
                    ClaimAnswer::Refused { status, code, message }
                }
            })
        })
    }

    fn end(&self, claim: Claim, end: ClaimEnd) -> BoxFuture<'_, Result<(), StoreError>> {
        let claim =
            limits::Claim { key: claim.key, owner: claim.owner, fingerprint: claim.fingerprint };
        let end = match end {
            ClaimEnd::Release => limits::ClaimEnd::Release,
            ClaimEnd::Uncertain => limits::ClaimEnd::Uncertain,
            ClaimEnd::CompleteWithoutReply => limits::ClaimEnd::CompleteWithoutReply,
            ClaimEnd::Complete(reply) => limits::ClaimEnd::Complete(limits::StoredReply {
                status: reply.status,
                mime: reply.mime,
                body: reply.body,
            }),
        };
        Box::pin(async move { limits::ReplayStore::end(&self.0, claim, end).await.map_err(failed) })
    }
}
