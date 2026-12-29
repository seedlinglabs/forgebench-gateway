//! Hostile files and requests: no panic, no slow case, no false acceptance. The test profile
//! checks arithmetic for overflow, so a wrong sum is a panic here too.

use gw_size::*;
use gw_types::{JsonText, Value};
use std::time::{Duration, Instant};

struct Random(u64);
impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 8) as usize % n.max(1)
    }
    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }
}

fn damage(r: &mut Random, data: &mut Vec<u8>, times: usize) {
    for _ in 0..1 + r.below(times) {
        let at = r.below(data.len() + 1);
        match r.below(7) {
            0 | 1 if at < data.len() => {
                data[at] = r.pick(&[0, 1, 5, 0x7F, 0x80, 0xFF, b'"', b'\\', b'{', b'9', 0xE0]);
            }
            2 => drop(data.drain(at..(at + r.below(9)).min(data.len()))),
            3 => {
                let bytes = r.next().to_le_bytes();
                data.splice(at..at, bytes.into_iter().take(r.below(9)));
            }
            4 => data.truncate(at),
            5 if at + 4 <= data.len() => {
                let n = r.pick(&[0, 1, 7, 8, 9, 16, u32::MAX, i32::MAX as u32, 1 << 31]);
                let n = if r.below(2) == 0 { n.to_be_bytes() } else { n.to_le_bytes() };
                data[at..at + 4].copy_from_slice(&n);
            }
            _ => {
                let piece = data[at..(at + r.below(40)).min(data.len())].to_vec();
                data.splice(at..at, piece);
            }
        }
    }
}

fn atom(name: &[u8; 4], body: &[u8]) -> Vec<u8> {
    [&(body.len() as u32 + 8).to_be_bytes()[..], name, body].concat()
}

/// One small file of each kind.
fn files() -> Vec<Vec<u8>> {
    let mut mp3 = Vec::new();
    for _ in 0..8 {
        mp3.extend([0xFF, 0xFB, 0x90, 0x00]);
        mp3.extend([0; 413]);
    }
    let mut xing = mp3.clone();
    xing[36..52].copy_from_slice(b"Xing\0\0\0\x03\0\0\x10\0\0\x10\0\0");
    let id3 = [&b"ID3\x04\0\0\0\0\0\x05hello"[..], &mp3, b"TAG", &[0; 125]].concat();
    let info = [&[0; 10][..], &((44100u64 << 44) | (1 << 41) | 441_000).to_be_bytes(), &[0; 16]];
    let flac =
        [b"fLaC\x00\x00\x00\x22", &info.concat()[..], b"\x84\0\0\x08\0\0\0\0\0\0\0\0"].concat();
    let page = |kind: u8, granule: u64, packet: &[u8]| {
        let head = [&b"OggS\0"[..], &[kind], &granule.to_le_bytes(), &[7, 0, 0, 0], &[0; 8]];
        [&head.concat()[..], &[1, packet.len() as u8], packet].concat()
    };
    let opus = [
        page(2, 0, b"OpusHead\x01\x01\x38\x01\x80\xbb\0\0\0\0\0"),
        page(0, 0, b"OpusTags"),
        page(0, 48_000, &[1; 60]),
        page(4, 96_000, &[1; 60]),
    ]
    .concat();
    let ogg_flac = page(2, 0, &[&b"\x7FFLAC\x01\0\0\x01"[..], &flac].concat());
    let mvhd = atom(b"mvhd", &[&[0; 12][..], &[0, 0, 3, 0xE8, 0, 0, 0x20, 0], &[0; 80]].concat());
    let mut entry = vec![0; 41];
    entry.extend(b"\x19\0\0\0\x04\x11\x40\0\0\0\0\0\0\0\0\0\x01\0\0\x05\x02\x12\x10");
    let stsd = atom(b"stsd", &[&[0; 8][..], &atom(b"mp4a", &entry)].concat());
    let track = [b"stbl", b"minf", b"mdia", b"trak"].iter().fold(stsd, |inner, n| atom(n, &inner));
    let mp4 = [atom(b"ftyp", b"M4A "), atom(b"moov", &[mvhd, track].concat())].concat();
    let webm = b"\x1aE\xdf\xa3\x80\x18S\x80g\x01\xff\xff\xff\xff\xff\xff\xff\x15I\xa9f\x8e*\xd7\xb1\x83\
        \x0fB@D\x89\x84E\x9c@\0\x1fC\xb6u\x01\xff\xff\xff\xff\xff\xff\xff\xe7\x81\x05\xa3\x85\x81\0\x64\0x";
    let mut wav =
        b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0".to_vec();
    wav.extend(b"fact\x04\0\0\0\0\x3e\0\0data\0\x7d\0\0");
    wav.extend([0; 32_000]);
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\x04\0\0\0\x03\0\x08\x02\0\0\0".to_vec();
    let jpeg = b"\xff\xd8\xff\xe0\0\x04ab\xff\xff\xc0\0\x11\x08\0\x10\0\x20\x03\x01\x11\0\x02\x11\0\x03\x11\0";
    let webp = b"RIFF\x20\0\0\0WEBPVP8X\x0a\0\0\0\x10\0\0\0\xff\x01\0\xff\0\0".to_vec();
    let pdf = b"%PDF-1.4 <</Type /Pages>> <</Type /Page /X 1>> <</Type\n/Page>> %%EOF".to_vec();
    let aiff =
        b"FORMftypAIFFCOMM\0\0\0\x12\0\x01\0\0\xac\x44\0\x10\x40\x0e\xac\x44\0\0\0\0\0\0".to_vec();
    vec![
        mp3,
        xing,
        id3,
        flac,
        opus,
        ogg_flac,
        mp4,
        webm.to_vec(),
        wav,
        png,
        jpeg.to_vec(),
        webp,
        pdf,
        aiff,
        b"GIF89a\x10\0\x20\0".to_vec(),
        b"#!AMR\nxxxx".to_vec(),
    ]
}
const NAMES: [Option<&str>; 9] = [
    None,
    Some("a.mp3"),
    Some("a.flac"),
    Some("a.ogg"),
    Some("a.wav"),
    Some("a.m4a"),
    Some("a.aiff"),
    Some("a.wma"),
    Some("é"),
];

#[test]
fn every_seed_file_is_understood() {
    let known: Vec<String> = files()
        .iter()
        .map(|f| match probe_seconds(f, None, 600) {
            Ok(s) => s.to_string(),
            Err(e) => format!("{e:?}").split([' ', '{']).next().unwrap_or_default().to_owned(),
        })
        .collect();
    let want = [
        "0.209", "106.998", "0.209", "10.0", "1.994", "10.0", "8.192", "5.0", "1.0", "NotAudio",
        "NotAudio", "NotAudio", "NotAudio", "0.051", "NotAudio", "0.013",
    ];
    assert_eq!(known, want);
}

/// `FUZZ_ROUNDS` runs it for longer.
#[test]
fn damaged_files_never_panic() {
    let rounds = std::env::var("FUZZ_ROUNDS").ok().and_then(|n| n.parse().ok()).unwrap_or(20_000);
    let mut r = Random(0x9E37_79B9_7F4A_7C15);
    let seeds = files();
    let mut data = Vec::new();
    for round in 0..rounds {
        // Keep damaging the same file for a while, so that changes add up.
        if round % 5 == 0 {
            data.clone_from(&seeds[r.below(seeds.len())]);
        }
        damage(&mut r, &mut data, 6);
        for name in [None, r.pick(&NAMES)] {
            match probe_seconds(&data, name, 600) {
                Ok(s) => {
                    let floor = data.len() as u128 / 200;
                    assert!(s.millis() + 1 >= floor && s.millis() <= 600_000, "{s:?}");
                }
                Err(e) => drop(e.to_string()),
            }
        }
        let _ = image_dims(&data);
        let _ = pdf_pages(&data);
        if let Ok(text) = std::str::from_utf8(&data) {
            let _ = inline_bytes(text, None);
        }
    }
}

const REQUESTS: [&str; 3] = [
    r#"{"model":"m","messages":[{"role":"system","content":"a\né\u00e9\ud83d\ude00/\/"},{"role":"assistant","content":null,"tool_calls":[{"id":"c","type":"function","function":{"name":"f","arguments":"{}"}}]},{"role":"user","content":[{"type":"text","text":"漢字 hello"}]}],"tools":[{"type":"function","function":{"name":"f","parameters":{"a":[1,-0.5,1e3,true,null]}}}],"max_tokens":9,"n":2}"#,
    r#"{"model":"m","system":[{"type":"text","text":"s","cache_control":{"type":"ephemeral"}}],"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":[{"type":"text","text":"x"}]},{"type":"text","text":"y"}]},{"role":"assistant","content":[{"type":"tool_use","id":"c","name":"t","input":{"p":"q"}}]}],"max_tokens":5}"#,
    r#"{"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAAB","detail":"low"}},{"type":"file","file":{"file_data":"data:application/pdf;base64,L1R5cGUgL1BhZ2U=","filename":"a.pdf"}},{"type":"input_audio","input_audio":{"data":"UklGRg==","format":"wav"}},{"type":"thinking","thinking":"t","signature":"s"},{"type":"text","text":{"it's":[1.50,"\"",null]}}]}],"modalities":["audio"],"max_tokens":99999999999999999999999}"#,
];

/// The scanner accepts only strict JSON, calls only broken JSON broken, and agrees with the typed
/// path about every number.
#[test]
fn damaged_requests_never_panic_and_both_paths_agree() {
    let mut r = Random(42);
    let (mut accepted, mut broken) = (0, 0);
    let mut data = Vec::new();
    for round in 0..40_000 {
        if round % 3 == 0 {
            data = r.pick(&REQUESTS).as_bytes().to_vec();
        }
        if round >= 3 {
            damage(&mut r, &mut data, 1);
        }
        let parsed = JsonText::client(data.clone().into());
        let value = parsed.as_ref().ok().map(JsonText::value);
        if let Some(value) = &value {
            let extra = Extra::from_body(value);
            let messages = value.get("messages").and_then(Value::as_array).unwrap_or_default();
            let typed = token_sizes(messages, &extra, &[], true);
            if let Ok(sizes) = &typed {
                let _ = claude_media_sizes(sizes.clone(), &extra, value.get("messages"));
                let _ = sizes.bound.for_model(Some("gemini-2.5"), None);
            }
            if let Ok(scanned) = scan_request(&data, Api::Chat) {
                assert_eq!(Ok(scanned.sizes), typed);
            }
        }
        for api in [Api::Chat, Api::Messages] {
            match scan_request(&data, api) {
                Ok(_) => {
                    assert!(value.is_some(), "accepted {}", String::from_utf8_lossy(&data));
                    accepted += 1;
                }
                Err(ScanError::Invalid { .. }) => {
                    assert!(value.is_none(), "refused {}", String::from_utf8_lossy(&data));
                    broken += 1;
                }
                Err(ScanError::Unsupported { .. }) => {}
            }
        }
    }
    assert!(accepted > 500 && broken > 5000, "{accepted} {broken}");
}

/// Twice the size may take about twice the time. Quadratic work on these sizes takes minutes.
#[test]
fn worst_cases_are_linear() {
    let start = Instant::now();
    let big = 8 << 20;
    let fill = |head: &[u8], part: &[u8]| {
        let mut data = head.to_vec();
        while data.len() < big {
            data.extend_from_slice(part);
        }
        data
    };
    let page: Vec<u8> = [&b"OggS\0"[..], &[0; 22]].concat();
    for (data, name) in [
        (fill(b"\xff\xfb\0\0", b"\xff\xff\xff\xff"), None),
        (fill(b"ID3\x04\0\0\0\0\0\0", b"\0"), None),
        (fill(b"fLaC", b"\x04\0\0\0\0\0\0\0\0\0\0\0"), None),
        (fill(b"fLaC\x04\0\0\0\0\0\0\0\xff\xff\xff\xff", b"\0"), None),
        (fill(b"", &page), None),
        (fill(b"\0\0\0\x08ftyp", b"\0\0\0\x08moov"), None),
        (fill(b"\0\0\0\x08ftyp", b"\0\0\0\x0cstsd\0\0\0\0"), None),
        (fill(b"\x1aE\xdf\xa3\x80", b"\xa0\x80"), None),
        (fill(b"RIFF\0\0\0\0WAVE", b"abcd\0\0\0\0"), None),
        (fill(b"\xff\xd8", b"\xff"), None),
        (fill(b"%PDF", b"/Type"), None),
        (fill(b"/Type", b" "), None),
    ] {
        let _ = probe_seconds(&data, name, 600);
        let _ = image_dims(&data);
        let _ = pdf_pages(&data);
    }
    let keys: String = (0..300_000).map(|i| format!("\"k{i}\":1,")).collect();
    for body in [
        format!("{{{keys}\"messages\":[]}}"),
        format!("{{\"messages\":[],\"a\":{}", "[".repeat(big)),
        format!("{{\"messages\":[{}]}}", vec!["{}"; 1_000_000].join(",")),
        format!("{{\"messages\":[{{\"content\":\"{}", "\\".repeat(big)),
        format!("{{\"messages\":[],\"a\":{}}}", "9".repeat(big)),
    ] {
        let _ = scan_request(body.as_bytes(), Api::Chat);
    }
    let uri = format!("data:{},", ";base64".repeat(big / 7));
    let _ = inline_bytes(&uri, None);
    assert!(start.elapsed() < Duration::from_secs(60), "{:?}", start.elapsed());
}
