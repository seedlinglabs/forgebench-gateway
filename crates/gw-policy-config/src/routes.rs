//! `FORGEBENCH_GATEWAY_MODELS`: aliases, provider credentials and destinations.

use crate::config::{Deployment, PoolConfig, Route, Strategy};
use crate::json::{self, Int, Json, JsonError, Text};
use crate::tables::{self, tables};
use crate::{Env, refuse, text, whole};
use gw_types::text::{is_blank, strip};
use gw_types::{Bounds, ConfigError, Destination, Family, Secret, Target};
use std::collections::HashSet;
use std::time::Duration;

const MODELS: &str = "FORGEBENCH_GATEWAY_MODELS";

/// A route list that keeps the order of the setting.
pub(crate) struct Routes(pub Vec<(String, Route)>);

impl Routes {
    pub fn get(&self, alias: &str) -> Option<&Route> {
        self.0.iter().find(|(name, _)| name == alias).map(|(_, route)| route)
    }

    /// The single OpenAI target that managed objects need.
    pub fn openai_model(&self, alias: &str) -> Option<&str> {
        match self.get(alias)? {
            Route::Single(target) if target.family.0 == "openai" => Some(&target.model),
            _ => None,
        }
    }
}

/// The global limit for one call.
pub(crate) fn request_timeout(env: Env<'_>) -> Result<f64, ConfigError> {
    Ok(crate::positive_seconds(env, "FORGEBENCH_GATEWAY_REQUEST_TIMEOUT_S")?.unwrap_or(300.0))
}

pub(crate) fn gateway_token(env: Env<'_>) -> Result<String, ConfigError> {
    let token = env("FORGEBENCH_GATEWAY_TOKEN").unwrap_or_default();
    if !token.is_ascii() || is_blank(&token) || token != strip(&token) {
        return refuse("Set FORGEBENCH_GATEWAY_TOKEN to a nonempty ASCII token");
    }
    Ok(token)
}

/// `token` is empty when a key registry authenticates callers.
pub(crate) fn load(env: Env<'_>, token: &str) -> Result<Routes, ConfigError> {
    let raw = env(MODELS).unwrap_or_else(|| "{}".into());
    let config = json::parse(&raw, true).map_err(|error| {
        ConfigError(match error {
            JsonError::Syntax { line, column } => {
                format!("{MODELS} must be valid JSON (line {line}, column {column})")
            }
            JsonError::Duplicate => "Duplicate model or deployment configuration field".into(),
            JsonError::LongNumber => format!("{MODELS} contains a number that is too long"),
            JsonError::TooDeep => format!("{MODELS} is nested too deeply"),
        })
    })?;
    let config = match config.as_object() {
        Some(members) if !members.is_empty() => members,
        _ => return refuse(format!("Configure at least one model in {MODELS}")),
    };
    let timeout = request_timeout(env)?;
    let mut routes = Vec::with_capacity(config.len());
    for (alias, route) in config {
        if !alias.valid {
            return refuse(format!("Model aliases in {MODELS} must be valid Unicode"));
        }
        let route = match route {
            _ if alias.text.is_empty() => None,
            Json::Object(route) => Some(Route::Pool(pool(env, route, token, timeout)?)),
            Json::Array(list) => Some(Route::Single(azure_replicas(env, list, token, timeout)?)),
            Json::Str(route) => Some(Route::Single(direct_target(env, route, token, timeout)?)),
            _ => None,
        };
        let Some(route) = route else {
            return refuse("Expected a model alias mapped to provider/model");
        };
        routes.push((alias.text.clone(), route));
    }
    let routes = Routes(routes);
    require_dedicated_customer_keys(&routes)?;
    tables::check()?;
    Ok(routes)
}

/// The variable prefix of a server the operator runs. Three operations share one credential.
fn customer_prefix(family: &str) -> Option<&'static str> {
    match family {
        "openai_compatible" | "openai_compatible_embeddings" | "openai_compatible_responses" => {
            Some("OPENAI_COMPATIBLE")
        }
        "anthropic_compatible" => Some("ANTHROPIC_COMPATIBLE"),
        _ => None,
    }
}

/// Split `provider/model` and check it against the catalog.
fn supported(route: &Text) -> Option<(Family, &str)> {
    let (family, model) = route.get()?.split_once('/')?;
    tables::supports_target(family, model).then_some(())?;
    Some((tables::family(family)?, model))
}

fn direct_target(
    env: Env<'_>,
    route: &Text,
    token: &str,
    timeout: f64,
) -> Result<Target, ConfigError> {
    let Some((family, model)) = supported(route) else {
        return refuse(format!("Invalid or unsupported provider/model in {MODELS}"));
    };
    let customer = customer_prefix(family.0);
    let name = match (customer, family.0) {
        (Some(prefix), _) => format!("{prefix}_API_KEY"),
        (None, "vertex") => "VERTEX_ACCESS_TOKEN".into(),
        (None, family) => format!("{}_API_KEY", family.to_ascii_uppercase()),
    };
    let key = env(&name).unwrap_or_default();
    if !text::is_visible_ascii(&key) || key == token {
        return refuse(format!("Set a separate {name} for the configured provider"));
    }
    if family.0 == "anthropic_compatible"
        && ["ANTHROPIC_API_KEY", "OPENAI_COMPATIBLE_API_KEY"]
            .iter()
            .any(|other| env(other).is_some_and(|other| other == key))
    {
        return refuse("Use a dedicated ANTHROPIC_COMPATIBLE_API_KEY");
    }
    let mut destination = match customer {
        Some(prefix) => {
            let host = env(&format!("{prefix}_HOST")).unwrap_or_default();
            if !text::is_host(&host) {
                return refuse(format!(
                    "Set {prefix}_HOST to a trusted DNS hostname without scheme, port or path"
                ));
            }
            Destination::Customer { host: host.to_ascii_lowercase() }
        }
        None => cloud_destination(family.0, model, &|_, name| Ok(env(name).unwrap_or_default()))?,
    };
    if let Destination::Azure { api_version, .. } = &mut destination {
        let name = "FORGEBENCH_GATEWAY_AZURE_RESPONSES_API_VERSION";
        *api_version = env(name);
        if api_version.as_deref().is_some_and(|v| !matches!(v, "preview" | "latest" | "v1")) {
            return refuse(format!("{name} must select the Azure OpenAI v1 API"));
        }
    }
    Ok(target(family, model, key, destination, timeout))
}

fn target(
    family: Family,
    model: &str,
    key: String,
    destination: Destination,
    timeout: f64,
) -> Target {
    Target {
        family,
        model: model.into(),
        key: Secret::new(&key),
        destination,
        timeout: text::duration(timeout),
        replicas: Vec::new(),
    }
}

/// `read` gets the field name in a pool entry and the variable name.
fn cloud_destination(
    family: &str,
    model: &str,
    read: &dyn Fn(&str, &str) -> Result<String, ConfigError>,
) -> Result<Destination, ConfigError> {
    let checked = |field: &str, name: &str, value: String, valid: fn(&str) -> bool| {
        if field == "location" && value == "global" {
            if !tables().vertex_global.contains(model) {
                return refuse("VERTEX_LOCATION=global requires a supported global Vertex chat ID");
            }
        } else if !valid(&value) {
            return refuse(format!("Set a valid {name} for the configured provider"));
        }
        Ok(value)
    };
    let one = |field: &str, name: &str, valid: fn(&str) -> bool| {
        checked(field, name, read(field, name)?, valid)
    };
    Ok(match family {
        "azureai" => {
            let resource = one("resource", "AZURE_AI_RESOURCE", text::is_azure_resource)?;
            Destination::AzureAi { resource }
        }
        "azure" => {
            let resource = one("resource", "AZURE_OPENAI_RESOURCE", text::is_azure_resource)?;
            Destination::Azure { resource, api_version: None }
        }
        "bedrock_mantle" => {
            let region = one("region", "BEDROCK_MANTLE_REGION", text::is_mantle_region)?;
            Destination::Mantle { region }
        }
        "bedrock" => {
            let region = one("region", "BEDROCK_REGION", text::is_bedrock_region)?;
            Destination::Bedrock { region }
        }
        "vertex" => {
            // Python reads both before it checks either.
            let (project, location) =
                (read("project", "VERTEX_PROJECT")?, read("location", "VERTEX_LOCATION")?);
            Destination::Vertex {
                project: checked("project", "VERTEX_PROJECT", project, text::is_vertex_project)?,
                location: checked(
                    "location",
                    "VERTEX_LOCATION",
                    location,
                    text::is_vertex_location,
                )?,
            }
        }
        _ => Destination::Fixed,
    })
}

fn destination_fields(family: &str) -> &'static [&'static str] {
    match family {
        "azureai" | "azure" => &["resource"],
        "bedrock_mantle" | "bedrock" => &["region"],
        "vertex" => &["project", "location"],
        _ => &[],
    }
}

fn azure_replicas(
    env: Env<'_>,
    routes: &[Json],
    token: &str,
    timeout: f64,
) -> Result<Target, ConfigError> {
    if !(2..=3).contains(&routes.len()) {
        return refuse("Expected two or three Azure replicas");
    }
    let mut replicas: Vec<Target> = Vec::new();
    let mut seen = HashSet::new();
    for route in routes {
        let parts =
            route.as_str().and_then(|route| route.strip_prefix("azure/")?.split_once('/')).filter(
                |(resource, model)| text::is_replica_resource(resource) && text::is_name(model),
            );
        let Some((resource, model)) = parts else {
            return refuse("Expected azure/resource/deployment");
        };
        if !seen.insert(resource) || replicas.first().is_some_and(|first| first.model != model) {
            return refuse("Expected distinct Azure resources with the same deployment name");
        }
        let name = format!("AZURE_API_KEY_{}", resource.to_ascii_uppercase().replace('-', "_"));
        let key = env(&name).unwrap_or_default();
        if !text::is_visible_ascii(&key)
            || key == token
            || replicas.iter().any(|other| other.key.expose() == key)
        {
            return refuse("Set a distinct AZURE_API_KEY_<RESOURCE> for each replica");
        }
        let destination = Destination::Azure { resource: resource.into(), api_version: None };
        replicas.push(target(Family("azure"), model, key, destination, timeout));
    }
    let mut first = replicas.remove(0);
    first.replicas = replicas;
    Ok(first)
}

const ROUTE_FIELDS: [&str; 6] =
    ["model", "strategy", "cooldown_seconds", "allowed_fails", "retry_on_429", "deployments"];
const ENTRY_FIELDS: [&str; 9] = [
    "key_env",
    "weight",
    "max_parallel_requests",
    "rpm",
    "tpm",
    "max_input_tokens",
    "order",
    "routing_tag",
    "timeout",
];

/// An integer in a range. Python's booleans don't count.
fn integer_in(value: &Json, first: u32, last: u32) -> Option<u32> {
    match value {
        Json::Int(Int::Small(value)) => {
            u32::try_from(*value).ok().filter(|value| (first..=last).contains(value))
        }
        _ => None,
    }
}

fn pool(
    env: Env<'_>,
    route: &[(Text, Json)],
    token: &str,
    timeout: f64,
) -> Result<PoolConfig, ConfigError> {
    if !json::only(route, &ROUTE_FIELDS) {
        return refuse("Invalid deployment route fields");
    }
    let field = |name: &str| json::member(route, name);
    let Some(Json::Str(model_route)) = field("model") else {
        return refuse("Expected a deployment model in provider/model form");
    };
    let Some((family, model)) =
        supported(model_route).filter(|(family, _)| customer_prefix(family.0).is_none())
    else {
        return refuse("Invalid or unsupported deployment provider/model");
    };
    let strategy = field("strategy").and_then(Json::as_str);
    let Some(strategy) = Strategy::ALL.into_iter().find(|s| Some(s.name()) == strategy) else {
        return refuse(format!(
            "Deployment strategy must be one of {}",
            tables().strategies.join(", ")
        ));
    };
    let Some(cooldown) = field("cooldown_seconds").map_or(Some(0), |v| integer_in(v, 0, 3600))
    else {
        return refuse("Deployment cooldown_seconds must be an integer from 0 to 3600");
    };
    let allowed_fails = match field("allowed_fails") {
        None => None,
        Some(value) => {
            let Some(value) = integer_in(value, 0, 100) else {
                return refuse("allowed_fails must be an integer from 0 to 100");
            };
            if cooldown == 0 {
                return refuse("allowed_fails requires positive cooldown_seconds");
            }
            Some(value)
        }
    };
    let Some(retry_on_429) = field("retry_on_429").map_or(Some(false), Json::as_bool) else {
        return refuse("Deployment retry_on_429 must be a boolean");
    };
    if retry_on_429 && !matches!(family.0, "openai" | "anthropic") {
        return refuse("Deployment retry_on_429 requires an OpenAI or Anthropic model");
    }
    let entries = match field("deployments").and_then(Json::as_array) {
        Some(entries) if (2..=32).contains(&entries.len()) => entries,
        _ => return refuse("Expected 2 to 32 deployments"),
    };

    let mut seen = HashSet::from([token.to_owned()]);
    let mut deployments = Vec::with_capacity(entries.len());
    for (number, entry) in (1..).zip(entries) {
        let (key, entry) = deployment(env, entry, number, family, model, timeout, &seen)?;
        seen.insert(key);
        deployments.push(entry);
    }
    let tagged = deployments.iter().filter(|entry| entry.routing_tag.is_some()).count();
    if tagged != 0 && tagged != deployments.len() {
        return refuse("Configure routing_tag on every deployment or none");
    }
    if strategy == Strategy::UsageBased {
        if deployments.iter().any(|entry| entry.bounds.rpm.is_none()) {
            return refuse("usage_based requires a positive rpm on every deployment");
        }
        if deployments.iter().any(|entry| entry.weight != Some(1)) {
            return refuse("For usage_based, omit weight or set it to 1");
        }
    }
    if strategy == Strategy::SimpleShuffle {
        for (entry, source) in deployments.iter_mut().zip(entries) {
            if source.as_object().is_none_or(|source| json::member(source, "weight").is_none()) {
                entry.weight = None;
            }
        }
    }
    Ok(PoolConfig {
        strategy,
        cooldown_seconds: cooldown,
        allowed_fails,
        retry_on_429,
        deployments,
    })
}

/// One entry and its credential.
fn deployment(
    env: Env<'_>,
    entry: &Json,
    number: usize,
    family: Family,
    model: &str,
    timeout: f64,
    seen: &HashSet<String>,
) -> Result<(String, Deployment), ConfigError> {
    let places = destination_fields(family.0);
    let known = |name: &Text| {
        name.get().is_some_and(|name| ENTRY_FIELDS.contains(&name) || places.contains(&name))
    };
    let Some(entry) = entry.as_object().filter(|entry| entry.iter().all(|(name, _)| known(name)))
    else {
        return refuse(format!("Invalid fields for deployment {number}"));
    };
    let field = |name: &str| json::member(entry, name);
    let routing_tag = field("routing_tag").map(routing_tag).transpose()?;
    let Some(key_env) = field("key_env").and_then(Json::as_str).filter(|n| text::is_key_env(n))
    else {
        return refuse(format!("Deployment {number} requires a dedicated key_env name"));
    };
    let key = env(key_env).unwrap_or_default();
    if !text::is_visible_ascii(&key) || seen.contains(&key) {
        return refuse(format!("Deployment {number} requires a valid, separate credential"));
    }
    let Some(weight) = field("weight").map_or(Some(1), |value| integer_in(value, 1, 1000)) else {
        return refuse(format!("Deployment {number} weight must be an integer from 1 to 1000"));
    };
    let count = |name: &str| match field(name) {
        None => Ok(None),
        Some(value) if whole::is_positive(value) => {
            whole::to_u64(value, &format!("deployment {number} {name}")).map(Some)
        }
        Some(_) => refuse(format!("Deployment {number} {name} must be a positive integer")),
    };
    let max_parallel_requests = count("max_parallel_requests")?;
    let bounds = Bounds { rpm: count("rpm")?, tpm: count("tpm")? };
    let max_input_tokens = count("max_input_tokens")?;
    let order = match field("order") {
        None => None,
        Some(Json::Int(Int::Small(order))) if i64::try_from(*order).is_ok() => {
            i64::try_from(*order).ok()
        }
        Some(Json::Int(_)) => {
            return refuse(format!("Deployment {number} order is out of range"));
        }
        Some(_) => return refuse(format!("Deployment {number} order must be an integer")),
    };
    let timeout = match field("timeout") {
        None => timeout,
        Some(value) => {
            let seconds = match value {
                #[allow(clippy::cast_precision_loss)]
                Json::Int(Int::Small(seconds)) => *seconds as f64,
                Json::Int(Int::Huge(true)) => f64::MAX,
                Json::Float(seconds) if seconds.is_finite() => *seconds,
                _ => 0.0,
            };
            if seconds <= 0.0 {
                return refuse(format!(
                    "Deployment {number} timeout must be a positive finite JSON number in seconds"
                ));
            }
            seconds.min(timeout)
        }
    };
    // Only this entry's own settings count, never the environment.
    let destination = cloud_destination(family.0, model, &|field, _| {
        match json::member(entry, field) {
            Some(Json::Str(value)) if value.valid => Ok(value.text.clone()),
            // Matches no pattern, so the check that follows refuses it.
            Some(Json::Str(_)) => Ok(String::new()),
            _ => refuse(format!("Deployment {number} requires an explicit {field}")),
        }
    })?;
    let target = target(family, model, key.clone(), destination, timeout);
    let entry = Deployment {
        target,
        weight: Some(weight),
        max_parallel_requests,
        bounds,
        max_input_tokens,
        order,
        routing_tag,
    };
    Ok((key, entry))
}

pub(crate) fn routing_tag(value: &Json) -> Result<String, ConfigError> {
    match value.as_str() {
        Some(tag) if text::is_name(tag) => Ok(tag.into()),
        _ => refuse("Expected a routing_tag of 1 to 64 ASCII identifier characters"),
    }
}

/// Messages must not share a key with the OpenAI-compatible group, and neither may use the key
/// of any other provider.
fn require_dedicated_customer_keys(routes: &Routes) -> Result<(), ConfigError> {
    let mut external: Vec<(&str, &Secret)> = Vec::new();
    for (_, route) in &routes.0 {
        if let Route::Single(target) = route
            && let Some(prefix) = customer_prefix(target.family.0)
            && !external.iter().any(|(known, _)| *known == prefix)
        {
            external.push((prefix, &target.key));
        }
    }
    for (prefix, key) in external {
        let shared =
            routes.0.iter().flat_map(|(_, route)| route.destinations()).any(|target| {
                target.key == *key && customer_prefix(target.family.0) != Some(prefix)
            });
        if shared {
            return refuse(format!("Use a dedicated {prefix}_API_KEY"));
        }
    }
    Ok(())
}

/// The process-wide timeout as a `Duration`.
pub(crate) fn timeout(seconds: f64) -> Duration {
    text::duration(seconds)
}
