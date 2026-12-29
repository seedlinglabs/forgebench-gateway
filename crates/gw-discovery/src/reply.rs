//! Finished responses and refusals.

use gw_types::{Dialect, ErrorKind, GatewayError, PyStyle, Rendered, Value, py_dumps, render};

pub(crate) const PRIVATE: &str = "private, no-store";
pub(crate) const NO_STORE: &str = "no-store";

/// A refusal in the client's own format, with any extra headers.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Refusal {
    /// Never sent to a provider and never charged.
    pub error: GatewayError,
    /// Lowercase names.
    pub headers: Vec<(&'static str, &'static str)>,
}

impl Refusal {
    /// A local refusal. Its body has `detail`, as FastAPI clients expect.
    pub(crate) fn new(status: u16, message: impl Into<String>) -> Self {
        let kind = match status {
            401 => ErrorKind::Auth,
            403 => ErrorKind::Permission,
            404 => ErrorKind::NotFound,
            _ => ErrorKind::Request,
        };
        let mut error = GatewayError::local(kind, status, message);
        if status == 401 {
            error.code = Some("invalid_api_key".into());
        }
        Self { error, headers: Vec::new() }
    }

    pub(crate) fn bad(message: impl Into<String>) -> Self {
        Self::new(400, message)
    }

    pub(crate) fn with(mut self, name: &'static str, value: &'static str) -> Self {
        self.headers.push((name, value));
        self
    }

    /// The same answer for an unknown alias and one outside the caller's grants.
    pub(crate) fn no_model() -> Self {
        let mut refusal = Self::new(404, "Model is not configured");
        refusal.error.code = Some("model_not_found".into());
        refusal.error.param = Some("model");
        refusal
    }

    /// The response.
    pub fn render(&self, dialect: Dialect) -> Rendered {
        let mut out = render(&self.error, dialect);
        out.headers.extend(self.headers.iter().map(|(name, value)| (*name, (*value).to_owned())));
        out
    }
}

impl From<Refusal> for GatewayError {
    fn from(refusal: Refusal) -> Self {
        refusal.error
    }
}

pub(crate) type Answer = Result<Rendered, Refusal>;

pub(crate) fn object<const N: usize>(members: [(&str, Value); N]) -> Value {
    Value::Object(members.into_iter().map(|(name, value)| (name.to_owned(), value)).collect())
}

pub(crate) fn strings<'a>(items: impl IntoIterator<Item = &'a str>) -> Value {
    Value::Array(items.into_iter().map(Value::from).collect())
}

/// A JSON response as Starlette writes it.
pub(crate) fn json(status: u16, body: &Value, cache_control: &'static str) -> Rendered {
    // It fails only for deep nesting and infinite numbers, and no caller builds either.
    let text = py_dumps(body, PyStyle::CompactUnicode).unwrap_or_default();
    Rendered {
        status,
        headers: vec![("cache-control", cache_control.to_owned())],
        body: text.into(),
    }
}
