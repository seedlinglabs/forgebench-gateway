//! TLS from PEM files. HTTP/1.1 is the only protocol offered.
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::fmt;
use std::path::Path;
use std::sync::Arc;

/// Names the setting that is wrong, never a path or a key.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TlsError(pub &'static str);

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for TlsError {}

/// TLS 1.2 and 1.3 with the certificate chain in `cert`. Without `key`, the private key is
/// expected in the same file, as for `--ssl-certfile` in Python.
pub fn load(cert: &Path, key: Option<&Path>) -> Result<Arc<ServerConfig>, TlsError> {
    let chain: Vec<_> = CertificateDer::pem_file_iter(cert)
        .and_then(Iterator::collect)
        .map_err(|_| TlsError("cannot read --ssl-certfile"))?;
    if chain.is_empty() {
        return Err(TlsError("--ssl-certfile holds no certificate"));
    }
    let key = PrivateKeyDer::from_pem_file(key.unwrap_or(cert))
        .map_err(|_| TlsError("cannot read the private key of --ssl-certfile"))?;
    let provider = Arc::new(aws_lc_rs::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| TlsError("no TLS version is available"))?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|_| TlsError("the certificate and its private key do not match"))?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    // Clients that reconnect skip most of the handshake.
    config.ticketer = aws_lc_rs::Ticketer::new().map_err(|_| TlsError("no random numbers"))?;
    Ok(Arc::new(config))
}
