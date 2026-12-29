//! OpenAI image generation and edits.

use crate::form::Form;
use crate::reply::Format;
use crate::text::{credential, extension, quoted, visible};
use crate::{Request, too_large, unsupported};
use gw_types::{
    ApiRequest, AuthStyle, Body, GatewayError, Number, PyStyle, Splice, Target, UploadFile, Value,
    py_dumps,
};

type Options = &'static [(&'static str, &'static [&'static str])];

// Parameter families from LiteLLM 1.105.1 llms/openai/image_generation.
const GPT: Options = &[
    ("background", &["auto", "transparent", "opaque"]),
    ("moderation", &["auto", "low"]),
    ("output_format", &["png", "jpeg", "webp"]),
    ("quality", &["auto", "low", "medium", "high"]),
    ("size", &["auto", "1024x1024", "1536x1024", "1024x1536"]),
];
const DALLE_2: Options = &[
    ("quality", &["standard"]),
    ("size", &["256x256", "512x512", "1024x1024"]),
    ("response_format", &["url", "b64_json"]),
];
const DALLE_3: Options = &[
    ("quality", &["standard", "hd"]),
    ("size", &["1024x1024", "1792x1024", "1024x1792"]),
    ("response_format", &["url", "b64_json"]),
    ("style", &["natural", "vivid"]),
];

/// Fields of a request, whichever way they came.
type Fields = [(String, Value)];

fn get<'a>(fields: &'a Fields, name: &str) -> Option<&'a Value> {
    fields.iter().find(|(key, _)| key == name).map(|(_, value)| value)
}

fn whole(value: &Value) -> Option<u64> {
    value.as_number().filter(|n| n.is_int())?.as_u64()
}

fn validate(fields: &Fields, alias: &str, target: &Target) -> Result<(), GatewayError> {
    let model = &*target.model;
    let text = |name| get(fields, name).and_then(Value::as_str);
    if !visible(alias) || !visible(model) {
        return unsupported("Invalid image model");
    }
    if !credential(&target.key) {
        return unsupported("Invalid credential");
    }
    if !text("prompt").is_some_and(visible)
        || get(fields, "user").is_some() && !text("user").is_some_and(visible)
    {
        return unsupported("Invalid image prompt or user");
    }
    let most = if model == "dall-e-3" { 1 } else { 10 };
    if get(fields, "n").is_some_and(|n| !whole(n).is_some_and(|n| (1..=most).contains(&n))) {
        return unsupported("Invalid image count");
    }
    let gpt = model.starts_with("gpt-image-") || model == "chatgpt-image-latest";
    let options = match model {
        _ if gpt => GPT,
        "dall-e-2" => DALLE_2,
        "dall-e-3" => DALLE_3,
        _ => return unsupported("Unsupported image model"),
    };
    if gpt {
        if let Some(compression) = get(fields, "output_compression")
            && (whole(compression).is_none_or(|c| c > 100)
                || !matches!(text("output_format"), Some("jpeg" | "webp")))
        {
            return unsupported("Invalid output compression");
        }
        if text("background") == Some("transparent") && text("output_format") == Some("jpeg") {
            return unsupported("JPEG does not support transparency");
        }
    }
    // The caller has already refused any `stream` other than false.
    if !fields.iter().all(|(name, _)| {
        matches!(&**name, "model" | "prompt" | "user" | "n" | "stream")
            || gpt && name == "output_compression"
            || options.iter().any(|(option, _)| option == name)
    }) {
        return unsupported("Unsupported image generation controls");
    }
    for (name, choices) in options {
        if get(fields, name)
            .is_some_and(|value| !value.as_str().is_some_and(|v| choices.contains(&v)))
        {
            return Err(GatewayError::unsupported(format!("Invalid image {name}")));
        }
    }
    Ok(())
}

pub(crate) fn generation(req: &ApiRequest, target: &Target) -> Result<Request, GatewayError> {
    let body = req.text.value();
    validate(body.as_object().unwrap_or_default(), &req.alias, target)?;
    let body = if body.get("stream").is_some() {
        // Taking a member out is simpler to get right on the parsed body.
        let mut body = body;
        body.set("model", (&*target.model).into());
        body.remove("stream");
        let text = py_dumps(&body, PyStyle::CompactUnicode)
            .map_err(|_| GatewayError::unsupported("Invalid image request"))?;
        Body::Owned(text.into())
    } else {
        with_model(req, target)?
    };
    Ok(Request {
        url: "https://api.openai.com/v1/images/generations".to_owned(),
        headers: vec![("content-type", "application/json".to_owned())],
        auth: AuthStyle::Bearer,
        body,
        reply: Format::Images { edit: false },
    })
}

/// The client's own bytes with the provider's model name.
pub(crate) fn with_model(req: &ApiRequest, target: &Target) -> Result<Body, GatewayError> {
    let Some(span) = req.text.member("model") else { return unsupported("Invalid model") };
    let mut body = Splice::new(req.text.bytes().clone());
    body.replace(span, quoted(&target.model).into());
    Ok(Body::Spliced(body))
}

/// The type of an image that is fit to send.
fn image(file: &UploadFile, png_only: bool) -> Result<&'static str, GatewayError> {
    let mime = match file.filename.as_deref().and_then(extension) {
        Some(e) if e.eq_ignore_ascii_case("png") => "image/png",
        Some(e) if e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg") => "image/jpeg",
        Some(e) if e.eq_ignore_ascii_case("webp") => "image/webp",
        _ => return unsupported("Invalid image file"),
    };
    if file.mime.as_deref() != Some(mime)
        || (png_only && mime != "image/png")
        || file.data.is_empty()
    {
        return unsupported("Invalid image file");
    }
    if file.data.len() >= (if png_only { 4 } else { 50 }) << 20 {
        return Err(too_large("Image file too large"));
    }
    Ok(mime)
}

pub(crate) fn edit(req: &ApiRequest, target: &Target) -> Result<Request, GatewayError> {
    let Some(upload) = &req.upload else { return unsupported("Unsupported image edit request") };
    let model = &*target.model;
    let given = |name: &str| upload.fields.iter().find(|(key, _)| key == name).map(|(_, v)| &**v);
    if model == "dall-e-3" || given("moderation").is_some() {
        return unsupported("Unsupported image edit request");
    }
    let fields: Vec<(String, Value)> = upload
        .fields
        .iter()
        .filter(|(name, _)| name != "input_fidelity")
        .map(|(name, value)| {
            let number = matches!(&**name, "n" | "output_compression")
                .then(|| value.parse::<u64>().ok())
                .flatten();
            let value = number.map_or_else(|| Value::from(&**value), |n| Number::from(n).into());
            (name.clone(), value)
        })
        .collect();
    validate(&fields, &req.alias, target)?;
    let dalle = model == "dall-e-2";
    let fidelity = given("input_fidelity");
    if let Some(value) = fidelity
        && (dalle || model == "gpt-image-1-mini" || !matches!(value, "low" | "high"))
    {
        return unsupported("Invalid input fidelity");
    }

    // LiteLLM 1.105.1 llms/openai/image_edit uses image[] even for one GPT input.
    let (images, mask): (Vec<_>, Vec<_>) = upload.files.iter().partition(|f| f.name != "mask");
    if !(1..=if dalle { 1 } else { 16 }).contains(&images.len()) {
        return unsupported("Invalid number of input images");
    }
    let name = if dalle { "image" } else { "image[]" };
    let mut files = Vec::with_capacity(upload.files.len());
    for file in images {
        files.push((name, file, image(file, dalle)?));
    }
    for file in mask {
        files.push(("mask", file, image(file, true)?));
    }

    let mut form = Form::new();
    for (name, value) in &fields {
        match value {
            _ if name == "model" => form.field(name, model),
            Value::String(text) => form.field(name, text),
            Value::Number(n) => form.field(name, n.as_str()),
            _ => {}
        }
    }
    if let Some(value) = fidelity {
        form.field("input_fidelity", value);
    }
    let largest = files.iter().map(|(_, file, _)| file.data.len()).max().unwrap_or_default();
    for (name, file, mime) in files {
        form.file(name, file, mime, file.data.len() == largest);
    }
    let (mime, body) = form.finish();
    Ok(Request {
        url: "https://api.openai.com/v1/images/edits".to_owned(),
        headers: vec![("content-type", mime)],
        auth: AuthStyle::Bearer,
        body,
        reply: Format::Images { edit: true },
    })
}
