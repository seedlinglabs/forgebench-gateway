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
        CacheLife, Call, ErrorKind, GatewayError, Operation, Outcome, Proof, Searched, Searches,
        State, Surcharge, TokenUsage, UnitKind, Units, Value,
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

/// Prices of one request's tokens, as exact fractions: units per token times `scale`.
///
/// A cached token often costs a tenth of a unit. So only the sum of a whole call is ever rounded,
/// once and upwards.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ExactRates {
    pub scale: u128,
    pub input: u128,
    /// Read from the provider's cache.
    pub read: u128,
    /// Written to it, for the shorter and the longer time of [`CacheLife`].
    pub write_short: u128,
    pub write_long: u128,
    pub output: u128,
}

impl ExactRates {
    /// The same price for all input, cached or not.
    pub fn flat(input: u128, output: u128) -> Self {
        Self {
            scale: 1,
            input,
            read: input,
            write_short: input,
            write_long: input,
            output,
        }
    }

    /// The dearest input that a request which asks for `life` can be billed.
    fn dearest(&self, life: Option<CacheLife>) -> u128 {
        let short = self.input.max(self.read).max(self.write_short);
        match life {
            None => self.input.max(self.read),
            Some(CacheLife::Short) => short,
            Some(CacheLife::Long) => short.max(self.write_long),
        }
    }

    fn sum(&self, terms: &[(u64, u128)]) -> Option<u128> {
        cost(terms).map(|total| total.div_ceil(self.scale.max(1)))
    }

    fn charge(&self, usage: &TokenUsage, life: Option<CacheLife>) -> Option<u128> {
        let read = usage.cache_read.unwrap_or(0);
        let written = usage.cache_write.unwrap_or(0);
        let normal = usage
            .prompt
            .checked_sub(read)
            .and_then(|n| n.checked_sub(written));
        let long = usage.cache_write_long.unwrap_or(0);
        // The report can show writes that nothing in the request explains. They are billed all the
        // same, and without a word on their time it may be the longer one.
        let life = match (long, written) {
            (1.., _) => Some(CacheLife::Long),
            (0, 1..) => life.or(Some(CacheLife::Long)),
            (0, 0) => life,
        };
        let (Some(normal), true) = (normal, long <= written) else {
            // The parts don't add up, so none of them earns a lower price.
            return self.sum(&[
                (usage.prompt, self.dearest(life)),
                (usage.completion, self.output),
            ]);
        };
        // A provider that says nothing about writes may have made some.
        let rest = match usage.cache_write {
            Some(_) => self.input,
            None => self.dearest(life),
        };
        // Without a split, all writes may be kept for the longest time that was asked for.
        let (short, long, unsplit) = match usage.cache_write_long {
            Some(long) => (written - long, long, 0),
            None => (0, 0, written),
        };
        self.sum(&[
            (normal, rest),
            (read, self.read),
            (short, self.write_short),
            (long, self.write_long),
            (unsplit, self.dearest(life)),
            (usage.completion, self.output),
        ])
    }
}

/// What the tokens of a model cost.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TextRates {
    pub tokens: ExactRates,
    /// Above this many input tokens, cached ones included, the whole request has other prices.
    pub long_prompt: Option<(u64, ExactRates)>,
    /// The provider writes to its cache although nobody asked, for the shorter time.
    pub writes_unasked: bool,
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
                (proof.cache_write, proof.cache_write_long) = match writes {
                    Writes::Split { short, long } => (Some(short + long), Some(long)),
                    Writes::Total(writes) => (Some(writes), None),
                };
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
    /// One price for all input, relaxed holds and nothing known about the model.
    pub fn flat(input_per_token: u128, output_per_token: u128) -> Self {
        Self {
            tokens: ExactRates::flat(input_per_token, output_per_token),
            long_prompt: None,
            writes_unasked: false,
            reserve_max_output: false,
            longest: None,
            window: LARGEST_REPLY,
        }
    }

    fn of_length(&self, prompt: u64) -> &ExactRates {
        match &self.long_prompt {
            Some((above, rates)) if prompt > *above => rates,
            _ => &self.tokens,
        }
    }

    /// The longest-lived cache write that this call can cause. Unknown requests may ask for it all.
    fn life(&self, call: &Call) -> Option<CacheLife> {
        let unasked = self.writes_unasked.then_some(CacheLife::Short);
        let asked = call
            .bound
            .extent
            .map_or(Some(CacheLife::Long), |extent| extent.cache);
        asked.max(unasked)
    }

    fn charge(&self, call: &Call, usage: &TokenUsage) -> Option<u128> {
        self.of_length(usage.prompt).charge(usage, self.life(call))
    }

    /// The most that this much input and output can cost.
    fn ceiling(&self, call: &Call, prompt: u64, completion: u64) -> Option<u128> {
        let rates = self.of_length(prompt);
        rates.sum(&[
            (prompt, rates.dearest(self.life(call))),
            (completion, rates.output),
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
            Self::Flat(rates) => match text_proof(call, outcome) {
                Proof::Final(usage) => rates.charge(call, &usage),
                _ => Some(0),
            },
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

    /// What had arrived of an interrupted reply. The provider's cache counts lower the price if they
    /// had come, and otherwise all input has its highest rate.
    fn arrived(&self, call: &Call, usage: &TokenUsage) -> Option<u128> {
        let (input, output) = match self {
            Self::Flat(rates) => return rates.charge(call, usage),
            Self::Messages(r) => (r.normal.max(r.read).max(r.short).max(r.long), r.output),
            Self::OpenAiChat(r) | Self::OpenAiResponses(r) => (r.normal.max(r.read), r.output),
        };
        cost(&[(usage.prompt, input), (usage.completion, output)])
    }
}

impl TextPrice {
    /// The hold for a call whose prompt grows by `added` tokens while it runs. They are billed
    /// like the rest of it, and can turn it into a long prompt.
    fn hold(&self, call: &Call, added: u64) -> Result<Units, GatewayError> {
        let text = matches!(
            call.op,
            Operation::Chat | Operation::Messages | Operation::Responses | Operation::Compact
        );
        if !self.supports(call) || !text {
            return Err(refused(NO_PRICE));
        }
        let prompt = self.prompt(call)?.checked_add(added).ok_or_else(exceeded)?;
        let completion = call.completion_tokens;
        match self {
            Self::Flat(rates) if rates.reserve_max_output => rates
                .ceiling(call, prompt, Self::longest_reply(rates, call)?)
                .filter(|&amount| amount <= MAX_FULL_HOLD)
                .map(Units)
                .ok_or_else(exceeded),
            Self::Flat(rates) => {
                let rates = rates.of_length(prompt);
                let sum = rates.sum(&[(prompt, rates.input), (completion, rates.output)]);
                sum.map(Units).ok_or_else(exceeded)
            }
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

    /// What `tokens` of input add to the price of a call, if the provider bills them but left them
    /// out of its report. They can make the whole prompt a long one.
    fn unreported(&self, call: &Call, usage: &TokenUsage, tokens: u64) -> Option<u128> {
        match self {
            Self::Flat(rates) => {
                let prompt = usage.prompt.checked_add(tokens)?;
                let whole = rates.charge(call, &TokenUsage { prompt, ..*usage })?;
                // With more input, cache counts can add up that didn't before. That earns nothing.
                Some(whole.saturating_sub(rates.charge(call, usage)?))
            }
            Self::Messages(r) => cost(&[(tokens, r.normal)]),
            Self::OpenAiChat(r) | Self::OpenAiResponses(r) => cost(&[(tokens, r.normal)]),
        }
    }
}

impl Price for TextPrice {
    fn estimate(&self, call: &Call) -> Result<Units, GatewayError> {
        self.hold(call, 0)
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
            // The provider's own counts are in here, and one that can't be true proves nothing.
            Proof::Estimated(usage) if self.possible(call, usage.prompt, usage.completion) => {
                return settled(self.arrived(call, &usage));
            }
            Proof::Estimated(_) => return Charge::Pending,
            Proof::FinalUnits(_) | Proof::Unknown => return Charge::Pending,
        };
        let (prompt, completion) = (usage.prompt, usage.completion);
        if !self.possible(call, prompt, completion) {
            return Charge::Pending;
        }
        settled(match self {
            Self::Flat(rates) => rates.charge(call, &usage),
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
    /// Input tokens that OpenAI bills for each search on some models, whatever it found.
    pub block: u64,
    /// The most input tokens that the model can read at once.
    pub window: u64,
    /// Input tokens that found text can fill at once, if the provider limits it.
    pub most_found: Option<u64>,
}

impl SearchPrice {
    /// Input that so many searches can add to the prompt. The fixed blocks count beside the found
    /// text, because no document says whether they are a part of it.
    fn added(&self, searches: u64) -> Option<u64> {
        searches.checked_mul(self.block)?.checked_add(FOUND_TOKENS)
    }

    fn fees(&self, searches: u64) -> Option<u128> {
        self.per_search.checked_mul(searches.into())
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
    /// The prices of a call that may search: of its searches and of its tokens.
    fn search(&self, call: &Call) -> Option<(&SearchPrice, &TextPrice)> {
        let key = (call.family.0.to_owned(), call.upstream_model.to_string());
        self.searches.get(&key).zip(self.text.get(&key))
    }

    /// The hold for a call with `most` searches, if they add so much input.
    fn hold(&self, call: &Call, most: u64, added: Option<u64>) -> Result<Units, GatewayError> {
        let (search, text) = self.search(call).ok_or_else(|| refused(NO_SEARCH_PRICE))?;
        let tokens = text.hold(&covered(call), added.ok_or_else(exceeded)?)?;
        let fees = search.fees(most).map(Units).ok_or_else(exceeded)?;
        let total = tokens.checked_add(fees);
        total
            .filter(|total| total.0 <= MAX_FULL_HOLD)
            .ok_or_else(exceeded)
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
        let most = match call.bound.searches {
            Searches::None => return price.estimate(call),
            Searches::AtMost(most) => most,
            Searches::Unlimited => return Err(refused(NO_SEARCH_PRICE)),
        };
        let (search, _) = self.search(call).ok_or_else(|| refused(NO_SEARCH_PRICE))?;
        self.hold(call, most, search.added(most))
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
            .and_then(|(ran, (search, text))| {
                // A reported input that is too small to contain the blocks leaves them out.
                let blocks = search.block.checked_mul(ran.into())?;
                let missing = if usage.prompt < blocks { blocks } else { 0 };
                search
                    .fees(ran.into())?
                    .checked_add(text.unreported(call, &usage, missing)?)
            });
        settled(extra.and_then(|extra| tokens.0.checked_add(extra)))
    }

    /// The model may read everything again after each search, up to its window. The estimate has
    /// the rest: the longest reply and the price of all allowed searches.
    fn most_after(&self, call: &Call, seen: Searched) -> Option<Units> {
        // A provider can also report the found text and never show the search.
        let told = seen.searches > 0 || seen.read.is_some();
        let (search, text) = self.search(call).filter(|_| told)?;
        let Searches::AtMost(most) = call.bound.searches else {
            return None;
        };
        let prompt = text.prompt(&covered(call)).ok()?;
        // Without a word from the stream: the whole text, its reply and all that can be found.
        let read = seen.read.or_else(|| {
            let reply = call.requested_output.unwrap_or(call.completion_tokens);
            prompt.checked_add(reply)?.checked_add(search.most_found?)
        });
        let once = read.map_or(search.window, |read| read.min(search.window));
        let all = once.checked_mul(seen.searches.checked_add(1)?)?;
        let more = all.checked_sub(prompt.checked_add(FOUND_TOKENS)?)?;
        // A provider that ignores the limit charges for every search that it ran.
        let most = most.max(seen.searches);
        self.hold(call, most, search.added(most)?.checked_add(more))
            .ok()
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
