//! Model lists and character classes, embedded as data.
//!
//! `data/provider_catalog.json` is the Python package's own file. `data/tables.json` is written by
//! `tests/tables.py` from the lists in the Python code. The differential test compares both.

use crate::json::{self, Json};
use crate::text;
use crate::whole::to_u64;
use gw_types::{ConfigError, Family};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

/// The bundled model catalog, byte for byte.
pub const CATALOG_JSON: &str = include_str!("../data/provider_catalog.json");
/// The longest reply and the context window of each model whose provider publishes them.
const LIMITS_JSON: &str = include_str!("../data/max_output_tokens.json");
const TABLES_JSON: &str = include_str!("../data/tables.json");

type Set = BTreeSet<&'static str>;

/// Provider, then model, then mode, such as `chat`.
#[derive(Debug, Default)]
pub struct Catalog {
    providers: BTreeMap<String, BTreeMap<String, String>>,
}

impl Catalog {
    /// The mode of one model.
    pub fn mode(&self, provider: &str, model: &str) -> Option<&str> {
        self.providers.get(provider)?.get(model).map(String::as_str)
    }

    /// True for a text Chat model.
    pub fn is_chat(&self, provider: &str, model: &str) -> bool {
        self.mode(provider, model) == Some("chat")
    }

    /// Every model of one provider with its mode, in name order.
    pub fn models(&self, provider: &str) -> impl Iterator<Item = (&str, &str)> {
        let models = self.providers.get(provider).into_iter().flatten();
        models.map(|(model, mode)| (model.as_str(), mode.as_str()))
    }
}

#[derive(Debug, Default)]
pub(crate) struct Unicode {
    pub space: Vec<(u32, u32)>,
    pub decimal: Vec<(u32, u32)>,
    pub unprintable: Vec<(u32, u32)>,
    pub nfkc_delimiters: Vec<(u32, u32)>,
}

#[derive(Debug, Default)]
pub(crate) struct Tables {
    pub providers: Set,
    pub operations: Set,
    pub strategies: Vec<&'static str>,
    pub direct_models: BTreeMap<&'static str, Set>,
    pub endpoint_providers: Set,
    pub vertex_express: Set,
    pub mantle: Set,
    pub vertex_global: Set,
    pub openai_reasoning: Set,
    pub stored: Set,
    pub stored_text: Set,
    pub batch_chat: Set,
    pub batch_embeddings: Set,
    unicode: Unicode,
}

type ModelLimits = BTreeMap<String, BTreeMap<String, (u64, u64)>>;

struct Data {
    tables: Tables,
    limits: ModelLimits,
    catalog: Catalog,
    complete: bool,
}

fn data() -> &'static Data {
    static DATA: OnceLock<Data> = OnceLock::new();
    DATA.get_or_init(|| match (read_tables(), read_limits(), read_catalog()) {
        (Some(tables), Some(limits), Some(catalog)) => {
            Data { tables, limits, catalog, complete: true }
        }
        _ => Data {
            tables: Tables::default(),
            limits: ModelLimits::default(),
            catalog: Catalog::default(),
            complete: false,
        },
    })
}

pub(crate) fn tables() -> &'static Tables {
    &data().tables
}

pub(crate) fn unicode() -> &'static Unicode {
    &data().tables.unicode
}

/// The bundled model catalog.
pub fn catalog() -> &'static Catalog {
    &data().catalog
}

/// Refuse to start on damaged embedded data. A test keeps this from happening.
pub(crate) fn check() -> Result<(), ConfigError> {
    if data().complete {
        return Ok(());
    }
    Err(ConfigError("Missing or invalid bundled model catalog".into()))
}

/// The longest reply and the context window of a model. Azure's names say nothing about the model.
pub(crate) fn model_limits(provider: &str, model: &str) -> Option<(u64, u64)> {
    let provider = match provider {
        "vertex" | "vertex_express" => "gemini",
        other => other,
    };
    data().limits.get(provider)?.get(model).copied()
}

fn read_limits() -> Option<ModelLimits> {
    let root = json::parse(LIMITS_JSON, false).ok()?;
    let mut providers = BTreeMap::new();
    for (provider, models) in root.as_object()? {
        let mut limits = BTreeMap::new();
        for (model, pair) in models.as_object()? {
            let [reply, window] = pair.as_array()? else { return None };
            let number = |value: &Json| to_u64(value, "").ok();
            limits.insert(model.get()?.to_owned(), (number(reply)?, number(window)?));
        }
        providers.insert(provider.get()?.to_owned(), limits);
    }
    Some(providers)
}

fn read_catalog() -> Option<Catalog> {
    let root = json::parse(CATALOG_JSON, false).ok()?;
    let mut providers = BTreeMap::new();
    for (provider, models) in json::member(root.as_object()?, "providers")?.as_object()? {
        let mut modes = BTreeMap::new();
        for (model, row) in models.as_object()? {
            let mode = json::member(row.as_object()?, "mode")?.as_str()?;
            modes.insert(model.get()?.to_owned(), mode.to_owned());
        }
        providers.insert(provider.get()?.to_owned(), modes);
    }
    Some(Catalog { providers })
}

fn read_tables() -> Option<Tables> {
    // Read once for the life of the process, so that names can be plain static text.
    let root: &'static Json = Box::leak(Box::new(json::parse(TABLES_JSON, false).ok()?));
    let root = root.as_object()?;
    let list = |name: &str| strings(json::member(root, name)?);
    let set = |name: &str| Some(list(name)?.into_iter().collect::<Set>());
    let mut direct_models = BTreeMap::new();
    for (family, models) in json::member(root, "direct_models")?.as_object()? {
        direct_models.insert(family.get()?, strings(models)?.into_iter().collect());
    }
    Some(Tables {
        providers: set("providers")?,
        operations: set("operations")?,
        strategies: list("strategies")?,
        direct_models,
        endpoint_providers: set("endpoint_providers")?,
        vertex_express: set("vertex_express")?,
        mantle: set("mantle")?,
        vertex_global: set("vertex_global")?,
        openai_reasoning: set("openai_reasoning")?,
        stored: set("stored")?,
        stored_text: set("stored_text")?,
        batch_chat: set("batch_chat")?,
        batch_embeddings: set("batch_embeddings")?,
        unicode: Unicode {
            space: ranges(json::member(root, "space")?)?,
            decimal: ranges(json::member(root, "decimal")?)?,
            unprintable: ranges(json::member(root, "unprintable")?)?,
            nfkc_delimiters: ranges(json::member(root, "nfkc_delimiters")?)?,
        },
    })
}

fn strings(value: &'static Json) -> Option<Vec<&'static str>> {
    value.as_array()?.iter().map(Json::as_str).collect()
}

fn ranges(value: &Json) -> Option<Vec<(u32, u32)>> {
    let point = |value: &Json| match value {
        Json::Int(json::Int::Small(code)) => u32::try_from(*code).ok(),
        _ => None,
    };
    let pair = |value: &Json| match value.as_array()? {
        [first, last] => Some((point(first)?, point(last)?)),
        _ => None,
    };
    value.as_array()?.iter().map(pair).collect()
}

/// The interned provider prefix, if this gateway knows it.
pub(crate) fn family(name: &str) -> Option<Family> {
    tables().providers.get(name).map(|name| Family(name))
}

/// `native.supports_target`
pub(crate) fn supports_target(family: &str, model: &str) -> bool {
    let tables = tables();
    if !tables.providers.contains(family) || model.is_empty() || model != text::strip(model) {
        return false;
    }
    match family {
        "openai_compatible_embeddings" | "openai_compatible_responses" | "anthropic_compatible" => {
            text::is_printable(model)
        }
        "vertex_express" => tables.vertex_express.contains(model),
        "azure" => text::is_name(model),
        "bedrock_mantle" => tables.mantle.contains(model),
        // Any embedding ID. Chat has its own list.
        "together_ai" => true,
        "groq" if matches!(model, "whisper-large-v3" | "whisper-large-v3-turbo") => true,
        _ => match tables.direct_models.get(family) {
            // A family with other operations also accepts models that aren't Chat models.
            Some(models) if !tables.endpoint_providers.contains(family) => models.contains(model),
            _ => true,
        },
    }
}

/// `direct_chat.supports_openai_bridge`
pub(crate) fn supports_openai_bridge(model: &str) -> bool {
    let numbered = matches!(model.as_bytes(), [b'o', b'0'..=b'9', ..]);
    catalog().is_chat("openai", model)
        && (tables().openai_reasoning.contains(model)
            || !(numbered
                || model.contains("search")
                || model.contains("audio")
                || matches!(model, "gpt-4" | "gpt-3.5-turbo-16k")))
}
