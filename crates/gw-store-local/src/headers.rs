//! `x-ratelimit-*` headers, and which tokens a minute limit counts.

use gw_types::{Call, MinuteAnswer, Proof, UnitKind, Window};

/// The windows one request was checked against, before its own charge.
///
/// Keep one per client request and record every attempt, because Python reports the
/// tightest window over all of them.
#[derive(Clone, Debug, Default)]
pub struct RateHeaders {
    windows: Vec<Window>,
    denied: bool,
    tokens: u64,
}

impl RateHeaders {
    /// Add one admission and the tokens it asked for.
    pub fn record(&mut self, answer: &MinuteAnswer, asked: u64) {
        match answer {
            MinuteAnswer::Held { windows, .. } => {
                self.windows.extend_from_slice(windows);
                self.tokens = asked;
            }
            MinuteAnswer::Refused { windows, .. } => {
                self.windows.extend_from_slice(windows);
                self.denied = true;
            }
        }
    }

    /// Headers for a response with this status. Empty for other errors and replays.
    pub fn render(&self, status: u16) -> Vec<(&'static str, String)> {
        let wanted = if self.denied { status == 429 } else { (200..300).contains(&status) };
        let mut out = Vec::new();
        if !wanted {
            return out;
        }
        // The smallest cap and the least room can come from different windows.
        let mut write = |limit, remaining, pairs: &mut dyn Iterator<Item = (u64, u64)>, charge| {
            let least = pairs
                .map(|(cap, used)| (cap, i128::from(cap) - i128::from(used)))
                .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)));
            if let Some((cap, room)) = least {
                out.push((limit, cap.to_string()));
                out.push((remaining, (room - i128::from(charge)).max(0).to_string()));
            }
        };
        write(
            "x-ratelimit-limit-requests",
            "x-ratelimit-remaining-requests",
            &mut self.windows.iter().filter_map(|w| Some((w.bounds.rpm?, w.requests))),
            u64::from(!self.denied),
        );
        write(
            "x-ratelimit-limit-tokens",
            "x-ratelimit-remaining-tokens",
            &mut self.windows.iter().filter_map(|w| Some((w.bounds.tpm?, w.tokens))),
            self.tokens,
        );
        out
    }
}

/// The estimate charged at admission. Units other than tokens only count as requests.
pub fn rate_tokens(call: &Call) -> u64 {
    match call.units {
        None => call.prompt_tokens.saturating_add(call.completion_tokens),
        Some((UnitKind::Tokens, quantity)) => quantity,
        Some(_) => 0,
    }
}

/// Verified final usage for [`gw_types::MinuteStore::settle`], or `None` when the
/// admission estimate must stand.
pub fn actual_tokens(call: &Call, proof: &Proof) -> Option<u64> {
    let counts_tokens = !matches!(call.units, Some((kind, _)) if kind != UnitKind::Tokens);
    match proof {
        Proof::LocalReplay { delivered } => Some(*delivered),
        Proof::Final(usage) | Proof::Estimated(usage) if counts_tokens => {
            Some(usage.prompt.saturating_add(usage.completion))
        }
        Proof::FinalUnits(quantity) if call.units.is_some() && counts_tokens => Some(*quantity),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gw_types::{Family, Operation, PromptBound, TokenUsage};

    fn call(units: Option<(UnitKind, u64)>) -> Call {
        Call {
            op: Operation::Chat,
            alias: "a".into(),
            family: Family("openai"),
            upstream_model: "m".into(),
            stream: false,
            prompt_tokens: 10,
            completion_tokens: 5,
            bound: PromptBound::default(),
            requested_output: None,
            full_input: None,
            units,
        }
    }

    #[test]
    fn counts_the_tokens_python_counts() {
        let usage = Proof::Final(TokenUsage { prompt: 3, completion: 4, ..Default::default() });
        let (chat, embedding) = (call(None), call(Some((UnitKind::Tokens, 8))));
        let speech = call(Some((UnitKind::Characters, 8)));
        assert_eq!([&chat, &embedding, &speech].map(rate_tokens), [15, 8, 0]);

        assert_eq!(actual_tokens(&chat, &usage), Some(7));
        assert_eq!(actual_tokens(&chat, &Proof::LocalReplay { delivered: 9 }), Some(9));
        assert_eq!(actual_tokens(&embedding, &Proof::FinalUnits(6)), Some(6));
        assert_eq!(actual_tokens(&embedding, &Proof::LocalReplay { delivered: 2 }), Some(2));
        // Speech counts as a request only. Without proof the estimate stands.
        assert_eq!(actual_tokens(&speech, &Proof::FinalUnits(6)), None);
        for proof in [Proof::Unknown, Proof::Unsent] {
            assert_eq!(actual_tokens(&chat, &proof), None);
        }
    }
}
