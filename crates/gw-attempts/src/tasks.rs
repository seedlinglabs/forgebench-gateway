//! Work that must finish even if nobody waits for it any more.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::{Semaphore, SemaphorePermit, oneshot, watch};

/// Receives one line per event that an operator may have to act on. The lines hold attempt IDs
/// and amounts, never prompts, names of clients or credentials.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stop {
    No,
    /// Stop waiting for providers. Settlements try again at once.
    Soon,
    /// Settlements give up too.
    Now,
}

struct Inner {
    running: AtomicUsize,
    /// Of these, settlements that may outlive their request.
    settling: AtomicUsize,
    changed: watch::Sender<()>,
    stop: watch::Sender<Stop>,
    runtime: Option<Handle>,
    /// Releases that wait, and the turns they take, so that a store that recovers isn't flooded.
    releasing: AtomicUsize,
    turns: Semaphore,
}

/// How many releases may ask the store at once.
const TURNS: usize = 64;

/// A place among the waiting releases, until it is dropped.
pub(crate) struct Place(Tasks);
impl Drop for Place {
    fn drop(&mut self) {
        self.0.0.releasing.fetch_sub(1, SeqCst);
    }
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

/// Counts as settling until it is dropped.
pub(crate) struct Settling(Tasks);
impl Drop for Settling {
    fn drop(&mut self) {
        self.0.0.settling.fetch_sub(1, SeqCst);
        self.0.0.changed.send_replace(());
    }
}

impl Tasks {
    pub fn new() -> Self {
        Self(Arc::new(Inner {
            running: AtomicUsize::new(0),
            settling: AtomicUsize::new(0),
            changed: watch::channel(()).0,
            stop: watch::channel(Stop::No).0,
            runtime: Handle::try_current().ok(),
            releasing: AtomicUsize::new(0),
            turns: Semaphore::new(TURNS),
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
        // Each async block below would keep room for `work` twice, so together eight times.
        let work = Box::pin(work);
        self.spawn(async move {
            // A failed send returns the value here, and dropping it undoes what it holds.
            drop(send.send(work.await));
        });
        receive.await.ok()
    }

    /// The same, but wait no longer than `limit`. The work goes on after that.
    pub async fn run_for(&self, limit: Duration, work: impl Future<Output = ()> + Send + 'static) {
        let _ = tokio::time::timeout(limit, self.run(work)).await;
    }

    /// Count one of the running tasks as a settlement for as long as the value lives.
    pub fn settle_apart(&self) -> Settling {
        self.0.settling.fetch_add(1, SeqCst);
        self.0.changed.send_replace(());
        Settling(self.clone())
    }

    /// The same as [`spawn`](Self::spawn), for a settlement that may outlive its request.
    pub fn spawn_settlement(&self, work: impl Future<Output = ()> + Send + 'static) {
        let settling = self.settle_apart();
        let work = Box::pin(work);
        self.spawn(async move {
            let _settling = settling;
            work.await;
        });
    }

    /// `None` if `most` releases wait already.
    pub fn release_place(&self, most: usize) -> Option<Place> {
        let more = |n| (n < most).then_some(n + 1);
        self.0.releasing.fetch_update(SeqCst, SeqCst, more).ok()?;
        Some(Place(self.clone()))
    }

    /// One turn to ask the store.
    pub async fn release_turn(&self) -> Option<SemaphorePermit<'_>> {
        self.0.turns.acquire().await.ok()
    }

    async fn reached(&self, stage: Stop) {
        let mut stop = self.0.stop.subscribe();
        if stop.wait_for(|stop| *stop >= stage).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// Resolves once waiting for providers has to stop.
    pub async fn stopped(&self) {
        self.reached(Stop::Soon).await;
    }

    /// Resolves once even settlements have to stop.
    pub async fn ended(&self) {
        self.reached(Stop::Now).await;
    }

    /// Whether waiting for providers has to stop.
    pub fn stopping(&self) -> bool {
        *self.0.stop.borrow() >= Stop::Soon
    }

    pub fn stop(&self) {
        self.0
            .stop
            .send_if_modified(|stop| std::mem::replace(stop, Stop::Soon.max(*stop)) < Stop::Soon);
    }

    pub fn end(&self) {
        self.0.stop.send_replace(Stop::Now);
    }

    pub fn running(&self) -> usize {
        self.0.running.load(SeqCst)
    }

    /// Settlements that still run.
    pub fn settling(&self) -> usize {
        self.0.settling.load(SeqCst)
    }

    /// Wait until no more than settlements are left. False if `limit` passed first.
    pub async fn quiet(&self, limit: Duration) -> bool {
        self.wait(limit, || self.running() <= self.settling()).await
    }

    /// Wait until nothing is left. False if `limit` passed first.
    pub async fn idle(&self, limit: Duration) -> bool {
        self.wait(limit, || self.running() == 0).await
    }

    async fn wait(&self, limit: Duration, done: impl Fn() -> bool) -> bool {
        let mut changed = self.0.changed.subscribe();
        let wait = async {
            while !done() {
                if changed.changed().await.is_err() {
                    return;
                }
            }
        };
        tokio::time::timeout(limit, wait).await.is_ok()
    }
}
