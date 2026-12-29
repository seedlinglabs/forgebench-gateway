//! Answers `tests/oracle.py`. Each message is a count and that many byte strings, each with its
//! length in front. Numbers are 32-bit little endian.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../tests/common/mod.rs"]
mod common;

use bytes::Bytes;
use gw_prov_openai::OpenAiChat;
use gw_types::{
    ApiRequest, Destination, ErrorKind, GatewayError, JsonText, Operation, Outcome, Prepared,
    Proof, ReplyHead, Secret, Target, Translator, Value,
};
use std::io::{Read, Write};
use std::time::Duration;

type Fields = Vec<Vec<u8>>;

fn number(input: &mut impl Read) -> Option<usize> {
    let mut four = [0; 4];
    input.read_exact(&mut four).ok()?;
    Some(u32::from_le_bytes(four) as usize)
}

fn receive(input: &mut impl Read) -> Option<Fields> {
    (0..number(input)?)
        .map(|_| {
            let mut field = vec![0; number(input)?];
            input.read_exact(&mut field).ok()?;
            Some(field)
        })
        .collect()
}

fn refused(error: &GatewayError) -> Fields {
    let kind = match error.kind {
        ErrorKind::Request => "request",
        ErrorKind::Unsupported => "adapter",
        ErrorKind::Provider => "provider",
        ErrorKind::ReplyRejected => "rejected",
        _ => "other",
    };
    let status = error.status.unwrap_or(0).to_string();
    ["error", kind, &status, &error.message, &proof(error.proof)]
        .map(|text| text.as_bytes().to_vec())
        .to_vec()
}

fn proof(proof: Proof) -> String {
    match proof {
        Proof::Final(usage) => format!("final {} {}", usage.prompt, usage.completion),
        _ => "unknown".into(),
    }
}

fn outcome(outcome: Outcome) -> String {
    format!("{:?} {}", outcome.state, proof(outcome.proof)).to_lowercase()
}

fn text(field: &[u8]) -> &str {
    std::str::from_utf8(field).unwrap()
}

fn prepare(
    family: &str,
    model: &str,
    body: &[u8],
    parse: bool,
    bridged: bool,
) -> (Result<Prepared, GatewayError>, bool) {
    let mut json = match JsonText::client(Bytes::copy_from_slice(body)) {
        Ok(json) => json,
        Err(_) => return (Err(GatewayError::request("Expected JSON")), false),
    };
    if !bridged {
        // Python checks these two first.
        let odd = |name: &&str| {
            json.member_value(name).is_some_and(|v| !v.is_null() && v.as_str().is_none())
        };
        if let Some(name) = ["source", "trace_id"].iter().find(|name| odd(name)) {
            return (Err(GatewayError::request(format!("Expected a string for {name}"))), false);
        }
        json = match common::portable(json, family) {
            Ok(json) => json,
            Err(why) => return (Err(GatewayError::request(why)), false),
        };
    }
    let request = ApiRequest {
        op: Operation::Chat,
        alias: json.member_value("model").and_then(|m| m.as_str().map(Into::into)).unwrap(),
        stream: json.member_value("stream").and_then(|s| s.as_bool()).unwrap_or(false),
        text: json,
        upload: None,
        headers: Vec::new(),
    };
    let customer = family == "openai_compatible";
    let target = Target {
        family: gw_prov_openai::families().find(|f| f.0 == family).unwrap(),
        model: model.into(),
        key: Secret::new("oracle-key-1"),
        destination: if customer {
            Destination::Customer { host: "chat.example.com".into() }
        } else {
            Destination::Fixed
        },
        timeout: Duration::from_secs(1),
        replicas: Vec::new(),
    };
    let mut chat = OpenAiChat::new(family).unwrap();
    if parse {
        chat = chat.always_parse();
    }
    (chat.prepare(&request, &target), chat.is_plain(&request, model))
}

fn request(family: &str, model: &str, body: &[u8], parse: bool, bridged: bool) -> Fields {
    let (result, plain) = prepare(family, model, body, parse, bridged);
    match result {
        Err(error) => refused(&error),
        Ok(prepared) => {
            let call = &prepared.call;
            let accept = prepared.out.headers.iter().find(|(n, _)| *n == "accept").unwrap();
            let numbers = format!(
                "{} {} {} {} {} {} {} {}",
                call.prompt_tokens,
                call.completion_tokens,
                call.bound.text,
                call.bound.unbounded,
                call.bound.has_media,
                call.bound.cache_writes,
                call.requested_output.map_or("None".into(), |n| n.to_string()),
                call.full_input.unwrap(),
            );
            vec![
                b"ok".to_vec(),
                prepared.out.url.clone().into_bytes(),
                accept.1.clone().into_bytes(),
                prepared.out.body.to_bytes().to_vec(),
                numbers.into_bytes(),
                plain.to_string().into_bytes(),
            ]
        }
    }
}

fn reply(fields: &Fields) -> Fields {
    let tools = if text(&fields[2]) == "true" {
        r#","tools":[{"type":"function","function":{"name":"f"}}]"#
    } else {
        ""
    };
    let (family, stream) = (text(&fields[1]), text(&fields[0]) == "stream");
    let model = match family {
        "openai" => "gpt-4o-mini",
        "openrouter" => "some/model",
        _ => "own-model",
    };
    let alias = Value::from(text(&fields[3]));
    let alias = gw_types::py_dumps(&alias, gw_types::PyStyle::Compact).unwrap();
    let body = format!(
        r#"{{"model":{alias},"messages":[{{"role":"user","content":"a"}}],"stream":{stream}{tools}}}"#
    );
    let (prepared, _) = prepare(family, model, body.as_bytes(), false, false);
    let reader = prepared.unwrap().reply;
    let head = ReplyHead { status: 200, headers: Vec::new() };
    if !stream {
        return match reader.buffered(&head, Bytes::copy_from_slice(&fields[4])) {
            Err(error) => refused(&error),
            Ok(reply) => {
                vec![b"ok".to_vec(), reply.body.to_vec(), outcome(reply.outcome).into_bytes()]
            }
        };
    }
    let mut stage = reader.stream(&head);
    let mut out = Vec::new();
    for chunk in &fields[4..] {
        if let Err(error) = stage.feed(chunk, &mut out) {
            return [refused(&error), vec![out]].concat();
        }
    }
    match stage.finish(&mut out) {
        Err(error) => [refused(&error), vec![out]].concat(),
        Ok(end) => vec![b"ok".to_vec(), out, outcome(end).into_bytes()],
    }
}

fn answer(fields: &Fields) -> Fields {
    match text(&fields[0]) {
        "request" => {
            let (family, model) = (text(&fields[1]), text(&fields[2]));
            let bridged = text(&fields[4]) == "true";
            let fast = request(family, model, &fields[3], false, bridged);
            let slow = request(family, model, &fields[3], true, bridged);
            [vec![vec![u8::try_from(fast.len()).unwrap()]], fast, slow].concat()
        }
        "options" => {
            let chat = OpenAiChat::new(text(&fields[1])).unwrap();
            match chat.known_options(text(&fields[2])) {
                None => vec![b"none".to_vec()],
                Some(list) => vec![b"ok".to_vec(), list.join(" ").into_bytes()],
            }
        }
        _ => reply(fields),
    }
}

fn main() {
    let mut input = std::io::BufReader::new(std::io::stdin().lock());
    let mut output = std::io::BufWriter::new(std::io::stdout().lock());
    while let Some(fields) = receive(&mut input) {
        let fields = answer(&fields);
        output.write_all(&u32::try_from(fields.len()).unwrap().to_le_bytes()).unwrap();
        for field in fields {
            output.write_all(&u32::try_from(field.len()).unwrap().to_le_bytes()).unwrap();
            output.write_all(&field).unwrap();
        }
        output.flush().unwrap();
    }
}
