//! Process-local selection among replicas of one provider and model.
//!
//! Times are seconds in `f64` and every formula keeps Python's order of
//! operations, so boundaries and rounded retry delays agree to the last bit.

use std::{
    collections::{BTreeMap, VecDeque, hash_map::RandomState},
    hash::{BuildHasher, Hasher},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use crate::types::{Clock, ConfigError};

const MAX_REPLICAS: usize = 32;
const MAX_COOLDOWN: u32 = 3600;
const MAX_ALLOWED_FAILS: u32 = 100;
const WINDOW_SECONDS: f64 = 60.0;
const LATENCY_ALPHA: f64 = 0.25;
const PROBE_INTERVAL_PER_REPLICA: u64 = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Strategy {
    RoundRobin,
    LeastBusy,
    LatencyBased,
    UsageBased,
    SimpleShuffle,
}
impl Strategy {
    pub const ALL: [Self; 5] = [
        Self::RoundRobin,
        Self::LeastBusy,
        Self::LatencyBased,
        Self::UsageBased,
        Self::SimpleShuffle,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Self::RoundRobin => "round_robin",
            Self::LeastBusy => "least_busy",
            Self::LatencyBased => "latency_based",
            Self::UsageBased => "usage_based",
            Self::SimpleShuffle => "simple_shuffle",
        }
    }
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.name() == name)
    }
}

/// Limits of one deployment. `None` means not configured.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct Replica {
    /// 1 to 1000. Leave it out only for `simple_shuffle`, which then falls
    /// back to RPM, TPM and equal shares, in that order. Others need a value.
    pub weight: Option<u32>,
    pub max_parallel_requests: Option<u64>,
    pub rpm: Option<u64>,
    pub tpm: Option<u64>,
    pub max_input_tokens: Option<u64>,
    /// Lower goes first. Replicas without one go last.
    pub order: Option<i64>,
    pub routing_tag: Option<String>,
}

/// One pooled alias. `replicas[i]` belongs to the alias's target `i`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PoolConfig {
    pub strategy: Strategy,
    pub cooldown_seconds: u32,
    pub allowed_fails: Option<u32>,
    pub retry_on_429: bool,
    pub replicas: Vec<Replica>,
}

pub fn validate_routing_tag(tag: &str) -> Result<(), ConfigError> {
    let bytes = tag.as_bytes();
    if (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(b))
    {
        return Ok(());
    }
    Err(ConfigError(
        "Expected a routing_tag of 1 to 64 ASCII identifier characters".into(),
    ))
}

/// No replica can take this request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PoolRefusal {
    /// Every deployment that fits is cooling down.
    Cooling { retry_after: u64 },
    /// Every deployment outside cooldown is at its concurrency limit.
    Busy,
    /// Every free deployment outside cooldown has spent its minute allowance.
    RateLimited { retry_after: u64 },
    /// No replica could fit this estimate even with an empty window.
    RequestTooLarge { input_limited: bool },
    /// The estimated input alone exceeds every replica's max_input_tokens.
    InputTooLarge,
    /// The caller left out an estimate this pool needs. A bug, not a client error.
    MissingEstimate,
}
impl PoolRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::Cooling { .. } => "deployments_cooling",
            Self::Busy => "deployments_busy",
            Self::RateLimited { .. } => "deployments_rate_limited",
            Self::RequestTooLarge { .. } => "deployment_request_too_large",
            Self::InputTooLarge => "deployment_input_too_large",
            Self::MissingEstimate => "deployment_estimate_missing",
        }
    }
    pub fn status(self) -> u16 {
        match self {
            Self::Cooling { .. } => 503,
            Self::Busy | Self::RateLimited { .. } => 429,
            Self::RequestTooLarge { .. } | Self::InputTooLarge => 400,
            Self::MissingEstimate => 500,
        }
    }
    pub fn message(self) -> &'static str {
        match self {
            Self::Cooling { .. } => "All deployments are cooling down",
            Self::Busy => "Model is busy",
            Self::RateLimited { .. } => "Model request rate limit reached",
            Self::RequestTooLarge {
                input_limited: false,
            } => "Estimated tokens exceed every deployment's TPM limit",
            Self::RequestTooLarge {
                input_limited: true,
            } => "Estimated tokens exceed the TPM limit of every deployment that fits the input",
            Self::InputTooLarge => {
                "Estimated input tokens exceed every deployment's max_input_tokens"
            }
            Self::MissingEstimate => "Expected a token estimate for this deployment pool",
        }
    }
    pub fn retry_after(self) -> Option<u64> {
        match self {
            Self::Cooling { retry_after } | Self::RateLimited { retry_after } => Some(retry_after),
            _ => None,
        }
    }
}

/// Used only to spread load, never for secrets.
pub trait RandomSource: Send + Sync {
    /// 64 uniform bits.
    fn next_u64(&self) -> u64;
}

/// SplitMix64, seeded by the operating system through the standard library.
pub struct SystemRandom(AtomicU64);
impl Default for SystemRandom {
    fn default() -> Self {
        Self(AtomicU64::new(RandomState::new().build_hasher().finish()))
    }
}
impl RandomSource for SystemRandom {
    fn next_u64(&self) -> u64 {
        const STEP: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut z = self.0.fetch_add(STEP, Ordering::Relaxed).wrapping_add(STEP);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

/// Uniform in `0..bound`, by CPython's rejection method. `bound` is positive.
fn below(random: &dyn RandomSource, bound: u128) -> u128 {
    let bits = 128 - bound.leading_zeros();
    loop {
        let draw = if bits <= 64 {
            u128::from(random.next_u64() >> (64 - bits.max(1)))
        } else {
            let low = u128::from(random.next_u64());
            low | u128::from(random.next_u64() >> (128 - bits)) << 64
        };
        if draw < bound {
            return draw;
        }
    }
}

/// The conversion CPython's `time.monotonic` uses.
fn seconds(time: Duration) -> f64 {
    if time.subsec_nanos() == 0 {
        time.as_secs() as f64
    } else {
        time.as_nanos() as f64 / 1e9
    }
}

struct TokenWindow {
    limit: u64,
    used: u64,
    charges: VecDeque<(f64, u64)>,
}
impl TokenWindow {
    fn fits(&mut self, now: f64, tokens: u64) -> bool {
        while let Some(&(deadline, amount)) = self.charges.front() {
            if deadline > now {
                break;
            }
            self.used = self.used.saturating_sub(amount);
            self.charges.pop_front();
        }
        self.used
            .checked_add(tokens)
            .is_some_and(|total| total <= self.limit)
    }

    fn charge(&mut self, now: f64, tokens: u64) {
        self.charges.push_back((now + WINDOW_SECONDS, tokens));
        self.used = self.used.saturating_add(tokens);
    }

    /// One expiry may free too few tokens. The caller checked `tokens <= limit`.
    fn ready_at(&self, now: f64, tokens: u64) -> f64 {
        let mut excess = i128::from(self.used) + i128::from(tokens) - i128::from(self.limit);
        let mut ready = now;
        for &(deadline, amount) in &self.charges {
            if excess <= 0 {
                break;
            }
            excess -= i128::from(amount);
            ready = deadline;
        }
        ready
    }
}

struct RequestWindow {
    limit: u64,
    expires: VecDeque<f64>,
}

/// One replica's counters. Its fixed settings are in `Shared::replicas`.
struct Slot {
    until: f64,
    busy: u64,
    credit: i64,
    last_pick: u64,
    latency: Option<f64>,
    rpm: Option<RequestWindow>,
    tpm: Option<TokenWindow>,
    failures: VecDeque<f64>,
}

struct Slots {
    sequence: u64,
    slots: Vec<Slot>,
}

struct Shared {
    strategy: Strategy,
    cooldown: u32,
    allowed_fails: Option<usize>,
    replicas: Vec<Replica>,
    /// Never empty. One group in configuration order unless `order` is used.
    groups: Vec<Vec<usize>>,
    ordered: bool,
    rpm_limited: bool,
    tpm_limited: bool,
    input_limited: bool,
    clock: Arc<dyn Clock>,
    random: Arc<dyn RandomSource>,
    state: Mutex<Slots>,
}

/// Selects once per acquisition. No lock is held during the caller's send.
/// Clones share all state.
#[derive(Clone)]
pub struct Pool(Arc<Shared>);

impl Pool {
    /// A pool over all of the configuration's replicas, tags ignored.
    /// `allow_singleton` is for one tag of a larger alias.
    pub fn new(
        config: &PoolConfig,
        allow_singleton: bool,
        clock: Arc<dyn Clock>,
        random: Arc<dyn RandomSource>,
    ) -> Result<Self, ConfigError> {
        validate(config, allow_singleton)?;
        let replicas = config.replicas.clone();
        let ordered = replicas.iter().any(|r| r.order.is_some());
        let mut groups: BTreeMap<(bool, i64), Vec<usize>> = BTreeMap::new();
        for (i, replica) in replicas.iter().enumerate() {
            groups
                .entry((replica.order.is_none(), replica.order.unwrap_or(0)))
                .or_default()
                .push(i);
        }
        let slots = replicas
            .iter()
            .map(|r| Slot {
                until: f64::NEG_INFINITY,
                busy: 0,
                credit: 0,
                last_pick: 0,
                latency: None,
                rpm: r.rpm.map(|limit| RequestWindow {
                    limit,
                    expires: VecDeque::new(),
                }),
                tpm: r.tpm.map(|limit| TokenWindow {
                    limit,
                    used: 0,
                    charges: VecDeque::new(),
                }),
                failures: VecDeque::new(),
            })
            .collect();
        Ok(Self(Arc::new(Shared {
            strategy: config.strategy,
            cooldown: config.cooldown_seconds,
            allowed_fails: config.allowed_fails.map(|n| n as usize),
            groups: groups.into_values().collect(),
            ordered,
            rpm_limited: replicas.iter().any(|r| r.rpm.is_some()),
            tpm_limited: replicas.iter().any(|r| r.tpm.is_some()),
            input_limited: replicas.iter().any(|r| r.max_input_tokens.is_some()),
            replicas,
            clock,
            random,
            state: Mutex::new(Slots { sequence: 0, slots }),
        })))
    }

    pub fn rpm_limited(&self) -> bool {
        self.0.rpm_limited
    }
    /// If true, `acquire` needs `tokens`.
    pub fn tpm_limited(&self) -> bool {
        self.0.tpm_limited
    }
    /// If true, `acquire` needs `input`.
    pub fn input_limited(&self) -> bool {
        self.0.input_limited
    }
    pub fn has_order(&self) -> bool {
        self.0.ordered
    }
    /// Each request may connect once only, so that selection stays accurate.
    pub fn single_attempt(&self) -> bool {
        let shared = &*self.0;
        shared.allowed_fails.is_some()
            || matches!(
                shared.strategy,
                Strategy::LatencyBased | Strategy::SimpleShuffle
            )
            || shared.rpm_limited
            || shared.tpm_limited
            || shared.ordered
    }

    /// Report passive cooldown without running selection or updating state.
    pub fn all_cooling(&self) -> bool {
        if self.0.cooldown == 0 {
            return false;
        }
        let state = self.0.lock();
        let now = self.0.now();
        state.slots.iter().all(|slot| slot.until > now)
    }

    /// Select and charge one replica. `exclude` hides the one a retry just left.
    pub fn acquire(
        &self,
        tokens: Option<u64>,
        input: Option<u64>,
        exclude: Option<usize>,
    ) -> Result<Lease, PoolRefusal> {
        let shared = &*self.0;
        let tokens = match tokens {
            None if !shared.tpm_limited => 0,
            None | Some(0) => return Err(PoolRefusal::MissingEstimate),
            Some(tokens) => tokens,
        };
        if shared.input_limited && input.is_none() {
            return Err(PoolRefusal::MissingEstimate);
        }
        let mut state = shared.lock();
        let timed = shared.cooldown > 0 || shared.rpm_limited || shared.tpm_limited;
        let now = if timed { shared.now() } else { 0.0 };
        let mut picked = None;
        for group in &shared.groups {
            // Hide unusable replicas, so no strategy can pick or credit them.
            let mut usable = [0; MAX_REPLICAS];
            let mut count = 0;
            for &i in group {
                if Some(i) != exclude && shared.fits_input(i, input) {
                    usable[count] = i;
                    count += 1;
                }
            }
            // A strategy advances its counters only for an eligible pick.
            picked = shared.select(&mut state, now, tokens, &usable[..count]);
            if picked.is_some() {
                break;
            }
        }
        let Some(index) = picked else {
            return Err(shared.refusal(&state, now, tokens, input));
        };
        // Charge selection once, even if the caller never sends or cancels.
        let slot = &mut state.slots[index];
        if let Some(rpm) = &mut slot.rpm {
            rpm.expires.push_back(now + WINDOW_SECONDS);
        }
        if let Some(tpm) = &mut slot.tpm {
            tpm.charge(now, tokens);
        }
        slot.busy += 1;
        drop(state);
        Ok(Lease {
            shared: self.0.clone(),
            index,
            observed: false,
        })
    }
}

fn validate(config: &PoolConfig, allow_singleton: bool) -> Result<(), ConfigError> {
    let refuse = |message: String| Err(ConfigError(message));
    let replicas = &config.replicas;
    let minimum = if allow_singleton { 1 } else { 2 };
    if !(minimum..=MAX_REPLICAS).contains(&replicas.len()) {
        return refuse(format!("Expected {minimum} to {MAX_REPLICAS} deployments"));
    }
    if replicas.iter().any(|r| match r.weight {
        None => config.strategy != Strategy::SimpleShuffle,
        Some(weight) => !(1..=1000).contains(&weight),
    }) {
        return refuse("Deployment weights must be integers from 1 to 1000".into());
    }
    if config.cooldown_seconds > MAX_COOLDOWN {
        return refuse("cooldown_seconds must be an integer from 0 to 3600".into());
    }
    if let Some(fails) = config.allowed_fails {
        if fails > MAX_ALLOWED_FAILS {
            return refuse(format!(
                "allowed_fails must be an integer from 0 to {MAX_ALLOWED_FAILS}"
            ));
        }
        if config.cooldown_seconds == 0 {
            return refuse("allowed_fails requires positive cooldown_seconds".into());
        }
    }
    type Field = fn(&Replica) -> Option<u64>;
    let fields: [(&str, Field); 4] = [
        ("max_parallel_requests", |r| r.max_parallel_requests),
        ("rpm", |r| r.rpm),
        ("tpm", |r| r.tpm),
        ("max_input_tokens", |r| r.max_input_tokens),
    ];
    for (name, field) in fields {
        if replicas.iter().any(|r| field(r) == Some(0)) {
            return refuse(format!(
                "Expected one positive {name} integer or None per deployment"
            ));
        }
    }
    if config.strategy == Strategy::UsageBased {
        // RPM defines the utilization denominator. TPM only affects eligibility.
        if replicas.iter().any(|r| r.rpm.is_none()) {
            return refuse("usage_based requires a positive rpm on every deployment".into());
        }
        if replicas.iter().any(|r| r.weight != Some(1)) {
            return refuse("For usage_based, omit weight or set it to 1".into());
        }
    }
    Ok(())
}

impl Shared {
    /// Nothing panics while holding the lock. If something did, counters stay usable.
    fn lock(&self) -> MutexGuard<'_, Slots> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn now(&self) -> f64 {
        seconds(self.clock.mono())
    }

    fn weight(&self, i: usize) -> u64 {
        u64::from(self.replicas[i].weight.unwrap_or(1))
    }

    fn fits_input(&self, i: usize, input: Option<u64>) -> bool {
        self.replicas[i]
            .max_input_tokens
            .is_none_or(|limit| input.is_some_and(|input| input <= limit))
    }

    fn free(&self, slot: &Slot, i: usize, now: f64) -> bool {
        slot.until <= now
            && self.replicas[i]
                .max_parallel_requests
                .is_none_or(|limit| slot.busy < limit)
    }

    /// Also drops expired charges of a free replica.
    fn eligible(&self, slot: &mut Slot, i: usize, now: f64, tokens: u64) -> bool {
        if !self.free(slot, i, now) {
            return false;
        }
        let fits = slot.tpm.as_mut().is_none_or(|tpm| tpm.fits(now, tokens));
        let Some(rpm) = &mut slot.rpm else {
            return fits;
        };
        while rpm.expires.front().is_some_and(|&deadline| deadline <= now) {
            rpm.expires.pop_front();
        }
        fits && (rpm.expires.len() as u64) < rpm.limit
    }

    fn select(&self, state: &mut Slots, now: f64, tokens: u64, group: &[usize]) -> Option<usize> {
        let best = match self.strategy {
            Strategy::RoundRobin => return self.round_robin(state, now, tokens, group),
            Strategy::SimpleShuffle => return self.simple_shuffle(state, now, tokens, group),
            Strategy::LeastBusy => self.least(state, now, tokens, group, |slot, i| {
                (slot.busy, self.weight(i))
            }),
            // Selections in (now - 60, now] / RPM, before charging this pick.
            Strategy::UsageBased => self.least(state, now, tokens, group, |slot, _| {
                slot.rpm
                    .as_ref()
                    .map_or((0, 1), |rpm| (rpm.expires.len() as u64, rpm.limit))
            }),
            Strategy::LatencyBased => self.latency_based(state, now, tokens, group),
        }?;
        state.sequence += 1;
        state.slots[best].last_pick = state.sequence;
        Some(best)
    }

    /// Smooth weighted round robin. Only eligible replicas accrue credit.
    fn round_robin(
        &self,
        state: &mut Slots,
        now: f64,
        tokens: u64,
        group: &[usize],
    ) -> Option<usize> {
        let mut best: Option<(usize, i64)> = None;
        let mut total = 0;
        for &i in group {
            let slot = &mut state.slots[i];
            if !self.eligible(slot, i, now, tokens) {
                continue;
            }
            let weight = i64::from(self.replicas[i].weight.unwrap_or(1));
            total += weight;
            slot.credit += weight;
            if best.is_none_or(|(_, credit)| slot.credit > credit) {
                best = Some((i, slot.credit));
            }
        }
        let (best, _) = best?;
        state.slots[best].credit -= total;
        Some(best)
    }

    /// The smallest exact fraction. Ties go to the least recently picked, then
    /// the first configured.
    fn least(
        &self,
        state: &mut Slots,
        now: f64,
        tokens: u64,
        group: &[usize],
        share: impl Fn(&Slot, usize) -> (u64, u64),
    ) -> Option<usize> {
        let mut best: Option<(usize, (u64, u64), u64)> = None;
        for &i in group {
            let slot = &mut state.slots[i];
            if !self.eligible(slot, i, now, tokens) {
                continue;
            }
            let (top, bottom) = share(slot, i);
            let better = best.is_none_or(|(_, (best_top, best_bottom), last_pick)| {
                let ours = u128::from(top) * u128::from(best_bottom);
                let theirs = u128::from(best_top) * u128::from(bottom);
                ours < theirs || (ours == theirs && slot.last_pick < last_pick)
            });
            if better {
                best = Some((i, (top, bottom), slot.last_pick));
            }
        }
        best.map(|(i, ..)| i)
    }

    /// Try each idle cold replica once. Retry unsampled failures on the same
    /// bounded schedule as slow replicas when a measured one is usable.
    fn latency_based(
        &self,
        state: &mut Slots,
        now: f64,
        tokens: u64,
        group: &[usize],
    ) -> Option<usize> {
        let interval = PROBE_INTERVAL_PER_REPLICA * group.len() as u64;
        let sequence = state.sequence;
        let mut best: Option<(usize, (u8, f64, u64))> = None;
        for &i in group {
            let slot = &mut state.slots[i];
            if !self.eligible(slot, i, now, tokens) {
                continue;
            }
            let (busy, weight, last) = (slot.busy as f64, self.weight(i) as f64, slot.last_pick);
            let rank = match slot.latency {
                // Only duplicate a pending probe if there is no alternative.
                None if slot.busy > 0 => (3, busy / weight, last),
                _ if last == 0 || sequence - last >= interval => (0, 0.0, last),
                None => (2, 0.0, last),
                // The floor keeps load and weight relevant on coarse clocks.
                Some(latency) => (1, latency.max(1e-6) * (busy + 1.0) / weight, last),
            };
            if best.is_none_or(|(_, best_rank)| rank < best_rank) {
                best = Some((i, rank));
            }
        }
        best.map(|(i, _)| i)
    }

    /// Weighted by the first of weight, RPM and TPM that any eligible replica has.
    fn simple_shuffle(
        &self,
        state: &mut Slots,
        now: f64,
        tokens: u64,
        group: &[usize],
    ) -> Option<usize> {
        let mut eligible = [0; MAX_REPLICAS];
        let mut count = 0;
        for &i in group {
            if self.eligible(&mut state.slots[i], i, now, tokens) {
                eligible[count] = i;
                count += 1;
            }
        }
        let eligible = &eligible[..count];
        type Share = fn(&Replica) -> u64;
        let shares: [Share; 4] = [
            |r| u64::from(r.weight.unwrap_or(0)),
            |r| r.rpm.unwrap_or(0),
            |r| r.tpm.unwrap_or(0),
            |_| 1,
        ];
        for share in shares {
            let total: u128 = eligible
                .iter()
                .map(|&i| u128::from(share(&self.replicas[i])))
                .sum();
            if total == 0 {
                continue;
            }
            let mut ticket = below(&*self.random, total);
            for &i in eligible {
                let part = u128::from(share(&self.replicas[i]));
                if ticket < part {
                    return Some(i);
                }
                ticket -= part;
            }
        }
        None
    }

    /// Only replicas that could ever fit the request affect the refusal.
    fn refusal(&self, state: &Slots, now: f64, tokens: u64, input: Option<u64>) -> PoolRefusal {
        let (mut earliest, mut retry) = (f64::INFINITY, f64::INFINITY);
        let mut input_fits = false;
        for (i, slot) in state.slots.iter().enumerate() {
            if !self.fits_input(i, input) {
                continue;
            }
            input_fits = true;
            if slot.tpm.as_ref().is_some_and(|tpm| tokens > tpm.limit) {
                continue;
            }
            earliest = earliest.min(slot.until);
            if !self.free(slot, i, now) {
                continue;
            }
            let mut ready = slot
                .tpm
                .as_ref()
                .map_or(now, |tpm| tpm.ready_at(now, tokens));
            if let Some(rpm) = &slot.rpm
                && rpm.expires.len() as u64 >= rpm.limit
                && let Some(&deadline) = rpm.expires.front()
            {
                ready = ready.max(deadline);
            }
            retry = retry.min(ready);
        }
        // Casts saturate, so a window that already expired gives zero.
        let after = |deadline: f64| (deadline - now).ceil() as u64;
        if !input_fits {
            PoolRefusal::InputTooLarge
        } else if earliest == f64::INFINITY {
            PoolRefusal::RequestTooLarge {
                input_limited: self.input_limited,
            }
        } else if earliest > now {
            PoolRefusal::Cooling {
                retry_after: after(earliest),
            }
        } else if retry < f64::INFINITY {
            PoolRefusal::RateLimited {
                retry_after: after(retry),
            }
        } else {
            PoolRefusal::Busy
        }
    }
}

/// One place at one replica. Dropping it frees the place, including on
/// cancellation or stream close. Minute charges stay.
#[must_use]
pub struct Lease {
    shared: Arc<Shared>,
    index: usize,
    observed: bool,
}

impl Lease {
    /// Position in this pool's configuration.
    pub fn index(&self) -> usize {
        self.index
    }

    /// True if the caller should time the first data and call `observe`.
    pub fn wants_latency(&self) -> bool {
        self.shared.strategy == Strategy::LatencyBased
    }

    /// The pool's clock, for `observe`.
    pub fn now(&self) -> Duration {
        self.shared.clock.mono()
    }

    /// Seconds until the provider's first data. Only the first valid sample counts.
    pub fn observe(&mut self, seconds: f64) {
        if !self.wants_latency() || self.observed || !seconds.is_finite() || seconds < 0.0 {
            return;
        }
        self.observed = true;
        let mut state = self.shared.lock();
        let latency = &mut state.slots[self.index].latency;
        *latency = Some(match *latency {
            None => seconds,
            Some(previous) => previous + LATENCY_ALPHA * (seconds - previous),
        });
    }

    /// Free the place and count a failure of this replica. A provider's
    /// Retry-After cools it at once, for at most an hour.
    pub fn failed(self, retry_after: Option<u64>) {
        let shared = &*self.shared;
        if shared.cooldown > 0 {
            let mut state = shared.lock();
            let now = shared.now();
            let slot = &mut state.slots[self.index];
            if shared.counts_out(slot, now) || retry_after.is_some() {
                let delay = u64::from(shared.cooldown)
                    .max(retry_after.unwrap_or(0))
                    .min(u64::from(MAX_COOLDOWN));
                // A slower completion cannot shorten another request's penalty.
                slot.until = slot.until.max(now + delay as f64);
            }
        }
        // Drop releases the place.
    }
}

impl Shared {
    /// Record a failure. True if it exceeds the allowance of the last minute.
    /// The newest N failures suffice to decide that.
    fn counts_out(&self, slot: &mut Slot, now: f64) -> bool {
        let Some(allowed) = self.allowed_fails else {
            return true;
        };
        let failures = &mut slot.failures;
        while failures.front().is_some_and(|&expires| expires <= now) {
            failures.pop_front();
        }
        let exceeded = failures.len() >= allowed;
        if exceeded {
            failures.pop_front();
        }
        if allowed > 0 {
            failures.push_back(now + WINDOW_SECONDS);
        }
        exceeded
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        let slot = &mut state.slots[self.index];
        slot.busy = slot.busy.saturating_sub(1);
    }
}
