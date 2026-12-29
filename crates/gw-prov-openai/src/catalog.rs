//! The providers and models this crate knows.

use gw_types::{JsonText, Value};
use std::sync::LazyLock;

/// How a provider's requests are built.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Rules {
    /// OpenAI itself: known models only, with rules for each series.
    OpenAi,
    /// Another host for the OpenAI SDK.
    OpenAiHost,
    OpenRouter,
    /// A fixed list of models and a short list of options.
    Direct,
    /// The operator's own server.
    Customer,
}

/// One provider.
#[derive(Debug)]
pub(crate) struct Provider {
    pub name: &'static str,
    /// Without `/chat/completions`. Empty for the operator's own server.
    pub base: &'static str,
    pub accept: &'static str,
    /// Send `"stream":false` on buffered calls.
    pub stream_false: bool,
    pub rules: Rules,
    pub models: &'static [&'static str],
}

const JSON: &str = "application/json";
const ANY: &str = "*/*";

const fn direct(
    name: &'static str,
    base: &'static str,
    accept: &'static str,
    stream_false: bool,
    models: &'static [&'static str],
) -> Provider {
    Provider { name, base, accept, stream_false, rules: Rules::Direct, models }
}

const fn shared(
    name: &'static str,
    base: &'static str,
    accept: &'static str,
    stream_false: bool,
    rules: Rules,
) -> Provider {
    Provider { name, base, accept, stream_false, rules, models: &[] }
}

pub(crate) static PROVIDERS: [Provider; 14] = [
    shared("openai", "https://api.openai.com/v1", JSON, false, Rules::OpenAi),
    shared("vultr", "https://api.vultrinference.com/v1", JSON, false, Rules::OpenAiHost),
    shared("openrouter", "https://openrouter.ai/api/v1", ANY, true, Rules::OpenRouter),
    direct("xai", "https://api.x.ai/v1", ANY, true, &["grok-4.6", "grok-4.5", "grok-4.3"]),
    direct(
        "groq",
        "https://api.groq.com/openai/v1",
        ANY,
        true,
        &["llama-3.3-70b-versatile", GROQ_OSS, "llama-3.1-8b-instant"],
    ),
    direct(
        "deepseek",
        "https://api.deepseek.com/beta",
        ANY,
        true,
        &["deepseek-v4-flash", "deepseek-v4-pro"],
    ),
    direct(
        "mistral",
        "https://api.mistral.ai/v1",
        ANY,
        false,
        &["mistral-large-2512", MISTRAL_SMALL, "codestral-2508"],
    ),
    direct(
        "moonshot",
        "https://api.moonshot.ai/v1",
        JSON,
        false,
        &["kimi-k3.1-pro", "kimi-k3.1-pro-highspeed", KIMI_K3],
    ),
    direct(
        "minimax",
        "https://api.minimax.io/v1",
        ANY,
        true,
        &["MiniMax-M3", "MiniMax-M3.1-Flash"],
    ),
    direct(
        "zai",
        "https://api.z.ai/api/paas/v4",
        JSON,
        false,
        &["glm-5.3", "glm-5.3-flash", "glm-5.2", "glm-5.1", "glm-5", "glm-4.7"],
    ),
    direct(
        "nvidia",
        "https://integrate.api.nvidia.com/v1",
        JSON,
        false,
        &[
            "moonshotai/kimi-k3.1-pro",
            "z-ai/glm-5.3-flash",
            "minimaxai/minimax-m3.1-flash",
            "mistralai/mistral-large-4-1t-a52b",
            "nvidia/nemotron-3-ultra-550b-a55b",
            "nvidia/nemotron-3.5-super-vl-120b-a12b",
            "nvidia/nemotron-3.5-lightning-30b-a3b",
            "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning",
            "nvidia/nemotron-3.5-bolt-e4b",
        ],
    ),
    direct(
        "together_ai",
        "https://api.together.ai/v1",
        ANY,
        true,
        &["meta-llama/Llama-3.3-70B-Instruct-Turbo"],
    ),
    direct(
        "sarvam",
        "https://api.sarvam.ai/v2",
        JSON,
        false,
        &["sarvam-105b", "sarvam-105b-conversations"],
    ),
    shared("openai_compatible", "", JSON, false, Rules::Customer),
];

pub(crate) const GROQ_OSS: &str = "openai/gpt-oss-120b";
pub(crate) const MISTRAL_SMALL: &str = "mistral-small-2603";
pub(crate) const KIMI_K3: &str = "kimi-k3";

/// O-series models whose rules are known.
pub(crate) const OPENAI_REASONING: [&str; 3] = ["o3", "o3-2025-04-16", "o4-mini"];
/// Models that search the web. Each query may cost extra.
pub(crate) const OPENAI_SEARCH: [&str; 2] = ["gpt-5-search-api", "gpt-5-search-api-2025-10-14"];
/// Snapshots known to keep `tool_choice`.
pub(crate) const GPT5_TOOL_SNAPSHOTS: [&str; 9] = [
    "gpt-5-2025-08-07",
    "gpt-5-mini-2025-08-07",
    "gpt-5-nano-2025-08-07",
    "gpt-5.1-2025-11-13",
    "gpt-5.2-2025-12-11",
    "gpt-5.4-2026-03-05",
    "gpt-5.4-mini-2026-03-17",
    "gpt-5.4-nano-2026-03-17",
    "gpt-5.5-2026-04-23",
];
/// Models known to take a strict schema and temperature 0 without reasoning.
pub(crate) const SCHEMA_NO_REASONING: [&str; 15] = [
    "gpt-5.1",
    "gpt-5.1-2025-11-13",
    "gpt-5.2",
    "gpt-5.2-2025-12-11",
    "gpt-5.4",
    "gpt-5.4-2026-03-05",
    "gpt-5.4-mini",
    "gpt-5.4-mini-2026-03-17",
    "gpt-5.4-nano",
    "gpt-5.4-nano-2026-03-17",
    "gpt-5.5",
    "gpt-5.5-2026-04-23",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
];

pub(crate) fn provider(name: &str) -> Option<&'static Provider> {
    PROVIDERS.iter().find(|p| p.name == name)
}

/// The OpenAI Chat models of the bundled catalog, sorted. The file is the one Python bundles.
static OPENAI_CHAT: LazyLock<Vec<String>> = LazyLock::new(|| {
    let text = bytes::Bytes::from_static(include_bytes!("provider_catalog.json"));
    let catalog = JsonText::client(text).map_or(Value::Null, |text| text.value());
    let rows = catalog.get("providers").and_then(|p| p.get("openai")).and_then(Value::as_object);
    let chat = |row: &Value| row.get("mode").and_then(Value::as_str) == Some("chat");
    let rows = rows.unwrap_or_default().iter().filter(|(_, row)| chat(row));
    let mut names: Vec<String> = rows.map(|(name, _)| name.clone()).collect();
    names.sort_unstable();
    names
});

pub(crate) fn is_openai_chat(model: &str) -> bool {
    OPENAI_CHAT.binary_search_by(|name| name.as_str().cmp(model)).is_ok()
}

/// An ordinary text model that is newer than the catalog, by its name. Python's `new_model`:
/// `gpt-[5-9](\.[0-9]+)?(-[a-z0-9]+)*`, and none of the words below.
///
/// Models with these words charge for more than tokens or take other parameters.
pub(crate) fn is_new_model(model: &str) -> bool {
    const SPECIAL: [&str; 9] =
        ["search", "audio", "realtime", "live", "image", "transcribe", "tts", "video", "chat"];
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let word = |text: &str| {
        !text.is_empty() && text.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    };
    let Some(rest) = model.strip_prefix("gpt-") else { return false };
    let mut parts = rest.split('-');
    let version = parts.next().unwrap_or_default();
    let (major, minor) =
        version.split_once('.').map_or((version, None), |(major, minor)| (major, Some(minor)));
    matches!(major.as_bytes(), [b'5'..=b'9'])
        && minor.is_none_or(digits)
        && parts.all(word)
        && !SPECIAL.iter().any(|word| model.contains(word))
        && !is_openai_chat(model)
}

/// GPT-5 and GPT-6, which reason. Python's `_gpt5`.
pub(crate) fn is_gpt5(model: &str) -> bool {
    let last = model.rsplit('/').next().unwrap_or(model);
    (model.contains("gpt-5") || model.contains("gpt-6")) && !last.contains("gpt-5-chat")
}

pub(crate) fn is_o_series(model: &str) -> bool {
    matches!(model.as_bytes(), [b'o', b'0'..=b'9', ..])
}

/// A name that suggests an OpenAI model on another host.
pub(crate) fn looks_like_openai(model: &str) -> bool {
    is_o_series(model)
        || ["gpt-", "chatgpt", "text-", "davinci", "babbage", "ft:"]
            .iter()
            .any(|prefix| model.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalog_is_readable() {
        assert_eq!(OPENAI_CHAT.len(), 57);
        assert!(is_openai_chat("gpt-4o-mini") && !is_openai_chat("whisper-1"));
        for new in ["gpt-6.2-sol", "gpt-9", "gpt-7.15-a1-2027-01-02"] {
            assert!(is_new_model(new), "{new}");
        }
        for old in [
            "gpt-4.9",
            "gpt-5",
            "gpt-10",
            "gpt-6.",
            "gpt-6.x",
            "gpt-6-",
            "gpt-6--a",
            "gpt-6.2-Sol",
            "gpt-6.2_sol",
            "gpt-6.2-sol\n",
            "openai/gpt-6.2-sol",
            "gpt-6.2-search-api",
            "gpt-7-audio",
            "gpt-7-chat-latest",
        ] {
            assert!(!is_new_model(old), "{old}");
        }
        assert_eq!(PROVIDERS.iter().map(|p| p.models.len()).sum::<usize>(), 34);
    }
}
