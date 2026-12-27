//! The routes of ../SPEC.md on top of `Exchange`: authenticate, check, reserve, forward, settle.
use bytes::Bytes;
use gw_http_server::{Exchange, Service, refuse_body};
use gw_types::{BoxFuture, HttpRequest};
use sha2::{Digest, Sha256};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

use crate::http::put_int;
use crate::json::{self, Kind};
use crate::ledger::{Hold, Refusal, now};
use crate::upstream::{Failed, Response};
use crate::{App, Client, Family, Route};

pub const CHAT: &str = "/v1/chat/completions";
pub const MESSAGES: &str = "/v1/messages";
const MAX_BODY: u64 = 16 << 20;
const MAX_REPLY: usize = 64 << 20;
const MAX_ERROR: usize = 64 << 10;
const MAX_EVENT: usize = 16 << 20;

fn error_body(status: u16, message: &str, anthropic: bool) -> String {
    let (kind, code) = match status {
        401 => ("authentication_error", "invalid_api_key"),
        403 => ("permission_error", "permission_denied"),
        404 => ("not_found_error", "not_found"),
        413 => ("request_too_large", "request_too_large"),
        429 => ("rate_limit_error", "insufficient_quota"),
        400..500 => ("invalid_request_error", "invalid_request"),
        _ => ("api_error", "gateway_error"),
    };
    if anthropic {
        format!(r#"{{"type":"error","error":{{"type":"{kind}","message":"{message}"}}}}"#)
    } else {
        format!(
            r#"{{"error":{{"message":"{message}","type":"{kind}","param":null,"code":"{code}"}}}}"#
        )
    }
}

type Headers = Vec<(String, String)>;

fn mime(value: &[u8]) -> Headers {
    vec![("content-type".into(), String::from_utf8_lossy(value).into_owned())]
}

impl Service for App {
    fn call<'a>(&'a self, req: HttpRequest, out: &'a mut dyn Exchange) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let chat = out.route() != MESSAGES;
            let mut turn = Turn { app: self, out, chat, version: b"2023-06-01".to_vec() };
            if let Err((status, message)) = turn.run(&req).await {
                turn.fail(status, &message).await;
            }
        })
    }
}

/// The client whose key this is. Exactly one credential may be given.
fn client<'a>(app: &'a App, req: &HttpRequest) -> Option<&'a Client> {
    let mut token = None;
    for (name, value) in &req.headers {
        let found = if name.eq_ignore_ascii_case("authorization") {
            value
                .split_at_checked(7)
                .filter(|(s, _)| s.eq_ignore_ascii_case(b"bearer "))
                .map_or(&b""[..], |(_, t)| t)
        } else if name.eq_ignore_ascii_case("x-api-key") {
            value
        } else {
            continue;
        };
        if token.replace(found).is_some() {
            return None;
        }
    }
    let digest: [u8; 32] = Sha256::digest(token?).into();
    app.clients.get(&digest).filter(|c| c.expires_at.is_none_or(|t| now() < t as f64))
}

struct Turn<'a> {
    app: &'a App,
    out: &'a mut dyn Exchange,
    chat: bool,
    version: Vec<u8>,
}

type Done = Result<(), (u16, String)>;

fn no(status: u16, message: &str) -> Done {
    Err((status, message.into()))
}

impl Turn<'_> {
    async fn fail(&mut self, status: u16, message: &str) {
        let body = error_body(status, message, !self.chat);
        let _ = self.out.buffered(status, mime(b"application/json"), body.into()).await;
    }

    async fn run(&mut self, req: &HttpRequest) -> Done {
        let client = client(self.app, req);
        let client = match (req.method.as_str(), self.out.route(), client) {
            ("GET", "/health/readiness", _) => {
                let body = Bytes::from_static(br#"{"status":"healthy"}"#);
                let _ = self.out.buffered(200, mime(b"application/json"), body).await;
                return Ok(());
            }
            ("POST", CHAT | MESSAGES, None) => return no(401, "Invalid or missing API key"),
            ("POST", CHAT, Some(c)) if c.chat => c,
            ("POST", MESSAGES, Some(c)) if c.messages => c,
            ("POST", CHAT | MESSAGES, _) => {
                return no(403, "Operation not permitted for this key");
            }
            (_, CHAT | MESSAGES | "/health/readiness", _) => return no(405, "Method not allowed"),
            _ => return no(404, "Not found"),
        };
        if let Some(version) = req.header_values("anthropic-version").last() {
            if version.len() > 64 || !version.iter().all(u8::is_ascii_graphic) {
                return no(400, "Invalid anthropic-version");
            }
            self.version = version.to_vec();
        }
        match self.out.read_body(MAX_BODY).await {
            Ok(body) => self.forward(client, &body).await,
            Err(e) => {
                refuse_body(self.out, e).await;
                Ok(())
            }
        }
    }

    async fn forward(&mut self, client: &Client, body: &[u8]) -> Done {
        let mut req = match json::request(body) {
            Ok(req) => req,
            Err(e) => return no(400, &format!("Invalid JSON body: {e}")),
        };
        let family = if self.chat { Family::Openai } else { Family::Anthropic };
        let model =
            req.model.take().and_then(|(range, name)| Some((range, client.models.get(&name)?)));
        let Some((range, route)) = model.filter(|(_, route)| route.family == family) else {
            return no(404, "Model not found or not available to this key");
        };
        let output = req.max_output.unwrap_or((req.input / 2).max(16));
        let price = self.app.price;
        let hold = match client.budget.reserve(price.cost(req.input, output), !req.stream).await {
            Ok(hold) => hold,
            Err(Refusal::Exceeded) => return no(429, "Gateway budget exceeded"),
            Err(_) => return no(503, "Gateway budget unavailable"),
        };
        let mut edits: Vec<(Range<usize>, &[u8])> = vec![(range, &route.upstream)];
        if let (Some((range, new)), true) = (req.usage_edit.take(), self.chat) {
            edits.push((range, new.as_bytes()));
        }
        edits.sort_by_key(|e| e.0.start);
        let head = self.request_head(body.len(), &edits, req.stream);
        let mut parts: Vec<&[u8]> = vec![&head];
        let mut from = 0;
        for (range, new) in &edits {
            parts.extend([&body[from..range.start], new]);
            from = range.end;
        }
        parts.push(&body[from..]);
        // Polled in order, so a client that has already left costs nothing.
        let dispatched = AtomicBool::new(false);
        let answer = tokio::select! {
            biased;
            () = self.out.gone() => None,
            answer = self.app.upstream.send(&parts, &dispatched) => Some(answer),
        };
        let mut answer = match answer {
            Some(Ok(answer)) => answer,
            failed => {
                let actual = if dispatched.load(SeqCst) { None } else { Some(0) };
                let _ = client.budget.settle(&hold, actual).await;
                return match failed {
                    Some(Err(Failed(status))) => no(status, "Upstream request failed"),
                    _ => Ok(()),
                };
            }
        };
        let events = answer.content_type.to_ascii_lowercase().starts_with(b"text/event-stream");
        if req.stream && events && answer.status < 300 {
            self.stream(client, answer, &hold, route, req.asked_usage).await;
            return Ok(());
        }
        let limit = if answer.status < 400 { MAX_REPLY } else { 1 << 20 };
        let mut reply = vec![];
        let whole = tokio::select! {
            biased;
            () = self.out.gone() => None,
            whole = async {
                loop {
                    match answer.next(&mut reply).await {
                        Ok(true) => break true,
                        Ok(false) if reply.len() <= limit => {}
                        _ => break false,
                    }
                }
            } => Some(whole),
        };
        let Some(whole) = whole else {
            let _ = client.budget.settle(&hold, None).await;
            return Ok(());
        };
        self.buffered(client, answer, reply, whole, &hold, route).await
    }

    fn request_head(&self, body: usize, edits: &[(Range<usize>, &[u8])], stream: bool) -> Vec<u8> {
        let length = edits.iter().fold(body, |n, (range, new)| n - range.len() + new.len());
        let mut head = Vec::with_capacity(512);
        for part in [
            "POST ",
            if self.chat { CHAT } else { MESSAGES },
            " HTTP/1.1\r\nhost: ",
            &self.app.upstream.host,
            "\r\ncontent-type: application/json\r\naccept: ",
            if stream { "text/event-stream" } else { "application/json" },
            if self.chat { "\r\nauthorization: Bearer " } else { "\r\nx-api-key: " },
            &self.app.provider_key,
            "\r\ncontent-length: ",
        ] {
            head.extend_from_slice(part.as_bytes());
        }
        put_int(&mut head, length);
        if !self.chat {
            head.extend_from_slice(b"\r\nanthropic-version: ");
            head.extend_from_slice(&self.version);
        }
        head.extend_from_slice(b"\r\n\r\n");
        head
    }

    async fn buffered(
        &mut self,
        client: &Client,
        answer: Response,
        mut reply: Vec<u8>,
        whole: bool,
        hold: &Hold,
        route: &Route,
    ) -> Done {
        let status = answer.status;
        let parsed = if whole { json::reply(&reply).ok() } else { None };
        let usage = parsed.as_ref().and_then(|p| p.usage);
        let usage = usage.and_then(|u| if self.chat { u.chat() } else { u.messages() });
        let refused = whole && (400..500).contains(&status) && status != 429;
        let actual = match usage {
            Some((input, output)) => Some(self.app.price.cost(input, output)),
            None if refused => Some(0),
            None => None,
        };
        let settled = client.budget.settle(hold, actual).await.is_ok();
        let mut headers = mime(&answer.content_type);
        if let Some(retry) = &answer.retry_after {
            headers.push(("retry-after".into(), String::from_utf8_lossy(retry).into_owned()));
        }
        if whole {
            self.app.upstream.recycle(answer);
        }
        if !settled {
            return no(503, "Gateway budget unavailable");
        }
        if status >= 400 {
            reply.truncate(MAX_ERROR);
        } else {
            let Some(parsed) = parsed else { return no(502, "Invalid upstream response") };
            if let (Some(range), true) = (parsed.model, self.chat) {
                reply.splice(range, route.alias.iter().copied());
            }
        }
        let _ = self.out.buffered(status, headers, reply.into()).await;
        Ok(())
    }

    async fn stream(
        &mut self,
        client: &Client,
        mut answer: Response,
        hold: &Hold,
        route: &Route,
        asked: bool,
    ) {
        let mut headers = mime(b"text/event-stream");
        headers.push(("cache-control".into(), "no-cache".into()));
        if self.out.start(answer.status, headers).await.is_err() {
            let _ = client.budget.settle(hold, None).await;
            return;
        }
        let mut events =
            Events { chat: self.chat, asked, alias: &route.alias, ..Default::default() };
        let mut raw: Vec<u8> = Vec::with_capacity(16 << 10);
        let (mut scanned, mut out) = (0, vec![]);
        loop {
            let read = tokio::select! {
                biased;
                () = self.out.gone() => {
                    let _ = client.budget.settle(hold, None).await;
                    return;
                }
                read = answer.next(&mut raw) => read,
            };
            if read == Ok(true) && !raw.trim_ascii().is_empty() && !raw.ends_with(b"\n\n") {
                raw.extend_from_slice(b"\n\n"); // A last event without its blank line.
            }
            let mut start = 0;
            let mut valid = raw.len() <= MAX_EVENT;
            while let (true, false, Some(end)) =
                (valid, events.terminal, event_end(&raw, &mut scanned))
            {
                valid = events.take(&raw[start..end], &mut out).is_ok();
                start = end;
            }
            raw.drain(..start);
            scanned -= start.min(scanned);
            let ended = read != Ok(false) || !valid;
            if !out.is_empty() && self.out.chunk(&out).await.is_err() {
                let _ = client.budget.settle(hold, None).await;
                return;
            }
            out.clear();
            if !ended && !events.terminal {
                continue;
            }
            let usage = events.usage();
            // Without its terminal event, only Chat's closing usage chunk proves completion.
            let complete =
                events.terminal || (self.chat && valid && read == Ok(true) && usage.is_some());
            let cost = |(input, output)| self.app.price.cost(input, output);
            let actual = usage.filter(|_| complete).map(cost);
            let settled = client.budget.settle(hold, actual).await.is_ok();
            if !complete || !settled {
                return; // The client sees a truncated stream.
            }
            self.app.upstream.recycle(answer);
            if self.out.chunk(&events.last).await.is_ok() {
                let _ = self.out.end().await;
            }
            return;
        }
    }
}

/// End of the next event, just past its blank line. `at` remembers where to resume.
fn event_end(raw: &[u8], at: &mut usize) -> Option<usize> {
    while let Some(n) = memchr::memchr(b'\n', &raw[*at..]) {
        let next = *at + n + 1;
        match raw[next..] {
            [b'\n', ..] => {
                *at = next + 1;
                return Some(*at);
            }
            [b'\r', b'\n', ..] => {
                *at = next + 2;
                return Some(*at);
            }
            [] | [b'\r'] => {
                *at += n; // Look at this line end again with more input.
                return None;
            }
            _ => *at = next,
        }
    }
    *at = raw.len();
    None
}

#[derive(Default)]
struct Events<'a> {
    chat: bool,
    asked: bool,
    alias: &'a [u8],
    terminal: bool,
    /// The terminal event, held back until settlement.
    last: Vec<u8>,
    chat_usage: Option<(u64, u64)>,
    input: Option<u64>,
    output: Option<u64>,
}

impl Events<'_> {
    fn usage(&self) -> Option<(u64, u64)> {
        if self.chat { self.chat_usage } else { self.input.zip(self.output) }
    }

    fn take(&mut self, event: &[u8], out: &mut Vec<u8>) -> json::Res<()> {
        let mut data: Option<Range<usize>> = None;
        let mut joined: Option<Vec<u8>> = None;
        let mut from = 0;
        for end in memchr::memchr_iter(b'\n', event) {
            let line = &event[from..end];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if let Some(value) = line.strip_prefix(b"data:") {
                let start = from + 5 + value.starts_with(b" ") as usize;
                let range = start..from + line.len();
                match (&data, &mut joined) {
                    (None, _) => data = Some(range),
                    (Some(first), None) => {
                        // A line break in JSON can only be white space.
                        joined = Some([&event[first.clone()], b" ", &event[range]].concat());
                    }
                    (_, Some(text)) => {
                        text.push(b' ');
                        text.extend_from_slice(&event[range]);
                    }
                }
            }
            from = end + 1;
        }
        let Some(range) = data else {
            out.extend_from_slice(event);
            return Ok(());
        };
        let text = joined.as_deref().unwrap_or(&event[range.clone()]);
        if self.chat && text.trim_ascii() == b"[DONE]" {
            self.terminal = true;
            self.last = event.to_vec();
            return Ok(());
        }
        let parsed = json::reply(text)?;
        if !self.chat {
            match parsed.kind {
                Kind::Start => self.input = parsed.opening.and_then(|u| u.messages_input()),
                Kind::Delta => {
                    if let Some(u) = parsed.usage {
                        self.output = match u.output {
                            json::Count::Known(n) => Some(n),
                            _ => None,
                        };
                    }
                }
                Kind::Stop => {
                    self.terminal = true;
                    self.last = event.to_vec();
                    return Ok(());
                }
                Kind::Other => {}
            }
            out.extend_from_slice(event);
            return Ok(());
        }
        if let Some(u) = parsed.usage {
            self.chat_usage = u.chat();
            if parsed.no_choices && !self.asked {
                return Ok(());
            }
        }
        match (parsed.model, &joined) {
            (None, _) => out.extend_from_slice(event),
            (Some(model), None) => {
                out.extend_from_slice(&event[..range.start + model.start]);
                out.extend_from_slice(self.alias);
                out.extend_from_slice(&event[range.start + model.end..]);
            }
            (Some(model), Some(text)) => {
                out.extend_from_slice(b"data: ");
                out.extend_from_slice(&text[..model.start]);
                out.extend_from_slice(self.alias);
                out.extend_from_slice(&text[model.end..]);
                out.extend_from_slice(b"\n\n");
            }
        }
        Ok(())
    }
}
