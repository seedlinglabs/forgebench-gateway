//! What a request may cost before it is sent (`prompt_sizing.py`).

use crate::json_size::{json_tokens_and_ascii_size, str_len, truthy};
use crate::media::{self, AUDIO_TOKENS_PER_SECOND, CLAUDE_IMAGE_TOKENS, Dims, FilePart};
use crate::text::{estimate_tokens, estimate_tokens_and_bytes};
use gw_types::{PromptBound, Value};
use std::fmt;

/// A deliberately coarse guess for one attachment.
const IMAGE_PART_TOKENS: u64 = 1500;
const PER_MESSAGE_OVERHEAD: u64 = 32;
pub(crate) const TOOLS_OVERHEAD: u64 = 1024;
/// Members whose JSON the provider turns into prompt text.
pub(crate) const RENDERED: [&str; 5] =
    ["tools", "tool_choice", "response_format", "functions", "function_call"];
/// The ones that add the provider's own tool prompt. All of [`RENDERED`] but the format.
pub(crate) const TOOL_FIELDS: [&str; 4] = ["tools", "tool_choice", "functions", "function_call"];
pub(crate) const OUTPUT_LIMITS: [&str; 3] =
    ["max_tokens", "max_completion_tokens", "max_output_tokens"];

/// The request has a shape on which the Python code raises. Callers answer 400.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SizeError(pub &'static str);

impl fmt::Display for SizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for SizeError {}

/// The most input tokens a request can cost at one provider.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Ceiling {
    /// A whole number.
    Tokens(u128),
    /// With sound, whose length is a fraction.
    Fraction(f64),
    /// The provider publishes no limit for an attachment.
    Unbounded,
}

impl Ceiling {
    /// Rounded up. `None` if unbounded.
    #[must_use]
    pub fn ceil(self) -> Option<u128> {
        match self {
            Self::Tokens(n) => Some(n),
            Self::Fraction(x) => Some(x.ceil() as u128),
            Self::Unbounded => None,
        }
    }

    /// The nearest double, or infinity.
    #[must_use]
    pub fn as_f64(self) -> f64 {
        match self {
            Self::Tokens(n) => n as f64,
            Self::Fraction(x) => x,
            Self::Unbounded => f64::INFINITY,
        }
    }
}

/// Everything that decides a ceiling. Python's `PromptBound`.
///
/// Images, PDFs and sound cost different amounts at each provider, so the ceiling is only known
/// per model: [`for_model`](Self::for_model).
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Bound {
    /// UTF-8 bytes of all text plus overheads. No tokenizer makes more tokens.
    pub text: u64,
    /// Attached images.
    pub images: usize,
    /// How many of them ask for low detail.
    pub low_detail_images: usize,
    /// An attachment for which no provider documents a limit.
    pub unbounded: bool,
    /// The request carries `cache_control`.
    pub cache_writes: bool,
    /// One entry for each image. `None` if its size is unknown.
    pub image_dims: Vec<Option<Dims>>,
    /// Pages of each PDF.
    pub pdf_pages: Vec<Option<u64>>,
    /// Seconds of each sound clip.
    pub audio_seconds: Vec<Option<f64>>,
    /// Estimated input tokens of all sound. Part of the prompt estimate.
    pub audio_tokens: u64,
    /// The reply is spoken.
    pub audio_out: bool,
    /// Estimate for tool definitions and calls. Part of the prompt estimate.
    pub extra_text_tokens: u64,
}

impl Bound {
    /// The ceiling for one model. `None` takes the dearest provider for images and knows no limit
    /// for PDFs and sound. The context window matters for Claude only.
    #[must_use]
    pub fn for_model(&self, model: Option<&str>, context_window: Option<u64>) -> Ceiling {
        if self.unbounded {
            return Ceiling::Unbounded;
        }
        let (images, low) = (self.images, self.low_detail_images);
        let whole = || {
            let pictures =
                media::image_tokens_bound(model, images, low, &self.image_dims, context_window)?;
            let pages = media::pdf_tokens_bound(model, &self.pdf_pages, context_window)?;
            Some(u128::from(self.text) + pictures + pages)
        };
        let Some(whole) = whole() else { return Ceiling::Unbounded };
        if self.audio_seconds.is_empty() {
            return Ceiling::Tokens(whole);
        }
        media::audio_tokens_bound(model, &self.audio_seconds)
            .map_or(Ceiling::Unbounded, |sound| Ceiling::Fraction(whole as f64 + sound))
    }

    /// Whether any part is an image, a PDF or sound, on the way in or out.
    #[must_use]
    pub fn has_media(&self) -> bool {
        self.images > 0
            || !self.pdf_pages.is_empty()
            || !self.audio_seconds.is_empty()
            || self.audio_tokens > 0
            || self.audio_out
    }
}

impl From<&Bound> for PromptBound {
    fn from(bound: &Bound) -> Self {
        Self {
            text: bound.text,
            unbounded: bound.unbounded,
            has_media: bound.has_media(),
            cache_writes: bound.cache_writes,
            // The estimate of a prompt says nothing about searches and extent.
            ..Self::default()
        }
    }
}

/// The numbers of a `Call`.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Sizes {
    /// Estimated input.
    pub prompt: u64,
    /// Output to hold.
    pub completion: u64,
    /// Input ceiling.
    pub bound: Bound,
}

/// The members of a request beside its messages. Python's `extra`.
#[derive(Clone, Debug, Default)]
pub struct Extra<'a>(Vec<(&'a str, &'a Value)>);

impl<'a> Extra<'a> {
    /// Every member of a request body except `messages`. Empty if it isn't an object.
    #[must_use]
    pub fn from_body(body: &'a Value) -> Self {
        let members = body.as_object().unwrap_or_default();
        Self(members.iter().filter(|(k, _)| k != "messages").map(|(k, v)| (&**k, v)).collect())
    }

    /// Add or replace a member, such as `response_format` from a Responses `text`.
    pub fn set(&mut self, name: &'a str, value: &'a Value) {
        match self.0.iter_mut().find(|(k, _)| *k == name) {
            Some(member) => member.1 = value,
            None => self.0.push((name, value)),
        }
    }

    /// A member that is there and not null.
    fn get(&self, name: &str) -> Option<&'a Value> {
        self.0.iter().find(|(k, _)| *k == name).map(|(_, v)| *v).filter(|v| !v.is_null())
    }
}

fn is(value: Option<&Value>, text: &str) -> bool {
    value.and_then(Value::as_str) == Some(text)
}

/// Whether a member named `cache_control` is anywhere in a value.
#[must_use]
pub fn has_cache_control(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(has_cache_control),
        Value::Object(members) => {
            members.iter().any(|(key, value)| key == "cache_control" || has_cache_control(value))
        }
        _ => false,
    }
}

/// Readable history, and opaque bytes that count for the ceiling only.
fn assistant_history(part: &Value) -> Option<(&str, &str)> {
    match part.get("type")?.as_str()? {
        "refusal" => Some((part.get("refusal")?.as_str()?, "")),
        "thinking" => {
            let opaque = match part.get("signature") {
                None | Some(Value::Null) => "",
                Some(signature) => signature.as_str()?,
            };
            Some((part.get("thinking")?.as_str()?, opaque))
        }
        "redacted_thinking" => Some(("", part.get("data")?.as_str()?)),
        _ => None,
    }
}

fn attachment_tokens(part: &Value) -> u64 {
    match part.get("type").and_then(Value::as_str) {
        Some("image_url") => IMAGE_PART_TOKENS,
        // Four decoded bytes for each token.
        Some("file") => part
            .get("file")
            .and_then(|file| file.get("file_data"))
            .and_then(Value::as_str)
            .map_or(IMAGE_PART_TOKENS, |data| (media::after_comma_chars(data) * 3 / 4 / 4).max(1)),
        _ => 0,
    }
}

/// Estimate the tokens of Chat messages, without their tool calls. Python's
/// `usage_from_messages`.
///
/// # Errors
/// If a message isn't an object.
pub fn usage_from_messages(messages: &[Value]) -> Result<u64, SizeError> {
    let mut total = 0;
    for message in messages {
        message.as_object().ok_or(NOT_A_MESSAGE)?;
        total += match message.get("content") {
            Some(Value::String(text)) => estimate_tokens(text),
            Some(Value::Array(parts)) => parts
                .iter()
                .map(|part| match (is(part.get("type"), "text"), part.get("text")) {
                    (true, Some(Value::String(text))) => estimate_tokens(text),
                    _ => match assistant_history(part) {
                        Some((text, _)) => estimate_tokens(text),
                        None => attachment_tokens(part),
                    },
                })
                .sum(),
            _ => 0,
        };
    }
    Ok(total)
}

const NOT_A_MESSAGE: SizeError = SizeError("a message is not an object");

#[derive(Default)]
struct Sizer {
    bound: Bound,
    usage: u64,
    audio_seconds: f64,
    claude_pdfs: bool,
}

impl Sizer {
    fn text(&mut self, text: &str) {
        let (tokens, size) = estimate_tokens_and_bytes(text);
        self.usage += tokens;
        self.bound.text += size;
    }

    fn message(&mut self, members: &[(String, Value)]) {
        self.bound.text += PER_MESSAGE_OVERHEAD;
        for (key, value) in members {
            self.bound.cache_writes |= key == "cache_control";
            match value {
                Value::Null => continue,
                Value::String(text) if key == "content" => self.text(text),
                Value::String(text) => self.bound.text += text.len() as u64,
                Value::Array(parts) if key == "content" => {
                    parts.iter().for_each(|part| self.part(part));
                }
                _ => {
                    let (tokens, size) = json_tokens_and_ascii_size(value);
                    self.bound.text += size;
                    if key == "tool_calls" || key == "function_call" {
                        self.bound.extra_text_tokens += tokens;
                    }
                }
            }
            self.bound.cache_writes |= has_cache_control(value);
        }
    }

    fn part(&mut self, part: &Value) {
        let kind = part.get("type").and_then(Value::as_str);
        if kind == Some("text") {
            match part.get("text") {
                Some(Value::String(text)) => self.text(text),
                Some(other) if truthy(other) => self.bound.text += str_len(other),
                _ => {}
            }
            return;
        }
        if let Some((text, opaque)) = assistant_history(part) {
            self.text(text);
            self.bound.text += opaque.len() as u64;
            return;
        }
        let mut estimate = attachment_tokens(part);
        let object = |name| part.get(name).filter(|value| value.as_object().is_some());
        match (kind, object("file"), object("input_audio")) {
            (Some("image_url"), ..) => {
                let image = part.get("image_url");
                let url = match object("image_url") {
                    Some(object) => {
                        self.bound.low_detail_images +=
                            usize::from(is(object.get("detail"), "low"));
                        object.get("url")
                    }
                    None => image,
                };
                self.bound.images += 1;
                let dims = url.and_then(Value::as_str).and_then(media::inline_image_dims);
                self.bound.image_dims.push(dims);
            }
            (Some("file"), Some(file), _) => {
                if let Some(size) = media::text_file_bytes(file) {
                    self.bound.text += size;
                } else if let FilePart::Pdf(pages) = media::pdf_part(file) {
                    self.bound.pdf_pages.push(pages);
                    if self.claude_pdfs {
                        estimate = claude_pdf_estimate(estimate, pages);
                    }
                } else {
                    self.bound.unbounded = true;
                }
            }
            (Some("input_audio"), _, Some(audio)) => {
                let (seconds, estimated) = media::audio_part(audio);
                self.bound.audio_seconds.push(seconds);
                self.audio_seconds += estimated;
            }
            _ => self.bound.unbounded = true,
        }
        self.usage += estimate;
    }

    fn extra(&mut self, extra: &Extra<'_>) -> Result<(), SizeError> {
        if TOOL_FIELDS.iter().any(|name| extra.get(name).is_some()) {
            self.bound.text += TOOLS_OVERHEAD;
        }
        for value in RENDERED.iter().filter_map(|name| extra.get(name)) {
            let (tokens, size) = json_tokens_and_ascii_size(value);
            self.bound.text += size;
            self.bound.extra_text_tokens += tokens;
        }
        self.bound.cache_writes |=
            extra.0.iter().any(|(key, value)| *key == "cache_control" || has_cache_control(value));
        self.bound.audio_out = match extra.get("modalities").filter(|value| truthy(value)) {
            None => false,
            // Python's `in` looks for a part of a text.
            Some(Value::String(text)) => text.contains("audio"),
            Some(Value::Array(items)) => items.iter().any(|item| item.as_str() == Some("audio")),
            Some(value @ Value::Object(_)) => value.get("audio").is_some(),
            Some(_) => return Err(SizeError("modalities is not a list")),
        };
        Ok(())
    }
}

/// Usage of a PDF from its size, capped by its pages if they can be counted.
fn claude_pdf_estimate(bytes: u64, pages: Option<u64>) -> u64 {
    let most = pages
        .filter(|n| *n > 0)
        .and_then(|_| media::pdf_tokens_bound(Some("claude"), &[pages], None))
        .and_then(|n| u64::try_from(n).ok());
    most.map_or(bytes, |most| bytes.min(most)).max(IMAGE_PART_TOKENS)
}

/// An integer above zero, or `None`. Numbers beyond 64 bits count as the largest one.
fn positive(value: Option<&Value>) -> Option<u64> {
    let number = value?.as_number().filter(|n| n.is_int())?;
    match number.as_u64() {
        Some(n) => Some(n).filter(|n| *n > 0),
        None if number.as_str().starts_with('-') => None,
        None => Some(u64::MAX),
    }
}

/// Python's `completion_size`: half the prompt, within the limit the client asks for, for every
/// choice. A result beyond 64 bits becomes `u64::MAX`, which no budget covers.
#[must_use]
pub fn completion_size(prompt: u64, extra: &Extra<'_>) -> u64 {
    let limit = OUTPUT_LIMITS.iter().filter_map(|name| positive(extra.get(name))).max();
    completion(prompt, limit, positive(extra.get("n")))
}

pub(crate) fn completion(prompt: u64, limit: Option<u64>, choices: Option<u64>) -> u64 {
    let each = (prompt / 2).max(16);
    limit.map_or(each, |limit| each.min(limit)).saturating_mul(choices.unwrap_or(1))
}

/// Size a prompt. Python's `token_sizes`.
///
/// `opaque` holds encrypted payloads, which count one token for each byte. `claude_pdfs` is for
/// Chat calls to Anthropic, where a PDF's estimate follows its pages.
///
/// # Errors
/// On shapes for which Python raises.
pub fn token_sizes(
    messages: &[Value],
    extra: &Extra<'_>,
    opaque: &[&str],
    claude_pdfs: bool,
) -> Result<Sizes, SizeError> {
    let mut sizer = Sizer { claude_pdfs, ..Sizer::default() };
    for message in messages {
        sizer.message(message.as_object().ok_or(NOT_A_MESSAGE)?);
    }
    sizer.extra(extra)?;
    let Sizer { mut bound, usage, audio_seconds, .. } = sizer;
    bound.audio_tokens = (audio_seconds * AUDIO_TOKENS_PER_SECOND as f64).ceil() as u64;
    let hidden: u64 = opaque.iter().map(|text| text.len() as u64).sum();
    bound.text += hidden;
    let prompt = usage + hidden + bound.audio_tokens + bound.extra_text_tokens;
    Ok(Sizes { prompt, completion: completion_size(prompt, extra), bound })
}

/// Add the images that the text view of a Responses request leaves out. Python's `with_images`.
///
/// Each has a URL and whether it asks for low detail.
#[must_use]
pub fn with_images(sizes: Sizes, extra: &Extra<'_>, images: &[(&str, bool)]) -> Sizes {
    let Sizes { mut prompt, mut bound, .. } = sizes;
    prompt += images.len() as u64 * IMAGE_PART_TOKENS;
    bound.images += images.len();
    bound.low_detail_images += images.iter().filter(|(_, low)| *low).count();
    bound.image_dims.extend(images.iter().map(|(url, _)| media::inline_image_dims(url)));
    Sizes { prompt, completion: completion_size(prompt, extra), bound }
}

/// What a native Messages request holds beside its text view.
#[derive(Default)]
struct ClaudeMedia<'a> {
    images: usize,
    documents: Vec<Option<&'a str>>,
    text: Vec<&'a str>,
}

fn is_media(block: &Value) -> bool {
    matches!(
        block.get("type").and_then(Value::as_str),
        Some("image" | "document" | "search_result")
    )
}

/// Tool results are searched, tool arguments never.
fn claude_media(messages: &Value) -> ClaudeMedia<'_> {
    let mut found = ClaudeMedia::default();
    let mut stack = vec![(messages, false)];
    while let Some((content, inline)) = stack.pop() {
        let blocks = content.as_array().unwrap_or(std::slice::from_ref(content));
        for block in blocks {
            let nested = block.get("content");
            if block.as_object().is_none() {
                if inline && let Some(text) = block.as_str() {
                    found.text.push(text);
                }
                continue;
            }
            if !inline && !is_media(block) {
                let worth = match nested {
                    Some(Value::Array(parts)) => {
                        parts.iter().any(|part| part.get("content").is_some() || is_media(part))
                    }
                    Some(Value::Object(_)) => true,
                    _ => false,
                };
                stack.extend(nested.filter(|_| worth).map(|nested| (nested, false)));
                continue;
            }
            let text = |name| block.get(name).and_then(Value::as_str);
            match block.get("type").and_then(Value::as_str) {
                Some("text") if text("text").is_some() => found.text.extend(text("text")),
                Some("image") => found.images += 1,
                Some("document") => {
                    found.text.extend(text("title").into_iter().chain(text("context")));
                    let source = block.get("source");
                    let kind = source.and_then(|s| s.get("type"));
                    let data = source.and_then(|s| s.get("data")).and_then(Value::as_str);
                    if is(kind, "content") {
                        let content = source.and_then(|s| s.get("content"));
                        stack.push((content.unwrap_or(&Value::Null), true));
                    } else if let Some(text) = data.filter(|_| is(kind, "text")) {
                        found.text.push(text);
                    } else {
                        // A URL, a file ID or an inline PDF. It is never fetched.
                        found.documents.push(data);
                    }
                }
                Some("search_result") => {
                    found.text.extend(text("title").into_iter().chain(text("source")));
                    stack.push((nested.unwrap_or(&Value::Null), true));
                }
                _ => {
                    if let Some(nested @ (Value::Array(_) | Value::Object(_))) = nested {
                        stack.push((nested, inline));
                    }
                }
            }
        }
    }
    found
}

/// Add native Messages attachments to the sizes of its text view. Python's `claude_media_sizes`,
/// for provider `anthropic` only.
///
/// `messages` is `None` for a Chat request, whose images are already in `sizes`.
#[must_use]
pub fn claude_media_sizes(sizes: Sizes, extra: &Extra<'_>, messages: Option<&Value>) -> Sizes {
    let found = messages.filter(|m| truthy(m)).map(claude_media).unwrap_or_default();
    let Sizes { mut prompt, mut bound, .. } = sizes;
    if bound.images + found.images + found.documents.len() + found.text.len() == 0 {
        return Sizes { bound, ..sizes };
    }
    for text in found.text {
        let (tokens, size) = estimate_tokens_and_bytes(text);
        prompt += tokens;
        bound.text += size;
    }
    for data in found.documents {
        let pages = media::claude_pdf_pages(data);
        bound.pdf_pages.push(pages);
        // Four decoded bytes for each token.
        let estimate = data.map_or(0, |d| d.chars().count() as u64 * 3 / 16);
        prompt += claude_pdf_estimate(estimate, pages);
    }
    prompt += found.images as u64 * IMAGE_PART_TOKENS;
    bound.images += found.images;
    bound.image_dims.resize(bound.image_dims.len() + found.images, None);
    let completion = completion_size(prompt, extra);
    // The higher resolution affects the input only.
    prompt += bound.images as u64 * (CLAUDE_IMAGE_TOKENS - IMAGE_PART_TOKENS);
    Sizes { prompt, completion, bound }
}
