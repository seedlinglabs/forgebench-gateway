//! `forgebench-gateway serve`. The operator commands are in `gw-cli`, which joins this binary later.

#![forbid(unsafe_code)]

use gw_server::Extras;
use gw_server::serve::{Options, check, durable_log, run};
use std::process::ExitCode;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1).map(|arg| arg.into_string().unwrap_or_default());
    let result = match args.next().as_deref() {
        None => start(Vec::new()),
        Some("serve") => start(args.collect()),
        #[cfg(feature = "lab")]
        Some("lab") => gw_server::lab::run(args.next().as_deref()),
        #[cfg(feature = "lab")]
        Some(path) if path.ends_with(".json") => gw_server::lab::run(Some(path)),
        Some(_) => Err("usage: forgebench-gateway serve [OPTIONS]".to_owned()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(text) => {
            eprintln!("Gateway not started: {text}");
            ExitCode::FAILURE
        }
    }
}

fn start(args: Vec<String>) -> Result<(), String> {
    let (options, only_check) = Options::parse(args)?;
    let config = gw_policy_config::load_process().map_err(|error| error.0)?;
    if only_check {
        check(config, &options)?;
        println!("Gateway configuration loaded.");
        return Ok(());
    }
    let log = durable_log(options.log.as_deref())?;
    run(config, &options, Extras { log, ..Extras::default() })
}
