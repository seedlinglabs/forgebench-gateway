//! What OpenAI and Anthropic publish about cached input and long prompts, as ratios to a model's
//! normal prices. In thousandths, because no ratio in the lists is finer.
//!
//! Sources, read on 28 December 2026: <https://platform.claude.com/docs/en/about-claude/pricing> and
//! <https://developers.openai.com/api/docs/pricing>, standard prices. A model that isn't in OpenAI's
//! list has no ratios here, because its page gives none.

/// Ratios to the normal input and output price, in thousandths.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Ratios {
    pub read: u32,
    /// Anthropic: 5 minutes. OpenAI: 30 minutes.
    pub write_short: u32,
    /// Anthropic: an hour. OpenAI: 12 hours.
    pub write_long: u32,
    /// Above so many input tokens, the ratio of the input and of the output price.
    pub long_prompt: Option<(u64, u32, u32)>,
}

const PLAIN: Ratios = Ratios { read: 1000, write_short: 1000, write_long: 1000, long_prompt: None };
/// "Above 272,000 input tokens, Long rates apply to all input and output tokens in that request."
const LONG: Option<(u64, u32, u32)> = Some((272_000, 2000, 1500));

/// Models of OpenAI's list: the cached ratio, whether writes cost extra, and long prices.
const OPENAI: [(&str, u32, bool, bool); 24] = [
    ("gpt-6.3-astra", 50, true, true),
    ("gpt-6.2-astra", 50, true, true),
    ("gpt-6.2-sol", 50, true, true),
    ("gpt-6.1-sol", 50, true, true),
    ("gpt-6.1-terra", 50, true, true),
    ("gpt-6-astra", 100, true, true),
    ("gpt-6-sol", 100, true, true),
    ("gpt-6-luna", 100, true, true),
    ("gpt-5.6-sol", 100, true, true),
    ("gpt-5.6-terra", 100, true, true),
    ("gpt-5.6-luna", 100, true, true),
    ("gpt-5.5", 100, false, true),
    ("gpt-5.5-pro", 1000, false, true),
    ("gpt-5.4", 100, false, true),
    ("gpt-5.4-pro", 1000, false, true),
    ("gpt-5.4-mini", 100, false, false),
    ("gpt-5.4-nano", 100, false, false),
    ("gpt-5.2", 100, false, false),
    ("gpt-5.2-pro", 1000, false, false),
    ("gpt-5.1", 100, false, false),
    ("gpt-4.1", 250, false, false),
    ("gpt-4.1-mini", 250, false, false),
    ("gpt-4o", 500, false, false),
    ("gpt-4o-mini", 500, false, false),
];

/// Claude models whose cache reads cost less than the usual tenth.
const CLAUDE: [(&str, u32); 8] = [
    ("claude-fable-5-2", 25),
    ("claude-mythos-5-2", 25),
    ("claude-fable-5-1", 25),
    ("claude-mythos-5-1", 25),
    ("claude-opus-5-6", 50),
    ("claude-opus-5-5", 50),
    ("claude-sonnet-5-6", 50),
    ("claude-sonnet-5-5", 50),
];

/// `None` if the provider publishes nothing for this model.
pub(crate) fn ratios(provider: &str, model: &str) -> Option<Ratios> {
    match provider {
        "openai" => {
            let found = OPENAI.iter().find(|(name, ..)| is_model(model, name))?;
            let (_, read, writes, long) = *found;
            let (write_short, write_long) = if writes { (1250, 2500) } else { (1000, 1000) };
            let long_prompt = LONG.filter(|_| long);
            Some(Ratios { read, write_short, write_long, long_prompt })
        }
        // "All other models use the standard 0.1x multiplier."
        "anthropic" if model.starts_with("claude-") => {
            let special = CLAUDE.iter().find(|(name, _)| is_model(model, name));
            // The only Claude model that is priced by the length of the prompt.
            let long = is_model(model, "claude-haiku-5-5").then_some((100_000, 5000, 5000));
            Some(Ratios {
                read: special.map_or(100, |(_, read)| *read),
                write_short: 1250,
                write_long: 2000,
                long_prompt: long,
            })
        }
        _ => None,
    }
}

/// The name itself or one of its dated versions, such as `gpt-4o-2024-08-06`.
fn is_model(model: &str, name: &str) -> bool {
    let Some(rest) = model.strip_prefix(name) else { return false };
    let date = rest.strip_prefix('-').map(|date| date.replace('-', ""));
    rest.is_empty() || date.is_some_and(|d| d.len() == 8 && d.bytes().all(|b| b.is_ascii_digit()))
}

/// Prices of one request's tokens, as exact fractions: units per token times `scale`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub struct TokenPrices {
    pub scale: u128,
    pub input: u128,
    /// Read from the provider's cache.
    pub read: u128,
    /// Written to it for the shorter and the longer time that the provider offers.
    pub write_short: u128,
    pub write_long: u128,
    pub output: u128,
}

impl TokenPrices {
    /// The same price for all input, cached or not.
    pub fn flat(input: u128, output: u128) -> Self {
        Self { scale: 1, input, read: input, write_short: input, write_long: input, output }
    }
}

/// What the policy itself says about cached input, in units per token.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct Own {
    pub read: Option<u128>,
    pub write_short: Option<u128>,
    pub write_long: Option<u128>,
    /// Threshold, input price and output price.
    pub long_prompt: Option<(u64, u128, u128)>,
}

/// The prices of a model, and those of its long prompts. `None` on overflow.
pub(crate) fn token_prices(
    (input, output): (u128, u128),
    published: Option<Ratios>,
    own: Own,
) -> Option<(TokenPrices, Option<(u64, TokenPrices)>)> {
    const THOUSAND: u128 = 1000;
    let ratios = published.unwrap_or(PLAIN);
    let one = |own: Option<u128>, ratio: u32| match own {
        Some(price) => price.checked_mul(THOUSAND),
        None => input.checked_mul(ratio.into()),
    };
    let normal = TokenPrices {
        scale: THOUSAND,
        input: input.checked_mul(THOUSAND)?,
        read: one(own.read, ratios.read)?,
        write_short: one(own.write_short, ratios.write_short)?,
        write_long: one(own.write_long, ratios.write_long)?,
        output: output.checked_mul(THOUSAND)?,
    };
    let long = match (own.long_prompt, ratios.long_prompt) {
        (Some((above, input, output)), _) => {
            Some((above, input.checked_mul(THOUSAND)?, output.checked_mul(THOUSAND)?))
        }
        (None, Some((above, more, output_more))) => {
            Some((above, input.checked_mul(more.into())?, output.checked_mul(output_more.into())?))
        }
        (None, None) => None,
    };
    let Some((above, long_input, long_output)) = long else { return Some((normal, None)) };
    // Cached tokens keep their ratio to the input price: long input times read over input. Input
    // that is free has no ratio, so in a long prompt its cached tokens cost as much as the others,
    // or what they do in a short one if that is more.
    let long = if input == 0 {
        TokenPrices {
            scale: THOUSAND,
            input: long_input,
            read: normal.read.max(long_input),
            write_short: normal.write_short.max(long_input),
            write_long: normal.write_long.max(long_input),
            output: long_output,
        }
    } else {
        let scaled = |price: u128| long_input.checked_mul(price);
        TokenPrices {
            scale: normal.input.checked_mul(THOUSAND)?,
            input: scaled(normal.input)?,
            read: scaled(normal.read)?,
            write_short: scaled(normal.write_short)?,
            write_long: scaled(normal.write_long)?,
            output: long_output.checked_mul(normal.input)?,
        }
    };
    Some((normal, Some((above, long))))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Prices in dollars per million tokens, times 1000, copied from both lists: input, short and
    /// long write, read, output, and the same for long prompts.
    #[test]
    fn ratios_give_the_published_prices() {
        type Row = (&'static str, &'static str, [u128; 5], Option<(u64, [u128; 5])>);
        let rows: [Row; 14] = [
            ("anthropic", "claude-fable-5-2", [8000, 10_000, 16_000, 200, 40_000], None),
            ("anthropic", "claude-fable-5-1", [10_000, 12_500, 20_000, 250, 50_000], None),
            ("anthropic", "claude-opus-5-6", [4000, 5000, 8000, 200, 20_000], None),
            ("anthropic", "claude-opus-5", [5000, 6250, 10_000, 500, 25_000], None),
            ("anthropic", "claude-sonnet-5-6", [2000, 2500, 4000, 100, 10_000], None),
            ("anthropic", "claude-haiku-4-5-20251001", [1000, 1250, 2000, 100, 5000], None),
            (
                "anthropic",
                "claude-haiku-5-5",
                [100, 125, 200, 10, 500],
                Some((100_000, [500, 625, 1000, 50, 2500])),
            ),
            (
                "openai",
                "gpt-6.2-sol",
                [2000, 2500, 5000, 100, 10_000],
                Some((272_000, [4000, 5000, 10_000, 200, 15_000])),
            ),
            (
                "openai",
                "gpt-6-luna",
                [100, 125, 250, 10, 500],
                Some((272_000, [200, 250, 500, 20, 750])),
            ),
            (
                "openai",
                "gpt-5.6-terra",
                [2000, 2500, 5000, 200, 12_000],
                Some((272_000, [4000, 5000, 10_000, 400, 18_000])),
            ),
            (
                "openai",
                "gpt-5.4",
                [2500, 2500, 2500, 250, 15_000],
                Some((272_000, [5000, 5000, 5000, 500, 22_500])),
            ),
            ("openai", "gpt-4.1-mini", [400, 400, 400, 100, 1600], None),
            ("openai", "gpt-4o-2024-08-06", [2500, 2500, 2500, 1250, 10_000], None),
            ("openrouter", "anthropic/claude-opus-5-6", [4000, 4000, 4000, 4000, 20_000], None),
        ];
        for (provider, model, normal, long) in rows {
            let prices = (normal[0], normal[4]);
            let (short, longer) =
                token_prices(prices, ratios(provider, model), Own::default()).unwrap();
            let exact = |p: TokenPrices| {
                [p.input, p.write_short, p.write_long, p.read, p.output].map(|price| {
                    assert_eq!(price % p.scale, 0, "{model}");
                    price / p.scale
                })
            };
            assert_eq!(exact(short), normal, "{model}");
            assert_eq!(longer.map(|(above, p)| (above, exact(p))), long, "{model}");
        }
    }

    #[test]
    fn only_a_listed_name_or_its_dated_version_counts() {
        assert!(ratios("openai", "gpt-5.4-mini").unwrap().long_prompt.is_none());
        assert_eq!(ratios("openai", "gpt-6.2-astra-healthcare"), None);
        assert_eq!(ratios("openai", "gpt-4o-search-preview"), None);
        assert_eq!(ratios("azure", "gpt-4o"), None);
        assert_eq!(ratios("anthropic", "claude-opus-5").unwrap().read, 100);
    }

    #[test]
    fn own_prices_win_and_keep_their_ratio_in_long_prompts() {
        let own = Own { read: Some(1), long_prompt: Some((5, 6, 9)), ..Own::default() };
        let (short, long) = token_prices((3, 4), None, own).unwrap();
        assert_eq!((short.read, short.write_long, short.scale), (1000, 3000, 1000));
        // A third of 6 is 2, exactly.
        let (above, long) = long.unwrap();
        assert_eq!((above, long.read / long.scale, long.read % long.scale), (5, 2, 0));
        assert_eq!((long.input / long.scale, long.output / long.scale), (6, 9));
        assert!(token_prices((u128::MAX, 1), None, Own::default()).is_none());
    }

    #[test]
    fn free_input_gives_no_free_cache_in_a_long_prompt() {
        let own =
            |write| Own { write_short: write, long_prompt: Some((5, 6, 9)), ..Own::default() };
        for published in [None, ratios("openai", "gpt-6-luna")] {
            for (write, wanted) in [(None, 6), (Some(2), 6), (Some(8), 8)] {
                let (_, long) = token_prices((0, 4), published, own(write)).unwrap();
                let (_, p) = long.unwrap();
                let each = [p.input, p.read, p.write_short, p.write_long, p.output];
                assert_eq!(each.map(|price| price / p.scale), [6, 6, wanted, 6, 9]);
            }
        }
    }
}
