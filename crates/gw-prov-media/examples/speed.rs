//! Microseconds per call. `tests/speed.py` measures the same calls in Python.
#![allow(clippy::unwrap_used)]

use bytes::Bytes;
use gw_prov_media::{Settings, register, upload};
use gw_types::{
    ApiRequest, Destination, Family, JsonText, Operation, Registry, ReplyHead, Secret, Target,
};
use std::time::{Duration, Instant};

fn main() {
    let mut table = Registry::new();
    assert!(register(&mut table, Settings::default()));
    let target = |model: &str| Target {
        family: Family("openai"),
        model: model.into(),
        key: Secret::new("k"),
        destination: Destination::Fixed,
        timeout: Duration::from_secs(5),
        replicas: Vec::new(),
    };
    let time = |name: &str, size: usize, run: &dyn Fn()| {
        let start = Instant::now();
        let mut rounds = 0u32;
        while start.elapsed() < Duration::from_millis(500) {
            run();
            rounds += 1;
        }
        println!(
            "{name} {size}: {:.1} us",
            start.elapsed().as_secs_f64() * 1e6 / f64::from(rounds)
        );
    };
    let request = |op, text: Bytes, upload| ApiRequest {
        op,
        alias: "alias".into(),
        stream: false,
        text: JsonText::client(text).unwrap(),
        upload,
        headers: Vec::new(),
    };
    let head = ReplyHead { status: 200, headers: vec![] };
    let empty = Bytes::from_static(b"{}");
    for size in [66_000, 1_000_000] {
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&(size as u32 + 36).to_le_bytes());
        wav.extend_from_slice(
            b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\xbb\0\0\0\x77\x01\0\x02\0\x10\0data",
        );
        wav.extend_from_slice(&(size as u32).to_le_bytes());
        wav.resize(size + 44, 1);
        let body = |name: &str, file: &str, data: &[u8]| -> Bytes {
            let head = format!(
                "--B\r\nContent-Disposition: form-data; name=model\r\n\r\nalias\r\n--B\r\nContent-Disposition: form-data; name=prompt\r\n\r\nhi\r\n--B\r\nContent-Disposition: form-data; name={name}; filename={file}\r\n\r\n"
            );
            [head.as_bytes(), data, b"\r\n--B--\r\n"].concat().into()
        };
        let kind = b"multipart/form-data; boundary=B";
        let audio = body("file", "a.wav\r\nContent-Type: audio/wav", &wav);
        let image = body("image", "a.png\r\nContent-Type: image/png", &wav);
        let whisper = target("whisper-1");
        let gpt = target("gpt-image-1");
        let get = |op| table.get(Family("openai"), op).unwrap();
        time("transcription request", size, &|| {
            let form = upload::audio(kind, &audio, upload::MAX_AUDIO_BYTES).unwrap();
            let op = Operation::Transcriptions;
            get(op).prepare(&request(op, empty.clone(), Some(form)), &whisper).unwrap();
        });
        time("image edit request", size, &|| {
            let form = upload::images(kind, &image).unwrap();
            let op = Operation::ImageEdits;
            get(op).prepare(&request(op, empty.clone(), Some(form)), &gpt).unwrap();
        });
        let prompt = format!(r#"{{"model":"alias","prompt":"{}"}}"#, "word ".repeat(size / 5));
        let op = Operation::ImageGenerations;
        time("image generation request", size, &|| {
            get(op).prepare(&request(op, prompt.clone().into(), None), &gpt).unwrap();
        });
        let reply: Bytes = format!(
            r#"{{"created":1,"data":[{{"b64_json":"{}"}}],"usage":{{"input_tokens":1,"output_tokens":2,"total_tokens":3}}}}"#,
            "aGVs".repeat(size / 4)
        )
        .into();
        let short = request(op, r#"{"model":"alias","prompt":"x"}"#.into(), None);
        time("request and image reply", size, &|| {
            let ready = get(op).prepare(&short, &gpt).unwrap();
            ready.reply.buffered(&head, reply.clone()).unwrap();
        });
    }
    let speech =
        format!(r#"{{"model":"alias","voice":"alloy","input":"{}"}}"#, "word ".repeat(7_999));
    let op = Operation::Speech;
    time("speech request", speech.len(), &|| {
        let request = request(op, speech.clone().into(), None);
        table.get(Family("openai"), op).unwrap().prepare(&request, &target("tts-1")).unwrap();
    });
}
