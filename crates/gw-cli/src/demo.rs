//! `demo`: authenticated buffered and streaming Chat in memory. Replaces `standalone_demo.py`.
//!
//! It opens no socket and reads none of the caller's settings. [`provider`] plays OpenAI. The
//! server binary passes its own application through [`crate::Host::demo`]. Without one, [`Direct`]
//! loads the configuration and runs the real translator, but no limits, stores or HTTP.

use crate::Io;
use crate::request::{Answer, Refused, object};
use bytes::Bytes;
use gw_policy_config::{Config, KeySource, Route};
use gw_prov_openai::OpenAiChat;
use gw_types::{
    ApiRequest, BoxFuture, JsonText, Operation, PyStyle, ReplyHead, Translator, Value, py_dumps,
};
use std::ffi::OsString;

const HELP: &str = "\
usage: forgebench-gateway demo

Run authenticated buffered and streaming Chat requests entirely in memory.
It needs no configuration, no provider key and no network.";

const TOKEN: &str = "offline-only-gateway-token";
const PROVIDER_KEY: &str = "offline-only-provider-placeholder";
const CHAT: &str = "/v1/chat/completions";

fn setting(name: &str) -> Option<String> {
    let value = match name {
        "FORGEBENCH_GATEWAY_MODELS" => r#"{"chat":"openai/gpt-4o-mini"}"#,
        "FORGEBENCH_GATEWAY_TOKEN" => TOKEN,
        "OPENAI_API_KEY" => PROVIDER_KEY,
        _ => return None,
    };
    Some(value.to_owned())
}

/// A status and the body in the pieces in which it arrived.
pub struct Reply {
    /// HTTP status.
    pub status: u16,
    /// The body.
    pub chunks: Vec<Bytes>,
}

impl Reply {
    fn body(&self) -> Bytes {
        self.chunks.concat().into()
    }
}

/// Stands in for the provider: the `authorization` header and the body in, the answer out.
pub type Provider = fn(&str, &[u8]) -> Reply;

/// A gateway that can be called without a network.
pub trait Application {
    /// Answer one `POST` with the value of its `authorization` header, if it has one.
    fn post<'a>(
        &'a self,
        path: &'a str,
        authorization: Option<&'a str>,
        body: Bytes,
    ) -> BoxFuture<'a, Reply>;
}

/// Builds an application that sends every provider request to `provider`.
pub type Build = fn(Config, Provider) -> Box<dyn Application>;

fn dumps(value: &Value) -> Answer<String> {
    Ok(py_dumps(value, PyStyle::Default)?)
}

/// Answer one OpenAI Chat Completions request as the provider would.
pub fn provider(authorization: &str, body: &[u8]) -> Reply {
    let refused = |status, text: &str| {
        let error = object([("error", object([("message", text.into())]))]);
        Reply { status, chunks: vec![dumps(&error).unwrap_or_default().into()] }
    };
    if authorization != format!("Bearer {PROVIDER_KEY}") {
        return refused(401, "Expected the provider key");
    }
    echo(body).unwrap_or_else(|Refused| refused(400, "Expected a Chat request"))
}

fn echo(body: &[u8]) -> Answer<Reply> {
    let body = JsonText::provider(Bytes::copy_from_slice(body))?.value();
    let model = body.get("model").and_then(Value::as_str).ok_or(Refused)?;
    let last = body.get("messages").and_then(Value::as_array).and_then(<[Value]>::last);
    let said = last.and_then(|last| last.get("content")).and_then(Value::as_str).ok_or(Refused)?;
    let text = format!("Echo from {model}: {said}");
    let usage = || {
        object([
            ("prompt_tokens", 3u64.into()),
            ("completion_tokens", 4u64.into()),
            ("total_tokens", 7u64.into()),
        ])
    };
    let base = |kind: &str, choices: Vec<Value>| {
        object([
            ("id", "chatcmpl-synthetic".into()),
            ("created", 0u64.into()),
            ("model", model.into()),
            ("object", kind.into()),
            ("choices", choices.into()),
        ])
    };
    let choice = |name: &str, content: Value, finish: Value| {
        object([("index", 0u64.into()), (name, content), ("finish_reason", finish)])
    };
    if body.get("stream").and_then(Value::as_bool) != Some(true) {
        let message = object([("role", "assistant".into()), ("content", text.into())]);
        let mut reply = base("chat.completion", vec![choice("message", message, "stop".into())]);
        reply.set("usage", usage());
        return Ok(Reply { status: 200, chunks: vec![dumps(&reply)?.into()] });
    }
    let kind = "chat.completion.chunk";
    let (start, rest) = text.split_at_checked(5).unwrap_or((&text, ""));
    let mut events: Vec<Value> = [start, rest]
        .into_iter()
        .map(|part| {
            let delta = object([("content", part.into())]);
            base(kind, vec![choice("delta", delta, Value::Null)])
        })
        .collect();
    events.push(base(kind, vec![choice("delta", object([]), "stop".into())]));
    let mut last = base(kind, vec![]);
    last.set("usage", usage());
    events.push(last);
    let mut chunks = Vec::new();
    for event in &events {
        chunks.push(format!("data: {}\n\n", dumps(event)?).into());
    }
    chunks.push(Bytes::from_static(b"data: [DONE]\n\n"));
    Ok(Reply { status: 200, chunks })
}

/// The shared token, one alias and one translator.
pub struct Direct {
    config: Config,
    provider: Provider,
}

impl Direct {
    /// For [`Build`].
    pub fn build(config: Config, provider: Provider) -> Box<dyn Application> {
        Box::new(Self { config, provider })
    }

    /// The error is a status.
    fn answer(&self, path: &str, authorization: Option<&str>, body: Bytes) -> Result<Reply, u16> {
        let KeySource::SharedToken(token) = &self.config.auth.source else { return Err(401) };
        let given = authorization.and_then(|value| value.strip_prefix("Bearer "));
        if !given.is_some_and(|given| token.matches(given)) {
            return Err(401);
        }
        if path != CHAT {
            return Err(404);
        }
        let text = JsonText::client(body).map_err(|_| 400u16)?;
        let member = |name: &str| text.member_value(name);
        let alias = member("model").and_then(|name| name.as_str().map(str::to_owned));
        let Some(Route::Single(target)) = alias.as_ref().and_then(|a| self.config.routes.get(a))
        else {
            return Err(404);
        };
        let stream = member("stream") == Some(Value::Bool(true));
        let request = ApiRequest {
            op: Operation::Chat,
            alias: alias.unwrap_or_default().into(),
            stream,
            text,
            upload: None,
            headers: vec![],
        };
        let chat = OpenAiChat::new(target.family.0).ok_or(404u16)?;
        let prepared =
            chat.prepare(&request, target).map_err(|error| error.status.unwrap_or(502))?;
        let key = format!("Bearer {}", target.key.expose());
        let reply = (self.provider)(&key, &prepared.out.body.parts().concat());
        if reply.status != 200 {
            return Err(502);
        }
        let head = ReplyHead { status: reply.status, headers: vec![] };
        if !stream {
            let reply = prepared.reply.buffered(&head, reply.body()).map_err(|_| 502u16)?;
            return Ok(Reply { status: reply.status, chunks: vec![reply.body] });
        }
        let mut stage = prepared.reply.stream(&head);
        let mut chunks = Vec::new();
        for chunk in &reply.chunks {
            let mut out = Vec::new();
            stage.feed(chunk, &mut out).map_err(|_| 502u16)?;
            chunks.push(out.into());
        }
        let mut out = Vec::new();
        stage.finish(&mut out).map_err(|_| 502u16)?;
        chunks.push(out.into());
        Ok(Reply { status: 200, chunks })
    }
}

impl Application for Direct {
    fn post<'a>(
        &'a self,
        path: &'a str,
        authorization: Option<&'a str>,
        body: Bytes,
    ) -> BoxFuture<'a, Reply> {
        let reply = self.answer(path, authorization, body);
        let reply = reply.unwrap_or_else(|status| Reply { status, chunks: vec![] });
        Box::pin(async move { reply })
    }
}

pub(crate) fn run(args: &[OsString], io: &mut Io<'_>, build: Option<Build>) -> u8 {
    match args {
        [] => {}
        [help] if help == "-h" || help == "--help" => return io.answer(HELP),
        _ => return io.misuse(HELP),
    }
    match crate::valkey::block_on(talk(io, build.unwrap_or(Direct::build))) {
        Ok(code) => code,
        Err(Refused) => io.fail("The demo could not run."),
    }
}

async fn talk(io: &mut Io<'_>, build: Build) -> Answer<u8> {
    let config = gw_policy_config::load(&setting).map_err(|_| Refused)?;
    let gateway = build(config, provider);
    let ask = |stream: &str| -> Bytes {
        let messages = r#"[{"role": "user", "content": "Say hello."}]"#;
        format!(r#"{{"model": "chat", "messages": {messages}{stream}}}"#).into()
    };
    let token = format!("Bearer {TOKEN}");

    let denied = gateway.post(CHAT, None, ask("")).await;
    if denied.status != 401 {
        return Ok(io.fail("Expected a 401 for an unauthenticated request"));
    }
    io.answer(&format!("Without a token {}", denied.status));

    let reply = gateway.post(CHAT, Some(&token), ask("")).await;
    let text = |choice: &Value, part: &str| -> Option<String> {
        Some(choice.get(part)?.get("content")?.as_str()?.to_owned())
    };
    let buffered = (reply.status == 200).then(|| JsonText::provider(reply.body()).ok()).flatten();
    let buffered = buffered
        .and_then(|body| text(body.value().get("choices")?.as_array()?.first()?, "message"));
    let Some(buffered) = buffered else {
        return Ok(io.fail("Expected a complete buffered reply"));
    };
    io.answer(&format!("Buffered reply {buffered}"));

    let reply = gateway.post(CHAT, Some(&token), ask(r#", "stream": true"#)).await;
    let body = String::from_utf8_lossy(&reply.body()).into_owned();
    let mut streamed = String::new();
    let mut done = false;
    for event in body.lines().filter_map(|line| line.strip_prefix("data: ")) {
        if event == "[DONE]" {
            done = true;
            break;
        }
        let event = JsonText::provider(Bytes::copy_from_slice(event.as_bytes()))?.value();
        for choice in event.get("choices").and_then(Value::as_array).unwrap_or_default() {
            streamed.push_str(&text(choice, "delta").unwrap_or_default());
        }
    }
    if reply.status != 200 || !done || streamed.is_empty() || streamed != buffered {
        return Ok(io.fail("Expected a complete stream matching the buffered reply"));
    }
    Ok(io.answer(&format!("Streamed reply {streamed}")))
}
