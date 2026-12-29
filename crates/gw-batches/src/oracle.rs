//! The checks one by one, for `tests/py`. Only with the feature `oracle`.

use crate::Rates;
use crate::batches::evidence::{Submission, public, snapshot};
use crate::batches::output::project;
use crate::batches::pricing::{Quote, freeze};
use crate::batches::{Job, Phase};
use crate::error::{EVIDENCE, Error, INVALID, Result};
use crate::files::input::{Endpoint, Limits, Totals, readback, upload};
use crate::text::object;
use gw_store_sqlite::fernet::Fernet;
use gw_types::{Units, Value};

/// Run one check. `data` is what the check reads, `with` holds everything else.
pub fn check(name: &str, data: &[u8], with: &Value) -> Result<Value> {
    let number = |name: &str| with.get(name).and_then(Value::as_u64).ok_or(Error::Failed);
    let text = |name: &str| with.get(name).and_then(Value::as_str).ok_or(Error::Failed);
    let models = |alias: &str| {
        let [model, kind] = with.get("models")?.get(alias)?.as_array()? else { return None };
        let chat = kind.as_str() == Some("chat");
        let strict = with.get("strict").and_then(Value::as_bool) == Some(true);
        Some((model.as_str()?, if chat { Endpoint::Chat } else { Endpoint::Embeddings }, strict))
    };
    let limits = || -> Result<Limits> {
        let size = |name| usize::try_from(number(name)?).map_err(|_| Error::Failed);
        Ok(Limits { max_file_bytes: size("max_bytes")?, max_lines: size("max_lines")? })
    };
    let string = |bytes: Vec<u8>| String::from_utf8(bytes).map(Value::from).map_err(|_| INVALID);
    let given = |name: &str| with.get(name).ok_or(Error::Failed);
    match name {
        "upload" => {
            let made = upload(data, &models, limits()?)?;
            let public = crate::files::input::public(&made.wire, &made.binding, 1 << 30)?;
            Ok(object([
                ("wire", string(made.wire.to_vec())?),
                ("binding", made.binding),
                ("public", string(public)?),
            ]))
        }
        "freeze" => {
            let totals: Totals = readback(data, given("binding")?, &models, limits()?)?;
            let (upstream, ..) = models(text("alias")?).ok_or(Error::Failed)?;
            let price = |name| Ok::<_, Error>(Units(number(name)?.into()));
            let rates = Rates::new(price("input")?, price("output")?).ok_or(Error::Failed)?;
            freeze(given("binding")?, totals, upstream, rates)
        }
        "project" => {
            let quote = Quote::read(given("quote")?)?;
            let made = project(data, text("kind")?, &quote, true)?;
            let mut ids: Vec<String> = made.ids.into_iter().collect();
            ids.sort_unstable();
            Ok(object([
                ("data", string(made.data)?),
                ("ids", Value::Array(ids.into_iter().map(Value::from).collect())),
            ]))
        }
        "settle" => {
            let quote = Quote::read(given("quote")?)?;
            let tally = match with.get("output").and_then(Value::as_bool) {
                Some(true) => Some(project(data, "output", &quote, false)?.tally),
                _ => None,
            };
            let (prompt, completion, cost) = quote.settle(given("snapshot")?, tally.as_ref())?;
            Ok(Value::Array(vec![prompt.into(), completion.into(), cost.into()]))
        }
        "snapshot" => {
            let answer = gw_types::JsonText::client(data.to_vec().into()).map_err(|_| EVIDENCE)?;
            let text = |name: &str| text(name).map(str::to_owned);
            let mut job = Job {
                handle: "batch_fb_".into(),
                owner: String::new(),
                route: String::new(),
                input_handle: "file-fb-".into(),
                input_remote: text("input_remote")?,
                attempt: String::new(),
                quote: given("quote")?.clone(),
                marker: text("marker")?,
                metadata: with.get("metadata").filter(|m| !m.is_null()).cloned(),
                remote: None,
                snapshot: with.get("previous").filter(|m| !m.is_null()).cloned(),
                output: None,
                errors: None,
                cancel_sent: false,
                phase: Phase::Live,
                revision: 1,
            };
            let expected = with.get("expected").and_then(Value::as_str);
            if !crate::batches::evidence::is_batch(&answer.value()) {
                return Err(EVIDENCE);
            }
            let (seen, terminal) = snapshot(
                &job,
                &answer.value(),
                with.get("key").and_then(Value::as_str).unwrap_or("k"),
                expected,
            )?;
            job.snapshot = Some(seen.clone());
            let live = public(&job)?;
            job.phase = if terminal { Phase::Done } else { Phase::Live };
            let done = public(&job)?;
            Ok(Value::Array(vec![seen, terminal.into(), live, done]))
        }
        "submission" => {
            let read = Submission::read(data.to_vec().into())?;
            Ok(object([
                ("file", read.file.into()),
                ("endpoint", read.endpoint.into()),
                ("metadata", read.metadata.unwrap_or(Value::Null)),
            ]))
        }
        "file" => {
            let path = std::path::Path::new(text("path")?);
            let store = crate::BatchStore::open(path, text("ledger_id")?, text("key")?)?;
            Ok(store.file(text("owner")?, text("handle")?)?.contract)
        }
        "encrypt" => {
            let made =
                Fernet::new(text("key")?).and_then(|key| key.encrypt(data)).map(String::into_bytes);
            string(made.ok_or(Error::Failed)?)
        }
        "decrypt" => {
            let made = Fernet::new(text("key")?).and_then(|key| key.decrypt(data));
            string(made.ok_or(Error::Failed)?)
        }
        _ => Err(Error::Failed),
    }
}
