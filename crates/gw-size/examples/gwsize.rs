//! Answers length-prefixed questions on stdin, one line each on stdout. `tests/differential.py`
//! asks the Python gateway the same and compares. `gwsize bench FILE...` times the scanner.

use gw_size::*;
use gw_types::{JsonText, Value};
use std::fmt::Write as _;
use std::io::{BufWriter, Read, Write};

const MODELS: [Option<&str>; 12] = [
    None,
    Some("claude-sonnet-4-5"),
    Some("gemini-2.5-pro"),
    Some("gemini-3-flash"),
    Some("vertex-gemini-2.0-flash"),
    Some("vertex-express-gemini-2.5-flash"),
    Some("openai-gpt-4o"),
    Some("o3"),
    Some("mistral-large"),
    Some(""),
    Some("Gemini-X"),
    Some("foo-gpt"),
];
const WINDOWS: [Option<u64>; 4] = [None, Some(200_000), Some(200_001), Some(1_000_000)];

fn value(raw: &[u8]) -> Option<Value> {
    Some(JsonText::client(raw.to_vec().into()).ok()?.value())
}

fn list<T>(items: &[Option<T>], show: impl Fn(&T) -> String) -> String {
    items.iter().map(|x| x.as_ref().map_or("-".into(), &show)).collect::<Vec<_>>().join(",")
}

fn sizes(out: &mut String, s: &Sizes) {
    let b = &s.bound;
    let _ = write!(
        out,
        "{} {} {} {} {} {} {} [{}] [{}] [{}] {} {} {}",
        s.prompt,
        s.completion,
        b.text,
        b.images,
        b.low_detail_images,
        b.unbounded,
        b.cache_writes,
        list(&b.image_dims, |(w, h)| format!("{w}x{h}")),
        list(&b.pdf_pages, u64::to_string),
        list(&b.audio_seconds, |s| format!("{:x}", s.to_bits())),
        b.audio_tokens,
        b.audio_out,
        b.extra_text_tokens
    );
    for model in MODELS {
        for window in WINDOWS {
            let _ = match b.for_model(model, window) {
                Ceiling::Tokens(n) => write!(out, " {n}"),
                Ceiling::Fraction(x) => write!(out, " {:x}", x.to_bits()),
                Ceiling::Unbounded => write!(out, " inf"),
            };
        }
    }
}

fn case(raw: &[u8]) -> Option<String> {
    let case = value(raw)?;
    let null = Value::Null;
    let mut extra = Extra::from_body(case.get("extra")?);
    if let Some(format) = case.get("response_format") {
        extra.set("response_format", format);
    }
    let opaque: Vec<&str> =
        case.get("opaque")?.as_array()?.iter().filter_map(Value::as_str).collect();
    let pdfs = case.get("pdfs")?.as_bool()?;
    let messages = case.get("messages")?.as_array()?;
    let mut out = String::new();
    let sized = match token_sizes(messages, &extra, &opaque, pdfs) {
        Ok(sized) => sized,
        Err(error) => return Some(format!("error {error}")),
    };
    let sized = match case.get("claude") {
        None => sized,
        Some(Value::Bool(_)) => claude_media_sizes(sized, &extra, None),
        Some(native) => claude_media_sizes(sized, &extra, Some(native)),
    };
    sizes(&mut out, &sized);
    let usage = usage_from_messages(case.get("messages").unwrap_or(&null).as_array()?);
    let _ = write!(out, " u{}", usage.ok()?);
    Some(out)
}

fn scan(raw: &[u8], api: Api) -> String {
    match scan_request(raw, api) {
        Ok(s) => {
            let mut out = String::from("ok ");
            sizes(&mut out, &s.sizes);
            // The spans have to hold up too: cut the nulls and list the members.
            let mut rest = raw.to_vec();
            for cut in s.null_contents.iter().rev() {
                rest.drain(cut.clone());
            }
            let cut = value(&rest).is_some();
            let spans = s.members.iter().all(|m| value(&raw[m.value.clone()]).is_some());
            let _ = write!(
                out,
                "|{} {} {} {} {}",
                s.members.len(),
                s.null_contents.len(),
                s.tools,
                cut,
                spans
            );
            out
        }
        Err(ScanError::Invalid { what, .. }) => format!("invalid {what}"),
        Err(ScanError::Unsupported { what, .. }) => format!("unsupported {what}"),
    }
}

fn audio(raw: &[u8]) -> Option<String> {
    let (limit, rest) = raw.split_first_chunk::<4>()?;
    let (named, rest) = rest.split_first()?;
    let (length, rest) = rest.split_first_chunk::<2>()?;
    let (name, data) = rest.split_at(usize::from(u16::from_le_bytes(*length)));
    let name = std::str::from_utf8(name).ok()?;
    let limit = u64::from(u32::from_le_bytes(*limit));
    Some(match probe_seconds(data, (*named == 1).then_some(name), limit) {
        Ok(seconds) => format!("ok {seconds}"),
        Err(error) => format!("{error}"),
    })
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "bench") {
        return bench(&args[1..]);
    }
    let counter = std::env::var_os("GW_VOCABS")
        .and_then(|dir| TokenCounter::load(std::path::Path::new(&dir)).ok());
    let tokenizers = std::env::var_os("GW_VOCABS")
        .and_then(|dir| OfflineTokenizers::load(std::path::Path::new(&dir)).ok());
    let mut input = std::io::stdin().lock();
    let mut output = BufWriter::new(std::io::stdout().lock());
    let mut head = [0; 5];
    while input.read_exact(&mut head).is_ok() {
        let [op, length @ ..] = head;
        let mut raw = vec![0; u32::from_le_bytes(length) as usize];
        input.read_exact(&mut raw).expect("payload");
        let text = || std::str::from_utf8(&raw).expect("text");
        let show = |n: Option<u64>| n.map_or("-".into(), |n| n.to_string());
        let answer = match op {
            b'T' => format!("{:?}", estimate_tokens_and_bytes(text())),
            b'S' => case(&raw).unwrap_or_else(|| "refused".into()),
            b'C' => scan(&raw, Api::Chat),
            b'M' => scan(&raw, Api::Messages),
            b'A' => audio(&raw).expect("audio"),
            b'I' => format!("{:?}", image_dims(&raw)),
            b'P' => show(pdf_pages(&raw)),
            b'D' => inline_bytes(text(), Some(48))
                .map_or("-".into(), |i| format!("{}|{:02x?}", i.mime.to_lowercase(), i.data)),
            b'E' => inline_bytes(text(), None)
                .map_or("-".into(), |i| format!("{}|{:02x?}", i.mime.to_lowercase(), i.data)),
            b'K' => match (CountRequest::parse(&raw), &counter) {
                (Err(e), _) => format!("{} {}", e.status, e.message),
                (Ok(request), Some(counter)) => match counter.count(&request, &request.alias) {
                    Ok(n) => {
                        let reply = TokenCounter::response(&request.alias, n);
                        format!("{n} {}", String::from_utf8_lossy(&reply))
                    }
                    Err(e) => format!("{} {}", e.status, e.message),
                },
                (Ok(_), None) => "no vocabulary".into(),
            },
            b'N' => tokenizers.as_ref().map_or("no vocabulary".into(), |t| {
                format!(
                    "{} {}",
                    t.for_model("?").count(text()),
                    t.for_model("gpt-4o").count(text())
                )
            }),
            _ => "unknown".into(),
        };
        writeln!(output, "{}", answer.replace('\n', "\\n")).expect("stdout");
    }
    output.flush().expect("stdout");
}

fn bench(files: &[String]) {
    for file in files {
        let raw = std::fs::read(file).expect("file");
        let api = if file.contains("claude") { Api::Messages } else { Api::Chat };
        let median = |f: &mut dyn FnMut()| {
            let mut times: Vec<f64> = (0..400)
                .map(|_| {
                    let start = std::time::Instant::now();
                    f();
                    start.elapsed().as_secs_f64() * 1e6
                })
                .collect();
            times.sort_by(f64::total_cmp);
            times[200]
        };
        let scanned = scan_request(&raw, api);
        let one = median(&mut || drop(std::hint::black_box(scan_request(&raw, api))));
        let parsed = value(&raw).expect("json");
        let extra = Extra::from_body(&parsed);
        let messages = parsed.get("messages").and_then(Value::as_array).unwrap_or_default();
        let typed =
            median(&mut || drop(std::hint::black_box(token_sizes(messages, &extra, &[], false))));
        println!(
            "{:44} {:8} bytes  scan {one:7.1} us  typed {typed:7.1} us  {}",
            file.rsplit('/').next().unwrap_or_default(),
            raw.len(),
            if scanned.is_ok() { "accepted" } else { "declined" }
        );
    }
}
