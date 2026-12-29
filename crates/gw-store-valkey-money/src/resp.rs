//! RESP2 encoding and an incremental reply parser.

const LINE: usize = 64 << 10;
const BULK: i64 = 512 << 20; // The server's own limit.
const ITEMS: i64 = 1 << 20;
const DEPTH: u32 = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    Text(Vec<u8>),
    Error(Vec<u8>),
    Int(i64),
    List(Vec<Reply>),
    Nil,
}

pub(crate) fn put_count(out: &mut Vec<u8>, kind: u8, n: usize) {
    out.push(kind);
    out.extend_from_slice(itoa::Buffer::new().format(n).as_bytes());
    out.extend_from_slice(b"\r\n");
}

pub(crate) fn put_bulk(out: &mut Vec<u8>, part: &[u8]) {
    put_count(out, b'$', part.len());
    out.extend_from_slice(part);
    out.extend_from_slice(b"\r\n");
}

pub(crate) fn command(out: &mut Vec<u8>, parts: &[&[u8]]) {
    put_count(out, b'*', parts.len());
    for part in parts {
        put_bulk(out, part);
    }
}

/// The server broke the protocol. Nothing after this can be trusted.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Broken;

/// Read one reply at `at`. `None` means it is incomplete, and `at` is then unspecified.
pub(crate) fn parse(b: &[u8], at: &mut usize) -> Result<Option<Reply>, Broken> {
    parse_at(b, at, DEPTH)
}

fn parse_at(b: &[u8], at: &mut usize, depth: u32) -> Result<Option<Reply>, Broken> {
    let rest = b.get(*at..).ok_or(Broken)?;
    if let Some(kind) = rest.first()
        && !b"+-:$*".contains(kind)
    {
        return Err(Broken);
    }
    let Some(end) = memchr::memchr(b'\n', rest) else {
        return if rest.len() > LINE { Err(Broken) } else { Ok(None) };
    };
    let line = rest[..end].strip_suffix(b"\r").filter(|line| !line.is_empty()).ok_or(Broken)?;
    let (kind, line) = (line[0], &line[1..]);
    let int = || std::str::from_utf8(line).ok().and_then(|s| s.parse::<i64>().ok()).ok_or(Broken);
    *at += end + 1;
    Ok(Some(match kind {
        b'+' => Reply::Text(line.to_vec()),
        b'-' => Reply::Error(line.to_vec()),
        b':' => Reply::Int(int()?),
        b'$' => match int()? {
            -1 => Reply::Nil,
            n @ 0..=BULK => {
                let n = n as usize;
                let Some(text) = b.get(*at..*at + n + 2) else { return Ok(None) };
                let text = text.strip_suffix(b"\r\n").ok_or(Broken)?;
                *at += n + 2;
                Reply::Text(text.to_vec())
            }
            _ => return Err(Broken),
        },
        b'*' if depth > 0 => match int()? {
            -1 => Reply::Nil,
            n @ 0..=ITEMS => {
                // Grown as items arrive. The announced size is not proof of any data.
                let mut items = Vec::new();
                for _ in 0..n {
                    match parse_at(b, at, depth - 1)? {
                        Some(item) => items.push(item),
                        None => return Ok(None),
                    }
                }
                Reply::List(items)
            }
            _ => return Err(Broken),
        },
        _ => return Err(Broken),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_at_every_split() {
        let wire = b"$5\r\nfresh\r\n*3\r\n:-1\r\n$-1\r\n*1\r\n$0\r\n\r\n+OK\r\n-ERR x\r\n*-1\r\n";
        let all = [
            Reply::Text(b"fresh".to_vec()),
            Reply::List(vec![Reply::Int(-1), Reply::Nil, Reply::List(vec![Reply::Text(vec![])])]),
            Reply::Text(b"OK".to_vec()),
            Reply::Error(b"ERR x".to_vec()),
            Reply::Nil,
        ];
        for cut in 0..=wire.len() {
            let (mut used, mut seen) = (0, vec![]);
            for end in [cut, wire.len()] {
                loop {
                    let mut at = used;
                    let Some(reply) = parse(&wire[..end], &mut at).unwrap() else { break };
                    seen.push(reply);
                    used = at;
                }
            }
            assert_eq!(seen, all);
        }
    }

    #[test]
    fn broken_replies() {
        for bad in [
            "?\r\n",
            "\r\n",
            "+OK\n",
            ":x\r\n",
            "$-2\r\n",
            "$1\r\nabc",
            "$99999999999\r\n",
            ">1\r\n",
            "\n",
        ] {
            assert_eq!(parse(bad.as_bytes(), &mut 0), Err(Broken), "{bad:?}");
        }
        assert_eq!(parse("*1\r\n".repeat(9).as_bytes(), &mut 0), Err(Broken));
        assert_eq!(parse(&vec![b'+'; LINE + 2], &mut 0), Err(Broken));
    }

    #[test]
    fn arbitrary_bytes_never_panic() {
        let alphabet = b"+-:$*0123456789\r\n\r\n\r\nx";
        let mut state = 1u64;
        for _ in 0..200_000 {
            let mut text = [0; 14];
            for byte in &mut text {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                *byte = alphabet[(state >> 33) as usize % alphabet.len()];
            }
            let _ = parse(&text, &mut 0);
        }
    }
}
