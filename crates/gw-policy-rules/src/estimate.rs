//! Per-request USD quotes for token counts. Sums are exact decimals. Only the
//! final amounts are rounded, once, to the nearest `f64`.

use crate::{json::get, types::Value};
use gw_types::text::is_printable;

/// Every count stays exact for clients that decode JSON numbers as binary64.
pub const MAX_COUNT: u64 = (1 << 53) - 1;

const REQUIRED: [&str; 3] = ["model", "input_tokens", "output_tokens"];
const COUNTS: [&str; 4] = [
    "input_tokens",
    "output_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
];

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum EstimateError {
    /// Outside the supported schema. The message is safe to show.
    Invalid(String),
    /// The rates cannot produce a usable quote. Clients get one generic 400.
    Unpriced(&'static str),
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct EstimateRequest {
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
}

/// Validate a decoded body and preserve the exact requested alias.
pub fn parse_estimate(body: &Value) -> Result<EstimateRequest, EstimateError> {
    let invalid = |message: String| Err(EstimateError::Invalid(message));
    let Value::Object(members) = body else {
        return invalid("request body must be an object".into());
    };
    for field in REQUIRED {
        if get(members, field).is_none() {
            return invalid(format!("{field} is required"));
        }
    }
    if members
        .iter()
        .any(|(key, _)| key != "model" && !COUNTS.contains(&key.as_str()))
    {
        return invalid("request contains unsupported fields".into());
    }
    let model = match get(members, "model") {
        Some(Value::String(model))
            if model.chars().any(|c| c != ' ')
                && model.chars().count() <= 512
                && is_printable(model) =>
        {
            model.clone()
        }
        _ => return invalid("model must be a nonempty alias".into()),
    };
    let mut counts = [0; 4];
    for (count, field) in counts.iter_mut().zip(COUNTS) {
        *count = match get(members, field) {
            None => 0,
            Some(Value::Number(number)) if number.as_u64().is_some_and(|n| n <= MAX_COUNT) => {
                number.as_u64().unwrap_or(0)
            }
            Some(_) => {
                return invalid(format!("{field} must be an integer from 0 to {MAX_COUNT}"));
            }
        };
    }
    let [input_tokens, output_tokens, read, write] = counts;
    // Each is below 2^53, so the sum fits.
    if read + write > input_tokens {
        return invalid("cache token counts together cannot exceed input_tokens".into());
    }
    Ok(EstimateRequest {
        model,
        input_tokens,
        output_tokens,
        cache_read_input_tokens: read,
        cache_creation_input_tokens: write,
    })
}

/// A nonnegative decimal: `coefficient * 10^exponent` USD per token.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rate {
    coefficient: u128,
    exponent: i32,
}
impl Rate {
    pub fn new(coefficient: u128, exponent: i32) -> Self {
        // Beyond these bounds every nonzero value is zero or infinite as f64,
        // which is refused either way.
        let exponent = if coefficient == 0 {
            0
        } else {
            exponent.clamp(-400, 400)
        };
        Self {
            coefficient,
            exponent,
        }
    }

    fn json(self) -> Result<f64, EstimateError> {
        Big::from(self.coefficient).json(self.exponent)
    }
}

/// Resolved rates. `None` means that the cache rate is unknown.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct QuoteRates {
    pub input: Rate,
    pub output: Rate,
    pub read: Option<Rate>,
    pub write: Option<Rate>,
}
impl QuoteRates {
    /// A policy's flat text price. All input costs the same, cache hits and
    /// writes included. `units_per_usd` must be a power of ten up to 10^18.
    pub fn from_flat(input: u128, output: u128, units_per_usd: u64) -> Option<Self> {
        let places = (0..=18).find(|&n| 10u64.pow(n) == units_per_usd)?;
        let rate = |units| Rate::new(units, -(places as i32));
        Some(Self {
            input: rate(input),
            output: rate(output),
            read: Some(rate(input)),
            write: Some(rate(input)),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct TokenRates {
    pub input: f64,
    pub output: f64,
    pub cache_read: Option<f64>,
    pub cache_creation: Option<f64>,
}
impl TokenRates {
    /// Names and values in Python's order.
    pub fn fields(&self) -> [(&'static str, Option<f64>); 4] {
        [
            ("input_cost_per_token", Some(self.input)),
            ("output_cost_per_token", Some(self.output)),
            ("cache_read_input_token_cost", self.cache_read),
            ("cache_creation_input_token_cost", self.cache_creation),
        ]
    }
}

/// Validate rates for discovery, or for a quote if `request` is given. Cache
/// rates are required only for billed cache tokens.
pub fn token_rates(
    rates: &QuoteRates,
    request: Option<&EstimateRequest>,
) -> Result<TokenRates, EstimateError> {
    let optional = |rate: Option<Rate>, count: fn(&EstimateRequest) -> u64| match rate {
        Some(rate) => rate.json().map(Some),
        None if request.is_some_and(|request| count(request) > 0) => Err(EstimateError::Unpriced(
            "a required or supplied token rate is unavailable or invalid",
        )),
        None => Ok(None),
    };
    Ok(TokenRates {
        input: rates.input.json()?,
        output: rates.output.json()?,
        cache_read: optional(rates.read, |r| r.cache_read_input_tokens)?,
        cache_creation: optional(rates.write, |r| r.cache_creation_input_tokens)?,
    })
}

/// The rates that discovery may show. Empty if any is unusable.
pub fn advertised_rates(rates: Option<&QuoteRates>) -> Vec<(&'static str, f64)> {
    rates
        .and_then(|rates| token_rates(rates, None).ok())
        .map(|rates| {
            rates
                .fields()
                .into_iter()
                .filter_map(|(name, rate)| Some((name, rate?)))
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Clone, PartialEq, Debug)]
pub struct Quote {
    pub request: EstimateRequest,
    pub total: f64,
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_creation: f64,
    pub rates: TokenRates,
}
impl Quote {
    /// The amounts and rates in the order of the reply, after the model and
    /// the four token counts.
    pub fn amounts(&self) -> [(&'static str, Option<f64>); 9] {
        let [a, b, c, d] = self.rates.fields();
        [
            ("cost_per_request", Some(self.total)),
            ("input_cost_per_request", Some(self.input)),
            ("output_cost_per_request", Some(self.output)),
            ("cache_read_cost_per_request", Some(self.cache_read)),
            ("cache_creation_cost_per_request", Some(self.cache_creation)),
            a,
            b,
            c,
            d,
        ]
    }
}

pub fn estimate(request: &EstimateRequest, rates: &QuoteRates) -> Result<Quote, EstimateError> {
    let prices = token_rates(rates, Some(request))?;
    let (read, write) = (
        request.cache_read_input_tokens,
        request.cache_creation_input_tokens,
    );
    let plain = request
        .input_tokens
        .checked_sub(read)
        .and_then(|rest| rest.checked_sub(write))
        .ok_or_else(|| {
            EstimateError::Invalid("cache token counts together cannot exceed input_tokens".into())
        })?;
    let zero = Rate::new(0, 0);
    let units = [
        rates.input,
        rates.output,
        rates.read.unwrap_or(zero),
        rates.write.unwrap_or(zero),
    ];
    // Bring every rate to the smallest exponent, then add whole numbers.
    let exponent = units.iter().map(|rate| rate.exponent).min().unwrap_or(0);
    let product = |count: u64, rate: Rate| {
        let mut big = Big::from(rate.coefficient);
        big.multiply(count);
        big.shift((rate.exponent - exponent).unsigned_abs());
        big
    };
    let read_cost = product(read, units[2]);
    let write_cost = product(write, units[3]);
    let mut input_cost = product(plain, units[0]);
    input_cost.add(&read_cost);
    input_cost.add(&write_cost);
    let output_cost = product(request.output_tokens, units[1]);
    let mut total = input_cost.clone();
    total.add(&output_cost);
    Ok(Quote {
        request: request.clone(),
        total: total.json(exponent)?,
        input: input_cost.json(exponent)?,
        output: output_cost.json(exponent)?,
        cache_read: read_cost.json(exponent)?,
        cache_creation: write_cost.json(exponent)?,
        rates: prices,
    })
}

const LIMB: u64 = 1_000_000_000;

/// A nonnegative whole number of any size. Limbs hold nine digits, lowest first.
#[derive(Clone)]
struct Big(Vec<u64>);

impl From<u128> for Big {
    fn from(mut value: u128) -> Self {
        let mut limbs = Vec::new();
        while value > 0 {
            limbs.push((value % u128::from(LIMB)) as u64);
            value /= u128::from(LIMB);
        }
        Self(limbs)
    }
}

impl Big {
    fn multiply(&mut self, factor: u64) {
        let mut carry = 0u128;
        for limb in &mut self.0 {
            // Below 2^30 * 2^64 + 2^65.
            carry += u128::from(*limb) * u128::from(factor);
            *limb = (carry % u128::from(LIMB)) as u64;
            carry /= u128::from(LIMB);
        }
        self.0.extend(Self::from(carry).0);
    }

    /// Multiply by a power of ten.
    fn shift(&mut self, places: u32) {
        self.multiply(10u64.pow(places % 9));
        let zeros = (places / 9) as usize;
        self.0.splice(0..0, std::iter::repeat_n(0, zeros));
    }

    fn add(&mut self, other: &Self) {
        let length = self.0.len().max(other.0.len());
        self.0.resize(length, 0);
        let mut carry = 0;
        for (i, limb) in self.0.iter_mut().enumerate() {
            let sum = *limb + other.0.get(i).copied().unwrap_or(0) + carry;
            *limb = sum % LIMB;
            carry = sum / LIMB;
        }
        if carry > 0 {
            self.0.push(carry);
        }
    }

    /// The nearest `f64`. Refuses infinity and a nonzero amount that rounds to zero.
    fn json(&self, exponent: i32) -> Result<f64, EstimateError> {
        if self.0.iter().all(|&limb| limb == 0) {
            return Ok(0.0);
        }
        let mut text = String::with_capacity(self.0.len() * 9 + 6);
        for limb in self.0.iter().rev() {
            text.push_str(&format!("{limb:09}"));
        }
        text.push_str(&format!("e{exponent}"));
        match text.parse::<f64>() {
            Ok(number) if number.is_finite() && number > 0.0 => Ok(number),
            _ => Err(EstimateError::Unpriced(
                "token rates and costs must fit finite JSON numbers",
            )),
        }
    }
}
