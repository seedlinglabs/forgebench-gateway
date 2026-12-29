//! What stands between a provider's reply and the client: tool checks, the hidden usage event and
//! the conversion to Messages or Google's format.

use bytes::Bytes;
use gw_attempts::Shape;
use gw_bridges::{Broken, Client, Convert, chat_to_google, chat_to_message, messages_error};
use gw_prov_messages as messages;
use gw_prov_openai::HideUsage;
use gw_types::{
    Dialect, Family, GatewayError, Operation, Outcome, Rendered, StreamStage,
    TOOL_RESPONSE_BLOCKED, render,
};
use std::collections::BTreeSet;
use std::sync::Arc;

/// The format of a client that isn't served in the provider's base format.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Bridged {
    No,
    Messages,
    Google,
}

/// The layers of one request.
pub(crate) struct Layers {
    pub op: Operation,
    pub alias: Arc<str>,
    pub family: Family,
    pub bridged: Bridged,
    /// Functions the reply may call, if the alias restricts them.
    pub offered: Option<Arc<BTreeSet<String>>>,
    /// The request forced one function.
    pub named: bool,
    /// For streamed Chat.
    pub hide: Option<HideUsage>,
    /// `/v1/messages` and its token count, whatever headers the client sent.
    pub messages_route: bool,
}

/// Check a complete reply. Also for a stored one.
pub(crate) fn check_reply(
    op: Operation,
    family: Family,
    reply: Bytes,
    offered: &BTreeSet<String>,
    named: bool,
) -> Result<Bytes, GatewayError> {
    match op {
        Operation::Messages => messages::check_messages_reply(&reply, offered),
        Operation::CountTokens => messages::check_count_reply(&reply),
        Operation::Responses => messages::check_responses_reply(&reply, offered),
        _ if family.0 == "openai_compatible" => {
            messages::check_customer_chat_reply(&reply, offered, named)
        }
        _ => messages::check_chat_reply(&reply, offered).map(|()| reply),
    }
}

impl Shape for Layers {
    fn buffered(&self, reply: Bytes) -> Result<Bytes, GatewayError> {
        let reply = match &self.offered {
            Some(offered) => check_reply(self.op, self.family, reply, offered, self.named)?,
            None => reply,
        };
        match self.bridged {
            Bridged::No => Ok(reply),
            Bridged::Messages => {
                chat_to_message(&reply, &self.alias, self.offered.as_deref()).map(Bytes::from)
            }
            Bridged::Google => chat_to_google(&reply, &self.alias).map(Bytes::from),
        }
    }

    fn stream(&self, inner: Box<dyn StreamStage>) -> Box<dyn StreamStage> {
        let client = match self.bridged {
            // The converter checks each call itself.
            Bridged::Messages => Client::Messages(self.offered.clone()),
            Bridged::Google => Client::Google,
            Bridged::No => {
                let checked = match &self.offered {
                    Some(offered) if self.op == Operation::Messages => {
                        messages::check_messages_stream(inner, (**offered).clone())
                    }
                    Some(offered) if self.op == Operation::Responses => {
                        messages::check_responses_stream(inner, (**offered).clone())
                    }
                    Some(offered) => messages::check_chat_stream(
                        inner,
                        (**offered).clone(),
                        self.family,
                        self.named,
                    ),
                    None => inner,
                };
                return match self.hide {
                    Some(hide) => Box::new(Hidden { inner: checked, hide, all: Vec::new() }),
                    None => checked,
                };
            }
        };
        Box::new(Converted {
            inner,
            convert: client.converter(&self.alias),
            chat: Vec::new(),
            text: String::new(),
            failed: None,
        })
    }

    fn refine(&self, error: GatewayError) -> GatewayError {
        let broken = error.code.as_deref() == Some("upstream_contract_violation");
        if self.offered.is_none() || !broken {
            return error;
        }
        GatewayError {
            code: Some(TOOL_RESPONSE_BLOCKED.to_owned()),
            message: "Tool response not permitted".to_owned(),
            ..error
        }
    }

    fn page(&self, error: &GatewayError, dialect: Dialect) -> Rendered {
        if self.bridged == Bridged::Messages {
            return messages_error(error);
        }
        let blocked = error.code.as_deref() == Some(TOOL_RESPONSE_BLOCKED);
        if blocked && dialect == Dialect::Anthropic && !self.messages_route {
            return render(error, Dialect::OpenAi);
        }
        render(error, dialect)
    }
}

/// Runs last. It sees whole events, because every stage before it writes whole events.
struct Hidden {
    inner: Box<dyn StreamStage>,
    hide: HideUsage,
    all: Vec<u8>,
}

impl Hidden {
    fn pass(&mut self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.hide.apply(&self.all));
        self.all.clear();
    }
}

impl StreamStage for Hidden {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        let result = self.inner.feed(chunk, &mut self.all);
        self.pass(out);
        result
    }
    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        let result = self.inner.finish(&mut self.all);
        self.pass(out);
        result
    }
    fn failure(&mut self, error: &GatewayError, out: &mut Vec<u8>) {
        self.inner.failure(error, &mut self.all);
        self.pass(out);
    }
}

/// Chat events on their way to another format.
struct Converted {
    inner: Box<dyn StreamStage>,
    convert: Box<dyn Convert>,
    chat: Vec<u8>,
    text: String,
    /// Set once the conversion failed. The converter takes nothing after that.
    failed: Option<Broken>,
}

fn broken() -> GatewayError {
    GatewayError::reply_rejected("Upstream stream failed")
}

impl Converted {
    fn flush(&mut self, out: &mut Vec<u8>) {
        out.extend_from_slice(self.text.as_bytes());
        self.text.clear();
    }

    fn pass(&mut self, out: &mut Vec<u8>) -> Result<(), GatewayError> {
        if self.chat.is_empty() {
            return Ok(());
        }
        let result = self.convert.feed(&self.chat, &mut self.text);
        self.chat.clear();
        self.flush(out);
        result.map_err(|kind| {
            self.failed = Some(kind);
            broken()
        })
    }

    /// After a failure only the usage observer inside still cares. If the reply made no sense at
    /// all, Python stops reading, so usage that follows must not count here either.
    fn drained(&mut self) -> bool {
        self.chat.clear();
        self.failed == Some(Broken::ReadTail)
    }
}

impl StreamStage for Converted {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        if self.failed.is_some() {
            if self.drained() {
                let _ = self.inner.feed(chunk, &mut self.chat);
            }
            return Err(broken());
        }
        let result = self.inner.feed(chunk, &mut self.chat);
        self.pass(out)?;
        result
    }
    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        if self.failed.is_some() {
            if self.drained() {
                let _ = self.inner.finish(&mut self.chat);
            }
            return Err(broken());
        }
        let outcome = self.inner.finish(&mut self.chat)?;
        self.pass(out)?;
        let result = self.convert.finish(&mut self.text);
        self.flush(out);
        result.map_err(|_| broken())?;
        Ok(outcome)
    }
    fn failure(&mut self, _: &GatewayError, out: &mut Vec<u8>) {
        self.convert.failure(&mut self.text);
        self.flush(out);
    }
}
