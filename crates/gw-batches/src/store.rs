//! The tables of files and batches, shared with the Python gateway. Ported from `batch_store.py`.
//!
//! Every method blocks its thread. [`files`](crate::files) and [`batches`](crate::batches) add
//! what belongs to each kind of object.

use crate::batches::Job;
use crate::error::{Error, Result};
use crate::ledger::{self, Ledger, has_column};
use crate::text::fingerprint;
use gw_types::Value;
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::path::Path;

/// A part of a list that one client key may see.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Page {
    /// 1 to 100.
    pub limit: usize,
    /// The last handle of the page before.
    pub after: Option<String>,
    /// Oldest first.
    pub ascending: bool,
}

/// Files and batches in the spend database. Bodies stay with the provider.
pub struct BatchStore {
    pub(crate) ledger: Ledger,
}

impl BatchStore {
    /// `key` is the Fernet key in `FORGEBENCH_BATCH_STORAGE_KEY`. Creates the tables, or upgrades
    /// those of an older version, and refuses the tables of another ledger or key.
    pub fn open(path: &Path, ledger_id: &str, key: &str) -> Result<Self> {
        let store = Self { ledger: Ledger::open(path, ledger_id, key)? };
        store.ledger.transact(true, true, |db| store.prepare(db))?;
        Ok(store)
    }

    /// What [`open`](Self::open) would find, without changing anything. A ledger that was never
    /// used for files or batches is fine.
    pub fn check(path: &Path, ledger_id: &str, key: &str) -> Result<()> {
        let ledger = Ledger::open(path, ledger_id, key)?;
        ledger.transact(false, true, |db| {
            let known = "SELECT 1 FROM sqlite_master \
                         WHERE name IN ('batch_key', 'batch_files', 'batch_jobs')";
            if db.prepare(known)?.exists([])? { ledger.verify(db) } else { Ok(()) }
        })
    }

    /// The identity of the spend ledger.
    pub fn ledger_id(&self) -> &str {
        self.ledger.id()
    }

    fn prepare(&self, db: &Connection) -> Result<()> {
        let known = "SELECT 1 FROM sqlite_master \
                     WHERE name IN ('batch_key', 'batch_files', 'batch_jobs')";
        if !db.prepare(known)?.exists([])? {
            db.execute_batch(ledger::KEY_TABLE)?;
            db.execute("INSERT INTO batch_key VALUES (1, ?)", [self.ledger.proof()?])?;
            db.execute_batch(ledger::FILES_TABLE)?;
            db.execute_batch(ledger::FILES_INDEX)?;
        }
        self.ledger.verify(db)?;
        db.prepare("SELECT ordinal,digest,owner,route,locator,state,envelope FROM batch_files")?;
        if !has_column(db, "batch_key", "jobs_version")? {
            // The first version had files only.
            db.execute_batch(ledger::FILES_KIND)?;
            db.execute_batch(ledger::JOBS_TABLE)?;
            for index in ledger::JOBS_INDEXES {
                db.execute_batch(index)?;
            }
            let version =
                "ALTER TABLE batch_key ADD COLUMN jobs_version INTEGER NOT NULL DEFAULT 1";
            db.execute_batch(version)?;
        }
        let version = || -> Result<Option<i64>> {
            let mut query = db.prepare("SELECT jobs_version FROM batch_key WHERE slot=1")?;
            Ok(query.query_row([], |row| row.get(0)).optional()?)
        };
        if version()? == Some(1) {
            if !has_column(db, "batch_jobs", "poll_after")? {
                let lease =
                    "ALTER TABLE batch_jobs ADD COLUMN poll_after INTEGER NOT NULL DEFAULT 0";
                db.execute_batch(lease)?;
            }
            db.execute_batch(ledger::DUE_INDEX)?;
            db.execute_batch(ledger::CLAIMS_TABLE)?;
            // Before any new work. If two old jobs name one file, a person has to decide.
            let sql = format!(
                "SELECT {} FROM batch_jobs WHERE phase IN ('live','reporting')",
                crate::batches::COLUMNS
            );
            for row in rows(db, &sql, [])? {
                let job = self.decode_job(&row, None)?;
                self.claim_results(db, &job, job.snapshot.as_ref().ok_or(Error::Failed)?)?;
            }
            db.execute("UPDATE batch_key SET jobs_version=2 WHERE slot=1", [])?;
        }
        if version()? != Some(2) {
            return Err(Error::Failed);
        }
        for (table, columns) in [
            ("batch_files", crate::files::COLUMNS),
            ("batch_jobs", crate::batches::COLUMNS),
            ("batch_jobs", "ordinal,poll_after"),
        ] {
            db.prepare(&format!("SELECT {columns} FROM {table} LIMIT 0"))?;
        }
        Ok(())
    }

    /// Reserve a result file for a job at first sight, even before it can be downloaded. No other
    /// job and no upload can ever have it.
    pub(crate) fn claim_results(&self, db: &Connection, job: &Job, snapshot: &Value) -> Result<()> {
        for kind in ["output", "error"] {
            let Some(remote) = crate::batches::result_id(snapshot, kind) else { continue };
            let locator = fingerprint(&["openai", remote]);
            let owner = fingerprint(&[&job.handle]);
            if db.prepare_cached("SELECT 1 FROM batch_files WHERE locator=?")?.exists([&locator])? {
                return Err(Error::Unavailable);
            }
            let sql = "INSERT INTO batch_result_claims VALUES (?,?,?) ON CONFLICT DO NOTHING";
            db.execute(sql, params![locator, owner, kind])?;
            let sql =
                "SELECT 1 FROM batch_result_claims WHERE locator=? AND job_digest=? AND kind=?";
            if !db.prepare_cached(sql)?.exists(params![locator, owner, kind])? {
                return Err(Error::Unavailable);
            }
        }
        Ok(())
    }

    /// Never lists what the provider's project holds, and never leaves the caller's own objects.
    /// `make` runs on each row in turn, so that no more than one is decrypted at a time.
    pub(crate) fn page<T>(
        &self,
        from: &Listing<'_>,
        page: &Page,
        make: impl Fn(&Cells) -> Result<T>,
    ) -> Result<(Vec<T>, bool)> {
        if !(1..=100).contains(&page.limit) {
            return Err(Error::Failed);
        }
        if from.routes.is_empty() {
            return if page.after.is_some() {
                Err(Error::Unavailable)
            } else {
                Ok((vec![], false))
            };
        }
        let marks = vec!["?"; from.routes.len()].join(",");
        let mut visible = format!("owner=? AND route IN ({marks}) AND {}", from.filter);
        let mut values: Vec<rusqlite::types::Value> = vec![from.owner.to_owned().into()];
        values.extend(from.routes.iter().map(|route| route.clone().into()));
        let (order, beyond) = if page.ascending { ("ASC", '>') } else { ("DESC", '<') };
        let found = self.ledger.read(|db| {
            if let Some(after) = &page.after {
                if !(from.is_handle)(after) {
                    return Err(Error::Unavailable);
                }
                let sql =
                    format!("SELECT ordinal FROM {} WHERE {visible} AND digest=?", from.table);
                let mut wanted = values.clone();
                wanted.push(fingerprint(&[after]).into());
                let ordinal: Option<i64> = db
                    .query_row(&sql, rusqlite::params_from_iter(wanted), |row| row.get(0))
                    .optional()?;
                values.push(ordinal.ok_or(Error::Unavailable)?.into());
                visible.push_str(&format!(" AND ordinal{beyond}?"));
            }
            values.push(i64::try_from(page.limit + 1).unwrap_or(101).into());
            let sql = format!(
                "SELECT {} FROM {} WHERE {visible} ORDER BY ordinal {order} LIMIT ?",
                from.columns, from.table
            );
            rows(db, &sql, rusqlite::params_from_iter(values.drain(..)))
        })?;
        let made = found.iter().take(page.limit).map(make).collect::<Result<_>>()?;
        Ok((made, found.len() > page.limit))
    }
}

/// What a list may show.
pub(crate) struct Listing<'a> {
    pub table: &'static str,
    pub columns: &'static str,
    pub filter: &'static str,
    pub is_handle: fn(&str) -> bool,
    pub owner: &'a str,
    pub routes: &'a [String],
}

/// One row: text and numbers as text, and the envelope at the end.
pub(crate) struct Cells {
    pub text: Vec<Option<String>>,
    pub envelope: Vec<u8>,
}

pub(crate) fn cells(row: &Row<'_>) -> rusqlite::Result<Cells> {
    use rusqlite::types::ValueRef;
    let count = row.as_ref().column_count();
    let mut text = Vec::with_capacity(count);
    for at in 0..count.saturating_sub(1) {
        text.push(match row.get_ref(at)? {
            ValueRef::Null => None,
            ValueRef::Integer(number) => Some(number.to_string()),
            _ => Some(row.get(at)?),
        });
    }
    Ok(Cells { text, envelope: row.get(count.saturating_sub(1))? })
}

pub(crate) fn rows(
    db: &Connection,
    sql: &str,
    values: impl rusqlite::Params,
) -> Result<Vec<Cells>> {
    let mut query = db.prepare(sql)?;
    let found = query.query_map(values, cells)?.collect::<rusqlite::Result<_>>()?;
    Ok(found)
}

/// A statement that must change exactly one row.
pub(crate) fn one(changed: usize, otherwise: Error) -> Result<()> {
    if changed == 1 { Ok(()) } else { Err(otherwise) }
}
