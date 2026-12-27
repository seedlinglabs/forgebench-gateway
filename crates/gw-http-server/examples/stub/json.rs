//! One strict validating pass over a JSON text. It records byte ranges, never a tree.
use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::Range;

pub type Res<T> = Result<T, &'static str>;
pub const MAX_DEPTH: u32 = 512;

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
    /// Reject duplicate keys. Off for provider replies, where the last value wins.
    unique: bool,
    keys: Vec<Cow<'a, [u8]>>,
}

struct Text {
    range: Range<usize>,
    escaped: bool,
    decoded: u64,
}

/// Index of the first quote, backslash or control byte at or after `i`.
#[inline(always)]
fn special(b: &[u8], mut i: usize) -> usize {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: NEON is always present on aarch64 and every load stays within `b`.
    unsafe {
        use std::arch::aarch64::*;
        let (quote, slash, space) = (vdupq_n_u8(b'"'), vdupq_n_u8(b'\\'), vdupq_n_u8(0x20));
        while i + 16 <= b.len() {
            let v = vld1q_u8(b.as_ptr().add(i));
            let hit =
                vorrq_u8(vorrq_u8(vceqq_u8(v, quote), vceqq_u8(v, slash)), vcltq_u8(v, space));
            let bits = vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(
                vreinterpretq_u16_u8(hit),
            )));
            if bits != 0 {
                return i + (bits.trailing_zeros() / 4) as usize;
            }
            i += 16;
        }
    }
    #[cfg(target_arch = "x86_64")]
    // SAFETY: SSE2 is always present on x86_64 and every load stays within `b`.
    unsafe {
        use std::arch::x86_64::*;
        let (quote, slash, top) =
            (_mm_set1_epi8(b'"' as i8), _mm_set1_epi8(b'\\' as i8), _mm_set1_epi8(0x1f));
        while i + 16 <= b.len() {
            let v = _mm_loadu_si128(b.as_ptr().add(i) as *const __m128i);
            let hit = _mm_or_si128(
                _mm_or_si128(_mm_cmpeq_epi8(v, quote), _mm_cmpeq_epi8(v, slash)),
                _mm_cmpeq_epi8(_mm_min_epu8(v, top), v),
            );
            let bits = _mm_movemask_epi8(hit) as u32;
            if bits != 0 {
                return i + bits.trailing_zeros() as usize;
            }
            i += 16;
        }
    }
    while i < b.len() && b[i] != b'"' && b[i] != b'\\' && b[i] >= 0x20 {
        i += 1;
    }
    i
}

impl<'a> Parser<'a> {
    fn new(b: &'a [u8], unique: bool) -> Res<Self> {
        // Only strings may hold non-ASCII bytes, so one check of the whole text is enough.
        simdutf8::basic::from_utf8(b).map_err(|_| "invalid UTF-8")?;
        Ok(Self { b, i: 0, unique, keys: Vec::with_capacity(64) })
    }

    #[inline(always)]
    fn peek(&mut self) -> u8 {
        while let Some(&c) = self.b.get(self.i) {
            if !matches!(c, b' ' | b'\n' | b'\r' | b'\t') {
                return c;
            }
            self.i += 1;
        }
        0
    }

    fn end(&mut self) -> Res<()> {
        self.peek();
        if self.i == self.b.len() { Ok(()) } else { Err("trailing data") }
    }

    fn hex4(&mut self) -> Res<u32> {
        let digits = self.b.get(self.i..self.i + 4).ok_or("invalid escape")?;
        let mut v = 0;
        for &d in digits {
            v = v << 4 | (d as char).to_digit(16).ok_or("invalid escape")?;
        }
        self.i += 4;
        Ok(v)
    }

    #[inline]
    fn string(&mut self) -> Res<Text> {
        if self.b.get(self.i) != Some(&b'"') {
            return Err("expected a string");
        }
        let start = self.i + 1;
        let (mut from, mut decoded, mut escaped) = (start, 0u64, false);
        loop {
            let at = special(self.b, from);
            decoded += (at - from) as u64;
            match self.b.get(at) {
                Some(b'"') => {
                    self.i = at + 1;
                    return Ok(Text { range: start..at, escaped, decoded });
                }
                Some(b'\\') => {
                    escaped = true;
                    self.i = at + 2;
                    match self.b.get(at + 1) {
                        Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => {
                            decoded += 1
                        }
                        Some(b'u') => {
                            decoded += match self.hex4()? {
                                0..0x80 => 1,
                                0x80..0x800 => 2,
                                0xd800..0xdc00 => {
                                    if self.b.get(self.i..self.i + 2) != Some(b"\\u") {
                                        return Err("lone surrogate");
                                    }
                                    self.i += 2;
                                    if !(0xdc00..0xe000).contains(&self.hex4()?) {
                                        return Err("lone surrogate");
                                    }
                                    4
                                }
                                0xdc00..0xe000 => return Err("lone surrogate"),
                                _ => 3,
                            }
                        }
                        _ => return Err("invalid escape"),
                    }
                    from = self.i;
                }
                _ => return Err("invalid string"),
            }
        }
    }

    fn number(&mut self) -> Res<Range<usize>> {
        let start = self.i;
        let digits = |p: &mut Self| {
            let from = p.i;
            while p.b.get(p.i).is_some_and(u8::is_ascii_digit) {
                p.i += 1;
            }
            if p.i > from { Ok(()) } else { Err("invalid number") }
        };
        if self.b.get(self.i) == Some(&b'-') {
            self.i += 1;
        }
        if self.b.get(self.i) == Some(&b'0') {
            self.i += 1;
        } else {
            digits(self)?;
        }
        if self.b.get(self.i) == Some(&b'.') {
            self.i += 1;
            digits(self)?;
        }
        if matches!(self.b.get(self.i), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.b.get(self.i), Some(b'+' | b'-')) {
                self.i += 1;
            }
            digits(self)?;
        }
        Ok(start..self.i)
    }

    fn word(&mut self, word: &[u8]) -> Res<()> {
        if !self.b[self.i..].starts_with(word) {
            return Err("invalid value");
        }
        self.i += word.len();
        Ok(())
    }

    fn unescape(&self, t: &Text) -> Cow<'a, [u8]> {
        let raw = &self.b[t.range.clone()];
        if !t.escaped {
            return Cow::Borrowed(raw);
        }
        // Already validated. Keys and model names with escapes are rare and short.
        let quoted = &self.b[t.range.start - 1..t.range.end + 1];
        Cow::Owned(serde_json::from_slice::<String>(quoted).unwrap_or_default().into_bytes())
    }

    /// Visit each member. The callback must consume the value.
    #[inline]
    fn object(&mut self, depth: u32, mut f: impl FnMut(&mut Self, &[u8]) -> Res<()>) -> Res<()> {
        if depth > MAX_DEPTH {
            return Err("nested too deeply");
        }
        self.i += 1;
        if self.peek() == b'}' {
            self.i += 1;
            return Ok(());
        }
        let base = self.keys.len();
        let mut many: Option<HashSet<Cow<'a, [u8]>>> = None;
        loop {
            self.peek();
            let t = self.string()?;
            let key = self.unescape(&t);
            if self.peek() != b':' {
                return Err("expected a colon");
            }
            self.i += 1;
            self.peek();
            if self.unique {
                let fresh = match &mut many {
                    Some(set) => set.insert(key.clone()),
                    None => {
                        let fresh = !self.keys[base..].contains(&key);
                        if self.keys.len() - base == 24 {
                            let mut set: HashSet<_> = self.keys.drain(base..).collect();
                            set.insert(key.clone());
                            many = Some(set);
                        } else {
                            self.keys.push(key.clone());
                        }
                        fresh
                    }
                };
                if !fresh {
                    return Err("duplicate key");
                }
            }
            f(self, &key)?;
            match self.peek() {
                b',' => self.i += 1,
                b'}' => break,
                _ => return Err("expected a comma or closing brace"),
            }
        }
        self.i += 1;
        self.keys.truncate(base);
        Ok(())
    }

    /// Returns the number of elements.
    fn array(&mut self, depth: u32, text: &mut u64) -> Res<u64> {
        if depth > MAX_DEPTH {
            return Err("nested too deeply");
        }
        self.i += 1;
        if self.peek() == b']' {
            self.i += 1;
            return Ok(0);
        }
        let mut n = 0;
        loop {
            self.peek();
            self.value(depth + 1, text)?;
            n += 1;
            match self.peek() {
                b',' => self.i += 1,
                b']' => break,
                _ => return Err("expected a comma or closing bracket"),
            }
        }
        self.i += 1;
        Ok(n)
    }

    /// Check one value of any kind and add the decoded size of its string values.
    fn value(&mut self, depth: u32, text: &mut u64) -> Res<()> {
        match self.b.get(self.i) {
            Some(b'"') => *text += self.string()?.decoded,
            Some(b'{') => self.object(depth, |p, _| p.value(depth + 1, text))?,
            Some(b'[') => {
                self.array(depth, text)?;
            }
            Some(b't') => self.word(b"true")?,
            Some(b'f') => self.word(b"false")?,
            Some(b'n') => self.word(b"null")?,
            Some(b'-' | b'0'..=b'9') => {
                self.number()?;
            }
            _ => return Err("expected a value"),
        }
        Ok(())
    }

    fn skip(&mut self, depth: u32) -> Res<()> {
        self.value(depth, &mut 0)
    }

    fn at(&self) -> u8 {
        self.b.get(self.i).copied().unwrap_or(0)
    }

    /// A plain nonnegative integer, saturated. Any other value gives None.
    fn count(&mut self, depth: u32) -> Res<Option<u64>> {
        let start = self.i;
        self.skip(depth)?;
        let raw = &self.b[start..self.i];
        if !raw.iter().all(u8::is_ascii_digit) {
            return Ok(None);
        }
        Ok(Some(
            raw.iter().fold(0u64, |n, d| n.saturating_mul(10).saturating_add((d - b'0') as u64)),
        ))
    }
}

#[derive(Default)]
pub struct Request {
    /// Range of the whole value including quotes, and its decoded text.
    pub model: Option<(Range<usize>, String)>,
    pub stream: bool,
    pub asked_usage: bool,
    /// Bytes to replace so that a stream reports usage. Empty range means insert.
    pub usage_edit: Option<(Range<usize>, &'static str)>,
    pub max_output: Option<u64>,
    pub input: u64,
}

pub fn request(b: &[u8]) -> Res<Request> {
    let mut p = Parser::new(b, true)?;
    let mut out = Request::default();
    if p.peek() != b'{' {
        p.skip(1)?;
        p.end()?;
        return Ok(out);
    }
    let first = p.i + 1;
    let (mut text, mut messages) = (0u64, 0u64);
    let mut edit = Some((first..first, "\"stream_options\":{\"include_usage\":true},"));
    let mut options_ok = true;
    p.object(1, |p, key| {
        match key {
            b"model" if p.at() == b'"' => {
                let start = p.i;
                let t = p.string()?;
                let name =
                    String::from_utf8(p.unescape(&t).into_owned()).map_err(|_| "invalid UTF-8")?;
                out.model = Some((start..p.i, name));
            }
            b"stream" => match p.at() {
                b't' => {
                    p.word(b"true")?;
                    out.stream = true;
                }
                b'f' => p.word(b"false")?,
                b'n' => p.word(b"null")?,
                _ => return Err("stream must be a boolean"),
            },
            b"stream_options" => {
                let start = p.i;
                if p.at() != b'{' {
                    options_ok = p.at() == b'n';
                    p.skip(2)?;
                    edit = Some((start..p.i, "{\"include_usage\":true}"));
                    return Ok(());
                }
                let mut found = None;
                let mut empty = true;
                p.object(2, |p, key| {
                    empty = false;
                    let from = p.i;
                    let value = p.at();
                    p.skip(3)?;
                    if key == b"include_usage" {
                        found = Some((from..p.i, value));
                    }
                    Ok(())
                })?;
                edit = match found {
                    Some((_, b't')) => {
                        out.asked_usage = true;
                        None
                    }
                    Some((range, b'f' | b'n')) => Some((range, "true")),
                    Some(_) => {
                        options_ok = false;
                        None
                    }
                    None if empty => Some((start..p.i, "{\"include_usage\":true}")),
                    None => Some((start + 1..start + 1, "\"include_usage\":true,")),
                };
            }
            b"max_tokens" | b"max_completion_tokens" => {
                // Reserve for the larger bound if a client sends both.
                let n = p.count(2)?.filter(|&n| n > 0);
                out.max_output = out.max_output.max(n);
            }
            b"messages" if p.at() == b'[' => messages = p.array(2, &mut text)?,
            b"messages" | b"system" | b"tools" => p.value(2, &mut text)?,
            _ => p.skip(2)?,
        }
        Ok(())
    })?;
    p.end()?;
    if out.stream {
        if !options_ok {
            return Err("invalid stream_options");
        }
        out.usage_edit = edit;
    }
    out.input = (text + 32 * messages).div_ceil(4);
    Ok(out)
}

#[derive(Default, Clone, Copy, PartialEq, Debug)]
pub enum Count {
    #[default]
    Absent,
    Known(u64),
    Bad,
}

#[derive(Default, Clone, Copy, Debug)]
pub struct Usage {
    pub prompt: Count,
    pub completion: Count,
    pub input: Count,
    pub output: Count,
    pub cache: [Count; 2],
}

const MAX_COUNT: u64 = 1 << 40;

impl Usage {
    pub fn chat(&self) -> Option<(u64, u64)> {
        match (self.prompt, self.completion) {
            (Count::Known(a), Count::Known(b)) => Some((a, b)),
            _ => None,
        }
    }

    pub fn messages_input(&self) -> Option<u64> {
        let Count::Known(mut n) = self.input else { return None };
        for c in self.cache {
            match c {
                Count::Known(v) => n += v,
                Count::Absent => {}
                Count::Bad => return None,
            }
        }
        Some(n)
    }

    pub fn messages(&self) -> Option<(u64, u64)> {
        match (self.messages_input(), self.output) {
            (Some(a), Count::Known(b)) => Some((a, b)),
            _ => None,
        }
    }
}

/// The few fields of a provider reply or stream event that the gateway acts on.
#[derive(Default)]
pub struct Reply {
    pub model: Option<Range<usize>>,
    pub kind: Kind,
    pub no_choices: bool,
    /// None unless a `usage` object is present.
    pub usage: Option<Usage>,
    /// `message.usage`, from message_start.
    pub opening: Option<Usage>,
}

#[derive(Default, PartialEq, Clone, Copy, Debug)]
pub enum Kind {
    #[default]
    Other,
    Start,
    Delta,
    Stop,
}

fn usage(p: &mut Parser, depth: u32) -> Res<Option<Usage>> {
    if p.at() != b'{' {
        p.skip(depth)?;
        return Ok(None);
    }
    let mut u = Usage::default();
    p.object(depth, |p, key| {
        let slot = match key {
            b"prompt_tokens" => &mut u.prompt,
            b"completion_tokens" => &mut u.completion,
            b"input_tokens" => &mut u.input,
            b"output_tokens" => &mut u.output,
            b"cache_creation_input_tokens" => &mut u.cache[0],
            b"cache_read_input_tokens" => &mut u.cache[1],
            _ => return p.skip(depth + 1),
        };
        let null = p.at() == b'n';
        *slot = match p.count(depth + 1)? {
            Some(n) if n <= MAX_COUNT => Count::Known(n),
            None if null => Count::Absent,
            _ => Count::Bad,
        };
        Ok(())
    })?;
    Ok(Some(u))
}

pub fn reply(b: &[u8]) -> Res<Reply> {
    let mut p = Parser::new(b, false)?;
    let mut out = Reply::default();
    if p.peek() != b'{' {
        p.skip(1)?;
        p.end()?;
        return Ok(out);
    }
    p.object(1, |p, key| {
        match key {
            b"model" => {
                let start = p.i;
                p.skip(2)?;
                out.model = Some(start..p.i);
            }
            b"type" if p.at() == b'"' => {
                let t = p.string()?;
                out.kind = match &*p.unescape(&t) {
                    b"message_start" => Kind::Start,
                    b"message_delta" => Kind::Delta,
                    b"message_stop" => Kind::Stop,
                    _ => Kind::Other,
                };
            }
            b"choices" if p.at() == b'[' => out.no_choices = p.array(2, &mut 0)? == 0,
            b"usage" => out.usage = usage(p, 2)?,
            b"message" if p.at() == b'{' => p.object(2, |p, key| {
                if key == b"usage" {
                    out.opening = usage(p, 3)?;
                    Ok(())
                } else {
                    p.skip(3)
                }
            })?,
            _ => p.skip(2)?,
        }
        Ok(())
    })?;
    p.end()?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edited(b: &str) -> String {
        let r = request(b.as_bytes()).unwrap();
        let mut s = b.to_string();
        if let Some((range, new)) = r.usage_edit {
            s.replace_range(range, new);
        }
        s
    }

    #[test]
    fn rejects() {
        for bad in [
            "",
            "{",
            "{}x",
            "{\"a\":NaN}",
            "{\"a\":01}",
            "{\"a\":1.}",
            "{\"a\":.5}",
            "{\"a\":+1}",
            "{\"a\":1e}",
            "{\"a\":\"\\x\"}",
            "{\"a\":\"\\ud800\"}",
            "{\"a\":\"\\udc00\"}",
            "{\"a\":\"\\ud800\\u0041\"}",
            "{\"a\":\"\n\"}",
            "{\"a\":1,}",
            "[1,]",
            "{\"a\":1,\"a\":2}",
            "{\"a\":1,\"\\u0061\":2}",
            "{\"x\":{\"b\":1,\"b\":1}}",
            "{\"x\":[{\"b\":1,\"b\":1}]}",
            "{'a':1}",
            "{\"a\" 1}",
            "tru",
            "{\"a\":\"x",
            "{\"a\":\"\\u12",
            "\u{feff}{}",
            "{\"a\":Infinity}",
            "-",
            "{\"a\":\"\\",
        ] {
            assert!(request(bad.as_bytes()).is_err(), "{bad}");
        }
        assert!(request(b"{\"a\":\"\xff\"}").is_err());
        assert!(request(b"{\"a\":\"\xed\xa0\x80\"}").is_err());
        let many: String = (0..40).map(|i| format!("\"k{i}\":0,")).collect();
        assert!(request(format!("{{{many}\"z\":0}}").as_bytes()).is_ok());
        for dup in ["k0", "k23", "k24", "k39"] {
            assert!(request(format!("{{{many}\"{dup}\":0}}").as_bytes()).is_err(), "{dup}");
        }
        let nest = |n| "[".repeat(n) + &"]".repeat(n);
        assert!(request(nest(512).as_bytes()).is_ok());
        assert!(request(nest(513).as_bytes()).is_err());
        assert!(request(format!("{{\"a\":{}}}", nest(511)).as_bytes()).is_ok());
        assert!(request(format!("{{\"a\":{}}}", nest(512)).as_bytes()).is_err());
    }

    #[test]
    fn sizes_and_edits() {
        let r = request("{\"model\":\"\\u0061b\",\"messages\":[{\"role\":\"user\",\"content\":\"\\ud83d\\ude00é\\n\"}],\"max_tokens\":7}".as_bytes()).unwrap();
        assert_eq!(r.model.unwrap().1, "ab");
        assert_eq!((r.input, r.max_output), ((4u64 + 4 + 2 + 1 + 32).div_ceil(4), Some(7)));
        assert_eq!(request(b"{\"max_tokens\":0}").unwrap().max_output, None);
        assert_eq!(request(b"{\"max_tokens\":1.5}").unwrap().max_output, None);
        for (a, b) in [
            ("{\"stream\":true}", "{\"stream_options\":{\"include_usage\":true},\"stream\":true}"),
            (
                "{\"stream\":true,\"stream_options\":null}",
                "{\"stream\":true,\"stream_options\":{\"include_usage\":true}}",
            ),
            (
                "{\"stream\":true,\"stream_options\":{ }}",
                "{\"stream\":true,\"stream_options\":{\"include_usage\":true}}",
            ),
            (
                "{\"stream\":true,\"stream_options\":{\"x\":1}}",
                "{\"stream\":true,\"stream_options\":{\"include_usage\":true,\"x\":1}}",
            ),
            (
                "{\"stream\":true,\"stream_options\":{\"include_usage\":false}}",
                "{\"stream\":true,\"stream_options\":{\"include_usage\":true}}",
            ),
            (
                "{\"stream\":true,\"stream_options\":{\"include_usage\":true}}",
                "{\"stream\":true,\"stream_options\":{\"include_usage\":true}}",
            ),
            (
                "{\"stream_options\":{\"include_usage\":false}}",
                "{\"stream_options\":{\"include_usage\":false}}",
            ),
        ] {
            assert_eq!(edited(a), b);
            request(edited(a).as_bytes()).unwrap();
        }
        assert!(request(b"{\"stream\":1}").is_err());
        assert!(request(b"{\"stream\":true,\"stream_options\":[]}").is_err());
    }

    #[test]
    fn replies() {
        let r = reply(b"{\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":3,\"cache_read_input_tokens\":4,\"cache_creation_input_tokens\":null,\"output_tokens\":1}}}").unwrap();
        assert_eq!((r.kind, r.opening.unwrap().messages_input()), (Kind::Start, Some(7)));
        let r = reply(b"{\"model\":\"m\",\"choices\":[],\"usage\":{\"prompt_tokens\":-1,\"completion_tokens\":2}}").unwrap();
        assert!(r.no_choices && r.usage.unwrap().chat().is_none());
    }

    /// cargo test --release -- --ignored --nocapture speed
    #[test]
    #[ignore]
    fn speed() {
        let line = r#"def handler(request, \"id\"):\n    return {'ok': True}  # line\n\tresult = compute(value)\n"#;
        let message = format!("{{\"role\":\"tool\",\"content\":\"{}\"}}", line.repeat(140));
        let body = format!("{{\"model\":\"m\",\"messages\":[{}]}}", vec![message; 80].join(","));
        let start = std::time::Instant::now();
        for _ in 0..1000 {
            std::hint::black_box(request(std::hint::black_box(body.as_bytes())).unwrap());
        }
        println!("{} bytes in {:?}", body.len(), start.elapsed() / 1000);
    }

    #[test]
    fn agrees_with_serde_on_mutations() {
        // serde_json has no duplicate check or depth difference that these texts reach.
        let seed = "{\"model\":\"g\",\"messages\":[{\"role\":\"user\",\"content\":\"a\\n\\u00e9\\ud83d\\ude00 long enough text to use vectors\"},[1,-2.5e+3,0,true,false,null,{}]],\"n\":{\"a\":{\"b\":[]}}}";
        let alphabet = b"{}[]\",:\\u0de-+.1 tnfa\n\xc3\xa9";
        let mut x = 88172645463325252u64;
        let mut next = move |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        };
        for _ in 0..300_000 {
            let mut b = seed.as_bytes().to_vec();
            for _ in 0..1 + next(3) {
                let at = next(b.len());
                match next(3) {
                    0 => b[at] = alphabet[next(alphabet.len())],
                    1 => b.insert(at, alphabet[next(alphabet.len())]),
                    _ => {
                        b.remove(at);
                    }
                }
            }
            let ours = reply(&b).is_ok();
            let theirs = serde_json::from_slice::<serde_json::Value>(&b).is_ok();
            // serde rejects numbers such as 1e999, which are valid JSON text.
            assert!(
                ours == theirs || (ours && String::from_utf8_lossy(&b).contains('e')),
                "{ours} {theirs} {}",
                String::from_utf8_lossy(&b)
            );
        }
    }
}
