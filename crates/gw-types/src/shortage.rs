//! Why a budget has no room for a request, and what its client is told.

use crate::{Cap, GatewayError, Units};
use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Why a store held nothing. Decided by the step that refused, with the balances it saw.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Shortage {
    /// It would fit if nothing else were running.
    Busy {
        /// It would also fit if only this client's own requests ended.
        own: bool,
    },
    /// It can't fit any more in this period. Holds that nobody will free count as spent.
    Spent,
    /// It is larger than a whole budget.
    TooLarge {
        /// The smallest budget that it doesn't fit.
        budget: Units,
    },
}

impl Shortage {
    /// The reason of one budget that refused. `gone` is what is spent, and held for nobody.
    /// `own` says whether the end of the client's own requests would be enough.
    pub fn of(estimate: Units, budget: Units, gone: u128, own: bool) -> Self {
        if estimate > budget {
            Self::TooLarge { budget }
        } else if gone.saturating_add(estimate.0) > budget.0 {
            Self::Spent
        } else {
            Self::Busy { own }
        }
    }

    /// A request has to fit every budget, so the most final reason counts.
    #[must_use]
    pub fn worst(self, other: Self) -> Self {
        let rank = |reason: &Self| match reason {
            Self::Busy { own } => (0, u128::from(!own)),
            Self::Spent => (1, 0),
            Self::TooLarge { budget } => (2, u128::MAX - budget.0),
        };
        if rank(&other) > rank(&self) { other } else { self }
    }

    /// The answer to the client. `show` writes an amount, and `limit` names the request's own
    /// output limit, if it has one.
    pub fn refusal(
        self,
        estimate: Units,
        show: impl Fn(Units) -> String,
        limit: Option<&str>,
        retry_after: u64,
    ) -> GatewayError {
        let message = match self {
            Self::Busy { own } => {
                let whose = if own { "your own running requests" } else { "running requests" };
                let message = format!("Budget is in use by {whose}. Try again shortly.");
                return GatewayError {
                    retry_after: Some(retry_after.to_string()),
                    ..GatewayError::limit("budget_busy", message)
                };
            }
            Self::Spent => "Gateway budget exceeded".to_owned(),
            Self::TooLarge { budget } => {
                let lower = match limit {
                    Some(name) => format!("Lower {name}"),
                    None => "Send a smaller request".to_owned(),
                };
                let (most, budget) = (show(estimate), show(budget));
                format!(
                    "This request may cost up to {most}, more than the whole budget of {budget}. \
                     {lower} or raise the budget."
                )
            }
        };
        GatewayError { no_retry: true, ..GatewayError::limit("insufficient_quota", message) }
    }
}

/// The shortest and the longest wait before a client asks again, in seconds.
const WAIT: (u64, u64) = (5, 10);

/// Says when to come back. More clients that wait for one budget wait longer, and never all
/// equally long.
#[derive(Default)]
pub struct Waits(Mutex<HashMap<String, VecDeque<Instant>>>);

impl Waits {
    /// Seconds for the client that was just refused under these caps.
    pub fn next(&self, caps: &[Cap]) -> u64 {
        // The last cap is the widest one: the team's, if there is a team.
        let Some(scope) = caps.last().map(|cap| &cap.scope) else { return WAIT.0 };
        let now = Instant::now();
        let recent = |at: &Instant| now.duration_since(*at) < Duration::from_secs(WAIT.1);
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if all.len() >= 1024 {
            all.retain(|_, seen| seen.back().is_some_and(recent));
        }
        let seen = all.entry(scope.clone()).or_default();
        while seen.front().is_some_and(|at| !recent(at)) || seen.len() >= 64 {
            seen.pop_front();
        }
        let others = u64::try_from(seen.len()).unwrap_or(WAIT.1);
        seen.push_back(now);
        // Every `RandomState` has other keys, and that is all the chance this needs.
        let chance = RandomState::new().build_hasher().finish() % 2;
        (WAIT.0 + others.min(WAIT.1 - WAIT.0 - 1)) + chance
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Dialect, render};

    fn show(units: Units) -> String {
        format!("{units} units")
    }

    #[test]
    fn the_most_final_reason_counts() {
        let of = |estimate, budget, gone| Shortage::of(Units(estimate), Units(budget), gone, true);
        assert_eq!(of(10, 10, 0), Shortage::Busy { own: true });
        assert_eq!(of(10, 10, 1), Shortage::Spent);
        assert_eq!(of(11, 10, u128::MAX), Shortage::TooLarge { budget: Units(10) });
        let order = [
            Shortage::Busy { own: true },
            Shortage::Busy { own: false },
            Shortage::Spent,
            Shortage::TooLarge { budget: Units(9) },
            Shortage::TooLarge { budget: Units(8) },
        ];
        for (i, a) in order.iter().enumerate() {
            for (j, b) in order.iter().enumerate() {
                assert_eq!(a.worst(*b), order[i.max(j)]);
            }
        }
    }

    #[test]
    fn clients_learn_whether_waiting_helps() {
        let shown = |reason: Shortage, limit| {
            let reply = render(&reason.refusal(Units(12), show, limit, 7), Dialect::OpenAi);
            (reply.status, reply.headers, String::from_utf8(reply.body.to_vec()).unwrap())
        };
        let (status, headers, body) = shown(Shortage::Busy { own: false }, None);
        assert_eq!((status, headers), (429, vec![("retry-after", "7".to_owned())]));
        assert!(body.contains(r#""code":"budget_busy""#), "{body}");
        assert!(body.contains("Budget is in use by running requests. Try again shortly."));
        let (_, _, body) = shown(Shortage::Busy { own: true }, None);
        assert!(body.contains("in use by your own running requests. Try again shortly."), "{body}");
        for reason in [Shortage::Spent, Shortage::TooLarge { budget: Units(9) }] {
            let (status, headers, body) = shown(reason, Some("max_tokens"));
            assert_eq!((status, headers), (429, vec![("x-should-retry", "false".to_owned())]));
            assert!(body.contains(r#""code":"insufficient_quota""#), "{body}");
            assert_eq!(
                body.contains(
                    "up to 12 units, more than the whole budget of 9 units. Lower max_tokens or raise"
                ),
                reason != Shortage::Spent,
                "{body}"
            );
        }
    }

    #[test]
    fn a_crowd_waits_longer() {
        let waits = Waits::default();
        let caps = |scope: &str| [Cap { scope: scope.into(), daily: None, monthly: None }];
        let all: Vec<u64> = (0..40).map(|_| waits.next(&caps("team:a"))).collect();
        assert!((5..=6).contains(&all[0]) && (6..=7).contains(&all[1]), "{all:?}");
        assert!(all[5..].iter().all(|n| (9..=10).contains(n)), "{all:?}");
        assert!(all.contains(&9) && all.contains(&10), "{all:?}");
        assert!((5..=6).contains(&waits.next(&caps("team:b"))));
    }
}
