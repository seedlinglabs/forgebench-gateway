//! Section 5: what admission and settlement see. No prompt, header or key is in here.

use crate::{Family, Operation};
use std::fmt;
use std::sync::Arc;

/// Money in the operator's own unit. Use the checked methods, never plain arithmetic.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default)]
pub struct Units(pub u128);

impl Units {
    /// No money.
    pub const ZERO: Self = Self(0);

    /// `None` on overflow.
    #[must_use]
    pub fn checked_add(self, other: Self) -> Option<Self> {
        self.0.checked_add(other.0).map(Self)
    }

    /// `None` if the result would be negative.
    #[must_use]
    pub fn checked_sub(self, other: Self) -> Option<Self> {
        self.0.checked_sub(other.0).map(Self)
    }

    /// Price times quantity. `None` on overflow.
    #[must_use]
    pub fn checked_mul(self, count: u64) -> Option<Self> {
        self.0.checked_mul(u128::from(count)).map(Self)
    }
}

impl fmt::Display for Units {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// The unit of a call that is not priced by text tokens.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[allow(missing_docs)]
pub enum UnitKind {
    Tokens,
    Images,
    AudioSeconds,
    Characters,
    Pages,
}

/// How many web searches the provider may run for one call. It charges for each of them.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum Searches {
    /// The request offers none.
    #[default]
    None,
    /// The provider stops at this number.
    AtMost(u64),
    /// Offered without a valid limit.
    Unlimited,
}

/// Ceilings that text prices can't cover. Any of the flags makes a text price unusable.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct PromptBound {
    /// Upper bound of the text tokens.
    pub text: u64,
    /// Part of the prompt has no known upper bound.
    pub unbounded: bool,
    /// The prompt holds images, audio or files.
    pub has_media: bool,
    /// The request may write to a provider cache at another price.
    pub cache_writes: bool,
    /// Web searches. What they find is input that no other bound covers.
    pub searches: Searches,
    /// What a budget needs to know beyond the estimate. `None` if nobody measured it.
    pub extent: Option<Extent>,
}

/// The most that a request can use, measured on the request itself. `gw_size::measure` makes it.
///
/// An estimate can be too low. These ceilings can't, as far as providers publish their rules.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Extent {
    /// No fewer than the input tokens that the provider bills, images apart.
    pub input: u64,
    /// The most that all images are billed as. `None` if no rule is published for this model.
    pub images: Option<u64>,
    /// What the estimate already holds for the images.
    pub images_estimated: u64,
    /// How many replies the client asks for. `None` if its number of them is invalid.
    pub choices: Option<u64>,
    /// Something in the request that can cost more than its tokens at the normal price.
    pub surcharge: Option<Surcharge>,
    /// The longest-lived cache that the request asks to write.
    pub cache: Option<CacheLife>,
    /// Reported input above this can't be true for an ordinary request.
    pub most_input: u64,
    /// The same for output.
    pub most_output: u64,
}

/// How long a provider keeps what it writes to its cache. Longer costs more. The times are those
/// of Anthropic and OpenAI.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum CacheLife {
    /// 5 or 30 minutes, which is what a request gets that names no time.
    Short,
    /// An hour, or 12 hours.
    Long,
}

/// Why tokens at the normal price don't cover a request. Whatever isn't known to be free of
/// other charges counts as one of these.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Surcharge {
    /// A web search that the provider runs.
    Search,
    /// Another tool that the provider runs, or a tool that nobody here knows.
    Tool,
    /// A faster or regional service tier.
    Tier,
    /// Audio, a PDF, a stored file or a kind of content that nobody here knows.
    Content,
    /// Any other option of the request that isn't on the list.
    Option,
}

/// One planned send, as admission sees it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Call {
    /// Client operation.
    pub op: Operation,
    /// Public alias.
    pub alias: Arc<str>,
    /// Provider prefix.
    pub family: Family,
    /// The provider's own model name.
    pub upstream_model: Arc<str>,
    /// Whether the client asked for a stream.
    pub stream: bool,
    /// Estimated input.
    pub prompt_tokens: u64,
    /// Output ceiling used for the estimate.
    pub completion_tokens: u64,
    /// Input ceiling.
    pub bound: PromptBound,
    /// The client's output limit times the number of choices, if there is exactly one.
    pub requested_output: Option<u64>,
    /// Every input token, for a deployment's `max_input_tokens`. Computed only when needed.
    pub full_input: Option<u64>,
    /// Set for embeddings, speech, images, audio and OCR.
    pub units: Option<(UnitKind, u64)>,
}

impl Call {
    /// Whether this request can have used that much. Counts that can't be true prove nothing. The
    /// ceilings are far above real usage, so that none of it ends up here.
    #[must_use]
    pub fn allows(&self, usage: &TokenUsage) -> bool {
        /// More than any model's context window.
        const MOST: u64 = 1 << 24;
        let (input, output) =
            self.bound.extent.map_or((MOST, MOST), |e| (e.most_input, e.most_output));
        usage.prompt <= input && usage.completion <= output
    }
}

/// Verified token counters of one reply.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct TokenUsage {
    /// All input tokens, cached ones included.
    pub prompt: u64,
    /// All output tokens, reasoning included.
    pub completion: u64,
    /// Input tokens read from a provider cache.
    pub cache_read: Option<u64>,
    /// Input tokens written to a provider cache.
    pub cache_write: Option<u64>,
    /// The part of `cache_write` that is kept for the longer time, see [`CacheLife`]. `None` if
    /// the provider doesn't tell the two apart.
    pub cache_write_long: Option<u64>,
    /// Output tokens spent on reasoning.
    pub reasoning: Option<u64>,
    /// Web searches that the provider charges for. `None` if it doesn't tell, or if the number
    /// can't be true. Small, because every error carries one of these.
    pub searches: Option<u32>,
}

impl TokenUsage {
    /// Input plus output. `None` on overflow.
    #[must_use]
    pub fn total(&self) -> Option<u64> {
        self.prompt.checked_add(self.completion)
    }
}

/// How a call ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub enum State {
    Complete,
    Failed,
    Interrupted,
    Incomplete,
}

/// The only input to a money decision.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Proof {
    /// No byte can have reached a provider, or it answered that it is too busy
    /// ([`AttemptCx::turned_away`](crate::AttemptCx::turned_away)). Settle at zero.
    Unsent,
    /// The adapter verified the final counters. Charge them.
    Final(TokenUsage),
    /// A verified quantity in the call's own unit, such as characters.
    FinalUnits(u64),
    /// Served from a local cache. Charge zero, count these tokens against TPM.
    LocalReplay {
        /// Tokens given to the client.
        delivered: u64,
    },
    /// The client left while the provider was still answering. The provider's counters as far as
    /// it had sent them, and otherwise what arrived, counted by the gateway. Charge them, and give
    /// the rest of the hold back.
    Estimated(TokenUsage),
    /// Anything else. The hold stays pending.
    #[default]
    Unknown,
}

/// The end of one send, as settlement sees it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Outcome {
    /// How it ended.
    pub state: State,
    /// Provider status, if one arrived.
    pub status: Option<u16>,
    /// What may be charged.
    pub proof: Proof,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_never_wraps() {
        assert_eq!(Units(u128::MAX).checked_add(Units(1)), None);
        assert_eq!(Units(1).checked_sub(Units(2)), None);
        assert_eq!(Units(u128::MAX).checked_mul(2), None);
        assert_eq!(Units(3).checked_mul(4).and_then(|u| u.checked_sub(Units(2))), Some(Units(10)));
        assert_eq!(Units(u128::MAX).to_string(), "340282366920938463463374607431768211455");
        let usage = TokenUsage { prompt: u64::MAX, completion: 1, ..TokenUsage::default() };
        assert_eq!(usage.total(), None);
    }

    #[test]
    fn the_default_proof_charges_nothing_and_releases_nothing() {
        assert_eq!(Proof::default(), Proof::Unknown);
    }
}
