//! Every recorded stream, and each of them damaged in many ways, with its bytes cut in many ways.
//! The ledger, the outcome, the status and the body have to be the same each time, because money
//! and content follow from the order of the events. One event for each read is the reference:
//! that is how Python sees nearly every stream.
//!
//! Each stream goes through every layer that can stand between the usage observer and a client:
//! nothing, the tool checks, and the conversions to Messages and to Google's format.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use bytes::Bytes;
use gw_attempts::*;
use gw_golden::case::End;
use gw_golden::{Case, Reply, Split, load_all};
use gw_types::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::ledger::{Model, caps};
use support::{Act, Hooks, Last, Provider, Writer};

const PAIRS: [(&str, &str, Operation); 12] = [
    ("openai", "gpt-4o-mini", Operation::Chat),
    ("azure", "gpt-prod", Operation::Chat),
    ("openai_compatible", "local", Operation::Chat),
    ("cohere", "command", Operation::Chat),
    ("anthropic", "claude-sonnet-4-5", Operation::Chat),
    ("gemini", "gemini-2.5-flash", Operation::Chat),
    ("bedrock", "anthropic.claude-sonnet-4-5-v1:0", Operation::Chat),
    ("anthropic", "claude-sonnet-4-5", Operation::Messages),
    ("anthropic_compatible", "local", Operation::Messages),
    ("openai", "gpt-4o-mini", Operation::Responses),
    ("azure", "gpt-prod", Operation::Responses),
    ("openai_compatible_responses", "local", Operation::Responses),
];

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Layer {
    Plain,
    /// The tools that the recorded replies call are allowed, or none is.
    Checked(bool),
    Messages(bool),
    Google,
}

struct Shaped(Layer, Family, Operation);
impl Shape for Shaped {
    fn stream(&self, inner: Box<dyn StreamStage>) -> Box<dyn StreamStage> {
        let offered = |some| -> BTreeSet<String> {
            let names: &[&str] = if some { &["get_weather", "lookup"] } else { &[] };
            names.iter().map(|name| (*name).to_owned()).collect()
        };
        match self.0 {
            Layer::Plain => inner,
            Layer::Checked(some) if self.2 == Operation::Messages => {
                gw_prov_messages::check_messages_stream(inner, offered(some))
            }
            Layer::Checked(some) => {
                gw_prov_messages::check_chat_stream(inner, offered(some), self.1, false)
            }
            Layer::Messages(some) => {
                let names = some.then(|| Arc::new(offered(true)));
                gw_bridges::bridge(inner, gw_bridges::Client::Messages(names).converter("m"))
            }
            Layer::Google => gw_bridges::bridge(inner, gw_bridges::Client::Google.converter("m")),
        }
    }
}

/// The provider's events, each with its delimiter. The rest may be unfinished.
fn events(body: &[u8], aws: bool) -> Vec<Vec<u8>> {
    let (mut all, mut rest) = (Vec::new(), body);
    while !rest.is_empty() {
        let end = if aws {
            let length = rest.first_chunk::<4>().map_or(0, |n| u32::from_be_bytes(*n) as usize);
            if length < 16 { rest.len() } else { length }
        } else {
            let blank = |(i, _): &(usize, &u8)| {
                rest[..=*i].ends_with(b"\n\n") || rest[..=*i].ends_with(b"\n\r\n")
            };
            rest.iter().enumerate().find(blank).map_or(rest.len(), |(i, _)| i + 1)
        };
        let (event, more) = rest.split_at(end.min(rest.len()));
        all.push(event.to_vec());
        rest = more;
    }
    all
}

#[derive(PartialEq, Eq, Debug)]
struct Result_ {
    status: Option<u16>,
    whole: bool,
    body: String,
    outcomes: Vec<Outcome>,
    rows: Vec<(u128, Option<u128>)>,
}

struct Stream {
    pair: (&'static str, &'static str, Operation),
    layer: Layer,
    tools: bool,
    last: Last,
}

async fn run(stream: &Stream, chunks: Vec<Vec<u8>>) -> Result_ {
    let (family, model, op) = stream.pair;
    let mime = if family == "bedrock" {
        "application/vnd.amazon.eventstream"
    } else {
        "text/event-stream"
    };
    let provider = Provider::new(
        vec![Act::Answer {
            status: 200,
            headers: vec![("content-type".into(), mime.into())],
            chunks: chunks.into_iter().map(Bytes::from).collect(),
            last: stream.last.clone(),
        }],
        Hooks::default(),
    );
    let ledger = Model::new(1_797_336_000, Hooks::default());
    let mut target = support::target(family, model);
    target.destination = match family {
        "azure" => {
            let version = (op == Operation::Responses).then(|| "v1".to_owned());
            Destination::Azure { resource: "golden".into(), api_version: version }
        }
        "bedrock" => Destination::Bedrock { region: "us-east-1".into() },
        name if name.contains("_compatible") => {
            Destination::Customer { host: "golden.example".into() }
        }
        _ => Destination::Fixed,
    };
    let mut parts = support::parts(&provider);
    parts.budget = Some(Budget {
        store: Arc::new(ledger.clone()),
        buffered: None,
        caps: [("a".to_owned(), caps("a", 1_000_000_000_000))].into(),
        price: support::prices(&[(family, model)]),
        unsettled: Unsettled::Withhold,
        early_notes: false,
    });
    let seen: Arc<Mutex<Vec<Outcome>>> = Arc::default();
    let record = seen.clone();
    let mut settings = support::settings();
    settings.on_settled =
        Some(Arc::new(move |_, outcome, _| record.lock().unwrap().push(*outcome)));
    settings.stream_idle = Some(Duration::from_secs(1));
    let tool = match (stream.tools, op) {
        (false, _) => "",
        (true, Operation::Chat) => {
            r#","tools":[{"type":"function","function":{"name":"get_weather","parameters":{"type":"object","properties":{}}}},{"type":"function","function":{"name":"lookup","parameters":{"type":"object","properties":{}}}}]"#
        }
        (true, _) => r#","tools":[{"name":"get_weather","input_schema":{"type":"object"}}]"#,
    };
    let ask = match op {
        Operation::Responses => r#""input":"hi","store":false,"max_output_tokens":64"#.to_owned(),
        _ => {
            let usage = if op == Operation::Chat {
                r#","stream_options":{"include_usage":true}"#
            } else {
                ""
            };
            format!(r#""messages":[{{"role":"user","content":"hi"}}],"max_tokens":64{usage}{tool}"#)
        }
    };
    let text = JsonText::client(format!(r#"{{"model":"m","stream":true,{ask}}}"#).into()).unwrap();
    let attempts = Attempts::new(settings, parts);
    let job = Job {
        caller: support::caller("a"),
        request: ApiRequest {
            op,
            alias: "m".into(),
            stream: true,
            text,
            upload: None,
            headers: Vec::new(),
        },
        route: Route::Direct(Arc::new(target)),
        dialect: Dialect::OpenAi,
        hints: ClientHints::default(),
        shape: Arc::new(Shaped(stream.layer, Family(family), op)),
        idempotency: None,
        cache: None,
        full_input: None,
        headers: Vec::new(),
    };
    let mut writer = Writer::new(Hooks::default());
    let got = writer.got.clone();
    attempts.serve(job, &mut writer).await;
    support::settled(&attempts, &provider, None).await;
    let got = got.lock().unwrap().clone();
    assert_eq!(provider.seen().len(), 1, "refused before it was sent: {}", got.text());
    let outcomes = seen.lock().unwrap().clone();
    Result_ {
        status: got.status,
        whole: got.whole,
        body: named(&got.text()),
        outcomes,
        rows: ledger.rows(),
    }
}

/// IDs that the gateway invents, and the clock, are different in each run.
fn named(body: &str) -> String {
    let mut out = String::new();
    let mut rest = body;
    while let Some(at) = rest.find(|c: char| c.is_ascii_hexdigit()) {
        let (before, tail) = rest.split_at(at);
        out.push_str(before);
        let end = tail.find(|c: char| !c.is_ascii_hexdigit() && c != '-').unwrap_or(tail.len());
        let (word, more) = tail.split_at(end);
        let clock = out.trim_end().ends_with("\"created\":");
        out.push_str(if clock || word.len() >= 24 { "<own>" } else { word });
        rest = more;
    }
    out + rest
}

/// Valid JSON that every check and conversion refuses.
const REFUSED: &[u8] = b"data: {\"id\":\"a\",\"choices\":[{\"index\":1,\"delta\":{\"content\":5,\"tool_calls\":1}}]}\n\n";

/// The stream itself, and the same with something wrong in it. Every damage is between or inside
/// events, so that the events around it stay as they are.
fn damaged(events: &[Vec<u8>], aws: bool) -> Vec<(String, Vec<Vec<u8>>)> {
    let mut all = vec![("as recorded".to_owned(), events.to_vec())];
    let mut change = |name: String, make: &dyn Fn(&mut Vec<Vec<u8>>)| {
        let mut list = events.to_vec();
        make(&mut list);
        all.push((name, list));
    };
    for at in 0..events.len() {
        change(format!("without {at}"), &|list| drop(list.remove(at)));
        change(format!("twice {at}"), &|list| list.insert(at, list[at].clone()));
        change(format!("ends before {at}"), &|list| list.truncate(at));
        if at + 1 < events.len() {
            change(format!("swapped {at}"), &|list| list.swap(at, at + 1));
        }
        if aws {
            change(format!("flipped {at}"), &|list| {
                let last = list[at].len() - 1;
                list[at][last] ^= 1;
            });
            continue;
        }
        for bad in ["nope", "1", "null", "{}", "[DONE]", "{\"error\":{\"message\":\"x\"}}"] {
            change(format!("{bad} before {at}"), &|list| {
                list.insert(at, format!("data: {bad}\n\n").into_bytes());
            });
        }
        // Nothing good before the broken event, so all the client gets is the failure.
        change(format!("nope for all before {at}"), &|list| {
            list.splice(..at, [b"data: nope\n\n".to_vec()]);
        });
        change(format!("comment before {at}"), &|list| list.insert(at, b": x\r\n\r\n".to_vec()));
    }
    // More events after a refusal than the tail may have.
    if !aws && events.len() > 1 {
        let filler = |count: usize, size: usize| {
            move |list: &mut Vec<Vec<u8>>| {
                let mut more = vec![REFUSED.to_vec()];
                more.extend(vec![[b": ", &vec![b'x'; size][..], b"\n\n"].concat(); count]);
                more.push(b"data: {\"object\":\"x\",\"choices\":[]}\n\n".to_vec());
                list.splice(1..1, more);
            }
        };
        for (count, size) in [(120, 1), (140, 1), (3, 20_000), (4, 20_000), (1, 100_000)] {
            change(format!("{count} of {size} after a refusal"), &filler(count, size));
        }
    }
    all
}

/// Cut everywhere it can matter: whole, bytes, pairs of events, just before and inside each
/// delimiter, and at random.
fn cuts(events: &[Vec<u8>]) -> Vec<(String, Vec<Vec<u8>>)> {
    let whole = events.concat();
    let mut all = vec![("one read".to_owned(), vec![whole.clone()])];
    if whole.len() < 20_000 {
        all.push(("bytes".into(), whole.iter().map(|b| vec![*b]).collect()));
    }
    for first in [0, 1] {
        let (head, tail) = events.split_at(first.min(events.len()));
        let mut pairs = head.to_vec();
        pairs.extend(tail.chunks(2).map(<[Vec<u8>]>::concat));
        all.push((format!("pairs from {first}"), pairs));
    }
    for back in [1, 2, 3] {
        // The end of each event comes with the next one.
        let (mut list, mut kept) = (Vec::new(), Vec::new());
        for event in events {
            let at = event.len().saturating_sub(back);
            list.push([&kept[..], &event[..at]].concat());
            kept = event[at..].to_vec();
        }
        list.push(kept);
        all.push((format!("{back} late"), list));
    }
    for seed in 0..3 {
        all.push((
            format!("random {seed}"),
            Split::Random(seed).chunks(std::slice::from_ref(&whole)),
        ));
    }
    all.retain(|(_, list)| !list.is_empty());
    for (_, list) in &mut all {
        list.retain(|chunk| !chunk.is_empty());
    }
    all
}

/// Whether a recorded stream has nothing wrong with it, by its name.
fn whole(id: &str) -> bool {
    let name = id.rsplit('/').next().unwrap();
    id.contains("/stream/") && ["clean", "tool", "two-calls"].iter().any(|c| name.starts_with(c))
}

/// Recorded streams that differ from each other, with what they need.
fn recorded(family: &str, op: Operation) -> Vec<(Case, Vec<u8>, Last)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../gw-golden/corpus");
    let name = format!("{op:?}").to_lowercase();
    let mut seen = BTreeSet::new();
    let mut all = Vec::new();
    let mut cases = load_all(&root, &format!("{family}/{name}/*")).unwrap();
    cases.sort_by_key(|case| !whole(&case.id)); // A repeated body keeps the name that counts.
    for case in cases {
        if !case.streams() {
            continue;
        }
        let [Reply::Answer { status: 200, chunks, end, .. }] = &case.replies()[..] else {
            continue;
        };
        let body = chunks.concat();
        let last = match end {
            End::Clean => Last::Clean,
            End::Cut => Last::Cut,
            End::Idle => Last::Idle,
        };
        if !body.is_empty() && seen.insert((body.clone(), format!("{last:?}"))) {
            all.push((case, body, last));
        }
    }
    all
}

#[test]
fn the_network_decides_nothing() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    let only = std::env::var("P13_ONLY").unwrap_or_default();
    let (mut runs, mut streams, mut charged) = (0, 0, 0);
    let mut wrong: BTreeMap<String, (usize, usize, String)> = BTreeMap::new();
    for pair in PAIRS {
        let aws = pair.0 == "bedrock";
        let mut bases = 0;
        for (case, body, last) in recorded(pair.0, pair.2) {
            let events = events(&body, aws);
            // Every recorded stream runs as it is. The whole ones are damaged too.
            let base = matches!(last, Last::Clean) && whole(&case.id);
            bases += usize::from(base);
            let mut variants = damaged(&events, aws);
            if !base {
                variants.truncate(1);
            }
            let layers: &[Layer] = match pair.2 {
                Operation::Chat => &[
                    Layer::Plain,
                    Layer::Checked(true),
                    Layer::Checked(false),
                    Layer::Messages(false),
                    Layer::Messages(true),
                    Layer::Google,
                ],
                Operation::Messages => &[Layer::Plain, Layer::Checked(true), Layer::Checked(false)],
                _ => &[Layer::Plain],
            };
            for (what, events) in variants {
                if !only.is_empty() && !format!("{} {what}", case.id).contains(&only) {
                    continue;
                }
                for (layer, tools) in
                    layers.iter().flat_map(|layer| [(layer, true), (layer, false)])
                {
                    // Without tools in the request the reply contract holds the start back, and
                    // then releases several events at once.
                    let contract = ["openai", "openai_compatible"].contains(&pair.0);
                    let text = ["cohere", "anthropic_compatible"].contains(&pair.0)
                        || pair.2 == Operation::Responses
                        || *layer == Layer::Checked(false);
                    if tools && text || !tools && !text && !contract {
                        continue;
                    }
                    let stream = Stream { pair, layer: *layer, tools, last: last.clone() };
                    let wanted = runtime.block_on(run(&stream, events.clone()));
                    streams += 1;
                    let converted = !matches!(layer, Layer::Plain | Layer::Checked(_));
                    if converted && (what == "nope before 0" || what.starts_with("nope for all")) {
                        let id = &case.id;
                        assert_eq!(wanted.rows[0].1, None, "{id}, {what}, {layer:?}: {wanted:?}");
                    }
                    charged += usize::from(wanted.rows.iter().any(|row| row.1.is_some()));
                    for (cut, chunks) in cuts(&events) {
                        let got = runtime.block_on(run(&stream, chunks));
                        runs += 1;
                        if got != wanted {
                            let money = got.rows != wanted.rows;
                            let key = format!("{}/{:?} {layer:?}", pair.0, pair.2);
                            let entry = wrong.entry(key).or_insert_with(|| {
                                let id = &case.id;
                                (0, 0, format!("{id}, {what}, {cut}:\n{got:?}\nwanted\n{wanted:?}"))
                            });
                            entry.0 += 1;
                            entry.1 += usize::from(money);
                        }
                    }
                }
            }
        }
        assert!(bases > 0 || !only.is_empty(), "no whole stream of {pair:?} was damaged");
    }
    println!("{streams} streams in {runs} cuts, {charged} charged");
    for (key, (count, money, example)) in &wrong {
        println!("{key}: {count} differ, {money} in money. {example}\n");
    }
    assert!(charged > 0 && wrong.is_empty(), "the network decided");
}

const TEXT: &str = "data: {\"id\":\"a\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"a\"},\"finish_reason\":null}]}\n\n";
const STOP: &str =
    "data: {\"id\":\"a\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
const USAGE: &str = "data: {\"id\":\"a\",\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":5,\"total_tokens\":10}}\n\n";
const DONE: &str = "data: [DONE]\n\n";

/// What the amounts have to be, not only that they agree.
#[test]
fn usage_counts_by_its_place() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    let ours = std::str::from_utf8(REFUSED).unwrap();
    let nonsense = "data: nope\n\n";
    let with = |filler: &str, count: usize| {
        let mut list = vec![TEXT, ours];
        list.extend(vec![filler; count]);
        list.extend([STOP, USAGE, DONE]);
        list.into_iter().map(str::to_owned).collect::<Vec<String>>()
    };
    let plain = |list: &[&str]| list.iter().map(|e| (*e).to_owned()).collect::<Vec<String>>();
    let big = format!(": {}\n\n", "x".repeat(20_000));
    let converted = [Layer::Messages(false), Layer::Messages(true), Layer::Google];
    let checked = [Layer::Checked(true)];
    let all = [&converted[..], &checked].concat();
    let cases: [(&str, Vec<String>, &[Layer], bool); 13] = [
        ("nothing wrong", plain(&[TEXT, STOP, USAGE, DONE]), &all, true),
        ("after nonsense", plain(&[TEXT, nonsense, STOP, USAGE, DONE]), &converted, false),
        ("before nonsense", plain(&[TEXT, STOP, USAGE, nonsense, DONE]), &converted, true),
        ("soon after our refusal", with(": x\n\n", 120), &all, true),
        ("long after our refusal", with(": x\n\n", 140), &all, false),
        ("60 kB after our refusal", with(&big, 3), &all, true),
        ("80 kB after our refusal", with(&big, 4), &all, false),
        ("nonsense first", plain(&[nonsense, STOP, USAGE, DONE]), &converted, false),
        ("nonsense first, no finish", plain(&[nonsense, USAGE, DONE]), &converted, false),
        ("nonsense first, no end", plain(&[nonsense, USAGE]), &converted, false),
        ("nonsense after held usage", plain(&[USAGE, nonsense, DONE]), &converted, true),
        ("only passed on", plain(&[nonsense, TEXT, STOP, USAGE, DONE]), &[Layer::Plain], true),
        // The check of tool calls reads JSON itself, and what it refuses is refused by us.
        ("nonsense for a check", plain(&[TEXT, nonsense, STOP, USAGE, DONE]), &checked, true),
    ];
    for (what, list, layers, charge) in cases {
        let events: Vec<Vec<u8>> = list.into_iter().map(String::into_bytes).collect();
        for (layer, tools) in layers.iter().flat_map(|layer| [(layer, true), (layer, false)]) {
            let stream = Stream {
                pair: ("openai", "gpt-4o-mini", Operation::Chat),
                layer: *layer,
                tools,
                last: Last::Clean,
            };
            let mut all = cuts(&events);
            all.push(("events".to_owned(), events.clone()));
            for (cut, chunks) in all {
                let got = runtime.block_on(run(&stream, chunks));
                let charged = got.rows[0].1;
                assert_eq!(
                    charged,
                    charge.then_some(90),
                    "{what}, {layer:?} {tools}, {cut}: {got:?}"
                );
            }
        }
    }
}
