//! A read-only look at the slot directory of Python's `file_slots.py`.
//!
//! PORT_MAP D6: native never takes those file locks. It accepts `client_concurrency_dir`,
//! counts in memory (`gw-store-valkey-limits` has that store) and says so at startup.

use crate::limits::{dumps, error};
use gw_types::{ConfigError, PyStyle, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

/// What `client_concurrency_dir` says about Python processes on this host.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SlotDirectory {
    /// No Python process has used it.
    Unused,
    /// Python uses or used it with the same caps and teams.
    SamePolicy,
    /// Python saved other caps or teams. It would refuse to start with this policy.
    OtherPolicy,
}

impl SlotDirectory {
    /// Read the policy digest that Python saved. Never writes and takes no lock.
    pub fn read(
        directory: &Path,
        clients: Option<&BTreeMap<String, u64>>,
        teams: Option<&BTreeMap<String, u64>>,
        membership: &BTreeMap<String, String>,
    ) -> Result<Self, ConfigError> {
        if !directory.is_absolute() {
            return Err(error("Expected an absolute path in client_concurrency_dir"));
        }
        let saved = match std::fs::read(directory.join("concurrency.policy")) {
            Ok(saved) => saved,
            Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => return Ok(Self::Unused),
            Err(_) => return Err(error("Unable to read client_concurrency_dir")),
        };
        let caps = |caps: Option<&BTreeMap<String, u64>>| {
            object(caps.map(|caps| caps.iter().map(|(id, &cap)| (id.clone(), cap.into()))))
        };
        let members =
            teams.map(|_| membership.iter().map(|(id, team)| (id.clone(), team.clone().into())));
        let policy = Value::Array(vec![caps(clients), caps(teams), object(members)]);
        let policy = dumps(&policy, PyStyle::CanonicalSorted)?;
        let same = saved == Sha256::digest(policy).as_slice();
        Ok(if same { Self::SamePolicy } else { Self::OtherPolicy })
    }

    /// Print this at startup whenever `client_concurrency_dir` is set.
    pub fn notice(self) -> &'static str {
        match self {
            Self::Unused | Self::SamePolicy => {
                "client_concurrency_dir is not used. This process counts concurrency in memory, \
                 separately from any Python process."
            }
            Self::OtherPolicy => {
                "client_concurrency_dir is not used, and it holds other concurrency caps than this \
                 policy. This process counts concurrency in memory, separately from any Python \
                 process."
            }
        }
    }
}

fn object(items: Option<impl Iterator<Item = (String, Value)>>) -> Value {
    items.map_or(Value::Null, |items| Value::Object(items.collect()))
}
