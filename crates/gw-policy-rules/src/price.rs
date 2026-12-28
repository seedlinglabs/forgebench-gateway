//! Exact prices in whole ledger units per token or character.
//!
//! All arithmetic is checked. An estimate that does not fit in 128 bits is
//! refused as over budget, because no cap can cover it. A charge that does not
//! fit leaves the hold pending.

use std::collections::HashMap;

use gw_types::{Charge, Price};

use crate::{
    json::{get, object},
    types::{
        Call, ErrorKind, GatewayError, Operation, Outcome, Proof, Searched, Searches, State,
        Surcharge, TokenUsage, UnitKind, Units, Value,
    },
};

type Members = [(String, Value)];

pub const MAX_SPEECH_CHARACTERS: u64 = 40_000;
/// Maximum-output holds stay representable in both budget stores.
const MAX_FULL_HOLD: u128 = (1 << 53) - 1;

const NOT_ONLY_TOKENS: &str = "A budget covers tokens at the model's normal price and web searches. \
                               Remove other tools that the provider runs, faster service tiers, \
                               audio and files from the request";
const NO_SEARCH_PRICE: &str = "Web search has no price here, so it is unavailable with a budget. \
                               Turn it off in your client (Codex: web_search = \"disabled\"), or ask \
                               the operator to set web_search_per_call in this model's price";
const NO_PRICE: &str =
    "This model has no price for this operation, so it is unavailable with a budget";
const NO_IMAGE_RULE: &str =
    "No rule is known for how this model bills images, so they are unavailable with a budget";
const NO_LIMIT: &str = "Provide one positive output limit and a valid choice count";
const NO_LONGEST: &str = "Set an output limit in the request, or ask the operator to set \
                          max_output_tokens in this model's price";
/// More than any model writes in one reply.
const LARGEST_REPLY: u64 = 1 << 21;

const FREE: Charge = Charge::Exact(Units::ZERO);

/// Every store keeps an amount up to this exactly. A larger one waits for the operator.
fn settled(amount: Option<u128>) -> Charge {
    amount
        .filter(|amount| *amount <= MAX_FULL_HOLD)
        .map_or(Charge::Pending, |amount| Charge::Exact(Units(amount)))
}

/// Clients repeat a 503, and such a request will never fit. So it is a 400.
fn refused(message: &str) -> GatewayError {
    GatewayError::local(ErrorKind::Request, 400, message)
}

fn cost(terms: &[(u64, u128)]) -> Option<u128> {
    terms.iter().try_fold(0u128, |sum, &(count, rate)| {
        sum.checked_add(rate.checked_mul(u128::from(count))?)
    })
}

fn exceeded() -> GatewayError {
    GatewayError {
        code: Some("insufficient_quota".into()),
        ..GatewayError::local(ErrorKind::Limit, 429, "Gateway budget exceeded")
    }
}

fn quote(terms: &[(u64, u128)]) -> Result<Units, GatewayError> {
    cost(terms).map(Units).ok_or_else(exceeded)
}

// Text

/// One flat rate for all input and one for all output.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TextRates {
    pub input_per_token: u128,
    pub output_per_token: u128,
    /// Hold the most that a call can cost instead of an estimate.
    pub reserve_max_output: bool,
    /// The longest reply the model can give, if it is known. Some clients, like Codex, send no
    /// limit of their own.
    pub longest: Option<u64>,
    /// The most input the model can read.
    pub window: u64,
}

/// Native Anthropic Messages. Short writes last 5 minutes, long writes an hour.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MessagesRates {
    pub normal: u128,
    pub read: u128,
    pub short: u128,
    pub long: u128,
    pub output: u128,
}

/// Native OpenAI text with a separate rate for cached input.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CachedRates {
    pub normal: u128,
    pub read: u128,
    pub output: u128,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TextPrice {
    Flat(TextRates),
    /// Only for Messages at `anthropic`.
    Messages(MessagesRates),
    /// Only for Chat at `openai`.
    OpenAiChat(CachedRates),
    /// Only for Responses and compaction at `openai`.
    OpenAiResponses(CachedRates),
}

/// What an adapter saw, before anything is concluded from it.
#[derive(Clone, Copy, Debug, Default)]
pub struct TextOutcome<'a> {
    /// The adapter refused the request before any possible send.
    pub unsent: bool,
    /// The counts were filled in or could not be checked.
    pub usage_unverified: bool,
    /// A stream proved that its last report is final.
    pub usage_final: bool,
    /// `prompt_tokens`, `completion_tokens` and the rest, in OpenAI's names.
    pub usage: Option<&'a Value>,
    /// Anthropic's `cache_creation` split. `None` if unavailable or
    /// conflicting, an empty object if the provider sent no split.
    pub messages_evidence: Option<&'a Value>,
    /// `cached_tokens` and `reasoning_tokens` of a checked Responses reply.
    pub responses_evidence: Option<&'a Value>,
    /// Tokens delivered by a local replay, which reports zero provider usage.
    pub delivered: Option<u64>,
}

/// A counter that is absent, a nonnegative integer or anything else.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Counter {
    #[default]
    Absent,
    Count(u64),
    Invalid,
}
impl Counter {
    fn read(members: &Members, name: &str) -> Self {
        match get(members, name) {
            None => Self::Absent,
            Some(Value::Number(number)) => number.as_u64().map_or(Self::Invalid, Self::Count),
            Some(_) => Self::Invalid,
        }
    }
    fn or(self, default: u64) -> Option<u64> {
        match self {
            Self::Absent => Some(default),
            Self::Count(count) => Some(count),
            Self::Invalid => None,
        }
    }
    fn count(self) -> Option<u64> {
        match self {
            Self::Count(count) => Some(count),
            _ => None,
        }
    }
}

enum Verified<'a> {
    Unsent,
    Counts(&'a Members, u64, u64),
    Unknown,
}

fn verify<'a>(stream: bool, outcome: &TextOutcome<'a>) -> Verified<'a> {
    if outcome.unsent {
        return Verified::Unsent;
    }
    if outcome.usage_unverified || (stream && !outcome.usage_final) {
        return Verified::Unknown;
    }
    counts(outcome.usage).unwrap_or(Verified::Unknown)
}

fn counts(usage: Option<&Value>) -> Option<Verified<'_>> {
    let usage = object(usage)?;
    let prompt = Counter::read(usage, "prompt_tokens").count()?;
    let completion = Counter::read(usage, "completion_tokens").count()?;
    let sum = u128::from(prompt) + u128::from(completion);
    let consistent = match Counter::read(usage, "total_tokens") {
        Counter::Absent => true,
        Counter::Count(total) => u128::from(total) == sum,
        Counter::Invalid => false,
    };
    consistent.then_some(Verified::Counts(usage, prompt, completion))
}

/// Tokens written to Anthropic's cache.
#[derive(Clone, Copy)]
enum Writes {
    Split {
        short: u64,
        long: u64,
    },
    /// The provider did not say how long they last.
    Total(u64),
}

/// Cache reads and writes. Together they never exceed `prompt`.
fn anthropic_cache(
    usage: &Members,
    prompt: u64,
    evidence: Option<&Value>,
) -> Option<(u64, Writes)> {
    let read = Counter::read(usage, "cache_read_input_tokens").or(0)?;
    let writes = Counter::read(usage, "cache_creation_input_tokens").or(0)?;
    if read.checked_add(writes)? > prompt {
        return None;
    }
    let evidence = object(evidence)?;
    let Some(mix) = get(evidence, "cache_creation") else {
        return Some((read, Writes::Total(writes)));
    };
    let mix = object(Some(mix))?;
    let (five, hour) = ("ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens");
    if mix.iter().any(|(key, _)| key != five && key != hour) {
        return None;
    }
    let short = Counter::read(mix, five).or(0)?;
    let long = Counter::read(mix, hour).or(0)?;
    (short.checked_add(long)? == writes).then_some((read, Writes::Split { short, long }))
}

/// Cached input and reasoning output, each within its total.
fn openai_details(
    cached: Counter,
    reasoning: Counter,
    prompt: u64,
    completion: u64,
) -> Option<(u64, u64)> {
    let cached = cached.count().filter(|&n| n <= prompt)?;
    let reasoning = reasoning.or(0).filter(|&n| n <= completion)?;
    Some((cached, reasoning))
}

fn chat_details(usage: &Members, prompt: u64, completion: u64) -> Option<(u64, u64)> {
    let inputs = object(get(usage, "prompt_tokens_details"))?;
    let outputs = match get(usage, "completion_tokens_details") {
        None => &[],
        details => object(details)?,
    };
    // Audio has its own price.
    if [inputs, outputs]
        .iter()
        .any(|details| Counter::read(details, "audio_tokens").or(0) != Some(0))
    {
        return None;
    }
    let cached = Counter::read(inputs, "cached_tokens");
    let reasoning = Counter::read(outputs, "reasoning_tokens");
    openai_details(cached, reasoning, prompt, completion)
}

fn responses_details(evidence: Option<&Value>, prompt: u64, completion: u64) -> Option<(u64, u64)> {
    let evidence = object(evidence)?;
    let cached = Counter::read(evidence, "cached_tokens");
    let reasoning = Counter::read(evidence, "reasoning_tokens");
    openai_details(cached, reasoning, prompt, completion)
}

/// Turn what an adapter saw into the only input a money decision accepts.
///
/// Cache counts are set only if they were witnessed and add up. Without them a
/// flat price still charges, and a price with cache rates leaves the hold pending.
pub fn text_proof(call: &Call, outcome: &TextOutcome<'_>) -> Proof {
    let (usage, prompt, completion) = match verify(call.stream, outcome) {
        Verified::Unsent => return Proof::Unsent,
        Verified::Unknown => return Proof::Unknown,
        Verified::Counts(usage, prompt, completion) => (usage, prompt, completion),
    };
    // Only the Chat cache replays text, with zero for every count.
    if let Some(delivered) = outcome.delivered
        && call.op == Operation::Chat
        && (prompt, completion) == (0, 0)
        && chat_details(usage, 0, 0).is_some()
    {
        return Proof::LocalReplay { delivered };
    }
    let mut proof = TokenUsage {
        prompt,
        completion,
        ..TokenUsage::default()
    };
    match call.op {
        Operation::Messages => {
            if let Some((read, writes)) = anthropic_cache(usage, prompt, outcome.messages_evidence)
            {
                proof.cache_read = Some(read);
                proof.cache_write = Some(match writes {
                    Writes::Split { short, long } => short + long,
                    Writes::Total(writes) => writes,
                });
            }
        }
        Operation::Chat | Operation::Responses | Operation::Compact => {
            let details = if call.op == Operation::Chat {
                chat_details(usage, prompt, completion)
            } else {
                responses_details(outcome.responses_evidence, prompt, completion)
            };
            if let Some((cached, reasoning)) = details {
                proof.cache_read = Some(cached);
                proof.reasoning = Some(reasoning);
            }
        }
        _ => {}
    }
    Proof::Final(proof)
}

impl TextRates {
    fn cost(&self, prompt: u64, completion: u64) -> Option<u128> {
        cost(&[
            (prompt, self.input_per_token),
            (completion, self.output_per_token),
        ])
    }
}

impl MessagesRates {
    fn cost(&self, prompt: u64, completion: u64, read: u64, short: u64, long: u64) -> Option<u128> {
        let normal = prompt.checked_sub(read)?.checked_sub(short)?;
        cost(&[
            (normal.checked_sub(long)?, self.normal),
            (read, self.read),
            (short, self.short),
            (long, self.long),
            (completion, self.output),
        ])
    }
}

impl CachedRates {
    fn cost(&self, prompt: u64, completion: u64, cached: u64) -> Option<u128> {
        cost(&[
            (prompt.checked_sub(cached)?, self.normal),
            (cached, self.read),
            (completion, self.output),
        ])
    }
}

impl TextPrice {
    /// Charge from raw evidence. Unlike `Proof`, it can carry the split between
    /// short and long cache writes. Otherwise it equals
    /// `charge` with `text_proof`.
    pub fn settle(&self, call: &Call, outcome: &TextOutcome<'_>) -> Charge {
        let (usage, prompt, completion) = match verify(call.stream, outcome) {
            Verified::Unsent => return FREE,
            Verified::Unknown => return Charge::Pending,
            Verified::Counts(usage, prompt, completion) => (usage, prompt, completion),
        };
        if !self.possible(call, prompt, completion) {
            return Charge::Pending;
        }
        settled(match self {
            Self::Flat(rates) => rates.cost(prompt, completion),
            Self::Messages(rates) => anthropic_cache(usage, prompt, outcome.messages_evidence)
                .and_then(|(read, writes)| match writes {
                    Writes::Split { short, long } => {
                        rates.cost(prompt, completion, read, short, long)
                    }
                    Writes::Total(writes) if writes == 0 || rates.short == rates.long => {
                        rates.cost(prompt, completion, read, writes, 0)
                    }
                    Writes::Total(_) => None,
                }),
            Self::OpenAiChat(rates) => chat_details(usage, prompt, completion)
                .and_then(|(cached, _)| rates.cost(prompt, completion, cached)),
            Self::OpenAiResponses(rates) => {
                responses_details(outcome.responses_evidence, prompt, completion)
                    .and_then(|(cached, _)| rates.cost(prompt, completion, cached))
            }
        })
    }

    fn supports(&self, call: &Call) -> bool {
        let family = call.family.0;
        match self {
            Self::Flat(_) => true,
            Self::Messages(_) => call.op == Operation::Messages && family == "anthropic",
            Self::OpenAiChat(_) => call.op == Operation::Chat && family == "openai",
            Self::OpenAiResponses(_) => {
                matches!(call.op, Operation::Responses | Operation::Compact) && family == "openai"
            }
        }
    }
}

impl TextPrice {
    fn strict(&self) -> Option<&TextRates> {
        match self {
            Self::Flat(rates) if rates.reserve_max_output => Some(rates),
            _ => None,
        }
    }

    /// Whether reported usage can be charged. A strict hold covers all that we know of, so usage
    /// above it means that a rule is missing here. If the model can have it, it is real, and a
    /// balance that looks fine while the bill grows helps nobody.
    fn possible(&self, call: &Call, prompt: u64, completion: u64) -> bool {
        let Some(rates) = self.strict() else {
            return call.allows(&TokenUsage {
                prompt,
                completion,
                ..TokenUsage::default()
            });
        };
        let choices = call
            .bound
            .extent
            .and_then(|extent| extent.choices)
            .unwrap_or(1);
        let longest = rates.longest.or(call.requested_output).filter(|n| *n > 0);
        let longest = longest.map_or(LARGEST_REPLY, |each| each.saturating_mul(choices));
        // After each search the model reads everything again.
        let reads = match call.bound.searches {
            Searches::AtMost(most) => most.saturating_add(1),
            Searches::None | Searches::Unlimited => 1,
        };
        prompt <= rates.window.saturating_mul(reads) && completion <= longest
    }

    /// The input to hold, with images at the largest size that their provider bills.
    fn prompt(&self, call: &Call) -> Result<u64, GatewayError> {
        let bound = &call.bound;
        let Some(extent) = bound.extent else {
            // Nobody looked at the request, so nobody knows what else is in it.
            if bound.unbounded || bound.has_media || self.strict().is_some() {
                return Err(refused(NOT_ONLY_TOKENS));
            }
            return Ok(call.prompt_tokens);
        };
        match extent.surcharge {
            Some(Surcharge::Search) => return Err(refused(NO_SEARCH_PRICE)),
            Some(_) => return Err(refused(NOT_ONLY_TOKENS)),
            None if bound.unbounded => return Err(refused(NOT_ONLY_TOKENS)),
            None => {}
        }
        let images = extent.images.ok_or_else(|| refused(NO_IMAGE_RULE))?;
        let larger = images.saturating_sub(extent.images_estimated);
        let estimate = call
            .prompt_tokens
            .checked_add(larger)
            .ok_or_else(exceeded)?;
        if self.strict().is_none() {
            return Ok(estimate);
        }
        Ok(estimate.max(extent.input.checked_add(images).ok_or_else(exceeded)?))
    }

    /// The output to hold: the client's own limit, or else the longest reply of the model.
    fn longest_reply(rates: &TextRates, call: &Call) -> Result<u64, GatewayError> {
        if let Some(limit) = call.requested_output {
            return Ok(limit);
        }
        let choices = call.bound.extent.and_then(|extent| extent.choices);
        let choices = choices.ok_or_else(|| refused(NO_LIMIT))?;
        let longest = rates.longest.ok_or_else(|| refused(NO_LONGEST))?;
        longest.checked_mul(choices).ok_or_else(exceeded)
    }

    /// The highest amount for these counts, whatever part of them came from a cache.
    fn highest(&self, prompt: u64, completion: u64) -> Option<u128> {
        let (input, output) = match self {
            Self::Flat(r) => (r.input_per_token, r.output_per_token),
            Self::Messages(r) => (r.normal.max(r.read).max(r.short).max(r.long), r.output),
            Self::OpenAiChat(r) | Self::OpenAiResponses(r) => (r.normal.max(r.read), r.output),
        };
        cost(&[(prompt, input), (completion, output)])
    }
}

impl Price for TextPrice {
    fn estimate(&self, call: &Call) -> Result<Units, GatewayError> {
        let text = matches!(
            call.op,
            Operation::Chat | Operation::Messages | Operation::Responses | Operation::Compact
        );
        if !self.supports(call) || !text {
            return Err(refused(NO_PRICE));
        }
        let prompt = self.prompt(call)?;
        let completion = call.completion_tokens;
        match self {
            Self::Flat(rates) if rates.reserve_max_output => rates
                .cost(prompt, Self::longest_reply(rates, call)?)
                .filter(|&amount| amount <= MAX_FULL_HOLD)
                .map(Units)
                .ok_or_else(exceeded),
            Self::Flat(rates) => quote(&[
                (prompt, rates.input_per_token),
                (completion, rates.output_per_token),
            ]),
            // Hold the most expensive input rate until cache usage is known.
            Self::Messages(r) => quote(&[
                (prompt, r.normal.max(r.read).max(r.short).max(r.long)),
                (completion, r.output),
            ]),
            Self::OpenAiChat(r) | Self::OpenAiResponses(r) => {
                quote(&[(prompt, r.normal.max(r.read)), (completion, r.output)])
            }
        }
    }

    fn remark(
        &self,
        call: &Call,
        hold: Units,
        outcome: &Outcome,
        charge: Charge,
    ) -> Option<String> {
        let Proof::Final(usage) = outcome.proof else {
            return None;
        };
        let reported = format!(
            "prompt_tokens {}, completion_tokens {}",
            usage.prompt, usage.completion
        );
        match charge {
            Charge::Exact(amount) if self.strict().is_some() && amount > hold => Some(format!(
                "was {hold}, but the provider reported {reported}. It is charged as {amount}. \
                 Compare the invoice"
            )),
            Charge::Pending if !self.possible(call, usage.prompt, usage.completion) => {
                Some(format!(
                    "stays pending. The provider reported more usage than the request allows: \
                     {reported}"
                ))
            }
            _ => None,
        }
    }

    fn charge(&self, call: &Call, outcome: &Outcome) -> Charge {
        let usage = match outcome.proof {
            Proof::Unsent | Proof::LocalReplay { .. } => return FREE,
            Proof::Final(usage) => usage,
            // Nobody knows which part came from a cache, so all input has its highest rate.
            Proof::Estimated(usage) => {
                return settled(self.highest(usage.prompt, usage.completion));
            }
            Proof::FinalUnits(_) | Proof::Unknown => return Charge::Pending,
        };
        let (prompt, completion) = (usage.prompt, usage.completion);
        if !self.possible(call, prompt, completion) {
            return Charge::Pending;
        }
        settled(match self {
            Self::Flat(rates) => rates.cost(prompt, completion),
            Self::Messages(rates) => match (usage.cache_read, usage.cache_write) {
                (Some(read), Some(writes)) if writes == 0 || rates.short == rates.long => {
                    rates.cost(prompt, completion, read, writes, 0)
                }
                _ => None,
            },
            Self::OpenAiChat(rates) | Self::OpenAiResponses(rates) => usage
                .cache_read
                .filter(|_| usage.reasoning.unwrap_or(0) <= completion)
                .and_then(|cached| rates.cost(prompt, completion, cached)),
        })
    }
}

// Embeddings and speech

/// A provider's or adapter's quantity in the call's own unit.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Quantity {
    #[default]
    Missing,
    Whole(u64),
    /// Fractional, negative, too large or not finite.
    Other,
}

/// What a unit adapter saw. See `TextOutcome`.
#[derive(Clone, Copy, Debug)]
pub struct UnitOutcome {
    pub state: State,
    pub status: Option<u16>,
    pub unsent: bool,
    pub usage_unverified: bool,
    pub actual: Quantity,
    pub prompt_tokens: Counter,
    pub completion_tokens: Counter,
    pub total_tokens: Counter,
    pub search_units: Counter,
    /// Set only when no provider dispatch occurred.
    pub local_embedding_tokens: Counter,
}

fn succeeded(state: State, status: Option<u16>) -> bool {
    state == State::Complete && status.is_some_and(|status| (200..300).contains(&status))
}

/// Require matching input and total counts, including for zero. The quantity
/// alone can be a fallback from the total.
pub fn embedding_proof(outcome: &UnitOutcome) -> Proof {
    if outcome.unsent {
        return Proof::Unsent;
    }
    let Counter::Count(prompt) = outcome.prompt_tokens else {
        return Proof::Unknown;
    };
    if outcome.usage_unverified
        || outcome.total_tokens != Counter::Count(prompt)
        || outcome.actual != Quantity::Whole(prompt)
        || outcome.completion_tokens.or(0) != Some(0)
        || outcome.search_units != Counter::Absent
    {
        return Proof::Unknown;
    }
    let local = outcome.local_embedding_tokens;
    if succeeded(outcome.state, outcome.status) {
        return match local {
            Counter::Count(delivered) if prompt == 0 => Proof::LocalReplay { delivered },
            _ => Proof::Final(TokenUsage {
                prompt,
                ..TokenUsage::default()
            }),
        };
    }
    // A local wait can fail or be cancelled before any provider dispatch.
    if matches!(outcome.state, State::Failed | State::Interrupted)
        && local == Counter::Count(0)
        && prompt == 0
    {
        return Proof::LocalReplay { delivered: 0 };
    }
    Proof::Unknown
}

/// Speech is billed for the exact submitted text once it completed.
pub fn speech_proof(call: &Call, outcome: &UnitOutcome) -> Proof {
    if outcome.unsent {
        return Proof::Unsent;
    }
    match (outcome.actual, call.units) {
        (Quantity::Whole(actual), Some((UnitKind::Characters, submitted)))
            if actual == submitted
                && !outcome.usage_unverified
                && succeeded(outcome.state, outcome.status) =>
        {
            Proof::FinalUnits(actual)
        }
        _ => Proof::Unknown,
    }
}

/// Embeddings by their input tokens.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct EmbeddingPrice {
    pub per_token: u128,
    /// Hold one token for each byte of the request instead of the estimate.
    pub strict: bool,
}

impl Price for EmbeddingPrice {
    fn estimate(&self, call: &Call) -> Result<Units, GatewayError> {
        let (Operation::Embeddings, Some((UnitKind::Tokens, tokens @ 1..))) = (call.op, call.units)
        else {
            return Err(refused(NO_PRICE));
        };
        let tokens = match call.bound.extent {
            Some(extent) if self.strict => tokens.max(extent.input),
            None if self.strict => return Err(refused(NO_PRICE)),
            _ => tokens,
        };
        quote(&[(tokens, self.per_token)])
    }

    fn charge(&self, call: &Call, outcome: &Outcome) -> Charge {
        match outcome.proof {
            Proof::Unsent | Proof::LocalReplay { .. } => FREE,
            Proof::Final(usage)
                if usage.completion == 0
                    && succeeded(outcome.state, outcome.status)
                    && call.allows(&usage) =>
            {
                settled(cost(&[(usage.prompt, self.per_token)]))
            }
            _ => Charge::Pending,
        }
    }

    fn remark(
        &self,
        call: &Call,
        hold: Units,
        outcome: &Outcome,
        charge: Charge,
    ) -> Option<String> {
        let Proof::Final(usage) = outcome.proof else {
            return None;
        };
        match charge {
            Charge::Exact(amount) if self.strict && amount > hold => Some(format!(
                "was {hold}, but the provider reported prompt_tokens {}. It is charged as \
                 {amount}. Compare the invoice",
                usage.prompt
            )),
            Charge::Pending if !call.allows(&usage) => Some(format!(
                "stays pending. The provider reported more usage than the request allows: \
                 prompt_tokens {}",
                usage.prompt
            )),
            _ => None,
        }
    }
}

/// Units per submitted character.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SpeechPrice(pub u128);

impl Price for SpeechPrice {
    fn estimate(&self, call: &Call) -> Result<Units, GatewayError> {
        match (call.op, call.family.0, call.units) {
            (
                Operation::Speech,
                "openai" | "elevenlabs",
                Some((UnitKind::Characters, length @ 1..=MAX_SPEECH_CHARACTERS)),
            ) => quote(&[(length, self.0)]),
            _ => Err(refused(NO_PRICE)),
        }
    }

    fn charge(&self, call: &Call, outcome: &Outcome) -> Charge {
        match outcome.proof {
            Proof::Unsent => FREE,
            Proof::FinalUnits(actual)
                if call.units == Some((UnitKind::Characters, actual))
                    && succeeded(outcome.state, outcome.status) =>
            {
                settled(cost(&[(actual, self.0)]))
            }
            _ => Charge::Pending,
        }
    }
}

// Catalog

/// The call without its searches, for the price of its tokens.
fn covered(call: &Call) -> Call {
    let mut call = call.clone();
    if let Some(extent) = &mut call.bound.extent
        && extent.surcharge == Some(Surcharge::Search)
    {
        extent.surcharge = None;
    }
    call
}

/// Input tokens of found text that a request with searches holds. OpenAI's own limit for what
/// they can fill. Anthropic publishes none.
pub const FOUND_TOKENS: u64 = 128_000;

/// Searches that the provider runs and charges for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SearchPrice {
    /// Units per search.
    pub per_search: u128,
    /// Units per input token of the model.
    pub input_per_token: u128,
    /// Input tokens that OpenAI bills for each search on some models, whatever it found.
    pub block: u64,
    /// The most input tokens that the model can read at once.
    pub window: u64,
    /// Input tokens that found text can fill at once, if the provider limits it.
    pub most_found: Option<u64>,
}

impl SearchPrice {
    /// The fixed blocks count beside the found text, because no document says whether they are
    /// a part of it.
    fn hold(&self, searches: u64) -> Option<u128> {
        let blocks = searches.checked_mul(self.block)?;
        let input = blocks.checked_add(FOUND_TOKENS)?;
        cost(&[(searches, self.per_search), (input, self.input_per_token)])
    }

    /// `prompt` is the reported input. If it is too small to contain the blocks, they are extra.
    fn charge(&self, searches: u64, prompt: u64) -> Option<u128> {
        let blocks = searches.checked_mul(self.block)?;
        let missing = if prompt < blocks { blocks } else { 0 };
        cost(&[(searches, self.per_search), (missing, self.input_per_token)])
    }
}

/// The policy's `model_prices`, by exact provider and upstream model. Keep the
/// book that made an estimate until its call settles.
#[derive(Clone, Debug, Default)]
pub struct PriceBook {
    pub text: HashMap<(String, String), TextPrice>,
    pub embeddings: HashMap<(String, String), EmbeddingPrice>,
    pub speech: HashMap<(String, String), SpeechPrice>,
    /// For models with a flat text price.
    pub searches: HashMap<(String, String), SearchPrice>,
}

impl PriceBook {
    fn search(&self, call: &Call) -> Option<&SearchPrice> {
        let key = (call.family.0.to_owned(), call.upstream_model.to_string());
        self.searches.get(&key)
    }

    fn price(&self, call: &Call) -> Result<&dyn Price, GatewayError> {
        fn find<'a, P: Price>(
            prices: &'a HashMap<(String, String), P>,
            call: &Call,
        ) -> Result<&'a dyn Price, GatewayError> {
            prices
                .get(&(call.family.0.to_owned(), call.upstream_model.to_string()))
                .map(|price| price as &dyn Price)
                .ok_or_else(|| refused(NO_PRICE))
        }
        match call.op {
            Operation::Chat
            | Operation::Messages
            | Operation::CountTokens
            | Operation::Responses
            | Operation::InputTokens
            | Operation::Compact => find(&self.text, call),
            Operation::Speech => find(&self.speech, call),
            // Every other route needs a price that a policy cannot express.
            _ => find(&self.embeddings, call),
        }
    }
}

impl Price for PriceBook {
    fn estimate(&self, call: &Call) -> Result<Units, GatewayError> {
        let price = self.price(call)?;
        let known = match call.bound.searches {
            Searches::None => return price.estimate(call),
            Searches::AtMost(most) => self.search(call).map(|search| (most, search)),
            Searches::Unlimited => None,
        };
        let (most, search) = known.ok_or_else(|| refused(NO_SEARCH_PRICE))?;
        let extra = search.hold(most).map(Units).ok_or_else(exceeded)?;
        let total = price.estimate(&covered(call))?.checked_add(extra);
        total
            .filter(|total| total.0 <= MAX_FULL_HOLD)
            .ok_or_else(exceeded)
    }

    fn charge(&self, call: &Call, outcome: &Outcome) -> Charge {
        let Ok(price) = self.price(call) else {
            return Charge::Pending;
        };
        let charge = price.charge(call, outcome);
        let (Charge::Exact(tokens), Proof::Final(usage) | Proof::Estimated(usage)) =
            (charge, outcome.proof)
        else {
            return charge;
        };
        if call.bound.searches == Searches::None {
            return charge;
        }
        // A count that the provider doesn't tell can't be guessed.
        let extra = usage
            .searches
            .zip(self.search(call))
            .and_then(|(searches, price)| price.charge(u64::from(searches), usage.prompt));
        settled(extra.and_then(|extra| tokens.0.checked_add(extra)))
    }

    /// The model may read everything again after each search, up to its window. The estimate has
    /// the rest: the longest reply and the price of all allowed searches.
    fn most_after(&self, call: &Call, seen: Searched) -> Option<Units> {
        // A provider can also report the found text and never show the search.
        let told = seen.searches > 0 || seen.read.is_some();
        let search = self
            .search(call)
            .filter(|_| told && call.bound.searches != Searches::None)?;
        let held = self.estimate(call).ok()?;
        let key = (call.family.0.to_owned(), call.upstream_model.to_string());
        let prompt = self.text.get(&key)?.prompt(&covered(call)).ok()?;
        // Without a word from the stream: the whole text, its reply and all that can be found.
        let read = seen.read.or_else(|| {
            let reply = call.requested_output.unwrap_or(call.completion_tokens);
            prompt.checked_add(reply)?.checked_add(search.most_found?)
        });
        let once = read.map_or(search.window, |read| read.min(search.window));
        let all = once.checked_mul(seen.searches.checked_add(1)?)?;
        let known = FOUND_TOKENS.checked_add(prompt)?;
        let more = cost(&[(all.checked_sub(known)?, search.input_per_token)])?;
        held.checked_add(Units(more))
    }
    /// Anthropic: "Token counting is free to use". OpenAI: "The moderation endpoint is free to
    /// use". OpenAI's guide says nothing about the price of counting input tokens.
    fn is_free(&self, call: &Call) -> bool {
        match call.op {
            Operation::CountTokens => true,
            Operation::Moderations => call.family.0 == "openai",
            _ => false,
        }
    }
    fn remark(
        &self,
        call: &Call,
        hold: Units,
        outcome: &Outcome,
        charge: Charge,
    ) -> Option<String> {
        self.price(call).ok()?.remark(call, hold, outcome, charge)
    }
}
