//! Which operation a model serves instead of Chat, if its provider and name leave no doubt.
//!
//! The names are LiteLLM's modes, plus `messages`. The operator chooses Azure deployment names, so
//! they say nothing.

use gw_policy_config::catalog;

/// `.+` in Python: one or more characters on one line.
fn some(text: &str) -> bool {
    !text.is_empty() && !text.contains('\n')
}

/// `base` followed by `.+`
fn starts(model: &str, base: &str) -> bool {
    model.strip_prefix(base).is_some_and(some)
}

/// `base(?:-.+)?`
fn is_or_dashed(model: &str, base: &str) -> bool {
    model.strip_prefix(base).is_some_and(|rest| rest.is_empty() || starts(rest, "-"))
}

/// `v[0-9]+\.[0-9]+`
fn is_version(text: &str) -> bool {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit());
    let version = text.strip_prefix('v').and_then(|v| v.split_once('.'));
    version.is_some_and(|(major, minor)| digits(major) && digits(minor))
}

/// `[a-zA-Z0-9][a-zA-Z0-9_.-]*`
pub(crate) fn is_id(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphanumeric())
        && text.bytes().all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
}

fn google_embedding(model: &str) -> bool {
    [
        "gemini-embedding-",
        "text-embedding-",
        "text-multilingual-embedding-",
        "embedding-",
        "textembedding-gecko@",
    ]
    .iter()
    .any(|base| model.strip_prefix(base).is_some_and(is_id))
}

/// The operation, or `None` for Chat and for anything unknown.
pub fn non_chat_mode(family: &str, model: &str) -> Option<&'static str> {
    let one_of = |models: &[&str]| models.contains(&model);
    let sized = |base: &str| {
        let size = model.strip_prefix(base).and_then(|rest| rest.strip_suffix('b'));
        size.is_some_and(|size| matches!(size, "0p6" | "4" | "8"))
    };
    let pick = |rules: &[(bool, &'static str)]| {
        rules.iter().find(|(matches, _)| *matches).map(|(_, mode)| *mode)
    };
    match family {
        "openai_compatible_embeddings" | "deepinfra" => Some("embedding"),
        "openai_compatible_responses" | "bedrock_mantle" => Some("responses"),
        "anthropic_compatible" => Some("messages"),
        "deepgram" => Some("audio_transcription"),
        "elevenlabs" => Some("audio_speech"),
        "gemini" | "vertex" => google_embedding(model).then_some("embedding"),
        // Pro and Codex names alone do not say which API a model has.
        "openai" if catalog().mode("openai", model) == Some("responses") => Some("responses"),
        "openai" => pick(&[
            (starts(model, "text-embedding-"), "embedding"),
            (
                starts(model, "gpt-image-")
                    || one_of(&["chatgpt-image-latest", "dall-e-2", "dall-e-3"]),
                "image_generation",
            ),
            (
                is_or_dashed(model, "tts-1") || is_or_dashed(model, "gpt-4o-mini-tts"),
                "audio_speech",
            ),
            (
                one_of(&["whisper-1", "gpt-transcribe"])
                    || is_or_dashed(model, "gpt-4o-transcribe")
                    || is_or_dashed(model, "gpt-4o-mini-transcribe"),
                "audio_transcription",
            ),
            (starts(model, "omni-moderation-"), "moderation"),
        ]),
        "fireworks_ai" => pick(&[
            (
                one_of(&[
                    "nomic-ai/nomic-embed-text-v1",
                    "nomic-ai/nomic-embed-text-v1.5",
                    "thenlper/gte-base",
                    "thenlper/gte-large",
                    "WhereIsAI/UAE-Large-V1",
                ]) || sized("accounts/fireworks/models/qwen3-embedding-"),
                "embedding",
            ),
            (
                sized("accounts/fireworks/models/qwen3-reranker-")
                    || sized("fireworks/qwen3-reranker-"),
                "rerank",
            ),
        ]),
        "groq" => {
            one_of(&["whisper-large-v3", "whisper-large-v3-turbo"]).then_some("audio_transcription")
        }
        "cohere" => {
            let language = |rest: &'_ str| -> Option<usize> {
                ["english-", "multilingual-"]
                    .iter()
                    .find(|l| rest.starts_with(**l))
                    .map(|l| l.len())
            };
            let embeds = model.strip_prefix("embed-").is_some_and(|rest| {
                let rest = match language(rest).and_then(|at| rest.get(at..)) {
                    Some(rest) => rest.strip_prefix("light-").unwrap_or(rest),
                    None => rest,
                };
                is_version(rest)
            });
            let ranks = model.strip_prefix("rerank-").is_some_and(|rest| {
                let rest = language(rest).and_then(|at| rest.get(at..)).unwrap_or(rest);
                let fast = rest.strip_suffix("-fast").or_else(|| rest.strip_suffix("-pro"));
                is_version(fast.unwrap_or(rest))
            });
            pick(&[(embeds, "embedding"), (ranks, "rerank")])
        }
        "jina_ai" => pick(&[
            (starts(model, "jina-embeddings-"), "embedding"),
            (starts(model, "jina-reranker-"), "rerank"),
        ]),
        "mistral" => pick(&[
            (
                is_or_dashed(model, "mistral-embed") || is_or_dashed(model, "codestral-embed"),
                "embedding",
            ),
            (starts(model, "mistral-moderation-"), "moderation"),
            (starts(model, "mistral-ocr-"), "ocr"),
            (one_of(&["voxtral-mini-2602", "voxtral-mini-latest"]), "audio_transcription"),
        ]),
        "together_ai" => {
            let model = model.strip_prefix("BAAI/").or_else(|| model.strip_prefix("baai/"));
            let known = ["bge-base-en-v1.5", "bge-large-en-v1.5", "bge-m3"];
            model.is_some_and(|model| known.contains(&model)).then_some("embedding")
        }
        "voyage" => {
            pick(&[(starts(model, "voyage-"), "embedding"), (starts(model, "rerank-"), "rerank")])
        }
        _ => None,
    }
}
