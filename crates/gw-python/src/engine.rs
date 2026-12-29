//! One runtime and one set of connections per process.

use gw_http_client::{Client, Options, Trust};
use std::future::Future;
use std::mem;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::runtime::{Builder, Handle, Runtime};
use tokio::task::AbortHandle;

use crate::ready::lock;

/// The runtime with its connections. A forked child must make a new one: the threads of its parent
/// don't exist there, but the parent's sockets do.
pub struct Engine {
    process: u32,
    handle: Handle,
    runtime: Mutex<Option<Runtime>>,
    client: Option<Arc<Client>>,
}

impl Engine {
    /// `ca_file` and `ca_dir` as in `SSL_CERT_FILE` and `SSL_CERT_DIR`. Proxies are never used: a
    /// caller that needs one has to send in another way.
    pub fn new(ca_file: Option<&str>, ca_dir: Option<&str>) -> Result<Self, String> {
        let trust = Trust::from_settings(ca_file, ca_dir).map_err(|e| e.to_string())?;
        let mut options = Options::new(trust);
        options.user_agent = Some(concat!("forgebench-gateway/", env!("CARGO_PKG_VERSION")).into());
        let client = Client::new(options).map_err(|e| e.to_string())?;
        // Python itself uses one thread for all calls of a worker, so one more is enough here.
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(8) // Name lookups.
            .thread_name("fb-gateway")
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            process: std::process::id(),
            handle: runtime.handle().clone(),
            runtime: Mutex::new(Some(runtime)),
            client: Some(Arc::new(client)),
        })
    }

    /// False in a forked child.
    pub fn ours(&self) -> bool {
        self.process == std::process::id()
    }

    /// False in a forked child and after [`close`](Self::close).
    pub fn alive(&self) -> bool {
        self.ours() && lock(&self.runtime).is_some()
    }

    /// The connections. `None` never happens before the drop.
    pub(crate) fn client(&self) -> Option<Arc<Client>> {
        self.client.clone()
    }

    pub(crate) fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) -> AbortHandle {
        self.handle.spawn(task).abort_handle()
    }

    /// Lets `task` run now with this runtime's clock.
    pub(crate) fn enter<T>(&self, task: impl FnOnce() -> T) -> T {
        let _guard = self.handle.enter();
        task()
    }

    /// (busy, idle) connections.
    pub fn connections(&self) -> (usize, usize) {
        self.client.as_ref().map_or((0, 0), |client| client.connections())
    }

    /// End every call and close every connection. Later calls fail at once.
    pub fn close(&self) {
        if !self.ours() {
            return;
        }
        if let Some(client) = &self.client {
            client.close();
        }
        if let Some(runtime) = lock(&self.runtime).take() {
            runtime.shutdown_timeout(Duration::from_secs(1));
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let runtime = lock(&self.runtime).take();
        if self.ours() {
            if let Some(runtime) = runtime {
                runtime.shutdown_background(); // Never wait in a destructor.
            }
        } else {
            // Its threads are gone, and closing its sockets would change the parent's event queue.
            mem::forget(runtime);
            mem::forget(self.client.take());
        }
    }
}
