//! Whether Python 3.12's `re.compile` takes a pattern.
//!
//! A port of the checks in `re._parser`, and of the fixed-width rule for look-behind in
//! `re._compiler`. Nothing is compiled or matched. It follows the Blood version in
//! `blood/translate`, whose 20,000 recorded patterns are replayed in `tests/python.rs`.
//!
//! Known gaps: `\N{NAME}` is taken for any plausible name, letters outside ASCII in group names
//! are judged by Rust's Unicode tables, and nesting stops at 200 groups, where Python's limit
//! depends on the caller's stack (about 300).

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Bad {
    /// `re.error`.
    Syntax,
    /// `OverflowError`: a repeat count of 2^32 - 1 or more.
    Repeats,
}

type Res<T> = Result<T, Bad>;

/// Narrowest and widest match, both cut off at [`WIDEST`].
#[derive(Clone, Copy, Default)]
struct Width {
    lo: u64,
    hi: u64,
}

const ONE: Width = Width { lo: 1, hi: 1 };
const WIDEST: u64 = 1 << 48;
const MAX_REPEAT: u64 = 4_294_967_295;
const DEEPEST: usize = 200;

impl Width {
    fn then(self, next: Self) -> Self {
        let add = |a: u64, b: u64| a.saturating_add(b).min(WIDEST);
        Self { lo: add(self.lo, next.lo), hi: add(self.hi, next.hi) }
    }

    fn or(self, other: Self) -> Self {
        Self { lo: self.lo.min(other.lo), hi: self.hi.max(other.hi) }
    }
}

/// What the last item of a sequence was, as far as a repeat after it cares.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Last {
    Nothing,
    Anchor,
    Repeat,
    Item,
}

struct Group {
    name: String,
    /// `None` while it is open.
    width: Option<Width>,
}

struct Reader {
    s: Vec<char>,
    at: usize,
    groups: Vec<Group>,
    /// Number of groups, and one, when the outermost look-behind began.
    behind: Option<usize>,
    /// Largest group number that a conditional has asked for.
    asked: usize,
    /// `(?x)` at the start.
    verbose: bool,
}

enum Got {
    Item(Width),
    Comment,
    /// Flags for the whole pattern.
    Flags,
}

pub(crate) fn check(pattern: &str) -> Res<()> {
    let mut r = Reader {
        s: pattern.chars().collect(),
        at: 0,
        groups: Vec::new(),
        behind: None,
        asked: 0,
        verbose: false,
    };
    r.alternatives(false, 0)?;
    ok(r.now().is_none() && r.asked <= r.groups.len())
}

fn ok(fine: bool) -> Res<()> {
    if fine { Ok(()) } else { Err(Bad::Syntax) }
}

fn octal(c: Option<char>) -> Option<u32> {
    c?.to_digit(8)
}

fn is_digit(c: char) -> bool {
    c.is_ascii_digit()
}

impl Reader {
    fn now(&self) -> Option<char> {
        self.s.get(self.at).copied()
    }

    fn eat(&mut self, c: char) -> bool {
        let hit = self.now() == Some(c);
        self.at += usize::from(hit);
        hit
    }

    fn next(&mut self) -> Res<char> {
        let c = self.now().ok_or(Bad::Syntax)?;
        self.at += 1;
        Ok(c)
    }

    fn alternatives(&mut self, verbose: bool, depth: usize) -> Res<Width> {
        ok(depth < DEEPEST)?;
        let mut width = self.sequence(verbose, depth, depth == 0)?;
        while self.eat('|') {
            width = width.or(self.sequence(verbose || self.verbose, depth, false)?);
        }
        Ok(width)
    }

    fn sequence(&mut self, mut verbose: bool, depth: usize, first: bool) -> Res<Width> {
        // Everything before the last item, which a repeat may still change.
        let mut before = Width::default();
        let mut last = Last::Nothing;
        let mut item = Width::default();
        while let Some(c) = self.now().filter(|c| !matches!(c, '|' | ')')) {
            self.at += 1;
            if verbose && matches!(c, ' ' | '\t'..='\r') {
                continue;
            }
            if verbose && c == '#' {
                while self.now().is_some() && !self.eat('\n') {
                    self.at += 1;
                }
                continue;
            }
            let (mut next, mut width) = (Last::Item, ONE);
            match c {
                '*' | '+' | '?' | '{' => {
                    if let Some((lo, hi)) = self.bounds(c)? {
                        ok(last == Last::Item)?;
                        // Lazy or possessive.
                        if !self.eat('?') {
                            self.eat('+');
                        }
                        last = Last::Repeat;
                        let hi = if hi == MAX_REPEAT { WIDEST } else { hi };
                        let times = |a: u64, n: u64| a.saturating_mul(n).min(WIDEST);
                        item = Width { lo: times(item.lo, lo), hi: times(item.hi, hi) };
                        continue;
                    }
                }
                '\\' => match self.escape()? {
                    Some(size) => width = size,
                    None => (next, width) = (Last::Anchor, Width::default()),
                },
                '[' => self.class()?,
                '^' | '$' => (next, width) = (Last::Anchor, Width::default()),
                '(' => match self.group(verbose, depth)? {
                    Got::Item(size) => width = size,
                    Got::Comment => continue,
                    Got::Flags => {
                        ok(first && last == Last::Nothing)?;
                        verbose |= self.verbose;
                        continue;
                    }
                },
                _ => {}
            }
            before = before.then(item);
            item = width;
            last = next;
        }
        Ok(before.then(item))
    }

    /// The counts of a repeat, or `None` when a `{` only stands for itself.
    fn bounds(&mut self, c: char) -> Res<Option<(u64, u64)>> {
        match c {
            '*' => return Ok(Some((0, MAX_REPEAT))),
            '+' => return Ok(Some((1, MAX_REPEAT))),
            '?' => return Ok(Some((0, 1))),
            _ => {}
        }
        let here = self.at;
        if self.now() == Some('}') {
            return Ok(None);
        }
        let lo = self.count();
        let hi = if self.eat(',') { self.count() } else { lo };
        if !self.eat('}') {
            self.at = here;
            return Ok(None);
        }
        if lo.max(hi).is_some_and(|n| n >= MAX_REPEAT) {
            return Err(Bad::Repeats);
        }
        let lo = lo.unwrap_or(0);
        ok(hi.is_none_or(|hi| hi >= lo))?;
        Ok(Some((lo, hi.unwrap_or(MAX_REPEAT))))
    }

    fn count(&mut self) -> Option<u64> {
        let mut n = None;
        while let Some(digit) = self.now().and_then(|c| c.to_digit(10)) {
            n = Some((n.unwrap_or(0) * 10 + u64::from(digit)).min(MAX_REPEAT));
            self.at += 1;
        }
        n
    }

    /// Exactly `n` hex digits.
    fn hex(&mut self, n: usize) -> Res<u32> {
        (0..n).try_fold(0u32, |x, _| {
            let digit = self.next()?.to_digit(16).ok_or(Bad::Syntax)?;
            Ok(x.saturating_mul(16).saturating_add(digit))
        })
    }

    /// The escapes that mean one character both inside and outside a class.
    fn shared_escape(&mut self, c: char) -> Res<Option<u32>> {
        Ok(Some(match c {
            'x' => self.hex(2)?,
            'u' => self.hex(4)?,
            'U' => {
                let x = self.hex(8)?;
                ok(x <= 0x10_ffff)?;
                x
            }
            'N' => {
                ok(self.eat('{'))?;
                let name = self.until('}')?;
                ok(name.chars().all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == '-'))?;
                0xfffd
            }
            'a' => 7,
            'f' => 12,
            'n' => 10,
            'r' => 13,
            't' => 9,
            'v' => 11,
            _ => return Ok(None),
        }))
    }

    /// After a backslash outside a class: its width, or `None` for an anchor.
    fn escape(&mut self) -> Res<Option<Width>> {
        let c = self.next()?;
        if matches!(c, 'A' | 'Z' | 'b' | 'B') {
            return Ok(None);
        }
        if matches!(c, 'd' | 'D' | 's' | 'S' | 'w' | 'W') || self.shared_escape(c)?.is_some() {
            return Ok(Some(ONE));
        }
        if c == '0' {
            for _ in 0..2 {
                self.at += usize::from(octal(self.now()).is_some());
            }
            return Ok(Some(ONE));
        }
        if let Some(mut n) = c.to_digit(10) {
            if let Some(next) = self.now().and_then(|e| e.to_digit(10)) {
                self.at += 1;
                if n < 8 && next < 8 && octal(self.now()).is_some() {
                    self.at += 1;
                    ok(n <= 3)?;
                    return Ok(Some(ONE));
                }
                n = n * 10 + next;
            }
            return self.refer(n as usize).map(Some);
        }
        ok(!c.is_ascii_alphabetic())?;
        Ok(Some(ONE))
    }

    /// The width of group `n`, which must be closed and outside the current look-behind.
    fn refer(&self, n: usize) -> Res<Width> {
        ok(self.behind.is_none_or(|limit| n < limit))?;
        n.checked_sub(1).and_then(|i| self.groups.get(i)?.width).ok_or(Bad::Syntax)
    }

    /// One member of a class: its character, or `None` for a category such as `\d`.
    fn class_member(&mut self, c: char) -> Res<Option<u32>> {
        if c != '\\' {
            return Ok(Some(c.into()));
        }
        let e = self.next()?;
        if matches!(e, 'd' | 'D' | 's' | 'S' | 'w' | 'W') {
            return Ok(None);
        }
        if e == 'b' {
            return Ok(Some(8));
        }
        if let Some(known) = self.shared_escape(e)? {
            return Ok(Some(known));
        }
        if let Some(mut x) = octal(Some(e)) {
            for _ in 0..2 {
                if let Some(digit) = octal(self.now()) {
                    x = x * 8 + digit;
                    self.at += 1;
                }
            }
            ok(x <= 0o377)?;
            return Ok(Some(x));
        }
        ok(!e.is_ascii_alphanumeric())?;
        Ok(Some(e.into()))
    }

    /// The rest of a `[...]`.
    fn class(&mut self) -> Res<()> {
        self.eat('^');
        let mut first = true;
        loop {
            let c = self.next()?;
            if c == ']' && !first {
                return Ok(());
            }
            first = false;
            let from = self.class_member(c)?;
            if !self.eat('-') {
                continue;
            }
            let e = self.next()?;
            if e == ']' {
                return Ok(());
            }
            let to = self.class_member(e)?;
            ok(from.zip(to).is_some_and(|(from, to)| from <= to))?;
        }
    }

    /// Text up to `stop`, at least one character.
    fn until(&mut self, stop: char) -> Res<String> {
        let mut out = String::new();
        loop {
            match self.next()? {
                c if c == stop => break,
                c => out.push(c),
            }
        }
        ok(!out.is_empty())?;
        Ok(out)
    }

    fn name(&mut self, stop: char) -> Res<String> {
        let name = self.until(stop)?;
        is_name(&name)?;
        Ok(name)
    }

    fn named(&self, name: &str) -> Option<usize> {
        self.groups.iter().position(|g| g.name == name).map(|i| i + 1)
    }

    fn close(&mut self) -> Res<()> {
        let closed = self.eat(')');
        ok(closed)
    }

    /// Everything after a `(`.
    fn group(&mut self, verbose: bool, depth: usize) -> Res<Got> {
        if !self.eat('?') {
            return self.capture(String::new(), verbose, depth);
        }
        match self.next()? {
            'P' => match self.next()? {
                '<' => {
                    let name = self.name('>')?;
                    self.capture(name, verbose, depth)
                }
                '=' => {
                    let name = self.name(')')?;
                    let n = self.named(&name).ok_or(Bad::Syntax)?;
                    self.refer(n).map(Got::Item)
                }
                _ => Err(Bad::Syntax),
            },
            '#' => loop {
                if self.next()? == ')' {
                    return Ok(Got::Comment);
                }
            },
            '=' | '!' => self.look(false, verbose, depth),
            '<' => {
                let e = self.next()?;
                ok(matches!(e, '=' | '!'))?;
                self.look(true, verbose, depth)
            }
            '(' => self.conditional(verbose, depth),
            ':' | '>' => {
                let width = self.alternatives(verbose, depth + 1)?;
                self.close()?;
                Ok(Got::Item(width))
            }
            c => self.flags(c, verbose, depth),
        }
    }

    fn capture(&mut self, name: String, verbose: bool, depth: usize) -> Res<Got> {
        ok(name.is_empty() || self.named(&name).is_none())?;
        let n = self.groups.len();
        self.groups.push(Group { name, width: None });
        let width = self.alternatives(verbose, depth + 1)?;
        self.close()?;
        if let Some(group) = self.groups.get_mut(n) {
            group.width = Some(width);
        }
        Ok(Got::Item(width))
    }

    fn look(&mut self, back: bool, verbose: bool, depth: usize) -> Res<Got> {
        let outer = self.behind;
        if back && outer.is_none() {
            self.behind = Some(self.groups.len() + 1);
        }
        let width = self.alternatives(verbose, depth + 1)?;
        self.behind = outer;
        self.close()?;
        ok(!back || width.lo == width.hi)?;
        Ok(Got::Item(Width::default()))
    }

    /// `(?(1)yes|no)`
    fn conditional(&mut self, verbose: bool, depth: usize) -> Res<Got> {
        ok(depth < DEEPEST)?;
        let name = self.until(')')?;
        let n = if name.chars().all(is_digit) {
            // Any number that doesn't fit is beyond the last group anyway.
            let n = name.parse().unwrap_or(usize::MAX);
            ok(n > 0)?;
            self.asked = self.asked.max(n);
            n
        } else {
            is_name(&name)?;
            self.named(&name).ok_or(Bad::Syntax)?
        };
        if self.behind.is_some() {
            self.refer(n)?;
        }
        let yes = self.sequence(verbose, depth + 1, false)?;
        let mut width = Width { lo: 0, hi: yes.hi };
        if self.eat('|') {
            width = yes.or(self.sequence(verbose, depth + 1, false)?);
            ok(self.now() != Some('|'))?;
        }
        self.close()?;
        Ok(Got::Item(width))
    }

    /// `(?i)`, `(?i:...)`, `(?i-x:...)`. `c` is the character after the `?`.
    fn flags(&mut self, mut c: char, verbose: bool, depth: usize) -> Res<Got> {
        // `L` is never allowed on text.
        let bit = |c| "aimsux".find(c).map(|i| 1u32 << i).ok_or(Bad::Syntax);
        const TYPES: u32 = 0b1_0001; // a and u
        const VERBOSE: u32 = 0b10_0000;
        let (mut on, mut off) = (0, 0);
        ok(c != ')')?;
        while !matches!(c, ')' | '-' | ':') {
            on |= bit(c)?;
            ok(on & TYPES != TYPES)?;
            c = self.next()?;
        }
        if c == ')' {
            self.verbose |= on & VERBOSE != 0;
            return Ok(Got::Flags);
        }
        if c == '-' {
            c = self.next()?;
            ok(c != ':')?;
            while c != ':' {
                let flag = bit(c)?;
                ok(flag & TYPES == 0)?;
                off |= flag;
                c = self.next()?;
            }
        }
        ok(on & off == 0)?;
        let inside = (verbose || on & VERBOSE != 0) && off & VERBOSE == 0;
        let width = self.alternatives(inside, depth + 1)?;
        self.close()?;
        Ok(Got::Item(width))
    }
}

/// A group name is an identifier.
fn is_name(name: &str) -> Res<()> {
    let good = |(i, c): (usize, char)| {
        if c.is_ascii() {
            c.is_ascii_alphabetic() || c == '_' || (i > 0 && is_digit(c))
        } else {
            c.is_alphanumeric()
        }
    };
    ok(name.chars().enumerate().all(good))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        for good in ["", "^[a-z]+$", "a{,3}?", "x{", "(?P<n>a)(?P=n)", "(?<=ab|cd)e", "(?x) a # b"]
        {
            assert_eq!(check(good), Ok(()), "{good}");
        }
        for bad in ["(", "a**", "[z-a]", "(?<=a+)b", "\\p{L}", "(?<n>a)", "\\1", "a{3,2}", "a(?i)"]
        {
            assert_eq!(check(bad), Err(Bad::Syntax), "{bad}");
        }
        assert_eq!(check("a{4294967295}"), Err(Bad::Repeats));
        assert_eq!(check(&"(".repeat(100_000)), Err(Bad::Syntax));
    }
}
