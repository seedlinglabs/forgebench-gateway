//! Drives the service from `tests/py`: one JSON object in and one out for each line.
//!
//! The first line is the configuration. Test code: a wrong command stops it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::{Bytes, BytesMut};
use gw_batches::{
    Action, BatchStore, Batches, Endpoint, Http, Limits, Method, Rates, ReadBody, Request,
    RouteSettings, Settings, Stores, oracle, reconcile,
};
use gw_store_sqlite::{SqliteBudget, SqliteKeys, digest};
use gw_types::*;
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// The fake provider on this host, in place of `https://api.openai.com`.
struct Loopback {
    address: SocketAddr,
    /// How many exchanges go well first, and then `connect`, which fails before a byte is sent,
    /// or `cut`, which loses the answer.
    fault: std::sync::Mutex<Option<(u64, String)>>,
}

struct Rest(TcpStream, Bytes, Option<usize>);

impl ProviderBody for Rest {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, GatewayError>> {
        Box::pin(async {
            let broken = || GatewayError::reply_rejected("broken");
            if self.2 == Some(0) {
                return Ok(None);
            }
            let mut chunk = std::mem::take(&mut self.1);
            if chunk.is_empty() {
                let mut buffer = BytesMut::with_capacity(65536);
                if self.0.read_buf(&mut buffer).await.map_err(|_| broken())? == 0 {
                    return if self.2.is_some() { Err(broken()) } else { Ok(None) };
                }
                chunk = buffer.freeze();
            }
            if let Some(left) = &mut self.2 {
                *left = left.checked_sub(chunk.len()).ok_or_else(broken)?;
            }
            Ok(Some(chunk))
        })
    }
    fn close(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }
}

impl Http for Loopback {
    fn send<'a>(
        &'a self,
        method: Method,
        out: Outbound,
        target: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        Box::pin(async move {
            let fault = {
                let mut fault = self.fault.lock().unwrap();
                match &mut *fault {
                    Some((after, _)) if *after > 0 => {
                        *after -= 1;
                        String::new()
                    }
                    fault => fault.take().map(|(_, kind)| kind).unwrap_or_default(),
                }
            };
            let lost = |_| GatewayError::transport("no answer");
            if fault == "connect" {
                return Err(GatewayError::transport("refused"));
            }
            let mut stream = TcpStream::connect(self.address).await.map_err(lost)?;
            let method = match method {
                Method::Get => "GET",
                Method::Post => "POST",
                Method::Delete => "DELETE",
            };
            let path = out.url.strip_prefix("https://api.openai.com").unwrap();
            let body = out.body.to_bytes();
            let mut head = format!(
                "{method} {path} HTTP/1.1\r\nhost: api.openai.com\r\nconnection: close\r\n\
                 authorization: Bearer {}\r\ncontent-length: {}\r\n",
                target.key.expose(),
                body.len()
            );
            for (name, value) in out.headers {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
            cx.mark_sent();
            stream.write_all(format!("{head}\r\n").as_bytes()).await.map_err(lost)?;
            stream.write_all(&body).await.map_err(lost)?;
            let mut buffer = BytesMut::new();
            let end = loop {
                if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                    break at;
                }
                if stream.read_buf(&mut buffer).await.map_err(lost)? == 0 {
                    return Err(GatewayError::transport("cut"));
                }
            };
            if fault == "cut" {
                return Err(GatewayError::transport("cut"));
            }
            let head = buffer.split_to(end + 4);
            let head = String::from_utf8(head.to_vec()).unwrap();
            let mut lines = head.trim_end().split("\r\n");
            let status: u16 = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
            let headers: Vec<(String, String)> = lines
                .map(|line| line.split_once(": ").unwrap())
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect();
            if !(200..300).contains(&status) {
                return Err(GatewayError::provider(if status < 400 { 502 } else { status }, "no"));
            }
            let head = ReplyHead { status, headers };
            let length = head.header("content-length").map(|n| n.parse().unwrap());
            Ok(ProviderReply { head, body: Box::new(Rest(stream, buffer.freeze(), length)) })
        })
    }
}

struct Body(Bytes);
impl ReadBody for Body {
    fn read_body(&mut self, limit: u64) -> BoxFuture<'_, Result<Bytes, u16>> {
        let fits = self.0.len() as u64 <= limit;
        Box::pin(std::future::ready(if fits { Ok(self.0.clone()) } else { Err(413) }))
    }
}

/// Requests per minute for each client, in memory.
struct Minutes(u64, std::sync::Mutex<HashMap<String, u64>>);
impl MinuteStore for Minutes {
    fn hold<'a>(
        &'a self,
        client: &'a str,
        _: &'a str,
        _: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        let mut used = self.1.lock().unwrap();
        let used = used.entry(client.to_owned()).or_default();
        let windows = vec![Window {
            bounds: Bounds { rpm: Some(self.0), tpm: None },
            requests: *used,
            tokens: 0,
        }];
        let answer = if *used >= self.0 {
            MinuteAnswer::Refused { retry_after: Some(7), windows }
        } else {
            *used += 1;
            MinuteAnswer::Held { receipt: Some(MinuteReceipt(client.to_owned())), windows }
        };
        Box::pin(std::future::ready(Ok(answer)))
    }
    fn commit<'a>(&'a self, _: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(std::future::ready(Ok(())))
    }
    fn release<'a>(&'a self, r: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        *self.1.lock().unwrap().get_mut(&r.0).unwrap() -= 1;
        Box::pin(std::future::ready(Ok(())))
    }
    fn settle<'a>(&'a self, _: &'a MinuteReceipt, _: u64) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(std::future::ready(Ok(())))
    }
}

fn text<'a>(v: &'a Value, name: &str) -> &'a str {
    v.get(name).and_then(Value::as_str).unwrap_or_default()
}
fn number(v: &Value, name: &str) -> u64 {
    v.get(name).and_then(Value::as_u64).unwrap_or_default()
}
fn units(v: &Value, name: &str) -> Option<Units> {
    v.get(name).and_then(Value::as_u64).map(|n| Units(n.into()))
}
fn object(members: Vec<(&str, Value)>) -> Value {
    Value::Object(members.into_iter().map(|(n, v)| (n.to_owned(), v)).collect())
}

struct Gateway {
    batches: Batches,
    keys: Arc<SqliteKeys>,
    http: Arc<Loopback>,
}

fn gateway(c: &Value) -> Gateway {
    let (path, id, key) = (Path::new(text(c, "budget")), text(c, "ledger_id"), text(c, "key"));
    let store = Arc::new(BatchStore::open(path, id, key).expect("batch store"));
    let keys = Arc::new(SqliteKeys::open(Path::new(text(c, "keys")), false).unwrap());
    let http = Arc::new(Loopback {
        address: text(c, "provider").parse().unwrap(),
        fault: Default::default(),
    });
    let routes = c.get("routes").unwrap().as_array().unwrap().iter().map(|r| RouteSettings {
        alias: text(r, "alias").into(),
        endpoint: if text(r, "kind") == "chat" { Endpoint::Chat } else { Endpoint::Embeddings },
        rates: Rates::new(units(r, "input").unwrap(), units(r, "output").unwrap()).unwrap(),
        strict: r.get("strict").and_then(Value::as_bool) == Some(true),
        target: Target {
            family: Family("openai"),
            model: text(r, "model").into(),
            key: Secret::new(text(c, "provider_key")),
            destination: Destination::Fixed,
            timeout: Duration::from_secs(20),
            replicas: vec![],
        },
    });
    let caps = c.get("caps").unwrap().as_object().unwrap().iter().map(|(client, caps)| {
        let caps = caps.as_array().unwrap().iter().map(|cap| Cap {
            scope: text(cap, "scope").into(),
            daily: units(cap, "daily"),
            monthly: units(cap, "monthly"),
        });
        (client.clone(), caps.collect::<Vec<_>>().into())
    });
    let teams = c.get("teams").and_then(Value::as_object).unwrap_or_default().iter();
    let settings = Settings {
        routes: routes.collect(),
        limits: Limits {
            max_file_bytes: number(c, "max_bytes") as usize,
            max_lines: number(c, "max_lines") as usize,
        },
        poll_seconds: number(c, "poll") as u32,
        caps: caps.collect(),
        teams: teams.map(|(c, t)| (c.clone(), t.as_str().unwrap().to_owned())).collect(),
        allowed: Arc::new(|caller, alias, endpoint| {
            caller.models.contains(alias)
                && caller.operations.as_ref().is_none_or(|all| all.contains(endpoint.path()))
        }),
        storage_key: Secret::new(key),
        log: Arc::new(|line| eprintln!("{line}")),
    };
    let rpm = number(c, "rpm");
    let minutes = (rpm > 0).then(|| Arc::new(Minutes(rpm, Default::default())) as Arc<_>);
    let stores = Stores {
        store,
        keys: keys.clone(),
        budget: Arc::new(SqliteBudget::new(path, id).unwrap()),
        minutes,
        http: http.clone(),
    };
    Gateway { batches: Batches::new(settings, stores).expect("settings"), keys, http }
}

async fn http(g: &Gateway, v: &Value) -> Value {
    let plain = |status: u64| object(vec![("status", status.into())]);
    let found = g.keys.lookup(&digest(text(v, "key"))).await;
    let Ok(Some(caller)) = found else { return plain(401) };
    let action = match Action::read(text(v, "method"), text(v, "path")) {
        None => return plain(404),
        Some(None) => return plain(405),
        Some(Some(action)) => action,
    };
    if caller.operations.as_ref().is_some_and(|all| !all.contains(action.operation())) {
        return plain(403);
    }
    let headers = v.get("headers").and_then(Value::as_array).unwrap_or_default().iter();
    let headers = headers.map(|pair| {
        let pair = pair.as_array().unwrap();
        let value = pair[1].as_str().unwrap().as_bytes();
        (pair[0].as_str().unwrap().to_owned(), Bytes::copy_from_slice(value))
    });
    let query = v.get("query").and_then(Value::as_str).map(str::to_owned);
    let request = Request { action, query, headers: headers.collect() };
    let mut body = Body(STANDARD.decode(text(v, "body")).unwrap().into());
    let reply = g.batches.serve(request, &caller, &mut body).await;
    let headers = reply
        .headers
        .iter()
        .map(|(n, v)| Value::Array(vec![(*n).into(), v.as_str().into()]))
        .collect();
    object(vec![
        ("status", u64::from(reply.status).into()),
        ("headers", Value::Array(headers)),
        ("body", STANDARD.encode(&reply.body).into()),
    ])
}

async fn step(g: &mut Option<Gateway>, v: &Value) -> Value {
    let failed = |e: gw_batches::Error| object(vec![("error", u64::from(e.status()).into())]);
    let done = |r: Result<Value, gw_batches::Error>| {
        r.map_or_else(failed, |value| object(vec![("ok", value)]))
    };
    match text(v, "do") {
        "open" => {
            *g = None;
            *g = Some(gateway(v));
            object(vec![])
        }
        "http" => http(g.as_ref().unwrap(), v).await,
        "http_fault" => {
            let g = g.as_ref().unwrap();
            *g.http.fault.lock().unwrap() = Some((number(v, "after"), text(v, "kind").into()));
            http(g, v).await
        }
        "poll" => done(g.as_ref().unwrap().batches.poll_once().await.map(Value::from)),
        "reconcile" => {
            let input = py_dumps(v.get("input").unwrap(), PyStyle::Compact).unwrap();
            let run =
                reconcile::run(&g.as_ref().unwrap().batches, text(v, "command"), input.as_bytes());
            done(run.await)
        }
        "check" => {
            let data = STANDARD.decode(text(v, "data")).unwrap();
            done(oracle::check(text(v, "name"), &data, v.get("with").unwrap()))
        }
        other => panic!("unknown command {other}"),
    }
}

#[tokio::main]
async fn main() {
    let mut open = None;
    for line in std::io::stdin().lock().lines() {
        let value = JsonText::client(line.unwrap().into()).expect("JSON").value();
        let answer = py_dumps(&step(&mut open, &value).await, PyStyle::Compact).unwrap();
        let mut out = std::io::stdout().lock();
        writeln!(out, "{answer}").unwrap();
        out.flush().unwrap();
    }
}
