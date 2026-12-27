//! `GET /v1/usage/self`: a client's own balance.

use crate::Discovery;
use crate::query::Query;
use crate::reply::{Answer, NO_STORE, Refusal, json, object};
use gw_types::{Balance, Caller, Number, StoreError, Value};

impl Discovery {
    /// Whether `GET /v1/usage/self` exists.
    pub fn serves_self_usage(&self) -> bool {
        !self.self_usage.is_empty()
    }

    /// Check a request for the caller's balance. The caller then reads the balances of this
    /// client's personal caps, never those of its team, and passes them to [`Self::usage`].
    pub fn check_usage<'a>(&self, caller: &'a Caller, query: &Query) -> Result<&'a str, Refusal> {
        if query.is_sent() {
            return Err(Refusal::bad("Usage does not accept query parameters"));
        }
        let client = caller.client.as_deref().filter(|id| self.self_usage.contains(*id));
        client.ok_or_else(|| Refusal::new(403, "Operation is not permitted"))
    }

    /// The report for one client.
    pub fn usage(balances: Result<Vec<(&'static str, Balance)>, StoreError>) -> Answer {
        let unavailable = || Refusal::new(503, "Gateway budget unavailable");
        let balances = balances.map_err(|_| unavailable())?;
        if balances.is_empty() {
            return Err(Refusal::new(403, "Operation is not permitted"));
        }
        let number = |text: String| Number::new(&text).map_or(Value::Null, Value::Number);
        let budgets = balances.iter().map(|(period, balance)| {
            let report = object([
                ("cap", number(balance.cap.to_string())),
                ("committed", number(balance.committed.to_string())),
                ("pending", number(balance.pending.to_string())),
                ("remaining", number(balance.remaining.to_string())),
            ]);
            ((*period).to_owned(), report)
        });
        let budgets = Value::Object(budgets.collect());
        Ok(json(200, &object([("budgets", budgets)]), NO_STORE))
    }
}
