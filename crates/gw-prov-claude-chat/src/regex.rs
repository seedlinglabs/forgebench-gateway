//! Whether Python 3.12's `re.compile` takes a pattern: a port of the checks in `re._parser` and
//! of the fixed-width rule for look-behind in `re._compiler`. Nothing is compiled or matched.
//!
//! Known gaps: `\N{NAME}` is taken for any plausible name, and Python's own recursion limit isn't
//! copied: groups may nest 200 deep here.

use crate::text::is_identifier;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Check {
    Fine,
    Bad,
    /// A repeat count of 2^32 - 1 or more, where Python raises another error.
    TooManyRepeats,
}

type Parse<T> = Result<T, Check>;

/// Narrowest and widest match, both cut off at [`WIDEST`].
#[derive(Clone, Copy, Default)]
struct Width {
    lo: u64,
    hi: u64,
}

const ONE: Width = Width { lo: 1, hi: 1 };
const WIDEST: u64 = 1 << 48;
const MAX_REPEAT: u64 = 4_294_967_295;
const DEEPEST: u32 = 200;

impl Width {
    fn then(self, next: Self) -> Self {
        let add = |a: u64, b: u64| a.saturating_add(b).min(WIDEST);
        Self { lo: add(self.lo, next.lo), hi: add(self.hi, next.hi) }
    }

    fn or(self, other: Self) -> Self {
        Self { lo: self.lo.min(other.lo), hi: self.hi.max(other.hi) }
    }

    fn repeat(self, lo: u64, hi: u64) -> Self {
        let times = |a: u64, n: u64| a.saturating_mul(n).min(WIDEST);
        let hi = if hi == MAX_REPEAT { WIDEST } else { hi };
        Self { lo: times(self.lo, lo), hi: times(self.hi, hi) }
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
    width: Width,
    closed: bool,
}

struct Reader {
    s: Vec<char>,
    at: usize,
    groups: Vec<Group>,
    /// Number of the first group inside the outermost look-behind.
    behind: Option<usize>,
    /// Largest group number that a conditional has asked for.
    asked: usize,
    /// `(?x)` at the start.
    verbose: bool,
}

pub(crate) fn check(pattern: &str) -> Check {
    let mut reader = Reader {
        s: pattern.chars().collect(),
        at: 0,
        groups: Vec::new(),
        behind: None,
        asked: 0,
        verbose: false,
    };
    let whole = reader
        .alternatives(false, 0)
        .and_then(|_| ok(reader.now().is_none() && reader.asked <= reader.groups.len()));
    whole.err().unwrap_or(Check::Fine)
}

fn ok(fine: bool) -> Parse<()> {
    if fine { Ok(()) } else { Err(Check::Bad) }
}

fn digit(c: char) -> usize {
    c.to_digit(16).unwrap_or(0) as usize
}

fn octal(c: Option<char>) -> Option<u32> {
    c.and_then(|c| c.to_digit(8))
}

impl Reader {
    fn now(&self) -> Option<char> {
        self.s.get(self.at).copied()
    }

    fn eat(&mut self, c: char) -> bool {
        let found = self.now() == Some(c);
        self.at += usize::from(found);
        found
    }

    fn next(&mut self) -> Parse<char> {
        let c = self.now().ok_or(Check::Bad)?;
        self.at += 1;
        Ok(c)
    }

    fn alternatives(&mut self, verbose: bool, depth: u32) -> Parse<Width> {
        ok(depth < DEEPEST)?;
        let mut width = self.sequence(verbose, depth, depth == 0)?;
        while self.eat('|') {
            let verbose = verbose || self.verbose;
            width = width.or(self.sequence(verbose, depth, false)?);
        }
        Ok(width)
    }

    fn sequence(&mut self, mut verbose: bool, depth: u32, first: bool) -> Parse<Width> {
        // Everything before the last item, which a repeat may still change.
        let (mut before, mut last, mut item) = (Width::default(), Last::Nothing, Width::default());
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
            let (kind, width) = match c {
                '*' | '+' | '?' | '{' => match self.bounds(c)? {
                    Some((lo, hi)) => {
                        ok(last == Last::Item)?;
                        // Lazy or possessive.
                        let _mode = self.eat('?') || self.eat('+');
                        last = Last::Repeat;
                        item = item.repeat(lo, hi);
                        continue;
                    }
                    None => (Last::Item, ONE),
                },
                '\\' => self.escape()?,
                '[' => {
                    self.class()?;
                    (Last::Item, ONE)
                }
                '^' | '$' => (Last::Anchor, Width::default()),
                '(' => match self.group(verbose, depth)? {
                    Got::Item(width) => (Last::Item, width),
                    Got::Comment => continue,
                    Got::Flags => {
                        ok(first && last == Last::Nothing)?;
                        verbose |= self.verbose;
                        continue;
                    }
                },
                _ => (Last::Item, ONE),
            };
            before = before.then(item);
            (last, item) = (kind, width);
        }
        Ok(before.then(item))
    }

    /// The counts of a repeat, or `None` when a `{` only stands for itself.
    fn bounds(&mut self, c: char) -> Parse<Option<(u64, u64)>> {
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
        let lo = self.number();
        let hi = if self.eat(',') { self.number() } else { lo };
        if !self.eat('}') {
            self.at = here;
            return Ok(None);
        }
        if lo.max(hi).is_some_and(|n| n >= MAX_REPEAT) {
            return Err(Check::TooManyRepeats);
        }
        let (lo, hi) = (lo.unwrap_or(0), hi.unwrap_or(MAX_REPEAT));
        ok(hi >= lo)?;
        Ok(Some((lo, hi)))
    }

    fn number(&mut self) -> Option<u64> {
        let mut number = None;
        while let Some(d) = self.now().filter(char::is_ascii_digit) {
            number = Some((number.unwrap_or(0) * 10 + digit(d) as u64).min(MAX_REPEAT));
            self.at += 1;
        }
        number
    }

    fn hex(&mut self, digits: usize) -> Parse<u32> {
        let mut code = 0u32;
        for _ in 0..digits {
            let d = self.next()?.to_digit(16).ok_or(Check::Bad)?;
            code = code << 4 | d;
        }
        Ok(code)
    }

    /// The escapes that mean one character both inside and outside a class.
    fn shared_escape(&mut self, c: char) -> Parse<Option<u32>> {
        Ok(Some(match c {
            'x' => self.hex(2)?,
            'u' => self.hex(4)?,
            'U' => {
                let code = self.hex(8)?;
                ok(code <= 0x10_ffff)?;
                code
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

    /// After a backslash outside a class.
    fn escape(&mut self) -> Parse<(Last, Width)> {
        let c = self.next()?;
        if matches!(c, 'A' | 'Z' | 'b' | 'B') {
            return Ok((Last::Anchor, Width::default()));
        }
        let one = Ok((Last::Item, ONE));
        if matches!(c, 'd' | 'D' | 's' | 'S' | 'w' | 'W') || self.shared_escape(c)?.is_some() {
            return one;
        }
        if c == '0' {
            for _ in 0..2 {
                self.at += usize::from(octal(self.now()).is_some());
            }
            return one;
        }
        if c.is_ascii_digit() {
            let mut n = digit(c);
            if let Some(e) = self.now().filter(char::is_ascii_digit) {
                self.at += 1;
                if octal(Some(c)).is_some()
                    && octal(Some(e)).is_some()
                    && octal(self.now()).is_some()
                {
                    self.at += 1;
                    ok(c <= '3')?;
                    return one;
                }
                n = n * 10 + digit(e);
            }
            return Ok((Last::Item, self.refer(n)?));
        }
        ok(!c.is_ascii_alphabetic())?;
        one
    }

    /// The width of group `n`, which must be closed and outside the current look-behind.
    fn refer(&self, n: usize) -> Parse<Width> {
        let group = n.checked_sub(1).and_then(|i| self.groups.get(i)).ok_or(Check::Bad)?;
        ok(group.closed && self.behind.is_none_or(|first| n < first))?;
        Ok(group.width)
    }

    /// One member of a class: its character, or `None` for a category such as `\d`.
    fn class_member(&mut self, c: char) -> Parse<Option<u32>> {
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
        if let Some(code) = self.shared_escape(e)? {
            return Ok(Some(code));
        }
        if let Some(mut code) = octal(Some(e)) {
            for _ in 0..2 {
                if let Some(d) = octal(self.now()) {
                    code = code * 8 + d;
                    self.at += 1;
                }
            }
            ok(code <= 0o377)?;
            return Ok(Some(code));
        }
        ok(!e.is_ascii_alphanumeric())?;
        Ok(Some(e.into()))
    }

    /// The rest of a `[...]`.
    fn class(&mut self) -> Parse<()> {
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
            ok(matches!((from, to), (Some(from), Some(to)) if from <= to))?;
        }
    }

    /// Text up to `stop`, at least one character.
    fn until(&mut self, stop: char) -> Parse<String> {
        let mut text = String::new();
        loop {
            match self.next()? {
                c if c == stop => break,
                c => text.push(c),
            }
        }
        ok(!text.is_empty())?;
        Ok(text)
    }

    fn name(&mut self, stop: char) -> Parse<String> {
        let name = self.until(stop)?;
        ok(is_identifier(&name))?;
        Ok(name)
    }

    /// Number of the group with this name.
    fn named(&self, name: &str) -> Option<usize> {
        self.groups.iter().position(|g| g.name == name).map(|i| i + 1)
    }

    /// Everything after a `(`.
    fn group(&mut self, verbose: bool, depth: u32) -> Parse<Got> {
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
                    let n = self.named(&name).ok_or(Check::Bad)?;
                    self.refer(n).map(Got::Item)
                }
                _ => Err(Check::Bad),
            },
            '#' => {
                while self.next()? != ')' {}
                Ok(Got::Comment)
            }
            '=' | '!' => self.look(false, verbose, depth),
            '<' => {
                let c = self.next()?;
                ok(c == '=' || c == '!')?;
                self.look(true, verbose, depth)
            }
            '(' => self.conditional(verbose, depth),
            ':' | '>' => self.inside(verbose, depth).map(Got::Item),
            c => self.flags(c, verbose, depth),
        }
    }

    /// Alternatives up to the closing parenthesis.
    fn inside(&mut self, verbose: bool, depth: u32) -> Parse<Width> {
        let width = self.alternatives(verbose, depth + 1)?;
        ok(self.eat(')'))?;
        Ok(width)
    }

    fn capture(&mut self, name: String, verbose: bool, depth: u32) -> Parse<Got> {
        ok(name.is_empty() || self.named(&name).is_none())?;
        let index = self.groups.len();
        self.groups.push(Group { name, width: Width::default(), closed: false });
        let width = self.inside(verbose, depth)?;
        if let Some(group) = self.groups.get_mut(index) {
            (group.width, group.closed) = (width, true);
        }
        Ok(Got::Item(width))
    }

    fn look(&mut self, back: bool, verbose: bool, depth: u32) -> Parse<Got> {
        let outer = self.behind;
        if back && outer.is_none() {
            self.behind = Some(self.groups.len() + 1);
        }
        let width = self.inside(verbose, depth)?;
        self.behind = outer;
        ok(!back || width.lo == width.hi)?;
        Ok(Got::Item(Width::default()))
    }

    /// `(?(1)yes|no)`
    fn conditional(&mut self, verbose: bool, depth: u32) -> Parse<Got> {
        ok(depth < DEEPEST)?;
        let name = self.until(')')?;
        let n = if name.bytes().all(|c| c.is_ascii_digit()) {
            let n = name.parse().unwrap_or(usize::MAX);
            self.asked = self.asked.max(n);
            n
        } else {
            ok(is_identifier(&name))?;
            self.named(&name).ok_or(Check::Bad)?
        };
        ok(n > 0)?;
        if self.behind.is_some() {
            self.refer(n)?;
        }
        let yes = self.sequence(verbose, depth + 1, false)?;
        let no = if self.eat('|') {
            let no = self.sequence(verbose, depth + 1, false)?;
            ok(self.now() != Some('|'))?;
            no
        } else {
            Width::default()
        };
        ok(self.eat(')'))?;
        Ok(Got::Item(yes.or(no)))
    }

    /// `(?i)`, `(?i:...)`, `(?i-x:...)`. `c` is the character after the `?`.
    fn flags(&mut self, mut c: char, verbose: bool, depth: u32) -> Parse<Got> {
        let (mut on, mut off) = (0, 0);
        ok(c != ')')?;
        while !matches!(c, ')' | '-' | ':') {
            on |= flag(c)?;
            // ASCII and Unicode rules exclude each other.
            ok(on & 17 != 17)?;
            c = self.next()?;
        }
        if c == ')' {
            self.verbose |= on & 32 != 0;
            return Ok(Got::Flags);
        }
        if c == '-' {
            c = self.next()?;
            ok(c != ':')?;
            while c != ':' {
                let bit = flag(c)?;
                ok(bit & 17 == 0)?;
                off |= bit;
                c = self.next()?;
            }
        }
        ok(on & off == 0)?;
        self.inside((verbose || on & 32 != 0) && off & 32 == 0, depth).map(Got::Item)
    }
}

/// What a `(` turned out to begin.
enum Got {
    Item(Width),
    Comment,
    /// Flags for the whole pattern.
    Flags,
}

/// `L` is never allowed on text.
fn flag(c: char) -> Parse<u32> {
    "aimsux".find(c).map(|bit| 1 << bit).ok_or(Check::Bad)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        for good in [
            "",
            "^a+$",
            "[]a-z^-]",
            "a{,3}",
            "a{",
            "{}",
            "x{2}{",
            r"(?P<n>a)(?P=n)\1",
            "(?i)a",
            "(?x) a # b",
            "(?<=ab|cd)e",
            "(a)(?(1)b|c)",
            r"\101\x41\u0041",
            "a(?#c)*",
            "a*+",
            "(?s-i:.)",
            r"[\w.-]",
            "é",
        ] {
            assert_eq!(check(good), Check::Fine, "{good}");
        }
        for bad in [
            "(",
            ")",
            "*",
            "a**",
            "[",
            "[z-a]",
            r"[\w-a]",
            r"\1",
            r"(a\1)",
            "(?<=a+)b",
            "a(?i)b",
            r"\q",
            "a{3,2}",
            "(?P<1>a)",
            "(?(2)a)(b)",
            "(?L)a",
            r"\400",
            "^*",
            "(?P<a>)(?P<a>)",
            r"\p{L}",
        ] {
            assert_eq!(check(bad), Check::Bad, "{bad}");
        }
        assert_eq!(check("a{4294967295}"), Check::TooManyRepeats);
        assert_eq!(check(&"(".repeat(100_000)), Check::Bad);
    }
}
