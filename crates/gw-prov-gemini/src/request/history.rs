//! Chat messages to Gemini `contents`, with thought signatures.

use crate::json::{Bad, J, Members, ParseError, R, Str, obj, only, parse, s};
use std::collections::HashMap;

/// Gemini 3 wants a signature on the first call of a turn. This one tells it to skip the check.
const PLACEHOLDER: &str = "c2tpcF90aG91Z2h0X3NpZ25hdHVyZV92YWxpZGF0b3I=";
/// Our replies can carry a signature inside the call ID.
const MARK: &str = "__thought__";

const MESSAGE_FIELDS: [&str; 9] = [
    "role",
    "content",
    "name",
    "tool_call_id",
    "tool_calls",
    "images",
    "reasoning_content",
    "thinking_blocks",
    "provider_specific_fields",
];

/// Python's `replay_message`: drop what SDKs add to an assistant reply. True if anything changed.
pub(crate) fn replay(messages: &mut [J<'_>]) -> bool {
    let mut changed = false;
    for message in messages {
        let J::Obj(members) = message else { continue };
        if !crate::json::find(members, "role").is_some_and(|role| role.is("assistant")) {
            continue;
        }
        let before = members.len();
        members.retain(|(key, value)| match (key.raw(), value) {
            ("parsed", _) => false,
            ("refusal" | "annotations" | "audio" | "function_call" | "tool_calls", J::Null) => {
                false
            }
            ("annotations", J::Arr(items)) => !items.is_empty(),
            _ => true,
        });
        changed |= members.len() != before;
        let Some(J::Arr(calls)) = crate::json::find_mut(members, "tool_calls") else { continue };
        for (at, call) in calls.iter_mut().enumerate() {
            let J::Obj(call) = call else { continue };
            let before = call.len();
            call.retain(|(key, value)| {
                key.raw() != "index"
                    || value.int().map(|n| n.parse::<usize>().ok().or((n == "-0").then_some(0)))
                        != Some(Some(at))
            });
            changed |= call.len() != before;
            if let Some(J::Obj(function)) = crate::json::find_mut(call, "function") {
                let before = function.len();
                function.retain(|(key, _)| key.raw() != "parsed_arguments");
                changed |= function.len() != before;
            }
        }
    }
    changed
}

/// The texts of a message that holds only text.
fn texts<'a>(content: &J<'a>) -> R<Vec<Str<'a>>> {
    if let J::Str(text) = content {
        return Ok(vec![text.clone()]);
    }
    let text = |item: &J<'a>| {
        let members = item.members()?;
        let good = item.at("type")?.is("text") && only(members, &["type", "text"]);
        if good { Ok(item.at("text")?.str()?.clone()) } else { Err(Bad) }
    };
    content.arr()?.iter().map(text).collect()
}

fn joined<'a>(content: &J<'a>) -> R<Str<'a>> {
    let mut texts = texts(content)?;
    match texts.len() {
        1 => texts.pop().ok_or(Bad),
        _ => Ok(Str::concat(&texts)),
    }
}

/// The JSON object a text holds, if it holds one. Errors only where Python gives up.
fn object_in(text: &str) -> R<Option<J<'static>>> {
    if !text.trim_start_matches([' ', '\t', '\n', '\r']).starts_with('{') {
        return Ok(None);
    }
    match parse(text) {
        Ok(value) => Ok(Some(value.into_owned())),
        Err(ParseError::Syntax) => Ok(None),
        Err(ParseError::Depth) => Err(Bad),
    }
}

/// One Gemini turn while it is built.
#[derive(Default)]
struct Turn<'a> {
    parts: Vec<J<'a>>,
    /// Digest and place of every call, to find repeated ones without comparing all pairs.
    calls: HashMap<u64, Vec<usize>>,
}

impl<'a> Turn<'a> {
    fn call(&mut self, invoke: J<'a>, signature: Option<J<'a>>) {
        let places = self.calls.entry(invoke.digest()).or_default();
        let old = |at: &usize| self.parts.get(*at).and_then(|p| p.get("function_call").ok()?);
        if places.iter().filter_map(old).any(|old| old.same(&invoke)) {
            return;
        }
        places.push(self.parts.len());
        let mut part = obj([("function_call", invoke)]);
        if let Some(signature) = signature {
            part.put("thoughtSignature", signature);
        }
        self.parts.push(part);
    }
}

/// Names of the calls that results can refer to, by call ID.
type Names<'a> = HashMap<String, J<'a>>;

fn assistant<'a>(
    message: &J<'a>,
    turn: &mut Turn<'a>,
    names: &mut Names<'a>,
    modern: bool,
) -> R<()> {
    if message.full("images")?.is_some() || message.full("function_call")?.is_some() {
        return Err(Bad);
    }
    if let Some(text) = message.some("reasoning_content")? {
        turn.parts.push(obj([("thought", J::Bool(true)), ("text", text.clone())]));
    }
    for block in message.full("thinking_blocks")?.map_or(Ok(&[][..]), J::arr)? {
        if !block.at("type")?.is("thinking") {
            return Err(Bad);
        }
        if let Some(signature) = block.some("signature")? {
            let text = block.at("thinking")?.str()?;
            if object_in(&text.decode())?.is_some() {
                return Err(Bad);
            }
            turn.parts.push(obj([
                ("thoughtSignature", signature.clone()),
                ("text", J::Str(text.clone())),
            ]));
        }
    }

    let calls = message.full("tool_calls")?.map_or(Ok(&[][..]), J::arr)?;
    if !calls.is_empty() {
        names.clear();
    }
    let mut signed = Vec::<J<'a>>::new();
    let mut functions = Vec::new();
    for call in calls {
        if call.get("type")?.is_some_and(|kind| !kind.is("function")) {
            return Err(Bad);
        }
        let function = call.at("function")?;
        let id = call.at("id")?.str()?;
        let (clean, embedded) = id.split_once(MARK).unwrap_or((id.clone(), Str::lit("")));
        let own = |source: &J<'a>| -> R<Option<J<'a>>> {
            let Some(fields) = source.full("provider_specific_fields")? else { return Ok(None) };
            Ok(fields.full("thought_signature")?.cloned())
        };
        let signature = match own(call)? {
            Some(signature) => Some(signature),
            None => own(function)?.or((!embedded.is_empty()).then_some(J::Str(embedded))),
        };
        let args = match function.full("arguments")? {
            Some(text) => parse(&text.str()?.decode())?.into_owned(),
            None => obj([("type", s("object"))]),
        };
        let name = function.at("name")?;
        if !matches!(args, J::Obj(_)) || clean.is_empty() || !name.truthy() {
            return Err(Bad);
        }
        names.insert(id.decode().into_owned(), name.clone());
        let mut invoke = obj([("name", name.clone()), ("args", args)]);
        if modern {
            invoke.put("id", J::Str(clean));
        }
        let signature = match signature {
            Some(signature) if signature.hashable() => {
                signed.push(signature.clone());
                Some(signature)
            }
            Some(_) => return Err(Bad),
            None => (modern && functions.is_empty()).then(|| s(PLACEHOLDER)),
        };
        functions.push((invoke, signature));
    }

    let signatures = match message.full("provider_specific_fields")? {
        Some(fields) if !only(fields.members()?, &["thought_signatures"]) => return Err(Bad),
        Some(fields) => fields.full("thought_signatures")?,
        None => None,
    };
    if let Some(content) = message.some("content")? {
        let mut first = None;
        if let (J::Str(_), Some(signatures)) = (content, signatures) {
            // Python takes `signatures[0]`, also of a text.
            let signature = match signatures {
                J::Arr(items) => items.first().ok_or(Bad)?.clone(),
                J::Str(text) => J::Str(text.first().ok_or(Bad)?),
                _ => return Err(Bad),
            };
            if !signature.hashable() {
                return Err(Bad);
            }
            if !signed.iter().any(|old| old.same(&signature)) {
                first = Some(signature);
            }
        }
        for text in texts(content)? {
            let mut part = obj([("text", J::Str(text))]);
            if let Some(signature) = &first {
                part.put("thoughtSignature", signature.clone());
            }
            turn.parts.push(part);
        }
    }
    for (invoke, signature) in functions {
        turn.call(invoke, signature);
    }
    Ok(())
}

fn result<'a>(message: &J<'a>, names: &Names<'a>, modern: bool) -> R<J<'a>> {
    let id = message.at("tool_call_id")?;
    if !id.hashable() {
        return Err(Bad);
    }
    let known = match id {
        J::Str(id) => names.get(&*id.decode()).filter(|name| name.truthy()),
        _ => None,
    };
    let name = match known {
        Some(name) => name,
        None => message.full("name")?.ok_or(Bad)?,
    };
    let text = joined(message.at("content")?)?;
    let plain = text.decode();
    let image = "data:image/";
    if plain.get(..image.len()).is_some_and(|start| start.eq_ignore_ascii_case(image)) {
        return Err(Bad);
    }
    let response = object_in(&plain)?;
    drop(plain);
    let response = response.unwrap_or_else(|| obj([("content", J::Str(text))]));
    let mut result = obj([("name", name.clone()), ("response", response)]);
    if modern {
        let id = id.str()?;
        result.put("id", J::Str(id.split_once(MARK).map_or_else(|| id.clone(), |(id, _)| id)));
    }
    Ok(obj([("function_response", result)]))
}

/// Gemma 2 has no system role. LiteLLM folds leading system text into the first user turn.
fn gemma(messages: &[J<'_>]) -> R<()> {
    let mut seen_user = false;
    for message in messages {
        let role = message.at("role")?;
        if !only(message.members()?, &["role", "content"])
            || texts(message.at("content")?)?.is_empty()
        {
            return Err(Bad);
        }
        if role.is("user") {
            seen_user = true;
        } else if !(role.is("system") && !seen_user || role.is("assistant") && seen_user) {
            return Err(Bad);
        }
    }
    if seen_user { Ok(()) } else { Err(Bad) }
}

/// `contents` and `system_instruction` of a request.
pub(super) fn convert<'a>(messages: &J<'a>, modern: bool, is_gemma: bool) -> R<Members<'a>> {
    let messages = messages.arr()?;
    if messages.is_empty() {
        return Err(Bad);
    }
    if is_gemma {
        gemma(messages)?;
    }
    let (mut system, mut contents) = (Vec::new(), Vec::new());
    let mut names = Names::new();
    // The role of the turn that is open. Results count as another role than user text.
    let mut open: Option<(&str, Turn<'a>)> = None;
    let close = |contents: &mut Vec<J<'a>>, open: Option<(&str, Turn<'a>)>| {
        if let Some((role, turn)) = open
            && !turn.parts.is_empty()
        {
            let role = s(if role == "assistant" { "model" } else { "user" });
            contents.push(obj([("role", role), ("parts", J::Arr(turn.parts))]));
        }
    };
    let mut turns = false;
    for message in messages {
        if !only(message.members()?, &MESSAGE_FIELDS) {
            return Err(Bad);
        }
        let role = message.at("role")?.str()?.decode();
        let role = match &*role {
            "system" if is_gemma => "user",
            "system" => {
                let text = joined(message.at("content")?)?;
                system.push(obj([("text", J::Str(text))]));
                continue;
            }
            "user" => "user",
            "assistant" => "assistant",
            "tool" => "tool",
            _ => return Err(Bad),
        };
        turns = true;
        if open.as_ref().is_none_or(|(old, _)| *old != role) {
            close(&mut contents, open.replace((role, Turn::default())));
        }
        let Some((_, turn)) = &mut open else { return Err(Bad) };
        match role {
            "user" => {
                let content = message.at("content")?;
                let whole = matches!(content, J::Str(_));
                for text in texts(content)? {
                    if whole || !text.is_empty() {
                        turn.parts.push(obj([("text", J::Str(text))]));
                    }
                }
            }
            "assistant" => assistant(message, turn, &mut names, modern)?,
            _ => turn.parts.push(result(message, &names, modern)?),
        }
    }
    close(&mut contents, open);
    if contents.is_empty() {
        // Gemini needs a turn.
        let text = J::Str(Str::lit(if turns { " " } else { "." }));
        contents.push(obj([("role", s("user")), ("parts", J::Arr(vec![obj([("text", text)])]))]));
    }
    let mut out = vec![(Str::lit("contents"), J::Arr(contents))];
    if !system.is_empty() {
        out.push((Str::lit("system_instruction"), obj([("parts", J::Arr(system))])));
    }
    Ok(out)
}
