//! Which operations and models an authenticated caller may use.
//!
//! Key grants and team grants must both allow a request.

use gw_types::Caller;
use std::collections::{BTreeMap, BTreeSet};

/// An unrestricted key predates this billable operation, so it needs a listed grant.
const COMPACT: &str = "/v1/responses/compact";

const NO_TEAM: &str = "Gateway team membership unavailable";
const NOT_PERMITTED: &str = "Operation is not permitted";

/// Validated team grants. `None` leaves that dimension to the key alone.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct AccessPolicy {
    /// Client to team. `None` if teams are off, or only share a budget.
    pub membership: Option<BTreeMap<String, String>>,
    /// Team to public aliases.
    pub models: Option<BTreeMap<String, BTreeSet<String>>>,
    /// Team to registered paths.
    pub operations: Option<BTreeMap<String, BTreeSet<String>>>,
    /// Tagged alias to each granted team and its routing tag.
    pub tagged: BTreeMap<String, BTreeMap<String, String>>,
    /// Every path a grant may name. Optional routes are present only if they are on.
    pub registered: BTreeSet<&'static str>,
}

impl AccessPolicy {
    fn team(&self, caller: &Caller) -> Option<&str> {
        self.membership.as_ref()?.get(caller.client.as_deref()?).map(String::as_str)
    }

    /// True if teams are configured and the caller has none.
    pub fn lacks_team(&self, caller: &Caller) -> bool {
        self.membership.is_some() && self.team(caller).is_none()
    }

    /// The refusal text for a 403, or `None`.
    pub fn operation_refusal(&self, caller: &Caller, path: &str) -> Option<&'static str> {
        // The shared token has no grants of its own.
        let granted = caller.client.as_ref().and(caller.operations.as_ref());
        match granted {
            None if path == COMPACT => return Some("Operation requires an explicit key grant"),
            Some(granted) if !granted.contains(path) => return Some(NOT_PERMITTED),
            _ => {}
        }
        // Teams used only for limits do not restrict operations here.
        if self.models.is_none() && self.operations.is_none() && self.tagged.is_empty() {
            return None;
        }
        let Some(team) = self.team(caller) else { return Some(NO_TEAM) };
        let operations = self.operations.as_ref()?;
        let allowed = operations.get(team).is_some_and(|paths| paths.contains(path));
        (!allowed).then_some(NOT_PERMITTED)
    }

    /// Like `operation_refusal`, but a team is required even if teams only set limits.
    pub fn member_refusal(&self, caller: &Caller, path: &str) -> Option<&'static str> {
        if self.lacks_team(caller) { Some(NO_TEAM) } else { self.operation_refusal(caller, path) }
    }

    /// False becomes the same 404 as an unknown alias.
    pub fn model_allowed(&self, caller: &Caller, alias: &str) -> bool {
        if caller.client.is_none() {
            return self.membership.is_none();
        }
        if !caller.models.contains(alias) {
            return false;
        }
        let tagged = self.tagged.get(alias);
        if self.models.is_none() && tagged.is_none() {
            return true;
        }
        let Some(team) = self.team(caller) else { return false };
        let listed = |models: &BTreeMap<String, BTreeSet<String>>| {
            models.get(team).is_some_and(|aliases| aliases.contains(alias))
        };
        self.models.as_ref().is_none_or(listed) && tagged.is_none_or(|t| t.contains_key(team))
    }

    /// The deployment group of a tagged alias this caller uses.
    pub fn routing_tag(&self, caller: &Caller, alias: &str) -> Option<&str> {
        self.tagged.get(alias)?.get(self.team(caller)?).map(String::as_str)
    }
}
