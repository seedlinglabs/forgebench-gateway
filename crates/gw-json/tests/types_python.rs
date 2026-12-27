//! The differential test of `gw-types`: 200,000 texts against the Python gateway.
//!
//! Needs `python3` with the gateway's dependencies and its source on `PYTHONPATH`:
//! `PYTHONPATH=/p/src cargo test --test types_python -- --ignored`

use bytes::Bytes;
use gw_json::{JsonText, PyStyle, py_dumps};
use std::fmt::Write as _;
use std::io::Write as _;
use std::process::{Command, Stdio};

const CASES: usize = 200_000;

/// One hex line in, one line out: `-` for a refusal, else the hex of the six texts.
const PYTHON: &str = r#"
import json, sys
from forgebench_gateway.providers.request_json import strict_json
for line in sys.stdin:
    try:
        value = strict_json(bytes.fromhex(line))
    except (ValueError, RecursionError):
        print("-")
        continue
    short = {"separators": (",", ":")}
    texts = [
        json.dumps(value, sort_keys=True, **short),
        json.dumps(value, sort_keys=True, ensure_ascii=False, **short),
        json.dumps(value, **short), json.dumps(value),
        json.dumps(value, ensure_ascii=False), json.dumps(value, ensure_ascii=False, **short),
    ]
    print("\n".join(texts).encode().hex())
"#;

const STYLES: [PyStyle; 6] = [
    PyStyle::CanonicalSorted,
    PyStyle::CanonicalSortedUnicode,
    PyStyle::Compact,
    PyStyle::Default,
    PyStyle::DefaultUnicode,
    PyStyle::CompactUnicode,
];

struct Random(u64);
impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }
}

fn string(r: &mut Random, out: &mut String) {
    out.push('"');
    for _ in 0..r.below(5) {
        out.push_str(r.pick(&[
            "a",
            "Z",
            "~",
            "\u{7f}",
            "\u{80}",
            "é",
            "\u{2028}",
            "\u{ffff}",
            "😀",
            "/",
            "\\/",
            "\\\"",
            "\\\\",
            "\\b",
            "\\f",
            "\\n",
            "\\r",
            "\\t",
            "\\u0000",
            "\\u001F",
            "\\u00e9",
            "\\ud83d\\ude00",
            "\\uDBFF\\uDFFF",
            "\\uffff",
        ]));
    }
    out.push('"');
}

fn number(r: &mut Random, out: &mut String) {
    if r.below(2) == 0 {
        // Any finite double, so every exponent is reached.
        let value = f64::from_bits((r.below(usize::MAX) as u64) ^ ((r.below(2) as u64) << 63));
        if value.is_finite() {
            let _ = if r.below(2) == 0 { write!(out, "{value:e}") } else { write!(out, "{value:?}") };
            return;
        }
    }
    if r.below(8) == 0 {
        // Quarters just below 2^51 lie halfway between two shortest texts.
        let _ = write!(out, "{}{}", (1 << 50) + r.below(1 << 50), r.pick(&[".25", ".75", ".5"]));
        return;
    }
    if r.below(3) == 0 {
        out.push('-');
    }
    let bits = r.below(63);
    let _ = write!(out, "{}", r.below(1 << bits));
    if r.below(3) == 0 {
        out.push_str(&"7".repeat(r.below(40)));
    }
    if r.below(2) == 0 {
        let _ = write!(out, ".{:04}", r.below(10_000));
    }
    if r.below(3) == 0 {
        let _ = write!(out, "{}{}{}", r.pick(&["e", "E"]), r.pick(&["", "+", "-"]), r.below(330));
    }
}

fn value(r: &mut Random, depth: usize, out: &mut String) {
    match r.below(if depth > 4 { 5 } else { 9 }) {
        0 | 1 => number(r, out),
        2 | 3 => string(r, out),
        4 => out.push_str(r.pick(&["true", "false", "null"])),
        5 | 6 => {
            out.push('[');
            for i in 0..r.below(4) {
                out.push_str(if i > 0 { "," } else { "" });
                value(r, depth + 1, out);
            }
            out.push(']');
        }
        _ => {
            out.push('{');
            for i in 0..r.below(4) {
                out.push_str(if i > 0 { ", " } else { "" });
                string(r, out);
                out.push_str(r.pick(&[":", " : ", ":\n\t"]));
                value(r, depth + 1, out);
            }
            out.push('}');
        }
    }
}

fn mutate(r: &mut Random, bytes: &mut Vec<u8>) {
    let alphabet = b"{}[]\",:\\u0de-+.1 tnfaNI\n\x00\xc3\xa9\xed\xff";
    for _ in 0..1 + r.below(2) {
        if bytes.is_empty() {
            return;
        }
        let at = r.below(bytes.len());
        match r.below(3) {
            0 => bytes[at] = alphabet[r.below(alphabet.len())],
            1 => bytes.insert(at, alphabet[r.below(alphabet.len())]),
            _ => drop(bytes.remove(at)),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

#[test]
#[ignore = "needs the Python gateway"]
fn parser_and_output_agree_with_python() {
    let mut r = Random(0x9e37_79b9_7f4a_7c15);
    let cases: Vec<Vec<u8>> = (0..CASES)
        .map(|i| {
            let mut text = String::new();
            value(&mut r, 0, &mut text);
            let mut bytes = text.into_bytes();
            if i % 2 == 1 {
                mutate(&mut r, &mut bytes);
            }
            bytes
        })
        .collect();

    let mut python = Command::new("python3")
        .args(["-c", PYTHON])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("python3");
    let mut input = python.stdin.take().expect("stdin");
    let lines: String = cases.iter().map(|case| hex(case) + "\n").collect();
    let writer = std::thread::spawn(move || input.write_all(lines.as_bytes()));
    let output = python.wait_with_output().expect("python output");
    writer.join().expect("writer").expect("write");
    assert!(output.status.success());

    let answers = String::from_utf8(output.stdout).expect("hex");
    assert_eq!(answers.lines().count(), CASES);
    let mut accepted = 0;
    for (case, want) in cases.iter().zip(answers.lines()) {
        let got = JsonText::client(Bytes::copy_from_slice(case)).map_or("-".to_owned(), |text| {
            accepted += 1;
            let value = text.value();
            hex(STYLES.map(|style| py_dumps(&value, style).expect("dump")).join("\n").as_bytes())
        });
        assert_eq!(got, want, "{:?}", String::from_utf8_lossy(case));
    }
    println!("{CASES} texts, {accepted} accepted by both");
    assert!(accepted > CASES / 2 && accepted < CASES);
}
