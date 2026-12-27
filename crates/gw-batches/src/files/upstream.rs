//! The provider's Files API. Ported from `batch_files.py` and `file_metadata` in
//! `standalone_batch_jobs.py`.

use crate::error::{EVIDENCE, Error, Result, evidence};
use crate::http::{Ask, Http, METADATA, Method, exchange, object};
use crate::text::{exactly, is_remote, token};
use bytes::Bytes;
use gw_types::{AttemptCx, JsonText, Target, Value};

const FILES: &str = "/v1/files";

/// The provider's ID and time of a file that has exactly this size and purpose.
fn proven(data: &Value, size: Option<u64>, key: &str, purpose: &str) -> Result<(String, i64, u64)> {
    let text = |name: &str| data.get(name).and_then(Value::as_str);
    let whole = |name: &str| data.get(name)?.as_number().filter(|n| n.is_int())?.as_i64();
    let id = text("id").filter(|id| is_remote(id, "file-") && !id.contains(key)).ok_or(EVIDENCE)?;
    let created = whole("created_at").filter(|time| *time > 0).ok_or(EVIDENCE)?;
    let bytes = whole("bytes").and_then(|n| u64::try_from(n).ok()).ok_or(EVIDENCE)?;
    evidence(
        text("object") == Some("file")
            && text("purpose") == Some(purpose)
            && text("status") == Some("processed")
            && size.is_none_or(|size| size == bytes),
    )?;
    Ok((id.to_owned(), created, bytes))
}

/// Upload an input. Returns the provider's ID and time.
pub(crate) async fn upload(
    http: &dyn Http,
    target: &Target,
    cx: &AttemptCx,
    data: &[u8],
) -> Result<(String, i64)> {
    let boundary = token::<16>();
    let head = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nbatch\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"batch.jsonl\"\r\n\
         Content-Type: application/jsonl\r\n\r\n"
    );
    let tail = format!("\r\n--{boundary}--\r\n");
    let ask = Ask {
        method: Method::Post,
        path: FILES,
        mime: Some(format!("multipart/form-data; boundary={boundary}")),
        body: [head.as_bytes(), data, tail.as_bytes()].concat().into(),
        limit: METADATA,
    };
    let reply = object(&exchange(http, target, cx, ask).await?)?;
    let size = u64::try_from(data.len()).map_err(|_| EVIDENCE)?;
    let (id, created, _) = proven(&reply, Some(size), target.key.expose(), "batch")?;
    Ok((id, created))
}

/// What the provider says about a file. Returns its time and size.
pub(crate) async fn describe(
    http: &dyn Http,
    target: &Target,
    id: &str,
    purpose: &str,
) -> Result<(i64, u64)> {
    let cx = crate::http::attempt(target);
    let path = format!("{FILES}/{id}");
    let reply = object(&exchange(http, target, &cx, Ask::get(&path, METADATA)).await?)?;
    let (found, created, size) = proven(&reply, None, target.key.expose(), purpose)?;
    evidence(found == id)?;
    Ok((created, size))
}

/// The content of a file that must have exactly this size.
pub(crate) async fn content(
    http: &dyn Http,
    target: &Target,
    id: &str,
    size: u64,
    limit: usize,
) -> Result<Bytes> {
    let size = usize::try_from(size).ok().filter(|size| *size <= limit).ok_or(EVIDENCE)?;
    let cx = crate::http::attempt(target);
    let path = format!("{FILES}/{id}/content");
    let (status, data) = exchange(http, target, &cx, Ask::get(&path, size)).await?;
    evidence(status == 200 && data.len() == size)?;
    Ok(data)
}

/// Delete a file. Only the provider's exact confirmation is a success.
pub(crate) async fn delete(
    http: &dyn Http,
    target: &Target,
    cx: &AttemptCx,
    id: &str,
) -> Result<()> {
    let path = format!("{FILES}/{id}");
    let ask = Ask { method: Method::Delete, ..Ask::get(&path, 4096) };
    let (status, data) = exchange(http, target, cx, ask).await?;
    let proof = JsonText::client(data).map_err(|_| Error::Provider(502))?.value();
    let confirmed = status == 200
        && exactly(&proof, &["id", "object", "deleted"])
        && proof.get("id").and_then(Value::as_str) == Some(id)
        && proof.get("object").and_then(Value::as_str) == Some("file")
        && proof.get("deleted") == Some(&Value::Bool(true));
    if confirmed { Ok(()) } else { Err(Error::Provider(502)) }
}
