use crate::number::Number;
use crate::scan::{Res, Scanner, fail, unescape};
use crate::{MAX_JSON_DEPTH, what};
use std::collections::HashMap;

/// A JSON tree. It keeps member order and the source text of numbers.
///
/// Equality compares numbers by their text: `1.0` and `1.00` differ.
#[derive(Clone, PartialEq, Debug)]
pub enum Value {
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    Array(Vec<Value>),
    Object(Vec<(String, Value)>),
}

impl Value {
    /// One member of an object.
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.as_object()?.iter().find(|(key, _)| key == name).map(|(_, value)| value)
    }

    /// Set one member. An existing one keeps its place. False if this isn't an object.
    pub fn set(&mut self, name: &str, value: Value) -> bool {
        let Self::Object(members) = self else { return false };
        match members.iter_mut().find(|(key, _)| key == name) {
            Some(member) => member.1 = value,
            None => members.push((name.to_owned(), value)),
        }
        true
    }

    /// Remove one member.
    pub fn remove(&mut self, name: &str) -> Option<Value> {
        let Self::Object(members) = self else { return None };
        let at = members.iter().position(|(key, _)| key == name)?;
        Some(members.remove(at).1)
    }

    /// True for `null`.
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// The boolean, if it is one.
    pub fn as_bool(&self) -> Option<bool> {
        if let Self::Bool(value) = self { Some(*value) } else { None }
    }

    /// The number, if it is one.
    pub fn as_number(&self) -> Option<&Number> {
        if let Self::Number(value) = self { Some(value) } else { None }
    }

    /// An integer from 0 to `u64::MAX`. `1.0` is not one.
    pub fn as_u64(&self) -> Option<u64> {
        self.as_number()?.as_u64()
    }

    /// The text, if it is a string.
    pub fn as_str(&self) -> Option<&str> {
        if let Self::String(value) = self { Some(value) } else { None }
    }

    /// The elements, if it is an array.
    pub fn as_array(&self) -> Option<&[Value]> {
        if let Self::Array(value) = self { Some(value) } else { None }
    }

    /// The members in order, if it is an object.
    pub fn as_object(&self) -> Option<&[(String, Value)]> {
        if let Self::Object(value) = self { Some(value) } else { None }
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}
impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}
impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}
impl From<u64> for Value {
    fn from(value: u64) -> Self {
        Self::Number(value.into())
    }
}
impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Self::Number(value.into())
    }
}
impl From<Number> for Value {
    fn from(value: Number) -> Self {
        Self::Number(value)
    }
}
impl From<Vec<Value>> for Value {
    fn from(value: Vec<Value>) -> Self {
        Self::Array(value)
    }
}

/// Builds the value at `i` and returns the offset after it. With `repeated`, an object that
/// repeats a key keeps the first place and the last value, as a Python dict does.
pub fn build(
    s: &mut Scanner,
    text: &str,
    i: usize,
    depth: usize,
    repeated: bool,
) -> Res<(Value, usize)> {
    let part = |from: usize, to: usize| text.get(from..to).unwrap_or_default();
    let c = s.at(i);
    if c == b'"' {
        let t = s.string(i + 1)?;
        return Ok((
            Value::String(unescape(part(i + 1, t.end), t.escaped).into_owned()),
            t.end + 1,
        ));
    }
    if c != b'{' && c != b'[' {
        let end = s.scalar(i, false)?;
        let value = match c {
            b't' => Value::Bool(true),
            b'f' => Value::Bool(false),
            b'n' => Value::Null,
            _ => Value::Number(Number::checked(part(i, end))),
        };
        return Ok((value, end));
    }
    if depth >= MAX_JSON_DEPTH {
        return fail(i, what::DEPTH);
    }
    let mut i = s.space(i + 1);
    if c == b'[' {
        let mut items = Vec::new();
        while s.at(i) != b']' {
            let (value, end) = build(s, text, i, depth + 1, repeated)?;
            items.push(value);
            i = next(s, end, b']')?;
        }
        return Ok((Value::Array(items), i + 1));
    }
    let mut members = Vec::new();
    while s.at(i) != b'}' {
        let (from, key, at) = member(s, i)?;
        let (value, end) = build(s, text, at, depth + 1, repeated)?;
        members.push((unescape(part(from, key.end), key.escaped).into_owned(), value));
        i = next(s, end, b'}')?;
    }
    if repeated {
        members = last_wins(members);
    }
    Ok((Value::Object(members), i + 1))
}

/// Reads a key at `i`. Returns the start of its text, its end and the offset of its value.
pub fn member(s: &mut Scanner, i: usize) -> Res<(usize, crate::scan::Str, usize)> {
    if s.at(i) != b'"' {
        return fail(i, what::KEY);
    }
    let key = s.string(i + 1)?;
    let colon = s.space(key.end + 1);
    if s.at(colon) != b':' {
        return fail(colon, what::COLON);
    }
    Ok((i + 1, key, s.space(colon + 1)))
}

/// The start of the next item, or of `close`, after a value that ended at `i`.
pub fn next(s: &Scanner, i: usize, close: u8) -> Res<usize> {
    let i = s.space(i);
    match s.at(i) {
        b',' => Ok(s.space(i + 1)),
        c if c == close => Ok(i),
        _ if close == b']' => fail(i, what::COMMA_IN_ARRAY),
        _ => fail(i, what::COMMA_IN_OBJECT),
    }
}

fn last_wins(members: Vec<(String, Value)>) -> Vec<(String, Value)> {
    let mut places: HashMap<String, usize> = HashMap::with_capacity(members.len());
    let mut out: Vec<(String, Value)> = Vec::with_capacity(members.len());
    for (key, value) in members {
        match places.get(&key).and_then(|&at| out.get_mut(at)) {
            Some(slot) => slot.1 = value,
            None => {
                places.insert(key.clone(), out.len());
                out.push((key, value));
            }
        }
    }
    out
}
