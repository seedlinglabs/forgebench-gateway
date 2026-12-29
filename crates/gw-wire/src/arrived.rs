//! Reads what a provider has sent so far, in its own format, for a stream that nobody waits for
//! any more.
//!
//! [`UsageObserver`](crate::observe::UsageObserver) decides what is proven. This one never proves
//! anything: it names the output that arrived and the counters the provider gave on the way, so
//! that an interrupted reply can be charged for its part. It reads the raw stream, because
//! translators and checks hold back or drop some of it.

use crate::aws::{Header, Messages};
use crate::scan::{Want, project, some};
use crate::sse::SseEvents;
use crate::usage::{cache_split, writes_add_up};
use gw_types::{Family, Operation, Value};

/// One thing that a provider's event says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Seen<'a> {
    /// A piece of text, a tool's name or its arguments.
    Text(&'a str),
    /// A piece of reasoning, or of its summary.
    Thought(&'a str),
    /// The model began to reason. Its text may stay hidden.
    Thinks,
    /// Characters of the encrypted copy of the reasoning, which ends it. The only sign of its
    /// size if the text stays hidden.
    Sealed(u64),
    /// The event carried output, whatever its text was. After its texts.
    Output,
    /// All input tokens, cached ones included, as the provider counted them.
    Input(u64),
    /// The parts of the input that were read from a cache and written to one, and the written part
    /// that is kept longer. After [`Input`](Self::Input).
    Cache {
        /// `None` if the provider said nothing about it. The same for the others.
        read: Option<u64>,
        /// All that was written.
        written: Option<u64>,
        /// Kept for an hour or 12 hours.
        long: Option<u64>,
    },
    /// Output tokens so far. The provider counts from the start each time.
    Total(u64),
    /// An output count that was sent before the output, so it can't cover it.
    Opening(u64),
    /// The provider began a web search that it charges for, or, if false, one before turned out
    /// to be free.
    Search(bool),
    /// Characters of text that a search brought in. The model reads it as input.
    Found(u64),
    /// The provider reported an error in the stream.
    Failed,
}

const EVENT: Want = Want::Of(&[
    ("type", Want::Leaf),
    ("error", Want::Stub),
    ("delta", Want::All),
    ("usage", Want::All),
    ("message", Want::Of(&[("usage", Want::All)])),
    (
        "content_block",
        Want::Of(&[
            ("type", Want::Leaf),
            ("name", Want::Leaf),
            ("text", Want::Leaf),
            ("data", Want::Leaf),
            ("content", Want::All),
        ]),
    ),
    ("choices", Want::Each(&Want::Of(&[("delta", Want::All), ("text", Want::Leaf)]))),
    ("candidates", Want::Each(&Want::Of(&[("content", Want::All)]))),
    ("usageMetadata", Want::All),
    ("response", Want::Of(&[("usage", Want::All)])),
    (
        "item",
        Want::Of(&[
            ("type", Want::Leaf),
            ("name", Want::Leaf),
            ("encrypted_content", Want::Leaf),
            ("action", Want::Of(&[("type", Want::Leaf)])),
        ]),
    ),
    // Bedrock Converse.
    ("start", Want::All),
]);

/// Members of a delta that aren't output, or that repeat another member.
const NOT_OUTPUT: [&str; 23] = [
    "type",
    "role",
    "id",
    "index",
    "call_id",
    "toolUseId",
    "tool_call_id",
    "signature",
    "thoughtSignature",
    "encrypted_content",
    "encrypted_index",
    "redactedContent",
    "data",
    "obfuscation",
    "logprobs",
    "annotations",
    "citation",
    "citations",
    "finish_reason",
    "stop_reason",
    "stop_sequence",
    "reasoning_details",
    "usage",
];

enum Wire {
    Lines(SseEvents),
    Messages(Messages),
}

/// Follows one raw stream. Give it every byte.
pub struct Arrived {
    wire: Wire,
}

impl std::fmt::Debug for Arrived {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Arrived(..)")
    }
}

impl Arrived {
    /// For a stream of this kind.
    pub fn new(op: Operation, family: Family) -> Self {
        let binary = op == Operation::Chat && family.0 == "bedrock";
        let wire =
            if binary { Wire::Messages(Messages::new()) } else { Wire::Lines(SseEvents::new()) };
        Self { wire }
    }

    /// Read on, cut anywhere. What makes no sense is skipped: the translator judges it.
    pub fn feed(&mut self, chunk: &[u8], mut each: impl FnMut(Seen<'_>)) {
        match &mut self.wire {
            Wire::Lines(events) => {
                let fed = events.feed(chunk, |frame| {
                    if let Some(data) = frame.data().filter(|data| !data.is_empty()) {
                        read(&data, &mut each);
                    }
                });
                if fed.is_err() {
                    each(Seen::Failed);
                }
            }
            Wire::Messages(messages) => {
                let fed = messages.feed(chunk, |message| {
                    if message.header(":message-type") == Some(Header::Text("event")) {
                        read(message.payload, &mut each);
                    } else {
                        each(Seen::Failed);
                    }
                    true
                });
                if fed.is_err() {
                    each(Seen::Failed);
                }
            }
        }
    }
}

fn read(data: &[u8], each: &mut impl FnMut(Seen<'_>)) {
    let Some(event) = project(data, &EVENT) else { return };
    let kind = event.get("type").and_then(Value::as_str).unwrap_or_default();
    if matches!(kind, "error" | "response.failed") || some(event.get("error")).is_some() {
        each(Seen::Failed);
    }
    let leaf = |outer: &str, name: &str| {
        event.get(outer).and_then(|v| v.get(name)).and_then(Value::as_str).unwrap_or_default()
    };
    let delta = leaf("delta", "type");
    let (block, item) = (leaf("content_block", "type"), leaf("item", "type"));
    let begins = kind == "content_block_start" && block.ends_with("thinking")
        || kind == "response.output_item.added" && item == "reasoning";
    if begins {
        each(Seen::Thinks);
    }
    let sealed = match kind {
        "content_block_start" => leaf("content_block", "data"),
        "content_block_delta" => leaf("delta", "signature"),
        "response.output_item.done" if item == "reasoning" => leaf("item", "encrypted_content"),
        _ => "",
    };
    let reasons = delta == "thinking_delta" || kind.contains("reasoning");
    let mut output = false;
    let mut say = |value: Option<&Value>| {
        if let Some(value) = value {
            walk(value, reasons, &mut |text, thought| {
                output = true;
                each(if thought { Seen::Thought(text) } else { Seen::Text(text) });
            });
        }
    };
    let list = |name: &str| event.get(name).and_then(Value::as_array).unwrap_or_default();
    match event.get("delta") {
        // Responses. Spoken output comes as base64 and isn't text.
        Some(Value::String(_)) if kind.contains("audio.delta") => {}
        delta => say(delta),
    }
    // The name of a tool. Its arguments follow as deltas.
    let named = |name: &str| event.get(name).and_then(|v| v.get("name"));
    if kind == "content_block_start" {
        say(named("content_block"));
        say(event.get("content_block").and_then(|block| block.get("text")));
    } else if kind == "response.output_item.added" {
        say(named("item"));
    }
    say(event.get("start"));
    for choice in list("choices") {
        say(choice.get("delta"));
        say(choice.get("text"));
    }
    for candidate in list("candidates") {
        say(candidate.get("content"));
    }
    // A thought without its text is output too.
    if output || matches!(delta, "thinking_delta" | "signature_delta") {
        each(Seen::Output);
    }
    if !sealed.is_empty() {
        each(Seen::Sealed(sealed.len() as u64));
    }
    searches(&event, kind, block, item, each);
    usage(&event, kind, each);
}

/// A search is paid once it began, unless it failed or only opened a page.
fn searches(event: &Value, kind: &str, block: &str, item: &str, each: &mut impl FnMut(Seen<'_>)) {
    let content = event.get("content_block");
    match kind {
        "content_block_start" if block == "server_tool_use" => {
            let name = content.and_then(|block| block.get("name")).and_then(Value::as_str);
            if name == Some("web_search") {
                each(Seen::Search(true));
            }
        }
        "content_block_start" if block == "web_search_tool_result" => {
            match content.and_then(|block| block.get("content")) {
                Some(Value::Array(pages)) => {
                    let text = |page: &Value, name| {
                        page.get(name).and_then(Value::as_str).map_or(0, str::len) as u64
                    };
                    let names = ["encrypted_content", "title", "url"];
                    let page = |page| names.iter().map(|name| text(page, name)).sum::<u64>();
                    each(Seen::Found(pages.iter().map(page).sum()));
                }
                _ => each(Seen::Search(false)),
            }
        }
        "response.output_item.added" if item == "web_search_call" => each(Seen::Search(true)),
        "response.output_item.done" if item == "web_search_call" => {
            if event.get("item").is_some_and(|item| !crate::searches::is_paid(item)) {
                each(Seen::Search(false));
            }
        }
        _ => {}
    }
}

/// Every string below `value` that the model wrote, and whether it is reasoning. Structured
/// arguments count with their names.
fn walk(value: &Value, thought: bool, each: &mut impl FnMut(&str, bool)) {
    match value {
        Value::String(text) if !text.is_empty() => each(text, thought),
        Value::Array(items) => items.iter().for_each(|item| walk(item, thought, each)),
        Value::Object(members) => {
            for (name, value) in members {
                let name = name.as_str();
                if matches!(name, "args" | "arguments") && value.as_object().is_some() {
                    structured(value, &mut |text| each(text, thought));
                } else if !NOT_OUTPUT.contains(&name) {
                    walk(value, thought || name.starts_with("reasoning"), each);
                }
            }
        }
        _ => {}
    }
}

/// Arguments that come as JSON and not as its text. Nothing in there is a name of the format.
fn structured(value: &Value, each: &mut impl FnMut(&str)) {
    match value {
        Value::String(text) => each(text),
        Value::Number(number) => each(number.as_str()),
        Value::Bool(_) | Value::Null => each("true"),
        Value::Array(items) => items.iter().for_each(|item| structured(item, each)),
        Value::Object(members) => {
            for (name, value) in members {
                each(name);
                each("\":\"");
                structured(value, each);
            }
        }
    }
}

/// The provider's own counters, if this event has any.
fn usage(event: &Value, kind: &str, each: &mut impl FnMut(Seen<'_>)) {
    let start = kind == "message_start";
    let inner = |name: &str| event.get(name).and_then(|v| v.get("usage"));
    let found = [
        event.get("usage"),
        inner("message"),
        inner("response"),
        inner("delta"),
        event.get("usageMetadata"),
    ];
    let Some(usage) = found.into_iter().flatten().find(|usage| usage.as_object().is_some()) else {
        return;
    };
    // Cohere has the counters one level lower.
    let usage = usage.get("tokens").filter(|v| v.as_object().is_some()).unwrap_or(usage);
    let count = |name: &str| usage.get(name).and_then(Value::as_u64);
    let sum = |first: &str, others: &[&str]| {
        others.iter().filter_map(|name| count(name)).try_fold(count(first)?, u64::checked_add)
    };
    let input = sum("prompt_tokens", &[])
        .or_else(|| {
            sum("input_tokens", &["cache_read_input_tokens", "cache_creation_input_tokens"])
        })
        .or_else(|| sum("promptTokenCount", &["toolUsePromptTokenCount"]))
        .or_else(|| sum("inputTokens", &["cacheReadInputTokens", "cacheWriteInputTokens"]));
    let output = sum("completion_tokens", &[])
        .or_else(|| sum("output_tokens", &[]))
        .or_else(|| sum("outputTokens", &[]))
        .or_else(|| match (count("candidatesTokenCount"), count("thoughtsTokenCount")) {
            (None, None) => None,
            (text, thoughts) => text.unwrap_or(0).checked_add(thoughts.unwrap_or(0)),
        });
    // A zero says that nothing was counted yet.
    if let Some(input) = input.filter(|n| *n > 0) {
        each(Seen::Input(input));
        let within = |name: &str, key: &str| {
            usage.get(name).and_then(|details| details.get(key)).and_then(Value::as_u64)
        };
        let openai = ["input_tokens_details", "prompt_tokens_details"];
        let details = |key: &str| openai.iter().find_map(|name| within(name, key));
        let read = count("cache_read_input_tokens").or_else(|| details("cached_tokens"));
        let written = count("cache_creation_input_tokens").max(details("cache_write_tokens"));
        let long = within("cache_creation", "ephemeral_1h_input_tokens").or_else(|| {
            openai.iter().find_map(|name| {
                let split = usage.get(name)?.get("cache_write_tokens_details")?;
                split.get("ttl_12h_tokens")?.as_u64()
            })
        });
        // As in a complete reply: counts that contradict each other earn no lower price.
        let fits = cache_split(usage).is_some()
            && openai.iter().all(|name| writes_add_up(usage.get(name), Some(input)));
        if fits && read.or(written).is_some() {
            each(Seen::Cache { read, written, long });
        }
    }
    if let Some(output) = output.filter(|n| *n > 0) {
        each(if start { Seen::Opening(output) } else { Seen::Total(output) });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn seen(family: &'static str, op: Operation, stream: &str) -> (String, Vec<String>) {
        let run = |size: usize| {
            let (mut arrived, mut text, mut rest) =
                (Arrived::new(op, Family(family)), String::new(), Vec::new());
            for chunk in stream.as_bytes().chunks(size) {
                arrived.feed(chunk, |seen| match seen {
                    Seen::Text(more) | Seen::Thought(more) => text.push_str(more),
                    other => rest.push(format!("{other:?}")),
                });
            }
            (text, rest)
        };
        let whole = run(usize::MAX);
        assert_eq!(run(1), whole, "the network must have no say");
        whole
    }

    #[test]
    fn messages_text_thinking_and_arguments() {
        let (text, rest) = seen(
            "anthropic",
            Operation::Messages,
            concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5,\"cache_read_input_tokens\":100,\"cache_creation_input_tokens\":20,\"output_tokens\":1}}}\n\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Hm\"}}\n\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"\"}}\n\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"zzzz\"}}\n\n",
                "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu\",\"name\":\"Bash\",\"input\":{}}}\n\n",
                "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"a\\\":1\"}}\n\n",
                "data: {\"type\":\"ping\"}\n\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":44}}\n\n",
            ),
        );
        assert_eq!(text, "HmBash{\"a\":1");
        let output = "Output";
        assert_eq!(
            rest,
            [
                "Input(125)",
                "Cache { read: Some(100), written: Some(20), long: None }",
                "Opening(1)",
                "Thinks",
                output,
                output,
                output,
                "Sealed(4)",
                output,
                output,
                "Total(44)"
            ]
        );
    }

    #[test]
    fn chat_reasoning_tools_and_running_usage() {
        let (text, rest) = seen(
            "deepseek",
            Operation::Chat,
            concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}],\"usage\":null}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"so\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"x\",\"reasoning_details\":[{\"text\":\"x\"}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"f\",\"arguments\":\"{}\"}}]}}],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":3}}\n\n",
                "data: [DONE]\n\n",
            ),
        );
        assert_eq!(text, "soxf{}");
        assert_eq!(rest, ["Output", "Output", "Output", "Input(9)", "Total(3)"]);
    }

    #[test]
    fn responses_gemini_and_cohere() {
        let (text, rest) = seen(
            "openai",
            Operation::Responses,
            concat!(
                "data: {\"type\":\"response.created\",\"response\":{\"status\":\"in_progress\",\"usage\":null}}\n\n",
                "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"name\":\"shell\",\"arguments\":\"\"}}\n\n",
                "data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"{}\",\"obfuscation\":\"abc\"}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hi\",\"logprobs\":[]}\n\n",
                "data: {\"type\":\"response.output_text.done\",\"text\":\"Hi\"}\n\n",
                "data: {\"type\":\"response.failed\",\"response\":{\"usage\":{\"input_tokens\":7,\"output_tokens\":2}}}\n\n",
            ),
        );
        assert_eq!(text, "shell{}Hi");
        assert_eq!(rest, ["Output", "Output", "Output", "Failed", "Input(7)", "Total(2)"]);
        let (text, rest) = seen(
            "gemini",
            Operation::Chat,
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hi\",\"thoughtSignature\":\"zz\"},{\"functionCall\":{\"name\":\"f\",\"args\":{\"id\":7}}}]}}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":2,\"thoughtsTokenCount\":30,\"totalTokenCount\":37}}\n\n",
        );
        assert_eq!(text, "Hifid\":\"7");
        assert_eq!(rest, ["Output", "Input(5)", "Total(32)"]);
        let (text, rest) = seen(
            "cohere",
            Operation::Chat,
            "data: {\"type\":\"content-delta\",\"index\":0,\"delta\":{\"message\":{\"content\":{\"text\":\"Hi\"}}}}\n\ndata: {\"type\":\"message-end\",\"delta\":{\"finish_reason\":\"COMPLETE\",\"usage\":{\"tokens\":{\"input_tokens\":3,\"output_tokens\":4}}}}\n\n",
        );
        assert_eq!(text, "Hi");
        assert_eq!(rest, ["Output", "Input(3)", "Total(4)"]);
    }

    #[test]
    fn searches_begin_fail_and_open_pages() {
        let ran = "data: {\"type\":\"content_block_start\",\"content_block\":{\"type\":\"server_tool_use\",\"name\":\"web_search\"}}\n\n";
        let result = |content: &str| {
            format!(
                "data: {{\"type\":\"content_block_start\",\"content_block\":{{\"type\":\"web_search_tool_result\",\"content\":{content}}}}}\n\n"
            )
        };
        let stream = [
            ran,
            &result("[{\"encrypted_content\":\"abcd\",\"title\":\"ab\",\"url\":\"c\"}]"),
            ran,
            &result("{\"type\":\"web_search_tool_result_error\"}"),
        ]
        .concat();
        let (text, rest) = seen("anthropic", Operation::Messages, &stream);
        assert_eq!(text, "web_searchweb_search");
        let (began, output) = ("Search(true)", "Output");
        assert_eq!(rest, [output, began, "Found(7)", output, began, "Search(false)"]);
        let item = |kind: &str, more: &str| {
            format!(
                "data: {{\"type\":\"response.output_item.{kind}\",\"item\":{{\"type\":\"web_search_call\"{more}}}}}\n\n"
            )
        };
        let stream = [
            item("added", ""),
            item("done", ",\"action\":{\"type\":\"search\"}"),
            item("added", ""),
            item("done", ",\"action\":{\"type\":\"open_page\"}"),
        ]
        .concat();
        let (_, rest) = seen("openai", Operation::Responses, &stream);
        assert_eq!(rest, [began, began, "Search(false)"]);
    }

    #[test]
    fn cache_counts_that_contradict_each_other_are_left_out() {
        let split = |hour: u64| {
            format!(
                r#"{{"input_tokens":5,"cache_read_input_tokens":9,"cache_creation_input_tokens":20,"cache_creation":{{"ephemeral_5m_input_tokens":15,"ephemeral_1h_input_tokens":{hour}}}}}"#
            )
        };
        let details = |cached: u64, hours: u64| {
            format!(
                r#"{{"input_tokens":34,"input_tokens_details":{{"cached_tokens":{cached},"cache_write_tokens":20,"cache_write_tokens_details":{{"ttl_30m_tokens":15,"ttl_12h_tokens":{hours}}}}}}}"#
            )
        };
        for (usage, fits) in [
            (split(5), true),
            (split(4), false),
            (details(9, 5), true),
            (details(9, 6), false),
            (details(15, 5), false),
        ] {
            let stream = format!("data: {{\"type\":\"x\",\"usage\":{usage}}}\n\n");
            let (_, rest) = seen("anthropic", Operation::Messages, &stream);
            let cache = "Cache { read: Some(9), written: Some(20), long: Some(5) }";
            let wanted = if fits { vec!["Input(34)", cache] } else { vec!["Input(34)"] };
            assert_eq!(rest, wanted, "{usage}");
        }
    }

    #[test]
    fn errors_and_nonsense() {
        let (text, rest) = seen(
            "anthropic",
            Operation::Messages,
            "data: {broken\n\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\"}}\n\n",
        );
        assert_eq!((text.as_str(), rest), ("", vec!["Failed".to_owned()]));
    }
}
