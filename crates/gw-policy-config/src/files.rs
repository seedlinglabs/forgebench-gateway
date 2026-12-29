//! Paths and state files that a policy names. Nothing here creates or changes a file.

use crate::json::{Json, Text};
use crate::{refuse, text};
use gw_types::ConfigError;
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

const INVALID: &str = "Invalid policy state path";
const SEPARATE: &str = "Policy databases require separate files";
/// Linux stops at 40.
const MAX_LINKS: usize = 40;

/// An absolute path in the form of Python's `Path`: no `.`, no repeated or trailing slash.
pub(crate) fn absolute(value: &Json, field: &str) -> Result<PathBuf, ConfigError> {
    match value {
        Json::Str(value) => absolute_text(value, field),
        _ => refuse(format!("Expected an absolute path for {field}")),
    }
}

pub(crate) fn absolute_text(value: &Text, field: &str) -> Result<PathBuf, ConfigError> {
    if !text::is_text(value) || !value.text.starts_with('/') {
        return refuse(format!("Expected an absolute path for {field}"));
    }
    Ok(Path::new(&value.text).components().collect())
}

/// The policy file's text. It must be a regular file.
pub(crate) fn read_policy(path: &Path) -> Result<String, ConfigError> {
    let unreadable = || ConfigError("Unable to read policy file".into());
    if !fs::metadata(path).map_err(|_| unreadable())?.is_file() {
        return refuse("Expected a regular policy file");
    }
    let bytes = fs::read(path).map_err(|_| unreadable())?;
    String::from_utf8(bytes).map_err(|_| unreadable())
}

fn invalid<E>(_: E) -> ConfigError {
    ConfigError(INVALID.into())
}

/// Owned by this user, and closed to everyone else.
fn is_private(info: &fs::Metadata) -> bool {
    info.uid() == rustix::process::geteuid().as_raw() && info.mode() & 0o077 == 0
}

pub(crate) fn private_directory(path: &Path) -> Result<(), ConfigError> {
    let info = fs::metadata(path).map_err(invalid)?;
    if !info.is_dir() || !is_private(&info) {
        return refuse("Expected a private policy state directory");
    }
    Ok(())
}

/// The state files of one policy, in the order Python checks them.
pub(crate) fn check_databases(
    paths: &[(&'static str, PathBuf)],
    policy: &Path,
) -> Result<(), ConfigError> {
    let info = fs::metadata(policy).map_err(invalid)?;
    let policy_path = resolve(policy)?;
    let mut files = HashSet::from([(info.dev(), info.ino())]);
    if let Some((_, budget)) = paths.iter().find(|(field, _)| *field == "budget_db") {
        let budget = resolve(budget)?;
        let marker = suffixed(&budget, ".ledger-id");
        for (_, other) in paths.iter().filter(|(field, _)| *field != "budget_db") {
            check_sidecars(&budget, &marker, &resolve(other)?)?;
        }
        check_sidecars(&budget, &marker, &policy_path)?;
    }
    let mut used = HashSet::from([policy_path]);
    for (field, path) in paths {
        private_directory(path.parent().unwrap_or(path))?;
        if !used.insert(resolve(path)?) {
            return refuse(SEPARATE);
        }
        let info = match fs::symlink_metadata(path) {
            Ok(info) => info,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if *field == "key_db" {
                    return refuse("Policy key database must already exist");
                }
                continue;
            }
            Err(error) => return Err(invalid(error)),
        };
        if !info.is_file() {
            return refuse(format!("Expected a regular file for {field}"));
        }
        if !files.insert((info.dev(), info.ino())) {
            return refuse(SEPARATE);
        }
        if !is_private(&info) {
            match *field {
                "idempotency_db" => return refuse("Expected a private idempotency database"),
                "budget_db" => return refuse("Expected a private budget database"),
                _ => {}
            }
        }
    }
    Ok(())
}

/// What the key registry checks before it opens the file. The store reports everything else.
pub(crate) fn check_key_file(path: &Path) -> Result<(), ConfigError> {
    match fs::symlink_metadata(path) {
        Ok(info) if info.is_file() && is_private(&info) => Ok(()),
        _ => refuse(crate::messages::KEY_DB),
    }
}

/// No other file may be the budget's identity marker or a SQLite side file of either.
fn check_sidecars(budget: &Path, marker: &Path, other: &Path) -> Result<(), ConfigError> {
    let clash = ["-journal", "-shm", "-wal"].iter().any(|suffix| {
        budget == suffixed(other, suffix)
            || other == suffixed(budget, suffix)
            || marker == suffixed(other, suffix)
    });
    if clash || other == marker { refuse(SEPARATE) } else { Ok(()) }
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// Python's `Path.resolve()`: follow links as far as the path exists, then keep the rest.
fn resolve(path: &Path) -> Result<PathBuf, ConfigError> {
    let mut done = PathBuf::from("/");
    let mut rest: Vec<PathBuf> = pieces(path);
    let mut links = 0;
    while let Some(piece) = rest.pop() {
        if piece.as_os_str().as_bytes() == b".." {
            done.pop();
            continue;
        }
        let next = done.join(&piece);
        match fs::read_link(&next) {
            Ok(target) => {
                links += 1;
                if links > MAX_LINKS {
                    return refuse(INVALID);
                }
                if target.is_absolute() {
                    done = PathBuf::from("/");
                }
                rest.extend(pieces(&target));
            }
            Err(_) => done = next,
        }
    }
    Ok(done)
}

/// The names in a path, last one first.
fn pieces(path: &Path) -> Vec<PathBuf> {
    let names = path.components().rev();
    names
        .filter(|part| matches!(part, Component::Normal(_) | Component::ParentDir))
        .map(|part| PathBuf::from(part.as_os_str()))
        .collect()
}
