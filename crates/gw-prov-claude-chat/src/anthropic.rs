//! `providers/anthropic_chat.py`

use crate::reply::{ClaudeReply, Context};
use crate::request::{Host, translate};
use crate::{include_usage, now, read, size};
use bytes::Bytes;
use gw_types::{
    ApiRequest, AuthStyle, Body, Clock, GatewayError, Outbound, Prepared, Target, Translator,
};
use std::sync::Arc;

const URL: &str = "https://api.anthropic.com/v1/messages";
const VERSION: &str = "2023-06-01";
const SCHEMA_BETA: &str = "structured-outputs-2025-11-13";
/// A login token of a person, not an API key.
const OAUTH_PREFIX: &str = "sk-ant-oat";

/// Output limits from the pinned catalog. All of these models also take schemas.
const OUTPUT_LIMITS: [(&str, u64); 21] = [
    ("claude-fable-5", 128_000),
    ("claude-fable-5-1", 128_000),
    ("claude-haiku-4-5", 64_000),
    ("claude-haiku-4-5-20251001", 64_000),
    ("claude-mythos-5", 128_000),
    ("claude-mythos-5-1", 128_000),
    ("claude-mythos-preview", 128_000),
    ("claude-opus-4-5", 64_000),
    ("claude-opus-4-5-20251101", 64_000),
    ("claude-opus-4-6", 128_000),
    ("claude-opus-4-6-20260205", 128_000),
    ("claude-opus-4-7", 128_000),
    ("claude-opus-4-7-20260416", 128_000),
    ("claude-opus-4-8", 128_000),
    ("claude-opus-5", 128_000),
    ("claude-opus-5-5", 128_000),
    ("claude-sonnet-4-5", 64_000),
    ("claude-sonnet-4-5-20250929", 64_000),
    ("claude-sonnet-4-6", 128_000),
    ("claude-sonnet-5", 128_000),
    ("claude-sonnet-5-5", 128_000),
];
/// For models that the catalog doesn't know.
pub(crate) const FALLBACK_LIMIT: u64 = 4096;

fn output_limit(model: &str) -> Option<u64> {
    OUTPUT_LIMITS.iter().find(|(name, _)| *name == model).map(|(_, limit)| *limit)
}

/// `claude-[a-zA-Z0-9._-]+`
fn is_claude(model: &str) -> bool {
    model.strip_prefix("claude-").is_some_and(|rest| {
        !rest.is_empty() && rest.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    })
}

/// Chat through Anthropic's Messages API.
#[derive(Clone)]
pub struct AnthropicChat {
    clock: Arc<dyn Clock>,
}

impl AnthropicChat {
    /// The clock gives replies their `created` time.
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self { clock }
    }
}

impl Translator for AnthropicChat {
    /// Any name that isn't blank or padded, as in Python. A request for a model that isn't a
    /// Claude model is refused.
    fn supports(&self, model: &str) -> bool {
        !model.is_empty() && model == model.trim()
    }

    fn prepare(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        let refuse = || GatewayError::unsupported("Invalid or unsupported Anthropic chat request");
        let (body, edited) = read(req)?;
        let key = target.key.expose();
        let usable = !key.is_empty()
            && key.bytes().all(|c| c.is_ascii_graphic())
            && !key.starts_with(OAUTH_PREFIX);
        if !usable || !is_claude(&target.model) {
            return Err(refuse());
        }
        let known = output_limit(&target.model);
        let limit = known.unwrap_or(FALLBACK_LIMIT);
        let host = Host::Anthropic { schemas: known.is_some(), model: &target.model };
        let sent = translate(&body, host, limit, req.text.bytes().len()).ok_or_else(refuse)?;
        let added = crate::vertex::has_no_limit(&body).then_some(limit);
        let call = size::call(req, target, &body, edited, added)?;

        let mut headers = vec![
            ("accept", "*/*".to_owned()),
            ("anthropic-version", VERSION.to_owned()),
            ("content-type", "application/json".to_owned()),
        ];
        if sent.schema {
            headers.push(("anthropic-beta", SCHEMA_BETA.to_owned()));
        }
        Ok(Prepared {
            out: Outbound {
                url: URL.to_owned(),
                headers,
                auth: AuthStyle::XApiKey,
                body: Body::Owned(Bytes::from(sent.body)),
            },
            call,
            reply: Box::new(ClaudeReply(Context {
                family: target.family,
                alias: req.alias.clone(),
                key: target.key.clone(),
                now: now(&*self.clock),
                include_usage: include_usage(&body),
                hide_thinking: true,
            })),
        })
    }

    fn chat_options(&self, model: &str) -> &'static [&'static str] {
        // `response_format` comes last, because unknown models go without it.
        const ALL: &[&str] = &[
            "max_completion_tokens",
            "max_tokens",
            "parallel_tool_calls",
            "stop",
            "stream",
            "stream_options",
            "temperature",
            "tool_choice",
            "tools",
            "top_p",
            "response_format",
        ];
        match (is_claude(model), output_limit(model)) {
            (true, Some(_)) => ALL,
            (true, None) => ALL.split_last().map_or(&[], |(_, rest)| rest),
            _ => &[],
        }
    }
}
