//! One thread per database. SQLite blocks, and an async task can be dropped at any await.
//!
//! A job runs to its end even if its caller is gone. What a gone caller would have owned
//! is undone on the same thread.

use gw_types::{BoxFuture, StoreError};
use std::sync::mpsc;
use tokio::sync::oneshot;

type Job<S> = Box<dyn FnOnce(&mut S) + Send>;

pub(crate) struct Worker<S>(mpsc::Sender<Job<S>>);

impl<S: Send + 'static> Worker<S> {
    pub(crate) fn spawn(name: &str, mut state: S) -> std::io::Result<Self> {
        let (jobs, queue) = mpsc::channel::<Job<S>>();
        std::thread::Builder::new().name(name.to_owned()).spawn(move || {
            for job in queue {
                job(&mut state);
            }
        })?;
        Ok(Self(jobs))
    }

    /// Queue `work` now. It runs whether or not the caller waits for the answer.
    pub(crate) fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut S) -> Result<T, StoreError> + Send + 'static,
    ) -> BoxFuture<'static, Result<T, StoreError>> {
        let (answer, wait) = oneshot::channel();
        // A failed send drops `answer`, so the wait below fails too.
        let _ = self.0.send(Box::new(move |state| {
            let _ = answer.send(work(state));
        }));
        Box::pin(async move { wait.await.unwrap_or(Err(StoreError::Unavailable)) })
    }

    /// Run `work` only if the caller still waits. If the caller leaves before it has the
    /// answer, `undo` runs with what `work` returned.
    pub(crate) async fn acquire<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut S) -> Result<T, StoreError> + Send + 'static,
        undo: impl FnOnce(&mut S, T) + Send + 'static,
    ) -> Result<T, StoreError> {
        let (answer, wait) = oneshot::channel();
        let jobs = self.0.clone();
        let _ = self.0.send(Box::new(move |state| {
            if answer.is_closed() {
                return;
            }
            let parcel = work(state).map(|value| Parcel { contents: Some((value, undo)), jobs });
            hand_over(answer, parcel, state);
        }));
        let parcel = wait.await.unwrap_or(Err(StoreError::Unavailable))?;
        parcel.open().map(|(value, _)| value).ok_or(StoreError::Unavailable)
    }
}

impl<S: Send + 'static> Worker<S> {
    /// Finish something the caller already owns. `undo` runs if `work` fails, or if the
    /// caller leaves before it has the answer.
    pub(crate) async fn confirm(
        &self,
        work: impl FnOnce(&mut S) -> Result<(), StoreError> + Send + 'static,
        undo: impl FnOnce(&mut S) + Send + 'static,
    ) -> Result<(), StoreError> {
        let (answer, wait) = oneshot::channel();
        let jobs = self.0.clone();
        let _ = self.0.send(Box::new(move |state| {
            if answer.is_closed() {
                return undo(state);
            }
            let parcel = match work(state) {
                Ok(()) => {
                    let undo = move |state: &mut S, ()| undo(state);
                    Ok(Parcel { contents: Some(((), undo)), jobs })
                }
                Err(error) => {
                    undo(state);
                    Err(error)
                }
            };
            hand_over(answer, parcel, state);
        }));
        let parcel = wait.await.unwrap_or(Err(StoreError::Unavailable))?;
        parcel.open().map(|(value, _)| value).ok_or(StoreError::Unavailable)
    }
}

/// If the caller has left already, undo at once: its next job may be waiting behind this one.
fn hand_over<S, T: Send + 'static, U: FnOnce(&mut S, T) + Send + 'static>(
    answer: oneshot::Sender<Result<Parcel<S, T, U>, StoreError>>,
    parcel: Result<Parcel<S, T, U>, StoreError>,
    state: &mut S,
) {
    if let Err(Ok(parcel)) = answer.send(parcel)
        && let Some((value, undo)) = parcel.open()
    {
        undo(state, value);
    }
}

/// A result nobody has taken yet. Dropped unread, it queues its own undo.
struct Parcel<S: 'static, T: Send + 'static, U: FnOnce(&mut S, T) + Send + 'static> {
    contents: Option<(T, U)>,
    jobs: mpsc::Sender<Job<S>>,
}

impl<S, T: Send + 'static, U: FnOnce(&mut S, T) + Send + 'static> Parcel<S, T, U> {
    fn open(mut self) -> Option<(T, U)> {
        self.contents.take()
    }
}

impl<S, T: Send + 'static, U: FnOnce(&mut S, T) + Send + 'static> Drop for Parcel<S, T, U> {
    fn drop(&mut self) {
        if let Some((value, undo)) = self.contents.take() {
            let _ = self.jobs.send(Box::new(move |state| undo(state, value)));
        }
    }
}
