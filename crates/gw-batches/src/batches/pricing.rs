//! What a batch may cost and what it did cost. Ported from `batch_pricing.py` and the counting
//! half of `batch_contract.py`.
//!
//! The quote is made once, when the batch is submitted. It is stored with the job, and settlement
//! uses its prices, even if the policy has others by then.

use crate::batches::output::Tally;
use crate::error::{EVIDENCE, Error, Result, evidence};
use crate::files::input::{Endpoint, Totals};
use crate::text::{digest, get, index, is_blank, is_hex, is_model, object};
use gw_types::{PyStyle, Units, Value, py_dumps};
use std::collections::{HashMap, HashSet};

const MAX_TOKENS: u64 = (1 << 31) - 1;
const MAX_COST: u64 = (1 << 63) - 1;
pub(crate) const TERMINAL: [&str; 4] = ["completed", "failed", "expired", "cancelled"];

/// Price of one token in a batch, without any further discount.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rates {
    input: u64,
    output: u64,
}

impl Rates {
    /// `None` for a free input or a price beyond 63 bits.
    pub fn new(input: Units, output: Units) -> Option<Self> {
        let price = |units: Units| u64::try_from(units.0).ok().filter(|price| *price <= MAX_COST);
        Some(Self { input: price(input).filter(|price| *price > 0)?, output: price(output)? })
    }

    pub(crate) fn fits(self, endpoint: Endpoint) -> bool {
        (self.output == 0) == (endpoint == Endpoint::Embeddings)
    }

    fn cost(self, prompt: u64, completion: u64) -> Result<u64> {
        let tokens = prompt.checked_add(completion).filter(|sum| *sum <= MAX_TOKENS);
        tokens.ok_or(EVIDENCE)?;
        let inputs = prompt.checked_mul(self.input).ok_or(EVIDENCE)?;
        let outputs = completion.checked_mul(self.output).ok_or(EVIDENCE)?;
        inputs.checked_add(outputs).filter(|sum| *sum <= MAX_COST).ok_or(EVIDENCE)
    }
}

/// What the requests of a batch were, from trusted storage.
pub(crate) struct Binding<'a> {
    pub model: &'a str,
    pub endpoint: Endpoint,
    /// Digest of the row ID at the provider and the cap on output, one for each request.
    pub rows: Vec<(&'a str, u64)>,
    /// The client's own row IDs. `None` in files of the first version.
    pub clients: Option<HashMap<&'a str, &'a Value>>,
    /// Encoding and length, for requests that chose them.
    pub vectors: HashMap<&'a str, (&'a str, u64)>,
}

impl<'a> Binding<'a> {
    pub fn read(value: &'a Value) -> Option<Self> {
        let known = ["model", "endpoint", "digest", "ids", "caps", "vectors", "client_ids"];
        if !crate::text::only(value, &known) {
            return None;
        }
        let model = value.get("model")?.as_str().filter(|model| !is_blank(model))?;
        let endpoint = Endpoint::read(value.get("endpoint")?.as_str()?)?;
        value.get("digest")?.as_str().filter(|digest| is_hex(digest, 64))?;
        let (ids, caps) = (value.get("ids")?.as_array()?, value.get("caps")?.as_array()?);
        let range = if endpoint == Endpoint::Chat { 1..=4096 } else { 0..=0 };
        let row = |(id, cap): (&'a Value, &'a Value)| {
            let id = id.as_str().filter(|id| is_hex(id, 64))?;
            Some((id, cap.as_u64().filter(|cap| range.contains(cap))?))
        };
        let rows: Vec<_> = ids.iter().zip(caps).map(row).collect::<Option<_>>()?;
        let names: HashSet<&str> = rows.iter().map(|(id, _)| *id).collect();
        if rows.is_empty() || ids.len() != caps.len() || names.len() != rows.len() {
            return None;
        }
        let clients = match value.get("client_ids") {
            None => None,
            Some(clients) => {
                clients.as_object()?;
                let clients = index(clients);
                let fine = |id: &&str| !is_blank(id) && id.chars().count() <= 128;
                let own: HashSet<&str> =
                    clients.values().filter_map(|id| id.as_str().filter(fine)).collect();
                let all = clients.keys().all(|id| names.contains(id));
                if !all || clients.len() != rows.len() || own.len() != rows.len() {
                    return None;
                }
                Some(clients)
            }
        };
        let mut vectors = HashMap::new();
        if let Some(value) = value.get("vectors") {
            for (id, shape) in value.as_object().filter(|v| !v.is_empty())? {
                let [encoding, size] = shape.as_array()? else { return None };
                let encoding = encoding.as_str().filter(|e| matches!(*e, "float" | "base64"))?;
                let size = size.as_u64().filter(|size| (1..=3072).contains(size))?;
                if endpoint != Endpoint::Embeddings || !names.contains(&**id) {
                    return None;
                }
                vectors.insert(&**id, (encoding, size));
            }
        }
        Some(Self { model, endpoint, rows, clients, vectors })
    }

    fn caps(&self) -> u64 {
        self.rows.iter().map(|(_, cap)| cap).sum()
    }
}

/// Fix the prices and the highest cost of a batch.
pub(crate) fn freeze(
    binding: &Value,
    totals: Totals,
    upstream: &str,
    rates: Rates,
) -> Result<Value> {
    let read = Binding::read(binding).ok_or(EVIDENCE)?;
    if !rates.fits(read.endpoint) {
        return Err(Error::Failed);
    }
    let requests = u64::try_from(read.rows.len()).map_err(|_| EVIDENCE)?;
    evidence(totals.requests == requests && totals.completion == read.caps())?;
    evidence(read.endpoint == Endpoint::Chat || totals.prompt >= requests)?;
    let mut terms = object([
        ("binding", binding.clone()),
        ("upstream", upstream.into()),
        (
            "rates",
            object([
                ("input_per_token", rates.input.into()),
                ("output_per_token", rates.output.into()),
            ]),
        ),
        ("prompt_tokens", totals.prompt.into()),
        ("estimate", rates.cost(totals.prompt, totals.completion)?.into()),
    ]);
    let checksum = checksum(&terms)?;
    terms.set("checksum", checksum.into());
    Ok(terms)
}

/// Finds accidental changes. The quote still has to come from trusted storage.
fn checksum(terms: &Value) -> Result<String> {
    let text = py_dumps(terms, PyStyle::CanonicalSorted).map_err(|_| EVIDENCE)?;
    Ok(digest(text.as_bytes()))
}

/// A quote from storage, checked in full.
pub(crate) struct Quote<'a> {
    pub binding: Binding<'a>,
    pub upstream: &'a str,
    rates: Rates,
}

impl<'a> Quote<'a> {
    pub fn read(quote: &'a Value) -> Result<Self> {
        let names = ["binding", "upstream", "rates", "prompt_tokens", "estimate", "checksum"];
        evidence(crate::text::exactly(quote, &names))?;
        let mut terms = quote.clone();
        let claimed = terms.remove("checksum").ok_or(EVIDENCE)?;
        evidence(claimed.as_str() == Some(&checksum(&terms)?))?;
        drop(terms);
        Self::parts(quote).ok_or(EVIDENCE)
    }

    fn parts(quote: &'a Value) -> Option<Self> {
        let rates = quote.get("rates")?;
        let price = |name: &str| Some(Units(rates.get(name)?.as_u64()?.into()));
        let read = Rates::new(price("input_per_token")?, price("output_per_token")?)?;
        let binding = Binding::read(quote.get("binding")?)?;
        let upstream = quote.get("upstream")?.as_str().filter(|name| !is_blank(name))?;
        let prompt = quote.get("prompt_tokens")?.as_u64()?;
        let cost = read.cost(prompt, binding.caps()).ok()?;
        let fine = rates.as_object()?.len() == 2
            && read.fits(binding.endpoint)
            && quote.get("estimate")?.as_u64() == Some(cost);
        fine.then_some(Self { binding, upstream, rates: read })
    }

    /// The price of the requests that provably succeeded in a finished batch. It can be more than
    /// the quote. `output` is what [`project`](super::output::project) counted in the output file.
    pub fn settle(&self, snapshot: &Value, output: Option<&Tally>) -> Result<(u64, u64, u64)> {
        let text = |name: &str| get(snapshot, name).and_then(Value::as_str);
        evidence(text("status").is_some_and(|status| TERMINAL.contains(&status)))?;
        let own = |endpoint: &Value| endpoint.as_str() == Some(self.binding.endpoint.path());
        evidence(snapshot.get("endpoint").is_none_or(own))?;
        if let Some(model) = get(snapshot, "model") {
            evidence(model.as_str().is_some_and(|model| is_model(model, self.upstream)))?;
        }
        let count = completed(snapshot, self.binding.rows.len())?;
        let (prompt, completion) = match output {
            None => {
                evidence(count == 0 && text("output_file_id").is_none())?;
                (0, 0)
            }
            Some(tally) => {
                evidence(count > 0 && tally.rows == count)?;
                evidence(text("output_file_id").is_some_and(|id| !is_blank(id)))?;
                verify_totals(snapshot, tally.prompt, tally.completion)?;
                (tally.prompt, tally.completion)
            }
        };
        Ok((prompt, completion, self.rates.cost(prompt, completion)?))
    }
}

/// A whole number that is exactly an integer in JSON.
pub(crate) fn count(value: Option<&Value>) -> Result<u64> {
    value.and_then(Value::as_number).filter(|n| n.is_int()).and_then(|n| n.as_u64()).ok_or(EVIDENCE)
}

/// How many requests succeeded, if the counters fit together.
pub(crate) fn completed(snapshot: &Value, requests: usize) -> Result<u64> {
    let counts = get(snapshot, "request_counts").ok_or(EVIDENCE)?;
    let (total, ok) = (count(counts.get("total"))?, count(counts.get("completed"))?);
    let failed = count(counts.get("failed"))?;
    let all = u64::try_from(requests).map_err(|_| EVIDENCE)?;
    let done = ok.checked_add(failed).ok_or(EVIDENCE)?;
    evidence(done <= total && total <= all)?;
    match snapshot.get("status").and_then(Value::as_str) {
        Some("cancelled" | "expired") => evidence(total == all)?,
        Some("completed") => evidence(done == total && total == all)?,
        _ => {}
    }
    let output = get(snapshot, "output_file_id").is_some_and(|id| id.as_str() != Some(""));
    evidence(output == (ok > 0))?;
    if ok == 0 {
        verify_totals(snapshot, 0, 0)?;
    }
    Ok(ok)
}

/// Every total in `usage` must agree with the sum of the parts.
pub(crate) fn verify_totals(value: &Value, prompt: u64, completion: u64) -> Result<()> {
    let Some(usage) = get(value, "usage") else { return Ok(()) };
    evidence(usage.as_object().is_some())?;
    let total = prompt.checked_add(completion).ok_or(EVIDENCE)?;
    for (name, expected) in [
        ("input_tokens", prompt),
        ("output_tokens", completion),
        ("prompt_tokens", prompt),
        ("completion_tokens", completion),
        ("total_tokens", total),
    ] {
        if let Some(value) = usage.get(name) {
            evidence(count(Some(value))? == expected)?;
        }
    }
    Ok(())
}
