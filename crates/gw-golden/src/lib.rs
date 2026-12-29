//! Golden cases recorded from the Python gateway.
//!
//! Load cases, let a [`Subject`] handle each request, and get a [`Report`] of every place
//! where it disagrees with the recording and no exception allows it.
//!
//! ```no_run
//! use gw_golden::{Case, Observed, Options, Reply, Exceptions, load_all, replay};
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let root = std::path::Path::new("../gw-golden");
//! let cases = load_all(&root.join("corpus"), "cohere/chat/*")?;
//! let exceptions = Exceptions::load(&root.join("exceptions.toml"))?;
//! let mut subject = |case: &Case, replies: &[Reply]| -> Result<Observed, String> {
//!     // Translate case.request, feed replies chunk by chunk, and return what happened.
//!     Ok(Observed::default())
//! };
//! let report = replay(&cases, &mut subject, &exceptions, &Options::default());
//! assert!(report.passed(), "{}", report.text(3));
//! # Ok(())
//! # }
//! ```
#![forbid(unsafe_code)]

mod advice;
pub mod case;
pub mod compare;
pub mod exceptions;
pub mod json;
pub mod python;
pub mod replay;
pub mod scan;
pub mod source;
pub mod split;
pub mod sse;

pub use case::{
    Attempt, Call, Case, Outcome, Proof, Reply, Response, Sent, TokenCall, load, load_all,
};
pub use compare::{Comparison, Difference};
pub use exceptions::Exceptions;
pub use replay::{Observed, Options, Report, Subject, compare, replay};
pub use split::Split;

/// Run `work` on every item with a few threads, and keep the order. Reading many small files is
/// mostly waiting.
fn spread<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let size = items.len().div_ceil(8).max(1);
    std::thread::scope(|scope| {
        let threads: Vec<_> = items
            .chunks(size)
            .map(|part| scope.spawn(|| part.iter().map(&work).collect::<Vec<R>>()))
            .collect();
        threads
            .into_iter()
            .flat_map(|thread| {
                thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    })
}

/// Match `text` against a pattern where `*` stands for any text, slashes included.
pub fn glob(pattern: &str, text: &str) -> bool {
    let mut pieces = pattern.split('*');
    let first = pieces.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let mut pieces: Vec<&str> = pieces.collect();
    let Some(last) = pieces.pop() else {
        return rest.is_empty();
    };
    for piece in pieces {
        let Some(at) = rest.find(piece) else {
            return false;
        };
        rest = &rest[at + piece.len()..];
    }
    rest.ends_with(last)
}
