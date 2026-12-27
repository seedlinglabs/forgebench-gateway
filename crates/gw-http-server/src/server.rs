//! Listening, spreading connections over threads, and the graceful stop.
use crate::config::Config;
use crate::conn::{self, Core, Phase};
use crate::types::Service;
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Semaphore, watch};
use tokio::time::{sleep, timeout};

/// How long to pause when the process has no free descriptor. Clients then wait in the queue.
const PAUSE: Duration = Duration::from_millis(50);

/// A listening socket that serves nothing yet.
pub struct Server {
    core: Arc<Core>,
    listener: TcpListener,
    address: SocketAddr,
}

/// How a server ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Report {
    /// Connections that outlived `graceful_timeout` and were told to stop.
    pub cut: usize,
    /// Of these, the ones that also outlived `settle_timeout` and were dropped.
    pub dropped: usize,
}

/// Says when a server should stop, and how urgently.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Stop {
    /// Go on.
    No,
    /// Finish the requests that are here.
    Graceful,
    /// Skip `graceful_timeout`.
    Now,
}

/// Tells the health routes whether the application is ready.
#[derive(Clone)]
pub struct Readiness(Arc<Core>);

impl Readiness {
    /// `false` makes `/health/readiness` answer 503. A new server is ready.
    pub fn set(&self, ready: bool) {
        self.0.ready.store(ready, Ordering::Relaxed);
    }
}

impl Server {
    /// Listen on `address`. Call this inside a tokio runtime.
    pub fn bind(address: SocketAddr, config: Config) -> io::Result<Self> {
        let socket = if address.is_ipv4() { TcpSocket::new_v4() } else { TcpSocket::new_v6() }?;
        socket.set_reuseaddr(true)?;
        socket.bind(address)?;
        let listener = socket.listen(config.backlog)?;
        let address = listener.local_addr()?;
        Ok(Self { core: Core::new(config), listener, address })
    }

    /// The address in use, with the real port if port 0 was asked for.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// A handle for the health routes.
    pub fn readiness(&self) -> Readiness {
        Readiness(self.core.clone())
    }

    /// Serve until `stop` says otherwise, then finish what is open. The port is closed at once.
    pub async fn serve(self, service: Arc<dyn Service>, stop: watch::Receiver<Stop>) -> Report {
        self.serve_on(stop, move |core, stream, peer| {
            let service = service.clone();
            async move { conn::serve(core, service, stream, peer).await }
        })
        .await
    }

    /// Like `serve`, but every connection stays on the thread that had the fewest when it came.
    /// Each runtime has one thread and its own service. Only for the comparison in README.md.
    #[doc(hidden)]
    pub async fn serve_per_core(
        self,
        threads: Vec<(tokio::runtime::Handle, Arc<dyn Service>)>,
        stop: watch::Receiver<Stop>,
    ) -> Report {
        let open: Vec<_> = threads.iter().map(|_| Arc::new(AtomicUsize::new(0))).collect();
        self.serve_on(stop, move |core, stream, peer| {
            let least = (0..open.len()).min_by_key(|i| open[*i].load(Ordering::Relaxed));
            let i = least.unwrap_or(0);
            let (count, (handle, service)) = (open[i].clone(), threads[i].clone());
            count.fetch_add(1, Ordering::Relaxed);
            let task = stream.into_std().map(|stream| {
                handle.spawn(async move {
                    if let Ok(stream) = TcpStream::from_std(stream) {
                        conn::serve(core, service, stream, peer).await;
                    }
                    count.fetch_sub(1, Ordering::Relaxed);
                })
            });
            async move {
                if let Ok(task) = task {
                    let _ = task.await;
                }
            }
        })
        .await
    }

    async fn serve_on<F>(
        self,
        mut stop: watch::Receiver<Stop>,
        connection: impl Fn(Arc<Core>, TcpStream, SocketAddr) -> F,
    ) -> Report
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let Self { core, listener, .. } = self;
        let config = &core.config;
        let most = config.max_connections.unwrap_or_else(default_connections);
        let most = most.clamp(1, Semaphore::MAX_PERMITS.min(u32::MAX as usize));
        // A connection holds a place until it is closed.
        let places = Arc::new(Semaphore::new(most));
        let mut full = false;
        let mut stopping = false;
        loop {
            // After the stop, take only what already waits in the queue.
            let next = async {
                let place = places.clone().acquire_owned().await;
                (place, listener.accept().await)
            };
            let taken = if stopping {
                timeout(Duration::ZERO, next).await.ok()
            } else {
                tokio::select! {
                    next = next => Some(next),
                    () = asked(&mut stop, Stop::Graceful) => {
                        stopping = true;
                        continue;
                    }
                }
            };
            let Some((Ok(place), accepted)) = taken else { break };
            match accepted {
                Ok((stream, peer)) => {
                    full = false;
                    let serving = connection(core.clone(), stream, peer);
                    tokio::spawn(async move {
                        serving.await;
                        drop(place);
                    });
                }
                // The client left while it was waiting.
                Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => {}
                Err(_) if stopping => break,
                Err(e) => {
                    if !std::mem::replace(&mut full, true) {
                        (config.log)(&format!("new connections have to wait: {e}"));
                    }
                    sleep(PAUSE).await;
                }
            }
        }
        drop(listener);
        core.phase.send_replace(Phase::Drain);
        let mut report = Report::default();
        let empty = || async { drop(places.acquire_many(most as u32).await) };
        let hurry = asked(&mut stop, Stop::Now);
        tokio::select! {
            () = empty() => return report,
            _ = timeout(config.graceful_timeout, hurry) => {}
        }
        report.cut = most - places.available_permits();
        core.phase.send_replace(Phase::Cut);
        if timeout(config.settle_timeout, empty()).await.is_err() {
            report.dropped = most - places.available_permits();
            core.phase.send_replace(Phase::Kill);
            let _ = timeout(Duration::from_secs(1), empty()).await;
        }
        if report.cut > 0 {
            let Report { cut, dropped } = report;
            (config.log)(&format!("stopped with {cut} connections cut, {dropped} of them dropped"));
        }
        report
    }
}

/// Resolves once `stop` is at least `at`. If nobody can ask any more, it never does.
async fn asked(stop: &mut watch::Receiver<Stop>, at: Stop) {
    if stop.wait_for(|s| *s >= at).await.is_err() {
        std::future::pending().await
    }
}

/// SIGTERM and SIGINT ask for a graceful stop. A second one skips the waiting.
pub fn stop_on_signals() -> io::Result<watch::Receiver<Stop>> {
    let (mut term, mut int) = (signal(SignalKind::terminate())?, signal(SignalKind::interrupt())?);
    let (send, receive) = watch::channel(Stop::No);
    tokio::spawn(async move {
        for step in [Stop::Graceful, Stop::Now] {
            tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
            send.send_replace(step);
        }
    });
    Ok(receive)
}

/// Raise the soft descriptor limit to the hard one, as workers.py does. Returns the limit.
pub fn raise_descriptor_limit() -> Option<u64> {
    let Rlimit { maximum, .. } = getrlimit(Resource::Nofile);
    // macOS refuses values above a kernel limit. The old limit then stays.
    let _ = setrlimit(Resource::Nofile, Rlimit { current: maximum, maximum });
    getrlimit(Resource::Nofile).current
}

/// Three quarters of the descriptors. Provider connections and stores need the rest.
fn default_connections() -> usize {
    let limit = getrlimit(Resource::Nofile).current.unwrap_or(1 << 20);
    usize::try_from(limit / 4 * 3).unwrap_or(1 << 20)
}
