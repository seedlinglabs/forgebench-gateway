//! A Chat request to a `generateContent` request.
//!
//! Adapted from LiteLLM, see NOTICE. No media is fetched and nothing is cached implicitly.

mod history;
mod schema;

use crate::json::{Bad, J, Members, R, find, obj, only, pop, s, set};
pub(crate) use history::replay;

const GEMMA_2: [&str; 2] = ["gemini-gemma-2-27b-it", "gemini-gemma-2-9b-it"];
/// Aliases that LiteLLM treats as Gemini 3 on the wire.
const LATEST: [&str; 3] = ["gemini-flash-latest", "gemini-flash-lite-latest", "gemini-pro-latest"];
const ROBOTICS: &str = "gemini-robotics-er-2-preview";

const COMMON: [&str; 5] = ["model", "messages", "stream", "stream_options", "stop"];
/// Client option and its name in `generationConfig`.
const GENERATION: [(&str, &str); 11] = [
    ("temperature", "temperature"),
    ("top_p", "top_p"),
    ("top_k", "top_k"),
    ("seed", "seed"),
    ("max_tokens", "max_output_tokens"),
    ("max_completion_tokens", "max_output_tokens"),
    ("n", "candidate_count"),
    ("logprobs", "responseLogprobs"),
    ("top_logprobs", "logprobs"),
    ("frequency_penalty", "frequency_penalty"),
    ("presence_penalty", "presence_penalty"),
];
const OTHERS: [&str; 6] = [
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "response_format",
    "reasoning_effort",
    "service_tier",
];

/// The catalog lists these with a response schema, and LiteLLM sends it as it is. It converts
/// schemas for the latest aliases, so those are refused.
const SCHEMA_MODELS: [&str; 14] = [
    "gemini-2.5-flash",
    "gemini-2.5-flash-lite",
    "gemini-2.5-pro",
    "gemini-3-flash-preview",
    "gemini-3.1-flash-lite",
    "gemini-3.1-flash-lite-preview",
    "gemini-3.1-pro-preview",
    "gemini-3.1-pro-preview-customtools",
    "gemini-3.5-flash",
    "gemini-3.5-flash-lite",
    "gemini-3.6-flash",
    "gemini-3.7-flash",
    "gemini-3.8-flash",
    "gemini-3.8-flash-cyber",
];

/// Models with the wire rules of Gemini 3.
pub(crate) fn modern(model: &str) -> bool {
    model.starts_with("gemini-3") || LATEST.contains(&model) || GEMMA_2.contains(&model)
}

/// `gemini-2.5-…`, `gemini-3-…` or `gemini-3.N-…`.
pub(crate) fn numbered(model: &str) -> bool {
    let rest = |text: &str| {
        text.strip_prefix('-').is_some_and(|name| {
            name.starts_with(|c: char| c.is_ascii_alphanumeric())
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        })
    };
    if let Some(text) = model.strip_prefix("gemini-2.5") {
        return rest(text);
    }
    let Some(text) = model.strip_prefix("gemini-3") else { return false };
    let minor =
        text.strip_prefix('.').map(|text| text.trim_start_matches(|c: char| c.is_ascii_digit()));
    match minor {
        Some(after) => after.len() + 1 < text.len() && rest(after),
        None => rest(text),
    }
}

/// Models with an address on the Gemini Developer API.
pub(crate) fn developer(model: &str) -> bool {
    model == ROBOTICS || LATEST.contains(&model) || GEMMA_2.contains(&model) || numbered(model)
}

fn allowed(name: &str) -> bool {
    COMMON.contains(&name) || OTHERS.contains(&name) || GENERATION.iter().any(|(n, _)| *n == name)
}

/// The provider's body. The error is the message for the client.
///
/// `body` has no null options any more and its messages went through [`replay`].
/// `len` is the size of the client's body, close to that of the result.
pub(crate) fn encode(
    body: &mut Members<'_>,
    model: &str,
    stream: bool,
    len: usize,
) -> Result<String, &'static str> {
    if !body.iter().all(|(name, _)| allowed(name.raw())) {
        return Err("Unsupported Gemini request fields");
    }
    if let Some(options) = find(body, "stream_options") {
        let good = stream
            && match options {
                J::Obj(members) => {
                    only(members, &["include_usage"])
                        && members.iter().all(|(_, value)| matches!(value, J::Bool(_)))
                }
                _ => false,
            };
        if !good {
            return Err("Unsupported Gemini stream options");
        }
    }
    let many = match find(body, "tools") {
        None => Some(false),
        Some(J::Arr(tools)) => Some(tools.len() > 1),
        Some(_) => None,
    };
    let good = match find(body, "parallel_tool_calls") {
        None | Some(J::Bool(true)) => many.is_some(),
        Some(J::Bool(false)) => many == Some(false),
        Some(_) => false,
    };
    if !good {
        return Err("Unsupported Gemini tool options");
    }
    if find(body, "max_tokens").is_some() && find(body, "max_completion_tokens").is_some() {
        return Err("Conflicting token limits");
    }
    let model = model.rsplit('/').next().unwrap_or_default();
    let mut out = String::new();
    request(body, model)
        .and_then(|request| {
            out.reserve(len + 256);
            request.write(&mut out)
        })
        .map_err(|Bad| "Invalid or unsupported Gemini chat request")?;
    Ok(out)
}

/// Which options a model takes.
fn check(body: &Members<'_>, model: &str) -> R<()> {
    let names = |list: &[&str]| only(body, list);
    let good = if GEMMA_2.contains(&model) {
        names(&[
            "model",
            "messages",
            "stream",
            "stream_options",
            "temperature",
            "top_p",
            "top_k",
            "max_tokens",
            "max_completion_tokens",
            "stop",
        ])
    } else if model == ROBOTICS {
        names(&[
            "model",
            "messages",
            "stream",
            "stream_options",
            "max_tokens",
            "temperature",
            "top_p",
        ])
    } else if LATEST.contains(&model) {
        // Refused rather than silently dropped. Replies have no log probabilities.
        let unsupported = [
            "frequency_penalty",
            "presence_penalty",
            "parallel_tool_calls",
            "logprobs",
            "top_logprobs",
        ];
        !unsupported.iter().any(|name| find(body, name).is_some())
            && match find(body, "reasoning_effort") {
                Some(J::Obj(effort)) => effort.len() == 1 && only(effort, &["effort"]),
                _ => true,
            }
    } else {
        ["gemini-2.5-", "gemini-3-", "gemini-3."].iter().any(|start| model.starts_with(start))
    };
    if good { Ok(()) } else { Err(Bad) }
}

fn thinking<'a>(effort: &J<'_>, model: &str, modern: bool) -> R<J<'a>> {
    let effort = if let J::Obj(_) = effort { effort.at("effort")? } else { effort };
    let effort = effort.str()?.decode();
    let least = if model.contains("flash-lite") {
        "512"
    } else if model.contains("flash") {
        "1"
    } else {
        "128"
    };
    let (budget, level) = match &*effort {
        "none" | "disable" => ("0", None),
        "minimal" => (least, None),
        "low" => ("1024", Some("low")),
        "medium" => ("2048", Some("medium")),
        "high" => ("4096", Some("high")),
        _ => return Err(Bad),
    };
    let first = if modern {
        let least = if model.contains("flash") { "minimal" } else { "low" };
        ("thinkingLevel", s(level.unwrap_or(least)))
    } else {
        ("thinkingBudget", J::Num(budget.into()))
    };
    Ok(obj([first, ("includeThoughts", J::Bool(budget != "0"))]))
}

/// Function tools only. LiteLLM's mapping of Google's own tools can't be reached from here.
fn tools<'a>(tools: &J<'a>) -> R<J<'a>> {
    let mut declarations = Vec::new();
    for tool in tools.arr()? {
        if !tool.get("type")?.is_some_and(|kind| kind.is("function"))
            || !tool.at("function")?.at("name")?.truthy()
        {
            return Err(Bad);
        }
        let mut function = tool.at("function")?.clone();
        schema::strip(&mut function);
        let J::Obj(function) = &mut function else { return Err(Bad) };
        let mut declaration = obj([("name", pop(function, "name").ok_or(Bad)?)]);
        let present = |value: &J<'a>| !matches!(value, J::Null);
        if let Some(text) = pop(function, "description").filter(present) {
            declaration.put("description", text);
        }
        if let Some(parameters) = pop(function, "parameters").filter(present) {
            let parameters = match parameters {
                J::Obj(_) => schema::convert(parameters)?,
                J::Str(text) if text.is_empty() => obj([("type", s("object"))]),
                other => other,
            };
            declaration.put("parameters", parameters);
        }
        declarations.push(declaration);
    }
    Ok(J::Arr(vec![obj([("function_declarations", J::Arr(declarations))])]))
}

fn tool_choice<'a>(choice: &J<'a>) -> R<J<'a>> {
    let calling = match choice {
        J::Obj(_) if choice.get("type")?.is_some_and(|kind| kind.is("function")) => {
            let name = choice.at("function")?.at("name")?.clone();
            obj([("mode", s("ANY")), ("allowed_function_names", J::Arr(vec![name]))])
        }
        _ => {
            let mode = match &*choice.str()?.decode() {
                "auto" => "AUTO",
                "none" => "NONE",
                "required" => "ANY",
                _ => return Err(Bad),
            };
            obj([("mode", s(mode))])
        }
    };
    Ok(obj([("functionCallingConfig", calling)]))
}

fn request<'a>(body: &mut Members<'a>, model: &str) -> R<J<'a>> {
    let exactly = |format: &J<'_>, kind: &str| match format {
        J::Obj(members) => members.len() == 1 && find(members, "type").is_some_and(|k| k.is(kind)),
        _ => false,
    };
    body.retain(|(key, value)| match value {
        J::Null => false,
        format => key.raw() != "response_format" || !exactly(format, "text"),
    });
    let body = &*body;
    check(body, model)?;
    let modern = modern(model);
    let messages = find(body, "messages").ok_or(Bad)?;
    let mut data = history::convert(messages, modern, GEMMA_2.contains(&model))?;

    let mut config = Members::new();
    let no_penalties = modern || model == "gemini-2.5-pro-preview-06-05";
    for (key, value) in body {
        if no_penalties && matches!(key.raw(), "frequency_penalty" | "presence_penalty") {
            continue;
        }
        if let Some((_, name)) = GENERATION.iter().find(|(name, _)| *name == key.raw()) {
            set(&mut config, name, value.clone());
        }
    }
    if modern && find(&config, "temperature").is_none() {
        set(&mut config, "temperature", J::Num("1.0".into()));
    }
    match find(body, "stop") {
        None => {}
        Some(J::Str(stop)) => {
            set(&mut config, "stop_sequences", J::Arr(vec![J::Str(stop.clone())]));
        }
        Some(stop @ J::Arr(_)) => set(&mut config, "stop_sequences", stop.clone()),
        Some(_) => return Err(Bad),
    }
    if let Some(effort) = find(body, "reasoning_effort") {
        set(&mut config, "thinkingConfig", thinking(effort, model, modern)?);
    }
    if let Some(format) = find(body, "response_format") {
        if !exactly(format, "json_object") {
            if !SCHEMA_MODELS.contains(&model) {
                return Err(Bad);
            }
            set(&mut config, "response_json_schema", schema::closed(format)?.clone());
        }
        set(&mut config, "response_mime_type", s("application/json"));
    }
    if !config.is_empty() {
        set(&mut data, "generationConfig", J::Obj(config));
    }
    if let Some(tier) = find(body, "service_tier") {
        if !tier.is("default") {
            return Err(Bad);
        }
        set(&mut data, "serviceTier", s("standard"));
    }
    if let Some(list) = find(body, "tools").filter(|tools| tools.truthy()) {
        set(&mut data, "tools", tools(list)?);
    }
    if let Some(choice) = find(body, "tool_choice") {
        set(&mut data, "toolConfig", tool_choice(choice)?);
    }
    Ok(J::Obj(data))
}

/// What discovery shows for a model: every option that changes the request or its handling.
pub(crate) fn options(model: &str) -> &'static [&'static str] {
    if GEMMA_2.contains(&model) {
        &OPTIONS_GEMMA
    } else if model == ROBOTICS {
        &OPTIONS_ROBOTICS
    } else if modern(model) || model == "gemini-2.5-pro-preview-06-05" {
        &OPTIONS_MODERN
    } else {
        &OPTIONS_ALL
    }
}

// Checked against Python in tests/python.rs.
const OPTIONS_GEMMA: [&str; 7] =
    ["max_completion_tokens", "max_tokens", "stop", "stream", "temperature", "top_k", "top_p"];
const OPTIONS_ROBOTICS: [&str; 4] = ["max_tokens", "stream", "temperature", "top_p"];
const OPTIONS_MODERN: [&str; 13] = [
    "max_completion_tokens",
    "max_tokens",
    "n",
    "reasoning_effort",
    "response_format",
    "seed",
    "stop",
    "stream",
    "temperature",
    "tool_choice",
    "tools",
    "top_k",
    "top_p",
];
const OPTIONS_ALL: [&str; 15] = [
    "frequency_penalty",
    "max_completion_tokens",
    "max_tokens",
    "n",
    "presence_penalty",
    "reasoning_effort",
    "response_format",
    "seed",
    "stop",
    "stream",
    "temperature",
    "tool_choice",
    "tools",
    "top_k",
    "top_p",
];
