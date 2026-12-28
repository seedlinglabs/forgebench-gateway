//! The two messages. A snapshot is read piece by piece, so its text is never in memory as a whole.
//!
//! No error repeats anything that was sent: a publisher could have put a key where a digest belongs.

use crate::table::{Builder, Built};
use serde::de::{DeserializeSeed, Error as _, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::fmt;
use std::io::Read;

/// Bytes in one name, and names in one list.
const MOST_BYTES: usize = 1024;
const MOST_NAMES: usize = 10_000;
/// So that every publisher and every database can count.
const MOST_REVISION: u64 = i64::MAX as u64;

/// SHA-256 as 64 hex digits.
pub(crate) struct Digest(pub [u8; 32]);

struct DigestText;
impl Visitor<'_> for DigestText {
    type Value = Digest;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("64 hex digits")
    }
    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Digest, E> {
        let bad = || E::custom("digest");
        let digit = |byte: u8| char::from(byte).to_digit(16).and_then(|n| u8::try_from(n).ok());
        let mut out = [0; 32];
        if text.len() != 64 {
            return Err(bad());
        }
        for (byte, pair) in out.iter_mut().zip(text.as_bytes().chunks_exact(2)) {
            let [high, low] = *pair else { return Err(bad()) };
            *byte = digit(high).ok_or_else(bad)? << 4 | digit(low).ok_or_else(bad)?;
        }
        Ok(Digest(out))
    }
}
impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        from.deserialize_str(DigestText)
    }
}

/// A string of at most [`MOST_BYTES`].
pub(crate) struct Name(pub String);
impl std::ops::Deref for Name {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}
impl<'de> Deserialize<'de> for Name {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let text = String::deserialize(from)?;
        if text.len() > MOST_BYTES { Err(D::Error::custom("long")) } else { Ok(Self(text)) }
    }
}

/// At most [`MOST_NAMES`] names.
pub(crate) struct Names(pub Vec<String>);
struct NameList;
impl<'de> Visitor<'de> for NameList {
    type Value = Names;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a list of names")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<Names, A::Error> {
        let mut names = Vec::new();
        while let Some(Name(name)) = list.next_element()? {
            if names.len() >= MOST_NAMES {
                return Err(A::Error::custom("long"));
            }
            names.push(name);
        }
        Ok(Names(names))
    }
}
impl<'de> Deserialize<'de> for Names {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        from.deserialize_seq(NameList)
    }
}

/// One grant as it is sent. A field that this gateway doesn't know could be a limit that it would
/// not enforce, so it is refused.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawGrant {
    pub digest: Digest,
    pub client_id: Name,
    pub models: Names,
    pub operations: Names,
    #[serde(default)]
    pub expires_at: Option<i64>,
}

/// A complete set of grants.
pub struct Snapshot {
    /// Higher than every earlier one.
    pub revision: u64,
    /// When the publisher read the grants. Unix seconds.
    pub issued_at: u64,
    /// The grants, ready for use.
    pub grants: Built,
}

/// What differs from one exact revision. All lists may be empty: that renews the lease.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub(crate) base: u64,
    pub(crate) revision: u64,
    pub(crate) issued_at: u64,
    #[serde(default)]
    pub(crate) add: Vec<RawGrant>,
    #[serde(default)]
    pub(crate) change: Vec<RawGrant>,
    #[serde(default)]
    pub(crate) revoke: Vec<Digest>,
}

fn check(revision: u64) -> Result<(), String> {
    if revision > MOST_REVISION { Err("revision must be below 2^63".to_owned()) } else { Ok(()) }
}

/// Read a change. The error is for the publisher.
pub fn read_change(body: &[u8]) -> Result<Change, String> {
    let change: Change = serde_json::from_slice(body).map_err(|error| {
        format!("Invalid change at line {} column {}", error.line(), error.column())
    })?;
    check(change.revision)?;
    Ok(change)
}

/// Read a snapshot of at most `most` grants to the end of `body`. The error is for the publisher.
pub fn read_snapshot(body: impl Read, most: usize) -> Result<Snapshot, String> {
    let mut reading = Reading { builder: Builder::new(most), fault: None };
    let mut json = serde_json::Deserializer::from_reader(body);
    let head = json.deserialize_map(Whole(&mut reading)).and_then(|head| {
        json.end()?;
        Ok(head)
    });
    let Reading { builder, fault } = reading;
    let near = builder.count;
    let (revision, issued_at) = head.map_err(|error| match fault {
        Some(text) => format!("Invalid grant after {near} good ones: {text}"),
        None if error.is_io() => "The snapshot is incomplete".to_owned(),
        None => format!("Invalid snapshot after {near} good grants"),
    })?;
    check(revision)?;
    let grants = builder.finish().map_err(|text| format!("Invalid snapshot: {text}"))?;
    Ok(Snapshot { revision, issued_at, grants })
}

struct Reading {
    builder: Builder,
    fault: Option<&'static str>,
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum Field {
    Revision,
    IssuedAt,
    Grants,
}

struct Whole<'a>(&'a mut Reading);
impl<'de> Visitor<'de> for Whole<'_> {
    type Value = (u64, u64);
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a snapshot")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(u64, u64), A::Error> {
        let (mut revision, mut issued_at, mut grants) = (None, None, None);
        while let Some(field) = map.next_key()? {
            let twice = match field {
                Field::Revision => revision.replace(map.next_value()?).is_some(),
                Field::IssuedAt => issued_at.replace(map.next_value()?).is_some(),
                Field::Grants if grants.is_some() => true,
                Field::Grants => {
                    grants = Some(());
                    map.next_value_seed(List(self.0))?;
                    false
                }
            };
            if twice {
                return Err(A::Error::custom("twice"));
            }
        }
        match (revision, issued_at, grants) {
            (Some(revision), Some(issued_at), Some(())) => Ok((revision, issued_at)),
            _ => Err(A::Error::custom("missing")),
        }
    }
}

struct List<'a>(&'a mut Reading);
impl<'de> DeserializeSeed<'de> for List<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, from: D) -> Result<(), D::Error> {
        from.deserialize_seq(self)
    }
}
impl<'de> Visitor<'de> for List<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a list of grants")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<(), A::Error> {
        while let Some(raw) = list.next_element()? {
            if let Err(text) = self.0.builder.push(raw) {
                self.0.fault = Some(text);
                return Err(A::Error::custom(text));
            }
        }
        Ok(())
    }
}
