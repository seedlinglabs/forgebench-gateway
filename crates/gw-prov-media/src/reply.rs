//! Provider replies. Everything kept is copied as the provider wrote it, never rebuilt.
//!
//! A reply that fails a check here has an accepted request behind it, so it may be billed. Its
//! hold stays pending.

use crate::text::{quoted, short, visible};
use bytes::Bytes;
use gw_json::{JsonText, PyStyle, Value, py_dumps};
use gw_types::{
    BufferedReply, GatewayError, Outcome, Proof, ReplyHead, ReplyReader, State, StreamStage,
};
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

type Span = Range<usize>;

/// What the provider answers with and what the client gets.
#[derive(Clone, Debug)]
pub(crate) enum Format {
    Images { edit: bool },
    Speech,
    Transcription { verbose: bool },
    Translation { verbose: bool },
    Mistral,
    Deepgram { language: Option<Box<str>> },
}

pub(crate) struct Reader {
    pub(crate) format: Format,
    pub(crate) alias: Arc<str>,
    /// Characters of a speech request.
    pub(crate) characters: u64,
}

impl ReplyReader for Reader {
    fn buffered(
        self: Box<Self>,
        head: &ReplyHead,
        body: Bytes,
    ) -> Result<BufferedReply, GatewayError> {
        let (mime, body, proof) = match &self.format {
            Format::Speech => {
                let mime = speech_type(head).filter(|_| !body.is_empty());
                let Some(mime) = mime else {
                    return Err(rejected("Unexpected speech provider response"));
                };
                // The length of the input is exact, whatever the audio is.
                (mime, body, Proof::FinalUnits(self.characters))
            }
            format => {
                // No price exists for these units, so nothing may be charged.
                (JSON, json(format, &self.alias, body)?, Proof::Unknown)
            }
        };
        let outcome = Outcome { state: State::Complete, status: Some(head.status), proof };
        Ok(BufferedReply { status: head.status, mime, body, outcome })
    }

    fn stream(self: Box<Self>, _: &ReplyHead) -> Box<dyn StreamStage> {
        Box::new(NoStream)
    }
}

/// These routes never ask for a stream.
struct NoStream;

impl StreamStage for NoStream {
    fn feed(&mut self, _: &[u8], _: &mut Vec<u8>) -> Result<(), GatewayError> {
        Err(rejected("Unexpected provider stream"))
    }
    fn finish(&mut self, _: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        Err(rejected("Unexpected provider stream"))
    }
    fn failure(&mut self, _: &GatewayError, _: &mut Vec<u8>) {}
}

const JSON: &str = "application/json";

/// A 502 without `x-should-retry`, as Python answers when an adapter refuses a reply.
fn rejected(message: &'static str) -> GatewayError {
    GatewayError { status: Some(502), ..GatewayError::transport(message) }
}

/// The media type of an audio reply.
fn speech_type(head: &ReplyHead) -> Option<&'static str> {
    let values: Vec<&str> = head
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| &**value)
        .collect();
    let joined = values.join(", ");
    let mime = gw_types::text::strip(joined.split(';').next().unwrap_or_default()).to_lowercase();
    if mime == OCTETS {
        return Some(OCTETS);
    }
    // Only a well-formed name reaches the client. The audio is paid, so it goes out either way.
    let subtype = mime.strip_prefix("audio/")?;
    Some(if is_token(subtype) { known(&mime) } else { OCTETS })
}

/// A name by RFC 9110, which can't end a header or hold a list, a quote or markup.
fn is_token(name: &str) -> bool {
    let symbol = |c: u8| b"!#$%&'*+-.^_`|~".contains(&c);
    !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || symbol(c))
}

const OCTETS: &str = "application/octet-stream";

/// `BufferedReply` takes only fixed text. Rare types are kept for good, but only a few of them:
/// the provider chooses these names.
fn known(mime: &str) -> &'static str {
    const COMMON: [&str; 9] = [
        "audio/mpeg",
        "audio/wav",
        "audio/pcm",
        "audio/opus",
        "audio/ogg",
        "audio/flac",
        "audio/aac",
        "audio/mp3",
        OCTETS,
    ];
    const MOST: usize = 64;
    const LONGEST: usize = 128;
    static RARE: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
    if let Some(found) = COMMON.iter().find(|known| **known == mime) {
        return found;
    }
    let mut rare = RARE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(found) = rare.iter().find(|known| **known == mime) {
        return found;
    }
    if rare.len() >= MOST || mime.len() > LONGEST {
        return OCTETS;
    }
    let kept: &'static str = String::from(mime).leak();
    rare.push(kept);
    kept
}

/// A parsed reply in which no object repeats a member.
struct Doc {
    text: JsonText,
    /// Whether the client's parser would take it. If not, it has a number beyond a double.
    finite: bool,
}

impl Doc {
    fn parse(body: Bytes) -> Option<Self> {
        if let Ok(text) = JsonText::client(body.clone()) {
            return Some(Self { text, finite: true });
        }
        let text = JsonText::provider(body).ok()?;
        if !text.ambiguous() {
            return Some(Self { text, finite: false });
        }
        let mut plain = String::with_capacity(text.bytes().len());
        write(&text.value(), &mut plain);
        let text = JsonText::provider(plain.into()).ok()?;
        let finite = JsonText::client(text.bytes().clone()).is_ok();
        Some(Self { text, finite })
    }

    fn raw(&self, span: &Span) -> &[u8] {
        self.text.bytes().get(span.clone()).unwrap_or_default()
    }

    /// The members of an object, or None for anything else.
    fn object(&self, span: &Span) -> Option<Vec<(std::borrow::Cow<'_, str>, Span)>> {
        self.text.members_at(span.clone())
    }

    fn get(&self, span: &Span, name: &str) -> Option<Span> {
        self.object(span)?.into_iter().find(|(key, _)| key == name).map(|(_, at)| at)
    }

    fn list(&self, span: &Span) -> Option<Vec<Span>> {
        self.text.elements_at(span.clone())
    }

    fn string(&self, span: &Span) -> Option<std::borrow::Cow<'_, str>> {
        self.text.string_at(span.clone())
    }

    fn is_object(&self, span: &Span) -> bool {
        self.raw(span).starts_with(b"{")
    }

    fn is_null(&self, span: &Span) -> bool {
        self.raw(span) == b"null"
    }

    fn number(&self, span: &Span) -> Option<Num<'_>> {
        let text = std::str::from_utf8(self.raw(span)).ok()?;
        text.starts_with(|c: char| c == '-' || c.is_ascii_digit()).then_some(Num(text))
    }
}

/// Like `json.dumps`, but numbers stay as they are, even those beyond a double.
fn write(value: &Value, out: &mut String) {
    match value {
        Value::Number(n) => out.push_str(n.as_str()),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write(item, out);
            }
            out.push(']');
        }
        Value::Object(members) => {
            out.push('{');
            for (i, (key, member)) in members.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&quoted(key));
                out.push(':');
                write(member, out);
            }
            out.push('}');
        }
        // Null, true, false and strings always print.
        other => out.push_str(&py_dumps(other, PyStyle::CompactUnicode).unwrap_or_default()),
    }
}

/// The text of a JSON number.
#[derive(Clone, Copy)]
struct Num<'a>(&'a str);

impl Num<'_> {
    fn is_int(self) -> bool {
        !self.0.contains(['.', 'e', 'E'])
    }

    fn float(self) -> f64 {
        self.0.parse().unwrap_or(f64::NAN)
    }

    /// The digits, if `type(n) is int and n >= 0`.
    fn count(self) -> Option<Self> {
        match self.0 {
            "-0" => Some(Num("0")),
            n => (self.is_int() && !n.starts_with('-')).then_some(self),
        }
    }

    /// `self + other == sum` for counts of any length.
    fn adds_up(self, other: Self, sum: Self) -> bool {
        let digit = |n: Self, at: usize| {
            n.0.len()
                .checked_sub(at + 1)
                .and_then(|i| n.0.as_bytes().get(i))
                .map_or(0, |b| b - b'0')
        };
        let mut carry = 0;
        let longest = self.0.len().max(other.0.len()).max(sum.0.len());
        (0..longest).all(|at| {
            let total = digit(self, at) + digit(other, at) + carry;
            carry = total / 10;
            total % 10 == digit(sum, at)
        }) && carry == 0
    }

    /// `self < other`. Python compares integers and floats exactly. Both must be finite.
    fn less(self, other: Self) -> bool {
        match (self.is_int(), other.is_int()) {
            (true, true) => {
                let (a, b) = (self.0.trim_start_matches('-'), other.0.trim_start_matches('-'));
                let negative = |n: &str, digits: &str| n.starts_with('-') && digits != "0";
                let order = (a.len(), a).cmp(&(b.len(), b));
                match (negative(self.0, a), negative(other.0, b)) {
                    (true, false) => true,
                    (false, true) => false,
                    (false, false) => order.is_lt(),
                    (true, true) => order.is_gt(),
                }
            }
            (true, false) => compare(self, other.float()).is_lt(),
            (false, true) => compare(other, self.float()).is_gt(),
            (false, false) => self.float() < other.float(),
        }
    }
}

/// A finite integer against a finite float, exactly.
fn compare(int: Num, float: f64) -> std::cmp::Ordering {
    let near = int.float();
    match near.total_cmp(&float) {
        // `near` is the closest double. If it equals the float, the digits decide.
        _ if near == float => {
            let digits = format!("{float:.0}");
            let digits = Num(if digits == "-0" { "0" } else { &digits });
            if int.less(digits) {
                std::cmp::Ordering::Less
            } else if digits.less(int) {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        }
        order => order,
    }
}

/// Members for the client, in order.
struct Out(Vec<u8>);

impl Out {
    fn new() -> Self {
        Self(b"{".to_vec())
    }

    fn put(&mut self, name: &str, value: &[u8]) {
        if self.0.len() > 1 {
            self.0.push(b',');
        }
        self.0.push(b'"');
        self.0.extend_from_slice(name.as_bytes());
        self.0.extend_from_slice(b"\":");
        self.0.extend_from_slice(value);
    }

    fn finish(mut self) -> Vec<u8> {
        self.0.push(b'}');
        self.0
    }
}

fn json(format: &Format, alias: &str, body: Bytes) -> Result<Bytes, GatewayError> {
    let invalid = match format {
        Format::Mistral => "Invalid Mistral transcription response",
        Format::Deepgram { .. } => "Invalid Deepgram transcription response",
        _ => "Invalid JSON from provider",
    };
    let doc = Doc::parse(body).ok_or_else(|| rejected(invalid))?;
    let out = match format {
        Format::Images { edit } => images(&doc, alias, *edit)?,
        Format::Transcription { verbose } => {
            let extra = ["duration", "segments", "words", "language", "task"];
            transcript(&doc, &[], if *verbose { &extra } else { &[] })
                .ok_or_else(|| rejected("Unexpected transcription response"))?
        }
        Format::Translation { verbose } => {
            let extra = ["segments", "language", "task"];
            transcript(&doc, &["duration"], if *verbose { &extra } else { &[] })
                .ok_or_else(|| rejected("Unexpected translation response"))?
        }
        Format::Mistral => mistral(&doc).ok_or_else(|| rejected(invalid))?,
        Format::Deepgram { language } => {
            deepgram(&doc, language.as_deref()).ok_or_else(|| rejected(invalid))?
        }
        Format::Speech => return Err(rejected("Unexpected speech provider response")),
    };
    let out = Bytes::from(out);
    if !doc.finite && JsonText::client(out.clone()).is_err() {
        let message = "Upstream response could not be encoded as JSON";
        return Err(GatewayError::reply_rejected(message));
    }
    Ok(out)
}

/// The whole reply with the alias as its model.
fn images(doc: &Doc, alias: &str, edit: bool) -> Result<Vec<u8>, GatewayError> {
    let texts = if edit {
        ["Unexpected image edit response", "Invalid edited image data"]
    } else {
        ["Unexpected image response", "Invalid image data"]
    };
    let root = doc.text.root();
    let members = doc.object(&root).ok_or_else(|| rejected(texts[0]))?;
    let get = |name: &str| members.iter().find(|(key, _)| key == name).map(|(_, span)| span);
    if get("error").is_some() {
        return Err(rejected(texts[0]));
    }
    let image = |span: &Span| {
        doc.object(span).is_some_and(|item| {
            let text = |name: &str| {
                item.iter()
                    .any(|(key, at)| key == name && doc.string(at).is_some_and(|s| visible(&s)))
            };
            !item.iter().any(|(key, _)| key == "error") && (text("b64_json") || text("url"))
        })
    };
    let data = get("data").and_then(|span| doc.list(span));
    if !data.is_some_and(|items| !items.is_empty() && items.iter().all(image)) {
        return Err(rejected(texts[1]));
    }
    if get("usage").is_some_and(|usage| !valid_usage(doc, usage)) {
        return Err(rejected("Invalid image usage"));
    }
    let alias = quoted(alias);
    let whole = doc.raw(&root);
    let mut out = Vec::with_capacity(whole.len() + alias.len() + 16);
    if let Some(model) = get("model") {
        out.extend_from_slice(doc.raw(&(root.start..model.start)));
        out.extend_from_slice(alias.as_bytes());
        out.extend_from_slice(doc.raw(&(model.end..root.end)));
    } else {
        // `data` is there, so the object isn't empty.
        out.extend_from_slice(whole.strip_suffix(b"}").unwrap_or(whole));
        out.extend_from_slice(b",\"model\":");
        out.extend_from_slice(alias.as_bytes());
        out.push(b'}');
    }
    Ok(out)
}

fn valid_usage(doc: &Doc, usage: &Span) -> bool {
    let count = |span: &Span| doc.number(span).and_then(Num::count);
    let get = |name: &str| doc.get(usage, name);
    let total = |name: &str| get(name).and_then(|span| count(&span));
    let details = |name: &str| {
        get(name).is_none_or(|span| {
            doc.object(&span).is_some_and(|items| items.iter().all(|(_, at)| count(at).is_some()))
        })
    };
    let (Some(input), Some(output)) = (total("input_tokens"), total("output_tokens")) else {
        return false;
    };
    details("input_tokens_details")
        && details("output_tokens_details")
        && total("total_tokens").is_some_and(|sum| input.adds_up(output, sum))
}

/// `text`, then `first`, then a usage object, then `last`, as far as they exist.
fn transcript(doc: &Doc, first: &[&str], last: &[&str]) -> Option<Vec<u8>> {
    let members = doc.object(&doc.text.root())?;
    let get = |name: &str| members.iter().find(|(key, _)| key == name).map(|(_, span)| span);
    let text = get("text").filter(|span| doc.string(span).is_some())?;
    if get("error").is_some() {
        return None;
    }
    let mut out = Out::new();
    out.put("text", doc.raw(text));
    let mut copy = |names: &[&str]| {
        for name in names {
            if let Some(span) = get(name).filter(|s| *name != "usage" || doc.is_object(s)) {
                out.put(name, doc.raw(span));
            }
        }
    };
    copy(first);
    copy(&["usage"]);
    copy(last);
    Some(out.finish())
}

/// A finite number of at least zero.
fn seconds<'a>(doc: &'a Doc, span: Option<Span>) -> Option<Num<'a>> {
    let n = doc.number(&span?)?;
    (n.float().is_finite() && !n.less(Num("0"))).then_some(n)
}

fn mistral(doc: &Doc) -> Option<Vec<u8>> {
    let members = doc.object(&doc.text.root())?;
    let get = |name: &str| members.iter().find(|(key, _)| key == name).map(|(_, span)| span);
    let text = get("text").filter(|span| doc.string(span).is_some())?;
    if get("error").is_some() {
        return None;
    }
    let mut out = Out::new();
    out.put("text", doc.raw(text));
    if let Some(language) = get("language") {
        if !doc.is_null(language) && !doc.string(language).is_some_and(|s| short(&s, 64)) {
            return None;
        }
        out.put("language", doc.raw(language));
    }
    let length = get("usage").and_then(|usage| doc.get(usage, "prompt_audio_seconds"));
    if let Some(length) = length.filter(|span| !doc.is_null(span)) {
        out.put("duration", seconds(doc, Some(length))?.0.as_bytes());
    }
    if let Some(segments) = get("segments") {
        for segment in doc.list(segments)? {
            doc.string(&doc.get(&segment, "text")?)?;
            let start = seconds(doc, doc.get(&segment, "start"))?;
            if seconds(doc, doc.get(&segment, "end"))?.less(start) {
                return None;
            }
        }
        out.put("segments", doc.raw(segments));
    }
    Some(out.finish())
}

fn deepgram(doc: &Doc, language: Option<&str>) -> Option<Vec<u8>> {
    let root = doc.text.root();
    if doc.object(&root)?.iter().any(|(key, _)| key == "error" || key == "err_code") {
        return None;
    }
    let first = |span: Span, name: &str| doc.list(&doc.get(&span, name)?)?.into_iter().next();
    let channel = first(doc.get(&root, "results")?, "channels")?;
    let alternative = first(channel.clone(), "alternatives")?;
    let mut text = doc.get(&alternative, "transcript")?;
    doc.string(&text)?;
    let fallback = quoted(language.filter(|l| !l.is_empty()).unwrap_or("en"));
    let detected = match doc.get(&channel, "detected_language") {
        Some(span) if truthy(doc, &span) => {
            doc.string(&span)?;
            doc.raw(&span)
        }
        _ => fallback.as_bytes(),
    };
    let duration = seconds(doc, doc.get(&doc.get(&root, "metadata")?, "duration"))?;

    let mut timings = None;
    let mut spoken = None;
    if let Some(words) = doc.get(&alternative, "words") {
        let words = doc.list(&words)?;
        let mut out = b"[".to_vec();
        let mut turns = Turns::default();
        let speakers = words.first().is_some_and(|word| doc.get(word, "speaker").is_some());
        let paragraphs = doc.get(&alternative, "paragraphs").filter(|_| speakers);
        for (i, item) in words.iter().enumerate() {
            let members = doc.object(item)?;
            let get =
                |name: &str| members.iter().find(|(key, _)| key == name).map(|(_, at)| at.clone());
            let word = get("word")?;
            let written = doc.string(&word)?;
            let start = seconds(doc, get("start"))?;
            let end = seconds(doc, get("end"))?;
            if end.less(start) {
                return None;
            }
            if i > 0 {
                out.push(b',');
            }
            let mut timing = Out::new();
            timing.put("word", doc.raw(&word));
            timing.put("start", start.0.as_bytes());
            timing.put("end", end.0.as_bytes());
            out.extend_from_slice(&timing.finish());
            if speakers && paragraphs.is_none() {
                let shown = match get("punctuated_word") {
                    Some(span) => doc.string(&span)?,
                    None => written,
                };
                turns.add(doc, &get("speaker")?, &shown)?;
            }
        }
        out.push(b']');
        timings = Some(out);
        if let Some(paragraphs) = paragraphs {
            text = doc.get(&paragraphs, "transcript")?;
            doc.string(&text)?;
        } else if speakers {
            spoken = Some(quoted(&turns.finish()));
        }
    }

    let mut out = Out::new();
    out.put("text", spoken.as_deref().map_or(doc.raw(&text), str::as_bytes));
    out.put("task", b"\"transcribe\"");
    out.put("language", detected);
    out.put("duration", duration.0.as_bytes());
    if let Some(timings) = timings {
        out.put("words", &timings);
    }
    Some(out.finish())
}

/// Python's `bool(value)`.
fn truthy(doc: &Doc, span: &Span) -> bool {
    match doc.raw(span) {
        b"null" | b"false" | b"\"\"" => false,
        [b'[', ..] => doc.list(span).is_some_and(|items| !items.is_empty()),
        [b'{', ..] => doc.object(span).is_some_and(|items| !items.is_empty()),
        _ => doc.number(span).is_none_or(|n| n.float() != 0.0),
    }
}

/// Words of one speaker after another, one line each.
#[derive(Default)]
struct Turns {
    text: String,
    /// The speaker of the current line and where the line starts.
    current: Option<(String, usize)>,
}

impl Turns {
    fn add(&mut self, doc: &Doc, speaker: &Span, word: &str) -> Option<()> {
        // Python sees 1, 1.0 and true as one speaker, but a turn must start with an integer.
        let raw = std::str::from_utf8(doc.raw(speaker)).ok()?;
        let same = |id: &str| {
            let id = Num(id);
            match raw {
                "true" => id.0 == "1",
                "false" => id.0 == "0",
                _ => doc.number(speaker).is_some_and(|n| {
                    n.0 == id.0 || n.float().is_finite() && !n.less(id) && !id.less(n)
                }),
            }
        };
        if self.current.as_ref().is_some_and(|(id, _)| same(id)) {
            self.text.push(' ');
        } else {
            let n = doc.number(speaker).filter(|n| n.is_int())?;
            let id = if n.0 == "-0" { "0" } else { n.0 };
            if id.starts_with('-') {
                return None;
            }
            if self.current.is_some() {
                self.text.push('\n');
            }
            let start = self.text.len();
            self.text.push_str("Speaker ");
            self.text.push_str(id);
            self.text.push_str(": ");
            self.current = Some((id.to_owned(), start));
        }
        self.text.push_str(word);
        Some(())
    }

    /// Preserve the final speaker block spacing of LiteLLM 1.105.1.
    fn finish(mut self) -> String {
        if let Some((_, start)) = self.current {
            self.text.insert(start, '\n');
            self.text.push('\n');
        }
        self.text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_compare_exactly() {
        for (a, b) in [
            ("9007199254740992", "9007199254740993"),
            ("9007199254740992.0", "9007199254740993"),
            ("-2", "-1"),
            ("-1", "0"),
            ("0.5", "1"),
            ("1", "1.5"),
            ("-9007199254740993", "-9007199254740992.0"),
        ] {
            assert!(Num(a).less(Num(b)) && !Num(b).less(Num(a)), "{a} {b}");
        }
        for (a, b) in [("0", "-0"), ("1", "1.0"), ("-0.0", "0"), ("100", "1e2")] {
            assert!(!Num(a).less(Num(b)) && !Num(b).less(Num(a)), "{a} {b}");
        }
    }

    #[test]
    fn sums() {
        for (a, b, sum) in [("0", "0", "0"), ("5", "9", "14"), ("999", "1", "1000")] {
            assert!(Num(a).adds_up(Num(b), Num(sum)));
            assert!(!Num(a).adds_up(Num("2"), Num(sum)));
        }
        assert!(!Num("9").adds_up(Num("1"), Num("0")));
        assert!(Num("-1").count().is_none() && Num("1.0").count().is_none());
    }

    #[test]
    fn rare_types_are_bounded() {
        for i in 0..100 {
            let mime = format!("audio/x-{i}");
            assert_eq!(known(&mime), if i < 64 { &*mime } else { OCTETS });
        }
        assert_eq!(known(&format!("audio/{}", "x".repeat(200))), OCTETS);
        assert_eq!(known("audio/mpeg"), "audio/mpeg");
    }

    #[test]
    fn repeated_members_and_huge_numbers() {
        let run = |format: &Format, body: &'static str| json(format, "a", body.into());
        let format = Format::Transcription { verbose: false };
        let out = run(&format, r#"{"text":1,"text":"x","skipped":1e999}"#).unwrap();
        assert_eq!(&out[..], br#"{"text":"x"}"#);
        let error = run(&format, r#"{"text":"x","usage":{"n":1e999}}"#).unwrap_err();
        assert_eq!(error.message, "Upstream response could not be encoded as JSON");
        assert_eq!((error.status, error.proof), (Some(502), Proof::Unknown));
    }
}
