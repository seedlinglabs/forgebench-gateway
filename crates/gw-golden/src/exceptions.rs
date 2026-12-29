//! Intended differences, from `exceptions.toml`. Anything else that differs is a failure.

use crate::case::{Accounting, Case};
use crate::compare::Difference;
use crate::glob;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exception {
    pub id: String,
    pub reason: String,
    /// Globs over case IDs.
    pub cases: Vec<String>,
    /// Facts the recording must show for the exception to apply. See [`facts`].
    #[serde(default)]
    pub when: BTreeMap<String, String>,
    /// Parts where the native gateway must give this value instead of Python's.
    #[serde(default)]
    pub expect: BTreeMap<String, String>,
    /// Globs over parts whose differences follow from the exception.
    #[serde(default)]
    pub ignore: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exceptions {
    #[serde(default, rename = "exception")]
    pub list: Vec<Exception>,
}

/// What `when` can ask about a recording.
pub fn facts(case: &Case) -> BTreeMap<&'static str, String> {
    let last = case.attempts.last();
    let outcome = last.and_then(|a| a.outcome.as_ref());
    BTreeMap::from([
        (
            "accounting",
            match case.accounting {
                Accounting::Policy => "policy",
                Accounting::Hooks => "hooks",
                Accounting::None => "none",
            }
            .to_owned(),
        ),
        ("response.status", case.response.status.to_string()),
        ("provider.count", case.provider.len().to_string()),
        ("attempts.count", case.attempts.len().to_string()),
        ("outcome.proof", outcome.map_or(String::new(), |o| o.proof.to_string())),
        ("outcome.state", outcome.map_or(String::new(), |o| o.state.clone())),
        ("charged", last.and_then(|a| a.charged).map_or("null".to_owned(), |c| c.to_string())),
    ])
}

/// What was compared, so that an exception only demands what the subject reported.
#[derive(Clone, Copy, Debug, Default)]
pub struct Compared {
    pub provider: bool,
    pub response: bool,
    pub attempts: bool,
}

impl Compared {
    fn covers(self, part: &str) -> bool {
        match part.split(['.', '[']).next() {
            Some("provider") => self.provider,
            Some("response") => self.response,
            _ => self.attempts,
        }
    }
}

impl Exceptions {
    pub fn parse(text: &str) -> Result<Self, String> {
        let exceptions: Self = toml::from_str(text).map_err(|e| e.to_string())?;
        let mut seen = std::collections::HashSet::new();
        for exception in &exceptions.list {
            if !seen.insert(&exception.id) {
                return Err(format!("exception {} appears twice", exception.id));
            }
            if exception.expect.is_empty() && exception.ignore.is_empty() {
                return Err(format!("exception {} changes nothing", exception.id));
            }
            if exception.reason.trim().is_empty() {
                return Err(format!("exception {} needs a reason", exception.id));
            }
        }
        Ok(exceptions)
    }

    pub fn load(file: &std::path::Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
        Self::parse(&text)
    }

    /// For the test of a translator alone. Whether a busy provider's answer releases the hold, and
    /// whether reported usage can be true, is decided where the call is settled, in `gw-attempts`,
    /// which replays those exceptions.
    pub fn without_runner(mut self) -> Self {
        self.list.retain(|exception| {
            !exception.id.starts_with("busy-") && exception.id != "impossible-usage"
        });
        self
    }

    pub fn applying<'a>(&'a self, case: &Case) -> Vec<&'a Exception> {
        let facts = facts(case);
        self.list
            .iter()
            .filter(|r| r.cases.iter().any(|c| glob(c, &case.id)))
            .filter(|r| r.when.iter().all(|(name, value)| facts.get(name.as_str()) == Some(value)))
            .collect()
    }

    /// Remove differences that an exception explains, and add one for each exception that the subject
    /// does not follow. Returns the IDs of the exceptions that applied.
    pub fn apply(
        &self,
        case: &Case,
        compared: Compared,
        found: &mut Vec<Difference>,
    ) -> Vec<String> {
        let applying = self.applying(case);
        let recorded = facts(case);
        // Several exceptions can ask for the same part, so judge them all before removing anything.
        let mut broken: Vec<Difference> = Vec::new();
        for exception in &applying {
            for (part, value) in exception.expect.iter().filter(|(part, _)| compared.covers(part)) {
                // No difference means the subject still does what Python does.
                let actual = found.iter().find(|d| &d.part == part).map(|d| d.actual.as_str());
                let good = match actual {
                    Some(actual) => actual == value,
                    None => recorded.get(part.as_str()) == Some(value),
                };
                if !good && !broken.iter().any(|d| &d.part == part) {
                    broken.push(Difference {
                        part: part.clone(),
                        expected: format!("{value} (exception {})", exception.id),
                        actual: actual.unwrap_or("same as Python").to_owned(),
                    });
                }
            }
        }
        found.retain(|d| {
            !applying.iter().any(|r| {
                r.expect.contains_key(&d.part) || r.ignore.iter().any(|p| glob(p, &d.part))
            })
        });
        found.append(&mut broken);
        applying.iter().map(|r| r.id.clone()).collect()
    }
}
