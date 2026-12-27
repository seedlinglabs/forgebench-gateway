//! Chat for cloud providers: AWS Bedrock Converse, Azure OpenAI, Azure AI Foundry and Cohere.
//!
//! Each provider is a [`Translator`]: it turns a Chat request into the provider's request, and
//! the reply, whole or as a stream, back into Chat. Nothing here does I/O or sees a credential
//! in an outgoing header.
//!
//! | Family | Type | Format |
//! | --- | --- | --- |
//! | `bedrock` | [`BedrockChat`] | Converse, streams as AWS binary events |
//! | `azure` | [`AzureChat`] | OpenAI Chat with rules of its own |
//! | `azureai` | [`FoundryChat`] | OpenAI Chat, text only |
//! | `cohere` | [`CohereChat`] | Cohere v2, text only |
//!
//! Use [`register`] to add them all. README.md lists the differences from Python.

mod azure;
mod bedrock;
mod bedrock_stream;
mod cohere;
mod foundry;
mod frames;
mod node;
mod pattern;
mod reply;
mod request;
mod sse;
mod text;
mod tools;
mod unprintable;

pub use azure::{AzureChat, replica};
pub use bedrock::BedrockChat;
pub use cohere::CohereChat;
pub use foundry::FoundryChat;

use gw_types::{Family, Operation, Registry, Translator};

/// Add the four Chat translators. False if one of the pairs was already taken.
#[must_use]
pub fn register(table: &mut Registry) -> bool {
    let all: [(&'static str, Box<dyn Translator>); 4] = [
        ("bedrock", Box::new(BedrockChat)),
        ("azure", Box::new(AzureChat)),
        ("azureai", Box::new(FoundryChat)),
        ("cohere", Box::new(CohereChat)),
    ];
    let add = |(name, translator)| table.insert(Family(name), Operation::Chat, translator);
    all.map(add).into_iter().all(|added| added)
}

/// What the configuration accepts as a model of a family without a list of its own.
fn is_model_id(model: &str) -> bool {
    let edge = |c: Option<char>| c.is_some_and(|c| !node::is_space(c));
    edge(model.chars().next()) && edge(model.chars().next_back())
}

/// The pattern checker, for its replay against recorded Python results. Not an interface.
#[doc(hidden)]
pub fn check_pattern(pattern: &str) -> &'static str {
    match pattern::check(pattern) {
        Ok(()) => "Fine",
        Err(pattern::Bad::Syntax) => "Bad",
        Err(pattern::Bad::Repeats) => "TooManyRepeats",
    }
}
