//! Finish what was started, even if the caller stops waiting.
use crate::types::{BoxFuture, StoreError};
use std::future::Future;
use tokio::{runtime::Handle, sync::oneshot};

type Undo<T> = Box<dyn FnOnce(T) -> BoxFuture<'static, ()> + Send>;

/// A result on its way to the caller. If it is dropped before arrival, `undo` runs.
struct Parcel<T: Send + 'static> {
    content: Option<(T, Undo<T>)>,
    runtime: Handle,
}

impl<T: Send + 'static> Drop for Parcel<T> {
    fn drop(&mut self) {
        if let Some((value, undo)) = self.content.take() {
            self.runtime.spawn(undo(value));
        }
    }
}

/// Run `work` to its end in a task of its own. `undo` gets a result nobody received, and must
/// act only on a confirmed grant: the caller cannot have used it.
pub async fn run<T: Send + 'static>(
    work: impl Future<Output = Result<T, StoreError>> + Send + 'static,
    undo: impl FnOnce(T) -> BoxFuture<'static, ()> + Send + 'static,
) -> Result<T, StoreError> {
    let runtime = Handle::try_current().map_err(|_| StoreError::Unavailable)?;
    let (sender, receiver) = oneshot::channel();
    let inner = runtime.clone();
    runtime.spawn(async move {
        let result = work.await.map(|value| Parcel {
            content: Some((value, Box::new(undo) as Undo<T>)),
            runtime: inner,
        });
        // A failed send drops the parcel here. A late one is dropped with the receiver.
        let _ = sender.send(result);
    });
    // The sender is lost only if the runtime stops. The command may have run.
    let mut parcel = receiver.await.map_err(|_| StoreError::Unavailable)??;
    parcel.content.take().map(|(value, _)| value).ok_or(StoreError::Unavailable)
}

/// For results that need no undoing.
pub fn keep<T>(_: T) -> BoxFuture<'static, ()> {
    Box::pin(async {})
}
