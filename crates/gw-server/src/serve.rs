//! `forgebench-gateway serve`: from the environment to a listening server and back.

use crate::build::{Extras, MAX_BODY, build};
use crate::feed::Waits;
use gw_http_server::{Config as Http, Server, raise_descriptor_limit, stop_on_signals, tls};
use gw_policy_config::Config;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// How the process serves. Everything else is in the gateway's own settings.
#[derive(Clone, Debug)]
pub struct Options {
    /// `--listen`, or `--host` and `--port`. The default is Python's `127.0.0.1:8000`.
    pub listen: SocketAddr,
    /// `--threads` or `--workers`. The default is one for each CPU this process may use.
    pub threads: usize,
    /// `--python-socket`: the Python gateway's private Unix socket.
    pub python: Option<PathBuf>,
    /// `--python-only`: serve nothing here but health routes. The way back.
    pub python_only: bool,
    /// `--tls-cert` and `--tls-key`, or Python's `--ssl-certfile` and `--ssl-keyfile`. Without them the server speaks plain HTTP.
    pub tls: Option<(PathBuf, Option<PathBuf>)>,
    /// `--max-body-bytes`
    pub max_body: u64,
    /// `--max-body-memory` and `--max-client-body-memory`: see [`crate::Limits`].
    pub body_memory: (Option<u64>, Option<u64>),
    /// `--log-file`: every line also goes here and survives a crash.
    /// Late settlements write their spend to it.
    pub log: Option<PathBuf>,
    /// `--graceful-timeout`: how long open requests may go on after a stop signal.
    pub graceful: Duration,
    /// `--settle-timeout`: how long the requests that were cut off then may take to settle.
    pub settle: Duration,
    /// `--keep-alive` and `--backlog`. Without them the server's defaults apply.
    pub keep_alive: Option<Duration>,
    /// See `keep_alive`.
    pub backlog: Option<u32>,
    /// `--check`: check these options and the configuration, and don't serve.
    pub check: bool,
    /// Options of Python's workers that were given and do nothing here.
    pub unused: Vec<&'static str>,
}

/// After both limits, what the last late settlements may take. Python kills a worker then too.
const LAST: Duration = Duration::from_secs(3);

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
            graceful: Duration::from_secs(20),
            settle: Duration::from_secs(5),
            keep_alive: None,
            backlog: None,
            check: false,
            unused: Vec::new(),
        }
    }
}

/// What `serve` takes.
pub const USAGE: &str =
    "usage: forgebench-gateway serve [--check] [--listen ADDRESS:PORT | --host HOST --port PORT]
       [--threads N] [--tls-cert FILE [--tls-key FILE]] [--log-file PATH]
       [--graceful-timeout SECONDS] [--settle-timeout SECONDS] [--keep-alive SECONDS] [--backlog N]
       [--max-body-bytes N] [--max-body-memory BYTES] [--max-client-body-memory BYTES]
       [--python-socket PATH [--python-only]]

  --check              Check these options and the configuration, and exit before serving.
  --graceful-timeout   Seconds for open requests after SIGTERM. Default: 20
  --settle-timeout     Seconds for the requests cut off then to settle. Default: 5
                       The process ends within both together and 4 seconds more.

The options of `python -m forgebench_gateway.workers` work too: --workers is --threads,
--ssl-certfile and --ssl-keyfile are --tls-cert and --tls-key. --loop, --http, --stuck-timeout,
--log-level, --no-proxy-headers and --forwarded-allow-ips are accepted and do nothing.";

/// A name or address, as Python's `--host` takes it. IPv4 first, like most resolvers' users expect.
fn address(host: &str, port: u16) -> Option<SocketAddr> {
    if host.is_empty() {
        return None;
    }
    let found: Vec<_> = (host, port).to_socket_addrs().ok()?.collect();
    found.iter().find(|at| at.is_ipv4()).or(found.first()).copied()
}

fn seconds(text: &str) -> Option<Duration> {
    let seconds = text.parse::<f64>().ok().filter(|n| (0.0..=86_400.0).contains(n))?;
    Some(Duration::from_secs_f64(seconds))
}

impl Options {
    /// Read the arguments after `serve`. An error never repeats an argument, because it could be a credential.
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut options = Self::default();
        let (mut cert, mut key) = (None, None);
        let (mut host, mut port, mut listen) = (None, None, false);
        let mut args = args.into_iter();
        while let Some(name) = args.next() {
            // `--name=value`, as Python's parser takes it too.
            let (name, mut attached) = match name.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
                None => (name, None),
            };
            if attached.is_some()
                && matches!(&*name, "--python-only" | "--check" | "--no-proxy-headers")
            {
                return Err(USAGE.to_owned());
            }
            let mut value = || attached.take().or_else(|| args.next()).ok_or(USAGE);
            match name.as_str() {
                "--listen" => {
                    listen = true;
                    options.listen = value()?.parse().map_err(|_| USAGE)?;
                }
                "--host" => host = Some(value()?),
                "--port" => port = Some(value()?.parse::<u16>().map_err(|_| USAGE)?),
                "--check" => options.check = true,
                "--threads" | "--workers" => {
                    let threads = value()?.parse().ok().filter(|n| (1..=1024).contains(n));
                    options.threads = threads.ok_or(USAGE)?;
                }
                "--python-only" => options.python_only = true,
                "--python-socket" => options.python = Some(value()?.into()),
                "--tls-cert" | "--ssl-certfile" => cert = Some(PathBuf::from(value()?)),
                "--graceful-timeout" => options.graceful = seconds(&value()?).ok_or(USAGE)?,
                "--settle-timeout" => options.settle = seconds(&value()?).ok_or(USAGE)?,
                "--keep-alive" => {
                    options.keep_alive = Some(seconds(&value()?).ok_or(USAGE)?);
                }
                "--backlog" => {
                    let backlog = value()?.parse().ok().filter(|n| (1..=65_535).contains(n));
                    options.backlog = Some(backlog.ok_or(USAGE)?);
                }
                "--no-proxy-headers" => options.unused.push("--no-proxy-headers"),
                "--stuck-timeout" => {
                    seconds(&value()?).ok_or(USAGE)?;
                    options.unused.push("--stuck-timeout");
                }
                "--forwarded-allow-ips" => {
                    value()?;
                    options.unused.push("--forwarded-allow-ips");
                }
                "--loop" => {
                    let known = ["auto", "asyncio", "uvloop"].contains(&&*value()?);
                    known.then(|| options.unused.push("--loop")).ok_or(USAGE)?;
                }
                "--http" => {
                    let known = ["auto", "h11", "httptools"].contains(&&*value()?);
                    known.then(|| options.unused.push("--http")).ok_or(USAGE)?;
                }
                "--log-level" => {
                    let known = ["debug", "info", "warning", "error"].contains(&&*value()?);
                    known.then(|| options.unused.push("--log-level")).ok_or(USAGE)?;
                }
                "--tls-key" | "--ssl-keyfile" => key = Some(PathBuf::from(value()?)),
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
        if host.is_some() || port.is_some() {
            if listen {
                return Err(USAGE.to_owned());
            }
            let host = host.as_deref().unwrap_or("127.0.0.1");
            let found = address(host, port.unwrap_or(8000));
            options.listen = found.ok_or("--host is no address or name of this machine")?;
        }
        Ok(options)
    }

    /// What `serve` would refuse in these options, apart from an address that is in use. The new
    /// gateway may be checked while the old one still has it.
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if let Some((cert, key)) = &self.tls {
            problems.extend(tls::load(cert, key.as_deref()).err().map(uncertified));
        }
        let (total, share) = self.body_memory;
        problems.extend(crate::Limits::new(total, share, self.max_body).err());
        if self.python_only && self.python.is_none() {
            problems.push("--python-only needs --python-socket".to_owned());
        }
        problems
    }
}

fn uncertified(error: tls::TlsError) -> String {
    format!("Unable to load the certificate: {error}")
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

/// How long Python may take to answer its own readiness route.
const PROBE: Duration = Duration::from_secs(5);

/// Whether Python is there and its event loop answers.
async fn python_answers(socket: &std::path::Path, limit: Duration) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let ask = async {
        let mut python = tokio::net::UnixStream::connect(socket).await?;
        let head = b"GET /health/readiness HTTP/1.1\r\nhost: gateway\r\nconnection: close\r\n\r\n";
        python.write_all(head).await?;
        let mut line = [0; 12];
        python.read_exact(&mut line).await?;
        std::io::Result::Ok(line.ends_with(b" 200"))
    };
    matches!(tokio::time::timeout(limit, ask).await, Ok(Ok(true)))
}

/// A load balancer must not send anyone here before both halves can answer. If Python serves every
/// request, that holds for `always`: without it, each of them would be a quick 503, and quick
/// refusals attract more traffic.
async fn follow_python(socket: PathBuf, always: bool, limit: Duration, set: impl Fn(bool)) {
    loop {
        let up = python_answers(&socket, limit).await;
        set(up);
        if up && !always {
            return;
        }
        tokio::time::sleep(Duration::from_millis(if up { 1000 } else { 50 })).await;
    }
}

async fn serve(config: Config, options: &Options, extras: Extras) -> Result<(), String> {
    let log = extras.log.clone();
    for line in &config.notices {
        log(line);
    }
    for line in config.budget.iter().flat_map(|budget| budget.describe_holds()) {
        log(&line);
    }
    if !options.unused.is_empty() {
        log(&format!("Without effect in this gateway: {}", options.unused.join(", ")));
    }
    // First, so that a stop during the start isn't lost. As process 1 of a container there is no
    // default action either.
    let stop = stop_on_signals().map_err(|error| error.to_string())?;
    survive_hangups(&log).map_err(|error| error.to_string())?;
    let asked = Arc::new(OnceLock::new());
    tokio::spawn({
        let (mut stop, asked, log, limit) =
            (stop.clone(), asked.clone(), log.clone(), options.graceful);
        async move {
            if stop.wait_for(|stop| *stop >= gw_http_server::Stop::Graceful).await.is_ok() {
                let _ = asked.set(Instant::now());
                log(&format!("Stopping. Open requests have {} seconds.", limit.as_secs_f64()));
            }
        }
    });
    let mut http = Http {
        graceful_timeout: options.graceful,
        settle_timeout: options.settle,
        unversioned_routes: config.process.unversioned_routes,
        litellm_correlation: config.process.litellm_correlation,
        log: Arc::new({
            let log = log.clone();
            move |line| log(line)
        }),
        ..Http::default()
    };
    http.keep_alive = options.keep_alive.unwrap_or(http.keep_alive);
    http.backlog = options.backlog.unwrap_or(http.backlog);
    if let Some((cert, key)) = &options.tls {
        http.tls = Some(tls::load(cert, key.as_deref()).map_err(uncertified)?);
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
        let always = app.needs_python();
        tokio::spawn(follow_python(socket, always, PROBE, move |up| waits.python(up)));
    }
    server.serve(Arc::new(app.clone()), stop).await;
    // The server has waited for its requests already. What is left are settlements.
    // They share what is left of the promised time, because a supervisor kills after it.
    let used = asked.get().map_or(Duration::ZERO, Instant::elapsed);
    let left = (options.graceful + options.settle + LAST).saturating_sub(used);
    let left = left.max(Duration::from_secs(1));
    let grace = Duration::from_secs(1).min(left / 4);
    let limit = gw_attempts::Attempts::DRAIN.min((left - grace) / 2);
    if !tokio::time::timeout(left, app.shutdown(grace, limit)).await.unwrap_or(false) {
        log("Some calls were still open at the end. Their holds stay pending.");
    }
    // Not before: requests look at their grants again until the last upload has ended.
    drop(feed);
    for (reason, count) in app.bridged().into_iter().filter(|(_, count)| *count > 0) {
        log(&format!("{count} requests went to Python: {reason}"));
    }
    log("Stopped");
    Ok(())
}

/// By default SIGHUP kills at once, and every open request leaves its hold pending. Nothing can be
/// read again while serving: prices, limits and keys of open requests must not change under them.
/// So the signal changes nothing and says so. A supervisor that wants an end sends SIGTERM.
fn survive_hangups(log: &gw_attempts::Log) -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let (mut hangups, log) = (signal(SignalKind::hangup())?, log.clone());
    tokio::spawn(async move {
        while hangups.recv().await.is_some() {
            log("SIGHUP ignored: settings are read only at the start. Restart to change them.");
        }
    });
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;
    use tokio::sync::watch;
    use tokio::time::timeout;

    fn parse(line: &str) -> Result<Options, String> {
        Options::parse(line.split_whitespace().map(str::to_owned))
    }

    #[test]
    fn takes_the_options_of_pythons_workers() {
        let line = "--workers 4 --host 0.0.0.0 --port=9000 --graceful-timeout 7.5 --settle-timeout 2 \
                    --keep-alive 5 --backlog 64 --loop auto --http h11 --stuck-timeout 60 \
                    --log-level warning --no-proxy-headers --forwarded-allow-ips * \
                    --ssl-certfile c.pem --ssl-keyfile k.pem";
        let options = parse(line).unwrap();
        assert_eq!(options.listen, SocketAddr::from(([0, 0, 0, 0], 9000)));
        assert_eq!((options.threads, options.backlog), (4, Some(64)));
        let times = (options.graceful, options.settle, options.keep_alive);
        let ms = Duration::from_millis;
        assert_eq!(times, (ms(7500), ms(2000), Some(ms(5000))));
        assert_eq!(options.tls, Some(("c.pem".into(), Some("k.pem".into()))));
        assert_eq!(options.unused.len(), 6);
        assert_eq!(parse("--port 1").unwrap().listen, SocketAddr::from(([127, 0, 0, 1], 1)));
        assert_eq!(parse("--host ::1").unwrap().listen.to_string(), "[::1]:8000");
        assert_eq!(parse("").unwrap().listen, Options::default().listen);
    }

    #[test]
    fn refuses_the_rest_without_repeating_it() {
        for bad in [
            "--workers 0",
            "--port 65536",
            "--port",
            "--host",
            "--loop sk-secret",
            "--log-level x",
            "--listen 0.0.0.0:1 --port 2",
            "--graceful-timeout -1",
            "--graceful-timeout nan",
            "--settle-timeout inf",
            "--app sk-secret",
            "--check=sk-secret",
            "--ssl-keyfile k",
            "--backlog 0",
            "--sk-secret=1",
            "sk-secret",
            "--host sk-secret/",
        ] {
            let error = parse(bad).unwrap_err();
            assert!(!error.contains("sk-secret"), "{bad}: {error}");
        }
    }

    /// Python that answers each connection, or accepts it and hangs.
    fn python(socket: &std::path::Path, hangs: bool) -> tokio::task::JoinHandle<()> {
        let _ = std::fs::remove_file(socket);
        let listener = UnixListener::bind(socket).unwrap();
        tokio::spawn(async move {
            let mut open = Vec::new();
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                if hangs {
                    open.push(stream);
                    continue;
                }
                let _ = stream.read(&mut [0; 999]).await;
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n").await;
            }
        })
    }

    #[tokio::test]
    async fn readiness_follows_the_python_that_serves_everything() {
        let socket = std::env::temp_dir().join(format!("gw-follow-{}.sock", std::process::id()));
        let (set, mut seen) = watch::channel(false);
        let limit = Duration::from_millis(300);
        let task = tokio::spawn(follow_python(socket.clone(), true, limit, move |up| {
            set.send_if_modified(|now| std::mem::replace(now, up) != up);
        }));
        for hangs in [false, true, false] {
            let own = python(&socket, hangs);
            let long = Duration::from_secs(9);
            timeout(long, seen.wait_for(|up| *up != hangs)).await.unwrap().unwrap();
            own.abort();
            let _ = own.await;
            timeout(long, seen.wait_for(|up| !*up)).await.unwrap().unwrap();
        }
        task.abort();
        // Beside native routes, Python only has to be there once.
        let _own = python(&socket, false);
        let once = follow_python(socket.clone(), false, limit, |_| ());
        timeout(Duration::from_secs(9), once).await.unwrap();
        let _ = std::fs::remove_file(socket);
    }
}
