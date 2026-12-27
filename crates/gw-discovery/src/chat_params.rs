//! Optional Chat parameters each provider's adapter accepts.
//!
//! Python finds them by trying each one on its encoders. The answers for closed model lists are in
//! `chat_params_table.rs`. The rules here cover providers that accept any well-formed model name.

use crate::chat_params_table as table;
use crate::modes::is_id;
use crate::text;

/// Names in order, or `None` if the target has no native Chat adapter.
///
/// It describes ordinary text Chat. Whether the provider accepts a combination is another matter.
pub fn supported_params(family: &str, model: &str) -> Option<&'static [&'static str]> {
    if model.is_empty() || text::strip(model) != model {
        return None;
    }
    let at = table::MODELS.binary_search_by(|row| (row.0, row.1).cmp(&(family, model)));
    if let Some((_, _, params)) = at.ok().and_then(|at| table::MODELS.get(at)) {
        return Some(params);
    }
    match family {
        "anthropic" => model.strip_prefix("claude-").and_then(|rest| {
            let valid = !rest.is_empty()
                && rest.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c));
            valid.then_some(table::ANTHROPIC)
        }),
        "azure" => Some(table::AZURE),
        "azureai" => Some(table::AZUREAI),
        "bedrock" => Some(table::BEDROCK),
        "cohere" => Some(table::COHERE),
        "gemini" => match model {
            "gemini-robotics-er-2-preview" => Some(table::ROBOTICS),
            "gemini-gemma-2-27b-it" | "gemini-gemma-2-9b-it" => Some(table::GEMMA_2),
            "gemini-flash-latest" | "gemini-flash-lite-latest" | "gemini-pro-latest" => {
                Some(table::GEMINI_3)
            }
            _ => gemini(model),
        },
        "vertex" => gemini(model),
        _ => None,
    }
}

/// `gemini-(?:2\.5|3(?:\.[0-9]+)?)-[a-zA-Z0-9][a-zA-Z0-9_.-]*`
fn gemini(model: &str) -> Option<&'static [&'static str]> {
    let (version, name) = model.strip_prefix("gemini-")?.split_once('-')?;
    if !is_id(name) {
        return None;
    }
    if version == "2.5" {
        // This one preview has no penalties.
        let preview = name == "pro-preview-06-05";
        return Some(if preview { table::GEMINI_3 } else { table::GEMINI_2_5 });
    }
    let minor = version.strip_prefix('3')?;
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|c| c.is_ascii_digit());
    (minor.is_empty() || minor.strip_prefix('.').is_some_and(digits)).then_some(table::GEMINI_3)
}
