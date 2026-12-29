//! Model lists, model details and key info.
//!
//! Every answer comes from startup configuration and the caller's grants, never from a provider.
//! An alias the caller may not use looks exactly like one that doesn't exist.

use crate::query::Query;
use crate::reply::{Answer, PRIVATE, Refusal, json, object, strings};
use crate::{non_chat_mode, supported_params};
use gw_policy_config::{AccessPolicy, Config};
use gw_policy_rules::{QuoteRates, advertised_rates};
use gw_types::text::is_blank;
use gw_types::{Caller, Number, Rendered, Value};
use std::collections::{BTreeSet, HashMap};

const MODELS: &str = "/v1/models";
const CHAT: &str = "/v1/chat/completions";
const USAGE: &str = "/v1/usage/self";
/// Chat models that search the web on their own, so tokens don't bound their price.
const SEARCH: [&str; 2] = ["gpt-5-search-api", "gpt-5-search-api-2025-10-14"];

pub(crate) struct Alias {
    pub name: String,
    /// Provider prefix of the first target.
    owner: &'static str,
    mode: Option<&'static str>,
    providers: BTreeSet<&'static str>,
    /// Chat parameters in order, or why there are none.
    pub chat: Result<Vec<&'static str>, &'static str>,
    /// Set if quotes are on and every deployment has the same usable price.
    pub quote: Option<QuoteRates>,
    /// The same price as discovery shows it.
    advertised: Vec<(&'static str, f64)>,
    /// The provider's own model, if the local tokenizer can count for it.
    pub countable: Option<String>,
}

/// Answers questions about models, keys and prices. Built once at startup, shared by all requests.
///
/// Every method expects an authenticated caller whose operation grant was checked. The detail
/// routes need the grant of `/v1/models`, estimates that of `/v1/chat/completions`.
pub struct Discovery {
    aliases: Vec<Alias>,
    index: HashMap<String, usize>,
    pub(crate) access: AccessPolicy,
    /// `None` if the cost estimate route is off.
    pub(crate) price_clients: Option<BTreeSet<String>>,
    pub(crate) self_usage: BTreeSet<String>,
    key_info: bool,
    key_info_clients: Option<BTreeSet<String>>,
}

impl Discovery {
    /// Works out once what each alias offers.
    pub fn new(config: &Config) -> Self {
        let budget = config.budget.as_ref();
        let scale = budget.and_then(|budget| budget.quote_scale());
        let metered =
            budget.is_some() || config.limits.minutes.is_some() || config.limits.gateway.is_some();
        let mut aliases = Vec::with_capacity(config.alias_order.len());
        for name in &config.alias_order {
            let targets = config.routes.get(name).map(|r| r.destinations()).unwrap_or_default();
            let Some(first) = targets.first() else { continue };
            let modes: BTreeSet<_> =
                targets.iter().map(|t| non_chat_mode(t.family.0, &t.model)).collect();
            let same = targets.iter().all(|t| t.family == first.family && t.model == first.model);

            let price = |family: &str, model: &str| {
                let prices = &budget?.text_prices;
                let price = prices.get(&(family.to_owned(), model.to_owned()))?;
                QuoteRates::from_flat(price.input.0, price.output.0, scale?)
            };
            let quote = price(first.family.0, &first.model).filter(|rates| {
                targets.iter().all(|t| price(t.family.0, &t.model).as_ref() == Some(rates))
                    && !advertised_rates(Some(rates)).is_empty()
            });
            aliases.push(Alias {
                name: name.clone(),
                owner: first.family.0,
                mode: if modes.len() == 1 { modes.first().copied().flatten() } else { None },
                providers: targets.iter().map(|t| t.family.0).collect(),
                chat: chat_params(config, name, metered),
                advertised: advertised_rates(quote.as_ref()),
                quote,
                countable: (same && matches!(first.family.0, "openai" | "azure"))
                    .then(|| first.model.clone()),
            });
        }
        let index = aliases.iter().enumerate().map(|(at, a)| (a.name.clone(), at)).collect();
        Self {
            aliases,
            index,
            access: config.access.clone(),
            price_clients: scale
                .and(budget)
                .map(|budget| budget.accounts().into_iter().map(str::to_owned).collect()),
            self_usage: budget.map(|budget| budget.self_usage.clone()).unwrap_or_default(),
            key_info: config.discovery.key_info,
            key_info_clients: config.discovery.key_info_clients.clone(),
        }
    }

    fn granted<'a>(&'a self, caller: &'a Caller) -> impl Iterator<Item = &'a Alias> {
        self.aliases.iter().filter(|alias| self.access.model_allowed(caller, &alias.name))
    }

    pub(crate) fn find(&self, caller: &Caller, name: &str) -> Option<&Alias> {
        let alias = self.aliases.get(*self.index.get(name)?)?;
        self.access.model_allowed(caller, name).then_some(alias)
    }

    /// Prices are for clients with a budget, if there are budgets.
    pub(crate) fn prices_visible(&self, caller: &Caller) -> bool {
        let client = caller.client.as_deref();
        self.price_clients.as_ref().is_some_and(|ids| client.is_some_and(|id| ids.contains(id)))
    }

    fn rates<'a>(&self, caller: &Caller, alias: &'a Alias) -> &'a [(&'static str, f64)] {
        if self.prices_visible(caller) && alias.chat.is_ok() { &alias.advertised } else { &[] }
    }

    /// `GET /v1/models`. `anthropic` is true if the request has an `anthropic-version` header.
    ///
    /// `cooling` tells whether every deployment this caller could use for an alias is in cooldown.
    /// It is asked only with `healthy_only`, and only about aliases the caller may use.
    pub fn list(
        &self,
        caller: &Caller,
        query: &Query,
        anthropic: bool,
        cooling: &dyn Fn(&str) -> bool,
    ) -> Answer {
        let healthy = query.all("healthy_only").next_back();
        let Some(healthy) = healthy.map_or(Some(false), parse_bool) else {
            return Ok(invalid_bool(healthy.unwrap_or_default()));
        };
        let listable = |alias: &&Alias| !(healthy && cooling(&alias.name));
        let body = if anthropic {
            page(query, self.granted(caller).collect(), &listable)?
        } else {
            let data = self.granted(caller).filter(listable).map(openai_entry).collect();
            object([("object", "list".into()), ("data", Value::Array(data))])
        };
        Ok(json(200, &body, PRIVATE))
    }

    /// `GET /v1/models/{alias}`. The alias is already percent-decoded.
    pub fn retrieve(&self, caller: &Caller, name: &str, anthropic: bool) -> Answer {
        let alias = self.find(caller, name).ok_or_else(Refusal::no_model)?;
        let body = if anthropic { anthropic_entry(&alias.name) } else { openai_entry(alias) };
        Ok(json(200, &body, PRIVATE))
    }

    /// `GET /v1/utils/supported_openai_params`
    pub fn chat_params(&self, caller: &Caller, query: &Query) -> Answer {
        if let Some(refusal) = self.access.member_refusal(caller, CHAT) {
            return Err(Refusal::new(403, refusal));
        }
        let [(name, model)] = query.items() else {
            return Err(Refusal::bad("Expected one model alias"));
        };
        if name != "model" || is_blank(model) {
            return Err(Refusal::bad("Expected one model alias"));
        }
        let alias = self.find(caller, model).ok_or_else(Refusal::no_model)?;
        let params = alias.chat.as_ref().map_err(|reason| Refusal::bad(*reason))?;
        let body = object([("supported_openai_params", strings(params.iter().copied()))]);
        Ok(json(200, &body, PRIVATE))
    }

    /// The aliases a detail route describes. `None` in place of the one alias that was asked for
    /// and that this caller can't see.
    fn selected<'a>(
        &'a self,
        caller: &'a Caller,
        query: &Query,
        field: &str,
        has_body: bool,
        messages: [&'static str; 2],
    ) -> Result<Vec<&'a Alias>, Refusal> {
        let [bad_query, bad_body] = messages;
        let wanted = match query.items() {
            [] => None,
            [(name, value)] if name == field && !is_blank(value) => Some(value),
            _ => return Err(Refusal::bad(bad_query)),
        };
        if has_body {
            return Err(Refusal::bad(bad_body));
        }
        Ok(match wanted {
            Some(name) => self.find(caller, name).into_iter().collect(),
            None => self.granted(caller).collect(),
        })
    }

    /// `GET /v1/model/info`. `has_body` is true if the request carried any body byte.
    pub fn model_info(&self, caller: &Caller, query: &Query, has_body: bool) -> Answer {
        let aliases = self.selected(
            caller,
            query,
            "litellm_model_id",
            has_body,
            [
                "Expected a single litellm_model_id alias",
                "Model info does not accept a request body",
            ],
        )?;
        if aliases.is_empty() && !query.items().is_empty() {
            return Err(Refusal::no_model().with("cache-control", PRIVATE));
        }
        let chat = self.access.member_refusal(caller, CHAT).is_none();
        let entries = aliases.into_iter().map(|alias| {
            // Public names only. The provider, its address and its key belong to the operator.
            let name = || Value::from(&*alias.name);
            let mut info = vec![("id".to_owned(), name()), ("db_model".to_owned(), false.into())];
            if chat {
                info.extend(
                    self.rates(caller, alias)
                        .iter()
                        .map(|(field, rate)| ((*field).to_owned(), float(*rate))),
                );
            }
            object([
                ("model_name", name()),
                ("litellm_params", object([("model", name())])),
                ("model_info", Value::Object(info)),
            ])
        });
        Ok(json(200, &object([("data", Value::Array(entries.collect()))]), PRIVATE))
    }

    /// `GET /v1/model_group/info`. `has_body` is true if the request carried any body byte.
    pub fn model_group_info(&self, caller: &Caller, query: &Query, has_body: bool) -> Answer {
        let aliases = self.selected(
            caller,
            query,
            "model_group",
            has_body,
            [
                "Expected a single model_group alias",
                "Model group info does not accept a request body",
            ],
        )?;
        let chat = self.access.member_refusal(caller, CHAT).is_none();
        let entries = aliases.into_iter().map(|alias| {
            let options = alias.chat.as_ref().ok().filter(|_| chat);
            let mut entry = object([
                ("model_group", (&*alias.name).into()),
                ("providers", strings(alias.providers.iter().copied())),
                ("supported_openai_params", strings(options.into_iter().flatten().copied())),
            ]);
            if options.is_some() {
                entry.set("mode", "chat".into());
                // Cache rates appear in model info only.
                for (field, rate) in self.rates(caller, alias).iter().take(2) {
                    entry.set(field, float(*rate));
                }
            } else if alias.providers.iter().eq(&["openai_compatible"]) {
                // A customer's Chat relay has a fixed mode, but its parameters are unknown.
                entry.set("mode", "chat".into());
            } else if let Some(mode) = alias.mode {
                entry.set("mode", mode.into());
            }
            entry
        });
        Ok(json(200, &object([("data", Value::Array(entries.collect()))]), PRIVATE))
    }

    /// Whether `GET /v1/key/info` exists.
    pub fn serves_key_info(&self) -> bool {
        self.key_info
    }

    /// `GET /v1/key/info`: the caller's own grants. `has_body` is true if the request carried any
    /// body byte.
    pub fn key_info(&self, caller: &Caller, query: &Query, has_body: bool) -> Answer {
        let known = |members: &BTreeSet<String>| {
            caller.client.as_deref().is_some_and(|client| members.contains(client))
        };
        if !self.key_info_clients.as_ref().is_none_or(known) {
            return Err(Refusal::new(403, "Gateway team membership unavailable"));
        }
        if query.is_sent() {
            return Err(Refusal::bad("Key info does not accept query parameters"));
        }
        if has_body {
            return Err(Refusal::bad("Key info does not accept a request body"));
        }
        let may = |path: &str| self.access.operation_refusal(caller, path).is_none();
        let mut models: Vec<&str> = Vec::new();
        if may(MODELS) {
            models.extend(self.granted(caller).map(|alias| &*alias.name));
            models.sort_unstable();
        }
        let operations =
            self.access.registered.iter().copied().filter(|path| *path != USAGE && may(path));
        let info = object([("models", strings(models)), ("operations", strings(operations))]);
        Ok(json(200, &object([("info", info)]), PRIVATE))
    }
}

/// Every deployment has to accept a parameter, because any of them may serve the request.
fn chat_params(
    config: &Config,
    alias: &str,
    metered: bool,
) -> Result<Vec<&'static str>, &'static str> {
    let targets = config.routes.get(alias).map(|route| route.destinations()).unwrap_or_default();
    let mut shared: Option<Vec<&'static str>> = None;
    for target in targets {
        let (family, model) = (target.family.0, &*target.model);
        if metered && family == "openai" && SEARCH.contains(&model) {
            return Err("Search requires unbudgeted standalone chat");
        }
        // Some Chat adapters accept any name, that of an embedding model included.
        let params = match non_chat_mode(family, model) {
            None => supported_params(family, model),
            Some(_) => None,
        };
        let params = params.ok_or("Native Chat parameters unavailable for this model")?;
        match &mut shared {
            None => shared = Some(params.to_vec()),
            Some(shared) => shared.retain(|name| params.contains(name)),
        }
    }
    let mut params = shared.unwrap_or_default();
    if let Some(allowed) = config.tools.allowed.get(alias) {
        if !config.tools.checked_chat_streams.contains(alias) {
            params.retain(|name| !matches!(*name, "stream" | "stream_options"));
        }
        if allowed.is_empty() {
            params.retain(|name| !matches!(*name, "tools" | "tool_choice" | "parallel_tool_calls"));
        }
    }
    Ok(params)
}

fn float(value: f64) -> Value {
    // Rates are always finite.
    Number::from_f64(value).map_or(Value::Null, Value::Number)
}

fn openai_entry(alias: &Alias) -> Value {
    let mut entry = object([
        ("id", (&*alias.name).into()),
        ("object", "model".into()),
        ("owned_by", alias.owner.into()),
        // Strict SDKs require an integer, even for an alias without a date.
        ("created", 0u64.into()),
    ]);
    // LiteLLM's agent launchers offer every alias without a mode as a Chat model.
    if let Some(mode) = alias.mode {
        entry.set("mode", mode.into());
    }
    entry
}

fn anthropic_entry(alias: &str) -> Value {
    // The provider's retirement dates and limits are unknown.
    object([
        ("type", "model".into()),
        ("id", alias.into()),
        ("display_name", alias.into()),
        ("lifecycle", "active".into()),
        ("created_at", "1970-01-01T00:00:00Z".into()),
        ("max_input_tokens", Value::Null),
        ("max_tokens", Value::Null),
    ])
}

fn single<'a>(query: &'a Query, name: &'a str) -> Result<Option<&'a str>, Refusal> {
    let mut values = query.all(name);
    let first = values.next();
    match values.next() {
        None => Ok(first),
        Some(_) => Err(Refusal::bad(format!("Expected a single {name}"))),
    }
}

/// The page next to the cursor, in configuration order.
///
/// A cursor is looked up among all granted aliases, so one that starts cooling between two pages
/// stays valid. Unknown and forbidden cursors get the same refusal.
fn page(
    query: &Query,
    mut granted: Vec<&Alias>,
    listable: &dyn Fn(&&Alias) -> bool,
) -> Result<Value, Refusal> {
    let (after, before) = (single(query, "after_id")?, single(query, "before_id")?);
    if after.is_some() && before.is_some() {
        return Err(Refusal::bad("Expected either after_id or before_id"));
    }
    if let Some(cursor) = after.or(before) {
        let at = granted.iter().position(|alias| alias.name == cursor);
        let at = at.ok_or_else(|| Refusal::bad("Unknown pagination cursor"))?;
        if after.is_some() {
            granted.drain(..=at);
        } else {
            granted.truncate(at);
        }
    }
    let stages: Vec<&str> = query.all("lifecycle[]").chain(query.all("lifecycle")).collect();
    if stages.len() > 3
        || stages.iter().any(|stage| !matches!(*stage, "active" | "deprecated" | "retired"))
    {
        return Err(Refusal::bad("Invalid lifecycle filter"));
    }
    if !stages.is_empty() && !stages.contains(&"active") {
        granted.clear();
    }
    granted.retain(listable);

    let size = match single(query, "limit")? {
        None => 20,
        Some(text) => {
            let plain = !text.starts_with('0') && text.bytes().all(|c| c.is_ascii_digit());
            let size = text.parse().ok().filter(|size| plain && (1..=1000).contains(size));
            size.ok_or_else(|| Refusal::bad("Expected a limit from 1 to 1000"))?
        }
    };
    let total = granted.len();
    if before.is_none() {
        granted.truncate(size);
    } else {
        granted.drain(..total.saturating_sub(size));
    }
    let id = |alias: Option<&&Alias>| alias.map_or(Value::Null, |alias| (&*alias.name).into());
    Ok(object([
        ("data", Value::Array(granted.iter().map(|alias| anthropic_entry(&alias.name)).collect())),
        ("has_more", (granted.len() < total).into()),
        ("first_id", id(granted.first())),
        ("last_id", id(granted.last())),
    ]))
}

/// Pydantic's lenient reading of a boolean.
fn parse_bool(text: &str) -> Option<bool> {
    match text.to_ascii_lowercase().as_str() {
        "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
        "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
        _ => None,
    }
}

/// FastAPI's own refusal, which has another shape than the gateway's.
fn invalid_bool(input: &str) -> Rendered {
    let problem = object([
        ("type", "bool_parsing".into()),
        ("loc", strings(["query", "healthy_only"])),
        ("msg", "Input should be a valid boolean, unable to interpret input".into()),
        ("input", input.into()),
    ]);
    json(422, &object([("detail", Value::Array(vec![problem]))]), PRIVATE)
}
