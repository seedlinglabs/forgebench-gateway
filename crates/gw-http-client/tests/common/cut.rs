//! A relay that cuts a connection after a chosen byte, and what the client had written by then.

use socket2::SockRef;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::TcpStream;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::server::NoServerSessionStorage;

pub const NEVER: usize = usize::MAX;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum End {
    Fin,
    Rst,
    /// Close only the direction to the client and keep reading, to learn all it wrote.
    Half,
}

#[derive(Clone, Copy, Debug)]
pub struct Cut {
    /// Bytes accepted from the client before the cut.
    pub up: usize,
    /// Bytes given to the client before the cut.
    pub down: usize,
    pub end: End,
}

/// Forward between the client and an in-memory server. Returns what the client wrote.
pub async fn relay(client: TcpStream, server: DuplexStream, cut: Cut) -> (Vec<u8>, usize) {
    let (mut client_r, mut client_w) = client.into_split();
    let (mut server_r, mut server_w) = tokio::io::split(server);
    let (mut seen, mut given) = (Vec::new(), 0);
    let (mut a, mut b) = (vec![0; 4096], vec![0; 4096]);
    let mut open = true;
    while seen.len() < cut.up && given < cut.down {
        let (up, down) = ((cut.up - seen.len()).min(4096), (cut.down - given).min(4096));
        tokio::select! {
            n = client_r.read(&mut a[..up]) => match n {
                Ok(n @ 1..) => {
                    seen.extend_from_slice(&a[..n]);
                    let _ = server_w.write_all(&a[..n]).await;
                }
                _ => return (seen, given), // The client left first.
            },
            n = server_r.read(&mut b[..down]), if open => match n {
                Ok(n @ 1..) => {
                    if client_w.write_all(&b[..n]).await.is_err() {
                        break;
                    }
                    given += n;
                }
                _ => {
                    open = false;
                    let _ = client_w.shutdown().await;
                }
            },
        }
    }
    match cut.end {
        End::Half => {
            let _ = client_w.shutdown().await;
            let _ =
                tokio::time::timeout(Duration::from_secs(5), client_r.read_to_end(&mut seen)).await;
        }
        End::Fin => {}
        End::Rst => {
            let client = client_r.reunite(client_w).unwrap();
            let _ = SockRef::from(&client).set_linger(Some(Duration::ZERO));
        }
    }
    (seen, given)
}

/// Whether a byte of the request itself is in what the client wrote.
#[derive(Clone, Copy, PartialEq)]
pub enum Wire {
    Plain,
    Tls12,
    Tls13,
    /// TLS 1.3 from a server that also sends session tickets.
    Tickets,
    /// TLS 1.3 after a CONNECT request.
    Tunnel,
}

pub fn request_began(wire: Wire, mut seen: &[u8]) -> bool {
    if wire == Wire::Plain {
        return !seen.is_empty();
    }
    if wire == Wire::Tunnel {
        let Some(at) = seen.windows(4).position(|w| w == b"\r\n\r\n") else { return false };
        seen = &seen[at + 4..];
    }
    // In TLS 1.3 the first encrypted record finishes the handshake.
    let mut handshake = usize::from(wire != Wire::Tls12);
    while seen.len() >= 5 {
        if seen[0] == 23 {
            if handshake == 0 {
                return true;
            }
            handshake -= 1;
        }
        let end = 5 + usize::from(u16::from_be_bytes([seen[3], seen[4]]));
        seen = seen.get(end..).unwrap_or(&[]);
    }
    // The first byte of a record header is also a byte that was accepted.
    handshake == 0 && seen.first() == Some(&23)
}

/// Every handshake then has the same length, give or take a signature byte.
pub fn no_resumption(config: Arc<ServerConfig>) -> Arc<ServerConfig> {
    let mut config = (*config).clone();
    config.send_tls13_tickets = 0;
    config.session_storage = Arc::new(NoServerSessionStorage {});
    Arc::new(config)
}

/// Offsets where encrypted requests begin in what a TLS 1.3 client wrote. A small request is
/// one record. The first encrypted record ends the handshake and doesn't count.
pub fn request_starts(seen: &[u8]) -> Vec<usize> {
    let (mut at, mut starts) = (0, vec![]);
    while at < seen.len() {
        if seen[at] == 23 {
            starts.push(at);
        }
        let Some(length) = seen.get(at + 3..at + 5) else { break };
        at += 5 + usize::from(u16::from_be_bytes([length[0], length[1]]));
    }
    starts.drain(..starts.len().min(1));
    starts
}
