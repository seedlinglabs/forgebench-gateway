//! The key of the embedding cache. The cache itself is another package's.

use sha2::{Digest, Sha256};

/// Where one client's identical request is stored: Python's `BoundedResponseCache.key`.
///
/// `scope` is random per process, `credential` is the SHA-256 of the client's key, and `raw` is
/// the request body exactly as received. The client ID varies in length, so it is hashed first.
pub fn cache_key(scope: &[u8; 32], credential: &[u8; 32], client: &str, raw: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(scope)
        .chain_update(credential)
        .chain_update(Sha256::digest(client))
        .chain_update(raw)
        .finalize()
        .into()
}
