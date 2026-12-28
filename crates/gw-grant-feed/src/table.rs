//! The grants of every key, in parts small enough to copy.
//!
//! A change copies only the parts that it touches, outside the lock. Under the lock it exchanges
//! pointers, so readers never wait for a copy, a rehash or a deallocation.

use crate::grants::Refusal;
use crate::wire::{Change, RawGrant};
use gw_types::Caller;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// 2^12. A part has about 250 of a million keys.
const PARTS: usize = 4096;
/// Different lists that are kept for reuse.
const SHARED: usize = 10_000;
/// Names in all different lists of one message. About 70 bytes each.
const MOST_NAMES: usize = 4_000_000;

/// An immutable set of aliases or paths. Keys with the same list share one.
pub type Set = Arc<HashSet<String>>;

#[derive(Clone)]
pub(crate) struct Entry {
    digest: [u8; 32],
    client: Arc<str>,
    models: Set,
    operations: Set,
    expires_at: Option<i64>,
}

pub(crate) type Part = Box<[Entry]>;

pub(crate) struct Table(Box<[Part]>);

fn part_of(digest: &[u8; 32]) -> usize {
    usize::from(u16::from_be_bytes([digest[0], digest[1]]) >> 4)
}

impl Table {
    pub fn empty() -> Self {
        Self((0..PARTS).map(|_| Part::default()).collect())
    }

    fn part(&self, at: usize) -> &[Entry] {
        self.0.get(at).map_or(&[], |part| &**part)
    }

    fn entry(&self, digest: &[u8; 32]) -> Option<&Entry> {
        let part = self.part(part_of(digest));
        part.binary_search_by(|entry| entry.digest.cmp(digest)).ok().and_then(|at| part.get(at))
    }

    pub fn caller(&self, digest: &[u8; 32]) -> Option<Caller> {
        self.entry(digest).map(|entry| Caller {
            client: Some(entry.client.clone()),
            // Teams come from the policy, not from the key.
            team: None,
            models: entry.models.clone(),
            operations: Some(entry.operations.clone()),
            expires_at: entry.expires_at,
            digest: entry.digest,
        })
    }

    /// Put `parts` in. Only pointers move. The old parts are left in `parts`.
    pub fn exchange(&mut self, parts: &mut [(usize, Part)]) {
        for (at, part) in parts {
            if let Some(place) = self.0.get_mut(*at) {
                std::mem::swap(place, part);
            }
        }
    }
}

/// Finds the set for a list that was seen before.
#[derive(Default)]
pub(crate) struct Sets {
    known: HashMap<Vec<String>, Set>,
    names: usize,
}

impl Sets {
    fn get(&mut self, names: Vec<String>) -> Result<Set, &'static str> {
        if let Some(set) = self.known.get(&names) {
            return Ok(set.clone());
        }
        self.names = self.names.saturating_add(names.len());
        if self.names > MOST_NAMES {
            return Err("too many different lists of models and operations");
        }
        let mut set: HashSet<String> = names.iter().cloned().collect();
        set.shrink_to_fit();
        let set = Arc::new(set);
        if self.known.len() >= SHARED {
            self.known.clear();
        }
        self.known.insert(names, set.clone());
        Ok(set)
    }
}

/// `str.isspace`, which `str.strip` uses.
fn blank(text: &str) -> bool {
    text.chars().all(|c| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c))
}

fn entry(raw: RawGrant, sets: &mut Sets) -> Result<Entry, &'static str> {
    let RawGrant { digest, client_id, models, operations, expires_at } = raw;
    if blank(&client_id) {
        return Err("client_id is blank");
    }
    if models.0.iter().any(String::is_empty) {
        return Err("a model alias is empty");
    }
    if !operations.0.iter().all(|path| path.len() > 1 && path.starts_with('/')) {
        return Err("operations must be gateway paths");
    }
    Ok(Entry {
        digest: digest.0,
        client: client_id.0.into(),
        models: sets.get(models.0)?,
        operations: sets.get(operations.0)?,
        expires_at,
    })
}

/// A complete table that is not in use yet.
pub struct Built {
    pub(crate) table: Table,
    pub(crate) count: usize,
    pub(crate) sets: Sets,
}

pub(crate) struct Builder {
    parts: Vec<Vec<Entry>>,
    sets: Sets,
    pub count: usize,
    most: usize,
}

impl Builder {
    pub fn new(most: usize) -> Self {
        let parts = std::iter::repeat_with(Vec::new).take(PARTS).collect();
        Self { parts, sets: Sets::default(), count: 0, most }
    }

    pub fn push(&mut self, raw: RawGrant) -> Result<(), &'static str> {
        if self.count >= self.most {
            return Err("too many grants");
        }
        let entry = entry(raw, &mut self.sets)?;
        if let Some(part) = self.parts.get_mut(part_of(&entry.digest)) {
            part.push(entry);
        }
        self.count += 1;
        Ok(())
    }

    pub fn finish(self) -> Result<Built, &'static str> {
        let mut parts = Vec::with_capacity(PARTS);
        for mut part in self.parts {
            part.sort_unstable_by(|a, b| a.digest.cmp(&b.digest));
            if part.windows(2).any(|pair| matches!(pair, [a, b] if a.digest == b.digest)) {
                return Err("a digest is there twice");
            }
            parts.push(part.into_boxed_slice());
        }
        Ok(Built { table: Table(parts.into()), count: self.count, sets: self.sets })
    }
}

/// What a change does to the table, prepared outside the lock.
pub(crate) struct Prepared {
    pub parts: Vec<(usize, Part)>,
    pub count: usize,
    /// Revoked digests that had no grant anyway.
    pub absent: usize,
}

/// Nothing is changed here. An error means that the publisher and this table have parted.
pub(crate) fn prepare(
    table: &Table,
    count: usize,
    most: usize,
    change: Change,
    sets: &mut Sets,
) -> Result<Prepared, Refusal> {
    let bad = |text: &str| Refusal::invalid(text.to_owned());
    let apart = |text: &'static str| Refusal::apart("mismatch", text);
    // `None` revokes.
    let mut wanted: HashMap<[u8; 32], Option<Entry>> = HashMap::new();
    let (mut count, mut absent) = (count, 0usize);
    let mut names = Sets { known: std::mem::take(&mut sets.known), names: 0 };
    let mut put = |raw: RawGrant, new: bool| -> Result<(), Refusal> {
        let entry = entry(raw, &mut names).map_err(bad)?;
        if table.entry(&entry.digest).is_some() == new {
            return Err(apart(match new {
                true => "A grant to add is there already",
                false => "A grant to change is not there",
            }));
        }
        match wanted.insert(entry.digest, Some(entry)) {
            Some(_) => Err(bad("a digest is there twice")),
            None => Ok(()),
        }
    };
    count += change.add.len();
    for raw in change.add {
        put(raw, true)?;
    }
    for raw in change.change {
        put(raw, false)?;
    }
    *sets = names;
    for digest in change.revoke {
        if wanted.insert(digest.0, None).is_some() {
            return Err(bad("a digest is there twice"));
        }
        // It has no grant, and that is what was asked for.
        match table.entry(&digest.0) {
            Some(_) => count -= 1,
            None => absent += 1,
        }
    }
    if count > most {
        return Err(bad("too many grants"));
    }
    let mut touched: BTreeMap<usize, Vec<Entry>> = BTreeMap::new();
    for (digest, entry) in &wanted {
        touched.entry(part_of(digest)).or_default().extend(entry.clone());
    }
    let parts = touched.into_iter().map(|(at, mut fresh)| {
        let kept = table.part(at).iter().filter(|old| !wanted.contains_key(&old.digest));
        fresh.extend(kept.cloned());
        fresh.sort_unstable_by(|a, b| a.digest.cmp(&b.digest));
        (at, fresh.into_boxed_slice())
    });
    Ok(Prepared { parts: parts.collect(), count, absent })
}
