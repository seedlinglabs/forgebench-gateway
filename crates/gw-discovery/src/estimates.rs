//! Token counts and price quotes, answered locally.
//!
//! Nothing here reaches a provider, picks a deployment or holds budget. Each answer still takes a
//! concurrency slot and spends from the caller's minute limits. So a request has three steps:
//!
//! 1. [`Discovery::check_estimate`] before the body is read.
//! 2. [`Discovery::plan_count`] or [`Discovery::plan_quote`] with the body.
//! 3. With a slot: for a count, [`CountPlan::count`], then charge that many tokens and reply. For a
//!    quote, charge one request with zero tokens, then [`Discovery::quote`].

use crate::Discovery;
use crate::query::Query;
use crate::reply::{Answer, NO_STORE, PRIVATE, Refusal, json};
use bytes::Bytes;
use gw_policy_rules::{EstimateError, EstimateRequest, estimate, parse_estimate};
use gw_size::{CountRequest, MAX_COUNT_BYTES, TokenCounter};
use gw_types::{Caller, JsonText, Number, Rendered, Value};

/// The largest body of `/v1/cost/estimate`.
pub const MAX_QUOTE_BYTES: usize = 16 * 1024;

/// The two estimate routes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Estimate {
    /// `POST /v1/utils/token_counter`. It exists if a tokenizer is configured.
    Tokens,
    /// `POST /v1/cost/estimate`. It exists if [`Discovery::serves_quotes`].
    Cost,
}

impl Estimate {
    /// Stop reading a body beyond this and answer with [`Self::too_large`].
    pub fn max_bytes(self) -> usize {
        match self {
            Self::Tokens => MAX_COUNT_BYTES,
            Self::Cost => MAX_QUOTE_BYTES,
        }
    }

    /// 413.
    pub fn too_large(self) -> Refusal {
        Refusal::new(
            413,
            match self {
                Self::Tokens => "Token count input exceeds 1 MiB",
                Self::Cost => "Cost estimate exceeds 16 KiB",
            },
        )
    }
}

/// A token count that may start.
pub struct CountPlan {
    request: CountRequest,
    model: String,
}

impl CountPlan {
    /// The alias whose minute limits apply.
    pub fn alias(&self) -> &str {
        &self.request.alias
    }

    /// Takes up to tens of milliseconds: run it on a blocking thread.
    pub fn count(&self, counter: &TokenCounter) -> Result<u64, Refusal> {
        counter.count(&self.request, &self.model).map_err(|error| {
            let refusal = Refusal::new(error.status, error.message);
            if error.status == 429 { refusal.with("retry-after", "1") } else { refusal }
        })
    }

    /// The reply, once the tokens are charged.
    pub fn reply(&self, total: u64) -> Rendered {
        Rendered {
            status: 200,
            headers: vec![("cache-control", PRIVATE.to_owned())],
            body: TokenCounter::response(self.alias(), total).into(),
        }
    }
}

/// A quote that may start.
pub struct QuotePlan {
    request: EstimateRequest,
}

impl QuotePlan {
    /// The alias whose minute limits apply.
    pub fn alias(&self) -> &str {
        &self.request.model
    }
}

impl Discovery {
    /// Whether `POST /v1/cost/estimate` exists.
    pub fn serves_quotes(&self) -> bool {
        self.price_clients.is_some()
    }

    /// Everything that is refused before the body is read.
    pub fn check_estimate(
        &self,
        caller: &Caller,
        query: &Query,
        kind: Estimate,
    ) -> Result<(), Refusal> {
        if self.access.lacks_team(caller) {
            return Err(Refusal::new(403, "Gateway concurrency limit unavailable"));
        }
        if kind == Estimate::Cost && !self.prices_visible(caller) {
            return Err(Refusal::new(403, "Cost estimates unavailable for this client"));
        }
        if query.is_sent() {
            return Err(Refusal::bad(match kind {
                Estimate::Tokens => "Token counting does not accept query parameters",
                Estimate::Cost => "Cost estimates do not accept query parameters",
            }));
        }
        Ok(())
    }

    /// Check the body of a token count.
    pub fn plan_count(
        &self,
        caller: &Caller,
        query: &Query,
        body: &[u8],
    ) -> Result<CountPlan, Refusal> {
        self.check_estimate(caller, query, Estimate::Tokens)?;
        let request =
            CountRequest::parse(body).map_err(|error| Refusal::new(error.status, error.message))?;
        let alias = self.find(caller, &request.alias).ok_or_else(Refusal::no_model)?;
        // Counting depends on the vocabulary, not on which Chat options the provider has.
        let model = alias.countable.clone();
        let model = model
            .ok_or_else(|| Refusal::bad("Local Chat token estimate unavailable for this model"))?;
        Ok(CountPlan { request, model })
    }

    /// Check the body of a quote.
    pub fn plan_quote(
        &self,
        caller: &Caller,
        query: &Query,
        body: &Bytes,
    ) -> Result<QuotePlan, Refusal> {
        self.check_estimate(caller, query, Estimate::Cost)?;
        if body.len() > MAX_QUOTE_BYTES {
            return Err(Estimate::Cost.too_large());
        }
        let text = JsonText::client(body.clone())
            .map_err(|_| Refusal::bad("Invalid cost estimate JSON"))?;
        let request = parse_estimate(&text.value()).map_err(|error| {
            Refusal::bad(match error {
                EstimateError::Invalid(message) => message,
                EstimateError::Unpriced(message) => message.to_owned(),
            })
        })?;
        self.find(caller, &request.model).ok_or_else(Refusal::no_model)?;
        Ok(QuotePlan { request })
    }

    /// The quote, once one request with zero tokens is charged.
    pub fn quote(&self, caller: &Caller, plan: &QuotePlan) -> Answer {
        let request = &plan.request;
        let alias = self.find(caller, &request.model).ok_or_else(Refusal::no_model)?;
        if let Err(reason) = alias.chat {
            return Err(Refusal::bad(reason));
        }
        let rates = alias.quote.as_ref().filter(|_| self.prices_visible(caller));
        let quote = rates.and_then(|rates| estimate(request, rates).ok());
        let quote =
            quote.ok_or_else(|| Refusal::bad("A USD quote is unavailable for this request"))?;
        let counts = [
            ("input_tokens", request.input_tokens),
            ("output_tokens", request.output_tokens),
            ("cache_read_input_tokens", request.cache_read_input_tokens),
            ("cache_creation_input_tokens", request.cache_creation_input_tokens),
        ];
        let mut body = vec![("model".to_owned(), Value::from(&*request.model))];
        body.extend(counts.map(|(name, count)| (name.to_owned(), count.into())));
        body.extend(quote.amounts().map(|(name, amount)| {
            let amount = amount.and_then(Number::from_f64).map_or(Value::Null, Value::Number);
            (name.to_owned(), amount)
        }));
        Ok(json(200, &Value::Object(body), NO_STORE))
    }
}
