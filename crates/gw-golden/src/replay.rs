//! Running a subject over cases.

use crate::case::{Accounting, Attempt, Case, Reply, Response, Sensitive, Sent};
use crate::compare::{Comparison, Difference};
use crate::exceptions::{Compared, Exceptions};
use crate::split::{self, Split};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::ops::RangeInclusive;

/// What the subject did. Leave a part as `None` if the subject can't show it, and it is
/// counted as not compared.
#[derive(Clone, Debug, Default)]
pub struct Observed {
    pub provider: Option<Vec<Sent>>,
    pub response: Option<Response>,
    pub attempts: Option<Vec<Attempt>>,
}

/// Something that handles one request, such as a translator, a whole gateway, or Python itself.
pub trait Subject {
    /// Handle `case.request`. Answer the nth provider call with `replies[n]`, chunk by chunk.
    /// An error means the subject broke, which is always a failure.
    fn run(&mut self, case: &Case, replies: &[Reply]) -> Result<Observed, String>;
}

impl<F: FnMut(&Case, &[Reply]) -> Result<Observed, String>> Subject for F {
    fn run(&mut self, case: &Case, replies: &[Reply]) -> Result<Observed, String> {
        self(case, replies)
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    /// Random splits per stream. The plan asks for 20.
    pub random_splits: u64,
    /// Accepted values for `created`. `None` means the subject used the case's clock.
    pub clock: Option<RangeInclusive<i64>>,
}

impl Default for Options {
    fn default() -> Self {
        Self { random_splits: 20, clock: None }
    }
}

#[derive(Clone, Debug)]
pub struct Finding {
    pub case: String,
    pub split: Split,
    pub difference: Difference,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub cases: usize,
    pub failed: usize,
    pub runs: usize,
    /// How many cases had each part compared.
    pub provider: usize,
    pub responses: usize,
    pub attempts: usize,
    pub findings: Vec<Finding>,
    /// Exception ID to the number of cases it applied to.
    pub exceptions: BTreeMap<String, usize>,
}

/// Compare one observation with the recording. Translator tests can call this directly.
pub fn compare(
    case: &Case,
    seen: &Observed,
    exceptions: &Exceptions,
    options: &Options,
) -> (Vec<Difference>, Vec<String>) {
    let mut comparison = Comparison::new(case, options.clock.clone());
    if let Some(sent) = &seen.provider {
        comparison.provider(&case.provider, sent);
    }
    if let Some(response) = &seen.response {
        comparison.response(&case.response, response);
    }
    if let Some(attempts) = &seen.attempts {
        comparison.attempts(&case.attempts, attempts, case.accounting == Accounting::Policy);
    }
    let mut found = comparison.finish();
    let compared = Compared {
        provider: seen.provider.is_some(),
        response: seen.response.is_some(),
        attempts: seen.attempts.is_some(),
    };
    let applied = exceptions.apply(case, compared, &mut found);
    found.retain(|difference| !crate::advice::is_added(case, difference));
    (found, applied)
}

/// Replay every case. A stream runs as recorded, whole, in single bytes and at random splits.
/// Other cases run once.
pub fn replay(
    cases: &[Case],
    subject: &mut dyn Subject,
    exceptions: &Exceptions,
    options: &Options,
) -> Report {
    let mut report = Report::default();
    for case in cases {
        let recorded = case.replies();
        let splits =
            if case.streams() { split::all(options.random_splits) } else { vec![Split::Recorded] };
        let mut found: Vec<Finding> = Vec::new();
        for (round, split) in splits.into_iter().enumerate() {
            report.runs += 1;
            let differences = match subject.run(case, &split.replies(&recorded)) {
                Ok(seen) => {
                    let (differences, applied) = compare(case, &seen, exceptions, options);
                    if round == 0 {
                        report.provider += usize::from(seen.provider.is_some());
                        report.responses += usize::from(seen.response.is_some());
                        report.attempts += usize::from(seen.attempts.is_some());
                        for id in applied {
                            *report.exceptions.entry(id).or_default() += 1;
                        }
                    }
                    differences
                }
                Err(what) => vec![Difference {
                    part: "subject".into(),
                    expected: "an answer".into(),
                    actual: what,
                }],
            };
            for difference in differences {
                if split != Split::Recorded && may_vary(case.split_sensitive, &difference.part) {
                    continue;
                }
                // One split is enough to show a difference that all of them have.
                if !found.iter().any(|f| f.difference == difference) {
                    found.push(Finding { case: case.id.clone(), split, difference });
                }
            }
        }
        report.cases += 1;
        report.failed += usize::from(!found.is_empty());
        report.findings.extend(found);
    }
    report
}

/// Whether a part of a broken stream may depend on how its bytes were cut, because it does in Python.
/// What was sent and reserved never may.
fn may_vary(sensitive: Sensitive, part: &str) -> bool {
    let response = part.starts_with("response.")
        || part.ends_with("outcome.state")
        || part.ends_with("outcome.status");
    let charge = part.ends_with("outcome.proof") || part.ends_with("charged");
    match sensitive {
        Sensitive::No => false,
        Sensitive::Response => response,
        Sensitive::Charge => response || charge,
    }
}

impl Report {
    pub fn passed(&self) -> bool {
        self.findings.is_empty()
    }

    /// Exceptions that no replayed case needed. Meaningful only for the whole corpus.
    pub fn unused<'a>(&self, exceptions: &'a Exceptions) -> Vec<&'a str> {
        exceptions
            .list
            .iter()
            .map(|r| r.id.as_str())
            .filter(|id| !self.exceptions.contains_key(*id))
            .collect()
    }

    /// A readable summary: totals, then the most common kinds of difference with examples.
    pub fn text(&self, examples: usize) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{} cases in {} runs. {} agree, {} differ.",
            self.cases,
            self.runs,
            self.cases - self.failed,
            self.failed
        );
        let _ = writeln!(
            out,
            "Compared: {} provider requests, {} responses, {} admissions.",
            self.provider, self.responses, self.attempts
        );
        for (id, count) in &self.exceptions {
            let _ = writeln!(out, "Exception {id}: {count} cases");
        }
        let mut kinds: BTreeMap<String, Vec<&Finding>> = BTreeMap::new();
        for finding in &self.findings {
            kinds.entry(kind(&finding.difference.part)).or_default().push(finding);
        }
        let mut kinds: Vec<_> = kinds.into_iter().collect();
        kinds.sort_by_key(|(name, list)| (std::cmp::Reverse(list.len()), name.clone()));
        for (name, list) in kinds {
            let _ = writeln!(out, "\n{name}: {}", list.len());
            for finding in list.iter().take(examples) {
                let d = &finding.difference;
                let _ = writeln!(
                    out,
                    "  {} [{}]\n    {}\n    expected {}\n    actual   {}",
                    finding.case, finding.split, d.part, d.expected, d.actual
                );
            }
        }
        out
    }
}

/// A part without its indexes, to group similar differences.
fn kind(part: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for c in part.chars() {
        match c {
            '[' => {
                inside = true;
                out.push_str("[]");
            }
            ']' => inside = false,
            _ if inside => {}
            c => out.push(c),
        }
    }
    out
}
