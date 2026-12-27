//! Answers one JSON question per input line. `tests/differential.py` compares the answers with
//! Python's.

use gw_http_client::{
    Client, Options, Proxies, Trust, mask, provider_error, public_retry_after, read_all,
    retry_delay,
};
use gw_types::{
    AttemptCx, AuthStyle, Body, Destination, Family, GatewayError, JsonText, Outbound,
    ProviderClient, PyStyle, Secret, Sent, Target, Value, py_dumps,
};
use std::io::{BufRead, Write};
use std::time::Duration;
use tokio::time::Instant;

fn text<'a>(q: &'a Value, name: &str) -> &'a str {
    q.get(name).and_then(Value::as_str).unwrap_or("")
}

fn number(q: &Value, name: &str) -> Option<f64> {
    q.get(name)?.as_number().map(gw_types::Number::as_f64)
}

fn pairs(q: &Value, name: &str) -> Vec<(String, String)> {
    let pair = |v: &Value| {
        Some((v.as_array()?.first()?.as_str()?.into(), v.as_array()?.get(1)?.as_str()?.into()))
    };
    q.get(name).and_then(Value::as_array).unwrap_or(&[]).iter().filter_map(pair).collect()
}

/// Bytes as a string of code points below 256.
fn bytes(text: &str) -> Vec<u8> {
    text.chars().map(|c| c as u8).collect()
}

fn latin(bytes: &[u8]) -> Value {
    bytes.iter().map(|b| char::from(*b)).collect::<String>().into()
}

fn optional(value: Option<String>) -> Value {
    value.map_or(Value::Null, Value::from)
}

fn error(e: &GatewayError) -> Value {
    Value::Object(vec![
        ("status".into(), e.status.map_or(Value::Null, |s| u64::from(s).into())),
        ("message".into(), (&*e.message).into()),
        ("code".into(), optional(e.code.clone())),
        ("type".into(), optional(e.provider_type.clone())),
        ("retry".into(), optional(e.retry_after.clone())),
        ("plain429".into(), e.unmetered_429.into()),
        ("rejected".into(), (e.kind == gw_types::ErrorKind::ReplyRejected).into()),
    ])
}

async fn answer(client: &Client, q: &Value) -> Value {
    let secrets: Vec<&str> = q
        .get("secrets")
        .and_then(Value::as_array)
        .unwrap_or(&[])
        .iter()
        .filter_map(Value::as_str)
        .collect();
    match text(q, "do") {
        "mask" => mask(text(q, "text"), secrets).into(),
        "retry" => Value::Array(vec![
            optional(public_retry_after(text(q, "text"))),
            retry_delay(text(q, "text"), number(q, "now").unwrap_or(0.0))
                .map_or(Value::Null, Value::from),
        ]),
        "error" => {
            let status = number(q, "status").unwrap_or(0.0) as u16;
            error(&provider_error(status, &pairs(q, "headers"), &bytes(text(q, "body")), secrets))
        }
        "proxy" => match Proxies::from_env(pairs(q, "env")) {
            Err(_) => "refused".into(),
            Ok(proxies) => {
                let urls = q.get("urls").and_then(Value::as_array).unwrap_or(&[]);
                Value::Array(
                    urls.iter()
                        .map(|u| optional(proxies.describe(u.as_str().unwrap_or(""))))
                        .collect(),
                )
            }
        },
        "send" => {
            let target = Target {
                family: Family("openai"),
                model: String::new(),
                key: Secret::new(text(q, "key")),
                destination: Destination::Fixed,
                timeout: Duration::ZERO,
                replicas: vec![],
            };
            let after = Duration::from_secs_f64(number(q, "timeout").unwrap_or(5.0));
            let mut cx = AttemptCx::new(Instant::now() + after);
            cx.stream_idle = number(q, "idle").map(Duration::from_secs_f64);
            let out = Outbound {
                url: text(q, "url").into(),
                headers: vec![("content-type", "application/json".into())],
                auth: AuthStyle::Bearer,
                body: Body::Owned(text(q, "body").to_owned().into()),
            };
            let result = async {
                let mut reply = client.send(out, &target, &cx).await?;
                let body = read_all(&mut *reply.body, 1 << 30).await?;
                Ok::<_, GatewayError>((reply.head, body))
            };
            let result = match result.await {
                Err(e) => error(&e),
                Ok((head, body)) => {
                    let pair = |(k, v): (String, String)| Value::Array(vec![k.into(), v.into()]);
                    let headers = Value::Array(head.headers.into_iter().map(pair).collect());
                    Value::Array(vec![u64::from(head.status).into(), headers, latin(&body)])
                }
            };
            Value::Array(vec![result, (cx.sent() == Sent::Maybe).into()])
        }
        _ => Value::Null,
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::new(Options::new(Trust::empty()))?;
    let mut out = std::io::BufWriter::new(std::io::stdout());
    for line in std::io::stdin().lock().lines() {
        let q = JsonText::client(line?.into())?.value();
        writeln!(out, "{}", py_dumps(&answer(&client, &q).await, PyStyle::Compact)?)?;
        out.flush()?;
    }
    Ok(())
}
