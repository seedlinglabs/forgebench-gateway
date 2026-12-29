//! What the parser refuses, keeps and prints.
use bytes::Bytes;
use gw_json::{
    Body, JsonError, JsonText, MAX_JSON_DEPTH, Number, PyStyle, Splice, Value, py_dumps,
};

fn client(text: &str) -> Result<JsonText, JsonError> {
    JsonText::client(Bytes::copy_from_slice(text.as_bytes()))
}
fn provider(text: &str) -> JsonText {
    JsonText::provider(Bytes::copy_from_slice(text.as_bytes())).unwrap()
}

#[test]
fn refuses() {
    for bad in [
        "",
        " ",
        "{",
        "{}x",
        "NaN",
        "Infinity",
        "-",
        "01",
        "1.",
        ".5",
        "+1",
        "1e",
        "1e999",
        "-1e999",
        "tru",
        "[1,]",
        "[1 2]",
        "{\"a\":1,}",
        "{\"a\" 1}",
        "{'a':1}",
        "{a:1}",
        "\"\\x\"",
        "\"\n\"",
        "\"\\ud800\"",
        "\"\\udc00\"",
        "\"\\ud800\\u0041\"",
        "\"\\ud800\\ud800\"",
        "\"\\u12\"",
        "\"\\u+123\"",
        "\"\\",
        "\"x",
        "\u{feff}{}",
        "{\"a\":1,\"\\u0061\":2}",
        "[{\"b\":[{\"c\":1,\"c\":1}]}]",
    ] {
        assert!(client(bad).is_err(), "{bad}");
    }
    for bad in [&b"\"\xff\""[..], b"\"\xed\xa0\x80\"", b"\xef\xbb\xbf{}"] {
        assert!(JsonText::client(Bytes::copy_from_slice(bad)).is_err());
    }
    assert_eq!(client("[1, x]").unwrap_err(), JsonError { at: 4, what: "expected a value" });
}

#[test]
fn finds_duplicates_in_small_and_large_objects() {
    let many: String = (0..40).map(|i| format!("\"k{i}\":0,")).collect();
    assert!(client(&format!("{{{many}\"z\":0}}")).is_ok());
    for key in ["k0", "k15", "k16", "k39"] {
        assert!(client(&format!("{{{many}\"{key}\":0}}")).is_err(), "{key}");
    }
}

#[test]
fn depth_is_limited_on_every_path() {
    let nest = |n| "[".repeat(n) + &"]".repeat(n);
    let deepest = client(&nest(512)).unwrap();
    assert!(py_dumps(&deepest.value(), PyStyle::Compact).is_ok());
    assert!(client(&nest(513)).is_err());
    assert!(client(&format!("{{\"a\":{}}}", nest(511))).is_ok());
    assert!(client(&format!("{{\"a\":{}}}", nest(512))).is_err());
    assert!(client(&"[".repeat(1_000_000)).is_err());
}

#[test]
fn members_and_values() {
    let text = client(" {\"\\u0061\" : [1, 2] ,\"b\":\"\\ud83d\\ude00\\n\"} ").unwrap();
    assert_eq!(&text.bytes()[text.member("a").unwrap()], b"[1, 2]");
    assert_eq!(text.member("c"), None);
    assert_eq!(text.member_value("b"), Some("\u{1f600}\n".into()));
    assert_eq!(text.members().map(|(name, _)| name).collect::<Vec<_>>(), ["a", "b"]);
    assert_eq!(client("[1]").unwrap().members().len(), 0);
    assert!(!text.ambiguous());
    assert!(!format!("{text:?}").contains("1, 2"));
}

#[test]
fn the_last_duplicate_wins_for_providers() {
    let text = provider("{\"a\":1,\"b\":2,\"a\":3}");
    assert!(text.ambiguous());
    assert_eq!(&text.bytes()[text.member("a").unwrap()], b"3");
    assert_eq!(
        text.value(),
        Value::Object(vec![("a".into(), 3u64.into()), ("b".into(), 2u64.into())])
    );
    assert!(provider("[{\"a\":1,\"a\":1}]").ambiguous());
    assert!(!provider("[{\"a\":1},{\"a\":1}]").ambiguous());
}

#[test]
fn numbers() {
    let n = |text| Number::new(text).unwrap();
    assert!(n("12").is_int() && !n("1.0").is_int() && !n("1e2").is_int());
    assert_eq!((n("-0").as_u64(), n("-1").as_u64(), n("1.0").as_u64()), (Some(0), None, None));
    assert_eq!(n("18446744073709551615").as_u64(), Some(u64::MAX));
    assert_eq!(n("18446744073709551616").as_u64(), None);
    assert_eq!(n("-5").as_i64(), Some(-5));
    for bad in ["", "1 ", " 1", "1,", "NaN", "0x1", "1e999", "é"] {
        assert_eq!(Number::new(bad), None, "{bad}");
    }
    assert_eq!(Number::from_f64(f64::NAN), None);
    assert_eq!(Number::from_f64(1.0).unwrap().as_str(), "1.0");
}

#[test]
fn value_edits() {
    let mut value = client("{\"a\":1,\"b\":2}").unwrap().value();
    assert!(value.set("a", Value::Null) && value.set("c", true.into()));
    assert_eq!(value.remove("b").and_then(|v| v.as_u64()), Some(2));
    assert_eq!(value.get("c").and_then(Value::as_bool), Some(true));
    assert!(value.get("a").is_some_and(Value::is_null));
    assert!(!Value::Null.set("a", Value::Null));
}

fn text(splice: &Splice) -> String {
    let all = splice.parts().concat();
    assert_eq!(all.len(), splice.len());
    String::from_utf8(all).unwrap()
}

#[test]
fn splices_in_any_order() {
    let mut splice = Splice::new(Bytes::from_static(b"0123456789"));
    for (span, with) in
        [(8..10, "END"), (2..4, "_"), (4..4, "a"), (4..4, "b"), (4..5, ""), (2..2, "<")]
    {
        splice.replace(span, Bytes::from_static(with.as_bytes()));
    }
    assert!(splice.is_valid());
    assert_eq!(text(&splice), "01<_ab567END");
    let (start, end) = (6, 5);
    for bad in [3..3, 3..5, 0..10, 9..9, 1..3, 10..11, start..end, usize::MAX..usize::MAX] {
        let mut splice = splice.clone();
        splice.replace(bad.clone(), Bytes::from_static(b"!"));
        assert!(!splice.is_valid() && splice.is_empty(), "{bad:?}");
    }
    assert_eq!(Body::Spliced(splice).to_bytes(), "01<_ab567END");
}

#[test]
fn an_empty_body_has_no_parts() {
    let mut splice = Splice::new(Bytes::from_static(b"ab"));
    splice.replace(0..2, Bytes::new());
    assert!(splice.is_valid() && splice.is_empty() && splice.parts().is_empty());
    assert!(Body::Owned(Bytes::new()).parts().is_empty());
}

#[test]
fn number_limits_match_python() {
    assert!(client(&format!("-{}", "9".repeat(4300))).is_ok());
    assert!(client(&"9".repeat(4301)).is_err());
    assert_eq!(provider("1e999").value().as_number().map(Number::as_f64), Some(f64::INFINITY));
}

fn dump(text: &str, style: PyStyle) -> String {
    let text = JsonText::client(text.to_owned().into()).unwrap();
    py_dumps(&text.value(), style).unwrap()
}

#[test]
fn styles() {
    let text = "{\"b\":[1,-0,2.50],\"\\ud83d\\ude00\":\"\u{7f}é\\u0001/\\\"\\\\\",\"a\":{}}";
    let ascii = r#""\ud83d\ude00":"\u007f\u00e9\u0001/\"\\""#;
    assert_eq!(dump(text, PyStyle::Compact), format!(r#"{{"b":[1,0,2.5],{ascii},"a":{{}}}}"#));
    assert_eq!(
        dump(text, PyStyle::CanonicalSorted),
        format!(r#"{{"a":{{}},"b":[1,0,2.5],{ascii}}}"#)
    );
    assert_eq!(
        dump(text, PyStyle::Default),
        r#"{"b": [1, 0, 2.5], "\ud83d\ude00": "\u007f\u00e9\u0001/\"\\", "a": {}}"#
    );
    let unicode = "\"\u{1f600}\":\"\u{7f}é\\u0001/\\\"\\\\\"";
    assert_eq!(
        dump(text, PyStyle::CompactUnicode),
        format!("{{\"b\":[1,0,2.5],{unicode},\"a\":{{}}}}")
    );
}

#[test]
fn floats_print_like_python() {
    for (text, want) in [
        ("1.0", "1.0"),
        ("-0.0", "-0.0"),
        ("1e2", "100.0"),
        ("0.0001", "0.0001"),
        ("0.00001", "1e-05"),
        ("1.5e-7", "1.5e-07"),
        ("1e15", "1000000000000000.0"),
        ("1e16", "1e+16"),
        ("1.25e22", "1.25e+22"),
        ("1e100", "1e+100"),
        ("5e-324", "5e-324"),
        ("1e-400", "0.0"),
        ("0.1", "0.1"),
        ("-12.5", "-12.5"),
        ("0.00123", "0.00123"),
        ("1832919029306661.25", "1832919029306661.2"),
        ("1832919029306661.75", "1832919029306661.8"),
        ("123456789012345678.0", "1.2345678901234568e+17"),
        ("9007199254740993.0", "9007199254740992.0"),
    ] {
        assert_eq!(dump(text, PyStyle::Compact), want);
    }
    let big = "9".repeat(4000);
    assert_eq!(dump(&big, PyStyle::Compact), big);
}

#[test]
fn built_trees_can_fail_but_not_overflow_the_stack() {
    let mut value = Value::Null;
    for _ in 0..=2 * MAX_JSON_DEPTH {
        value = Value::Array(vec![value]);
    }
    assert_eq!(py_dumps(&value, PyStyle::Compact).unwrap_err().what, "nested too deeply");
}
