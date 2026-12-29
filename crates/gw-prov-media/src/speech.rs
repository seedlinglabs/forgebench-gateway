//! Speech from OpenAI and ElevenLabs.

use crate::images::with_model;
use crate::reply::Format;
use crate::text::{credential, quoted, visible};
use crate::{Request, unsupported};
use gw_size::MAX_SPEECH_CHARACTERS;
use gw_types::text::strip;
use gw_types::{ApiRequest, AuthStyle, Body, GatewayError, Target, Value};

// LiteLLM 1.105.1, llms/elevenlabs/text_to_speech/transformation.py
const VOICES: [(&str, &str); 10] = [
    ("alloy", "21m00Tcm4TlvDq8ikWAM"),
    ("amber", "5Q0t7uMcjvnagumLfvZi"),
    ("ash", "AZnzlk1XvdvUeBnXmlld"),
    ("august", "D38z5RcWu1voky8WS1ja"),
    ("blue", "2EiwWnXFnvU5JabPnv8n"),
    ("coral", "9BWtsMINqrJLrRacOk9x"),
    ("lily", "EXAVITQu4vr4xnSDxMaL"),
    ("onyx", "29vD33N1CtxCmqQRPOHJ"),
    ("sage", "CwhRBWXzGAHq8TQ4Fs17"),
    ("verse", "CYw3kZ02Hs0563khs1Fj"),
];

pub(crate) fn prepare(req: &ApiRequest, target: &Target) -> Result<Request, GatewayError> {
    let known = ["model", "input", "voice", "response_format", "speed"];
    if !req.text.members().all(|(name, _)| known.contains(&name)) {
        return unsupported("Unsupported speech request fields");
    }
    if !visible(&target.model) || !visible(&req.alias) {
        return unsupported("Invalid speech model");
    }
    if !credential(&target.key) {
        return unsupported("Invalid credential");
    }
    let (input, voice) = (req.text.member_value("input"), req.text.member_value("voice"));
    let long = |text: &str, limit: usize| text.chars().nth(limit).is_some();
    if !input
        .as_ref()
        .and_then(Value::as_str)
        .is_some_and(|t| visible(t) && !long(t, MAX_SPEECH_CHARACTERS))
    {
        return unsupported("Invalid speech input");
    }
    let Some(voice) =
        voice.as_ref().and_then(Value::as_str).filter(|v| visible(v) && !long(v, 128))
    else {
        return unsupported("Invalid speech voice");
    };
    let speed = req.text.member_value("speed");
    if let Some(speed) = &speed
        && !speed.as_number().map(|n| n.as_f64()).is_some_and(|n| n > 0.0 && n <= 4.0)
    {
        return unsupported("Invalid speech speed");
    }
    let format = req.text.member_value("response_format");
    let name = format.as_ref().map_or(Some("mp3"), Value::as_str);
    let output = match name {
        Some("mp3") => Some("mp3_44100_128"),
        Some("pcm") => Some("pcm_44100"),
        Some("opus") => Some("opus_48000_128"),
        Some("wav" | "flac" | "aac") => None,
        _ => return unsupported("Invalid speech response_format"),
    };
    let headers = vec![("content-type", "application/json".to_owned())];
    if target.family.0 == "openai" {
        return Ok(Request {
            url: "https://api.openai.com/v1/audio/speech".to_owned(),
            headers,
            auth: AuthStyle::Bearer,
            body: with_model(req, target)?,
            reply: Format::Speech,
        });
    }

    let Some(output) = output else {
        return unsupported("Unsupported ElevenLabs response_format");
    };
    let voice = strip(voice);
    if voice.is_empty()
        || !voice.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return unsupported("Invalid ElevenLabs voice ID");
    }
    let voice = VOICES
        .iter()
        .find(|(name, _)| voice.eq_ignore_ascii_case(name))
        .map_or(voice, |(_, id)| *id);
    let mut url = format!("https://api.elevenlabs.io/v1/text-to-speech/{voice}");
    if format.is_some() {
        url += "?output_format=";
        url += output;
    }
    // The text and the number go on as the client wrote them.
    let raw = |name| {
        req.text.member(name).and_then(|span| req.text.bytes().get(span)).unwrap_or_default()
    };
    let mut body = [b"{\"text\":", raw("input"), b",\"model_id\":"].concat();
    body.extend_from_slice(quoted(&target.model).as_bytes());
    if speed.is_some() {
        body.extend_from_slice(b",\"voice_settings\":{\"speed\":");
        body.extend_from_slice(raw("speed"));
        body.push(b'}');
    }
    body.push(b'}');
    Ok(Request {
        url,
        headers,
        auth: AuthStyle::XiApiKey,
        body: Body::Owned(body.into()),
        reply: Format::Speech,
    })
}
