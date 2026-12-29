//! Embeddings, rerank, moderation and OCR for every provider.
//!
//! Requests are checked, renamed and forwarded as spans of the client's text. Replies are checked
//! and either passed on whole or rebuilt from spans, so no number of a vector is ever rewritten.
//!
//! [`register`] fills the shared table. A reply's counters are read with [`measure`].
#![deny(clippy::indexing_slicing)]
#![forbid(unsafe_code)]

mod cache_key;
mod embed;
mod google;
mod measure;
mod node;
mod openai;
mod operations;
mod request;
mod rerank;
mod text;
mod vectors;

pub use cache_key::cache_key;
pub use measure::{Measured, measure};
pub use operations::is_from_model;

use bytes::Bytes;
use gw_types::{
    ApiRequest, BufferedReply, Call, Family, GatewayError, Operation, Outbound, Outcome, Prepared,
    PromptBound, Registry, ReplyHead, ReplyReader, State, StreamStage, Target, Translator,
    UnitKind,
};
use node::Node;
use request::{Answer, Ask, Refused, refuse, rejected};

/// Every pair this crate serves.
pub const PAIRS: [(&str, Operation); 20] = [
    ("openai", Operation::Embeddings),
    ("openrouter", Operation::Embeddings),
    ("mistral", Operation::Embeddings),
    ("azure", Operation::Embeddings),
    ("cohere", Operation::Embeddings),
    ("voyage", Operation::Embeddings),
    ("gemini", Operation::Embeddings),
    ("vertex", Operation::Embeddings),
    ("deepinfra", Operation::Embeddings),
    ("fireworks_ai", Operation::Embeddings),
    ("jina_ai", Operation::Embeddings),
    ("together_ai", Operation::Embeddings),
    (CUSTOMER, Operation::Embeddings),
    ("cohere", Operation::Rerank),
    ("voyage", Operation::Rerank),
    ("jina_ai", Operation::Rerank),
    ("fireworks_ai", Operation::Rerank),
    ("openai", Operation::Moderations),
    ("mistral", Operation::Moderations),
    ("mistral", Operation::Ocr),
];

const CUSTOMER: &str = "openai_compatible_embeddings";
/// These charge per search, which no admission can reserve.
const OPENAI_SEARCH_MODELS: [&str; 2] = ["gpt-5-search-api", "gpt-5-search-api-2025-10-14"];

/// Whether calls pass admission.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Metering {
    /// A budget, a minute limit or a hook needs a quantity. A call without one is refused.
    On,
    /// Nothing counts. An OCR document of unknown length may be sent.
    Off,
}

/// Add every pair to the table. False if one was taken.
#[must_use]
pub fn register(table: &mut Registry, metering: Metering) -> bool {
    PAIRS.into_iter().fold(true, |fine, (family, op)| {
        table.insert(Family(family), op, Box::new(Units { family: Family(family), op, metering }))
            && fine
    })
}

/// The translator of one pair.
#[derive(Clone, Copy, Debug)]
pub struct Units {
    family: Family,
    op: Operation,
    metering: Metering,
}

impl Units {
    /// `None` if this crate doesn't serve the pair.
    pub fn new(family: Family, op: Operation, metering: Metering) -> Option<Self> {
        PAIRS.contains(&(family.0, op)).then_some(Self { family, op, metering })
    }

    fn build(&self, ask: Ask<'_>) -> Refused<(Outbound, Answer)> {
        match (self.family.0, self.op) {
            ("openai" | "openrouter" | "mistral", Operation::Embeddings) => openai::direct(ask),
            ("azure", Operation::Embeddings) => openai::azure(ask),
            (CUSTOMER, Operation::Embeddings) => openai::customer(ask),
            ("cohere" | "voyage", Operation::Embeddings) => embed::build(ask),
            ("gemini" | "vertex", Operation::Embeddings) => google::build(ask),
            (_, Operation::Embeddings) => openai::compatible(ask),
            ("cohere", Operation::Rerank) => operations::cohere_rerank(ask),
            (_, Operation::Rerank) => rerank::build(ask),
            ("mistral", Operation::Moderations) => operations::mistral_moderation(ask),
            (_, Operation::Moderations) => operations::openai_moderation(ask),
            (_, Operation::Ocr) => operations::ocr(ask),
            _ => refuse("Unsupported provider operation"),
        }
    }
}

impl Translator for Units {
    fn supports(&self, model: &str) -> bool {
        match self.family.0 {
            _ if model.is_empty() || !text::is_stripped(model) => false,
            CUSTOMER => gw_types::text::is_printable(model),
            "azure" => openai::is_deployment(model),
            _ => true,
        }
    }

    fn prepare(&self, req: &ApiRequest, target: &Target) -> Refused<Prepared> {
        let ask = Ask { req, target, body: Node::root(&req.text) };
        if self.family.0 == "openai" && OPENAI_SEARCH_MODELS.contains(&target.model.as_str()) {
            return refuse("Search requires unbudgeted standalone chat");
        }
        if !target.replicas.is_empty() {
            return refuse("Ordered replicas require Azure chat");
        }
        if ask.get("stream").is_some_and(|n| n.bool() != Some(false)) {
            return refuse("Invalid stream option");
        }
        let units = measure::estimate(self.op, ask.body);
        // Python refuses a call without a quantity before the adapter sees it. Only requests to
        // an operator's own server are checked first.
        let unknown = units.is_none() && self.metering == Metering::On;
        const UNKNOWN: &str = "Cannot determine reservation units";
        if unknown && self.family.0 != CUSTOMER {
            return refuse(UNKNOWN);
        }
        let (out, answer) = self.build(ask)?;
        if unknown {
            return refuse(UNKNOWN);
        }
        let tokens = match units {
            Some((UnitKind::Tokens, tokens)) => tokens,
            _ => 0,
        };
        let call = Call {
            op: self.op,
            alias: req.alias.clone(),
            family: self.family,
            upstream_model: target.model.as_str().into(),
            stream: false,
            prompt_tokens: tokens,
            completion_tokens: 0,
            bound: PromptBound { text: tokens, ..PromptBound::default() },
            requested_output: None,
            full_input: None,
            units,
        };
        Ok(Prepared { out, call, reply: Box::new(Reader { op: self.op, answer }) })
    }
}

/// A reply for the client and what it used.
struct Reply {
    body: Bytes,
    measured: Measured,
}

struct Reader {
    op: Operation,
    answer: Answer,
}

impl ReplyReader for Reader {
    fn buffered(self: Box<Self>, head: &ReplyHead, body: Bytes) -> Refused<BufferedReply> {
        let Reply { body, measured } = (self.answer)(head, body)?;
        let state = State::Complete;
        let proof = measured.proof(self.op, state, head.status);
        let outcome = Outcome { state, status: Some(head.status), proof };
        Ok(BufferedReply { status: head.status, mime: "application/json", body, outcome })
    }

    /// None of these requests asks for a stream.
    fn stream(self: Box<Self>, _: &ReplyHead) -> Box<dyn StreamStage> {
        Box::new(NoStream)
    }
}

struct NoStream;

impl StreamStage for NoStream {
    fn feed(&mut self, _: &[u8], _: &mut Vec<u8>) -> Refused<()> {
        Err(rejected("Unexpected provider response"))
    }
    fn finish(&mut self, _: &mut Vec<u8>) -> Refused<Outcome> {
        Err(rejected("Unexpected provider response"))
    }
    fn failure(&mut self, _: &GatewayError, _: &mut Vec<u8>) {}
}
