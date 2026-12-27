//! Which certificates are trusted. There is no way to turn verification off.

use gw_types::ConfigError;
use rustls::client::Resumption;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use rustls::{ClientConfig, RootCertStore};
use rustls_native_certs::{CertificateResult, load_certs_from_paths, load_native_certs};
use std::fmt;
use std::path::Path;
use std::sync::Arc;

/// The certificate authorities that may vouch for a provider or an HTTPS proxy.
#[derive(Clone)]
pub struct Trust(RootCertStore);

impl fmt::Debug for Trust {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Trust").field("authorities", &self.0.len()).finish()
    }
}

impl Trust {
    /// `SSL_CERT_FILE`, else `SSL_CERT_DIR`, else the system's own list. A setting replaces the
    /// system list, as in Python and OpenSSL. Use [`add_pem`](Self::add_pem) to extend it.
    pub fn from_settings(file: Option<&str>, dir: Option<&str>) -> Result<Self, ConfigError> {
        if let Some(file) = file.filter(|v| !v.is_empty()) {
            let found = load_certs_from_paths(Some(Path::new(file)), None);
            Self::from_result(Some("SSL_CERT_FILE"), found)
        } else if let Some(dir) = dir.filter(|v| !v.is_empty()) {
            let found = load_certs_from_paths(None, Some(Path::new(dir)));
            Self::from_result(Some("SSL_CERT_DIR"), found)
        } else {
            Self::from_result(None, load_native_certs())
        }
    }

    fn from_result(setting: Option<&str>, found: CertificateResult) -> Result<Self, ConfigError> {
        // One damaged file in a system directory must not stop the gateway. A file that the
        // operator named must be readable.
        if let (Some("SSL_CERT_FILE"), false) = (setting, found.errors.is_empty()) {
            return Err(ConfigError("SSL_CERT_FILE could not be read".into()));
        }
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(found.certs);
        if roots.is_empty() {
            return Err(ConfigError(match setting {
                Some(name) => format!("{name} holds no usable CA certificate"),
                None => {
                    "The system has no CA certificates. Install them or set SSL_CERT_FILE".into()
                }
            }));
        }
        Ok(Self(roots))
    }

    /// Trust nothing yet. Follow with [`add_pem`](Self::add_pem).
    pub fn empty() -> Self {
        Self(RootCertStore::empty())
    }

    /// Also trust every certificate in this PEM text. One bad certificate refuses all of it.
    pub fn add_pem(&mut self, pem: &[u8]) -> Result<(), ConfigError> {
        let bad = || ConfigError("The additional CA file holds an invalid certificate".into());
        let mut roots = self.0.clone();
        for certificate in CertificateDer::pem_slice_iter(pem) {
            roots.add(certificate.map_err(|_| bad())?).map_err(|_| bad())?;
        }
        if roots.len() == self.0.len() {
            return Err(ConfigError("The additional CA file holds no certificate".into()));
        }
        self.0 = roots;
        Ok(())
    }

    /// TLS 1.2 and 1.3 with full verification of chain, dates and name on every connection.
    ///
    /// No resumption: rustls doesn't check the certificate again when it resumes. A server that
    /// can resume an earlier session, which was fully checked, would be accepted without a new
    /// look at its certificate, even if that has expired or changed since. A stranger can't
    /// resume, so on a fresh connection its certificate was always refused. No early data
    /// either, because it can be replayed.
    pub(crate) fn config(self) -> Result<Arc<ClientConfig>, ConfigError> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|_| ConfigError("TLS is unavailable".into()))?
            .with_root_certificates(self.0)
            .with_no_client_auth();
        config.resumption = Resumption::disabled();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }
}
