//! Transcription and translation of one audio file.

use crate::form::Form;
use crate::reply::Format;
use crate::text::visible;
use crate::text::{audio_name, audio_type, credential, deepgram_type, language, short};
use crate::upload::field;
use crate::{Request, too_large, unsupported};
use gw_types::text::{is_printable, strip};
use gw_types::{ApiRequest, AuthStyle, Body, GatewayError, Target, Upload, UploadFile};

const MAX_FILE_BYTES: usize = 25 * 1024 * 1024;

type Refusal<T> = Result<T, GatewayError>;

/// The messages differ only in one word.
struct Texts {
    fields: &'static str,
    model: &'static str,
    file: &'static str,
    large: &'static str,
    name: &'static str,
    mime: &'static str,
    format: &'static str,
    prompt: &'static str,
}

const TRANSCRIPTION: Texts = Texts {
    fields: "Unsupported transcription request fields",
    model: "Invalid transcription model",
    file: "Invalid transcription file",
    large: "Transcription file too large",
    name: "Invalid transcription filename",
    mime: "Invalid transcription content type",
    format: "Unsupported transcription response_format",
    prompt: "Invalid transcription prompt",
};
const TRANSLATION: Texts = Texts {
    fields: "Unsupported translation request fields",
    model: "Invalid translation model",
    file: "Invalid translation file",
    large: "Translation file too large",
    name: "Invalid translation filename",
    mime: "Invalid translation content type",
    format: "Unsupported translation response_format",
    prompt: "Invalid translation prompt",
};

/// The upload, if it has no text fields but these.
fn upload<'a>(req: &'a ApiRequest, known: &[&str], message: &'static str) -> Refusal<&'a Upload> {
    match &req.upload {
        Some(upload)
            if upload
                .fields
                .iter()
                .all(|(name, _)| name == "model" || known.contains(&&**name)) =>
        {
            Ok(upload)
        }
        _ => unsupported(message),
    }
}

fn audio<'a>(upload: &'a Upload, message: &'static str) -> Refusal<&'a UploadFile> {
    match upload.files.first() {
        Some(file) if !file.data.is_empty() => Ok(file),
        _ => unsupported(message),
    }
}

fn mime(file: &UploadFile) -> &str {
    file.mime.as_deref().filter(|m| !m.is_empty()).unwrap_or("application/octet-stream")
}

/// The checks that all multipart providers share.
fn checked<'a>(upload: &'a Upload, target: &Target, texts: &Texts) -> Refusal<&'a UploadFile> {
    if !credential(&target.key) {
        return unsupported("Invalid credential");
    }
    let file = audio(upload, texts.file)?;
    if file.data.len() > MAX_FILE_BYTES {
        return Err(too_large(texts.large));
    }
    if !file.filename.as_deref().is_some_and(audio_name) {
        return unsupported(texts.name);
    }
    if !audio_type(mime(file)) {
        return unsupported(texts.mime);
    }
    Ok(file)
}

fn format(name: &str, texts: &Texts) -> Refusal<()> {
    if matches!(name, "json" | "verbose_json") { Ok(()) } else { unsupported(texts.format) }
}

fn finish(url: &str, mut form: Form, file: &UploadFile, reply: Format) -> Request {
    form.file("file", file, mime(file), true);
    let (mime, body) = form.finish();
    Request {
        url: url.to_owned(),
        headers: vec![("content-type", mime)],
        auth: AuthStyle::Bearer,
        body,
        reply,
    }
}

/// OpenAI and Groq.
pub(crate) fn openai(req: &ApiRequest, target: &Target) -> Refusal<Request> {
    let texts = &TRANSCRIPTION;
    let openai = target.family.0 == "openai";
    let url = if openai {
        "https://api.openai.com/v1/audio/transcriptions"
    } else {
        "https://api.groq.com/openai/v1/audio/transcriptions"
    };
    let upload = upload(req, &["language", "prompt", "response_format"], texts.fields)?;
    if !short(&target.model, 256) || !short(&req.alias, 256) {
        return unsupported(texts.model);
    }
    let file = checked(upload, target, texts)?;
    let mut form = Form::new();
    form.field("model", &target.model);
    // The pinned Whisper adapter requests duration for metering. Groq keeps the provider
    // default unless the caller specifies a format.
    let output = field(upload, "response_format")
        .or((openai && target.model == "whisper-1").then_some("verbose_json"));
    if let Some(name) = output {
        format(name, texts)?;
        form.field("response_format", name);
    }
    if let Some(code) = field(upload, "language") {
        if !language(code) {
            return unsupported("Invalid transcription language");
        }
        form.field("language", code);
    }
    if let Some(prompt) = field(upload, "prompt") {
        if !short(prompt, 4000) {
            return unsupported(texts.prompt);
        }
        form.field("prompt", prompt);
    }
    let reply = Format::Transcription { verbose: output == Some("verbose_json") };
    Ok(finish(url, form, file, reply))
}

/// OpenAI Whisper, into English.
pub(crate) fn translation(req: &ApiRequest, target: &Target) -> Refusal<Request> {
    let texts = &TRANSLATION;
    let upload = upload(req, &["prompt", "response_format"], texts.fields)?;
    if target.model != "whisper-1" || !short(&req.alias, 256) {
        return unsupported(texts.model);
    }
    let file = checked(upload, target, texts)?;
    // Request duration for metering unless the caller explicitly chooses JSON.
    let output = field(upload, "response_format").unwrap_or("verbose_json");
    format(output, texts)?;
    let mut form = Form::new();
    form.field("model", &target.model);
    form.field("response_format", output);
    if let Some(prompt) = field(upload, "prompt") {
        if !short(prompt, 4000) {
            return unsupported(texts.prompt);
        }
        form.field("prompt", prompt);
    }
    let reply = Format::Translation { verbose: output == "verbose_json" };
    Ok(finish("https://api.openai.com/v1/audio/translations", form, file, reply))
}

/// Voxtral.
pub(crate) fn mistral(req: &ApiRequest, target: &Target) -> Refusal<Request> {
    let texts = &TRANSCRIPTION;
    let known = ["language", "response_format", "diarize", "timestamp_granularities"];
    let upload = upload(req, &known, texts.fields)?;
    if [&*target.model, &*req.alias].iter().any(|name| !short(name, 256) || !is_printable(name)) {
        return unsupported(texts.model);
    }
    let file = checked(upload, target, texts)?;
    let mut form = Form::new();
    form.field("model", &target.model);
    let timestamps = field(upload, "timestamp_granularities");
    if let Some(kind) = timestamps {
        if kind != "segment" {
            return unsupported("Expected segment timestamps");
        }
        form.field("timestamp_granularities", kind);
    }
    if let Some(flag) = field(upload, "diarize") {
        if !matches!(flag, "true" | "false") {
            return unsupported("Invalid diarize option");
        }
        if flag == "true" && timestamps.is_none() {
            return unsupported("Diarization requires segment timestamps");
        }
        form.field("diarize", flag);
    }
    if let Some(code) = field(upload, "language") {
        if !language(code) {
            return unsupported("Invalid transcription language");
        }
        form.field("language", code);
    }
    if let Some(name) = field(upload, "response_format") {
        format(name, texts)?;
        form.field("response_format", name);
    }
    let url = "https://api.mistral.ai/v1/audio/transcriptions";
    let mut request = finish(url, form, file, Format::Mistral);
    request.headers.push(("accept", "application/json".to_owned()));
    Ok(request)
}

/// Deepgram takes the bare file and has its options in the URL.
// LiteLLM 1.105.1, llms/deepgram/audio_transcription/transformation.py
pub(crate) fn deepgram(req: &ApiRequest, target: &Target) -> Refusal<Request> {
    let texts = &TRANSCRIPTION;
    let upload = upload(req, &["language", "prompt", "response_format"], texts.fields)?;
    let filename = upload.files.first().and_then(|file| file.filename.as_deref());
    if [&*target.model, &*req.alias, filename.unwrap_or_default()]
        .iter()
        .any(|name| !visible(name) || !is_printable(name))
    {
        return unsupported("Invalid transcription model or filename");
    }
    if !credential(&target.key) {
        return unsupported("Invalid credential");
    }
    let file = audio(upload, texts.file)?;
    let mime = mime(file);
    // Browser recordings can include codec parameters. Send only the media type.
    let kind = strip(mime.split(';').next().unwrap_or_default());
    if !mime.bytes().all(|b| (b' '..=b'~').contains(&b)) || !deepgram_type(kind) {
        return unsupported(texts.mime);
    }
    if field(upload, "prompt").is_some() {
        return unsupported("Deepgram does not support prompt");
    }
    format(field(upload, "response_format").unwrap_or("json"), texts)?;
    let mut url = "https://api.deepgram.com/v1/listen?model=".to_owned();
    quote(&target.model, &mut url);
    let code = field(upload, "language");
    if let Some(code) = code {
        if !locale(code) {
            return unsupported("Invalid transcription language");
        }
        url += "&language=";
        url += code;
    }
    Ok(Request {
        url,
        headers: vec![("content-type", kind.to_owned())],
        auth: AuthStyle::DeepgramToken,
        body: Body::Owned(file.data.clone()),
        reply: Format::Deepgram { language: code.map(Into::into) },
    })
}

/// `[A-Za-z]{2,3}(-[A-Za-z0-9]{2,8})*`, up to 35 characters. Nothing in it needs quoting.
fn locale(text: &str) -> bool {
    let mut parts = text.split('-');
    text.len() <= 35
        && parts.next().is_some_and(|p| {
            (2..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphabetic())
        })
        && parts.all(|p| (2..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// `urllib.parse.quote_plus`.
fn quote(text: &str, out: &mut String) {
    for b in text.bytes() {
        match b {
            b' ' => out.push('+'),
            b'_' | b'.' | b'-' | b'~' => out.push(char::from(b)),
            _ if b.is_ascii_alphanumeric() => out.push(char::from(b)),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
}
