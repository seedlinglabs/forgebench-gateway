//! Query strings, read as Starlette reads them.

/// The decoded parameters of one request, in order.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Query {
    sent: bool,
    items: Vec<(String, String)>,
}

impl Query {
    /// From the text after `?`, still encoded.
    pub fn parse(raw: Option<&str>) -> Self {
        let raw = raw.unwrap_or("");
        let items = raw.split('&').filter(|part| !part.is_empty()).map(|part| {
            let (name, value) = part.split_once('=').unwrap_or((part, ""));
            (decode(name), decode(value))
        });
        Self { sent: !raw.is_empty(), items: items.collect() }
    }

    /// Whether anything at all follows the `?`.
    pub fn is_sent(&self) -> bool {
        self.sent
    }

    pub(crate) fn items(&self) -> &[(String, String)] {
        &self.items
    }

    pub(crate) fn all<'a>(&'a self, name: &'a str) -> impl DoubleEndedIterator<Item = &'a str> {
        self.items.iter().filter(move |(key, _)| key == name).map(|(_, value)| &**value)
    }
}

/// Form decoding: `+` is a space, and a damaged escape stays as it is.
fn decode(text: &str) -> String {
    if !text.contains(['+', '%']) {
        return text.to_owned();
    }
    let digit = |c: Option<&u8>| c.and_then(|c| char::from(*c).to_digit(16));
    let (bytes, mut out, mut i) = (text.as_bytes(), Vec::with_capacity(text.len()), 0);
    while let Some(&c) = bytes.get(i) {
        i += 1;
        match (c, digit(bytes.get(i)), digit(bytes.get(i + 1))) {
            (b'%', Some(high), Some(low)) => {
                out.push((high << 4 | low) as u8);
                i += 2;
            }
            (b'+', ..) => out.push(b' '),
            _ => out.push(c),
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
