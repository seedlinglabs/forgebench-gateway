//! How large a request is, before it is sent.
//!
//! These numbers hold customers' money, so they are integer-equal to the Python gateway. Three
//! ways in:
//!
//! - [`token_sizes`] works on parsed values and covers every shape.
//! - [`scan_request`] checks raw JSON and sizes it in the same pass. It declines what it doesn't
//!   know, and then the first one applies.
//! - [`estimate_tokens`], [`probe_seconds`] and [`pdf_pages`] are for calls that are not priced by
//!   prompt tokens.
//!
//! Attachments are hostile input. Every parser here is linear in the size of the file and none
//! panics.

mod audio;
mod base64;
mod counter;
mod document;
mod extent;
mod json_size;
mod masks;
mod media;
mod prompt;
mod scan;
mod text;
mod token_count;
mod tokenizer;
mod unicode;
mod unicode_tables;

pub use audio::{AudioError, DEFAULT_MAX_AUDIO_SECONDS, Seconds, looks_like_audio, probe_seconds};
pub use counter::{CountError, CountRequest, MAX_COUNT_BYTES, TokenCounter};
pub use document::{Inline, inline_bytes, pdf_pages};
pub use extent::{measure, text_ceiling};
pub use media::{
    AUDIO_TOKENS_PER_SECOND, CLAUDE_IMAGE_TOKENS, Dims, MAX_SPEECH_CHARACTERS, billed_image_tokens,
    image_dims, inline_image_dims,
};
pub use prompt::{
    Bound, Ceiling, Extra, SizeError, Sizes, claude_media_sizes, completion_size,
    has_cache_control, token_sizes, usage_from_messages, with_images,
};
pub use scan::{Api, Member, ScanError, Scanned, scan_request};
pub use text::{PieceCount, estimate_tokens, estimate_tokens_and_bytes};
pub use token_count::{InvalidTokenInput, count_tokens};
pub use tokenizer::{Encoding, OfflineTokenizers, VocabularyError};
