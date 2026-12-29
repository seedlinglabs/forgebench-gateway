//! Looks for text shaped like a real credential. Run it before each commit.

use base64::Engine;
use std::path::{Path, PathBuf};

/// A prefix, the characters allowed after it, and how many must follow.
const SHAPES: &[(&str, &str, usize)] = &[
    ("sk-", "-_", 20),
    ("sk_", "_", 20),
    ("rk_", "_", 20),
    ("AKIA", "", 16),
    ("ASIA", "", 16),
    ("AIza", "-_", 30),
    ("ya29.", "-_.", 20),
    ("ghp_", "", 30),
    ("gho_", "", 30),
    ("ghs_", "", 30),
    ("github_pat_", "_", 30),
    ("glpat-", "-_", 20),
    ("xoxb-", "-", 20),
    ("xoxp-", "-", 20),
    ("xai-", "", 30),
    ("gsk_", "", 30),
    ("hf_", "", 30),
    ("r8_", "", 30),
    ("nvapi-", "-_", 30),
    ("pplx-", "", 30),
    ("fw_", "", 20),
    ("pa-", "-_", 40),
    ("ABSK", "+/=", 40),
    ("-----BEGIN ", " -", 3),
    ("AccountKey=", "+/=", 40),
];
const CREDENTIAL_HEADERS: &[&str] =
    &["authorization", "x-api-key", "x-goog-api-key", "xi-api-key", "api-key", "cookie"];

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Suspect {
    pub file: PathBuf,
    /// Only the start, so that the report doesn't repeat a real key.
    pub text: String,
}

/// Every suspicious text in `text`.
pub fn text(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for (prefix, extra, least) in SHAPES {
        for (at, _) in text.match_indices(prefix) {
            // "task-" is not "sk-".
            if text[..at].chars().next_back().is_some_and(char::is_alphanumeric) {
                continue;
            }
            let body = &text[at + prefix.len()..];
            let length = body
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || extra.contains(*c))
                .count();
            if length >= *least {
                found.push(format!("{prefix}{}...", &body[..4.min(length)]));
            }
        }
    }
    // A JSON Web Token is three base64 parts. Plain base64 JSON starts the same way, so count the dots.
    for (at, _) in text.match_indices("eyJ") {
        let run =
            text[at..].chars().take_while(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c));
        if run.clone().filter(|c| *c == '.').count() == 2 && run.count() > 60 {
            found.push("eyJ... (token)".to_owned());
        }
    }
    found
}

/// Scan every file under `root`, base64 payloads in cases included. In cases, credential
/// headers must also hold a placeholder.
pub fn directory(root: &Path) -> std::io::Result<Vec<Suspect>> {
    let mut files = Vec::new();
    let mut open = vec![root.to_path_buf()];
    while let Some(directory) = open.pop() {
        for entry in std::fs::read_dir(directory)? {
            let path = entry?.path();
            if path.is_dir() {
                open.push(path);
            } else {
                files.push(path);
            }
        }
    }
    let found: std::io::Result<Vec<Vec<Suspect>>> = crate::spread(&files, |path| {
        let data = std::fs::read(path)?;
        let mut hits = text(&String::from_utf8_lossy(&data));
        if path.extension().is_some_and(|e| e == "json")
            && let Ok(value) = crate::json::parse(&String::from_utf8_lossy(&data))
        {
            values(&value, &mut hits);
        }
        hits.sort();
        hits.dedup();
        Ok(hits.into_iter().map(|text| Suspect { file: path.clone(), text }).collect())
    })
    .into_iter()
    .collect();
    let mut found: Vec<Suspect> = found?.into_iter().flatten().collect();
    found.sort_by(|a, b| (&a.file, &a.text).cmp(&(&b.file, &b.text)));
    Ok(found)
}

fn values(value: &crate::json::Value, hits: &mut Vec<String>) {
    use crate::json::Value;
    match value {
        Value::Array(items) => {
            if let [Value::String(name), Value::String(value)] = items.as_slice()
                && CREDENTIAL_HEADERS.contains(&name.as_str())
                && !placeholder(value)
            {
                hits.push(format!("{name} without a placeholder"));
            }
            items.iter().for_each(|item| values(item, hits));
        }
        Value::Object(members) => {
            if let [(name, Value::String(encoded))] = members.as_slice()
                && name == "base64"
                && let Ok(data) = base64::engine::general_purpose::STANDARD.decode(encoded)
            {
                hits.extend(text(&String::from_utf8_lossy(&data)));
            }
            members.iter().for_each(|(_, value)| values(value, hits));
        }
        Value::String(inner) => hits.extend(text(inner)),
        _ => {}
    }
}

fn placeholder(value: &str) -> bool {
    value.contains("golden")
        || ["", "Bearer", "Bearer ", "Bearer nope", "Basic Z29sZGVu"].contains(&value)
}
