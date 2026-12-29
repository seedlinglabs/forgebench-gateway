//! A minimal Valkey client for tests: one command per pooled connection, two second timeout.
use gw_store_valkey_limits::{BoxFuture, Reply, Script, ScriptError, Scripts};
use std::{sync::Mutex, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    time::timeout,
};

type Connection = BufReader<TcpStream>;

pub struct TestClient {
    address: String,
    idle: Mutex<Vec<Connection>>,
    /// Every server error seen, for tests that expect none.
    pub refusals: Mutex<Vec<String>>,
}

impl TestClient {
    pub fn new(address: String) -> Self {
        Self { address, idle: Mutex::default(), refusals: Mutex::default() }
    }

    /// A connection returns to the pool only after a complete reply.
    pub async fn command(&self, parts: &[&[u8]]) -> Result<Reply, ScriptError> {
        let mut wire = format!("*{}\r\n", parts.len()).into_bytes();
        for part in parts {
            wire.extend_from_slice(format!("${}\r\n", part.len()).as_bytes());
            wire.extend_from_slice(part);
            wire.extend_from_slice(b"\r\n");
        }
        let idle = self.idle.lock().unwrap().pop();
        let exchange = async {
            let mut connection = match idle {
                Some(connection) => connection,
                None => {
                    let stream = TcpStream::connect(&self.address).await.ok()?;
                    stream.set_nodelay(true).ok()?;
                    BufReader::new(stream)
                }
            };
            connection.get_mut().write_all(&wire).await.ok()?;
            let reply = read(&mut connection).await?;
            self.idle.lock().unwrap().push(connection);
            Some(reply)
        };
        timeout(Duration::from_secs(2), exchange)
            .await
            .ok()
            .flatten()
            .unwrap_or(Err(ScriptError::Lost))
    }
}

/// `None` if the connection broke.
fn read(from: &mut Connection) -> BoxFuture<'_, Option<Result<Reply, ScriptError>>> {
    Box::pin(async move {
        let mut line = String::new();
        from.read_line(&mut line).await.ok()?;
        let line = line.strip_suffix("\r\n")?;
        let (kind, rest) = line.split_at_checked(1)?;
        Some(Ok(match kind {
            "+" => Reply::Text(rest.as_bytes().to_vec()),
            "-" => return Some(Err(ScriptError::Refused(rest.to_owned()))),
            ":" => Reply::Int(rest.parse().ok()?),
            "$" if rest == "-1" => Reply::Nil,
            "$" => {
                let mut text = vec![0; rest.parse::<usize>().ok()? + 2];
                from.read_exact(&mut text).await.ok()?;
                text.truncate(text.len() - 2);
                Reply::Text(text)
            }
            "*" => {
                let mut items = Vec::new();
                for _ in 0..rest.parse::<usize>().ok()? {
                    items.push(read(from).await?.ok()?);
                }
                Reply::List(items)
            }
            _ => return None,
        }))
    })
}

impl Scripts for TestClient {
    fn run<'a>(
        &'a self,
        script: &'a Script,
        keys: &'a [String],
        args: &'a [String],
    ) -> BoxFuture<'a, Result<Reply, ScriptError>> {
        Box::pin(async move {
            let count = keys.len().to_string();
            let mut parts: Vec<&[u8]> = vec![b"EVALSHA", script.sha1.as_bytes(), count.as_bytes()];
            parts.extend(keys.iter().chain(args).map(|text| text.as_bytes()));
            let mut reply = self.command(&parts).await;
            if matches!(&reply, Err(ScriptError::Refused(text)) if text.starts_with("NOSCRIPT")) {
                parts[0] = b"EVAL";
                parts[1] = script.source.as_bytes();
                reply = self.command(&parts).await;
            }
            if let Err(ScriptError::Refused(text)) = &reply {
                self.refusals.lock().unwrap().push(text.clone());
            }
            reply
        })
    }
}
