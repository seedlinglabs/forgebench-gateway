//! The operator commands alone. The server binary calls [`gw_cli::run`] with its own `serve`.

use std::process::ExitCode;

fn main() -> ExitCode {
    ExitCode::from(gw_cli::run_process(&gw_cli::Host::default()))
}
