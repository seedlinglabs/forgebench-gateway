//! Tells running requests from holds that nobody will free, for the reason of a refusal.
//!
//! The ledger only knows how much is held. So each gateway remembers which holds it runs, and
//! shares that beside the ledger, in `NAMESPACE:waits:YYYY-MM`, never in it:
//! - It gives up a hold with an unknown cost: the amount is noted there at once.
//! - Scopes that lately refused a request are compared every few seconds with what all gateways
//!   say they run. What none of them accounts for during a whole window of five minutes has lost
//!   its gateway. That finds the holds of a crashed gateway within five to ten minutes, and
//!   Python's too, since Python doesn't say what it runs.
//!
//! A mistake is never about money, only about the advice to wait. Requests that fit cause no
//! command here, and a gateway that neither runs nor refused anything is silent.
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use tokio::time::{Instant, sleep};

use crate::Clock;
use crate::client::Transport;
use crate::date::UtcDay;
use crate::ledger::{Day, Script, month_key};
use crate::resp::Reply;

static WATCH: LazyLock<Script> = LazyLock::new(|| Script::new(include_str!("scripts/watch.lua")));

/// How long a hold may stay without a gateway before it counts as spent, twice this at most.
pub(crate) const WINDOW: Duration = Duration::from_secs(300);
/// Looks per window, and how many of them a gateway may miss before its word is void.
const LOOKS: u32 = 60;
const MISSED: u32 = 4;
/// Scopes for each script.
const SOME: usize = 64;

struct Entry {
    estimate: u64,
    day: Arc<Day>,
    /// The ledger has confirmed the hold.
    sure: bool,
}

#[derive(Default)]
struct State {
    own: HashMap<String, Entry>,
    refused: Option<Instant>,
    started: bool,
    closed: bool,
}

pub(crate) struct Running {
    transport: Arc<dyn Transport>,
    namespace: String,
    clock: Clock,
    window: Duration,
    /// This gateway among the others.
    name: String,
    state: Mutex<State>,
}

impl Running {
    pub fn new(
        transport: Arc<dyn Transport>,
        namespace: &str,
        clock: Clock,
        window: Duration,
    ) -> Arc<Self> {
        let name = format!("{:016x}", rand::random::<u64>());
        Arc::new(Self {
            transport,
            namespace: namespace.into(),
            clock,
            window,
            name,
            state: Mutex::default(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Before the ledger is asked, so that it never holds more for us than we know of.
    pub fn asks(self: &Arc<Self>, attempt: &str, estimate: u64, day: &Arc<Day>) {
        let mut state = self.lock();
        state.own.entry(attempt.to_owned()).or_insert_with(|| Entry {
            estimate,
            day: day.clone(),
            sure: false,
        });
        if !state.started && !state.closed && tokio::runtime::Handle::try_current().is_ok() {
            state.started = true;
            tokio::spawn(watch(Arc::downgrade(self), self.window / LOOKS));
        }
    }

    pub fn began(&self, attempt: &str) {
        if let Some(entry) = self.lock().own.get_mut(attempt) {
            entry.sure = true;
        }
    }

    pub fn refused(&self) {
        self.lock().refused = Some(Instant::now());
    }

    pub fn ended(&self, attempt: &str) {
        self.lock().own.remove(attempt);
    }

    pub fn close(&self) {
        self.lock().closed = true;
    }

    /// Nobody will settle this hold. Best effort: a note that gets lost is made up for later.
    pub async fn gave_up(&self, attempt: &str) {
        let Some(entry) = self.lock().own.remove(attempt).filter(|entry| entry.sure) else {
            return;
        };
        self.note(&entry.day.month, &entry.day.fields, entry.estimate).await;
    }

    async fn run(&self, month: &str, args: &[&[u8]]) -> Option<Reply> {
        let key = month_key(&self.namespace, month);
        let side = format!("{}:waits:{month}", self.namespace);
        let recent = format!("{side}:recent");
        let millis = |time: Duration| time.as_millis().to_string();
        let (window, lease) = (millis(self.window), millis(self.window / LOOKS * MISSED));
        let mut all = vec![window.as_bytes(), lease.as_bytes()];
        all.extend(args);
        let keys = [key.as_bytes(), side.as_bytes(), recent.as_bytes()];
        WATCH.eval(&*self.transport, &keys, &all).await.ok()
    }

    /// Say what runs in these scopes, and compare it with the ledger.
    async fn note(&self, month: &str, fields: &[String], given: u64) {
        let mut sums: Vec<u64> = vec![0; fields.len()];
        {
            let places: HashMap<&str, usize> =
                fields.iter().enumerate().map(|(i, f)| (f.as_str(), i)).collect();
            for entry in self.lock().own.values() {
                for place in entry.day.fields.iter().filter_map(|field| places.get(field.as_str()))
                {
                    sums[*place] = sums[*place].saturating_add(entry.estimate);
                }
            }
        }
        let given = given.to_string();
        let sums: Vec<String> = sums.iter().map(u64::to_string).collect();
        let mut args: Vec<&[u8]> = vec![b"watch", self.name.as_bytes(), given.as_bytes()];
        args.extend(
            fields.iter().zip(&sums).flat_map(|(field, sum)| [field.as_bytes(), sum.as_bytes()]),
        );
        let _ = self.run(month, &args).await;
    }

    async fn look(&self) {
        let month = UtcDay::at((self.clock)()).month();
        let Some(Reply::List(fields)) = self.run(&month, &[b"recent"]).await else { return };
        let fields: Vec<String> = fields
            .into_iter()
            .filter_map(|field| {
                if let Reply::Text(text) = field { String::from_utf8(text).ok() } else { None }
            })
            .collect();
        for some in fields.chunks(SOME) {
            self.note(&month, some, 0).await;
        }
    }

    fn awake(&self) -> bool {
        let state = self.lock();
        !state.own.is_empty() || state.refused.is_some_and(|at| at.elapsed() < 2 * self.window)
    }
}

async fn watch(running: Weak<Running>, pause: Duration) {
    loop {
        sleep(pause).await;
        let Some(running) = running.upgrade() else { return };
        if running.lock().closed {
            return;
        }
        if running.awake() {
            running.look().await;
        }
    }
}
