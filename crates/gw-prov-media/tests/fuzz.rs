//! Hostile uploads and replies: nothing may panic, take long or need much memory.
#![allow(clippy::unwrap_used)]

use bytes::Bytes;
use gw_prov_media::{PAIRS, Settings, quantity, register, upload};
use gw_types::{
    ApiRequest, Destination, Family, JsonText, Operation, Proof, Registry, ReplyHead, Secret, Sent,
    Target, Upload,
};
use std::time::{Duration, Instant};

const TYPE: &str = "multipart/form-data; boundary=B";

/// SplitMix64. The seed is fixed, so a failure can be repeated.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n.max(1) as u64).unwrap()
    }

    fn mutate(&mut self, data: &mut Vec<u8>, words: &[&[u8]]) {
        for _ in 0..=self.below(6) {
            let at = self.below(data.len() + 1);
            let to = (at + self.below(40)).min(data.len());
            match self.below(7) {
                0 if at < data.len() => data[at] = self.next() as u8,
                1 if at < data.len() => data[at] ^= 1 << self.below(8),
                2 => drop(data.drain(at..to)),
                3 => data.truncate(at),
                4 => {
                    let copy = data[at..to].to_vec();
                    let into = self.below(data.len() + 1);
                    data.splice(into..into, copy);
                }
                5 => data.splice(at..at, [self.next() as u8, 0xff]).for_each(drop),
                _ => {
                    let word = words[self.below(words.len())];
                    data.splice(at..at, word.iter().copied());
                }
            }
        }
    }
}

fn form(parts: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (head, data) in parts {
        out.extend_from_slice(b"--B\r\nContent-Disposition: form-data; ");
        out.extend_from_slice(head.as_bytes());
        out.extend_from_slice(b"\r\n\r\n");
        out.extend_from_slice(data);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"--B--\r\n");
    out
}

fn wav() -> Vec<u8> {
    let mut data = b"RIFF\x44\x03\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x40\x1f\0\0\x01\0\x08\0data\x20\x03\0\0".to_vec();
    data.resize(844, 0x80);
    data
}

fn seeds() -> Vec<Vec<u8>> {
    let audio = |name: &str, data: &[u8]| {
        let head = format!("name=file; filename={name}\r\nContent-Type: audio/wav");
        form(&[
            ("name=model", b"alias"),
            ("name=\"response_format\"", b"verbose_json"),
            ("name=language", b"en"),
            (&head, data),
        ])
    };
    let image = "name=image; filename=\"a.png\"\r\nContent-Type: image/png";
    let mp3 = [&b"\xff\xfb\x90\x64"[..], &[0; 413]].concat().repeat(3);
    vec![
        audio("a.wav", &wav()),
        audio("a.mp3", &mp3),
        audio("a.mp3", b"ID3\x04\0\0\0\0\x02\x01TIT2\0\0\0\x05\0\0\x03abcd"),
        audio("a.ogg", b"OggS\0\x02\0\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\0\0\0\0\x01\x13OpusHead\x01\x01\x38\x01\x80\xbb\0\0\0\0\0"),
        audio("a.flac", b"fLaC\x80\0\0\x22\x10\0\x10\0\0\0\0\0\0\0\x0a\xc4\x42\xf0\0\x01\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0"),
        audio("a.m4a", b"\0\0\0\x18ftypM4A \0\0\0\0M4A isom\0\0\0\x74moov\0\0\0\x6cmvhd\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x03\xe8\0\0\x07\xd0"),
        audio("a.webm", b"\x1aE\xdf\xa3\x40\x04\x42\x86\x81\x01\x18\x53\x80\x67\x01\xff\xff\xff\xff\xff\xff\xff\x15\x49\xa9\x66\x40\x0e\x2a\xd7\xb1\x83\x0f\x42\x40\x44\x89\x84\x44\x7a\0\0"),
        form(&[
            ("name=model", b"alias"),
            ("name=prompt", b"Make it blue"),
            ("name=n", b"2"),
            (image, b"\x89PNG"),
            ("name=mask; filename=m.png\r\nContent-Type: image/png", b"\x89PNG"),
        ]),
    ]
}

const FORM_WORDS: [&[u8]; 16] = [
    b"\r\n--B",
    b"\r\n--B--",
    b"\r\n\r\n",
    b"--B\r\n",
    b"; filename=\"\\\"",
    b"name=",
    b"Content-Type: ",
    b"\xff\xff\xff\xff",
    b"\0\0\0\0",
    b"moov",
    b"OggS",
    b"data",
    b"\x7f\xff\xff\xff",
    b"image[]",
    b"diarize",
    b"\xf0\x9f\x98\x80",
];

fn request(op: Operation, upload: Upload) -> ApiRequest {
    ApiRequest {
        op,
        alias: "alias".into(),
        stream: false,
        text: JsonText::client(Bytes::from_static(b"{}")).unwrap(),
        upload: Some(upload),
        headers: Vec::new(),
    }
}

fn target(family: &'static str) -> Target {
    Target {
        family: Family(family),
        model: match family {
            "openai" => "whisper-1",
            _ => "m",
        }
        .to_owned(),
        key: Secret::new("sk-hidden"),
        destination: Destination::Fixed,
        timeout: Duration::from_secs(1),
        replicas: Vec::new(),
    }
}

fn table() -> Registry {
    let mut table = Registry::new();
    assert!(register(&mut table, Settings::default()));
    table
}

/// Reads a body on every upload route and prepares it for every provider. Counts what was sent.
fn take(table: &Registry, kind: &[u8], body: &Bytes) -> usize {
    let mut sent = 0;
    for (family, op) in PAIRS {
        let upload = match op {
            Operation::ImageEdits => upload::images(kind, body),
            Operation::Transcriptions | Operation::Translations => {
                upload::audio(kind, body, upload::MAX_AUDIO_BYTES)
            }
            _ => continue,
        };
        let Ok(upload) = upload else { continue };
        let mut target = target(family);
        if op == Operation::ImageEdits {
            target.model = "gpt-image-1".into();
        }
        let request = request(op, upload);
        match table.get(Family(family), op).unwrap().prepare(&request, &target) {
            Ok(ready) => {
                sent += 1;
                // The file goes on by reference, and the size is within the limit.
                assert!(ready.out.body.len() <= body.len() + 4096);
                let (_, count) = ready.call.units.unwrap();
                assert!((1..=600).contains(&count));
                assert_eq!(quantity(&request, 600).unwrap().count, count);
            }
            Err(error) => {
                assert_eq!((error.sent, error.proof), (Sent::No, Proof::Unsent));
                assert!(error.message.len() < 80 && !error.message.contains("hidden"));
            }
        }
    }
    sent
}

fn rounds(default: usize) -> usize {
    std::env::var("MEDIA_CASES").ok().and_then(|n| n.parse().ok()).unwrap_or(default)
}

#[test]
fn mutated_uploads() {
    let (mut random, seeds, table) = (Random(24), seeds(), table());
    let mut sent = 0;
    for seed in &seeds {
        take(&table, TYPE.as_bytes(), &seed.clone().into());
    }
    let rounds = rounds(100_000);
    for _ in 0..rounds {
        let mut body = seeds[random.below(seeds.len())].clone();
        random.mutate(&mut body, &FORM_WORDS);
        let mut kind = TYPE.as_bytes().to_vec();
        if random.below(20) == 0 {
            random.mutate(&mut kind, &[b"\"", b";", b"\\", b"boundary=", b"charset=ascii", b"*"]);
        }
        sent += take(&table, &kind, &body.into());
    }
    println!("{rounds} mutated uploads, {sent} requests ready to send");
    assert!(sent > 0);
}

#[test]
fn mutated_replies() {
    let replies: [&[u8]; 4] = [
        br#"{"created":1,"data":[{"b64_json":"aGk="}],"usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3},"model":"x"}"#,
        br#"{"text":"hi","language":"en","duration":1.5,"usage":{"seconds":2,"prompt_audio_seconds":1},"segments":[{"text":"a","start":0,"end":1e0}]}"#,
        br#"{"metadata":{"duration":3.5},"results":{"channels":[{"detected_language":"en","alternatives":[{"transcript":"a b","words":[{"word":"a","start":0,"end":1,"speaker":0,"punctuated_word":"A"},{"word":"b","start":1,"end":2,"speaker":1}]}]}]}}"#,
        br#"{"text":"\ud83d\ude00","text":"b","n":1e999,"segments":[]}"#,
    ];
    let words: [&[u8]; 10] = [
        b"1e999",
        b"\"",
        b"{",
        b"[",
        b"}",
        b"\\ud800",
        b"null",
        b"\"error\":1,",
        b"-0",
        b"\xc3\xa9",
    ];
    let (mut random, seeds, table) = (Random(42), seeds(), table());
    let head = ReplyHead {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
    };
    let rounds = rounds(100_000);
    let mut good = 0;
    for _ in 0..rounds {
        let mut reply = replies[random.below(replies.len())].to_vec();
        random.mutate(&mut reply, &words);
        for (family, op) in PAIRS {
            let form: Bytes = match op {
                Operation::ImageEdits => seeds.last().unwrap().clone().into(),
                Operation::Transcriptions | Operation::Translations => seeds[0].clone().into(),
                _ => continue,
            };
            let mut target = target(family);
            let upload = if op == Operation::ImageEdits {
                target.model = "gpt-image-1".into();
                upload::images(TYPE.as_bytes(), &form).unwrap()
            } else {
                let mut upload = upload::audio(TYPE.as_bytes(), &form, 1 << 20).unwrap();
                if op == Operation::Translations {
                    upload.fields.retain(|(name, _)| name != "language");
                }
                upload
            };
            let translator = table.get(Family(family), op).unwrap();
            let ready = translator.prepare(&request(op, upload), &target).unwrap();
            match ready.reply.buffered(&head, reply.clone().into()) {
                Ok(answer) => {
                    good += 1;
                    // What goes to the client is always strict JSON.
                    assert!(JsonText::client(answer.body).is_ok());
                }
                Err(error) => {
                    assert_eq!((error.sent, error.proof), (Sent::Maybe, Proof::Unknown));
                }
            }
        }
    }
    println!("{rounds} mutated replies, {good} accepted");
    assert!(good > 0);
}

/// Megabytes at their peak, from the kernel. None where it doesn't say.
fn peak() -> Option<usize> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmHWM"))?;
    line.split_whitespace().nth(1)?.parse::<usize>().ok().map(|kb| kb / 1024)
}

#[test]
fn large_and_hostile() {
    let table = table();
    let full = |head: &[u8], unit: &[u8], size: usize| -> Bytes {
        let mut out = head.to_vec();
        out.reserve(size);
        while out.len() + unit.len() <= size {
            out.extend_from_slice(unit);
        }
        out.into()
    };
    let file = b"--B\r\nContent-Disposition: form-data; name=model\r\n\r\na\r\n\
        --B\r\nContent-Disposition: form-data; name=file; filename=a.wav\r\n\r\n";
    let image = b"--B\r\nContent-Disposition: form-data; name=n\r\n\r\nx\r\n\
        --B\r\nContent-Disposition: form-data; name=image; filename=a.png\r\n\r\n";
    let mb = 1 << 20;
    let element = b"\x18\x53\x80\x67\xff".repeat(4);
    let ends = b"\r\n--B--\r\n";
    let with = |head: &[u8], magic: &[u8], unit: &[u8], size: usize| -> Bytes {
        let body = full(&[head, magic].concat(), unit, size - ends.len());
        [&body[..], ends].concat().into()
    };
    let cases: Vec<(&str, Bytes)> = vec![
        ("almost boundaries", full(b"--B\r\n", b"\r\n--B\r", 64 * mb)),
        ("boundary ends in a file", with(image, b"", b"\r\n--Bx", 64 * mb)),
        ("line ends", full(b"", b"\r\n", 64 * mb)),
        ("one header", full(b"--B\r\n", b"a", 64 * mb)),
        ("parts", full(b"", b"--B\r\nContent-Disposition: form-data; name=a\r\n\r\n\r\n", 64 * mb)),
        (
            "a field without an end",
            full(b"--B\r\nContent-Disposition: form-data; name=a\r\n\r\n", b"a", 64 * mb),
        ),
        ("quotes", full(b"--B\r\nContent-Disposition: ", b"\\\";", 64 * mb)),
        ("16 large fields", {
            let field = [
                b"--B\r\nContent-Disposition: form-data; name=a\r\n\r\n",
                &vec![0xe9; mb][..],
                b"\r\n",
            ]
            .concat();
            full(b"", &field, 17 * mb)
        }),
        ("frames", with(file, b"", b"\xff\xfb\x90\x64", 25 * mb)),
        ("sync words", with(file, b"\xff\xe0", b"\xff\xe0", 25 * mb)),
        (
            "ogg pages",
            with(file, b"", b"OggS\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0", 25 * mb),
        ),
        ("wav chunks", with(file, b"RIFF\0\0\0\0WAVE", b"junk\0\0\0\0", 25 * mb)),
        ("flac blocks", with(file, b"fLaC", b"\x01\0\0\0", 25 * mb)),
        ("mp4 boxes", with(file, b"\0\0\0\x08ftyp", b"\0\0\0\x08moov", 25 * mb)),
        ("webm masters", with(file, b"\x1aE\xdf\xa3\x80", &element, 25 * mb)),
        ("tags", with(file, b"ID3\x04\0\0\x7f\x7f\x7f\x7f", b"TIT2\0\0\0\0\0\0", 25 * mb)),
    ];
    let before = peak();
    for (name, body) in &cases {
        let start = Instant::now();
        let sent = take(&table, TYPE.as_bytes(), body);
        let time = start.elapsed();
        println!("{name}: {} MB, {sent} sent, {time:?} for 6 routes", body.len() / mb);
        assert!(time < Duration::from_secs(20), "{name} took {time:?}");
    }
    let start = Instant::now();
    for unit in ["\"", ";", "\\\"", "a=\";\"", "\";"] {
        let kind = format!("{TYPE}{}", unit.repeat(65_536 / unit.len()));
        let _ = take(&table, kind.as_bytes(), &Bytes::from_static(b"--B--"));
    }
    println!("long content types: {:?}", start.elapsed());
    assert!(start.elapsed() < Duration::from_secs(20));
    if let (Some(before), Some(after)) = (before, peak()) {
        // The largest body is 64 MB and was already there. Only text fields are copied.
        println!("peak memory grew by {} MB", after - before);
        assert!(after - before < 64);
    }
}
