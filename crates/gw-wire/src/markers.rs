//! Names that decide whether an event has to be read at all.

use memchr::memmem::Finder;
use std::sync::LazyLock;

pub(crate) struct Markers {
    pub usage: Finder<'static>,
    pub error: Finder<'static>,
    /// An escaped ASCII letter could hide any of the names.
    pub escape: Finder<'static>,
    pub done: Finder<'static>,
    pub message: Finder<'static>,
    pub server_tool: Finder<'static>,
    pub terminal: [Finder<'static>; 3],
    pub tool_calls: Finder<'static>,
    pub function_call: Finder<'static>,
}

pub(crate) static MARKERS: LazyLock<Markers> = LazyLock::new(|| Markers {
    usage: Finder::new("\"usage\""),
    error: Finder::new("\"error\""),
    escape: Finder::new("\\u00"),
    done: Finder::new("[DONE]"),
    message: Finder::new("\"message_"),
    server_tool: Finder::new("\"server_tool_use\""),
    terminal: [
        Finder::new("\"response.completed\""),
        Finder::new("\"response.failed\""),
        Finder::new("\"response.incomplete\""),
    ],
    tool_calls: Finder::new("tool_calls"),
    function_call: Finder::new("function_call"),
});

pub(crate) fn found(name: &Finder<'_>, text: &[u8]) -> bool {
    name.find(text).is_some()
}

impl Markers {
    /// True if a `usage` member may hold something. OpenAI sends `"usage":null` with every
    /// delta, which reports nothing.
    pub fn reports_usage(&self, text: &[u8]) -> bool {
        self.usage.find_iter(text).any(|at| {
            let after = text.get(at + 7..).unwrap_or_default();
            !(after.starts_with(b":null") || after.starts_with(b": null"))
        })
    }
}
