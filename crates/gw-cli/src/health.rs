//! `health`: one request to `/health/readiness` of a gateway on this machine.

use crate::Io;
use crate::args::{Need, Opt, Stop, Word, parse_all};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

const HELP: &str = "\
usage: forgebench-gateway health [--address ADDRESS:PORT]

Exit with 0 if the gateway answers 200 to GET /health/readiness within 2 seconds, otherwise with 1.
Plain HTTP only. With --tls-cert, use the HTTPS probe of your platform.

  --address ADDRESS:PORT   Default: 127.0.0.1:8000";

const LIMIT: Duration = Duration::from_secs(2);

pub(crate) fn run(args: &[OsString], io: &mut Io<'_>) -> u8 {
    let address =
        |text: &std::ffi::OsStr| text.to_str().is_some_and(|t| t.parse::<SocketAddr>().is_ok());
    let options = [Opt { name: "--address", value: Some(address), need: Need::Optional }];
    let line = match parse_all(args, &options, &Word::None) {
        Ok(line) => line,
        Err(Stop::Help) => return io.answer(HELP),
        Err(Stop::Misused) => return io.misuse("unexpected arguments. Use --help for details."),
    };
    let given = line.value("--address").and_then(|text| text.to_str()?.parse().ok());
    if ask(given.unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 8000)))).unwrap_or(false) {
        io.answer("ready")
    } else {
        io.fail("not ready")
    }
}

fn ask(address: SocketAddr) -> std::io::Result<bool> {
    let mut stream = TcpStream::connect_timeout(&address, LIMIT)?;
    stream.set_read_timeout(Some(LIMIT))?;
    stream.set_write_timeout(Some(LIMIT))?;
    stream.write_all(
        b"GET /health/readiness HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n",
    )?;
    let mut head = [0; 13];
    stream.read_exact(&mut head)?;
    Ok(head.starts_with(b"HTTP/1.1 200 "))
}
