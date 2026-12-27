//! speed FILE...: median time to check each file as a client body, in CPU time of one thread.
use bytes::Bytes;
use gw_json::{JsonText, PyStyle, py_dumps};
use std::hint::black_box;
use std::time::Instant;

fn median(mut f: impl FnMut()) -> f64 {
    let mut times: Vec<f64> = (0..400)
        .map(|_| {
            let start = Instant::now();
            f();
            start.elapsed().as_secs_f64()
        })
        .collect();
    times.sort_by(f64::total_cmp);
    times[times.len() / 2]
}

fn main() {
    for path in std::env::args().skip(1) {
        let text = Bytes::from(std::fs::read(&path).expect("a readable file"));
        let rate = |seconds: f64| text.len() as f64 / seconds / 1e9;
        let parsed = JsonText::client(text.clone()).expect("valid JSON");
        let value = parsed.value();
        let check = median(|| {
            black_box(JsonText::client(black_box(text.clone())).is_ok());
        });
        let build = median(|| {
            black_box(parsed.value());
        });
        let dump = |style| {
            rate(median(|| {
                black_box(py_dumps(&value, style).is_ok());
            }))
        };
        let name = path.rsplit('/').next().unwrap_or(&path);
        println!(
            "{name:20} {:8} bytes  check {:7.1} us {:5.2} GB/s  value {:5.2}  dumps {:5.2}  sorted ascii {:5.2}",
            text.len(),
            check * 1e6,
            rate(check),
            rate(build),
            dump(PyStyle::CompactUnicode),
            dump(PyStyle::CanonicalSorted),
        );
    }
}
