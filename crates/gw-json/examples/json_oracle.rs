//! Answers cases from tests/oracle.py. In: mode, u32 length, text. Out: u32 length, answer.
//! An answer starts with `E` and the reason, or with `K` or `A` (a key repeats) and the value in
//! all six styles, each followed by a byte that no output holds.
use bytes::Bytes;
use gw_json::{JsonText, PyStyle, py_dumps};
use std::io::{Read, Write};

const STYLES: [PyStyle; 6] = [
    PyStyle::CanonicalSorted,
    PyStyle::CanonicalSortedUnicode,
    PyStyle::Compact,
    PyStyle::Default,
    PyStyle::DefaultUnicode,
    PyStyle::CompactUnicode,
];

fn answer(mode: u8, text: Bytes) -> Vec<u8> {
    let parsed = if mode == b'C' { JsonText::client(text) } else { JsonText::provider(text) };
    let text = match parsed {
        Ok(text) => text,
        Err(e) => return format!("E{}", e.what).into_bytes(),
    };
    let value = text.value();
    // The spans must lead to the same value.
    if let Some(members) = text.members_at(text.root()) {
        for (name, _) in &members {
            let span = text.member(name).expect("a listed member");
            let last = members.iter().rev().find(|(n, _)| n == name).expect("itself");
            assert_eq!(span, last.1);
            assert_eq!(text.value_at(span).as_ref(), value.get(name));
        }
    }
    if let Some(items) = text.elements_at(text.root()) {
        let items = items.into_iter().map(|span| text.value_at(span).expect("a listed element"));
        assert_eq!(gw_json::Value::Array(items.collect()), value);
    }
    let mut out = vec![if text.ambiguous() { b'A' } else { b'K' }];
    for style in STYLES {
        match py_dumps(&value, style) {
            Ok(text) => out.extend(text.into_bytes()),
            Err(e) => out.extend(format!("E{}", e.what).into_bytes()),
        }
        out.push(0xff);
    }
    out
}

fn main() -> std::io::Result<()> {
    let mut input = Vec::new();
    std::io::stdin().lock().read_to_end(&mut input)?;
    let mut input = Bytes::from(input);
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    while input.len() >= 5 {
        let head = input.split_to(5);
        let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
        let reply = answer(head[0], input.split_to(len));
        out.write_all(&(reply.len() as u32).to_le_bytes())?;
        out.write_all(&reply)?;
    }
    Ok(())
}
