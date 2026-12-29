//! Operator commands of the gateway: `check`, `keys`, `ledger` and `demo`.
//!
//! They take the arguments and JSON of the Python modules they replace and give the same JSON,
//! exit codes and refusals. No message contains a credential or an argument's value.
#![deny(clippy::indexing_slicing)]
#![forbid(unsafe_code)]

mod args;
mod check;
pub mod demo;
mod health;
mod keyfile;
mod keys;
mod ledger;
mod paths;
mod replay;
mod request;
mod slots;
mod stored;
mod valkey;

use gw_policy_config::Config;
use std::ffi::OsString;
use std::io::{IsTerminal, Read, Write};

/// Reads one setting.
pub type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

/// See [`Host::batches`].
pub type Batches = fn(&str, &[u8], Env<'_>) -> Option<String>;

/// See [`Host::verify`].
pub type Verify = fn(&Config, &mut dyn FnMut(&str)) -> Vec<String>;

/// What a command may read and write.
pub struct Io<'a> {
    /// Requests for `ledger`, as one JSON object.
    pub stdin: &'a mut dyn Read,
    /// True if nobody piped anything into `stdin`.
    pub terminal: bool,
    /// Results.
    pub out: &'a mut dyn Write,
    /// Problems.
    pub err: &'a mut dyn Write,
    /// Settings.
    pub env: Env<'a>,
}

impl Io<'_> {
    /// Print a result. A result that nobody received is a failure.
    fn answer(&mut self, text: &str) -> u8 {
        let written = writeln!(self.out, "{text}").and_then(|()| self.out.flush());
        if written.is_ok() { DONE } else { FAILED }
    }

    fn fail(&mut self, text: &str) -> u8 {
        self.note(text);
        FAILED
    }

    fn misuse(&mut self, text: &str) -> u8 {
        self.note(text);
        MISUSED
    }

    fn note(&mut self, text: &str) {
        // Without stderr there is nobody left to tell.
        let _ = writeln!(self.err, "{text}");
    }
}

/// Exit codes.
const DONE: u8 = 0;
const FAILED: u8 = 1;
const MISUSED: u8 = 2;

/// What the server binary adds.
#[derive(Default)]
pub struct Host {
    /// Runs `serve` with the arguments after it, and also the command without arguments.
    pub serve: Option<fn(&[OsString]) -> u8>,
    /// Runs one `ledger batches` command: its name, the JSON from stdin, the settings. Gives the
    /// JSON to print, or `None` for any failure.
    pub batches: Option<Batches>,
    /// What only the server can check: everything it would open besides the stores that `check` knows,
    /// such as storage keys. It changes nothing, gives every problem and may print notices.
    pub verify: Option<Verify>,
    /// What `--version` prints.
    pub version: Option<fn() -> String>,
    /// Builds the application that `demo` talks to. Without it, `demo` uses the small one in
    /// [`demo::Direct`].
    pub demo: Option<demo::Build>,
}

const USAGE: &str = "\
usage: forgebench-gateway COMMAND ...

  serve    Serve the gateway described by the environment. Also without a command.
  check    Load the configuration, open every configured store and exit.
  keys     Manage client keys in a local registry.
  ledger   Manage and reconcile spending limits, replay claims and concurrency slots.
  demo     Send sample requests through a gateway in memory, without a network.
  health   Ask a running gateway whether it is ready. For containers without a shell.
  version  Print the version and the commit it was built from. Also --version.

Add --help to a command for its arguments.";

/// Run one command. `args` leaves out the program's name.
pub fn run(args: &[OsString], io: &mut Io<'_>, host: &Host) -> u8 {
    let (command, rest) = match args.split_first() {
        Some((command, rest)) => (command.to_str().unwrap_or_default(), rest),
        None => ("serve", args),
    };
    match (command, rest) {
        ("-h" | "--help" | "help", []) => io.answer(USAGE),
        ("--version" | "-V" | "version", []) => {
            let own = || env!("CARGO_PKG_VERSION").to_owned();
            io.answer(&host.version.map_or_else(own, |version| version()))
        }
        ("health", _) => health::run(rest, io),
        // The Python command's spelling.
        ("--check", []) => check::run(&[], io, host.verify),
        ("check", _) => check::run(rest, io, host.verify),
        ("keys", _) => keys::run(rest, io),
        ("ledger", _) => ledger::run(rest, io, host.batches),
        ("demo", _) => demo::run(rest, io, host.demo),
        ("serve", _) => match host.serve {
            Some(serve) => serve(rest),
            None => io.fail("This build has only the operator commands. It cannot serve."),
        },
        // An argument could be a credential, so never repeat it.
        _ => io.misuse("Unexpected arguments. Use --help for details."),
    }
}

/// [`run`] with this process's arguments, streams and environment.
pub fn run_process(host: &Host) -> u8 {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    run_here(&args, host)
}

/// [`run`] with these arguments and this process's streams and environment.
pub fn run_here(args: &[OsString], host: &Host) -> u8 {
    let mut io = Io {
        stdin: &mut std::io::stdin(),
        terminal: std::io::stdin().is_terminal(),
        out: &mut std::io::stdout(),
        err: &mut std::io::stderr(),
        env: &|name| std::env::var(name).ok(),
    };
    run(args, &mut io, host)
}
