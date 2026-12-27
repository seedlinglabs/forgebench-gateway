//! Images, speech, transcription and audio translation.
//!
//! | Module | Replaces in Python |
//! | --- | --- |
//! | [`upload`] | `providers/uploads.py`, `audio_upload.py`, `image_upload.py` |
//! | `images` | `providers/images.py`, `image_edits.py` |
//! | `speech` | `providers/speech.py` (OpenAI and ElevenLabs) |
//! | `audio` | `providers/transcription.py`, `mistral_transcription.py`, `deepgram.py`, `audio_translation.py` |
//! | `quantity` | the media part of `providers/unit_execution.py` |
//!
//! The pipeline reads an upload with [`upload::audio`] or [`upload::images`], looks up the alias
//! with [`upload::alias`], and then calls the [`Translator`] that [`register`] put in the table.
//! No request leaves this crate before its size is known and allowed, and no uploaded file is
//! copied except when several images share one request.

mod audio;
mod form;
mod images;
mod quantity;
mod reply;
mod speech;
mod text;
mod unicode;
pub mod upload;

pub use quantity::{Quantity, quantity};

use gw_types::{
    ApiRequest, AuthStyle, Body, Call, Destination, Family, GatewayError, Operation, Outbound,
    Prepared, PromptBound, Registry, Target, Translator,
};

/// What the operator configured.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Settings {
    /// `VOICE_MAX_AUDIO_SECONDS`.
    pub max_audio_seconds: u64,
    /// Whether any budget, minute limit or hook sees these calls. Without one, Python neither
    /// measures nor limits audio, and forwards files whose length it can't tell.
    pub metered: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { max_audio_seconds: gw_size::DEFAULT_MAX_AUDIO_SECONDS, metered: true }
    }
}

/// Every pair this crate serves.
pub const PAIRS: [(&str, Operation); 9] = [
    ("openai", Operation::ImageGenerations),
    ("openai", Operation::ImageEdits),
    ("openai", Operation::Speech),
    ("elevenlabs", Operation::Speech),
    ("openai", Operation::Transcriptions),
    ("groq", Operation::Transcriptions),
    ("mistral", Operation::Transcriptions),
    ("deepgram", Operation::Transcriptions),
    ("openai", Operation::Translations),
];

/// Add all translators. False if one of the pairs was already taken.
#[must_use]
pub fn register(table: &mut Registry, settings: Settings) -> bool {
    PAIRS.into_iter().fold(true, |free, (family, op)| {
        let media = Media { family: Family(family), op, settings };
        table.insert(media.family, op, Box::new(media)) && free
    })
}

/// The translator of one pair.
#[derive(Clone, Copy, Debug)]
struct Media {
    family: Family,
    op: Operation,
    settings: Settings,
}

/// A validated request, before it is sized.
struct Request {
    url: String,
    headers: Vec<(&'static str, String)>,
    auth: AuthStyle,
    body: Body,
    reply: reply::Format,
}

impl Translator for Media {
    /// Which Groq models exist is checked with the catalog, when the configuration is loaded.
    fn supports(&self, model: &str) -> bool {
        !model.is_empty() && text::strip(model) == model
    }

    fn prepare(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        let speech = self.op == Operation::Speech;
        if target.family != self.family
            || req.op != self.op
            || target.destination != Destination::Fixed
        {
            return Err(GatewayError::unsupported("Unsupported provider operation"));
        }
        if req.stream || streams(req) {
            return Err(GatewayError::unsupported("Invalid stream option"));
        }
        // Python validates speech first and everything else after sizing.
        let mut size = None;
        if self.settings.metered && !speech {
            size = Some(quantity(req, self.settings.max_audio_seconds)?);
        }
        let request = match self.op {
            Operation::Speech => speech::prepare(req, target)?,
            Operation::ImageGenerations => images::generation(req, target)?,
            Operation::ImageEdits => images::edit(req, target)?,
            Operation::Translations => audio::translation(req, target)?,
            _ => match self.family.0 {
                "mistral" => audio::mistral(req, target)?,
                "deepgram" => audio::deepgram(req, target)?,
                _ => audio::openai(req, target)?,
            },
        };
        if size.is_none() {
            size = match quantity(req, self.settings.max_audio_seconds) {
                Ok(size) => Some(size),
                Err(error) if self.settings.metered => return Err(error),
                Err(_) => None,
            };
        }
        let units = size.map(|q| (q.kind, q.count));
        let call = Call {
            op: self.op,
            alias: req.alias.clone(),
            family: self.family,
            upstream_model: target.model.as_str().into(),
            stream: false,
            prompt_tokens: 0,
            completion_tokens: 0,
            bound: PromptBound::default(),
            requested_output: None,
            full_input: None,
            units,
        };
        let reply = reply::Reader {
            format: request.reply,
            alias: req.alias.clone(),
            characters: units.map_or(0, |(_, count)| count),
        };
        Ok(Prepared {
            out: Outbound {
                url: request.url,
                headers: request.headers,
                auth: request.auth,
                body: request.body,
            },
            call,
            reply: Box::new(reply),
        })
    }
}

/// Whether the body has a `stream` that isn't `false`. In a form it is text, never a boolean.
fn streams(req: &ApiRequest) -> bool {
    match &req.upload {
        Some(upload) => upload.fields.iter().any(|(name, _)| name == "stream"),
        None => req.text.member_value("stream").is_some_and(|v| v.as_bool() != Some(false)),
    }
}

fn unsupported<T>(message: &'static str) -> Result<T, GatewayError> {
    Err(GatewayError::unsupported(message))
}

/// 413 with the plain body of a translator's refusal.
fn too_large(message: &'static str) -> GatewayError {
    GatewayError::local(gw_types::ErrorKind::Unsupported, 413, message)
}
