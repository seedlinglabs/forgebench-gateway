//! How an observation is compared with the recording. README.md has the rules.

use crate::case::{Attempt, Case, Exchange, Headers, Outcome, Response, Sent, header};
use crate::json::{self, Value, same_number};
use crate::sse;
use std::collections::{BTreeMap, HashMap};
use std::ops::RangeInclusive;

/// One place where the native gateway and Python disagree.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Difference {
    /// Such as `provider[0].body.messages[1].content` or `outcome.proof`.
    pub part: String,
    pub expected: String,
    pub actual: String,
}

/// Which part was missing on one side.
const ABSENT: &str = "(absent)";

/// Provider headers that belong to the HTTP client. The last two are a rule of ours,
/// the others are framing.
const CLIENT_HEADERS: &[&str] =
    &["host", "content-length", "transfer-encoding", "connection", "user-agent", "accept-encoding"];
/// Response headers that belong to the HTTP server.
const SERVER_HEADERS: &[&str] =
    &["content-length", "transfer-encoding", "connection", "keep-alive", "date", "server"];

/// Collects differences for one replay of one case.
pub struct Comparison {
    clock: RangeInclusive<i64>,
    now: i64,
    found: Vec<Difference>,
    /// Generated identifiers seen so far, by their number in the case.
    names: HashMap<String, String>,
}

impl Comparison {
    /// `clock` is the range a `created` time may fall in. Use the case's own `now` when the
    /// subject's clock can be set.
    pub fn new(case: &Case, clock: Option<RangeInclusive<i64>>) -> Self {
        Self {
            clock: clock.unwrap_or(case.now..=case.now),
            now: case.now,
            found: Vec::new(),
            names: HashMap::new(),
        }
    }

    pub fn finish(self) -> Vec<Difference> {
        self.found
    }

    fn note(&mut self, part: &str, expected: impl ToString, actual: impl ToString) {
        self.found.push(Difference {
            part: part.to_owned(),
            expected: expected.to_string(),
            actual: actual.to_string(),
        });
    }

    fn equal<T: PartialEq + ToString>(&mut self, part: &str, expected: &T, actual: &T) {
        if expected != actual {
            self.note(part, expected.to_string(), actual.to_string());
        }
    }

    fn maybe<T: PartialEq + ToString>(
        &mut self,
        part: &str,
        expected: &Option<T>,
        actual: &Option<T>,
    ) {
        if expected != actual {
            let show = |v: &Option<T>| v.as_ref().map_or("null".to_owned(), ToString::to_string);
            self.note(part, show(expected), show(actual));
        }
    }

    // --- provider requests -------------------------------------------------------------------

    pub fn provider(&mut self, expected: &[Exchange], actual: &[Sent]) {
        self.equal("provider.count", &expected.len(), &actual.len());
        for (index, (expected, actual)) in expected.iter().zip(actual).enumerate() {
            self.sent(&format!("provider[{index}]"), &expected.expect, actual);
        }
    }

    pub fn sent(&mut self, part: &str, expected: &Sent, actual: &Sent) {
        self.equal(&format!("{part}.method"), &expected.method, &actual.method);
        self.equal(&format!("{part}.url"), &expected.url, &actual.url);
        let boundaries = (boundary(&expected.headers), boundary(&actual.headers));
        self.headers(
            &format!("{part}.headers"),
            &expected.headers,
            &actual.headers,
            CLIENT_HEADERS,
            [boundaries.0.as_deref(), boundaries.1.as_deref()],
        );
        let part = format!("{part}.body");
        if let (Some(ours), Some(theirs)) = &boundaries {
            self.multipart(
                &part,
                split_parts(&expected.body, ours),
                split_parts(&actual.body, theirs),
            );
        } else {
            self.body(&part, &expected.body, &actual.body, Order::Matters);
        }
    }

    fn multipart(&mut self, part: &str, expected: Option<Vec<Part>>, actual: Option<Vec<Part>>) {
        let (Some(expected), Some(actual)) = (expected, actual) else {
            self.note(part, "multipart", "unreadable multipart");
            return;
        };
        self.equal(&format!("{part}.parts"), &expected.len(), &actual.len());
        for (index, (expected, actual)) in expected.iter().zip(&actual).enumerate() {
            let part = format!("{part}.parts[{index}]");
            self.headers(&part, &expected.headers, &actual.headers, &[], [None, None]);
            if expected.data != actual.data {
                self.note(&part, show(&expected.data), show(&actual.data));
            }
        }
    }

    fn headers(
        &mut self,
        part: &str,
        expected: &Headers,
        actual: &Headers,
        ignored: &[&str],
        boundaries: [Option<&str>; 2],
    ) {
        let table = |headers: &Headers, boundary: Option<&str>| {
            let mut table = BTreeMap::<String, String>::new();
            for (name, value) in headers {
                let name = name.to_ascii_lowercase();
                if ignored.contains(&name.as_str()) {
                    continue;
                }
                let value = match boundary {
                    Some(b) => value.replace(b, "BOUNDARY"),
                    None => value.clone(),
                };
                table
                    .entry(name)
                    .and_modify(|all| {
                        all.push_str(", ");
                        all.push_str(&value);
                    })
                    .or_insert(value);
            }
            table
        };
        let expected = table(expected, boundaries[0]);
        let mut actual = table(actual, boundaries[1]);
        for (name, value) in &expected {
            match actual.remove(name) {
                Some(other) if self.same_text(value, &other) => {}
                Some(other) => self.note(&format!("{part}.{name}"), value, other),
                None => self.note(&format!("{part}.{name}"), value, ABSENT),
            }
        }
        for (name, value) in actual {
            self.note(&format!("{part}.{name}"), ABSENT, value);
        }
    }

    // --- bodies ------------------------------------------------------------------------------

    fn body(&mut self, part: &str, expected: &[u8], actual: &[u8], order: Order) {
        if expected == actual {
            return;
        }
        let read = |bytes: &[u8]| std::str::from_utf8(bytes).ok().and_then(|t| json::parse(t).ok());
        match (read(expected), read(actual)) {
            (Some(expected), Some(actual)) => self.json(part, &expected, &actual, order),
            _ => self.note(part, show(expected), show(actual)),
        }
    }

    fn json(&mut self, part: &str, expected: &Value, actual: &Value, order: Order) {
        match (expected, actual) {
            (Value::Number(a), Value::Number(b)) => {
                if !same_number(a, b) {
                    self.note(part, a, b);
                }
            }
            (Value::String(a), Value::String(b)) => {
                if order == Order::Matters && a != b || !self.same_text(a, b) {
                    self.note(part, expected, actual);
                }
            }
            (Value::Array(a), Value::Array(b)) => {
                if a.len() != b.len() {
                    self.note(&format!("{part}.length"), a.len(), b.len());
                }
                for (index, (a, b)) in a.iter().zip(b).enumerate() {
                    self.json(&format!("{part}[{index}]"), a, b, order);
                }
            }
            (Value::Object(a), Value::Object(b)) => self.object(part, a, b, order),
            _ => {
                if expected != actual {
                    self.note(part, expected, actual);
                }
            }
        }
    }

    fn object(
        &mut self,
        part: &str,
        expected: &[(String, Value)],
        actual: &[(String, Value)],
        order: Order,
    ) {
        let names = |members: &[(String, Value)]| {
            members.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>()
        };
        let (ours, theirs) = (names(expected), names(actual));
        let sorted = |mut list: Vec<String>| {
            list.sort();
            list
        };
        if order == Order::Matters
            && ours != theirs
            && sorted(ours.clone()) == sorted(theirs.clone())
        {
            self.note(&format!("{part}.member-order"), ours.join(" "), theirs.join(" "));
        }
        let mut left: Vec<Option<&(String, Value)>> = actual.iter().map(Some).collect();
        for (name, value) in expected {
            let part = format!("{part}.{name}");
            let at = left.iter().position(|slot| slot.is_some_and(|(n, _)| n == name));
            let Some((_, other)) = at.and_then(|at| left[at].take()) else {
                self.note(&part, value, ABSENT);
                continue;
            };
            if order == Order::Free
                && matches!(name.as_str(), "created" | "created_at")
                && value.as_int() == Some(i128::from(self.now))
                && let Some(time) = other.as_int().and_then(|t| i64::try_from(t).ok())
                && self.clock.contains(&time)
            {
                continue;
            }
            self.json(&part, value, other, order);
        }
        for (name, value) in left.into_iter().flatten() {
            self.note(&format!("{part}.{name}"), ABSENT, value);
        }
    }

    /// Text equality, where `<gen:N:kind>` in `expected` stands for one invented identifier.
    fn same_text(&mut self, expected: &str, actual: &str) -> bool {
        if expected == actual {
            return true;
        }
        let Some((before, rest)) = expected.split_once("<gen:") else {
            return false;
        };
        let Some((label, after)) = rest.split_once('>') else {
            return false;
        };
        let (number, kind) = label.split_once(':').unwrap_or((label, ""));
        let Some(rest) = actual.strip_prefix(before) else {
            return false;
        };
        let (length, dashed) = match kind {
            "uuid" => (36, true),
            "hex32" => (32, false),
            "hex28" => (28, false),
            "hex24" => (24, false),
            _ => return false,
        };
        let Some(name) = rest.get(..length) else {
            return false;
        };
        let good = name.bytes().enumerate().all(|(i, b)| {
            if dashed && matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                matches!(b, b'0'..=b'9' | b'a'..=b'f')
            }
        });
        // Number 0 is the request ID. Its two headers must agree too.
        let known = self.names.entry(format!("{number}:{kind}")).or_insert_with(|| name.to_owned());
        good && known == name && {
            let (after, rest) = (after.to_owned(), rest[length..].to_owned());
            self.same_text(&after, &rest)
        }
    }

    // --- client response ---------------------------------------------------------------------

    pub fn response(&mut self, expected: &Response, actual: &Response) {
        self.equal("response.status", &expected.status, &actual.status);
        self.headers(
            "response.headers",
            &expected.headers,
            &actual.headers,
            SERVER_HEADERS,
            [None, None],
        );
        let show_end = |clean: bool| if clean { "clean" } else { "cut" };
        if expected.clean != actual.clean {
            self.note("response.end", show_end(expected.clean), show_end(actual.clean));
        }
        let stream = |r: &Response| {
            header(&r.headers, "content-type").is_some_and(|v| v.starts_with("text/event-stream"))
        };
        if !(stream(expected) && stream(actual)) {
            self.body("response.body", &expected.body, &actual.body, Order::Free);
            return;
        }
        let (ours, our_tail) = sse::events(&expected.body);
        let (theirs, their_tail) = sse::events(&actual.body);
        self.equal("response.events.length", &ours.len(), &theirs.len());
        for (index, (a, b)) in ours.iter().zip(&theirs).enumerate() {
            let part = format!("response.events[{index}]");
            self.equal(&format!("{part}.event"), &a.name, &b.name);
            self.body(&format!("{part}.data"), a.data.as_bytes(), b.data.as_bytes(), Order::Free);
        }
        if our_tail != their_tail {
            self.note("response.tail", show(&our_tail), show(&their_tail));
        }
    }

    // --- money -------------------------------------------------------------------------------

    pub fn attempts(&mut self, expected: &[Attempt], actual: &[Attempt], priced: bool) {
        self.equal("attempts.count", &expected.len(), &actual.len());
        for (index, (a, b)) in expected.iter().zip(actual).enumerate() {
            let prefix =
                if expected.len() == 1 { String::new() } else { format!("attempts[{index}].") };
            self.call(&format!("{prefix}call"), &a.call, &b.call);
            match (&a.outcome, &b.outcome) {
                (Some(a), Some(b)) => self.outcome(&format!("{prefix}outcome"), a, b),
                (None, None) => {}
                (Some(_), None) => self.note(&format!("{prefix}outcome"), "settled", ABSENT),
                (None, Some(_)) => self.note(&format!("{prefix}outcome"), ABSENT, "settled"),
            }
            // Without a price in the case there is nothing to compare.
            if priced {
                self.maybe(&format!("{prefix}held"), &a.held, &b.held);
                self.maybe(&format!("{prefix}charged"), &a.charged, &b.charged);
            }
        }
    }

    pub fn call(&mut self, part: &str, expected: &crate::case::Call, actual: &crate::case::Call) {
        self.equal(&format!("{part}.op"), &expected.op, &actual.op);
        self.equal(&format!("{part}.alias"), &expected.alias, &actual.alias);
        self.equal(&format!("{part}.family"), &expected.family, &actual.family);
        self.equal(
            &format!("{part}.upstream_model"),
            &expected.upstream_model,
            &actual.upstream_model,
        );
        self.equal(&format!("{part}.stream"), &expected.stream, &actual.stream);
        match (&expected.tokens, &actual.tokens) {
            (Some(a), Some(b)) => {
                self.equal(&format!("{part}.prompt_tokens"), &a.prompt_tokens, &b.prompt_tokens);
                self.equal(
                    &format!("{part}.completion_tokens"),
                    &a.completion_tokens,
                    &b.completion_tokens,
                );
                self.equal(&format!("{part}.bound.text"), &a.bound_text, &b.bound_text);
                self.equal(&format!("{part}.bound.unbounded"), &a.unbounded, &b.unbounded);
                self.equal(&format!("{part}.bound.has_media"), &a.has_media, &b.has_media);
                self.equal(&format!("{part}.bound.cache_writes"), &a.cache_writes, &b.cache_writes);
                self.maybe(
                    &format!("{part}.requested_output"),
                    &a.requested_output,
                    &b.requested_output,
                );
            }
            (None, None) => {}
            (a, _) => {
                let word = |yes| if yes { "tokens" } else { "units" };
                self.note(&format!("{part}.counted_in"), word(a.is_some()), word(a.is_none()));
            }
        }
        let units =
            |u: &Option<(String, String)>| u.as_ref().map(|(unit, n)| format!("{n} {unit}"));
        self.maybe(&format!("{part}.units"), &units(&expected.units), &units(&actual.units));
    }

    pub fn outcome(&mut self, part: &str, expected: &Outcome, actual: &Outcome) {
        self.equal(&format!("{part}.state"), &expected.state, &actual.state);
        self.maybe(&format!("{part}.status"), &expected.status, &actual.status);
        self.equal(&format!("{part}.proof"), &expected.proof, &actual.proof);
    }
}

/// Member order counts in what a provider receives, and not in what a client receives.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Order {
    Matters,
    Free,
}

struct Part {
    headers: Headers,
    data: Vec<u8>,
}

fn boundary(headers: &Headers) -> Option<String> {
    let value = header(headers, "content-type")?;
    if !value.to_ascii_lowercase().starts_with("multipart/") {
        return None;
    }
    let (_, rest) = value.split_once("boundary=")?;
    let text = rest.split(';').next().unwrap_or(rest).trim().trim_matches('"');
    (!text.is_empty()).then(|| text.to_owned())
}

fn find(data: &[u8], needle: &[u8]) -> Option<usize> {
    data.windows(needle.len()).position(|w| w == needle)
}

fn split_parts(body: &[u8], boundary: &str) -> Option<Vec<Part>> {
    let first = format!("--{boundary}");
    let next = format!("\r\n--{boundary}");
    let mut rest = body.strip_prefix(first.as_bytes())?;
    let mut parts = Vec::new();
    loop {
        if rest.starts_with(b"--") {
            return Some(parts);
        }
        rest = rest.strip_prefix(b"\r\n")?;
        let head = find(rest, b"\r\n\r\n")?;
        let headers = String::from_utf8_lossy(&rest[..head])
            .split("\r\n")
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
            .collect();
        let body = &rest[head + 4..];
        let end = find(body, next.as_bytes())?;
        parts.push(Part { headers, data: body[..end].to_vec() });
        rest = &body[end + next.len()..];
    }
}

fn show(data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);
    let mut short: String = text.chars().take(200).collect();
    if short.len() < text.len() {
        short.push_str(&format!("... ({} bytes)", data.len()));
    }
    short
}
