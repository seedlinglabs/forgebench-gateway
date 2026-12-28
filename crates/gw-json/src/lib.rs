//! JSON for the gateway: strict checks, spans to splice, ordered values and `json.dumps` output.
//!
//! [`JsonText::client`] accepts what the Python gateway's `strict_json` accepts, less nesting
//! beyond [`MAX_JSON_DEPTH`]. [`JsonText::provider`] also takes repeated keys and floats that overflow.
//! Nothing here panics on input.
mod dumps;
mod masks;
mod number;
mod scan;
mod splice;
mod text;
mod value;

pub use dumps::{PyStyle, py_dumps};
pub use number::Number;
pub use splice::{Body, Splice};
pub use text::JsonText;
pub use value::Value;

/// The outermost container is level one.
pub const MAX_JSON_DEPTH: usize = 512;
/// Offsets are stored in 32 bits with one bit to spare.
pub const MAX_TEXT: usize = i32::MAX as usize;

/// Where a text was refused and why. Never holds any of the text.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct JsonError {
    pub at: usize,
    /// One of the constants in [`what`].
    pub what: &'static str,
}

impl JsonError {
    /// The text had more values than [`JsonText::client_within`] allowed. It may be valid.
    pub fn too_many(&self) -> bool {
        self.what == what::TOO_MANY
    }
}

impl std::fmt::Display for JsonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} at byte {}", self.what, self.at)
    }
}

impl std::error::Error for JsonError {}

/// Every reason a [`JsonError`] can give.
pub mod what {
    pub const COLON: &str = "expected a colon";
    pub const COMMA_IN_ARRAY: &str = "expected a comma or a closing bracket";
    pub const COMMA_IN_OBJECT: &str = "expected a comma or a closing brace";
    pub const CONTROL: &str = "control character in a string";
    pub const DEPTH: &str = "nested too deeply";
    pub const ESCAPE: &str = "invalid escape";
    pub const INFINITE: &str = "number out of range";
    pub const KEY: &str = "expected a string";
    pub const LONG_INTEGER: &str = "integer has too many digits";
    pub const NUMBER: &str = "invalid number";
    pub const REPEATED: &str = "duplicate key";
    /// Valid for Python's `json.loads`, but not text that UTF-8 can carry.
    pub const SURROGATE: &str = "unpaired surrogate";
    pub const TOO_LARGE: &str = "text is too large";
    pub const TOO_MANY: &str = "too many values";
    pub const TRAILING: &str = "trailing data";
    pub const UNTERMINATED: &str = "unterminated string";
    pub const UTF8: &str = "invalid UTF-8";
    pub const VALUE: &str = "expected a value";
}
