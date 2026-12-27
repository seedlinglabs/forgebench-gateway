//! `keys`: client keys in a local SQLite registry. Replaces `manage_keys.py`.

use crate::args::{Line, Need, Opt, Stop, Word, any, parse};
use crate::keyfile::{Failure, KeyFile, check_output};
use crate::request::{dumps, object};
use crate::{Io, paths};
use gw_store_sqlite::{ClientAccess, KeyError, KeyInfo, KeyRegistry};
use gw_types::Value;
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const HELP: &str = "\
usage: forgebench-gateway keys --db /absolute/private/keys.db COMMAND ...

Manage client keys in a local SQLite registry. Commands:

  create --client-id reports --model summary --operation /v1/chat/completions \\
         --expires-at 1800000000 --out /absolute/private/reports.key
  list
  info --key-id ID
  block --key-id ID
  unblock --key-id ID
  rotate --key-id ID --out /absolute/private/reports-new.key
  update --key-id ID --model summary --operation /v1/chat/completions \\
         --expires-at 1800000000
  revoke --key-id ID

Create initializes the registry if needed and prints the new key ID. Use that
ID for later commands. List and info return JSON with grants and block status.
Rotate preserves the ID, grants and block status. Revoke retires the key.

Create and update require a complete grant specification. Repeat --model and
--operation for exact model aliases and gateway paths. Use --no-models or
--no-operations for empty grants and --no-expiry for a key without an expiration.
--all-operations covers endpoints that allow wildcard grants. Compaction
requires --operation /v1/responses/compact. --expires-at takes
whole Unix seconds. Update preserves the client ID.

Create and rotate generate the credential and put it in a new mode-0600 file
at --out. Choose a trusted output directory and a new filename for each key.";

const MISUSED: &str = "\
usage: forgebench-gateway keys --db PATH COMMAND ...
forgebench-gateway keys: error: invalid arguments. Use --help for command usage.";

const COMMANDS: &[&str] =
    &["create", "list", "info", "block", "unblock", "rotate", "update", "revoke"];

const fn option(name: &'static str, value: Option<fn(&OsStr) -> bool>, need: Need) -> Opt {
    Opt { name, value, need }
}

const DB: &[Opt] = &[option("--db", Some(is_absolute), Need::Required)];
const KEY_ID: Opt = option("--key-id", Some(any), Need::Required);
const OUT: Opt = option("--out", Some(is_absolute), Need::Required);
const GRANTS: [Opt; 7] = [
    option("--model", Some(any), Need::OneOf(1)),
    option("--no-models", None, Need::OneOf(1)),
    option("--operation", Some(any), Need::OneOf(2)),
    option("--no-operations", None, Need::OneOf(2)),
    option("--all-operations", None, Need::OneOf(2)),
    option("--expires-at", Some(is_integer), Need::OneOf(3)),
    option("--no-expiry", None, Need::OneOf(3)),
];

fn options(command: &str) -> Vec<Opt> {
    match command {
        "create" => {
            let mut all = vec![option("--client-id", Some(any), Need::Required), OUT];
            all.extend(GRANTS);
            all
        }
        "list" => vec![],
        "rotate" => vec![KEY_ID, OUT],
        "update" => {
            let mut all = vec![KEY_ID];
            all.extend(GRANTS);
            all
        }
        _ => vec![KEY_ID],
    }
}

fn is_absolute(value: &OsStr) -> bool {
    value.as_bytes().starts_with(b"/")
}

fn is_integer(value: &OsStr) -> bool {
    value.to_str().is_some_and(|text| integer(text).is_some())
}

/// Python's `int(text)`, for ASCII digits. `Some(None)` is a number that SQLite can't store.
fn integer(text: &str) -> Option<Option<i64>> {
    let text = text.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c));
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let whole = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    if !digits.split('_').all(whole) || digits.bytes().filter(|b| *b != b'_').count() > 4300 {
        return None;
    }
    Some(text.replace('_', "").parse().ok())
}

pub(crate) fn run(args: &[OsString], io: &mut Io<'_>) -> u8 {
    let parsed = parse(args, DB, &Word::Command(COMMANDS)).and_then(|line| {
        if line.word.is_empty() {
            return Err(Stop::Misused);
        }
        let command = parse(&line.rest, &options(&line.word), &Word::None)?;
        if line.late || command.late { Err(Stop::Misused) } else { Ok((line, command)) }
    });
    let (line, command) = match parsed {
        Ok(lines) => lines,
        Err(Stop::Help) => return io.answer(HELP),
        Err(Stop::Misused) => return io.misuse(MISUSED),
    };
    let db = paths::tidy(line.value("--db").unwrap_or_default().as_ref());
    match execute(&db, &line.word, &command) {
        Ok(None) => crate::DONE,
        Ok(Some(answer)) => io.answer(&answer),
        // The store's own errors never reach the terminal, because they could repeat input.
        Err(Some(why)) => io.fail(&format!("manage_keys: {why}")),
        Err(None) => io.fail(&format!("manage_keys: {} failed.", line.word)),
    }
}

fn unavailable(_: KeyError) -> Failure {
    None
}

/// What to print, if anything.
fn execute(db: &Path, command: &str, line: &Line) -> Result<Option<String>, Failure> {
    if command != "create" && !paths::is_file(db).map_err(|_| None)? {
        return Err(Some("The registry file does not exist."));
    }
    let out = || -> PathBuf { paths::tidy(line.value("--out").unwrap_or_default().as_ref()) };
    if command == "create" {
        check_output(db, &out())?;
        let access = access(line, text(line, "--client-id"))?;
        let file = KeyFile::create(&out())?;
        let id = KeyRegistry::open(db, true)
            .map_err(unavailable)
            .and_then(|registry| registry.register(&file.key, &access?).map_err(unavailable));
        return id.map(Some).map_err(|cause| file.remove(cause));
    }
    if command == "rotate" {
        check_output(db, &out())?;
        let file = KeyFile::create(&out())?;
        let known = KeyRegistry::open(db, false).map_err(unavailable).and_then(|registry| {
            let id = text(line, "--key-id").ok_or(None)?;
            registry.rotate_id(id, &file.key).map_err(unavailable)
        });
        return match known.and_then(require) {
            Ok(()) => Ok(None),
            Err(cause) => Err(file.remove(cause)),
        };
    }

    let registry = KeyRegistry::open(db, false).map_err(unavailable)?;
    if command == "list" {
        let keys = registry.keys().map_err(unavailable)?;
        let keys: Vec<Value> = keys.iter().map(describe).collect();
        return dumps(&keys.into()).map(Some).map_err(|_| None);
    }
    let id = text(line, "--key-id").ok_or(None)?;
    match command {
        "block" | "unblock" => {
            require(registry.set_blocked(id, command == "block").map_err(unavailable)?)?;
        }
        "revoke" => require(registry.revoke_id(id).map_err(unavailable)?)?,
        _ => {
            let info = registry.describe(id).map_err(unavailable)?.ok_or(UNKNOWN)?;
            if command == "info" {
                return dumps(&describe(&info)).map(Some).map_err(|_| None);
            }
            let access = access(line, Some(&info.access.client_id))?;
            require(registry.update(id, &access?).map_err(unavailable)?)?;
        }
    }
    Ok(None)
}

const UNKNOWN: Failure = Some("Unknown key ID.");

fn require(found: bool) -> Result<(), Failure> {
    if found { Ok(()) } else { Err(UNKNOWN) }
}

/// `None` for text that isn't UTF-8. The registry can't hold it.
fn text<'a>(line: &'a Line, name: &str) -> Option<&'a str> {
    line.value(name)?.to_str()
}

/// The grants on the command line. The outer error is Python's refusal of their form. The inner
/// one is a value that only fails when it is stored, after the registry has been created.
fn access(line: &Line, client: Option<&str>) -> Result<Result<ClientAccess, Failure>, Failure> {
    let mut storable = client.is_some();
    let mut list = |name: &str| -> BTreeSet<String> {
        let values: Vec<&OsStr> = line.all(name).collect();
        storable &= values.iter().all(|value| value.to_str().is_some());
        values.iter().map(|value| value.to_string_lossy().into_owned()).collect()
    };
    let (models, operations) = (list("--model"), list("--operation"));
    let expires_at = text(line, "--expires-at").and_then(integer);
    storable &= expires_at != Some(None);
    let access = ClientAccess {
        // Not blank, and never stored.
        client_id: client.unwrap_or("?").to_owned(),
        models,
        operations: (!line.has("--all-operations")).then_some(operations),
        expires_at: expires_at.flatten(),
    };
    access.check().map_err(|_| Some("Invalid client ID or grants."))?;
    Ok(if storable { Ok(access) } else { Err(None) })
}

fn describe(info: &KeyInfo) -> Value {
    let list = |items: &BTreeSet<String>| -> Value {
        items.iter().map(|item| Value::from(item.as_str())).collect::<Vec<_>>().into()
    };
    let access = &info.access;
    object([
        ("key_id", info.key_id.as_str().into()),
        ("client_id", access.client_id.as_str().into()),
        ("models", list(&access.models)),
        ("operations", access.operations.as_ref().map_or(Value::Null, list)),
        ("expires_at", access.expires_at.map_or(Value::Null, Value::from)),
        ("blocked", info.blocked.into()),
    ])
}
