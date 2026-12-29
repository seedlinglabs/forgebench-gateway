//! Prices of web searches: what is held, what is charged, and what a broken stream can have cost.
#![allow(clippy::unwrap_used, clippy::panic)]

use gw_policy_rules::{ExactRates, FOUND_TOKENS, PriceBook, SearchPrice, TextPrice, TextRates};
use gw_types::{
    Call, Charge, Extent, Family, Operation, Outcome, Price, PromptBound, Proof, Searched,
    Searches, State, Surcharge, TokenUsage, Units,
};

const IN: u128 = 2;
const OUT: u128 = 8;
const SEARCH: u128 = 10_000;
const WINDOW: u64 = 200_000;

fn book(block: u64, priced: bool) -> PriceBook {
    let key = ("openai".to_owned(), "m".to_owned());
    let rates = TextRates {
        window: WINDOW,
        ..TextRates::flat(IN, OUT)
    };
    let mut book = PriceBook::default();
    book.text.insert(key.clone(), TextPrice::Flat(rates));
    let search = SearchPrice {
        per_search: SEARCH,
        block,
        window: WINDOW,
        most_found: None,
    };
    if priced {
        book.searches.insert(key, search);
    }
    book
}

fn extent(surcharge: Option<Surcharge>) -> Extent {
    Extent {
        input: 100,
        images: Some(0),
        images_estimated: 0,
        choices: Some(1),
        surcharge,
        cache: None,
        most_input: u64::MAX,
        most_output: u64::MAX,
    }
}

fn call(searches: Searches) -> Call {
    Call {
        op: Operation::Responses,
        alias: "a".into(),
        family: Family("openai"),
        upstream_model: "m".into(),
        stream: true,
        prompt_tokens: 100,
        completion_tokens: 50,
        bound: PromptBound {
            searches,
            extent: Some(extent(
                (searches != Searches::None).then_some(Surcharge::Search),
            )),
            ..PromptBound::default()
        },
        requested_output: Some(50),
        full_input: None,
        units: None,
    }
}

fn used(prompt: u64, searches: Option<u32>) -> Outcome {
    let usage = TokenUsage {
        prompt,
        completion: 50,
        searches,
        ..TokenUsage::default()
    };
    Outcome {
        state: State::Complete,
        status: Some(200),
        proof: Proof::Final(usage),
    }
}

#[test]
fn a_request_without_a_price_or_a_limit_is_a_400() {
    let refused = |book: PriceBook, searches| book.estimate(&call(searches)).unwrap_err();
    for error in [
        refused(book(0, false), Searches::AtMost(1)),
        refused(book(0, true), Searches::Unlimited),
    ] {
        assert_eq!(error.status, Some(400));
        assert!(error.message.contains("web_search_per_call"));
    }
    assert!(book(0, false).estimate(&call(Searches::None)).is_ok());
    // Another tool that the provider runs has no price, with or without a search.
    let mut other = call(Searches::AtMost(1));
    other.bound.extent = Some(extent(Some(Surcharge::Tool)));
    let error = book(0, true).estimate(&other).unwrap_err();
    assert_eq!(error.status, Some(400));
    // Nothing overflows, and a hold that no ledger can store is over every budget.
    let most = refused(book(8000, true), Searches::AtMost(u64::MAX));
    assert_eq!(most.status, Some(429));
}

#[test]
fn the_charge_of_an_honest_call_is_never_above_its_hold() {
    let tokens = 100 * IN + 50 * OUT;
    for block in [0, 8000] {
        let book = book(block, true);
        for most in [1, 4, 10] {
            let call = call(Searches::AtMost(most));
            let held = book.estimate(&call).unwrap().0;
            let fixed = u128::from(most * block + FOUND_TOKENS) * IN;
            assert_eq!(held, tokens + u128::from(most) * SEARCH + fixed);
            for ran in 0..=most {
                // Whether the provider reports its fixed blocks or not, and with any found text
                // up to the limit.
                for found in [0, 10, 20_000, FOUND_TOKENS] {
                    for reported in [0, ran * block] {
                        let prompt = 100 + found + reported;
                        let Charge::Exact(charge) =
                            book.charge(&call, &used(prompt, Some(ran as u32)))
                        else {
                            panic!("pending")
                        };
                        assert!(charge.0 <= held, "{block} {most} {ran} {found} {reported}");
                    }
                }
            }
        }
    }
}

#[test]
fn a_fixed_block_is_added_only_if_the_usage_cant_contain_it() {
    let (book, call) = (book(8000, true), call(Searches::AtMost(4)));
    let base = |prompt: u64| u128::from(prompt) * IN + 50 * OUT + 4 * SEARCH;
    for (prompt, extra) in [
        (32_010, 0),
        (32_000, 0),
        (31_999, 32_000 * IN),
        (10, 32_000 * IN),
        (80_010, 0),
    ] {
        let charge = book.charge(&call, &used(prompt, Some(4)));
        assert_eq!(
            charge,
            Charge::Exact(Units(base(prompt) + extra)),
            "{prompt}"
        );
    }
}

#[test]
fn an_unknown_count_stays_pending() {
    let (book, call) = (book(0, true), call(Searches::AtMost(4)));
    assert_eq!(book.charge(&call, &used(9, None)), Charge::Pending);
    let free = 9 * IN + 50 * OUT;
    assert_eq!(
        book.charge(&call, &used(9, Some(0))),
        Charge::Exact(Units(free))
    );
}

#[test]
fn a_broken_stream_can_have_read_everything_once_more_for_each_search() {
    let (mut book, call) = (book(0, true), call(Searches::AtMost(4)));
    let seen = |searches, read| Searched { searches, read };
    assert_eq!(book.most_after(&call, seen(0, None)), None);
    let rest = 50 * OUT + 4 * SEARCH;
    for (read, once) in [
        (None, WINDOW),
        (Some(150_000), 150_000),
        (Some(WINDOW * 9), WINDOW),
    ] {
        let most = book.most_after(&call, seen(2, read)).unwrap().0;
        assert_eq!(most, u128::from(3 * once) * IN + rest);
    }
    // Less than the hold has already.
    assert_eq!(book.most_after(&call, seen(1, Some(1000))), None);
    // The provider reports the found text without showing the search.
    let most = book.most_after(&call, seen(0, Some(180_000))).unwrap().0;
    assert_eq!(most, 180_000 * IN + rest);
    // OpenAI limits the found text, but doesn't show it.
    let key = ("openai".to_owned(), "m".to_owned());
    book.searches.get_mut(&key).unwrap().most_found = Some(FOUND_TOKENS);
    let most = book.most_after(&call, seen(2, None)).unwrap().0;
    assert_eq!(most, u128::from(3 * (FOUND_TOKENS + 150)) * IN + rest);
}

#[test]
fn a_strict_budget_believes_one_window_for_each_search() {
    let (mut book, call) = (book(0, true), call(Searches::AtMost(4)));
    let key = ("openai".to_owned(), "m".to_owned());
    let TextPrice::Flat(rates) = book.text.get_mut(&key).unwrap() else {
        panic!("flat")
    };
    (rates.reserve_max_output, rates.longest) = (true, Some(50));
    assert_ne!(
        book.charge(&call, &used(5 * WINDOW, Some(4))),
        Charge::Pending
    );
    assert_eq!(
        book.charge(&call, &used(5 * WINDOW + 1, Some(4))),
        Charge::Pending
    );
    assert!(book.estimate(&call).unwrap() >= Units(u128::from(FOUND_TOKENS) * IN));
}

#[test]
fn found_text_can_make_a_prompt_long_and_be_written_to_the_cache() {
    let (mut book, mut call) = (book(0, true), call(Searches::AtMost(2)));
    let key = ("openai".to_owned(), "m".to_owned());
    let TextPrice::Flat(rates) = book.text.get_mut(&key).unwrap() else {
        panic!("flat")
    };
    // Writes cost 5/4, a long prompt twice as much, and the provider writes unasked.
    let priced = |times: u128| ExactRates {
        scale: 4,
        input: 4 * IN * times,
        read: IN * times,
        write_short: 5 * IN * times,
        write_long: 5 * IN * times,
        output: 4 * OUT * times,
    };
    let limit = FOUND_TOKENS / 2;
    (rates.tokens, rates.long_prompt) = (priced(1), Some((limit, priced(2))));
    (
        rates.reserve_max_output,
        rates.longest,
        rates.writes_unasked,
    ) = (true, Some(50), true);
    let held = book.estimate(&call).unwrap().0;
    let input = u128::from(100 + FOUND_TOKENS);
    assert_eq!(
        held,
        (input * 5 * IN * 2).div_ceil(4) + 50 * OUT * 2 + 2 * SEARCH
    );
    // Whatever the provider reports up to the limit of found text, the hold covers it.
    for prompt in [100, limit, limit + 1, 100 + FOUND_TOKENS] {
        for (read, written) in [(0, 0), (0, prompt), (prompt, 0), (prompt / 2, prompt / 3)] {
            let mut outcome = used(prompt, Some(2));
            let Proof::Final(usage) = &mut outcome.proof else {
                panic!("final")
            };
            (usage.cache_read, usage.cache_write) = (Some(read), Some(written));
            let Charge::Exact(charge) = book.charge(&call, &outcome) else {
                panic!("pending")
            };
            assert!(
                charge.0 <= held,
                "{prompt} {read} {written}: {charge} > {held}"
            );
        }
    }
    // Without a search the same prompt is a short one.
    call.bound = PromptBound {
        extent: Some(extent(None)),
        ..PromptBound::default()
    };
    assert_eq!(
        book.estimate(&call).unwrap().0,
        (100 * 5 * IN).div_ceil(4) + 50 * OUT
    );
}

#[test]
fn a_missing_block_can_make_the_whole_prompt_long() {
    let (mut book, mut call) = (book(8000, true), call(Searches::AtMost(4)));
    let key = ("openai".to_owned(), "m".to_owned());
    let TextPrice::Flat(rates) = book.text.get_mut(&key).unwrap() else {
        panic!("flat")
    };
    let long = ExactRates::flat(2 * IN, 2 * OUT);
    (rates.long_prompt, rates.reserve_max_output) = (Some((35_000, long)), true);
    rates.longest = Some(50);
    let fees = 4 * SEARCH;
    for (prompt, times) in [(3000, 1), (3001, 2)] {
        // 32,000 tokens of blocks that the report leaves out, but the provider bills.
        let bill = u128::from(prompt + 32_000) * IN * times + 50 * OUT * times + fees;
        let charge = book.charge(&call, &used(prompt, Some(4)));
        assert_eq!(charge, Charge::Exact(Units(bill)), "{prompt}");
        assert!(bill <= book.estimate(&call).unwrap().0);
    }
    // More searches than the limit are charged and, after a broken stream, held.
    call.bound.searches = Searches::AtMost(1);
    let seen = |searches| Searched {
        searches,
        read: Some(WINDOW),
    };
    let most = book.most_after(&call, seen(3)).unwrap().0;
    assert_eq!(
        most,
        u128::from(4 * WINDOW + 3 * 8000) * 2 * IN + 100 * OUT + 3 * SEARCH
    );
}
