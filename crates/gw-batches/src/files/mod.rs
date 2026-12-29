//! Files: what a client uploads for a batch, and the results of one.
//!
//! A client sees a handle of its own. The provider's ID, and whatever else could tell one
//! client about another, stays in the encrypted envelope.

pub(crate) mod input;
pub(crate) mod upstream;

use crate::error::{Error, Result};
use crate::store::{BatchStore, Cells, Listing, Page, one};
use crate::text::{fingerprint, is_hex, object, token};
use gw_types::Value;
use rusqlite::{Connection, OptionalExtension, params};

pub(crate) const COLUMNS: &str = "digest,route,locator,kind,envelope";

/// A file at the provider and the client key it belongs to.
#[derive(Clone, PartialEq, Debug)]
pub struct File {
    /// `file-fb-` and 64 hexadecimal digits.
    pub handle: String,
    /// Fingerprint of the client key.
    pub owner: String,
    /// Fingerprint of alias, model, endpoint and provider key.
    pub route: String,
    /// The provider's ID.
    pub upstream: String,
    /// Unix seconds, from the provider.
    pub created: i64,
    /// Bytes as the client sees the file.
    pub size: u64,
    /// Bytes at the provider.
    pub wire_size: u64,
    /// The binding of an input. For a result its kind, digest and quote.
    pub contract: Value,
}

/// Which files a list shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub enum Purpose {
    Any,
    Input,
    Result,
}

pub(crate) fn is_handle(text: &str) -> bool {
    text.strip_prefix("file-fb-").is_some_and(|id| is_hex(id, 64))
}

impl File {
    pub(crate) fn new_handle() -> String {
        format!("file-fb-{}", token::<32>())
    }

    pub(crate) fn digest(&self) -> String {
        fingerprint(&[&self.handle])
    }

    /// `input`, `output` or `error`.
    pub(crate) fn kind(&self) -> &str {
        self.contract.get("kind").and_then(Value::as_str).unwrap_or("input")
    }

    pub(crate) fn is_result(&self) -> bool {
        matches!(self.kind(), "output" | "error")
    }

    pub(crate) fn alias(&self) -> Option<&str> {
        self.contract.get("model")?.as_str()
    }

    pub(crate) fn purpose(&self) -> &'static str {
        if self.is_result() { "batch_output" } else { "batch" }
    }

    /// The file object of OpenAI's API.
    pub fn metadata(&self) -> Value {
        let name = if self.is_result() { "output.jsonl" } else { "batch.jsonl" };
        object([
            ("id", self.handle.as_str().into()),
            ("object", "file".into()),
            ("purpose", self.purpose().into()),
            ("filename", name.into()),
            ("bytes", self.size.into()),
            ("created_at", self.created.into()),
            ("status", "processed".into()),
        ])
    }
}

impl BatchStore {
    /// Record an uploaded file and give it a handle.
    pub fn add_file(&self, mut file: File) -> Result<File> {
        file.handle = File::new_handle();
        self.ledger.write(|db| self.insert_file(db, &file))?;
        Ok(file)
    }

    pub(crate) fn insert_file(&self, db: &Connection, file: &File) -> Result<()> {
        let locator = fingerprint(&["openai", &file.upstream]);
        let claimed = "SELECT 1 FROM batch_result_claims WHERE locator=?";
        if db.prepare_cached(claimed)?.exists([&locator])? {
            return Err(Error::Unavailable);
        }
        let envelope = self.ledger.seal(
            file.kind(),
            vec![
                file.owner.as_str().into(),
                file.route.as_str().into(),
                file.handle.as_str().into(),
                file.upstream.as_str().into(),
                file.created.into(),
                file.size.into(),
                file.wire_size.into(),
                file.contract.clone(),
            ],
        )?;
        // An ID that the provider repeats never gets a second owner, even after deletion.
        let sql = "INSERT INTO batch_files (digest,owner,route,locator,state,kind,envelope) \
                   VALUES (?,?,?,?,'active',?,?) ON CONFLICT DO NOTHING";
        let values = params![file.digest(), file.owner, file.route, locator, file.kind(), envelope];
        one(db.execute(sql, values)?, Error::Unavailable)
    }

    fn decode_file(&self, row: &Cells, owner: &str) -> Result<File> {
        let (kind, rest) = self.ledger.unseal(&row.envelope)?;
        let [
            Value::String(who),
            Value::String(route),
            Value::String(handle),
            Value::String(upstream),
            created,
            size,
            wire_size,
            contract,
        ] = <[Value; 8]>::try_from(rest).map_err(|_| Error::Failed)?
        else {
            return Err(Error::Failed);
        };
        let number = |value: &Value| value.as_u64().ok_or(Error::Failed);
        let file = File {
            created: i64::try_from(number(&created)?).map_err(|_| Error::Failed)?,
            size: number(&size)?,
            wire_size: number(&wire_size)?,
            handle,
            owner: who,
            route,
            upstream,
            contract,
        };
        // The index is not encrypted. It must say what the envelope says.
        let index = [
            file.digest(),
            file.route.clone(),
            fingerprint(&["openai", &file.upstream]),
            kind.clone(),
        ];
        let agree = row.text.iter().map(Option::as_deref).eq(index.iter().map(|i| Some(&**i)));
        if file.owner != owner || kind != file.kind() || !agree {
            return Err(Error::Unavailable);
        }
        Ok(file)
    }

    /// One file of this owner.
    pub fn file(&self, owner: &str, handle: &str) -> Result<File> {
        self.ledger.read(|db| self.find_file(db, owner, handle))
    }

    pub(crate) fn find_file(&self, db: &Connection, owner: &str, handle: &str) -> Result<File> {
        if !is_handle(handle) {
            return Err(Error::Unavailable);
        }
        let sql = format!(
            "SELECT {COLUMNS} FROM batch_files WHERE owner=? AND digest=? AND state='active'"
        );
        let mut query = db.prepare_cached(&sql)?;
        let row = query.query_row([owner, &fingerprint(&[handle])], crate::store::cells);
        self.decode_file(&row.optional()?.ok_or(Error::Unavailable)?, owner)
    }

    /// The owner's files on these routes, and whether there are more.
    pub fn files<T>(
        &self,
        owner: &str,
        routes: &[String],
        page: &Page,
        purpose: Purpose,
        make: impl Fn(File) -> T,
    ) -> Result<(Vec<T>, bool)> {
        let filter = match purpose {
            Purpose::Any => "state='active'",
            Purpose::Input => "state='active' AND kind='input'",
            Purpose::Result => "state='active' AND kind!='input'",
        };
        let from =
            Listing { table: "batch_files", columns: COLUMNS, filter, is_handle, owner, routes };
        self.page(&from, page, |row| self.decode_file(row, owner).map(&make))
    }

    fn move_file(&self, db: &Connection, file: &File, from: &str, change: &str) -> Result<()> {
        let sql = format!(
            "UPDATE batch_files SET {change} \
             WHERE digest=? AND owner=? AND route=? AND locator=? AND state='{from}'"
        );
        let locator = fingerprint(&["openai", &file.upstream]);
        let changed = db.execute(&sql, params![file.digest(), file.owner, file.route, locator])?;
        one(changed, Error::Unavailable)
    }

    /// Hide the file before the one DELETE. A lost reply is never followed by a second one.
    pub fn claim_delete(&self, file: &File) -> Result<()> {
        self.ledger.write(|db| {
            let sql = "SELECT 1 FROM batch_jobs WHERE file_digest=? AND phase!='done'";
            if db.prepare(sql)?.exists([file.digest()])? {
                return Err(Error::Conflict);
            }
            self.move_file(db, file, "active", "state='deleting'")
        })
    }

    /// The provider deleted it. Nothing private stays, only the hashes that keep its ID taken.
    pub fn confirm_delete(&self, file: &File) -> Result<()> {
        self.ledger
            .write(|db| self.move_file(db, file, "deleting", "state='deleted',envelope=NULL"))
    }

    /// Show the file again. Only for whoever can prove that the provider still has it.
    pub fn undo_delete(&self, file: &File) -> Result<()> {
        self.ledger.write(|db| self.move_file(db, file, "deleting", "state='active'"))
    }

    /// Files whose deletion has no known result, for an operator, with their place in the table.
    /// A damaged one doesn't hide the others.
    pub fn deleting(&self, after: i64, limit: usize) -> Result<Vec<(i64, Result<File>)>> {
        self.ledger.read(|db| {
            // The owner is part of what the envelope has to confirm.
            let sql = "SELECT ordinal,owner,digest,route,locator,kind,envelope FROM batch_files \
                       WHERE state='deleting' AND ordinal>? ORDER BY ordinal LIMIT ?";
            let limit = i64::try_from(limit).unwrap_or(i64::MAX);
            let found = crate::store::rows(db, sql, [after, limit])?;
            let decode = |mut row: Cells| {
                let place = row.text.remove(0).and_then(|text| text.parse().ok());
                let place: i64 = place.ok_or(Error::Failed)?;
                let owner = row.text.remove(0).ok_or(Error::Failed)?;
                Ok((place, self.decode_file(&row, &owner)))
            };
            found.into_iter().map(decode).collect()
        })
    }
}
