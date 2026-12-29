//! Anthropic's token counters in Chat form.

use crate::json::Node;
use bytes::Bytes;
use gw_types::{Family, JsonText, Operation, Proof, Value};

const READ: &str = "cache_read_input_tokens";
const WRITE: &str = "cache_creation_input_tokens";
const FIVE: &str = "ephemeral_5m_input_tokens";
const HOUR: &str = "ephemeral_1h_input_tokens";
/// The members of a usage object that anything here reads.
const KEYS: [&str; 6] =
    ["input_tokens", "output_tokens", READ, WRITE, "cache_creation", "output_tokens_details"];

/// Digits of an integer that isn't negative. Python has no upper limit, so neither has this.
fn count<'a>(value: Option<&Node<'a>>) -> Option<&'a str> {
    value?.int().filter(|n| !n.starts_with('-'))
}

fn count_or_zero<'a>(value: Option<&Node<'a>>) -> Option<&'a str> {
    if value.is_none() { Some("0") } else { count(value) }
}

/// The sum of two counts.
fn add(a: &str, b: &str) -> String {
    if let (Ok(a), Ok(b)) = (a.parse::<u64>(), b.parse::<u64>()) {
        return (u128::from(a) + u128::from(b)).to_string();
    }
    let (mut a, mut b) = (a.bytes().rev(), b.bytes().rev());
    let (mut digits, mut carry) = (Vec::new(), 0);
    loop {
        let (x, y) = (a.next(), b.next());
        if x.is_none() && y.is_none() && carry == 0 {
            break;
        }
        let sum = x.map_or(0, |c| c - b'0') + y.map_or(0, |c| c - b'0') + carry;
        digits.push(char::from(b'0' + sum % 10));
        carry = sum / 10;
    }
    digits.iter().rev().collect()
}

/// Whether `a` is less than `b`, for two counts.
fn less(a: &str, b: &str) -> bool {
    (a.len(), a) < (b.len(), b)
}

/// Python's `int(value)` for a count that need not be exact. `None` if it raises.
fn loose(value: Option<&Node<'_>>) -> Option<String> {
    let Some(value) = value.filter(|v| v.bool().is_none()) else { return Some("0".into()) };
    if value.int().is_some() {
        return Some(count(Some(value)).unwrap_or("0").to_owned());
    }
    match value.number() {
        Some(n) if !n.is_finite() => None,
        Some(n) if n >= 1.0 => Some(format!("{:.0}", n.trunc())),
        _ => Some("0".into()),
    }
}

/// The `usage` member of a Chat reply as JSON. `None` if a counter is missing or malformed.
pub(crate) fn chat_usage(usage: &Node<'_>) -> Option<String> {
    let input = count(usage.get("input_tokens"))?;
    let output = count(usage.get("output_tokens"))?;
    let (read, write) = (count_or_zero(usage.get(READ))?, count_or_zero(usage.get(WRITE))?);
    // Anthropic leaves both cache counters out of the input.
    let prompt = add(&add(input, read), write);
    let mut out = format!(
        r#"{{"prompt_tokens":{prompt},"completion_tokens":{output},"total_tokens":{}"#,
        add(&prompt, output)
    );
    let details = usage.get("output_tokens_details").filter(|d| d.object().is_some());
    let thinking = details.and_then(|d| d.get("thinking_tokens")).filter(|n| n.truthy());
    let reasoning = loose(thinking.or_else(|| details.and_then(|d| d.get("reasoning_tokens"))))?;
    if prompt != "0" || output != "0" {
        for (name, value) in [(READ, read), (WRITE, write)] {
            if usage.get(name).is_some() {
                out.push_str(&format!(r#","{name}":{value}"#));
            }
        }
        if let Some(hour) = usage.get("cache_creation").and_then(|c| c.get(HOUR)) {
            let hour = count(Some(hour)).unwrap_or("0");
            out.push_str(&format!(
                r#","prompt_tokens_details":{{"cache_creation_token_details":{{"{HOUR}":{hour}}}}}"#
            ));
        }
        if reasoning != "0" {
            out.push_str(&format!(
                r#","completion_tokens_details":{{"reasoning_tokens":{reasoning}}}"#
            ));
        }
    }
    out.push('}');
    Some(out)
}

/// What a complete reply with this Chat `usage` proves.
pub(crate) fn proof(family: Family, usage: &[u8]) -> Proof {
    let Ok(usage) = JsonText::provider(Bytes::copy_from_slice(usage)) else {
        return Proof::Unknown;
    };
    let body = Value::Object(vec![("usage".into(), usage.value())]);
    gw_wire::observe::buffered(Operation::Chat, family, &body).proof()
}

/// The counters of a stream. Each report replaces the members it names.
#[derive(Default)]
pub(crate) struct Merged(Vec<(&'static str, Vec<u8>)>);

impl Merged {
    pub fn update(&mut self, usage: &Node<'_>) {
        for key in KEYS {
            let Some(value) = usage.get(key) else { continue };
            let mut text = Vec::new();
            value.write(&mut text);
            match self.0.iter_mut().find(|(name, _)| *name == key) {
                Some(member) => member.1 = text,
                None => self.0.push((key, text)),
            }
        }
    }

    /// The merged object as JSON.
    pub fn text(&self) -> String {
        let mut out = vec![b'{'];
        for (i, (name, value)) in self.0.iter().enumerate() {
            crate::json::comma(i, &mut out);
            crate::json::quote(name, &mut out);
            out.push(b':');
            out.extend_from_slice(value);
        }
        out.push(b'}');
        String::from_utf8(out).unwrap_or_default()
    }
}

/// Every counter in an event is a count, and the split of cache writes adds up.
pub(crate) fn is_snapshot(usage: &Node<'_>) -> bool {
    let counts = ["input_tokens", READ, WRITE, "output_tokens"];
    if !counts.iter().all(|name| count_or_zero(usage.get(name)).is_some()) {
        return false;
    }
    let Some(split) = usage.get("cache_creation") else { return true };
    let part = |name| count_or_zero(split.get(name));
    split.object().is_some()
        && matches!((part(FIVE), part(HOUR), count_or_zero(usage.get(WRITE))),
            (Some(five), Some(hour), Some(total)) if add(five, hour) == total)
}

/// The opening event reported its input.
pub(crate) fn is_opening(usage: &Node<'_>) -> bool {
    count(usage.get("input_tokens")).is_some() && is_snapshot(usage)
}

/// Whether the closing report `new` may follow `old`: a valid final output count that didn't
/// shrink, and nothing else revised. `None` where Python can't compare the two.
pub(crate) fn follows(old: &Node<'_>, new: &Node<'_>) -> Option<bool> {
    if !is_snapshot(new) {
        return Some(false);
    }
    let Some(output) = count(new.get("output_tokens")) else { return Some(false) };
    let grown = match old.get("output_tokens") {
        None => true,
        Some(before) => match (before.int(), before.bool(), before.number()) {
            (Some(n), ..) => n.starts_with('-') || !less(output, n),
            (_, Some(b), _) => !less(output, if b { "1" } else { "0" }),
            (.., Some(n)) => output.parse::<f64>().is_ok_and(|o| o >= n),
            _ => return None,
        },
    };
    let unchanged = |name: &str, absent_is_zero: bool| match (new.get(name), old.get(name)) {
        (None, _) => true,
        (Some(new), Some(old)) => new.equals(old),
        (Some(new), None) => absent_is_zero && new.number() == Some(0.0),
    };
    Some(
        grown
            && unchanged("input_tokens", false)
            && unchanged(READ, true)
            && unchanged(WRITE, true)
            && unchanged("cache_creation", false),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::parse;

    fn usage(text: &str) -> Option<String> {
        chat_usage(&parse(text).unwrap().root)
    }

    #[test]
    fn counts_have_no_upper_limit() {
        let nines = "9".repeat(30);
        assert_eq!(add(&nines, "1"), format!("1{}", "0".repeat(30)));
        assert_eq!(add("18446744073709551615", "18446744073709551615"), "36893488147419103230");
        assert!(less("9", "10") && !less("10", "10") && less(&nines, &add(&nines, "1")));
    }

    #[test]
    fn chat_form() {
        assert_eq!(
            usage(
                r#"{"input_tokens":3,"output_tokens":4,"cache_creation_input_tokens":5,
                "cache_creation":{"ephemeral_1h_input_tokens":-1},
                "output_tokens_details":{"thinking_tokens":2.9}}"#
            )
            .unwrap(),
            concat!(
                r#"{"prompt_tokens":8,"completion_tokens":4,"total_tokens":12,"#,
                r#""cache_creation_input_tokens":5,"prompt_tokens_details":"#,
                r#"{"cache_creation_token_details":{"ephemeral_1h_input_tokens":0}},"#,
                r#""completion_tokens_details":{"reasoning_tokens":2}}"#
            )
        );
        assert_eq!(
            usage(r#"{"input_tokens":0,"output_tokens":-0,"cache_read_input_tokens":0}"#).unwrap(),
            r#"{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}"#
        );
        for bad in [
            r#"{"input_tokens":3}"#,
            r#"{"input_tokens":3,"output_tokens":4.0}"#,
            r#"{"input_tokens":true,"output_tokens":4}"#,
            r#"{"input_tokens":3,"output_tokens":4,"cache_read_input_tokens":null}"#,
        ] {
            assert_eq!(usage(bad), None, "{bad}");
        }
    }
}
