//! Server-sent events, split the way browsers and SDKs do it.

/// One dispatched event. Comments, `id` and `retry` lines are not part of the comparison.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Event {
    /// Empty when the event had no `event:` line.
    pub name: String,
    pub data: String,
}

/// Events in a complete stream, and any bytes after the last blank line.
pub fn events(stream: &[u8]) -> (Vec<Event>, Vec<u8>) {
    let stream = stream.strip_prefix(b"\xef\xbb\xbf").unwrap_or(stream);
    let mut events = Vec::new();
    let (mut name, mut data) = (String::new(), None::<String>);
    let (mut at, mut start) = (0, 0);
    while at < stream.len() {
        let rest = &stream[at..];
        let Some(length) = rest.iter().position(|b| matches!(b, b'\r' | b'\n')) else {
            break;
        };
        let line = String::from_utf8_lossy(&rest[..length]).into_owned();
        at += length + if rest[length..].starts_with(b"\r\n") { 2 } else { 1 };
        if line.is_empty() {
            if data.is_some() || !name.is_empty() {
                events.push(Event {
                    name: std::mem::take(&mut name),
                    data: data.take().unwrap_or_default(),
                });
            }
            start = at;
            continue;
        }
        let (field, value) = line.split_once(':').unwrap_or((&line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => value.clone_into(&mut name),
            "data" => match &mut data {
                Some(text) => {
                    text.push('\n');
                    text.push_str(value);
                }
                None => data = Some(value.to_owned()),
            },
            _ => {}
        }
    }
    (events, stream[start..].to_vec())
}
