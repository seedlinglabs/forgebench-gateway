//! The private listener, on a thread of its own so that requests can't hold up a revocation.

use crate::grants::Grants;
use crate::http::{self, Stream};
use gw_types::{Clock, Secret};
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::{Semaphore, oneshot};
use tokio::task::AbortHandle;
use tokio_rustls::TlsAcceptor;

/// Receives one line for the operator. It never contains a digest, a client or a secret.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;
/// Told whether the lease holds: after each message and four times a second.
pub type Ready = Arc<dyn Fn(bool) + Send + Sync>;

/// Where the control plane connects.
#[derive(Clone)]
pub enum Listen {
    /// A new socket in an existing directory that only this user may enter.
    Unix(PathBuf),
    /// Loopback, or any address with TLS. Needs a token.
    Tcp(SocketAddr, Option<Arc<rustls::ServerConfig>>),
}

/// Sizes and times.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Bytes of a snapshot.
    pub snapshot: u64,
    /// Bytes of a change.
    pub change: u64,
    /// Keys in all.
    pub grants: usize,
    /// For the handshake and the head of a request.
    pub head: Duration,
    /// Between two pieces of a body.
    pub idle: Duration,
    /// For a whole body.
    pub total: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            snapshot: 1 << 30,
            change: 16 << 20,
            grants: 2_000_000,
            head: Duration::from_secs(5),
            idle: Duration::from_secs(5),
            total: Duration::from_secs(120),
        }
    }
}

/// How the feed runs.
pub struct Options {
    /// Where it listens.
    pub listen: Listen,
    /// The control plane's own secret. Optional on a Unix socket, where the kernel names the user.
    pub token: Option<Secret>,
    /// How long grants stay valid after they were read. After it: 503.
    pub lease_seconds: u64,
    /// Sizes and times.
    pub limits: Limits,
}

enum Socket {
    Unix(std::os::unix::net::UnixListener),
    Tcp(std::net::TcpListener, Option<TlsAcceptor>),
}

/// Bound, but nobody is answered before [`start`](Feed::start).
pub struct Feed {
    socket: Socket,
    file: Option<SocketFile>,
    shared: Arc<Shared>,
}

/// A feed at work. Dropping it ends it.
pub struct Running {
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    address: Option<SocketAddr>,
    _file: Option<SocketFile>,
}

pub(crate) struct Shared {
    pub grants: Arc<Grants>,
    pub token: Option<Secret>,
    pub limits: Limits,
    pub log: Log,
    pub ready: Mutex<Option<Ready>>,
    /// Snapshots being read. A second one, so that one that hangs blocks nobody.
    pub snapshots: Semaphore,
    pub changes: Semaphore,
    fresh: AtomicBool,
    refused: AtomicU64,
    strangers: Mutex<VecDeque<(u64, AbortHandle)>>,
}

/// Connections that have not proven anything yet. One more ends the oldest, so whoever opens many
/// can't keep the control plane out.
const STRANGERS: usize = 64;
const TICK: Duration = Duration::from_millis(250);

impl Shared {
    fn waiting(&self) -> std::sync::MutexGuard<'_, VecDeque<(u64, AbortHandle)>> {
        self.strangers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn known(&self, id: u64) {
        self.waiting().retain(|(other, _)| *other != id);
    }

    pub fn tell(&self) {
        let fresh = self.grants.fresh();
        if self.fresh.swap(fresh, Ordering::Relaxed) && !fresh {
            (self.log)(
                "The grant lease has ended. Requests get 503 until the control plane sends grants.",
            );
        }
        if let Some(ready) = &*self.ready.lock().unwrap_or_else(PoisonError::into_inner) {
            ready(fresh);
        }
    }

    /// Log the 1st, 2nd, 4th, 8th and so on.
    pub fn refuse(&self, what: &str) {
        let count = self.refused.fetch_add(1, Ordering::Relaxed) + 1;
        if count.is_power_of_two() {
            (self.log)(&format!("Grant feed: {what} ({count} refused so far)"));
        }
    }
}

fn own_user(uid: u32) -> bool {
    uid == rustix::process::geteuid().as_raw()
}

/// Removes the socket at the end, unless another process has put its own there.
struct SocketFile {
    path: PathBuf,
    id: (u64, u64),
    /// Held until the socket is gone. The kernel gives it back if this process is killed.
    _lock: fs::File,
}
impl Drop for SocketFile {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|info| (info.dev(), info.ino()) == self.id) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Whoever may rename a directory on the way can put their own socket there. The control plane would
/// then hear from them that a revocation is confirmed.
fn safe_way(directory: &Path) -> io::Result<bool> {
    let whole = fs::canonicalize(directory)?;
    // The path as given counts too: it can lead through a link that somebody else may change.
    for above in directory.ancestors().chain(whole.ancestors()).skip(1) {
        let info = fs::metadata(above)?;
        let (owner, sticky) = (info.uid(), info.mode() & 0o1000 != 0);
        if !(owner == 0 || own_user(owner)) || info.mode() & 0o022 != 0 && !sticky {
            return Ok(false);
        }
    }
    Ok(true)
}

fn bind_unix(path: &Path) -> Result<(Socket, SocketFile), String> {
    let failed = |error: io::Error| format!("Unable to open the grant feed socket: {error}");
    let directory = path.parent().filter(|_| path.is_absolute());
    let directory = directory.ok_or("The grant feed socket needs an absolute path")?;
    let info = fs::symlink_metadata(directory).map_err(failed)?;
    if !info.is_dir() || !own_user(info.uid()) || info.mode() & 0o077 != 0 {
        return Err("Use a private directory (0700) for the grant feed socket".to_owned());
    }
    if !safe_way(directory).map_err(failed)? {
        let text = "Another user may write to a directory above the grant feed socket";
        return Err(text.to_owned());
    }
    // Two processes that start at once would both find a stale socket. The second one would then
    // remove the new socket of the first, which nobody could ever send grants to.
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    let mut options = fs::OpenOptions::new();
    let lock = options.write(true).create(true).truncate(false).mode(0o600).open(name);
    let lock = lock.map_err(failed)?;
    lock.try_lock().map_err(|error| match error {
        fs::TryLockError::WouldBlock => "Another process uses the grant feed socket".to_owned(),
        fs::TryLockError::Error(error) => failed(error),
    })?;
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(failed(error)),
        Ok(info) if !info.file_type().is_socket() => {
            return Err("The grant feed path exists and is not a socket".to_owned());
        }
        // Left by a process that was killed, or in use?
        Ok(_) => match std::os::unix::net::UnixStream::connect(path) {
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                fs::remove_file(path).map_err(failed)?;
            }
            _ => return Err("Another process uses the grant feed socket".to_owned()),
        },
    }
    let listener = std::os::unix::net::UnixListener::bind(path).map_err(failed)?;
    let info = fs::symlink_metadata(path).map_err(failed)?;
    let file = SocketFile { path: path.to_owned(), id: (info.dev(), info.ino()), _lock: lock };
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(failed)?;
    listener.set_nonblocking(true).map_err(failed)?;
    Ok((Socket::Unix(listener), file))
}

impl Feed {
    /// Check the settings and bind.
    ///
    /// # Errors
    /// The text names the setting to fix and never its value.
    pub fn open(options: Options, clock: Arc<dyn Clock>, log: Log) -> Result<Self, String> {
        let Options { listen, token, lease_seconds, limits } = options;
        if !(1..=86_400).contains(&lease_seconds) {
            return Err("The grant lease must be between 1 and 86400 seconds".to_owned());
        }
        let weak = |token: &Secret| {
            let text = token.expose();
            text.len() < 32 || !text.bytes().all(|b| b.is_ascii_graphic())
        };
        if token.as_ref().is_some_and(weak) {
            return Err("Use at least 32 visible ASCII characters for the grant feed token".into());
        }
        let (socket, file) = match listen {
            Listen::Unix(path) => {
                let (socket, file) = bind_unix(&path)?;
                (socket, Some(file))
            }
            Listen::Tcp(..) if token.is_none() => {
                return Err("The grant feed needs a token on a TCP address".to_owned());
            }
            Listen::Tcp(address, None) if !address.ip().is_loopback() => {
                return Err("The grant feed needs TLS outside loopback".to_owned());
            }
            Listen::Tcp(address, tls) => {
                let failed = |error| format!("Unable to open the grant feed address: {error}");
                let listener = std::net::TcpListener::bind(address).map_err(failed)?;
                listener.set_nonblocking(true).map_err(failed)?;
                (Socket::Tcp(listener, tls.map(TlsAcceptor::from)), None)
            }
        };
        let grants = Arc::new(Grants::new(lease_seconds, limits.grants, clock));
        let shared = Shared {
            grants,
            token,
            limits,
            log,
            ready: Mutex::new(None),
            snapshots: Semaphore::new(2),
            changes: Semaphore::new(8),
            fresh: AtomicBool::new(false),
            refused: AtomicU64::new(0),
            strangers: Mutex::default(),
        };
        Ok(Self { socket, file, shared: Arc::new(shared) })
    }

    /// The store for requests. Without a snapshot it refuses all of them with 503.
    pub fn grants(&self) -> Arc<Grants> {
        self.shared.grants.clone()
    }

    /// Answer the control plane until [`Running`] is dropped.
    ///
    /// # Errors
    /// No thread could be started.
    pub fn start(self, ready: Ready) -> Result<Running, String> {
        let Self { socket, file, shared } = self;
        let failed = |error: io::Error| format!("Unable to start the grant feed: {error}");
        let address = match &socket {
            Socket::Tcp(listener, _) => listener.local_addr().ok(),
            Socket::Unix(_) => None,
        };
        *shared.ready.lock().unwrap_or_else(PoisonError::into_inner) = Some(ready);
        shared.tell();
        let runtime =
            tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(failed)?;
        let (stop, stopped) = oneshot::channel();
        let work = move || {
            runtime.block_on(async {
                tokio::select! {
                    () = serve(socket, &shared) => {}
                    _ = stopped => {}
                }
            });
        };
        let thread = std::thread::Builder::new().name("gw-grants".into());
        let thread = thread.spawn(work).map_err(failed)?;
        Ok(Running { stop: Some(stop), thread: Some(thread), address, _file: file })
    }
}

impl Running {
    /// The address in use, if it is one.
    pub fn address(&self) -> Option<SocketAddr> {
        self.address
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

enum Listening {
    Unix(tokio::net::UnixListener),
    Tcp(tokio::net::TcpListener, Option<TlsAcceptor>),
}

async fn serve(socket: Socket, shared: &Arc<Shared>) {
    let listening = match socket {
        Socket::Unix(listener) => tokio::net::UnixListener::from_std(listener).map(Listening::Unix),
        Socket::Tcp(listener, tls) => {
            tokio::net::TcpListener::from_std(listener).map(|l| Listening::Tcp(l, tls))
        }
    };
    let listening = match listening {
        Ok(listening) => listening,
        Err(error) => return (shared.log)(&format!("The grant feed has failed: {error}")),
    };
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    for id in 0u64.. {
        let accepted = loop {
            tokio::select! {
                accepted = accept(&listening, shared) => break accepted,
                _ = tick.tick() => shared.tell(),
            }
        };
        let connection = match accepted {
            Ok(Some(connection)) => connection,
            Ok(None) => continue,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let owner = shared.clone();
        let task = tokio::spawn(async move {
            let limit = owner.limits.head;
            let opened = async {
                match connection {
                    Connection::Plain(stream) => Some(stream),
                    Connection::Tls(tls, stream) => {
                        let stream = tls.accept(stream).await.ok()?;
                        Some(Box::new(stream) as Box<dyn Stream>)
                    }
                }
            };
            if let Ok(Some(stream)) = tokio::time::timeout(limit, opened).await {
                http::answer(&owner, stream, id).await;
            }
            owner.known(id);
        });
        // The task can't have run yet: there is only this thread.
        let mut waiting = shared.waiting();
        waiting.push_back((id, task.abort_handle()));
        if waiting.len() > STRANGERS
            && let Some((_, oldest)) = waiting.pop_front()
        {
            oldest.abort();
        }
    }
}

enum Connection {
    Plain(Box<dyn Stream>),
    Tls(TlsAcceptor, tokio::net::TcpStream),
}

async fn accept(listening: &Listening, shared: &Shared) -> io::Result<Option<Connection>> {
    match listening {
        Listening::Unix(listener) => {
            let (stream, _) = listener.accept().await?;
            // The directory keeps others out already. This holds even if somebody opens it up.
            if !stream.peer_cred().is_ok_and(|peer| own_user(peer.uid())) {
                shared.refuse("a connection from another user");
                return Ok(None);
            }
            Ok(Some(Connection::Plain(Box::new(stream))))
        }
        Listening::Tcp(listener, tls) => {
            let (stream, _) = listener.accept().await?;
            let _ = stream.set_nodelay(true);
            Ok(Some(match tls {
                Some(tls) => Connection::Tls(tls.clone(), stream),
                None => Connection::Plain(Box::new(stream)),
            }))
        }
    }
}
