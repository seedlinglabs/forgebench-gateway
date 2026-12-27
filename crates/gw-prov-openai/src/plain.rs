//! Finds out, without a tree, that messages and tools can go to the provider as they are.
//!
//! Everything here answers "plain" or "don't know". Whoever gets the second answer parses the
//! part and lets [`tree`](crate::tree) decide. So a mistake on the careful side costs time only.

use crate::pyjson::{CACHE_KEY, Cursor, ESCAPED_KEY, PATTERN_KEY, Read};
use crate::tree::{COMBINATORS, MAX_SCHEMA_DEPTH, is_mistral_id};
use std::ops::Range;

type Raw<'a> = Cursor<'a, false>;

/// What the provider's rules need to know about plain messages.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    /// The role values of developer messages, which hold a role and then a content only.
    pub developer: Vec<Range<usize>>,
    /// The role values of system messages.
    pub system: Vec<Range<usize>>,
    /// A system message that isn't just a role and then a content.
    pub odd_system: bool,
    /// `"content":null` of assistant messages, each with one comma.
    pub nulls: Vec<Range<usize>>,
    /// A content is a list of text parts.
    pub parts: bool,
    /// A message has `reasoning_content`.
    pub reasoning: bool,
    /// An assistant message has `thinking_blocks`.
    pub thinking: bool,
    /// An assistant message has tool calls and no text in `reasoning_content`.
    pub bare_calls: bool,
    /// An assistant message has neither content nor tool calls.
    pub silent: bool,
    /// Texts of assistant messages that the provider reads and the prompt estimate leaves out.
    pub hidden: Vec<Range<usize>>,
    /// Number of messages.
    pub count: usize,
    /// A tool call or result has an ID that Mistral refuses, or none.
    pub long_ids: bool,
    /// There are tool results.
    pub results: bool,
    /// A message has members other than its role and content.
    pub extra: bool,
}

#[derive(Default)]
struct Message {
    role: Range<usize>,
    /// Members seen before the role and before the content.
    role_at: usize,
    content_at: usize,
    count: usize,
    content: Content,
    null: Option<Range<usize>>,
    calls: bool,
    reasoning: bool,
    thought: bool,
    hidden: [Option<Range<usize>>; 2],
    thinking: bool,
    call_id: Option<bool>,
}

#[derive(Default, PartialEq, Eq, Clone, Copy)]
enum Content {
    #[default]
    Absent,
    Null,
    Text,
    Parts,
}

/// Look at the messages at `at`. `None` means they aren't plain.
pub(crate) fn messages(text: &str, at: usize) -> Option<Facts> {
    let mut cursor = Raw::from(text, at);
    let mut facts = Facts::default();
    let read = cursor.array(|c| {
        message(c, text, &mut facts)?;
        if c.seen & CACHE_KEY == 0 { Ok(()) } else { c.stop() }
    });
    (read.is_ok() && cursor.seen & (CACHE_KEY | ESCAPED_KEY) == 0).then_some(facts)
}

fn message(c: &mut Raw<'_>, text: &str, facts: &mut Facts) -> Read<()> {
    if c.peek() != b'{' {
        return c.stop();
    }
    let mut m = Message::default();
    // The end of the member before, and whether the null still needs the comma after it.
    let (mut before, mut open) = (None, false);
    c.object(|c, key| {
        if open {
            // The null came first. Cut up to this member.
            if let Some(null) = &mut m.null {
                null.end = key.at;
            }
            open = false;
        }
        let start = c.at;
        match &*key.name {
            b"role" => {
                (m.role, m.role_at) = (c.span()?, m.count);
            }
            b"content" => {
                m.content_at = m.count;
                m.content = match c.peek() {
                    b'"' => {
                        c.string()?;
                        Content::Text
                    }
                    b'n' => {
                        c.skip()?;
                        m.null = Some(before.unwrap_or(key.at)..c.at);
                        open = before.is_none();
                        Content::Null
                    }
                    b'[' => {
                        c.array(|c| part(c, text))?;
                        Content::Parts
                    }
                    _ => return c.stop(),
                };
            }
            b"tool_calls" => {
                m.calls = calls(c, text, facts)?;
            }
            b"tool_call_id" => {
                let span = c.span()?;
                m.call_id = Some(is_quoted_id(text, &span));
            }
            // SDK copies, which the tree code cleans.
            b"parsed" | b"annotations" | b"provider_specific_fields" => return c.stop(),
            name => {
                let span = c.span()?;
                let string = text.as_bytes().get(span.start) == Some(&b'"');
                match name {
                    b"reasoning_content" => {
                        m.reasoning = true;
                        m.thought = string && span.len() > 2;
                        m.hidden[1] = string.then_some(span);
                    }
                    b"refusal" => m.hidden[0] = string.then_some(span),
                    b"thinking_blocks" => m.thinking = true,
                    _ => {}
                }
            }
        }
        // Any other null is refused or removed.
        if &*key.name != b"content" && text.as_bytes().get(start) == Some(&b'n') {
            return c.stop();
        }
        before = Some(c.at);
        m.count += 1;
        Ok(())
    })?;
    // Role, then content, and nothing else.
    let simple = m.count == 2 && m.role_at == 0 && m.content_at == 1;
    let role = text.get(m.role.clone()).unwrap_or_default();
    let assistant = role == "\"assistant\"";
    let known = match m.content {
        Content::Text => true,
        Content::Null => assistant,
        Content::Absent => assistant && m.calls,
        Content::Parts => role != "\"tool\"",
    };
    if !known || (m.calls && !assistant) {
        return c.stop();
    }
    match role {
        "\"user\"" | "\"assistant\"" => {}
        "\"tool\"" => {
            facts.results = true;
            facts.long_ids |= m.call_id != Some(true);
        }
        "\"system\"" => {
            facts.odd_system |= !simple;
            facts.system.push(m.role);
        }
        "\"developer\"" if simple => facts.developer.push(m.role),
        _ => return c.stop(),
    }
    facts.nulls.extend(m.null);
    facts.parts |= m.content == Content::Parts;
    facts.reasoning |= m.reasoning;
    facts.thinking |= m.thinking && assistant;
    facts.bare_calls |= m.calls && !m.thought;
    facts.silent |= m.content == Content::Null && !m.calls;
    if assistant {
        facts.hidden.extend(m.hidden.into_iter().flatten());
    }
    facts.count += 1;
    facts.extra |= m.count > 2 || (m.count == 2 && m.content == Content::Absent);
    Ok(())
}

fn is_quoted_id(text: &str, span: &Range<usize>) -> bool {
    let raw = text.as_bytes().get(span.clone()).unwrap_or_default();
    matches!(raw, [b'"', id @ .., b'"'] if is_mistral_id(id))
}

fn quoted(c: &mut Raw<'_>, text: &str) -> Read<Range<usize>> {
    let span = c.span()?;
    if text.as_bytes().get(span.start) == Some(&b'"') { Ok(span) } else { c.stop() }
}

fn part(c: &mut Raw<'_>, text: &str) -> Read<()> {
    let (mut kind, mut value) = (false, false);
    if c.peek() != b'{' {
        return c.stop();
    }
    c.object(|c, key| {
        match &*key.name {
            b"type" => {
                let span = quoted(c, text)?;
                kind = text.get(span) == Some("\"text\"");
            }
            b"text" => {
                quoted(c, text)?;
                value = true;
            }
            _ => c.skip()?,
        }
        Ok(())
    })?;
    if kind && value { Ok(()) } else { c.stop() }
}

/// The tool calls of a message. Returns whether there are any.
fn calls(c: &mut Raw<'_>, text: &str, facts: &mut Facts) -> Read<bool> {
    let mut any = false;
    if c.peek() != b'[' {
        return c.stop();
    }
    c.array(|c| {
        any = true;
        let (mut id, mut function) = (false, false);
        if c.peek() != b'{' {
            return c.stop();
        }
        c.object(|c, key| {
            match &*key.name {
                b"id" => {
                    let span = c.span()?;
                    id = is_quoted_id(text, &span);
                }
                b"index" => return c.stop(),
                b"function" if c.peek() == b'{' => {
                    function = true;
                    c.object(
                        |c, key| {
                            if &*key.name == b"parsed_arguments" { c.stop() } else { c.skip() }
                        },
                    )?;
                }
                _ => c.skip()?,
            }
            Ok(())
        })?;
        facts.long_ids |= !id;
        if function { Ok(()) } else { c.stop() }
    })?;
    Ok(any)
}

/// Whether the tools at `at` are functions that no provider's cleaning would change or refuse.
/// Gives their number.
pub(crate) fn tools(text: &str, at: usize) -> Option<usize> {
    let mut cursor = Raw::from(text, at);
    let mut count = 0;
    if cursor.peek() != b'[' {
        return None;
    }
    let read = cursor.array(|c| {
        count += 1;
        let (mut kind, mut function) = (false, false);
        if c.peek() != b'{' {
            return c.stop();
        }
        c.object(|c, key| {
            match &*key.name {
                b"type" => {
                    let span = c.span()?;
                    kind = text.get(span) == Some("\"function\"");
                }
                b"function" if c.peek() == b'{' => {
                    function = true;
                    c.object(|c, key| {
                        if &*key.name == b"parameters" && c.peek() == b'{' {
                            return c.object(|c, key| {
                                let root = COMBINATORS.iter().any(|n| n.as_bytes() == &*key.name);
                                if root { c.stop() } else { c.skip() }
                            });
                        }
                        c.skip()
                    })?;
                }
                _ => c.skip()?,
            }
            Ok(())
        })?;
        if kind && function { Ok(()) } else { c.stop() }
    });
    let odd = CACHE_KEY | ESCAPED_KEY | PATTERN_KEY;
    let plain = read.is_ok() && cursor.seen & odd == 0 && cursor.deepest <= MAX_SCHEMA_DEPTH;
    plain.then_some(count)
}

/// The spans of the elements of the array at `at`.
pub(crate) fn elements(text: &str, at: usize) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let read = Raw::from(text, at).array(|c| {
        spans.push(c.span()?);
        Ok(())
    });
    if read.is_err() {
        spans.clear();
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_messages() {
        let text = r#"[{"role":"developer","content":"a"},{"role":"system","content":"b","name":"n"},{"content":null,"role":"assistant","tool_calls":[{"id":"abcdefgh1","function":{}}]},{"role":"assistant","content":null ,"x":1},{"role":"user","content":[{"type":"text","text":"cache_control"}]}]"#;
        let facts = messages(text, 0).unwrap();
        let cut = |r: &Range<usize>| &text[r.clone()];
        assert_eq!(facts.developer.iter().map(cut).collect::<Vec<_>>(), ["\"developer\""]);
        assert_eq!(
            facts.nulls.iter().map(cut).collect::<Vec<_>>(),
            ["\"content\":null,", ",\"content\":null"]
        );
        assert!(facts.odd_system && facts.parts && facts.bare_calls && facts.extra);
        assert!(!facts.long_ids && !facts.reasoning && !facts.results);
    }

    #[test]
    fn anything_unusual_is_left_to_the_tree() {
        for text in [
            r#"[{"role":"user"}]"#,
            r#"[{"role":"user","content":null}]"#,
            r#"[{"role":"user","content":"a","name":null}]"#,
            r#"[{"content":null,"role":"assistant","name":null}]"#,
            r#"[{"role":"user","content":[{"type":"image_url"}]}]"#,
            r#"[{"role":"user","content":"a","x":[{"cache_control":1}]}]"#,
            r#"[{"role":"user","content":"a","\u0078":1}]"#,
            r#"[{"role":"assistant","content":"a","annotations":[]}]"#,
            r#"[{"role":"assistant","content":"a","tool_calls":[{"index":0,"function":{}}]}]"#,
            r#"[{"role":"developer","content":"a","name":"b"}]"#,
            r#"[{"content":"a","role":"developer"}]"#,
            r#"[{"role":"tool","content":[]}]"#,
            r#"["a"]"#,
        ] {
            assert_eq!(messages(text, 0), None, "{text}");
        }
    }

    #[test]
    fn plain_tools() {
        let tool = |p: &str| format!(r#"[{{"type":"function","function":{{"parameters":{p}}}}}]"#);
        let yes = |text: &str| tools(text, 0).is_some();
        assert!(yes(&tool(r#"{"properties":{"a":{"anyOf":[]}}}"#)));
        assert!(!yes(&tool(r#"{"anyOf":[]}"#)));
        assert!(!yes(&tool(r#"{"properties":{"a":{"pattern":"x"}}}"#)));
        assert!(!yes(r#"[{"type":"custom","function":{}}]"#));
        assert_eq!(tools("[]", 0), Some(0));
    }
}
