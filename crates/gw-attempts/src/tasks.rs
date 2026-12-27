//! Work that must finish even if nobody waits for it any more.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::{oneshot, watch};

/// Receives one line per event that an operator may have to act on. The lines hold attempt IDs
/// and amounts, never prompts, names of clients or credentials.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

struct Inner {
    running: AtomicUsize,
    changed: watch::Sender<()>,
    stop: watch::Sender<bool>,
    runtime: Option<Handle>,
}

/// Counts the tasks of one gateway, so that a shutdown can wait for them.
#[derive(Clone)]
pub(crate) struct Tasks(Arc<Inner>);

/// Counts as running until it is dropped.
pub(crate) struct Running(Tasks);
impl Drop for Running {
    fn drop(&mut self) {
        self.0.0.running.fetch_sub(1, SeqCst);
        self.0.0.changed.send_replace(());
    }
}

impl Tasks {
    pub fn new() -> Self {
        Self(Arc::new(Inner {
            running: AtomicUsize::new(0),
            changed: watch::channel(()).0,
            stop: watch::channel(false).0,
            runtime: Handle::try_current().ok(),
        }))
    }

    pub fn enter(&self) -> Running {
        self.0.running.fetch_add(1, SeqCst);
        Running(self.clone())
    }

    /// Run `work` on a task of its own. Without a runtime it is dropped, and what it owns
    /// reports that by itself.
    pub fn spawn(&self, work: impl Future<Output = ()> + Send + 'static) {
        let running = self.enter();
        let work = async move {
            let _running = running;
            work.await;
        };
        if let Ok(runtime) = Handle::try_current() {
            runtime.spawn(work);
        } else if let Some(runtime) = &self.0.runtime {
            runtime.spawn(work);
        }
    }

    /// The same, for a caller that wants the result. If it stops waiting, the work goes on and
    /// the result is dropped. `None` if the work panicked or the runtime ended.
    pub async fn run<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Option<T> {
        let (send, receive) = oneshot::channel();
        self.spawn(async move {
            // A failed send returns the value here, and dropping it undoes what it holds.
            drop(send.send(work.await));
        });
        receive.await.ok()
    }

    /// Resolves once waiting for providers has to stop.
    pub async fn stopped(&self) {
        let mut stop = self.0.stop.subscribe();
        if stop.wait_for(|stop| *stop).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    pub fn stop(&self) {
        self.0.stop.send_replace(true);
    }

    pub fn is_stopped(&self) -> bool {
        *self.0.stop.borrow()
    }

    pub fn running(&self) -> usize {
        self.0.running.load(SeqCst)
    }

    /// False if some still run after `limit`.
    pub async fn idle(&self, limit: Duration) -> bool {
        let mut changed = self.0.changed.subscribe();
        let wait = async {
            while self.running() > 0 {
                if changed.changed().await.is_err() {
                    return;
                }
            }
        };
        tokio::time::timeout(limit, wait).await.is_ok()
    }
}
