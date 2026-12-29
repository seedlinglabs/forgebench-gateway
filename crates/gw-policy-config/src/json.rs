//! A JSON reader that accepts and refuses exactly what Python's `json.loads` does.
//!
//! Private to configuration files. Request bodies use `gw-json`. Python is more lenient than the
//! standard in two ways that matter here: it reads `NaN` and `Infinity`, and it keeps unpaired
//! surrogate escapes. Error positions count characters, as Python's do.

/// Deeper input is refused. No valid configuration nests more than six levels.
const MAX_DEPTH: usize = 900;
/// Python refuses to convert longer integers.
const MAX_DIGITS: usize = 4300;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum JsonError {
    Syntax {
        line: usize,
        column: usize,
    },
    /// The same member twice in one object.
    Duplicate,
    LongNumber,
    TooDeep,
}

/// A Python `str`. `valid` is false if it holds an unpaired surrogate, which `text` then spells
/// out. Such a string equals no string that Rust can hold.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct Text {
    pub text: String,
    pub valid: bool,
}

impl Text {
    /// The string, unless Rust can't represent it.
    pub fn get(&self) -> Option<&str> {
        self.valid.then_some(self.text.as_str())
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Int {
    Small(i128),
    /// Outside `i128`. True if positive.
    Huge(bool),
}

#[derive(Clone, PartialEq, Debug)]
pub(crate) enum Json {
    Null,
    Bool(bool),
    Int(Int),
    Float(f64),
    Str(Text),
    Array(Vec<Json>),
    Object(Vec<(Text, Json)>),
}

impl Json {
    /// A string that Rust can represent.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(text) => text.get(),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&[(Text, Json)]> {
        match self {
            Json::Object(members) => Some(members),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Json]> {
        match self {
            Json::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(value) => Some(*value),
            _ => None,
        }
    }
}

/// The value of one member.
pub(crate) fn member<'a>(members: &'a [(Text, Json)], name: &str) -> Option<&'a Json> {
    members.iter().find(|(key, _)| key.get() == Some(name)).map(|(_, value)| value)
}

/// True if every member name is in `allowed`.
pub(crate) fn only(members: &[(Text, Json)], allowed: &[&str]) -> bool {
    members.iter().all(|(key, _)| key.get().is_some_and(|key| allowed.contains(&key)))
}

/// `constants` permits `NaN`, `Infinity` and `-Infinity`.
pub(crate) fn parse(text: &str, constants: bool) -> Result<Json, JsonError> {
    let chars: Vec<char> = text.chars().collect();
    let mut parser = Parser { chars: &chars, at: 0, depth: 0, constants };
    if parser.peek() == Some('\u{feff}') {
        return Err(parser.error(0));
    }
    parser.space();
    let value = parser.value()?;
    parser.space();
    if parser.at != chars.len() {
        return Err(parser.error(parser.at));
    }
    Ok(value)
}

struct Parser<'a> {
    chars: &'a [char],
    at: usize,
    depth: usize,
    constants: bool,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn error(&self, at: usize) -> JsonError {
        let before = self.chars.get(..at).unwrap_or(self.chars);
        let line = 1 + before.iter().filter(|&&c| c == '\n').count();
        let column = 1 + before.iter().rev().take_while(|&&c| c != '\n').count();
        JsonError::Syntax { line, column }
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r')) {
            self.at += 1;
        }
    }

    fn literal(&mut self, word: &str) -> bool {
        let found = word
            .chars()
            .enumerate()
            .all(|(offset, c)| self.chars.get(self.at + offset) == Some(&c));
        if found {
            self.at += word.len();
        }
        found
    }

    fn value(&mut self) -> Result<Json, JsonError> {
        let start = self.at;
        match self.peek() {
            Some('"') => {
                self.at += 1;
                Ok(Json::Str(self.string()?))
            }
            Some('{') => self.nested(Self::object),
            Some('[') => self.nested(Self::array),
            Some('n') if self.literal("null") => Ok(Json::Null),
            Some('t') if self.literal("true") => Ok(Json::Bool(true)),
            Some('f') if self.literal("false") => Ok(Json::Bool(false)),
            Some('N') if self.literal("NaN") => self.constant(start, f64::NAN),
            Some('I') if self.literal("Infinity") => self.constant(start, f64::INFINITY),
            Some('-') if self.literal("-Infinity") => self.constant(start, f64::NEG_INFINITY),
            Some('-' | '0'..='9') => self.number(),
            _ => Err(self.error(start)),
        }
    }

    fn constant(&self, start: usize, value: f64) -> Result<Json, JsonError> {
        if self.constants { Ok(Json::Float(value)) } else { Err(self.error(start)) }
    }

    fn nested(
        &mut self,
        read: fn(&mut Self) -> Result<Json, JsonError>,
    ) -> Result<Json, JsonError> {
        if self.depth == MAX_DEPTH {
            return Err(JsonError::TooDeep);
        }
        self.depth += 1;
        self.at += 1;
        self.space();
        let value = read(self)?;
        self.depth -= 1;
        Ok(value)
    }

    fn array(&mut self) -> Result<Json, JsonError> {
        let mut items = Vec::new();
        if self.peek() != Some(']') {
            loop {
                items.push(self.value()?);
                if self.end_of_item(']')? {
                    break;
                }
            }
        }
        self.at += 1;
        Ok(Json::Array(items))
    }

    fn object(&mut self) -> Result<Json, JsonError> {
        let mut members: Vec<(Text, Json)> = Vec::new();
        if self.peek() != Some('}') {
            loop {
                if self.peek() != Some('"') {
                    return Err(self.error(self.at));
                }
                self.at += 1;
                let name = self.string()?;
                self.space();
                if self.peek() != Some(':') {
                    return Err(self.error(self.at));
                }
                self.at += 1;
                self.space();
                let value = self.value()?;
                members.push((name, value));
                if self.end_of_item('}')? {
                    break;
                }
            }
        }
        self.at += 1;
        // Python checks an object once it is complete, so an earlier syntax error wins.
        let mut names = std::collections::HashSet::new();
        if members.iter().any(|(name, _)| !names.insert((name.text.as_str(), name.valid))) {
            return Err(JsonError::Duplicate);
        }
        Ok(Json::Object(members))
    }

    /// Skip a comma, or stop in front of `close`.
    fn end_of_item(&mut self, close: char) -> Result<bool, JsonError> {
        self.space();
        match self.peek() {
            Some(c) if c == close => Ok(true),
            Some(',') => {
                self.at += 1;
                self.space();
                Ok(false)
            }
            _ => Err(self.error(self.at)),
        }
    }

    fn number(&mut self) -> Result<Json, JsonError> {
        let start = self.at;
        if self.peek() == Some('-') {
            self.at += 1;
        }
        let digits = self.at;
        match self.peek() {
            Some('0') => self.at += 1,
            Some('1'..='9') => self.digits(),
            _ => return Err(self.error(start)),
        }
        let count = self.at - digits;
        let mut float = false;
        if self.peek() == Some('.') && self.digit_at(self.at + 1) {
            self.at += 1;
            self.digits();
            float = true;
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            let sign = usize::from(matches!(self.chars.get(self.at + 1), Some('+' | '-')));
            if self.digit_at(self.at + 1 + sign) {
                self.at += 1 + sign;
                self.digits();
                float = true;
            }
        }
        let text: String = self.chars.get(start..self.at).unwrap_or_default().iter().collect();
        if float {
            // The grammar above is a subset of what Rust parses. Overflow gives infinity, as in Python.
            return text.parse().map(Json::Float).map_err(|_| self.error(start));
        }
        if count > MAX_DIGITS {
            return Err(JsonError::LongNumber);
        }
        Ok(Json::Int(match text.parse() {
            Ok(value) => Int::Small(value),
            Err(_) => Int::Huge(!text.starts_with('-')),
        }))
    }

    fn digits(&mut self) {
        while self.digit_at(self.at) {
            self.at += 1;
        }
    }

    fn digit_at(&self, at: usize) -> bool {
        self.chars.get(at).is_some_and(char::is_ascii_digit)
    }

    /// The rest of a string whose opening quote was just read.
    fn string(&mut self) -> Result<Text, JsonError> {
        let begin = self.at - 1;
        let mut out = Text { text: String::new(), valid: true };
        loop {
            let Some(c) = self.peek() else { return Err(self.error(begin)) };
            match c {
                '"' => {
                    self.at += 1;
                    return Ok(out);
                }
                '\\' => self.escape(begin, &mut out)?,
                '\0'..='\x1f' => return Err(self.error(self.at)),
                _ => {
                    out.text.push(c);
                    self.at += 1;
                }
            }
        }
    }

    fn escape(&mut self, begin: usize, out: &mut Text) -> Result<(), JsonError> {
        let backslash = self.at;
        self.at += 2;
        let plain = match self.chars.get(backslash + 1) {
            None => return Err(self.error(begin)),
            Some('u') => return self.unicode(backslash + 1, out),
            Some(&c @ ('"' | '\\' | '/')) => c,
            Some('b') => '\x08',
            Some('f') => '\x0c',
            Some('n') => '\n',
            Some('r') => '\r',
            Some('t') => '\t',
            Some(_) => return Err(self.error(backslash)),
        };
        out.text.push(plain);
        Ok(())
    }

    /// `u` is the position of the letter after the backslash.
    fn unicode(&mut self, u: usize, out: &mut Text) -> Result<(), JsonError> {
        // Python wants at least one more character, the closing quote.
        if u + 5 >= self.chars.len() {
            return Err(self.error(u));
        }
        let first = self.hex(u + 1).ok_or_else(|| self.error(u))?;
        self.at = u + 5;
        let mut code = first;
        if (0xD800..0xDC00).contains(&first)
            && u + 11 < self.chars.len()
            && self.chars.get(u + 5) == Some(&'\\')
            && self.chars.get(u + 6) == Some(&'u')
        {
            let second = self.hex(u + 7).ok_or_else(|| self.error(u + 6))?;
            if (0xDC00..0xE000).contains(&second) {
                code = 0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00);
                self.at = u + 11;
            }
        }
        match char::from_u32(code) {
            Some(c) => out.text.push(c),
            None => {
                out.valid = false;
                out.text.push_str(&format!("\u{fffd}{code:04x}"));
            }
        }
        Ok(())
    }

    fn hex(&self, at: usize) -> Option<u32> {
        self.chars
            .get(at..at + 4)?
            .iter()
            .try_fold(0, |value, c| Some(value * 16 + c.to_digit(16)?))
    }
}
