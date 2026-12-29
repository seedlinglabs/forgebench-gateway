//! Gemini's token counters, checked and in Chat form.
//!
//! `gw-wire` has the same rules for shared values. Here they work on borrowed ones, keep what
//! Python does with malformed details, and take counters of any size Python takes.

use crate::json::{Bad, J, R};
use gw_types::{Proof, TokenUsage};

/// A counter as it was sent.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Count {
    Good(u128),
    /// Not an integer, or negative.
    Wrong,
}

impl Count {
    fn read(value: &J<'_>) -> Self {
        match value.int() {
            Some("-0") => Self::Good(0),
            // Beyond 128 bits it is no count of tokens.
            Some(digits) => digits.parse().map_or(Self::Wrong, Self::Good),
            None => Self::Wrong,
        }
    }

    fn tokens(self) -> u128 {
        if let Self::Good(n) = self { n } else { 0 }
    }
}

const PROMPT: usize = 0;
const TOTAL: usize = 1;
const OUTPUT: usize = 2;
const THOUGHTS: usize = 3;
const CACHED: usize = 4;
const TOOLS: usize = 5;
const COUNTS: [&str; 6] = [
    "promptTokenCount",
    "totalTokenCount",
    "candidatesTokenCount",
    "thoughtsTokenCount",
    "cachedContentTokenCount",
    "toolUsePromptTokenCount",
];
const CACHE_AUDIO: usize = 0;
const PROMPT_AUDIO: usize = 1;
const OUTPUT_AUDIO: usize = 2;
const DETAILS: [&str; 3] = ["cacheTokensDetails", "promptTokensDetails", "candidatesTokensDetails"];

/// `usageMetadata`. A stream merges its snapshots.
#[derive(Clone, Copy, Default, Debug)]
pub(super) struct Meta {
    counts: [Option<Count>; 6],
    /// Tokens of sound in each breakdown. An inner error means Python fails on its shape.
    audio: [Option<R<u128>>; 3],
}

fn audio(parts: &J<'_>) -> R<u128> {
    match parts {
        J::Arr(items) => Ok(items
            .iter()
            .filter(
                |item| matches!(item.get("modality"), Ok(Some(modality)) if modality.is("AUDIO")),
            )
            .filter_map(|item| item.get("tokenCount").ok()?)
            .fold(0, |sum: u128, count| sum.saturating_add(Count::read(count).tokens()))),
        J::Num(_) | J::Bool(true) if parts.truthy() => Err(Bad),
        _ => Ok(0),
    }
}

impl Meta {
    /// `None` if it isn't an object.
    pub(super) fn read(value: &J<'_>) -> Option<Self> {
        let J::Obj(members) = value else { return None };
        let mut meta = Self::default();
        for (key, value) in members {
            if let Some(at) = COUNTS.iter().position(|name| *name == key.raw()) {
                meta.counts[at] = Some(Count::read(value));
            } else if let Some(at) = DETAILS.iter().position(|name| *name == key.raw()) {
                meta.audio[at] = Some(audio(value));
            }
        }
        Some(meta)
    }

    /// Python's `dict.update`.
    pub(super) fn update(&mut self, new: &Self) {
        for (old, new) in self.counts.iter_mut().zip(new.counts) {
            *old = new.or(*old);
        }
        for (old, new) in self.audio.iter_mut().zip(new.audio) {
            *old = new.or(*old);
        }
    }

    /// A text reply's counters that add up.
    fn valid(&self) -> bool {
        let check = || {
            let required = |at: usize| match self.counts[at] {
                Some(Count::Good(n)) => Some(n),
                _ => None,
            };
            let optional = |at: usize| match self.counts[at] {
                Some(Count::Wrong) => None,
                other => Some(other.map_or(0, Count::tokens)),
            };
            let (prompt, total) = (required(PROMPT)?, required(TOTAL)?);
            let (output, thoughts) = (optional(OUTPUT)?, optional(THOUGHTS)?);
            let (cached, tools) = (optional(CACHED)?, optional(TOOLS)?);
            let visible = prompt.checked_add(output)?;
            // Some replies already include reasoning in the candidate count.
            let adds_up = visible.checked_add(thoughts) == Some(total)
                || (thoughts <= output && visible == total);
            Some(prompt > 0 && tools == 0 && cached <= prompt && adds_up)
        };
        check().unwrap_or(false)
    }

    /// A report that may be the last word of a stream. It must not rely on an earlier one for
    /// anything but the counters every report has.
    pub(super) fn conclusive(&self, earlier: &Self) -> bool {
        let kept = |new: bool, old: bool| new || !old;
        self.valid()
            && self.counts[OUTPUT].is_some()
            && [THOUGHTS, CACHED, TOOLS]
                .iter()
                .all(|&at| kept(self.counts[at].is_some(), earlier.counts[at].is_some()))
            && self.audio.iter().zip(&earlier.audio).all(|(a, b)| kept(a.is_some(), b.is_some()))
    }

    /// Chat usage. `None` if nothing was counted.
    pub(super) fn usage(&self, grounded: bool) -> R<Option<Usage>> {
        let tokens = |at: usize| self.counts[at].map_or(0, Count::tokens);
        let (mut prompt, tools) = (tokens(PROMPT), tokens(TOOLS));
        let (mut output, thoughts, total) = (tokens(OUTPUT), tokens(THOUGHTS), tokens(TOTAL));
        let add = |a: u128, b: u128| a.checked_add(b).ok_or(Bad);
        // Compare with the raw total before separately billed tool tokens are left out.
        if total == 0 || total != add(add(prompt, tools)?, output)? {
            output = add(output, thoughts)?;
        }
        if !grounded {
            prompt = add(prompt, tools)?;
        }
        if prompt == 0 && output == 0 {
            return Ok(None);
        }
        let total = if total > 0 { total } else { add(prompt, output)? };
        Ok(Some(Usage {
            prompt,
            output,
            total,
            inputs: [
                ("cached_tokens", self.counts[CACHED].map(Count::tokens)),
                ("cached_audio_tokens", self.audio[CACHE_AUDIO].transpose()?),
                ("audio_tokens", self.audio[PROMPT_AUDIO].transpose()?),
                ("tool_use_tokens", (tools > 0).then_some(tools)),
            ],
            outputs: [
                ("audio_tokens", self.audio[OUTPUT_AUDIO].transpose()?),
                ("reasoning_tokens", (thoughts > 0).then_some(thoughts)),
            ],
        }))
    }
}

/// Usage in Chat form.
pub(super) struct Usage {
    prompt: u128,
    output: u128,
    total: u128,
    inputs: [(&'static str, Option<u128>); 4],
    outputs: [(&'static str, Option<u128>); 2],
}

impl Usage {
    pub(super) fn write(&self, out: &mut String) {
        let Self { prompt, output, total, .. } = self;
        out.push_str(&format!(
            "{{\"prompt_tokens\":{prompt},\"completion_tokens\":{output},\"total_tokens\":{total}"
        ));
        let sides: [(&str, &[_]); 2] =
            [("prompt_tokens_details", &self.inputs), ("completion_tokens_details", &self.outputs)];
        for (name, details) in sides {
            let mut start = format!(",\"{name}\":{{");
            for (key, count) in details {
                if let Some(count) = count {
                    out.push_str(&format!("{start}\"{key}\":{count}"));
                    ",".clone_into(&mut start);
                }
            }
            if start == "," {
                out.push('}');
            }
        }
        out.push('}');
    }

    /// What may be charged: counters that add up.
    pub(super) fn proof(&self) -> Proof {
        let small = |n: u128| u64::try_from(n).ok();
        let counts = || {
            let (prompt, completion) = (small(self.prompt)?, small(self.output)?);
            if u128::from(prompt.checked_add(completion)?) != self.total {
                return None;
            }
            let cached = self.inputs[0].1.and_then(small).filter(|n| *n <= prompt);
            let reasoning = self.outputs[1].1.and_then(small).filter(|n| *n <= completion);
            Some(TokenUsage {
                prompt,
                completion,
                cache_read: cached,
                cache_write: None,
                cache_write_long: None,
                reasoning,
                searches: None,
            })
        };
        counts().map_or(Proof::Unknown, Proof::Final)
    }
}

/// True if Search or Maps grounding was used. Its tool tokens are billed separately.
pub(super) fn grounded(body: &J<'_>) -> R<bool> {
    let candidates = match body.full("candidates")? {
        None => return Ok(false),
        Some(J::Arr(items)) => items,
        // Python walks characters or names and finds no candidate.
        Some(J::Str(_) | J::Obj(_)) => return Ok(false),
        Some(_) => return Err(Bad),
    };
    for candidate in candidates.iter().filter(|c| matches!(c, J::Obj(_))) {
        let Some(meta @ J::Obj(_)) = candidate.get("groundingMetadata")? else { continue };
        if meta.full("webSearchQueries")?.is_some() {
            return Ok(true);
        }
        match meta.full("groundingChunks")? {
            None | Some(J::Str(_) | J::Obj(_)) => {}
            Some(J::Arr(chunks)) => {
                let maps = |c: &J<'_>| matches!(c.some("maps"), Ok(Some(_)));
                if chunks.iter().any(maps) {
                    return Ok(true);
                }
            }
            Some(_) => return Err(Bad),
        }
    }
    Ok(false)
}
