//! Complete replies, and the reader behind every prepared request.

use crate::json::{self, encode, quoted, replaced, text, tree, utf8};
use crate::mask::{Encrypted, failed, rewrite};
use crate::stream::Stage;
use crate::{compaction, customer};
use bytes::Bytes;
use gw_types::{
    BufferedReply, Family, GatewayError, JsonText, Operation, ReplyHead, ReplyReader, Secret,
    StreamStage, Value,
};
use gw_wire::observe;
use std::sync::Arc;

/// The rules a reply must follow.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    Plain,
    Azure,
    Customer {
        /// The client's output limit. A reply over it is not believed.
        limit: Option<u64>,
    },
    InputTokens,
    Compact,
}

pub(crate) struct Reader {
    pub kind: Kind,
    pub op: Operation,
    pub family: Family,
    pub alias: Arc<str>,
    pub key: Secret,
    pub secrets: Vec<Secret>,
    pub encrypted: Option<Encrypted>,
}

/// A 2xx reply that can't be passed on. The provider may charge for it, so nobody should repeat
/// the request.
fn bad<T>(message: &str) -> Result<T, GatewayError> {
    Err(GatewayError::reply_rejected(message))
}

/// Counting tokens is free, so clients may repeat it.
fn free<T>(message: &str) -> Result<T, GatewayError> {
    Err(GatewayError::provider(502, message))
}

impl Reader {
    fn done(&self, head: &ReplyHead, body: Bytes, data: &Value) -> BufferedReply {
        BufferedReply {
            status: head.status,
            mime: "application/json",
            body,
            outcome: observe::buffered(self.op, self.family, data).outcome(Some(head.status)),
        }
    }

    fn input_tokens(&self, head: &ReplyHead, body: Bytes) -> Result<BufferedReply, GatewayError> {
        let Ok(raw) = JsonText::client(body) else {
            return free("Invalid OpenAI input token count JSON");
        };
        let data = raw.value();
        if !json::exactly(&data, &["object", "input_tokens"])
            || text(&data, "object") != Some("response.input_tokens")
            || !data.get("input_tokens").is_some_and(json::is_count)
        {
            return free("Invalid OpenAI input token count");
        }
        Ok(self.done(head, raw.bytes().clone(), &data))
    }

    fn compact(&self, head: &ReplyHead, body: Bytes) -> Result<BufferedReply, GatewayError> {
        let raw = JsonText::client(body).ok();
        let checked = raw.map(|raw| (raw.value(), raw));
        let Some((data, raw)) = checked.filter(|(data, _)| compaction::reply(data).is_ok()) else {
            return bad("Invalid OpenAI compaction response");
        };
        let body = match raw.member("model") {
            Some(span) => std::str::from_utf8(raw.bytes())
                .ok()
                .and_then(|text| replaced(text, span, &quoted(&self.alias))),
            None => Some(raw.bytes().clone()),
        };
        match body {
            Some(body) => Ok(self.done(head, body, &data)),
            None => bad("Invalid OpenAI compaction response"),
        }
    }

    fn customer(
        &self,
        head: &ReplyHead,
        body: Bytes,
        limit: Option<u64>,
    ) -> Result<BufferedReply, GatewayError> {
        const INVALID: &str = "Invalid customer Responses reply";
        let mut data =
            JsonText::client(body).map_err(|_| GatewayError::reply_rejected(INVALID))?.value();
        if !customer::verified(&data, limit) {
            return Err(customer::reported(&data, INVALID)
                .unwrap_or_else(|| GatewayError::reply_rejected(INVALID)));
        }
        if data.get("model").is_none() {
            data.set("model", (&*self.alias).into());
        }
        rewrite(&mut data, &self.alias, &self.secrets, false);
        let body = encode(&data).ok_or_else(|| GatewayError::reply_rejected(INVALID))?;
        Ok(self.done(head, body.into(), &data))
    }

    fn plain(&mut self, head: &ReplyHead, body: &Bytes) -> Result<BufferedReply, GatewayError> {
        let invalid = || GatewayError::reply_rejected("Invalid OpenAI Responses JSON");
        let source = utf8(body, invalid())?;
        let (mut data, flags) = tree(source).ok_or_else(invalid)?;
        // Python fails to look up such a type while it settles. Azure's own check comes first.
        let odd = self.kind == Kind::Plain
            && matches!(data.get("type"), Some(Value::Array(_) | Value::Object(_)));
        if odd || text(&data, "object") != Some("response") {
            return bad("Invalid OpenAI Responses object");
        }
        let failed = failed(&data);
        rewrite(&mut data, &self.alias, &self.secrets, false);
        if self.kind == Kind::Azure
            && (!matches!(text(&data, "status"), Some("completed" | "failed" | "incomplete"))
                || data.get("type").is_some()
                || data.get("response").is_some())
        {
            return bad("Invalid terminal Azure response");
        }
        if failed && let Some(encrypted) = &mut self.encrypted {
            encrypted.withhold(&mut data);
        }
        let body = if flags.unencodable {
            None
        } else if failed || flags.repeated {
            encode(&data).map(Bytes::from)
        } else {
            match json::Members::read(source, false).and_then(|members| members.span("model")) {
                Some(span) => replaced(source, span, &quoted(&self.alias)),
                // Without the byte order mark.
                None => Some(body.slice(body.len() - source.len()..)),
            }
        };
        let reply = self.done(head, Bytes::new(), &data);
        match body {
            Some(body) => Ok(BufferedReply { body, ..reply }),
            // The provider finished and may charge, although the client can't have the text.
            None => Err(GatewayError {
                proof: reply.outcome.proof,
                ..GatewayError::reply_rejected("Upstream response could not be encoded as JSON")
            }),
        }
    }
}

impl ReplyReader for Reader {
    fn buffered(
        mut self: Box<Self>,
        head: &ReplyHead,
        body: Bytes,
    ) -> Result<BufferedReply, GatewayError> {
        match self.kind {
            Kind::InputTokens => self.input_tokens(head, body),
            Kind::Compact => self.compact(head, body),
            Kind::Customer { limit } => self.customer(head, body, limit),
            Kind::Plain | Kind::Azure => self.plain(head, &body),
        }
    }

    fn stream(self: Box<Self>, head: &ReplyHead) -> Box<dyn StreamStage> {
        match self.kind {
            Kind::Customer { limit } => Box::new(customer::Stage::new(*self, head, limit)),
            _ => Box::new(Stage::new(*self)),
        }
    }
}
