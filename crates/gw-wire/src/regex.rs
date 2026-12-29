//! Whether Python's `re.compile` accepts a pattern.
//!
//! Providers refuse tool schemas with patterns they can't compile, so the gateway drops a `pattern`
//! that Python can't compile either. This follows `re/_parser.py` of Python 3.12 closely, token
//! by token, but keeps only what decides about validity: the kind and the width of each item.

/// Why `re.compile` raises.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Bad {
    /// `re.error`: not a pattern.
    Pattern,
    /// Another exception, such as a repetition count that is too large.
    Other,
}

type Parse<T> = Result<T, Bad>;

const MAX_REPEAT: u128 = u32::MAX as u128;
const MAX_WIDTH: u128 = 1 << 64;
const MAX_GROUPS: usize = 1_073_741_823;
/// Python runs out of stack at about this depth.
const MAX_NESTING: usize = 400;

const TEMPLATE: u32 = 1;
const VERBOSE: u32 = 64;
const ASCII: u32 = 256;
const UNICODE: u32 = 32;
const TYPE_FLAGS: u32 = ASCII | UNICODE | 4;
const GLOBAL_FLAGS: u32 = TEMPLATE | 128;

fn flag(c: char) -> Option<u32> {
    Some(match c {
        'i' => 2,
        'L' => 4,
        'm' => 8,
        's' => 16,
        'x' => VERBOSE,
        'a' => ASCII,
        't' => TEMPLATE,
        'u' => UNICODE,
        _ => return None,
    })
}

/// A character, or a backslash and the character after it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Token {
    c: char,
    escaped: Option<char>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    At,
    Repeat,
    Other,
}

#[derive(Clone, Copy)]
struct Item {
    kind: Kind,
    low: u128,
    high: u128,
}

const UNIT: Item = Item { kind: Kind::Other, low: 1, high: 1 };
const AT: Item = Item { kind: Kind::At, low: 0, high: 0 };

type Width = (u128, u128);

fn width(items: &[Item]) -> Width {
    let sum = |f: fn(&Item) -> u128| {
        items.iter().fold(0u128, |all, item| all.saturating_add(f(item))).min(MAX_WIDTH)
    };
    (sum(|i| i.low), sum(|i| i.high))
}

/// One escape: a literal with its code point, a class such as `\d`, or an anchor.
enum Escape {
    Literal(u32),
    Class,
    At,
    Group(usize),
}

struct Parser {
    text: Vec<char>,
    index: usize,
    next: Option<Token>,
    flags: u32,
    /// `None` while a group is open. Entry 0 is the whole pattern.
    widths: Vec<Option<Width>>,
    names: Vec<(String, usize)>,
    /// The largest group that a condition names by number.
    condition: usize,
    look_behind: Option<usize>,
    /// A look-behind has no fixed width. Python notices after parsing.
    loose: bool,
    repeats: bool,
    named: bool,
}

/// The answer for one pattern.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Verdict {
    /// Whether `re.compile` accepts it.
    pub result: Result<(), Bad>,
    /// It holds `\\N{NAME}`. This crate doesn't know all names, so it only checks the characters.
    pub names_a_character: bool,
}

/// Judge a pattern without compiling it.
pub fn check(pattern: &str) -> Verdict {
    let mut p = Parser {
        text: pattern.chars().collect(),
        index: 0,
        next: None,
        flags: 0,
        widths: vec![None],
        names: Vec::new(),
        condition: 0,
        look_behind: None,
        loose: false,
        repeats: false,
        named: false,
    };
    let result = p.whole();
    Verdict { result, names_a_character: p.named }
}

impl Parser {
    fn whole(&mut self) -> Parse<()> {
        self.advance()?;
        self.alternatives(false, 0)?;
        if self.flags & ASCII != 0 && self.flags & UNICODE != 0 {
            return Err(Bad::Other);
        }
        let template = self.flags & TEMPLATE != 0 && self.repeats;
        if self.next.is_some() || self.condition >= self.widths.len() || self.loose || template {
            return Err(Bad::Pattern);
        }
        Ok(())
    }

    fn advance(&mut self) -> Parse<()> {
        let Some(&c) = self.text.get(self.index) else {
            self.next = None;
            return Ok(());
        };
        let mut escaped = None;
        if c == '\\' {
            self.index += 1;
            escaped = Some(*self.text.get(self.index).ok_or(Bad::Pattern)?);
        }
        self.index += 1;
        self.next = Some(Token { c, escaped });
        Ok(())
    }

    /// The next token if it is an unescaped character.
    fn plain(&self) -> Option<char> {
        self.next.filter(|t| t.escaped.is_none()).map(|t| t.c)
    }

    fn accept(&mut self, c: char) -> Parse<bool> {
        let found = self.plain() == Some(c);
        if found {
            self.advance()?;
        }
        Ok(found)
    }

    fn get(&mut self) -> Parse<Option<Token>> {
        let this = self.next;
        self.advance()?;
        Ok(this)
    }

    /// A character where the end of the pattern is an error. An escape is no option letter.
    fn option(&mut self) -> Parse<char> {
        let token = self.get()?.ok_or(Bad::Pattern)?;
        if token.escaped.is_some() { Err(Bad::Pattern) } else { Ok(token.c) }
    }

    fn take(&mut self, most: usize, radix: u32) -> Parse<(usize, u32)> {
        let (mut count, mut value) = (0, 0u32);
        while count < most
            && let Some(digit) = self.plain().and_then(|c| c.to_digit(radix))
        {
            value = value.wrapping_mul(radix).wrapping_add(digit);
            count += 1;
            self.advance()?;
        }
        Ok((count, value))
    }

    fn until(&mut self, end: char) -> Parse<String> {
        let mut name = String::new();
        loop {
            let token = self.get()?.ok_or(Bad::Pattern)?;
            if token == (Token { c: end, escaped: None }) {
                return if name.is_empty() { Err(Bad::Pattern) } else { Ok(name) };
            }
            name.push(token.c);
            name.extend(token.escaped);
        }
    }

    fn group_name(&mut self, end: char) -> Parse<String> {
        let name = self.until(end)?;
        if is_identifier(&name) { Ok(name) } else { Err(Bad::Pattern) }
    }

    fn known(&self, name: &str) -> Parse<usize> {
        self.names.iter().find(|(n, _)| n == name).map(|(_, g)| *g).ok_or(Bad::Pattern)
    }

    fn closed(&self, group: usize) -> Parse<Width> {
        self.widths.get(group).copied().flatten().ok_or(Bad::Pattern)
    }

    fn check_look_behind(&self, group: usize) -> Parse<()> {
        let Some(limit) = self.look_behind else { return Ok(()) };
        self.closed(group)?;
        if group >= limit { Err(Bad::Pattern) } else { Ok(()) }
    }

    /// What follows a backslash. `c` is the escaped character.
    fn escape(&mut self, c: char, in_set: bool) -> Parse<Escape> {
        let digits = |p: &mut Self, count| match p.take(count, 16)? {
            (n, value) if n == count && value <= 0x10_FFFF => Ok(Escape::Literal(value)),
            _ => Err(Bad::Pattern),
        };
        let literal = |value: u32| Ok(Escape::Literal(value));
        match c {
            'd' | 'D' | 's' | 'S' | 'w' | 'W' => Ok(Escape::Class),
            'b' if in_set => literal(8),
            'A' | 'b' | 'B' | 'Z' if !in_set => Ok(Escape::At),
            'a' => literal(7),
            'f' => literal(12),
            'n' => literal(10),
            'r' => literal(13),
            't' => literal(9),
            'v' => literal(11),
            'x' => digits(self, 2),
            'u' => digits(self, 4),
            'U' => digits(self, 8),
            'N' => {
                if !self.accept('{')? {
                    return Err(Bad::Pattern);
                }
                let name = self.until('}')?;
                self.named = true;
                if name.chars().all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == '-') {
                    literal(0xfffd)
                } else {
                    Err(Bad::Pattern)
                }
            }
            '0'..='7' if in_set => {
                let first = c.to_digit(8).unwrap_or_default();
                let (n, rest) = self.take(2, 8)?;
                let value = (0..n).fold(first, |v, _| v * 8) + rest;
                if value > 0o377 { Err(Bad::Pattern) } else { literal(value) }
            }
            '0' => {
                let (_, value) = self.take(2, 8)?;
                literal(value)
            }
            '1'..='9' if !in_set => self.reference(c),
            _ if c.is_ascii_alphanumeric() => Err(Bad::Pattern),
            _ => literal(u32::from(c)),
        }
    }

    /// `\12` is a group, `\123` an octal number.
    fn reference(&mut self, first: char) -> Parse<Escape> {
        let digit = |c: char| c.to_digit(10).unwrap_or_default();
        let mut group = digit(first) as usize;
        if let Some(second) = self.plain().filter(char::is_ascii_digit) {
            self.advance()?;
            let octal = |c: char| c.is_digit(8);
            if octal(first)
                && octal(second)
                && let Some(third) = self.plain().filter(|c| octal(*c))
            {
                self.advance()?;
                let value = digit(first) * 64 + digit(second) * 8 + digit(third);
                return if value > 0o377 { Err(Bad::Pattern) } else { Ok(Escape::Literal(value)) };
            }
            group = group * 10 + digit(second) as usize;
        }
        self.closed(group)?;
        self.check_look_behind(group)?;
        Ok(Escape::Group(group))
    }

    fn alternatives(&mut self, mut verbose: bool, nested: usize) -> Parse<Width> {
        if nested > MAX_NESTING {
            return Err(Bad::Pattern);
        }
        let mut all: Option<Width> = None;
        loop {
            let (low, high) =
                width(&self.sequence(verbose, nested + 1, nested == 0 && all.is_none())?);
            all = Some(all.map_or((low, high), |(l, h)| (l.min(low), h.max(high))));
            if !self.accept('|')? {
                return Ok(all.unwrap_or_default());
            }
            if nested == 0 {
                verbose = self.flags & VERBOSE != 0;
            }
        }
    }

    fn sequence(&mut self, mut verbose: bool, nested: usize, first: bool) -> Parse<Vec<Item>> {
        let mut items: Vec<Item> = Vec::new();
        while let Some(this) = self.next {
            if matches!(this, Token { c: '|' | ')', escaped: None }) {
                break;
            }
            self.advance()?;
            if let Some(c) = this.escaped {
                // An escaped space is no space, even in verbose mode.
                items.push(match self.escape(c, false)? {
                    Escape::Literal(_) | Escape::Class => UNIT,
                    Escape::At => AT,
                    Escape::Group(group) => {
                        let (low, high) = self.closed(group)?;
                        Item { kind: Kind::Other, low, high }
                    }
                });
                continue;
            }
            match this.c {
                ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}' if verbose => {}
                '#' if verbose => {
                    while self.get()?.is_some_and(|t| t != Token { c: '\n', escaped: None }) {}
                }
                '[' => {
                    self.set()?;
                    items.push(UNIT);
                }
                '*' | '+' | '?' | '{' => self.repeat(this.c, &mut items)?,
                '^' | '$' => items.push(AT),
                '(' => {
                    let start = first && items.is_empty();
                    if let Some(item) = self.group(&mut verbose, nested, start)? {
                        items.push(item);
                    }
                }
                _ => items.push(UNIT),
            }
        }
        Ok(items)
    }

    fn set(&mut self) -> Parse<()> {
        self.accept('^')?;
        let mut empty = true;
        loop {
            let this = self.get()?.ok_or(Bad::Pattern)?;
            if this == (Token { c: ']', escaped: None }) && !empty {
                return Ok(());
            }
            let low = self.member(this)?;
            empty = false;
            if self.accept('-')? {
                let that = self.get()?.ok_or(Bad::Pattern)?;
                if that == (Token { c: ']', escaped: None }) {
                    return Ok(());
                }
                match (low, self.member(that)?) {
                    (Some(low), Some(high)) if low <= high => {}
                    _ => return Err(Bad::Pattern),
                }
            }
        }
    }

    /// The code point of one member of a set. `None` for a class.
    fn member(&mut self, token: Token) -> Parse<Option<u32>> {
        let Some(c) = token.escaped else { return Ok(Some(u32::from(token.c))) };
        Ok(match self.escape(c, true)? {
            Escape::Literal(code) => Some(code),
            _ => None,
        })
    }

    fn count(&mut self) -> Parse<Option<u128>> {
        let mut value: Option<u128> = None;
        while let Some(digit) = self.plain().and_then(|c| c.to_digit(10)) {
            value = Some(value.unwrap_or(0).saturating_mul(10).saturating_add(u128::from(digit)));
            self.advance()?;
        }
        Ok(value)
    }

    fn repeat(&mut self, this: char, items: &mut Vec<Item>) -> Parse<()> {
        let (mut min, mut max) = match this {
            '?' => (0, 1),
            '+' => (1, MAX_REPEAT),
            _ => (0, MAX_REPEAT),
        };
        if this == '{' {
            if self.plain() == Some('}') {
                items.push(UNIT);
                return Ok(());
            }
            // Where the text after the brace starts.
            let here = self.index - self.next.map_or(0, |t| 1 + usize::from(t.escaped.is_some()));
            let low = self.count()?;
            let high = if self.accept(',')? { self.count()? } else { low };
            if !self.accept('}')? {
                items.push(UNIT);
                self.index = here;
                return self.advance();
            }
            if low.is_some_and(|n| n >= MAX_REPEAT) {
                return Err(Bad::Other);
            }
            min = low.unwrap_or(min);
            if let Some(high) = high {
                if high >= MAX_REPEAT {
                    return Err(Bad::Other);
                }
                if high < min {
                    return Err(Bad::Pattern);
                }
                max = high;
            }
        }
        self.repeats = true;
        let item = items.last_mut().filter(|i| i.kind == Kind::Other).ok_or(Bad::Pattern)?;
        let high = if max == MAX_REPEAT && item.high > 0 {
            MAX_WIDTH
        } else {
            item.high.saturating_mul(max)
        };
        *item = Item { kind: Kind::Repeat, low: item.low.saturating_mul(min), high };
        if !self.accept('?')? {
            self.accept('+')?;
        }
        Ok(())
    }

    fn close(&mut self) -> Parse<()> {
        if self.accept(')')? { Ok(()) } else { Err(Bad::Pattern) }
    }

    /// Everything after an opening bracket. `None` if it adds no item.
    fn group(&mut self, verbose: &mut bool, nested: usize, first: bool) -> Parse<Option<Item>> {
        let item = |(low, high): Width| Some(Item { kind: Kind::Other, low, high });
        let (mut name, mut capture, mut inner) = (None, true, *verbose);
        if self.accept('?')? {
            match self.option()? {
                'P' => {
                    if self.accept('<')? {
                        name = Some(self.group_name('>')?);
                    } else if self.accept('=')? {
                        let name = self.group_name(')')?;
                        let group = self.known(&name)?;
                        let width = self.closed(group)?;
                        self.check_look_behind(group)?;
                        return Ok(item(width));
                    } else {
                        return Err(Bad::Pattern);
                    }
                }
                ':' | '>' => capture = false,
                '#' => loop {
                    let token = self.next.ok_or(Bad::Pattern)?;
                    self.advance()?;
                    if token == (Token { c: ')', escaped: None }) {
                        return Ok(None);
                    }
                },
                c @ ('=' | '!' | '<') => {
                    self.look(c == '<', *verbose, nested)?;
                    return Ok(item((0, 0)));
                }
                '(' => return self.condition(*verbose, nested).map(item),
                c => {
                    let Some((on, off)) = self.options(c)? else {
                        if !first {
                            return Err(Bad::Pattern);
                        }
                        *verbose = self.flags & VERBOSE != 0;
                        return Ok(None);
                    };
                    capture = false;
                    inner = (inner || on & VERBOSE != 0) && off & VERBOSE == 0;
                }
            }
        }
        let mut group = None;
        if capture {
            let number = self.widths.len();
            self.widths.push(None);
            if number + 1 > MAX_GROUPS {
                return Err(Bad::Pattern);
            }
            if let Some(name) = name {
                if self.known(&name).is_ok() {
                    return Err(Bad::Pattern);
                }
                self.names.push((name, number));
            }
            group = Some(number);
        }
        let width = self.alternatives(inner, nested + 1)?;
        self.close()?;
        if let Some(slot) = group.and_then(|g| self.widths.get_mut(g)) {
            *slot = Some(width);
        }
        Ok(item(width))
    }

    fn look(&mut self, behind: bool, verbose: bool, nested: usize) -> Parse<()> {
        let outer = self.look_behind;
        if behind {
            if !matches!(self.option()?, '=' | '!') {
                return Err(Bad::Pattern);
            }
            self.look_behind = outer.or(Some(self.widths.len()));
        }
        let (low, high) = self.alternatives(verbose, nested + 1)?;
        if behind {
            self.look_behind = outer;
            self.loose |= low != high || low > MAX_REPEAT;
        }
        self.close()
    }

    /// `(?(1)yes|no)`
    fn condition(&mut self, verbose: bool, nested: usize) -> Parse<Width> {
        if nested > MAX_NESTING {
            return Err(Bad::Pattern);
        }
        let name = self.until(')')?;
        let group = if name.bytes().all(|b| b.is_ascii_digit()) {
            let number = name.parse().unwrap_or(usize::MAX);
            if number == 0 || number >= MAX_GROUPS {
                return Err(Bad::Pattern);
            }
            self.condition = self.condition.max(number);
            number
        } else if is_identifier(&name) {
            self.known(&name)?
        } else {
            return Err(Bad::Pattern);
        };
        self.check_look_behind(group)?;
        let (mut low, mut high) = width(&self.sequence(verbose, nested + 1, false)?);
        if self.accept('|')? {
            let (l, h) = width(&self.sequence(verbose, nested + 1, false)?);
            (low, high) = (low.min(l), high.max(h));
            if self.plain() == Some('|') {
                return Err(Bad::Pattern);
            }
        } else {
            low = 0;
        }
        self.close()?;
        Ok((low, high))
    }

    /// Inline flags. `None` if they apply to the whole pattern.
    fn options(&mut self, first: char) -> Parse<Option<(u32, u32)>> {
        let (mut on, mut off, mut c) = (0, 0, first);
        if c != '-' {
            loop {
                let flag = flag(c).filter(|_| c != 'L').ok_or(Bad::Pattern)?;
                on |= flag;
                if flag & TYPE_FLAGS != 0 && on & TYPE_FLAGS != flag {
                    return Err(Bad::Pattern);
                }
                c = self.option()?;
                if matches!(c, ')' | '-' | ':') {
                    break;
                }
            }
        }
        if c == ')' {
            self.flags |= on;
            return Ok(None);
        }
        if on & GLOBAL_FLAGS != 0 {
            return Err(Bad::Pattern);
        }
        if c == '-' {
            c = self.option()?;
            loop {
                let flag = flag(c).filter(|f| f & TYPE_FLAGS == 0).ok_or(Bad::Pattern)?;
                off |= flag;
                c = self.option()?;
                if c == ':' {
                    break;
                }
            }
        }
        if off & GLOBAL_FLAGS != 0 || on & off != 0 {
            return Err(Bad::Pattern);
        }
        Ok(Some((on, off)))
    }
}

/// Python's `str.isidentifier`.
fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c == '_' || unicode_ident::is_xid_start(c))
        && chars.all(unicode_ident::is_xid_continue)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_and_refuses_like_python() {
        for good in [
            "",
            "^[a-z]+$",
            r"\d{3}-\d{4}",
            r"(?P<n>a)(?P=n)",
            "(?i)a",
            "(?i:a)b",
            "a{,3}",
            "a{x}",
            "[]a]",
            "[^]-]",
            r"(a)\1",
            "(?<=ab)c",
            "(?<!a|b)c",
            "(a)?(?(1)b|c)",
            "x*+",
            "(?>a)",
            r"\x41\u0041\101",
            "(?x) a # b\n c",
            "(?#note)a",
            r"[\w-]",
            "(?=a)*",
            "{",
            "a{1",
            r"\/",
        ] {
            assert_eq!(check(good).result, Ok(()), "{good}");
        }
        for bad in [
            "(",
            ")",
            "[",
            "[]",
            "*",
            "a**",
            "a{2,1}",
            r"\",
            r"\q",
            r"\1",
            r"(\1)",
            "[z-a]",
            r"[\d-z]",
            "(?P<1>a)",
            "(?P<n>a)(?P<n>b)",
            "a(?i)b",
            "(?<=a+)b",
            "(?z)",
            "(?i",
            r"\x4",
            r"\400",
            "(?(1)a|b|c)",
            "(?(2)a)",
            "(?L)a",
            "(?i-i:a)",
            "^*",
            "(?<name>a)",
            r"\p{L}",
            r"\z",
            r"[\8]",
        ] {
            assert_eq!(check(bad).result, Err(Bad::Pattern), "{bad}");
        }
        assert_eq!(check("a{4294967295}").result, Err(Bad::Other));
        assert_eq!(check(&"(".repeat(100_000)).result, Err(Bad::Pattern));
    }
    #[test]
    fn odd_flags_names_and_characters() {
        for good in ["(?t)a", "(?P<\u{2118}>a)", "(?P<\u{2177}>a)(?P=\u{2177})"] {
            assert_eq!(check(good).result, Ok(()), "{good}");
        }
        assert_eq!(check("(?a)(?u)").result, Err(Bad::Other));
        let named = check(r"\N{BULLET}+");
        assert!(named.names_a_character && named.result.is_ok());
        let broken = check(r"\N{BULLET");
        assert!(!broken.names_a_character && broken.result == Err(Bad::Pattern));
    }
}
