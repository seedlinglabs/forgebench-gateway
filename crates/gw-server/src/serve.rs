//! `forgebench-gateway serve`: from the environment to a listening server and back.

use crate::build::{Extras, MAX_BODY, build};
use crate::feed::Waits;
use gw_http_server::{Config as Http, Server, raise_descriptor_limit, stop_on_signals, tls};
use gw_policy_config::Config;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// How the process serves. Everything else is in the gateway's own settings.
#[derive(Clone, Debug)]
pub struct Options {
    /// `--listen`. The default is Python's `127.0.0.1:8000`.
    pub listen: SocketAddr,
    /// `--threads`. The default is one for each CPU this process may use.
    pub threads: usize,
    /// `--python-socket`: the Python gateway's private Unix socket.
    pub python: Option<PathBuf>,
    /// `--python-only`: serve nothing here but health routes. The way back.
    pub python_only: bool,
    /// `--tls-cert` and `--tls-key`. Without them the server speaks plain HTTP.
    pub tls: Option<(PathBuf, Option<PathBuf>)>,
    /// `--max-body-bytes`
    pub max_body: u64,
    /// `--max-body-memory` and `--max-client-body-memory`: see [`crate::Limits`].
    pub body_memory: (Option<u64>, Option<u64>),
    /// `--log-file`: every line also goes here and survives a crash.
    /// Late settlements write their spend to it.
    pub log: Option<PathBuf>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 8000)),
            threads: std::thread::available_parallelism().map_or(1, usize::from),
            python: None,
            python_only: false,
            tls: None,
            max_body: MAX_BODY,
            body_memory: (None, None),
            log: None,
        }
    }
}

/// What `serve` takes.
pub const USAGE: &str = "usage: forgebench-gateway serve [--listen ADDRESS:PORT] [--threads N]
       [--python-socket PATH [--python-only]] [--tls-cert FILE [--tls-key FILE]] [--max-body-bytes N]
       [--max-body-memory BYTES] [--max-client-body-memory BYTES] [--log-file PATH]";

impl Options {
    /// Read the arguments after `serve`. An error never repeats an argument, because it could be a credential.
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut options = Self::default();
        let (mut cert, mut key) = (None, None);
        let mut args = args.into_iter();
        while let Some(name) = args.next() {
            let mut value = || args.next().ok_or(USAGE);
            match name.as_str() {
                "--listen" => options.listen = value()?.parse().map_err(|_| USAGE)?,
                "--threads" => {
                    let threads = value()?.parse().ok().filter(|n| (1..=1024).contains(n));
                    options.threads = threads.ok_or(USAGE)?;
                }
                "--python-only" => options.python_only = true,
                "--python-socket" => options.python = Some(value()?.into()),
                "--tls-cert" => cert = Some(PathBuf::from(value()?)),
                "--tls-key" => key = Some(PathBuf::from(value()?)),
                "--max-body-bytes" => options.max_body = value()?.parse().map_err(|_| USAGE)?,
                "--max-body-memory" => {
                    options.body_memory.0 = Some(value()?.parse().map_err(|_| USAGE)?);
                }
                "--max-client-body-memory" => {
                    options.body_memory.1 = Some(value()?.parse().map_err(|_| USAGE)?);
                }
                "--log-file" => options.log = Some(value()?.into()),
                _ => return Err(USAGE.to_owned()),
            }
        }
        if key.is_some() && cert.is_none() {
            return Err(USAGE.to_owned());
        }
        options.tls = cert.map(|cert| (cert, key));
        Ok(options)
    }
}

/// A log that survives a crash. Each line goes to standard error and, with a file, to the kernel
/// before this returns, so it outlives this process. A thread then puts it on disk at once, for the
/// case that the host fails too: waiting for that here would hold up requests just when a store is
/// in trouble. The file is private to this user and only grows.
///
/// # Errors
/// The file can't be opened for appending.
pub fn durable_log(path: Option<&std::path::Path>) -> Result<gw_attempts::Log, String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::{Mutex, PoisonError};
    let file = path.map(|path| {
        let mut options = std::fs::OpenOptions::new();
        let file = options.append(true).create(true).mode(0o600).open(path);
        file.map(Mutex::new).map_err(|error| format!("Unable to open the log file: {error}"))
    });
    let file = file.transpose()?;
    // One waiting request to sync covers every line written before it runs.
    let (sync, asked) = std::sync::mpsc::sync_channel::<()>(1);
    if let Some(file) = &file {
        let file = file.lock().unwrap_or_else(PoisonError::into_inner).try_clone();
        let file = file.map_err(|error| format!("Unable to open the log file: {error}"))?;
        let work = move || {
            while asked.recv().is_ok() {
                if file.sync_data().is_err() {
                    let _ = writeln!(std::io::stderr(), "The log file could not be synced");
                }
            }
        };
        let thread = std::thread::Builder::new().name("gw-log".into()).spawn(work);
        thread.map_err(|error| format!("Unable to start: {error}"))?;
    }
    Ok(Arc::new(move |line| {
        // `eprintln!` panics when nobody reads standard error any more.
        let _ = writeln!(std::io::stderr(), "{line}");
        let Some(file) = &file else { return };
        let mut file = file.lock().unwrap_or_else(PoisonError::into_inner);
        let now = gw_types::Clock::wall(&gw_types::SystemClock::new());
        // One write, so that a crash can't leave half a line.
        if file.write_all(format!("{now:.3} {line}\n").as_bytes()).is_err() {
            let _ = writeln!(std::io::stderr(), "The log file could not be written");
        }
        let _ = sync.try_send(());
    }))
}

/// Serve until a stop signal, then settle. The text of an error is for the operator.
pub fn run(config: Config, options: &Options, extras: Extras) -> Result<(), String> {
    raise_descriptor_limit();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(options.threads)
        .enable_all()
        .build()
        .map_err(|error| format!("Unable to start: {error}"))?;
    let done = runtime.block_on(serve(config, options, extras));
    // Whatever still blocks a thread now is a file or a name lookup. Don't wait for it.
    runtime.shutdown_timeout(Duration::from_secs(1));
    done
}

async fn serve(config: Config, options: &Options, extras: Extras) -> Result<(), String> {
    let log = extras.log.clone();
    for line in &config.notices {
        log(line);
    }
    let mut http = Http {
        unversioned_routes: config.process.unversioned_routes,
        litellm_correlation: config.process.litellm_correlation,
        log: Arc::new({
            let log = log.clone();
            move |line| log(line)
        }),
        ..Http::default()
    };
    if let Some((cert, key)) = &options.tls {
        let loaded = tls::load(cert, key.as_deref());
        http.tls =
            Some(loaded.map_err(|error| format!("Unable to load the certificate: {error}"))?);
    }
    let feed = config.auth.feed.as_ref();
    let feed = feed.map(|feed| crate::feed::open(feed, extras.clock.clone(), log.clone()));
    let feed = feed.transpose()?;
    let keys = feed.as_ref().map(|feed| feed.grants() as Arc<dyn gw_types::KeyStore>);
    let extras = Extras {
        keys: keys.or(extras.keys),
        python: options.python.clone(),
        python_only: options.python_only,
        max_body: options.max_body,
        threads: options.threads,
        body_memory: options.body_memory,
        ..extras
    };
    let app = build(config, extras).map_err(|error| error.0)?;
    let stop = stop_on_signals().map_err(|error| error.to_string())?;
    let server =
        Server::bind(options.listen, http).map_err(|error| format!("Unable to listen: {error}"))?;
    log(&format!("Serving on {}", server.address()));
    app.start();
    // A load balancer must not send anyone here before both halves can answer, nor without grants.
    let waits = Waits::new(server.readiness(), options.python.is_none(), feed.is_none());
    let feed = feed.map(|feed| {
        let waits = waits.clone();
        feed.start(Arc::new(move |fresh| waits.grants(fresh)))
    });
    let feed = feed.transpose()?;
    if let Some(socket) = options.python.clone() {
        tokio::spawn(async move {
            while tokio::net::UnixStream::connect(&socket).await.is_err() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            waits.python();
        });
    }
    server.serve(Arc::new(app.clone()), stop).await;
    // The server has waited for its requests already. What is left are settlements.
    if !app.shutdown(Duration::from_secs(1), gw_attempts::Attempts::DRAIN).await {
        log("Some calls were still open at the end. Their holds stay pending.");
    }
    // Not before: requests look at their grants again until the last upload has ended.
    drop(feed);
    for (reason, count) in app.bridged().into_iter().filter(|(_, count)| *count > 0) {
        log(&format!("{count} requests went to Python: {reason}"));
    }
    Ok(())
}
