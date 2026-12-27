//! Where a provider's bytes are cut before the subject sees them.

use crate::case::Reply;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Split {
    /// As the case was recorded.
    Recorded,
    Whole,
    SingleBytes,
    /// Cut at up to 20 places picked by this number.
    Random(u64),
}

/// Every split the plan asks for: whole, single bytes and `random` random ones.
pub fn all(random: u64) -> Vec<Split> {
    let mut splits = vec![Split::Recorded, Split::Whole, Split::SingleBytes];
    splits.extend((0..random).map(Split::Random));
    splits
}

impl std::fmt::Display for Split {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Split::Recorded => f.write_str("recorded"),
            Split::Whole => f.write_str("whole"),
            Split::SingleBytes => f.write_str("single bytes"),
            Split::Random(seed) => write!(f, "random {seed}"),
        }
    }
}

/// SplitMix64. Small, and the same everywhere.
struct Chance(u64);

impl Chance {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        let range = u64::try_from(limit).unwrap_or(u64::MAX).max(1);
        usize::try_from((z ^ (z >> 31)) % range).unwrap_or(0)
    }
}

impl Split {
    pub fn chunks(self, chunks: &[Vec<u8>]) -> Vec<Vec<u8>> {
        let whole = chunks.concat();
        match self {
            Split::Recorded => chunks.to_vec(),
            Split::Whole if whole.is_empty() => Vec::new(),
            Split::Whole => vec![whole],
            Split::SingleBytes => whole.iter().map(|b| vec![*b]).collect(),
            Split::Random(seed) => {
                let mut chance = Chance(seed ^ u64::try_from(whole.len()).unwrap_or(0) << 20);
                let mut cuts: Vec<usize> = (0..20).map(|_| chance.below(whole.len())).collect();
                cuts.extend([0, whole.len()]);
                cuts.sort_unstable();
                cuts.dedup();
                cuts.windows(2).map(|w| whole[w[0]..w[1]].to_vec()).collect()
            }
        }
    }

    pub fn replies(self, replies: &[Reply]) -> Vec<Reply> {
        replies
            .iter()
            .map(|reply| match reply {
                Reply::Answer { status, headers, chunks, end } => Reply::Answer {
                    status: *status,
                    headers: headers.clone(),
                    chunks: self.chunks(chunks),
                    end: *end,
                },
                Reply::Fail(kind) => Reply::Fail(kind.clone()),
            })
            .collect()
    }
}
