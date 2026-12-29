//! Test driver for tests/interop.py. Reads one command per line, runs them concurrently and
//! prints one reply per line. Text arguments are hex, "-" means none.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gw_store_valkey_money::*;
use gw_types::{AttemptId, BudgetStore, Cap, Hold, Shortage, StoreError, Units};
use tokio::io::{AsyncBufReadExt, BufReader};

type Failure = Box<dyn std::error::Error + Send + Sync>;

struct Budget {
    client: Arc<Client>,
    namespace: String,
    exact: Arc<CalendarBudget>,
    pooled: Option<AllowanceBudget>,
}

#[derive(Default)]
struct Driver {
    clients: Mutex<HashMap<String, Arc<Client>>>,
    budgets: Mutex<HashMap<String, Arc<Budget>>>,
    /// A gateway's view of a ledger: both views of its store.
    stores: Mutex<HashMap<String, ValkeyBudgets>>,
}

fn text(hex: &str) -> Result<String, Failure> {
    let bytes: Result<Vec<u8>, _> =
        (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16)).collect();
    Ok(String::from_utf8(bytes?)?)
}

fn caps(list: &str) -> Result<Vec<(String, u64)>, Failure> {
    let pairs = list.split(',').filter(|pair| *pair != "-");
    pairs
        .map(|pair| pair.split_once(':').ok_or("cap"))
        .map(|pair| Ok((text(pair?.0)?, pair?.1.parse()?)))
        .collect()
}

fn names(list: &str) -> Result<Vec<String>, Failure> {
    list.split(',').filter(|name| *name != "-").map(text).collect()
}

fn show(balance: &Option<Snapshot>) -> String {
    balance
        .map_or("-".into(), |b| format!("{}:{}:{}:{}", b.limit, b.committed, b.held, b.remaining()))
}

impl Driver {
    fn budget(&self, name: &str) -> Result<Arc<Budget>, Failure> {
        Ok(self.budgets.lock().unwrap().get(name).cloned().ok_or("Unknown budget")?)
    }

    async fn run(&self, args: &[&str]) -> Result<String, Failure> {
        let day = |text: &str| UtcDay::parse(text).ok_or("day");
        let attempt =
            || Ok::<_, Failure>(Attempt { id: text(args[2])?, estimate: args[3].parse()? });
        let amount = |actual: Option<u64>| actual.map_or("-".to_string(), |n| n.to_string());
        Ok(match args[0] {
            "url" => match Endpoint::parse(&text(args[1])?) {
                Some(found) => format!(
                    "{:?} {:?} {:?} {}",
                    found.address,
                    found.username,
                    found.password.map(|p| p.expose().to_string()),
                    found.database
                ),
                None => "refused".into(),
            },
            "namespace" => validate_namespace(&text(args[1])?).to_string(),
            "valid" => RequestId::new(&text(args[1])?, &text(args[2])?).is_some().to_string(),
            // NAME URL NAMESPACE ALLOWANCES WINDOW_MS
            "gateway" => {
                let client = Arc::new(Client::new(Endpoint::parse(&text(args[2])?).ok_or("url")?)?);
                let window = Duration::from_millis(args[5].parse()?);
                let options = Options { allowances: args[4] == "1", window, ..Options::default() };
                let store = ValkeyBudgets::new(client, &text(args[3])?, options);
                self.stores.lock().unwrap().insert(args[1].into(), store);
                "ok".into()
            }
            // NAME CAPS ESTIMATE, then ATTEMPT to repeat or end one. CAPS are SCOPE:DAILY:MONTHLY.
            "ask" | "end" | "leave" => {
                let store = self
                    .stores
                    .lock()
                    .unwrap()
                    .get(args[1])
                    .cloned()
                    .ok_or("Unknown gateway")?
                    .buffered();
                let cap = |part: &str| {
                    let mut parts = part.split('/');
                    let scope = text(parts.next()?).ok()?;
                    let mut limit = || parts.next()?.parse().ok().map(Units);
                    Some(Cap { scope, daily: limit(), monthly: limit() })
                };
                let caps =
                    args[2].split(',').map(cap).collect::<Option<Arc<[Cap]>>>().ok_or("caps")?;
                let attempt =
                    args.get(4).map_or_else(|| store.new_attempt(), |id| AttemptId((*id).into()));
                let hold = Hold { attempt, estimate: Units(args[3].parse()?), caps };
                match args[0] {
                    "end" => {
                        store.settle(&hold, Units(args[5].parse()?)).await.map(|()| "ok".into())?
                    }
                    "leave" => store.leave_pending(&hold).await.map(|()| "ok".into())?,
                    _ => match store.reserve(&hold).await {
                        Ok(true) => hold.attempt.0,
                        Err(StoreError::Exceeded(Shortage::Busy { own: true })) => "own".into(),
                        Err(StoreError::Exceeded(Shortage::Busy { own: false })) => "busy".into(),
                        Err(StoreError::Exceeded(Shortage::Spent)) => "spent".into(),
                        Err(StoreError::Exceeded(Shortage::TooLarge { budget })) => {
                            format!("large {budget}")
                        }
                        other => format!("{other:?}"),
                    },
                }
            }
            "open" => {
                let (url, namespace) = (text(args[2])?, text(args[3])?);
                let client = match self.clients.lock().unwrap().entry(url.clone()) {
                    std::collections::hash_map::Entry::Occupied(known) => known.get().clone(),
                    std::collections::hash_map::Entry::Vacant(new) => {
                        let endpoint = Endpoint::parse(&url).ok_or("url")?;
                        new.insert(Arc::new(Client::new(endpoint)?)).clone()
                    }
                };
                let limits = Limits { daily: caps(args[5])?, monthly: caps(args[6])? };
                let clock = system_clock();
                let exact = Arc::new(CalendarBudget::new(
                    client.clone(),
                    &namespace,
                    limits,
                    clock.clone(),
                )?);
                let pooled = (args[4] == "1")
                    .then(|| AllowanceBudget::new(exact.clone(), clock, stderr_log()));
                let budget = Arc::new(Budget { client, namespace, exact, pooled });
                self.budgets.lock().unwrap().insert(args[1].into(), budget);
                "ok".into()
            }
            "reserve" => {
                let (budget, attempt) = (self.budget(args[1])?, attempt()?);
                match &budget.pooled {
                    None => budget.exact.reserve(&attempt).await?.to_string(),
                    Some(pooled) => {
                        let fresh = pooled.reserve(&attempt).await?;
                        format!("{fresh} {}", pooled.holds(&attempt.id))
                    }
                }
            }
            "settle" => {
                let (budget, attempt) = (self.budget(args[1])?, attempt()?);
                let actual = if args[4] == "-" { None } else { Some(args[4].parse()?) };
                match &budget.pooled {
                    None => budget.exact.settle(&attempt, actual).await?,
                    Some(pooled) => pooled.settle(&attempt, actual).await?,
                }
                "ok".into()
            }
            "correlate" => {
                let (budget, attempt) = (self.budget(args[1])?, attempt()?);
                let request = RequestId::new(&text(args[4])?, &text(args[5])?).ok_or("request")?;
                match &budget.pooled {
                    None => budget.exact.correlate(&attempt, &request).await?,
                    Some(pooled) => pooled.correlate(&attempt, &request).await?,
                }
                "ok".into()
            }
            "split" => {
                let requests: Result<Vec<Attempt>, Failure> = caps(args[5]).map(|list| {
                    list.into_iter().map(|(id, estimate)| Attempt { id, estimate }).collect()
                });
                self.budget(args[1])?
                    .exact
                    .split(&attempt()?, args[4].parse()?, &requests?)
                    .await?;
                "ok".into()
            }
            "inspect" => amount(self.budget(args[1])?.exact.inspect(&attempt()?).await?),
            "lookup" => {
                let (actual, request) =
                    self.budget(args[1])?.exact.inspect_request(&attempt()?).await?;
                format!(
                    "{} {}",
                    amount(actual),
                    request.map_or("-".into(), |r| format!("{}:{}", r.provider, r.id))
                )
            }
            "snapshots" => {
                let balances = self.budget(args[1])?.exact.snapshots(day(args[2])?).await?;
                balances.into_iter().map(|b| show(&Some(b))).collect::<Vec<_>>().join(" ")
            }
            "report" => {
                let budget = self.budget(args[1])?;
                let (daily, monthly) = (names(args[3])?, names(args[4])?);
                let report = read_calendar_report(
                    &*budget.client,
                    &budget.namespace,
                    day(args[2])?,
                    &daily,
                    &monthly,
                )
                .await?;
                let (seconds, micros) = report.observed_at;
                let rows =
                    report.daily.iter().chain(&report.monthly).map(|(_, balance)| show(balance));
                let rows = rows.collect::<Vec<_>>().join(" ");
                format!(
                    "{seconds}.{micros:06} {} {} {rows}",
                    report.sealed, report.pending_attempts
                )
            }
            "provision" | "seal" => {
                let budget = self.budget(args[1])?;
                let month = text(args[2])?;
                let done = match args[0] {
                    "seal" => seal_month(&*budget.client, &budget.namespace, &month).await,
                    _ => provision_month(&*budget.client, &budget.namespace, &month).await,
                };
                done.map_err(|error| format!("{error:?}"))?
            }
            "close" => {
                if let Some(pooled) = &self.budget(args[1])?.pooled {
                    pooled.close(Duration::from_secs(5)).await;
                }
                "ok".into()
            }
            _ => return Err("Unknown command".into()),
        })
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<(), Failure> {
    let driver = Arc::new(Driver::default());
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        let driver = driver.clone();
        tokio::spawn(async move {
            let args: Vec<&str> = line.split(' ').collect();
            match driver.run(&args[1..]).await {
                Ok(reply) => println!("{} ok {reply}", args[0]),
                Err(error) => match error.downcast_ref::<MoneyError>() {
                    Some(MoneyError::Invalid(_)) => println!("{} err Invalid", args[0]),
                    Some(MoneyError::Exceeded(_)) => println!("{} err Exceeded", args[0]),
                    // Python has one word for both.
                    Some(MoneyError::WrongDay(_)) => println!("{} err Unavailable", args[0]),
                    Some(error) => println!("{} err {error:?}", args[0]),
                    None => println!("{} err {error}", args[0]),
                },
            }
        });
    }
    Ok(())
}
