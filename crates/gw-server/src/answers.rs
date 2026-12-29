//! Routes that no provider is needed for: lists, details, key and usage reports, token counts,
//! quotes and metrics. The answers come from `gw-discovery`. Here they get their caller, slot and
//! minute.

use crate::app::{Shared, Stop, bad_body, body, dialect, has_query, operation};
use crate::auth::Accept;
use crate::build::balances;
use gw_discovery::{Discovery, Estimate, Query};
use gw_http_server::Exchange;
use gw_store_local::RateHeaders;
use gw_types::{
    ApiRequest, Caller, ErrorKind, GatewayError, HttpRequest, MinuteAnswer, MinuteStore, Rendered,
    StoreError, Target, render,
};
use std::sync::Arc;

const MODELS: &str = "/v1/models";
const CHAT: &str = "/v1/chat/completions";
const DETAILS: [&str; 6] = [
    MODELS,
    "/v1/model/info",
    "/v1/model_group/info",
    "/v1/utils/supported_openai_params",
    "/v1/key/info",
    "/v1/usage/self",
];
const COUNTER: &str = "/v1/utils/token_counter";
const QUOTE: &str = "/v1/cost/estimate";

/// Python's routes for objects that providers or the gateway keep.
fn is_object(route: &str) -> bool {
    object(route).is_some()
}

/// The first part of such a route, without what the client put behind it.
pub(crate) fn object(route: &str) -> Option<&'static str> {
    const KNOWN: [&str; 4] = ["/v1/files", "/v1/batches", "/v1/responses/", "/v1beta/interactions"];
    KNOWN.into_iter().find(|start| match *start {
        "/v1beta/interactions" => route == *start,
        start => route.starts_with(start),
    })
}

fn not_found() -> Stop {
    Stop::Refuse(GatewayError::not_found("Not Found"))
}

impl Shared {
    fn exists(&self, route: &str) -> Option<&'static str> {
        if operation(route).is_some() {
            return Some("POST");
        }
        match route {
            "/v1/key/info" => self.discovery.serves_key_info().then_some("GET"),
            "/v1/usage/self" => self.discovery.serves_self_usage().then_some("GET"),
            COUNTER => self.counter.is_some().then_some("POST"),
            QUOTE => self.discovery.serves_quotes().then_some("POST"),
            "/metrics" => self.metrics.is_some().then_some("GET"),
            _ => DETAILS.contains(&route).then_some("GET"),
        }
    }

    /// Everything but inference.
    pub(crate) async fn local(
        &self,
        req: &mut HttpRequest,
        route: &str,
        out: &mut dyn Exchange,
    ) -> Result<(), Stop> {
        if let Some(alias) = route.strip_prefix("/v1/models/").filter(|alias| !alias.is_empty()) {
            if req.method != "GET" {
                return self.wrong_method("GET", dialect(req, route));
            }
            let caller = self.authenticate(req, Accept::Usual, MODELS).await?;
            let anthropic = req.header_values("anthropic-version").next().is_some();
            return Err(Stop::Say(self.discovery.retrieve(&caller, alias, anthropic)?));
        }
        let Some(method) = self.exists(route) else {
            if is_object(route) {
                return Err(Stop::Python("managed_objects"));
            }
            return Err(self.elsewhere(req, route));
        };
        if req.method != method {
            return self.wrong_method(method, dialect(req, route));
        }
        let query = Query::parse(req.query.as_deref());
        if route == "/metrics" {
            return self.scrape(req, &query, out).await;
        }
        if route == COUNTER || route == QUOTE {
            return self.estimate(req, route, &query, out).await;
        }
        let grant = match route {
            "/v1/key/info" | "/v1/usage/self" => route,
            _ => MODELS,
        };
        let caller = self.authenticate(req, Accept::Usual, grant).await?;
        let answer = match route {
            MODELS => {
                if self.owner.pools_elsewhere() && has_query(req) {
                    return Err(Stop::Python("pool"));
                }
                let anthropic = req.header_values("anthropic-version").next().is_some();
                let cooling = |alias: &str| self.cooling(&caller, alias);
                self.discovery.list(&caller, &query, anthropic, &cooling)?
            }
            "/v1/utils/supported_openai_params" => self.discovery.chat_params(&caller, &query)?,
            "/v1/usage/self" => {
                let client = self.discovery.check_usage(&caller, &query)?;
                let found = match (&self.config.budget, &self.ledger) {
                    (Some(budget), Some(ledger)) => balances(budget, &**ledger, client).await,
                    _ => Err(StoreError::Unavailable),
                };
                Discovery::usage(found)?
            }
            _ => {
                let body = has_body(out).await?;
                self.still_granted(req, Accept::Usual, grant, &caller).await?;
                match route {
                    "/v1/model/info" => self.discovery.model_info(&caller, &query, body)?,
                    "/v1/model_group/info" => {
                        self.discovery.model_group_info(&caller, &query, body)?
                    }
                    _ => self.discovery.key_info(&caller, &query, body)?,
                }
            }
        };
        Err(Stop::Say(answer))
    }

    /// An unknown path. Starlette sends a client to the same path with or without a last slash, if
    /// that one exists.
    fn elsewhere(&self, req: &HttpRequest, route: &str) -> Stop {
        if self.owner.attached() {
            return Stop::Python("route");
        }
        let other = match route.strip_suffix('/') {
            Some(short) => short.to_owned(),
            None => format!("{route}/"),
        };
        if self.exists(&other).is_none() || route.starts_with("/v1/key/info/") {
            return not_found();
        }
        let host = req.header_values("host").next().map(|host| String::from_utf8_lossy(host));
        let query = req.query.as_ref().map_or(String::new(), |query| format!("?{query}"));
        let at = format!("http://{}{other}{query}", host.unwrap_or_default());
        if !at.bytes().all(|b| matches!(b, b'!'..=b'~')) {
            return not_found();
        }
        Stop::Say(Rendered {
            status: 307,
            headers: vec![("location", at)],
            body: bytes::Bytes::new(),
        })
    }

    fn cooling(&self, caller: &Caller, alias: &str) -> bool {
        let tag = self.config.access.routing_tag(caller, alias);
        let groups = self.pools.get(alias).into_iter().flatten();
        let mut own = groups.filter(|group| group.tag.as_deref() == tag);
        own.next().is_some_and(|group| group.pool.all_cooling())
    }

    async fn scrape(
        &self,
        req: &HttpRequest,
        query: &Query,
        out: &mut dyn Exchange,
    ) -> Result<(), Stop> {
        let Some((metrics, access)) = &self.metrics else { return Err(not_found()) };
        let tokens: Vec<&[u8]> = req.header_values("authorization").map(|v| &**v).collect();
        let api_key = req.header_values("x-api-key").next().is_some();
        // The token is checked without waiting for a body.
        let checked = access.scrape(metrics, &tokens, api_key, query, false)?;
        if has_body(out).await? {
            access.scrape(metrics, &tokens, api_key, query, true)?;
        }
        Err(Stop::Say(checked))
    }

    async fn estimate(
        &self,
        req: &mut HttpRequest,
        route: &str,
        query: &Query,
        out: &mut dyn Exchange,
    ) -> Result<(), Stop> {
        let kind = if route == COUNTER { Estimate::Tokens } else { Estimate::Cost };
        let caller = self.authenticate(req, Accept::Usual, CHAT).await?;
        self.discovery.check_estimate(&caller, query, kind)?;
        let limit = kind.max_bytes() as u64;
        let room = self.memory.open(caller.client.as_deref());
        let body = body(&room, limit, out).await?.map_err(|error| match error {
            gw_http_server::BodyError::TooLarge => kind.too_large().into(),
            other => bad_body(other),
        })?;
        self.still_granted(req, Accept::Usual, CHAT, &caller).await?;
        if kind == Estimate::Cost {
            let plan = self.discovery.plan_quote(&caller, query, &body)?;
            // Hypothetical tokens don't count against the minute limit.
            let answer = self.with_slot(&caller, async {
                let rates = self.charge(&caller, plan.alias(), 0).await?;
                Ok(with_rates(self.discovery.quote(&caller, &plan)?, &rates))
            });
            return Err(Stop::Say(answer.await?));
        }
        let Some(counter) = self.counter.clone() else { return Err(not_found()) };
        let plan = Arc::new(self.discovery.plan_count(&caller, query, &body)?);
        let answer = self.with_slot(&caller, async {
            let work = plan.clone();
            let counted = tokio::task::spawn_blocking(move || work.count(&counter)).await;
            let total = counted.map_err(|_| {
                GatewayError::local(ErrorKind::Transport, 500, "Internal gateway error")
            })??;
            let rates = self.charge(&caller, plan.alias(), total).await?;
            Ok(with_rates(plan.reply(total), &rates))
        });
        Err(Stop::Say(answer.await?))
    }

    /// Google's `countTokens`, answered with the local estimate.
    pub(crate) async fn google_count(
        &self,
        caller: &Caller,
        _target: &Target,
        request: &ApiRequest,
    ) -> Stop {
        let answer = self.with_slot(caller, async {
            let (tokens, _) = gw_bridges::google::count_tokens(request)?;
            let rates = self.charge(caller, &request.alias, tokens).await?;
            let body = gw_bridges::google::count_reply(tokens);
            let page = Rendered { status: 200, headers: Vec::new(), body: body.into() };
            Ok(with_rates(page, &rates))
        });
        match answer.await {
            Ok(page) => Stop::Say(page),
            Err(stop) => stop,
        }
    }

    async fn with_slot(
        &self,
        caller: &Caller,
        answer: impl Future<Output = Result<Rendered, Stop>>,
    ) -> Result<Rendered, Stop> {
        let Some(slots) = &self.slots else { return answer.await };
        let unavailable =
            || GatewayError::local(ErrorKind::Limit, 403, "Gateway concurrency limit unavailable");
        let client = caller.client.as_deref().ok_or_else(unavailable)?;
        let ticket = match slots.acquire(client).await {
            Ok(Some(ticket)) => ticket,
            Ok(None) => {
                let text = "Gateway concurrency limit exceeded";
                return Err(GatewayError::limit("rate_limit_exceeded", text).into());
            }
            Err(StoreError::Missing) => return Err(unavailable().into()),
            Err(_) => {
                let text = "Gateway concurrency unavailable";
                return Err(GatewayError::local(ErrorKind::Unavailable, 503, text).into());
            }
        };
        let result = answer.await;
        slots.release(ticket).await;
        result
    }

    /// Spend minutes, but no budget, on a call that no provider gets.
    async fn charge(&self, caller: &Caller, alias: &str, tokens: u64) -> Result<RateHeaders, Stop> {
        let mut rates = RateHeaders::default();
        let Some(minutes) = &self.minutes else { return Ok(rates) };
        let client = caller.client.as_deref().unwrap_or_default();
        let text = "Gateway rate limit unavailable";
        let answer = match MinuteStore::charge(&**minutes, client, alias, tokens).await {
            Ok(answer) => answer,
            Err(StoreError::Missing) => {
                return Err(GatewayError::local(ErrorKind::Limit, 403, text).into());
            }
            Err(_) => return Err(GatewayError::local(ErrorKind::Unavailable, 503, text).into()),
        };
        rates.record(&answer, tokens);
        let MinuteAnswer::Refused { retry_after, .. } = answer else { return Ok(rates) };
        let error = GatewayError {
            retry_after: retry_after.map(|seconds| seconds.to_string()),
            ..GatewayError::limit("rate_limit_exceeded", "Gateway rate limit exceeded")
        };
        Err(Stop::Say(with_rates(render(&error, gw_types::Dialect::OpenAi), &rates)))
    }
}

fn with_rates(mut page: Rendered, rates: &RateHeaders) -> Rendered {
    page.headers.extend(rates.render(page.status));
    page
}

/// Whether the request has any body byte. Stops at the first one.
async fn has_body(out: &mut dyn Exchange) -> Result<bool, Stop> {
    loop {
        match out.next_body().await.map_err(bad_body)? {
            None => return Ok(false),
            Some(piece) if !piece.is_empty() => return Ok(true),
            Some(_) => {}
        }
    }
}
