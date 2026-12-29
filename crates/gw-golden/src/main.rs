//! `gw-golden stats`, `scan`, `digest PACKAGE` and `against-python PYTHONPATH [GLOB]`.
#![forbid(unsafe_code)]

use gw_golden::{Options, Exceptions, load_all, python::Python, replay, scan, source};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "Usage:
  gw-golden stats                            count the cases by provider and operation
  gw-golden scan                             look for text shaped like a real key
  gw-golden digest PACKAGE                   check that the corpus was recorded from this package
  gw-golden against-python PYTHONPATH [GLOB] replay the corpus through the Python gateway";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match run(&args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(2)
        }
    }
}

fn run(args: &[&str]) -> Result<bool, Box<dyn std::error::Error>> {
    let root =
        std::env::var("GW_GOLDEN_ROOT").unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").to_owned());
    let root = Path::new(&root);
    let corpus = root.join("corpus");
    match args {
        ["stats"] => {
            let mut table = BTreeMap::<String, [usize; 3]>::new();
            let cases = load_all(&corpus, "*")?;
            for case in &cases {
                let row =
                    table.entry(format!("{}/{}", case.family(), case.operation())).or_default();
                row[0] += 1;
                row[1] += usize::from(case.streams());
                row[2] += usize::from(case.provider.is_empty());
            }
            println!("{:44} {:>6} {:>8} {:>8}", "", "cases", "streams", "unsent");
            for (name, [all, streams, refused]) in &table {
                println!("{name:44} {all:>6} {streams:>8} {refused:>8}");
            }
            println!("{} cases, {} pairs", cases.len(), table.len());
            Ok(true)
        }
        ["scan"] => {
            let mut found = scan::directory(&corpus)?;
            found.extend(scan::directory(&root.join("python"))?);
            for suspect in &found {
                println!("{}: {}", suspect.file.display(), suspect.text);
            }
            println!("{} suspicious texts", found.len());
            Ok(found.is_empty())
        }
        ["digest", package] => {
            let digest = source::digest(Path::new(package))?;
            let stale = load_all(&corpus, "*")?.into_iter().filter(|c| c.python != digest).count();
            println!("{digest}\n{stale} cases were recorded from another source");
            Ok(stale == 0)
        }
        ["against-python", path, rest @ ..] => {
            let cases = load_all(&corpus, rest.first().unwrap_or(&"*"))?;
            let mut python = Python::start(root, path)?;
            // Python is the reference here, so no exception applies.
            let (exceptions, options) = (Exceptions::default(), Options::default());
            let (mut passed, mut total, mut runs) = (true, 0, 0);
            for family in cases.chunk_by(|a, b| a.family() == b.family()) {
                let report = replay(family, &mut python, &exceptions, &options);
                println!("{}: {}", family[0].family(), report.text(3));
                passed &= report.passed();
                total += report.cases;
                runs += report.runs;
            }
            println!(
                "{total} cases in {runs} runs, {}",
                if passed { "no differences" } else { "with differences" }
            );
            Ok(passed)
        }
        _ => Err(USAGE.into()),
    }
}
