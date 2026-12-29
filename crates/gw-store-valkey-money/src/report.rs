//! An operator's UTC balances in one read-only transaction, as `valkey_report.py` reads them.
use crate::client::Transport;
use crate::date::UtcDay;
use crate::ledger::{MoneyError, Snapshot, integer, month_key};
use crate::resp::{Reply, command};
use gw_types::text::is_blank;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CalendarReport {
    pub namespace: String,
    pub day: UtcDay,
    /// The primary's clock: seconds since 1970 and microseconds.
    pub observed_at: (i64, u32),
    pub sealed: bool,
    /// Every unresolved attempt of the month, including scopes outside this selection.
    pub pending_attempts: u64,
    /// `None` means the scope has no reservation in this period yet, or is misspelled.
    pub daily: Vec<(String, Option<Snapshot>)>,
    pub monthly: Vec<(String, Option<Snapshot>)>,
}

/// Read up to 2,048 daily and monthly scopes. A damaged ledger or a future day is an error,
/// never a partial report.
pub async fn read_calendar_report(
    transport: &dyn Transport,
    namespace: &str,
    day: UtcDay,
    daily: &[String],
    monthly: &[String],
) -> Result<CalendarReport, MoneyError> {
    for names in [daily, monthly] {
        let mut sorted: Vec<&String> = names.iter().collect();
        sorted.sort_unstable();
        if sorted.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(MoneyError::Invalid("Expected distinct budget scopes within each period"));
        }
    }
    if !(1..=2048).contains(&(daily.len() + monthly.len())) {
        return Err(MoneyError::Invalid("Expected 1 to 2,048 budget scopes"));
    }
    if is_blank(namespace) || daily.iter().chain(monthly).any(|name| is_blank(name)) {
        return Err(MoneyError::Invalid("Expected a nonempty ledger or scope name"));
    }
    let key = month_key(namespace, &day.month());
    let fields: Vec<String> = [(day.iso(), daily), (day.month(), monthly)]
        .iter()
        .flat_map(|(period, names)| names.iter().map(move |name| format!("s:{period}:{name}")))
        .collect();
    let mut read: Vec<&[u8]> = vec![b"HMGET", key.as_bytes(), b"budget:month:v1"];
    read.extend(fields.iter().map(|field| field.as_bytes()));
    let mut payload = vec![];
    command(&mut payload, &[b"MULTI"]);
    command(&mut payload, &[b"TIME"]);
    command(&mut payload, &[b"PTTL", key.as_bytes()]);
    command(&mut payload, &[b"HLEN", key.as_bytes()]);
    command(&mut payload, &read);
    command(&mut payload, &[b"EXEC"]);
    let reply = transport.send(&payload, 6).await.map_err(|_| MoneyError::Unavailable)?;
    let read = decode(&reply, &key, day, fields.len()).ok_or(MoneyError::Unavailable)?;
    let mut balances = read.balances.into_iter();
    let mut named =
        |names: &[String]| names.iter().cloned().zip(balances.by_ref().take(names.len())).collect();
    Ok(CalendarReport {
        namespace: namespace.into(),
        day,
        observed_at: read.observed_at,
        sealed: read.sealed,
        pending_attempts: read.pending,
        daily: named(daily),
        monthly: named(monthly),
    })
}

struct Read {
    observed_at: (i64, u32),
    sealed: bool,
    pending: u64,
    balances: Vec<Option<Snapshot>>,
}

fn decode(reply: &Reply, key: &str, day: UtcDay, count: usize) -> Option<Read> {
    let Reply::List(replies) = reply else { return None };
    let [Reply::List(time), Reply::Int(-1), Reply::Int(size), Reply::List(values)] = &replies[..]
    else {
        return None;
    };
    let [Reply::Text(seconds), Reply::Text(micros)] = &time[..] else { return None };
    let number = |text: &[u8]| std::str::from_utf8(text).ok()?.parse::<i64>().ok();
    let (seconds, micros) =
        (number(seconds)?, u32::try_from(number(micros)?).ok().filter(|n| *n < 1_000_000)?);
    if day > UtcDay::from_days(seconds.div_euclid(86400))? {
        return None;
    }
    let (Reply::Text(marker), rows) = values.split_first()? else { return None };
    let at = memchr::memchr(b':', marker)?;
    let (state, identity) = (&marker[..at], &marker[at + 1..]);
    let sealed = state == b"sealed";
    let pending = if sealed { 0 } else { integer(state)? };
    if pending >= u64::try_from(*size).ok()?
        || identity != format!("{size}:{key}").as_bytes()
        || rows.len() != count
    {
        return None;
    }
    let balances = rows.iter().map(|row| match row {
        Reply::Nil => Some(None),
        Reply::Text(text) => {
            let parts: Vec<u64> = text.split(|b| *b == b':').map(integer).collect::<Option<_>>()?;
            let [limit, committed, held] = parts[..] else { return None };
            (held <= limit && (held == 0 || pending > 0)).then_some(Some(Snapshot {
                limit,
                committed,
                held,
            }))
        }
        _ => None,
    });
    Some(Read {
        observed_at: (seconds, micros),
        sealed,
        pending,
        balances: balances.collect::<Option<_>>()?,
    })
}
