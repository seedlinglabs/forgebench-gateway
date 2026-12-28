//! How a finished step reaches an event loop: a list of call numbers and one byte on a socket that
//! the loop watches. The runtime's thread never waits for Python's lock.

use std::io::{ErrorKind, Read, Result, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Lock, whatever happened to another holder. All data here is valid after every statement.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The calls of one event loop that have something to say.
#[derive(Debug)]
pub struct Ready {
    calls: Mutex<Vec<u64>>,
    /// A byte is on its way, so another one would change nothing.
    armed: AtomicBool,
    near: UnixStream,
    far: UnixStream,
}

impl Ready {
    /// Opens the socket pair.
    pub fn new() -> Result<Self> {
        let (near, far) = UnixStream::pair()?;
        near.set_nonblocking(true)?;
        far.set_nonblocking(true)?;
        Ok(Self { calls: Mutex::default(), armed: AtomicBool::new(false), near, far })
    }

    /// What the event loop watches for reading.
    pub fn fd(&self) -> RawFd {
        self.near.as_raw_fd()
    }

    /// From any thread.
    pub fn notify(&self, call: u64) {
        lock(&self.calls).push(call);
        if !self.armed.swap(true, Ordering::AcqRel) {
            // It can't be full: at most two bytes are ever unread.
            let _ = (&self.far).write(&[1]);
        }
    }

    /// Everything since the last time. Call it when [`fd`](Self::fd) is readable.
    pub fn take(&self) -> Vec<u64> {
        let mut bytes = [0; 16];
        while let Err(error) = (&self.near).read(&mut bytes) {
            if error.kind() != ErrorKind::Interrupted {
                break;
            }
        }
        // Before the list is taken: a call that is added later writes its own byte.
        self.armed.store(false, Ordering::Release);
        std::mem::take(&mut lock(&self.calls))
    }
}
