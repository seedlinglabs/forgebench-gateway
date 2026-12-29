//! Allowances against the real Lua scripts, in virtual time, with faults. Follows
//! `test_valkey_allowance.py`.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use super::*;
use crate::client::{Lost, Transport};
use crate::ledger::{
    BUDGET_SCRIPT, CHECKS, DAY, Limits, SPLIT_SCRIPT, provision_month, seal_month,
};
use crate::resp::Reply;
use gw_types::BoxFuture;

const ROUND_TRIPS: f64 = 0.02; // Ample for two of the model's round trips, about 1 ms each.
const NOON: f64 = 1_778_760_000.0; // 2026-05-14 12:00 UTC
const NAMES: [&str; 2] = ["a", "b"];

type Table = BTreeMap<Vec<u8>, Vec<u8>>;

/// One in-memory primary that runs the real scripts.
struct Ledger {
    lua: mlua::Lua,
    scripts: Vec<mlua::Function>,
    data: Arc<Mutex<BTreeMap<Vec<u8>, Table>>>,
    now: Arc<Mutex<f64>>,
}

fn guard<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Ledger {
    fn new() -> Self {
        let lua = mlua::Lua::new();
        let data = Arc::new(Mutex::new(BTreeMap::<Vec<u8>, Table>::new()));
        let now = Arc::new(Mutex::new(NOON));
        let (tables, clock) = (data.clone(), now.clone());
        let call = lua
            .create_function(move |lua, args: mlua::Variadic<mlua::prelude::LuaString>| {
                let args: Vec<Vec<u8>> = args.iter().map(|arg| arg.as_bytes().to_vec()).collect();
                let mut data = guard(&tables);
                let key = args.get(1).cloned().unwrap_or_default();
                let field = |name: &Vec<u8>| match data.get(&key).and_then(|table| table.get(name))
                {
                    Some(value) => lua.create_string(value).map(mlua::Value::String),
                    None => Ok(mlua::Value::Boolean(false)),
                };
                Ok(match &args[0][..] {
                    b"TIME" => mlua::Value::Table(lua.create_sequence_from([
                        lua.create_string((*guard(&clock) as i64).to_string())?,
                        lua.create_string("0")?,
                    ])?),
                    b"EXISTS" => mlua::Value::Number(f64::from(u8::from(data.contains_key(&key)))),
                    b"PTTL" => {
                        mlua::Value::Number(if data.contains_key(&key) { -1.0 } else { -2.0 })
                    }
                    b"HLEN" => mlua::Value::Number(data.get(&key).map_or(0, BTreeMap::len) as f64),
                    b"HGET" => field(&args[2])?,
                    b"HMGET" => mlua::Value::Table(lua.create_sequence_from(
                        args[2..].iter().map(field).collect::<mlua::Result<Vec<_>>>()?,
                    )?),
                    b"HSET" => {
                        assert!(args.len().is_multiple_of(2));
                        let table = data.entry(key).or_default();
                        table.extend(
                            args[2..].chunks(2).map(|pair| (pair[0].clone(), pair[1].clone())),
                        );
                        mlua::Value::Nil
                    }
                    other => panic!("{}", String::from_utf8_lossy(other)),
                })
            })
            .unwrap();
        let redis = lua.create_table().unwrap();
        redis.set("call", call).unwrap();
        lua.globals().set("redis", redis).unwrap();
        let compiled = [BUDGET_SCRIPT.replacen(CHECKS, DAY, 1), SPLIT_SCRIPT.into()].map(|text| {
            lua.load(format!("return function(KEYS, ARGV) {text} end")).eval().unwrap()
        });
        Self { lua, scripts: compiled.into(), data, now }
    }

    fn run(&self, now: f64, split: bool, key: &[u8], args: &[Vec<u8>]) -> Reply {
        *guard(&self.now) = now;
        let text = |value: &[u8]| self.lua.create_string(value).unwrap();
        let keys = self.lua.create_sequence_from([text(key)]).unwrap();
        let args = self.lua.create_sequence_from(args.iter().map(|arg| text(arg))).unwrap();
        match self.scripts[usize::from(split)].call::<mlua::Value>((keys, args)).unwrap() {
            mlua::Value::String(reply) => Reply::Text(reply.as_bytes().to_vec()),
            mlua::Value::Table(reply) => Reply::List(
                reply.sequence_values::<f64>().map(|n| Reply::Int(n.unwrap() as i64)).collect(),
            ),
            other => panic!("{other:?}"),
        }
    }

    /// Every attempt with its estimate and its final amount.
    fn attempts(&self) -> HashMap<String, (u64, Option<u64>)> {
        let data = guard(&self.data);
        let fields = data
            .values()
            .flatten()
            .filter_map(|(field, value)| Some((field.strip_prefix(b"a:")?, value)));
        fields
            .map(|(field, value)| {
                let value = String::from_utf8(value.clone()).unwrap();
                let mut parts = value.splitn(3, ':');
                let (actual, estimate) = (parts.next().unwrap(), parts.next().unwrap());
                (
                    String::from_utf8(field.to_vec()).unwrap(),
                    (estimate.parse().unwrap(), actual.parse().ok()),
                )
            })
            .collect()
    }

    /// Limit, committed and held of one period and scope.
    fn balance(&self, scope: &str) -> Option<[i128; 3]> {
        let data = guard(&self.data);
        let field = format!("s:{scope}").into_bytes();
        let value = data.values().find_map(|table| table.get(&field))?;
        let value: Vec<i128> =
            std::str::from_utf8(value).unwrap().split(':').map(|n| n.parse().unwrap()).collect();
        Some([value[0], value[1], value[2]])
    }
}

struct Request {
    name: usize,
    estimate: u64,
    actual: Option<u64>,
}

struct Report {
    name: usize,
    extra: i128,
    worker: usize,
    pool: Option<String>,
    due: f64,
    dying: bool,
}

#[derive(Default)]
struct Truth {
    spend: HashMap<String, i128>,
    requests: HashMap<String, Request>,
    /// Allowance to the requests it admitted.
    pools: HashMap<String, Vec<String>>,
    overruns: HashMap<String, Report>,
    /// For each worker, an attempt and the time by which a lost report was repeated.
    trouble: HashMap<usize, HashMap<String, f64>>,
    owned: HashMap<usize, HashSet<String>>,
    problems: Vec<String>,
    checks: usize,
    covered: usize,
}

/// The shared ledger, and what really happened to every admitted request.
struct World {
    ledger: Ledger,
    zero: Instant,
    start: f64,
    limits: [[u64; 3]; 2],
    strict: bool,
    truth: Mutex<Truth>,
}

fn scopes(name: usize, attempt: &str) -> Vec<String> {
    let (day, month) = (format!("{}-{}", &attempt[..7], &attempt[8..10]), &attempt[..7]);
    let scope = [format!("client:{}", NAMES[name]), "team:t".to_string()];
    [day.as_str(), month]
        .iter()
        .flat_map(|period| scope.iter().map(move |scope| format!("{period}:{scope}")))
        .collect()
}

impl World {
    fn new(start: f64, limits: [[u64; 3]; 2], strict: bool) -> Arc<Self> {
        let truth = Mutex::default();
        Arc::new(Self { ledger: Ledger::new(), zero: Instant::now(), start, limits, strict, truth })
    }

    fn elapsed(&self) -> f64 {
        self.zero.elapsed().as_secs_f64()
    }

    fn now(&self) -> f64 {
        self.start + self.elapsed()
    }

    fn execute(&self, worker: usize, op: &str, key: &[u8], args: &[Vec<u8>]) -> Reply {
        let reply = self.ledger.run(self.now(), op == "split", key, args);
        if op == "reserve" && reply == Reply::Text(b"fresh".to_vec()) {
            let attempt = String::from_utf8(args[4][2..].to_vec()).unwrap();
            guard(&self.truth).owned.entry(worker).or_default().insert(attempt);
        }
        self.check();
        reply
    }

    fn late(truth: &Truth, attempt: &str, report: &Report, now: f64) -> bool {
        if now < report.due || report.dying {
            return true;
        }
        let trouble = truth.trouble.get(&report.worker);
        let known = |attempt: &str| trouble.and_then(|trouble| trouble.get(attempt)).copied();
        match &report.pool {
            // An individual settlement is reported once, even if that is lost or cancelled.
            None => known(attempt).is_some(),
            Some(pool) => now < known(attempt).unwrap_or(0.0).max(known(pool).unwrap_or(0.0)),
        }
    }

    /// At every step the ledger covers all known spend and every unresolved estimate. The one
    /// exception is an overrun whose report is still on its way to the primary.
    fn check(&self) {
        let mut truth = guard(&self.truth);
        truth.checks += 1;
        let now = self.elapsed();
        let mut gaps = HashMap::<String, i128>::new();
        let mut overruns = std::mem::take(&mut truth.overruns);
        overruns.retain(|attempt, report| {
            let late = Self::late(&truth, attempt, report, now);
            if late {
                for scope in scopes(report.name, attempt) {
                    *gaps.entry(scope).or_default() += report.extra;
                }
            }
            late
        });
        truth.overruns = overruns;
        let mut problems = vec![];
        for (scope, spend) in &truth.spend {
            let [limit, committed, held] = self.ledger.balance(scope).unwrap();
            if held > limit || (self.strict && committed + held > limit) {
                problems.push(format!("{scope} exceeds {limit}: {committed} and {held}"));
            }
            if *spend > committed + held + gaps.get(scope).unwrap_or(&0) {
                problems.push(format!(
                    "{scope} hides money: {spend} is more than {committed} and {held}"
                ));
            }
        }
        truth.problems.extend(problems);
    }

    /// Idle money in another hold must not hide a gap, so check each allowance alone.
    async fn cover(self: Arc<Self>, attempt: String) {
        loop {
            sleep(Duration::from_secs_f64(ROUND_TRIPS)).await;
            let mut guarded = guard(&self.truth);
            let truth = &mut *guarded;
            let now = self.elapsed();
            let Some(report) = truth.overruns.get(&attempt) else { break };
            if !Self::late(truth, &attempt, report, now) {
                break;
            }
            if report.dying || report.pool.is_none() {
                return;
            }
        }
        let entries = self.ledger.attempts();
        let mut truth = guard(&self.truth);
        let now = self.elapsed();
        let pool = truth.pools.iter().find(|(_, members)| members.contains(&attempt));
        let mut members = pool.map(|(_, members)| members.clone()).unwrap_or_default();
        if members.is_empty() {
            members.push(attempt.clone());
        }
        let (mut owed, mut known) = (0u64, 0u64);
        for member in &members {
            if *member != attempt
                && truth
                    .overruns
                    .get(member)
                    .is_some_and(|report| Self::late(&truth, member, report, now))
            {
                continue;
            }
            let request = &truth.requests[member];
            owed += request.actual.unwrap_or(request.estimate);
            known +=
                entries.get(member).map_or(0, |(estimate, actual)| actual.unwrap_or(*estimate));
        }
        if let Some((pool, _)) = pool {
            let (estimate, actual) = entries[pool];
            known += actual.unwrap_or(estimate);
        }
        if owed > known {
            truth.problems.push(format!("{attempt} hides money: {owed} is more than {known}"));
        }
        truth.covered += 1;
    }

    fn admitted(&self, name: usize, attempt: &Attempt, pool: Option<&str>) {
        let mut truth = guard(&self.truth);
        let request = Request { name, estimate: attempt.estimate, actual: None };
        assert!(truth.requests.insert(attempt.id.clone(), request).is_none());
        if let Some(pool) = pool {
            truth.pools.entry(pool.into()).or_default().push(attempt.id.clone());
        }
        for scope in scopes(name, &attempt.id) {
            *truth.spend.entry(scope).or_default() += i128::from(attempt.estimate);
        }
        drop(truth);
        self.check();
    }

    fn finished(
        self: &Arc<Self>,
        attempt: &Attempt,
        actual: Option<u64>,
        worker: usize,
        pool: Option<String>,
    ) {
        let mut truth = guard(&self.truth);
        let request = truth.requests.get_mut(&attempt.id).unwrap();
        request.actual = actual;
        let name = request.name;
        let Some(actual) = actual else { return };
        let extra = i128::from(actual) - i128::from(attempt.estimate);
        for scope in scopes(name, &attempt.id) {
            *truth.spend.entry(scope).or_default() += extra;
        }
        if extra > 0 {
            let report = Report {
                name,
                extra,
                worker,
                pool,
                due: self.elapsed() + ROUND_TRIPS,
                dying: false,
            };
            truth.overruns.insert(attempt.id.clone(), report);
            tokio::spawn(self.clone().cover(attempt.id.clone()));
        }
    }

    /// A report on its way when its worker crashed may never arrive.
    fn crashed(&self, worker: usize) {
        let mut truth = guard(&self.truth);
        let now = self.elapsed();
        let mut overruns = std::mem::take(&mut truth.overruns);
        for (attempt, report) in &mut overruns {
            if report.worker == worker {
                report.dying = Self::late(&truth, attempt, report, now);
            }
        }
        truth.overruns = overruns;
    }

    fn assert_sound(&self) {
        self.check();
        let truth = guard(&self.truth);
        assert!(
            truth.problems.is_empty(),
            "{} problems, first {}",
            truth.problems.len(),
            truth.problems[0]
        );
    }
}

type Block = Arc<dyn Fn(String, String) -> BoxFuture<'static, Result<(), Lost>> + Send + Sync>;

/// One worker's connection. Faults can hit before, after or long before a commit.
struct Link {
    world: Arc<World>,
    index: usize,
    rng: Option<Mutex<StdRng>>,
    faults: Mutex<f64>,
    late: bool,
    dead: AtomicBool,
    calls: Mutex<Vec<String>>,
    block: Mutex<Option<Block>>,
}

fn decode(payload: &[u8]) -> Vec<Vec<u8>> {
    // A command is an array of bulk strings, which the reply parser also reads.
    let Ok(Some(Reply::List(parts))) = crate::resp::parse(payload, &mut 0) else { panic!() };
    parts
        .into_iter()
        .map(|part| if let Reply::Text(text) = part { text } else { panic!() })
        .collect()
}

impl Link {
    fn new(
        world: &Arc<World>,
        index: usize,
        rng: Option<StdRng>,
        faults: f64,
        late: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            world: world.clone(),
            index,
            rng: rng.map(Mutex::new),
            faults: Mutex::new(faults),
            late,
            dead: AtomicBool::new(false),
            calls: Mutex::default(),
            block: Mutex::default(),
        })
    }

    fn draw(&self) -> (f64, f64, f64) {
        self.rng.as_ref().map_or((0.0, 1.0, 0.0), |rng| {
            let mut rng = guard(rng);
            (exponential(&mut rng, 2000.0), rng.random(), exponential(&mut rng, 2000.0))
        })
    }

    fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut guard(&self.calls))
    }
}

fn exponential(rng: &mut StdRng, rate: f64) -> f64 {
    -(1.0 - rng.random::<f64>()).ln() / rate
}

async fn pause(seconds: f64) {
    if seconds > 0.0 {
        sleep(Duration::from_secs_f64(seconds)).await;
    }
}

impl Transport for Link {
    fn send<'a>(
        &'a self,
        payload: &'a [u8],
        commands: usize,
    ) -> BoxFuture<'a, Result<Reply, Lost>> {
        Box::pin(async move {
            assert_eq!(commands, 1);
            let parts = decode(payload);
            assert!(parts[0] == b"EVALSHA" && parts[2] == b"1");
            let (key, args) = (&parts[3], &parts[4..]);
            // The budget script always starts with its window here.
            let split = args[0] != b"month";
            let op =
                if split { "split".into() } else { String::from_utf8(args[3].clone()).unwrap() };
            let attempt =
                args.get(if split { 0 } else { 4 }).and_then(|arg| arg.get(2..)).unwrap_or(b"");
            let attempt = String::from_utf8(attempt.to_vec()).unwrap();
            if self.dead.load(SeqCst) {
                std::future::pending::<()>().await;
            }
            let trouble = |until: Option<f64>| {
                let mut truth = guard(&self.world.truth);
                let trouble = truth.trouble.entry(self.index).or_default();
                match until {
                    Some(until) => drop(trouble.insert(attempt.clone(), until)),
                    None => drop(trouble.entry(attempt.clone()).or_insert(0.0)),
                }
            };
            let mut cancelled = OnDrop(Some(|| trouble(None)));
            guard(&self.calls).push(op.clone());
            let block = guard(&self.block).clone();
            let blocked = match block {
                Some(block) => block(op.clone(), attempt.clone()).await,
                None => Ok(()),
            };
            let (before, roll, after) = self.draw();
            let faults = if ["reserve", "settle", "split"].contains(&op.as_str()) {
                *guard(&self.faults)
            } else {
                0.0
            };
            let result = async {
                blocked?;
                pause(before).await;
                if roll < faults {
                    trouble(Some(self.world.elapsed() + 2.0 + 5.0 + 0.05 + ROUND_TRIPS));
                }
                if roll < faults / 2.0 {
                    pause(2.0).await;
                    return Err(Lost);
                }
                if self.late && roll < faults * 0.75 {
                    let (world, index, op, key, args) =
                        (self.world.clone(), self.index, op.clone(), key.clone(), args.to_vec());
                    tokio::spawn(async move {
                        pause(4.0).await;
                        world.execute(index, &op, &key, &args);
                    });
                    pause(2.0).await;
                    return Err(Lost);
                }
                let reply = self.world.execute(self.index, &op, key, args);
                pause(after).await;
                if roll < faults {
                    pause(2.0).await;
                    return Err(Lost);
                }
                Ok(reply)
            }
            .await;
            cancelled.0 = None;
            result
        })
    }
}

fn budget(
    link: &Arc<Link>,
    name: usize,
    limits: [[u64; 3]; 2],
    clock: &Clock,
) -> Arc<CalendarBudget> {
    let caps = |[a, b, t]: [u64; 3]| {
        vec![
            (format!("client:{}", NAMES[name]), if name == 0 { a } else { b }),
            ("team:t".to_string(), t),
        ]
    };
    let limits = Limits { daily: caps(limits[0]), monthly: caps(limits[1]) };
    Arc::new(CalendarBudget::new(link.clone(), "test", limits, clock.clone()).unwrap())
}

struct Worker {
    index: usize,
    world: Arc<World>,
    link: Arc<Link>,
    clock: Clock,
    exact: Vec<Arc<CalendarBudget>>,
    pooled: Option<Vec<AllowanceBudget>>,
    count: AtomicUsize,
    direct: Mutex<HashSet<String>>,
}

impl Worker {
    fn new(world: &Arc<World>, link: Arc<Link>, skew: f64, exact: bool) -> Arc<Self> {
        let own = world.clone();
        let clock: Clock = Arc::new(move || own.now() + skew);
        let stores: Vec<_> = (0..2).map(|name| budget(&link, name, world.limits, &clock)).collect();
        let quiet: Log = Arc::new(|_, _| {});
        let pooled = || {
            stores
                .iter()
                .map(|store| AllowanceBudget::new(store.clone(), clock.clone(), quiet.clone()))
                .collect()
        };
        Arc::new(Self {
            index: link.index,
            world: world.clone(),
            pooled: (!exact).then(pooled),
            exact: stores,
            link,
            clock,
            count: AtomicUsize::new(0),
            direct: Mutex::default(),
        })
    }

    fn books(&self) {
        for budget in self.pooled.iter().flatten() {
            let state = budget.0.lock();
            for (key, allowance) in &state.allowances {
                if allowance.split.as_ref().is_some_and(|split| split.borrow().is_some()) {
                    continue; // Given up at shutdown. Its requests leave one by one, with a log line.
                }
                let held: Vec<_> =
                    state.local.iter().filter(|(_, (owner, _))| owner == key).collect();
                assert_eq!(allowance.count, held.len());
                let unresolved: u64 = held.iter().map(|(_, (_, estimate))| estimate).sum();
                assert_eq!(
                    allowance.free,
                    i128::from(allowance.hold.estimate)
                        - i128::from(allowance.spent)
                        - i128::from(unresolved)
                );
                assert!(held.iter().all(|(id, _)| id.starts_with(&allowance.label)));
            }
            assert!(state.local.values().all(|(key, _)| state.allowances.contains_key(key)));
        }
    }

    fn pool_of(&self, name: usize, attempt: &str) -> Option<String> {
        let state = self.pooled.as_ref()?[name].0.lock();
        let (key, _) = state.local.get(attempt)?;
        Some(state.allowances[key].hold.id.clone())
    }

    async fn request(self: Arc<Self>, plan: Plan, cancel: Arc<tokio::sync::Notify>) {
        let count = self.count.fetch_add(1, SeqCst);
        let id = format!("{}{:010x}{count:022x}", UtcDay::at((self.clock)()).label(), self.index);
        let attempt = Attempt { id, estimate: plan.estimate };
        let name = plan.name;
        let reserve = async {
            match &self.pooled {
                Some(pooled) => pooled[name].reserve(&attempt).await,
                None => self.exact[name].reserve(&attempt).await,
            }
        };
        tokio::select! {
            biased;
            () = cancel.notified() => return,
            reply = reserve => match reply {
                Ok(fresh) => assert!(fresh, "Unexpected replay"),
                Err(MoneyError::Exceeded(_) | MoneyError::Unavailable | MoneyError::WrongDay(_)) => return,
                Err(error) => panic!("{error:?}"),
            },
        }
        let mut pool = self.pool_of(name, &attempt.id);
        self.world.admitted(name, &attempt, pool.as_deref());
        if pool.is_none() {
            guard(&self.direct).insert(attempt.id.clone());
        }
        self.books();
        let mut actual = plan.actual;
        tokio::select! {
            biased;
            () = cancel.notified() => actual = None,
            () = pause(plan.seconds) => {}
        }
        if self.pool_of(name, &attempt.id).is_none() {
            guard(&self.direct).insert(attempt.id.clone()); // It has a hold of its own by now.
            pool = None;
        }
        self.world.finished(&attempt, actual, self.index, pool);
        let finish = async {
            match (&self.pooled, plan.request.filter(|_| actual.is_none())) {
                (Some(pooled), Some(request)) => pooled[name].correlate(&attempt, &request).await,
                (Some(pooled), None) => pooled[name].settle(&attempt, actual).await,
                (None, Some(request)) => self.exact[name].correlate(&attempt, &request).await,
                (None, None) => self.exact[name].settle(&attempt, actual).await,
            }
        };
        tokio::select! {
            biased;
            () = cancel.notified() => {}
            reply = finish => assert!(matches!(reply, Ok(()) | Err(MoneyError::Unavailable)), "{reply:?}"),
        }
        self.books();
        self.world.check();
    }

    fn crash(&self) {
        self.link.dead.store(true, SeqCst);
        self.world.crashed(self.index);
        for budget in self.pooled.iter().flatten() {
            budget.0.stopped.send_replace(true);
        }
    }

    async fn close(&self) {
        for budget in self.pooled.iter().flatten() {
            budget.begin_close();
        }
        for budget in self.pooled.iter().flatten() {
            budget.finish_close(Instant::now() + Duration::from_secs(5)).await;
        }
    }
}

struct Plan {
    name: usize,
    estimate: u64,
    seconds: f64,
    actual: Option<u64>,
    request: Option<RequestId>,
}

#[derive(Clone, Copy)]
struct Setup {
    start: f64,
    overage: bool,
    late: bool,
    tight: bool,
    exact: bool,
}
const PLAIN: Setup = Setup { start: NOON, overage: false, late: false, tight: false, exact: false };

struct Result3 {
    world: Arc<World>,
    workers: Vec<Arc<Worker>>,
    crashed: Option<usize>,
}

async fn simulate(seed: u64, setup: Setup) -> Result3 {
    let mut rng = StdRng::seed_from_u64(seed);
    let size = if setup.tight { [30_000, 100_000][rng.random_range(0..2)] } else { 1_000_000_000 };
    let limits = [[2 * size, size, 2 * size], [12 * size, 6 * size, 12 * size]];
    let world = World::new(setup.start, limits, !setup.overage);
    let admin = Link::new(&world, 99, None, 0.0, false);
    let months = [0.0, 86400.0].map(|later| UtcDay::at(setup.start + later).month());
    for month in HashSet::from(months) {
        provision_month(&*admin, "test", &month).await.unwrap();
    }
    let faults = [0.0, 0.01, 0.1][rng.random_range(0..3)];
    let workers: Vec<_> = (0..4)
        .map(|index| {
            let link = Link::new(
                &world,
                index,
                Some(StdRng::seed_from_u64(rng.random())),
                faults,
                setup.late,
            );
            Worker::new(&world, link, rng.random_range(-5.0..5.0), setup.exact || index == 3)
        })
        .collect();
    let mut loads = tokio::task::JoinSet::new();
    let requests: Vec<_> =
        (0..4).map(|_| Arc::new(Mutex::new(tokio::task::JoinSet::new()))).collect();
    for (worker, tasks) in workers.iter().zip(&requests) {
        let (worker, tasks) = (worker.clone(), tasks.clone());
        let mut rng = StdRng::seed_from_u64(rng.random());
        loads.spawn(async move {
            let rate = [20.0, 80.0][rng.random_range(0..2)];
            while worker.world.elapsed() < 12.0 {
                pause(exponential(&mut rng, rate)).await;
                if worker.link.dead.load(SeqCst) {
                    return;
                }
                let estimate = [0, 10, 100, 100, 100, 900][rng.random_range(0..6)];
                let most = if setup.overage { 3 * estimate } else { estimate };
                let slow = rng.random_range(0.0..9.0);
                let plan = Plan {
                    name: [0, 0, 1][rng.random_range(0..3)],
                    estimate,
                    seconds: [0.001, 0.05, 0.05, 0.3, slow][rng.random_range(0..5)],
                    actual: if rng.random_bool(0.04) {
                        None
                    } else {
                        Some(rng.random_range(0..=most))
                    },
                    request: (rng.random_bool(0.7)).then(|| {
                        RequestId::new("openai", &format!("req_{:032x}", rng.random::<u128>()))
                            .unwrap()
                    }),
                };
                let cancel = Arc::new(tokio::sync::Notify::new());
                if rng.random_bool(0.02) {
                    let (cancel, delay) = (cancel.clone(), rng.random_range(0.0..0.5));
                    tokio::spawn(async move {
                        pause(delay).await;
                        cancel.notify_one();
                    });
                }
                guard(&tasks).spawn(worker.clone().request(plan, cancel));
            }
        });
    }
    let crash = rng.random_bool(0.7);
    pause(rng.random_range(2.0..10.0)).await;
    if crash {
        workers[0].crash();
        guard(&requests[0]).abort_all();
    }
    pause(rng.random_range(0.0..2.0)).await;
    if !setup.late {
        *guard(&workers[1].link.faults) = 0.0; // A deadline during an outage can leave holds pending.
    }
    workers[1].close().await;
    while let Some(done) = loads.join_next().await {
        done.unwrap();
    }
    for (i, tasks) in requests.iter().enumerate() {
        if !(crash && i == 0) {
            let mut tasks = std::mem::take(&mut *guard(tasks));
            while let Some(done) = tasks.join_next().await {
                done.unwrap();
            }
        }
    }
    for worker in &workers {
        *guard(&worker.link.faults) = 0.0;
    }
    pause(20.0).await;
    for worker in workers.iter().filter(|worker| !(crash && worker.index == 0)) {
        worker.close().await;
        worker.books();
    }
    world.assert_sound();
    Result3 { world, workers, crashed: crash.then_some(0) }
}

/// Match each request with one ledger entry, or with its worker's allowances.
fn settled_once(run: &Result3) -> usize {
    let entries = run.world.ledger.attempts();
    let truth = guard(&run.world.truth);
    let mut pooled = 0;
    for worker in run.workers.iter().filter(|worker| Some(worker.index) != run.crashed) {
        let mine = format!("{:010x}", worker.index);
        let direct = guard(&worker.direct);
        let mut pool = 0;
        for (attempt, request) in
            truth.requests.iter().filter(|(attempt, _)| attempt[11..21] == mine)
        {
            match entries.get(attempt) {
                None => {
                    assert!(!direct.contains(attempt));
                    pool += request.actual.expect("Unknown usage lost its hold");
                    pooled += 1;
                }
                Some(entry) if direct.contains(attempt) => {
                    // An individual settlement can be lost.
                    assert!(
                        entry.0 == request.estimate
                            && (entry.1 == request.actual || entry.1.is_none())
                    );
                }
                Some(entry) => assert_eq!(*entry, (request.estimate, request.actual)),
            }
        }
        let owned = truth.owned.get(&worker.index);
        let allowances =
            owned.into_iter().flatten().filter(|attempt| attempt[11..].starts_with(TAG));
        assert_eq!(
            allowances.map(|id| entries[id].1.expect("Allowance left pending")).sum::<u64>(),
            pool
        );
    }
    pooled
}

fn seeds() -> std::ops::Range<u64> {
    let number = |name: &str, default| {
        std::env::var(name).ok().and_then(|n| n.parse().ok()).unwrap_or(default)
    };
    let first = number("ALLOWANCE_FIRST_SEED", 0);
    first..first + number("ALLOWANCE_SEEDS", 6)
}

fn midnight(day: &str) -> f64 {
    UtcDay::parse(day).unwrap().days() as f64 * 86400.0
}

fn virtually<T>(work: impl Future<Output = T>) -> T {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(work)
}

#[test]
fn random_schedules() {
    let (mut pooled, mut checks) = (0, 0);
    for seed in seeds() {
        for tight in [false, true] {
            let run = virtually(simulate(seed, Setup { tight, ..PLAIN }));
            checks += guard(&run.world.truth).checks;
            if !tight {
                pooled += settled_once(&run);
            }
        }
    }
    let count = seeds().count();
    assert!(pooled > 100 * count && checks > 1000 * count, "{pooled} {checks}");
}

#[test]
fn overages() {
    let mut covered = 0;
    for seed in seeds() {
        let run = virtually(simulate(seed, Setup { overage: true, ..PLAIN }));
        settled_once(&run);
        covered += guard(&run.world.truth).covered;
        virtually(simulate(seed, Setup { overage: true, tight: true, ..PLAIN }));
        // The control: the allowed exceptions are only gaps that exist without allowances.
        virtually(simulate(seed, Setup { overage: true, tight: true, exact: true, ..PLAIN }));
    }
    assert!(covered > 100 * seeds().count(), "{covered}");
}

#[test]
fn everything_at_once_over_a_month_end() {
    for seed in seeds() {
        for late in [false, true] {
            let before = [3.0, 6.0, 33.0, 36.0][seed as usize % 4];
            let start = midnight("2026-06-01") - before;
            virtually(simulate(
                seed,
                Setup { start, overage: true, late, tight: seed % 2 == 0, exact: false },
            ));
        }
    }
}

#[test]
fn commits_after_the_timeout() {
    for seed in seeds() {
        virtually(simulate(seed, Setup { late: true, tight: seed % 2 == 0, ..PLAIN }));
    }
}

#[test]
fn day_and_month_rollover() {
    for seed in seeds() {
        for day in ["2026-05-15", "2026-06-01"] {
            let before = [3.0, 6.0, 33.0, 36.0][(seed as usize + day.len()) % 4];
            settled_once(&virtually(simulate(
                seed,
                Setup { start: midnight(day) - before, ..PLAIN },
            )));
        }
    }
}

/// Fixed schedules for the cases that matter most.
struct Scene {
    world: Arc<World>,
    link: Arc<Link>,
    budget: AllowanceBudget,
    clock: Clock,
    count: AtomicU64,
    logs: Arc<Mutex<Vec<(Level, String)>>>,
}

impl Scene {
    fn hold(&self, estimate: u64) -> Attempt {
        let id = format!(
            "{}{:032x}",
            UtcDay::at(self.world.now()).label(),
            self.count.fetch_add(1, SeqCst)
        );
        Attempt { id, estimate }
    }

    async fn admit(&self, estimate: u64) -> Attempt {
        let hold = self.hold(estimate);
        assert_eq!(self.budget.reserve(&hold).await, Ok(true));
        hold
    }

    async fn busy(&self) {
        for _ in 0..4 {
            let first = self.admit(10).await;
            self.budget.settle(&first, Some(10)).await.unwrap();
        }
        pause(0.01).await;
    }

    async fn warm(&self) {
        self.busy().await;
        assert!(self.budget.0.lock().current.is_some());
        self.link.take_calls();
    }

    fn entry(&self, attempt: &Attempt) -> Option<(u64, Option<u64>)> {
        self.world.ledger.attempts().get(&attempt.id).copied()
    }

    fn allowances(&self) -> Vec<(u64, Option<u64>)> {
        self.world
            .ledger
            .attempts()
            .into_iter()
            .filter(|(id, _)| id.contains(TAG))
            .map(|(_, entry)| entry)
            .collect()
    }

    fn pending(&self) -> Vec<String> {
        let entries = self.world.ledger.attempts();
        entries.into_iter().filter(|(_, (_, actual))| actual.is_none()).map(|(id, _)| id).collect()
    }

    /// Another worker takes all the money that is left.
    async fn fill(&self) -> u64 {
        let other =
            budget(&Link::new(&self.world, 7, None, 0.0, false), 0, self.world.limits, &self.clock);
        let left = self.remaining().await;
        other.reserve(&self.hold(left as u64)).await.unwrap();
        left as u64
    }

    async fn remaining(&self) -> i64 {
        self.budget.0.exact.snapshots(UtcDay::at(self.world.now())).await.unwrap()[0].remaining()
    }

    fn block(
        &self,
        block: impl Fn(String, String) -> BoxFuture<'static, Result<(), Lost>> + Send + Sync + 'static,
    ) {
        *guard(&self.link.block) = Some(Arc::new(block));
    }

    fn down(&self) {
        self.block(|_, _| Box::pin(async { Err(Lost) }));
    }

    fn up(&self) {
        *guard(&self.link.block) = None;
    }

    fn logged(&self, level: Level) -> String {
        guard(&self.logs)
            .iter()
            .filter(|(at, _)| *at == level)
            .map(|(_, text)| format!("{text}\n"))
            .collect()
    }
}

fn scenario(start: f64, limit: u64, body: impl AsyncFnOnce(&Scene)) {
    virtually(async {
        let world = World::new(start, [[limit; 3]; 2], true);
        let link = Link::new(&world, 0, None, 0.0, false);
        provision_month(&*link, "test", &UtcDay::at(start).month()).await.unwrap();
        let own = world.clone();
        let clock: Clock = Arc::new(move || own.now());
        let logs = Arc::new(Mutex::new(vec![]));
        let sink = logs.clone();
        let log: Log = Arc::new(move |level, text| guard(&sink).push((level, text.to_string())));
        let budget =
            AllowanceBudget::new(budget(&link, 0, world.limits, &clock), clock.clone(), log);
        link.take_calls();
        body(&Scene { world, link, budget, clock, count: AtomicU64::new(1), logs }).await;
    });
}

const MILLION: u64 = 1_000_000;

#[test]
fn busy_requests_need_no_round_trip() {
    scenario(NOON, MILLION, async |s| {
        s.warm().await;
        let (a, b) = (s.admit(10).await, s.admit(10).await);
        assert_eq!(s.budget.reserve(&a).await, Ok(false));
        let other = Attempt { estimate: 11, ..a.clone() };
        assert_eq!(s.budget.reserve(&other).await, Err(MoneyError::Conflict));
        assert_eq!(s.budget.settle(&other, Some(1)).await, Err(MoneyError::Conflict));
        s.budget.settle(&a, Some(3)).await.unwrap();
        assert_eq!(s.budget.settle(&a, Some(3)).await, Err(MoneyError::Missing));
        s.link.take_calls();
        s.budget.settle(&b, Some(4)).await.unwrap();
        assert!(s.link.take_calls().is_empty());
        s.budget.close(Duration::from_secs(5)).await;
        assert_eq!(s.link.take_calls(), ["settle"]);
        assert_eq!(
            s.world.ledger.attempts().values().map(|(_, actual)| actual.unwrap()).sum::<u64>(),
            47
        );
        s.budget.close(Duration::from_secs(5)).await;
        let c = s.admit(10).await;
        assert_eq!(s.entry(&c), Some((10, None)));
        assert!(guard(&s.logs).is_empty());
    });
}

#[test]
fn unknown_usage_gets_a_hold_that_needs_no_room() {
    for with_request in [false, true] {
        scenario(NOON, MILLION, async |s| {
            s.warm().await;
            let lost = s.admit(10).await;
            s.fill().await;
            s.link.take_calls();
            let request = RequestId::new("openai", &format!("req_{}", "a".repeat(32))).unwrap();
            if with_request {
                s.budget.correlate(&lost, &request).await.unwrap();
                assert_eq!(s.link.take_calls(), ["split", "correlate"]);
                assert_eq!(
                    s.budget.0.exact.inspect_request(&lost).await,
                    Ok((None, Some(request)))
                );
            } else {
                s.budget.settle(&lost, None).await.unwrap();
                assert_eq!(s.link.take_calls(), ["split"]);
            }
            assert_eq!(s.entry(&lost), Some((10, None)));
            assert!(s.allowances().iter().all(|(_, actual)| actual.is_some()));
        });
    }
}

/// One call overruns while another has unknown usage and there is no room for a new hold.
#[test]
fn an_overrun_is_visible_when_no_money_is_left() {
    for unknown_first in [false, true] {
        scenario(NOON, MILLION, async |s| {
            s.warm().await;
            let (over, lost) = (s.admit(10).await, s.admit(10).await);
            let filler = s.fill().await;
            let mut steps = [(&over, Some(500)), (&lost, None)];
            if unknown_first {
                steps.reverse();
            }
            for (attempt, actual) in steps {
                s.budget.settle(attempt, actual).await.unwrap();
            }
            pause(ROUND_TRIPS).await;
            assert_eq!(s.entry(&lost), Some((10, None)));
            let left = s.remaining().await;
            assert_eq!(left, MILLION as i64 - filler as i64 - 40 - 500 - 10);
            assert!(left < 0);
            assert_eq!(
                s.budget.reserve(&s.hold(1)).await,
                Err(MoneyError::Exceeded(gw_types::Shortage::Spent))
            );
        });
    }
}

#[test]
fn an_overrun_by_the_last_request_of_a_closed_allowance() {
    scenario(NOON, MILLION, async |s| {
        s.warm().await;
        let slow = s.admit(10).await;
        pause(2.0).await;
        assert!(s.budget.0.lock().current.is_none());
        s.budget.settle(&slow, Some(900)).await.unwrap();
        pause(0.01).await;
        assert!(s.allowances().iter().any(|(_, actual)| *actual == Some(900)));
    });
}

#[test]
fn slow_requests_get_their_own_holds() {
    scenario(NOON, MILLION, async |s| {
        s.warm().await;
        let mut slow = vec![];
        for _ in 0..5 {
            slow.push(s.admit(10).await);
        }
        pause(10.0).await;
        assert_eq!(s.link.take_calls().iter().filter(|op| *op == "split").count(), 1);
        assert!(slow.iter().all(|attempt| s.entry(attempt) == Some((10, None))));
        for attempt in &slow {
            s.budget.settle(attempt, Some(3)).await.unwrap();
        }
        assert_eq!(
            s.world.ledger.attempts().values().map(|(_, actual)| actual.unwrap()).sum::<u64>(),
            55
        );
    });
}

#[test]
fn unresolved_requests_per_allowance_are_bounded() {
    scenario(NOON, MILLION, async |s| {
        s.warm().await;
        let mut all = vec![];
        for _ in 0..=OPEN {
            all.push(s.admit(0).await);
        }
        assert!(s.entry(&all[OPEN]).is_some() && s.entry(&all[OPEN - 1]).is_none());
        s.budget.settle(&all[0], None).await.unwrap();
        assert!(all.iter().all(|attempt| s.entry(attempt) == Some((0, None))));
    });
}

#[test]
fn usage_arriving_during_an_ambiguous_split() {
    for commits in [false, true] {
        scenario(NOON, MILLION, async |s| {
            s.warm().await;
            let (slow, lost) = (s.admit(10).await, s.admit(10).await);
            let sent = Arc::new(AtomicBool::new(false));
            let hold = s.budget.0.lock().allowances.values().next().unwrap().hold.clone();
            let other =
                budget(&Link::new(&s.world, 7, None, 0.0, false), 0, s.world.limits, &s.clock);
            let (seen, both) = (sent.clone(), [slow.clone(), lost.clone()]);
            s.block(move |op, _| {
                let (seen, other, hold, both) =
                    (seen.clone(), other.clone(), hold.clone(), both.clone());
                Box::pin(async move {
                    if op != "split" || seen.swap(true, SeqCst) {
                        return Ok(());
                    }
                    if commits {
                        other.split(&hold, 0, &both).await.unwrap();
                    }
                    Err(Lost)
                })
            });
            while !sent.load(SeqCst) {
                assert!(s.world.elapsed() < 20.0);
                pause(0.001).await;
            }
            for _ in 0..2 {
                s.budget.settle(&slow, Some(7)).await.unwrap();
            }
            pause(10.0).await;
            assert_eq!((s.entry(&slow), s.entry(&lost)), (Some((10, Some(7))), Some((10, None))));
            assert!(s.allowances().iter().all(|(_, actual)| *actual == Some(0)));
            assert!(s.budget.0.lock().local.is_empty() && s.budget.0.lock().allowances.is_empty());
        });
    }
}

#[test]
fn an_ambiguous_allowance_is_released_and_never_used() {
    // The reservation arrives at once, after three seconds, when the release is long over, or never.
    for arrives in [Some(0.0), Some(3.0), None] {
        scenario(NOON, MILLION, async |s| {
            let done = Arc::new(AtomicBool::new(false));
            let other =
                budget(&Link::new(&s.world, 7, None, 0.0, false), 0, s.world.limits, &s.clock);
            s.block(move |op, id| {
                let (done, other) = (done.clone(), other.clone());
                Box::pin(async move {
                    if op != "reserve" || !id.contains(TAG) || done.swap(true, SeqCst) {
                        return Ok(());
                    }
                    let Some(after) = arrives else { return Err(Lost) };
                    let late = async move {
                        pause(after).await;
                        other.reserve(&Attempt { id, estimate: 80 }).await.unwrap();
                    };
                    if after > 0.0 {
                        drop(tokio::spawn(late))
                    } else {
                        late.await
                    }
                    Err(Lost)
                })
            });
            s.busy().await;
            pause(0.5).await;
            assert!(s.budget.0.lock().current.is_none());
            pause(5.0).await;
            assert_eq!(s.allowances(), vec![(80, Some(0))], "{arrives:?}");
            assert!(s.logged(Level::Warning).contains("Releasing it if it exists"));
        });
    }
}

#[test]
fn an_overage_beyond_the_allowance_reports_at_once() {
    scenario(NOON, MILLION, async |s| {
        s.warm().await;
        let (a, b) = (s.admit(10).await, s.admit(10).await);
        s.budget.settle(&a, Some(500)).await.unwrap();
        pause(0.01).await;
        assert_eq!(s.entry(&b), Some((10, None)));
        assert!(s.allowances().iter().any(|(_, actual)| *actual == Some(500)));
        s.budget.settle(&b, Some(9)).await.unwrap();
        assert_eq!(s.entry(&b), Some((10, Some(9))));
    });
}

#[test]
fn amounts_beyond_the_exact_range() {
    scenario(NOON, MILLION, async |s| {
        s.warm().await;
        let (a, b) = (s.admit(10).await, s.admit(10).await);
        assert!(matches!(s.budget.settle(&a, Some(u64::MAX)).await, Err(MoneyError::Invalid(_))));
        pause(1.0).await;
        assert_eq!((s.entry(&a), s.entry(&b)), (Some((10, None)), Some((10, None))));
        assert_eq!(s.budget.settle(&a, Some(MAX)).await, Err(MoneyError::Overflow));
        s.budget.settle(&b, Some(1)).await.unwrap();
    });
}

#[test]
fn no_allowance_near_midnight() {
    let start = midnight("2026-05-15") - MARGIN - 10.0;
    scenario(start, MILLION, async |s| {
        s.warm().await;
        let lost = s.admit(10).await;
        let mut pooled = 0;
        while s.world.elapsed() < 45.0 {
            let item = s.admit(10).await;
            if s.budget.holds(&item.id) {
                assert!(!(10.0..40.0).contains(&s.world.elapsed()));
                pooled += 1;
            }
            s.budget.settle(&item, Some(1)).await.unwrap();
            pause(0.02).await;
        }
        assert!(pooled > 100);
        // The request that outlived its allowance has a hold on its own day.
        assert_eq!(s.entry(&lost), Some((10, None)));
        s.budget.settle(&lost, Some(2)).await.unwrap();
        s.budget.close(Duration::from_secs(5)).await;
        assert!(s.pending().is_empty());
    });
}

/// Only the day in a new ID is ever named as the reason, and nothing is written then.
#[test]
fn the_wrong_day_is_named() {
    let start = midnight("2026-06-01") - 100.0;
    scenario(start, MILLION, async |s| {
        let exact = s.budget.0.exact.clone();
        let on = |day: &str| Attempt {
            id: CalendarBudget::attempt_on(UtcDay::parse(day).unwrap(), ""),
            estimate: 5,
        };
        let wrong = |now: f64| Err(MoneyError::WrongDay(now as u64));
        let now = start.floor();
        let kept = on("2026-05-31");
        assert_eq!(exact.reserve(&kept).await, Ok(true));
        // The next month doesn't exist yet, and the month before never did.
        for day in ["2026-05-30", "2026-06-01", "2026-04-30", "2027-05-31"] {
            assert_eq!(exact.reserve(&on(day)).await, wrong(now), "{day}");
        }
        provision_month(&*s.link, "test", "2026-06").await.unwrap();
        assert_eq!(exact.reserve(&on("2026-06-01")).await, wrong(now));
        // Anything else on the right day is no matter of the day.
        let other = budget(&s.link, 0, [[MILLION - 1; 3]; 2], &s.clock);
        assert_eq!(other.reserve(&on("2026-05-31")).await, Err(MoneyError::Unavailable));
        assert_eq!(s.world.ledger.attempts().len(), 1);

        // What was held before midnight keeps its answers after it, also once the month is closed.
        pause(100.0).await;
        assert_eq!(exact.reserve(&kept).await, Ok(false));
        assert_eq!(exact.settle(&on("2026-05-31"), Some(1)).await, Err(MoneyError::Missing));
        exact.settle(&kept, Some(3)).await.unwrap();
        seal_month(&*s.link, "test", "2026-05").await.unwrap();
        assert_eq!(exact.reserve(&kept).await, Ok(false));
        assert_eq!(exact.reserve(&on("2026-05-31")).await, wrong(now + 100.0));
        assert_eq!(exact.reserve(&on("2026-06-01")).await, Ok(true));
        s.down();
        assert_eq!(exact.reserve(&on("2026-05-31")).await, Err(MoneyError::Unavailable));
    });
}

/// A split is no new reservation, so the primary accepts it on the next day.
#[test]
fn an_outage_across_midnight() {
    let start = midnight("2026-05-15") - MARGIN - 10.0;
    scenario(start, MILLION, async |s| {
        s.warm().await;
        let (lost, slow) = (s.admit(10).await, s.admit(10).await);
        s.down();
        let request = RequestId::new("openai", &format!("req_{}", "b".repeat(32))).unwrap();
        assert_eq!(s.budget.correlate(&lost, &request).await, Err(MoneyError::Unavailable));
        pause(60.0).await;
        s.budget.settle(&slow, Some(50)).await.unwrap();
        s.up();
        pause(20.0).await;
        assert_eq!(s.pending(), std::slice::from_ref(&lost.id));
        assert_eq!(s.entry(&slow), Some((10, Some(50))));
        assert_eq!(s.budget.0.exact.inspect_request(&lost).await, Ok((None, Some(request))));
        assert!(s.logged(Level::Warning).contains("still waiting to settle"));
    });
}

#[test]
fn an_outage_does_not_delay_replies() {
    scenario(NOON, 100 * MILLION, async |s| {
        s.warm().await;
        for _ in 0..3 {
            for _ in 0..300 {
                let item = s.admit(10).await;
                s.budget.settle(&item, Some(10)).await.unwrap();
            }
            pause(0.75).await;
        }
        let mut lost = vec![];
        for _ in 0..200 {
            lost.push(s.admit(10).await);
        }
        assert!(lost.iter().all(|item| s.budget.holds(&item.id)));
        s.block(|_, _| {
            Box::pin(async {
                pause(2.0).await;
                Err(Lost)
            })
        });
        let start = s.world.elapsed();
        let budget = Arc::new(AllowanceBudget(s.budget.0.clone()));
        let mut waiting = tokio::task::JoinSet::new();
        for item in lost.clone() {
            let budget = budget.clone();
            waiting.spawn(async move { budget.settle(&item, None).await });
        }
        assert!(
            waiting.join_all().await.iter().all(|reply| *reply == Err(MoneyError::Unavailable))
        );
        assert!(s.world.elapsed() - start < 5.0);
        s.up();
        pause(20.0).await;
        assert!(lost.iter().all(|item| s.entry(item) == Some((10, None))));
    });
}

#[test]
fn shutdown_reports_what_it_could_not_settle() {
    scenario(NOON, MILLION, async |s| {
        s.warm().await;
        let (known, lost, late, unknown) =
            (s.admit(10).await, s.admit(10).await, s.admit(10).await, s.admit(10).await);
        s.budget.settle(&known, Some(9)).await.unwrap();
        s.down();
        let request = RequestId::new("openai", &format!("req_{}", "c".repeat(32))).unwrap();
        assert_eq!(s.budget.correlate(&lost, &request).await, Err(MoneyError::Unavailable));
        s.budget.settle(&late, Some(8)).await.unwrap();
        s.budget.close(Duration::from_secs(5)).await;
        assert!(s.allowances().iter().any(|(_, actual)| actual.is_none()));
        let text = s.logged(Level::Error);
        for part in [
            "may still be pending. Known spend: 9",
            "does not include its spend: 8",
            &format!("openai:{}", request.id),
            &format!("does not include request {}", unknown.id),
        ] {
            assert!(text.contains(part), "{part} is not in {text}");
        }
        assert!(!text.contains(&format!("does not include request {}", late.id)));
    });
}

#[test]
fn refill_failures_are_logged_once_per_outage() {
    scenario(NOON, MILLION, async |s| {
        let busy = async |seconds: f64| {
            let end = s.world.elapsed() + seconds;
            while s.world.elapsed() < end {
                let item = s.admit(10).await;
                s.budget.settle(&item, Some(1)).await.unwrap();
                pause(0.05).await;
            }
        };
        s.block(|op, _| {
            Box::pin(async move { if op == "snapshots" { Err(Lost) } else { Ok(()) } })
        });
        busy(10.0).await;
        s.up();
        busy(3.0).await;
        assert!(s.budget.0.lock().current.is_some());
        let levels: Vec<_> = guard(&s.logs).iter().map(|(level, _)| *level).collect();
        assert_eq!(levels, [Level::Warning, Level::Info]);
    });
}

#[test]
fn small_or_quiet_budgets_stay_exact() {
    scenario(NOON, 3000, async |s| {
        for _ in 0..20 {
            let item = s.admit(10).await;
            s.budget.settle(&item, Some(1)).await.unwrap();
            pause(0.01).await;
        }
        assert!(s.allowances().is_empty());
    });
}

#[test]
fn months_open_once_and_seal_when_settled() {
    scenario(NOON, MILLION, async |s| {
        let hold = s.admit(5).await;
        assert_eq!(
            provision_month(&*s.link, "test", "2026-05").await,
            Err(crate::MonthError::Exists)
        );
        assert_eq!(
            seal_month(&*s.link, "test", "2026-05").await,
            Err(crate::MonthError::Unavailable)
        );
        sleep(Duration::from_secs(20 * 86400)).await;
        assert_eq!(seal_month(&*s.link, "test", "2026-05").await, Err(crate::MonthError::Pending));
        s.budget.settle(&hold, Some(5)).await.unwrap();
        for _ in 0..2 {
            assert_eq!(
                seal_month(&*s.link, "test", "2026-05").await.as_deref(),
                Ok("test:month:2026-05")
            );
        }
        assert_eq!(
            provision_month(&*s.link, "test", "2026-04").await,
            Err(crate::MonthError::Unavailable)
        );
        assert_eq!(
            provision_month(&*s.link, "test", "2026-6").await,
            Err(crate::MonthError::Invalid)
        );
    });
}
