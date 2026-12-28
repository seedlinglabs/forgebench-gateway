//! `forgebench-gateway`: `serve` from this crate, and the operator commands of `gw-cli`.

#![forbid(unsafe_code)]

use gw_server::Extras;
use gw_server::serve::{Options, USAGE, durable_log, run};
use std::ffi::OsString;
use std::process::ExitCode;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> ExitCode {
    #[cfg(feature = "lab")]
    if let Some(done) = lab() {
        return done;
    }
    ExitCode::from(gw_cli::run_process(&HOST))
}

/// `FORGEBENCH_BUILD` is the commit, set by release/build.sh.
fn version() -> String {
    let build = option_env!("FORGEBENCH_BUILD").unwrap_or("not a release build");
    format!("forgebench-gateway {} (native, {build})", env!("CARGO_PKG_VERSION"))
}

const HOST: gw_cli::Host = gw_cli::Host {
    serve: Some(serve),
    batches: Some(gw_server::reconcile_batches),
    verify: Some(gw_server::verify),
    version: Some(version),
    demo: None,
};

/// `lab CONFIG.json`, or just the file, as the other gates of the lab take it.
#[cfg(feature = "lab")]
fn lab() -> Option<ExitCode> {
    let args: Vec<_> = std::env::args_os().skip(1).filter_map(|a| a.into_string().ok()).collect();
    let path = match &args[..] {
        [name, rest @ ..] if name == "lab" => rest.first().map(String::as_str),
        [path] if path.ends_with(".json") => Some(path.as_str()),
        _ => return None,
    };
    Some(ExitCode::from(finish(gw_server::lab::run(path))))
}

fn finish(result: Result<(), String>) -> u8 {
    match result {
        Ok(()) => 0,
        Err(text) => {
            eprintln!("Gateway not started: {text}");
            1
        }
    }
}

fn serve(args: &[OsString]) -> u8 {
    if matches!(args, [only] if only == "--help" || only == "-h") {
        println!("{USAGE}");
        return 0;
    }
    let args = args.iter().map(|arg| arg.to_str().unwrap_or_default().to_owned());
    let options = match Options::parse(args) {
        Ok(options) => options,
        Err(usage) => {
            eprintln!("{usage}");
            return 2;
        }
    };
    if options.check {
        let problems = options.problems();
        for problem in &problems {
            eprintln!("Gateway not started: {problem}");
        }
        return gw_cli::run_here(&["check".into()], &HOST).max(u8::from(!problems.is_empty()));
    }
    finish(start(&options))
}

fn start(options: &Options) -> Result<(), String> {
    let config = gw_policy_config::load_process().map_err(|error| error.0)?;
    let log = durable_log(options.log.as_deref())?;
    run(config, options, Extras { log, ..Extras::default() })
}
