//! The calendar budget of valkey_budget.py: same script, keys, fields and attempt IDs.
use sha1::{Digest, Sha1};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::http::put_int;
use crate::valkey::{Client, Reply, put_bulk};

const SCRIPT: &str = include_str!("budget.lua");
static DIGEST: LazyLock<String> =
    LazyLock::new(|| Sha1::digest(SCRIPT.as_bytes()).iter().map(|b| format!("{b:02x}")).collect());
pub const MAX: u64 = (1 << 53) - 1;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Refusal {
    /// Certain: nothing was held.
    Exceeded,
    /// Certain: the ledger holds no such attempt.
    Missing,
    /// Needs an operator. The hold stays.
    Conflict,
    /// The script may or may not have run.
    Unavailable,
}

/// Arguments that stay the same for one client on one UTC day.
pub struct Day {
    pub number: u64,
    label: String,
    head: Vec<u8>,
    tail: Vec<u8>,
    scopes: Vec<u8>,
    fixed: usize,
}

#[derive(Clone)]
pub struct Hold {
    pub attempt: String,
    pub estimate: u64,
    pub day: Arc<Day>,
}

pub struct Scope {
    pub name: String,
    pub daily: Option<u64>,
    pub monthly: Option<u64>,
}

pub struct Ledger {
    client: Arc<Client>,
    namespace: String,
    limits: Vec<Scope>,
    today: Mutex<Arc<Day>>,
}

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}

fn civil(day: u64) -> (u64, u64, u64) {
    // Days since 1970 to a proleptic Gregorian date.
    let z = day + 719468;
    let era = z / 146097;
    let doe = z % 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (month <= 2) as u64, month, doy - (153 * mp + 2) / 5 + 1)
}

/// Match Python's json.dumps for a string.
fn dump(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => c
                .encode_utf16(&mut [0; 2])
                .iter()
                .for_each(|u| out.push_str(&format!("\\u{u:04x}"))),
        }
    }
    out.push('"');
}

impl Day {
    fn new(namespace: &str, limits: &[Scope], number: u64) -> Self {
        let (year, month, day) = civil(number);
        let month = format!("{year:04}-{month:02}");
        let mut caps: Vec<(String, u64)> = vec![];
        for s in limits {
            caps.extend(s.daily.map(|cap| (format!("{month}-{day:02}:{}", s.name), cap)));
        }
        for s in limits {
            caps.extend(s.monthly.map(|cap| (format!("{month}:{}", s.name), cap)));
        }
        let mut names: Vec<&str> = caps.iter().map(|c| c.0.as_str()).collect();
        names.sort();
        let mut terms = String::from("[");
        for (i, name) in names.iter().enumerate() {
            if i > 0 {
                terms.push(',');
            }
            dump(&mut terms, name);
        }
        terms.push(']');
        let mut head = vec![];
        put_bulk(&mut head, b"1");
        put_bulk(&mut head, format!("{namespace}:month:{month}").as_bytes());
        put_bulk(&mut head, b"month");
        put_bulk(&mut head, (number * 86400).to_string().as_bytes());
        put_bulk(&mut head, ((number + 1) * 86400).to_string().as_bytes());
        let mut scopes = vec![];
        for (name, cap) in &caps {
            put_bulk(&mut scopes, format!("s:{name}").as_bytes());
            put_bulk(&mut scopes, cap.to_string().as_bytes());
        }
        let mut tail = vec![];
        put_bulk(&mut tail, terms.as_bytes());
        tail.extend_from_slice(&scopes);
        // EVALSHA, digest, key count, key, three window values, four varying values and the terms.
        Self {
            number,
            label: format!("{month}:{day:02}:"),
            head,
            tail,
            scopes,
            fixed: 12 + 2 * caps.len(),
        }
    }

    fn command(
        &self,
        verb: &str,
        script: &str,
        op: &str,
        attempt: &str,
        estimate: u64,
        actual: Option<u64>,
    ) -> Vec<u8> {
        let mut out = Vec::with_capacity(768 + if script.len() > 40 { script.len() } else { 0 });
        out.push(b'*');
        put_int(&mut out, self.fixed);
        out.extend_from_slice(b"\r\n");
        put_bulk(&mut out, verb.as_bytes());
        put_bulk(&mut out, script.as_bytes());
        out.extend_from_slice(&self.head);
        put_bulk(&mut out, op.as_bytes());
        put_bulk(&mut out, attempt.as_bytes());
        let mut n = itoa::Buffer::new();
        put_bulk(&mut out, n.format(estimate).as_bytes());
        put_bulk(&mut out, actual.map_or("", |a| n.format(a)).as_bytes());
        if op == "snapshots" {
            put_bulk(&mut out, b"");
            out.extend_from_slice(&self.scopes);
        } else {
            out.extend_from_slice(&self.tail);
        }
        out
    }
}

impl Ledger {
    pub fn new(client: Arc<Client>, namespace: String, limits: Vec<Scope>) -> Self {
        let today = Mutex::new(Arc::new(Day::new(&namespace, &limits, now() as u64 / 86400)));
        Self { client, namespace, limits, today }
    }

    pub fn today(&self) -> Arc<Day> {
        let number = now() as u64 / 86400;
        let mut today = self.today.lock().unwrap();
        if today.number != number {
            *today = Arc::new(Day::new(&self.namespace, &self.limits, number));
        }
        today.clone()
    }

    pub fn hold(&self, tag: &str, estimate: u64) -> Hold {
        let day = self.today();
        let id = format!("{:032x}", rand::random::<u128>());
        Hold { attempt: format!("{}{tag}{}", day.label, &id[tag.len()..]), estimate, day }
    }

    async fn run(
        &self,
        day: &Day,
        op: &str,
        attempt: &str,
        estimate: u64,
        actual: Option<u64>,
    ) -> Result<Reply, Refusal> {
        let send = async |verb, script| {
            let command = day.command(verb, script, op, attempt, estimate, actual);
            self.client.send(&command).await.map_err(|_| Refusal::Unavailable)
        };
        match send("EVALSHA", &DIGEST).await? {
            Reply::Error(e) if e.starts_with(b"NOSCRIPT") => send("EVAL", SCRIPT).await,
            reply => Ok(reply),
        }
    }

    async fn request(
        &self,
        op: &str,
        hold: &Hold,
        actual: Option<u64>,
    ) -> Result<Vec<u8>, Refusal> {
        if hold.estimate > MAX || actual.is_some_and(|a| a > MAX) {
            return Err(Refusal::Conflict);
        }
        let attempt = ["a:", &hold.attempt].concat();
        match self.run(&hold.day, op, &attempt, hold.estimate, actual).await? {
            Reply::Text(t) => match &t[..] {
                b"exceeded" => Err(Refusal::Exceeded),
                b"missing" => Err(Refusal::Missing),
                b"conflict" | b"overflow" => Err(Refusal::Conflict),
                _ => Ok(t),
            },
            _ => Err(Refusal::Unavailable),
        }
    }

    /// Ok(false) is a replay: an earlier reservation with this ID committed.
    pub async fn reserve(&self, hold: &Hold) -> Result<bool, Refusal> {
        match &self.request("reserve", hold, None).await?[..] {
            b"fresh" => Ok(true),
            b"replay" => Ok(false),
            _ => Err(Refusal::Unavailable),
        }
    }

    pub async fn settle(&self, hold: &Hold, actual: u64) -> Result<(), Refusal> {
        match &self.request("settle", hold, Some(actual)).await?[..] {
            b"settled" => Ok(()),
            _ => Err(Refusal::Unavailable),
        }
    }

    /// True if the ledger has this attempt.
    pub async fn exists(&self, hold: &Hold) -> Result<bool, Refusal> {
        match self.request("inspect", hold, None).await {
            Ok(t) if t == b"pending" || t.starts_with(b"actual:") => Ok(true),
            Err(Refusal::Missing) => Ok(false),
            Ok(_) => Err(Refusal::Unavailable),
            Err(e) => Err(e),
        }
    }

    /// Smallest amount left under any limit.
    pub async fn room(&self, day: &Day) -> Result<i64, Refusal> {
        let caps = self
            .limits
            .iter()
            .filter_map(|s| s.daily)
            .chain(self.limits.iter().filter_map(|s| s.monthly));
        let Reply::List(totals) = self.run(day, "snapshots", "", 0, None).await? else {
            return Err(Refusal::Unavailable);
        };
        let mut left = i64::MAX;
        let mut pairs = totals.chunks_exact(2);
        for cap in caps {
            match pairs.next() {
                Some([Reply::Int(spent), Reply::Int(held)]) => {
                    left = left.min(cap as i64 - spent - held)
                }
                _ => return Err(Refusal::Unavailable),
            }
        }
        Ok(left)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(11016), (2000, 2, 29));
        assert_eq!(civil(20814), (2026, 12, 27));
        assert_eq!(civil(20819), (2027, 1, 1));
    }

    #[test]
    fn python_json() {
        let mut s = String::new();
        dump(&mut s, "a\"\\\u{1}é😀\u{7f}");
        assert_eq!(s, "\"a\\\"\\\\\\u0001\\u00e9\\ud83d\\ude00\\u007f\"");
    }
}
