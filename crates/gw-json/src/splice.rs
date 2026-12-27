use bytes::Bytes;
use std::fmt;
use std::ops::Range;

/// Edits to one body. Spans must not overlap.
///
/// An empty span inserts. Insertions at one place keep the order of the calls. If a span is out
/// of range or overlaps another, the result is empty: a half-edited body must never be sent. Use
/// [`is_valid`](Self::is_valid) to report that before sending.
#[derive(Clone)]
pub struct Splice {
    body: Bytes,
    /// Sorted by start, then end.
    edits: Vec<(Range<usize>, Bytes)>,
    valid: bool,
}

impl Splice {
    pub fn new(body: Bytes) -> Self {
        Self { body, edits: Vec::new(), valid: true }
    }

    pub fn replace(&mut self, span: Range<usize>, with: Bytes) {
        let place = |s: &Range<usize>| (s.start, s.end);
        let at = self.edits.partition_point(|(s, _)| place(s) <= place(&span));
        let before = at.checked_sub(1).and_then(|i| self.edits.get(i));
        self.valid &= span.start <= span.end
            && span.end <= self.body.len()
            && before.is_none_or(|(s, _)| s.end <= span.start)
            && self.edits.get(at).is_none_or(|(s, _)| span.end <= s.start);
        self.edits.insert(at, (span, with));
    }

    /// False if a span was out of range or overlapped another. The other methods then see nothing.
    pub fn is_valid(&self) -> bool {
        self.valid
    }

    /// Slices in order, for a vectored write. No copy of the prompt.
    pub fn parts(&self) -> Vec<&[u8]> {
        let mut out = Vec::with_capacity(self.edits.len() * 2 + 1);
        if !self.valid {
            return out;
        }
        let mut from = 0;
        for (span, with) in &self.edits {
            out.push(self.body.get(from..span.start).unwrap_or_default());
            out.push(with);
            from = span.end;
        }
        out.push(self.body.get(from..).unwrap_or_default());
        out.retain(|part| !part.is_empty());
        out
    }

    pub fn len(&self) -> usize {
        self.parts().iter().map(|part| part.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// One copy of the edited body.
    pub fn to_bytes(&self) -> Bytes {
        self.parts().concat().into()
    }
}

#[derive(Clone)]
pub enum Body {
    Spliced(Splice),
    Owned(Bytes),
}

impl Body {
    pub fn parts(&self) -> Vec<&[u8]> {
        match self {
            Self::Spliced(splice) => splice.parts(),
            Self::Owned(bytes) if bytes.is_empty() => Vec::new(),
            Self::Owned(bytes) => vec![bytes],
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Spliced(splice) => splice.len(),
            Self::Owned(bytes) => bytes.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// One contiguous copy. For tests, signatures and retries, not for the fast path.
    pub fn to_bytes(&self) -> Bytes {
        match self {
            Self::Spliced(splice) => splice.to_bytes(),
            Self::Owned(bytes) => bytes.clone(),
        }
    }
}

// Debug output never shows a body: it can be a prompt.
impl fmt::Debug for Splice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Splice")
            .field("body_len", &self.body.len())
            .field("edits", &self.edits.len())
            .field("valid", &self.valid)
            .finish()
    }
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spliced(splice) => splice.fmt(f),
            Self::Owned(bytes) => write!(f, "Owned({} bytes)", bytes.len()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edited(edits: &[(Range<usize>, &'static str)]) -> (bool, String) {
        let mut s = Splice::new(Bytes::from_static(b"0123456789"));
        for (span, with) in edits {
            s.replace(span.clone(), Bytes::from_static(with.as_bytes()));
        }
        let bytes = s.to_bytes();
        assert_eq!(s.len(), bytes.len());
        (s.is_valid(), String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[test]
    fn edits_apply_in_order_of_place() {
        let ok = |s: &str| (true, s.to_string());
        assert_eq!(edited(&[]), ok("0123456789"));
        assert_eq!(edited(&[(8..10, "z"), (0..2, "abc")]), ok("abc234567z"));
        assert_eq!(edited(&[(3..3, "a"), (3..3, "b"), (10..10, "c")]), ok("012ab3456789c"));
        // An insertion next to a replacement, whichever comes first.
        assert_eq!(edited(&[(3..5, "x"), (3..3, "a"), (5..5, "b")]), ok("012axb56789"));
        assert_eq!(edited(&[(0..10, "")]), ok(""));
    }

    #[test]
    fn a_bad_edit_leaves_nothing_to_send() {
        let backwards = Range { start: 5, end: 3 };
        for bad in [
            vec![(backwards, "x")],
            vec![(3..11, "x")],
            vec![(11..11, "x")],
            vec![(2..5, "x"), (4..6, "y")],
            vec![(4..6, "y"), (2..5, "x")],
            vec![(2..5, "x"), (3..3, "y")],
            vec![(3..3, "y"), (2..5, "x")],
            vec![(2..5, "x"), (2..5, "y")],
        ] {
            assert_eq!(edited(&bad), (false, String::new()), "{bad:?}");
        }
    }
}
