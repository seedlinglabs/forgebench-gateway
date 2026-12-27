//! The JSON object that a `ledger` command reads from stdin, and the JSON it answers.

use bytes::Bytes;
use gw_types::{JsonText, PyStyle, Units, Value, py_dumps};
use std::io::Read;
use std::path::PathBuf;

/// The command refuses. Python prints one text for every cause, so the cause is not kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Refused;
pub(crate) type Answer<T> = Result<T, Refused>;

macro_rules! refuse_on {
    ($($error:ty),* $(,)?) => {$(
        impl From<$error> for Refused {
            fn from(_: $error) -> Self {
                Self
            }
        }
    )*};
}
refuse_on!(
    std::io::Error,
    rusqlite::Error,
    gw_store_sqlite::LedgerError,
    gw_store_valkey_money::MoneyError,
    gw_store_valkey_money::Lost,
    gw_store_valkey_money::ClientError,
    gw_store_valkey_money::EndpointError,
    gw_types::JsonError,
    gw_types::StoreError,
);

/// No request is close to this size.
const LONGEST: u64 = 16 << 20;

/// The members not yet used.
pub(crate) struct Fields(Vec<(String, Value)>);

impl Fields {
    pub fn read(stdin: &mut dyn Read) -> Answer<Self> {
        let mut text = Vec::new();
        stdin.take(LONGEST + 1).read_to_end(&mut text)?;
        if text.len() as u64 > LONGEST {
            return Err(Refused);
        }
        match JsonText::client(Bytes::from(text))?.value() {
            Value::Object(members) => Ok(Self(members)),
            _ => Err(Refused),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn take(&mut self, name: &str) -> Option<Value> {
        let at = self.0.iter().position(|(key, _)| key == name)?;
        Some(self.0.swap_remove(at).1)
    }

    pub fn need(&mut self, name: &str) -> Answer<Value> {
        self.take(name).ok_or(Refused)
    }

    pub fn text(&mut self, name: &str) -> Answer<String> {
        match self.need(name)? {
            Value::String(text) => Ok(text),
            _ => Err(Refused),
        }
    }

    pub fn amount(&mut self, name: &str) -> Answer<Units> {
        amount(&self.need(name)?)
    }

    /// An absolute path in the form of Python's `Path`.
    pub fn path(&mut self) -> Answer<PathBuf> {
        let text = self.text("path")?;
        if !text.starts_with('/') || text.contains('\0') {
            return Err(Refused);
        }
        Ok(crate::paths::tidy(text.as_ref()))
    }

    /// The attempt and its estimate. Nothing else may be left.
    pub fn hold(mut self) -> Answer<(String, Units)> {
        let hold = (self.text("attempt")?, self.amount("estimate")?);
        self.end()?;
        Ok(hold)
    }

    pub fn end(self) -> Answer<()> {
        if self.is_empty() { Ok(()) } else { Err(Refused) }
    }

    /// The operator's statement about a charge: the amount, once the evidence fits it.
    pub fn settlement(&mut self) -> Answer<Units> {
        let actual = self.amount("actual")?;
        let expected = if actual == Units(0) { "confirmed_non_spend" } else { "exact_spend" };
        let reference = self.text("reference")?;
        if self.text("evidence")? != expected || is_blank(&reference) {
            return Err(Refused);
        }
        Ok(actual)
    }
}

/// A whole number from 0, written without a point or exponent.
pub(crate) fn amount(value: &Value) -> Answer<Units> {
    let number = value.as_number().filter(|number| number.is_int()).ok_or(Refused)?;
    match number.as_str() {
        "-0" => Ok(Units(0)),
        text => text.parse().map(Units).map_err(|_| Refused),
    }
}

/// Python's `not text.strip()`.
pub(crate) fn is_blank(text: &str) -> bool {
    text.chars().all(|c| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// 32 lowercase hexadecimal digits, or as many as `length` says.
pub(crate) fn is_hex(text: &str, length: usize) -> bool {
    text.len() == length && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn object<const N: usize>(members: [(&str, Value); N]) -> Value {
    Value::Object(members.into_iter().map(|(name, value)| (name.to_owned(), value)).collect())
}

pub(crate) fn count(value: usize) -> Value {
    Value::from(value as u64)
}

pub(crate) fn units(value: Units) -> Value {
    gw_types::Number::new(&value.0.to_string()).map_or(Value::Null, Value::from)
}

/// Python's `json.dumps`.
pub(crate) fn dumps(value: &Value) -> Answer<String> {
    Ok(py_dumps(value, PyStyle::Default)?)
}
