use bytes::Bytes;
use gw_json::{JsonText, PyStyle, Value, py_dumps, what};

fn client(text: impl AsRef<[u8]>) -> Result<JsonText, &'static str> {
    JsonText::client(Bytes::copy_from_slice(text.as_ref())).map_err(|e| e.what)
}

fn provider(text: impl AsRef<[u8]>) -> Result<JsonText, &'static str> {
    JsonText::provider(Bytes::copy_from_slice(text.as_ref())).map_err(|e| e.what)
}

#[test]
fn number_limits_are_pythons() {
    let one = |n: usize| "1".repeat(n);
    for (text, client_says, provider_says) in [
        (one(4300), None, None),
        (format!("-{}", one(4300)), None, None),
        (one(4301), Some(what::LONG_INTEGER), Some(what::LONG_INTEGER)),
        ("1e308".into(), None, None),
        ("1e309".into(), Some(what::INFINITE), None),
        // The shortest texts that overflow with a two-digit exponent.
        (format!("{}e99", one(210)), None, None),
        (format!("{}e99", "9".repeat(210)), Some(what::INFINITE), None),
        (format!("{}.0", one(309)), None, None),
        (format!("{}.0", one(310)), Some(what::INFINITE), None),
        (format!("0.{}1e999", "0".repeat(995)), None, None),
    ] {
        assert_eq!(client(&text).err(), client_says, "{text}");
        assert_eq!(provider(&text).err(), provider_says, "{text}");
    }
    let huge = provider("[1e999]").unwrap().value();
    assert_eq!(py_dumps(&huge, PyStyle::Default).unwrap_err().what, what::INFINITE);
}

#[test]
fn the_deepest_text_can_be_built_and_printed() {
    for (open, close) in [("[", "]"), ("{\"a\":", "}")] {
        let nest = |n: usize| format!("{}[]{}", open.repeat(n), close.repeat(n));
        let text = client(nest(511)).unwrap();
        assert_eq!(py_dumps(&text.value(), PyStyle::Compact).unwrap(), nest(511));
        assert_eq!(client(nest(512)).err(), Some(what::DEPTH));
        assert_eq!(provider(nest(512)).err(), Some(what::DEPTH));
        // Two parsed values inside each other still print. Anything built deeper is refused.
        let mut value = text.value();
        for _ in 0..512 {
            value = Value::Array(vec![value]);
        }
        assert!(py_dumps(&value, PyStyle::Compact).is_ok());
        value = Value::Array(vec![value]);
        assert_eq!(py_dumps(&value, PyStyle::Compact).unwrap_err().what, what::DEPTH);
    }
}

/// Every escape, end and error at every offset of a block, against a parser that knows no blocks.
#[test]
fn strings_do_not_depend_on_alignment() {
    let pieces = [
        "\\n",
        "\\\\",
        "\\\\\\\"",
        "\\u00e9",
        "\\ud83d\\ude00",
        "é",
        "😀",
        "\\",
        "\\u",
        "\\u12",
        "\\ud83d",
        "\\ud83d\\u0041",
        "\\x",
        "\n",
        "\"",
        "\\\\\\\\\\n",
        "\u{7f}",
    ];
    for before in 0..130 {
        for piece in pieces {
            for after in [0, 1, 2, 5, 70] {
                let text = format!("[\"{}{piece}{}\"]", "a".repeat(before), "b".repeat(after));
                let theirs: Option<Vec<String>> = serde_json::from_str(&text).ok();
                let ours = client(&text).ok().map(|t| t.value());
                let theirs =
                    theirs.map(|t| Value::Array(t.iter().map(|s| s.as_str().into()).collect()));
                assert_eq!(ours, theirs, "{text}");
            }
        }
    }
}

#[test]
fn spans_lead_to_the_source() {
    let source =
        " { \"a\" : [1, {\"b\":[]} ,\"x\\n\"] , \"\\u006dodel\":\"m\\u00e9\", \"n\": -0 } \n";
    let text = client(source).unwrap();
    let at = |span: std::ops::Range<usize>| &source[span];
    assert_eq!(at(text.root()), source.trim());
    assert_eq!(at(text.member("model").unwrap()), "\"m\\u00e9\"");
    assert_eq!(text.string_at(text.member("model").unwrap()).unwrap(), "mé");
    assert_eq!(at(text.member("n").unwrap()), "-0");
    assert_eq!((text.member("b"), text.member("\\u006dodel")), (None, None));
    let items = text.elements_at(text.member("a").unwrap()).unwrap();
    let items: Vec<_> = items.into_iter().map(at).collect();
    assert_eq!(items, ["1", "{\"b\":[]}", "\"x\\n\""]);
    let names: Vec<_> =
        text.members_at(text.root()).unwrap().into_iter().map(|(name, _)| name).collect();
    assert_eq!(names, ["a", "model", "n"]);
    assert_eq!(text.members().map(|(name, _)| name).collect::<Vec<_>>(), names);
    // Spans from elsewhere answer with nothing, or nonsense, but never panic.
    #[allow(clippy::reversed_empty_ranges)]
    for from in 0..source.len() + 3 {
        for to in 0..source.len() + 3 {
            let _ = (text.members_at(from..to), text.elements_at(from..to));
            let _ = (text.string_at(from..to), text.value_at(from..to));
        }
    }
}

#[test]
fn the_last_repeated_key_wins_in_the_first_place() {
    let source = "{\"a\":1,\"b\":{\"c\":2,\"\\u0063\":3},\"\\u0061\":4}";
    assert_eq!(client(source).err(), Some(what::REPEATED));
    let text = provider(source).unwrap();
    assert!(text.ambiguous() && !provider("{\"a\":[{\"a\":1},{\"a\":1}]}").unwrap().ambiguous());
    assert_eq!(&source[text.member("a").unwrap()], "4");
    assert_eq!(text.members().map(|(name, _)| name).collect::<Vec<_>>(), ["a", "b"]);
    assert_eq!(py_dumps(&text.value(), PyStyle::Compact).unwrap(), "{\"a\":4,\"b\":{\"c\":3}}");
}

#[test]
fn repeats_are_found_in_objects_of_any_size() {
    for size in [1, 2, 11, 12, 13, 14, 40, 5000] {
        let members: Vec<String> = (0..size).map(|i| format!("\"key number {i}\":{i}")).collect();
        let members = members.join(",");
        assert!(client(format!("{{{members}}}")).is_ok());
        for repeat in [0, size / 2, size - 1] {
            let text = format!("{{{members},\"\\u006bey number {repeat}\":0}}");
            assert_eq!(client(text).err(), Some(what::REPEATED), "{size} {repeat}");
        }
    }
}

#[test]
fn errors_say_where() {
    let at = |text: &[u8]| {
        let e = JsonText::client(Bytes::copy_from_slice(text)).unwrap_err();
        (e.at, e.what)
    };
    assert_eq!(at(b"{\"a\":1,}"), (7, what::KEY));
    assert_eq!(at(b"[1] x"), (4, what::TRAILING));
    assert_eq!(at(b"\"abc"), (4, what::UNTERMINATED));
    assert_eq!(at("\u{feff}{}".as_bytes()), (0, what::VALUE));
    let mut long = format!("[\"{}é", "a".repeat(200)).into_bytes();
    long.extend(b"\xed\xa0\x80\"]");
    assert_eq!(at(&long), (204, what::UTF8));
}
