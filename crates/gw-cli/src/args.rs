//! Command lines with the rules of Python's `argparse`, without abbreviations.
//!
//! The order of the arguments matters in one way only: `--help` wins if everything before it
//! was valid.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};

/// One option.
pub(crate) struct Opt {
    pub name: &'static str,
    /// Checks a value, or `None` for a switch.
    pub value: Option<fn(&OsStr) -> bool>,
    pub need: Need,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Need {
    Optional,
    Required,
    /// Exactly one option of the group with this number.
    OneOf(u8),
}

/// The positional argument.
pub(crate) enum Word {
    None,
    /// One of these words. More options may follow it.
    Choice(&'static [&'static str]),
    /// One of these words. The rest of the line belongs to it.
    Command(&'static [&'static str]),
}

pub(crate) struct Line {
    pub word: String,
    /// What follows a [`Word::Command`].
    pub rest: Vec<OsString>,
    found: Vec<(&'static str, OsString)>,
    /// A wrong use that Python reports only after it has run the command's own parser.
    pub late: bool,
}

pub(crate) enum Stop {
    Help,
    Misused,
}

impl Line {
    pub fn has(&self, name: &str) -> bool {
        self.found.iter().any(|(found, _)| *found == name)
    }

    /// The last value wins.
    pub fn value(&self, name: &str) -> Option<&OsStr> {
        self.all(name).last()
    }

    pub fn all(&self, name: &str) -> impl Iterator<Item = &OsStr> {
        self.found.iter().filter(move |(found, _)| *found == name).map(|(_, value)| value.as_ref())
    }
}

enum Class<'a> {
    Word,
    /// The first `--`.
    Dashes,
    Unknown,
    /// `-h` with what is attached to it: whether `=` came between, and the text.
    Help(Option<(bool, &'a [u8])>),
    Known(&'a Opt, Option<OsString>),
}

fn classify<'a>(arg: &'a OsStr, options: &'a [Opt]) -> Class<'a> {
    let text = arg.as_bytes();
    let find = |name: &[u8]| options.iter().find(|o| o.name.as_bytes() == name);
    if text.first() != Some(&b'-') {
        return Class::Word;
    }
    if text == b"-h" || text == b"--help" {
        return Class::Help(None);
    }
    if let Some(option) = find(text) {
        return Class::Known(option, None);
    }
    if text == b"-" {
        return Class::Word;
    }
    if let Some(at) = text.iter().position(|b| *b == b'=') {
        let (name, value) = (text.get(..at).unwrap_or(b""), text.get(at + 1..).unwrap_or(b""));
        if name == b"-h" || name == b"--help" {
            return Class::Help(Some((true, value)));
        }
        if let Some(option) = find(name) {
            return Class::Known(option, Some(OsString::from_vec(value.to_vec())));
        }
    }
    if let Some(attached) = text.strip_prefix(b"-h") {
        return Class::Help(Some((false, attached)));
    }
    if is_negative_number(text) || text.contains(&b' ') { Class::Word } else { Class::Unknown }
}

/// `-5`, `-.5` and `-1.5`. They are values, not options.
fn is_negative_number(text: &[u8]) -> bool {
    let text = text.strip_suffix(b"\n").unwrap_or(text);
    let Some(number) = text.strip_prefix(b"-") else { return false };
    let digits = |text: &[u8]| text.iter().all(u8::is_ascii_digit);
    match number.iter().position(|b| *b == b'.') {
        Some(at) => {
            let (whole, part) = number.split_at(at);
            digits(whole) && part.len() > 1 && part.iter().skip(1).all(u8::is_ascii_digit)
        }
        None => !number.is_empty() && digits(number),
    }
}

/// `-hh` is `-h` twice. `-hx` still helps, and `-h=x` and `-h-` don't.
fn help(attached: Option<(bool, &[u8])>) -> Stop {
    let Some((equals, mut text)) = attached else { return Stop::Help };
    if equals {
        return Stop::Misused;
    }
    loop {
        match text.split_first() {
            Some((b'h', rest)) => text = rest,
            Some((b'-', _)) => return Stop::Misused,
            Some((b'=', _)) => return Stop::Misused,
            _ => return Stop::Help,
        }
    }
}

pub(crate) fn parse(args: &[OsString], options: &[Opt], word: &Word) -> Result<Line, Stop> {
    let mut classes = Vec::with_capacity(args.len());
    let mut only_words = false;
    for arg in args {
        classes.push(match arg.as_bytes() {
            _ if only_words => Class::Word,
            b"--" => {
                only_words = true;
                Class::Dashes
            }
            _ => classify(arg, options),
        });
    }
    let mut line = Line { word: String::new(), rest: vec![], found: vec![], late: false };
    let mut wanted = !matches!(word, Word::None);
    let mut at = 0;
    while let Some(class) = classes.get(at) {
        match class {
            Class::Word | Class::Dashes => {
                let dashes = usize::from(matches!(class, Class::Dashes));
                let first = args.get(at + dashes).filter(|_| wanted);
                let Some(first) = first else {
                    line.late = true;
                    at += 1;
                    continue;
                };
                wanted = false;
                let (Word::Choice(choices) | Word::Command(choices)) = word else {
                    return Err(Stop::Misused);
                };
                let first = first.to_str().filter(|word| choices.contains(word));
                line.word = first.ok_or(Stop::Misused)?.to_owned();
                at += dashes + 1;
                if matches!(word, Word::Command(_)) {
                    line.rest = args.get(at..).unwrap_or_default().to_vec();
                    break;
                }
                // `argparse` also drops a `--` after the word.
                if matches!(classes.get(at), Some(Class::Dashes)) {
                    at += 1;
                }
            }
            Class::Unknown => {
                line.late = true;
                at += 1;
            }
            Class::Help(attached) => return Err(help(*attached)),
            Class::Known(option, attached) => {
                at += 1;
                let value = match (option.value, attached) {
                    (None, None) => OsString::new(),
                    (None, Some(_)) => return Err(Stop::Misused),
                    (Some(valid), attached) => {
                        let value = match attached {
                            Some(value) => value,
                            None => {
                                let next = matches!(classes.get(at), Some(Class::Word));
                                let next = args.get(at).filter(|_| next).ok_or(Stop::Misused)?;
                                at += 1;
                                next
                            }
                        };
                        if !valid(value) {
                            return Err(Stop::Misused);
                        }
                        value.clone()
                    }
                };
                let rival = |(name, _): &(&str, OsString)| {
                    *name != option.name
                        && options.iter().any(|o| {
                            o.name == *name
                                && matches!(o.need, Need::OneOf(_))
                                && o.need == option.need
                        })
                };
                if line.found.iter().any(rival) {
                    return Err(Stop::Misused);
                }
                line.found.push((option.name, value));
            }
        }
    }
    let complete = options.iter().all(|option| match option.need {
        Need::Optional => true,
        Need::Required => line.has(option.name),
        need => options.iter().any(|other| other.need == need && line.has(other.name)),
    });
    line.late |= wanted || !complete;
    Ok(line)
}

/// [`parse`], for a command without a second parser.
pub(crate) fn parse_all(args: &[OsString], options: &[Opt], word: &Word) -> Result<Line, Stop> {
    parse(args, options, word)
        .and_then(|line| if line.late { Err(Stop::Misused) } else { Ok(line) })
}

pub(crate) fn any(_: &OsStr) -> bool {
    true
}
