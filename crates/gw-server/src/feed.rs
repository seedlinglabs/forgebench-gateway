//! Opens the grant feed that the configuration asks for.

use gw_attempts::Log;
use gw_grant_feed::{Feed, Limits, Listen, Options};
use gw_http_server::{Readiness, tls};
use gw_policy_config::{FeedConfig, FeedListen};
use gw_types::Clock;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

pub(crate) const UNCERTIFIED: &str = "Unable to load the certificate and key of the grant feed";

pub(crate) fn open(config: &FeedConfig, clock: Arc<dyn Clock>, log: Log) -> Result<Feed, String> {
    let listen = match &config.listen {
        FeedListen::Unix(path) => Listen::Unix(path.clone()),
        FeedListen::Tcp(address, None) => Listen::Tcp(*address, None),
        FeedListen::Tcp(address, Some((cert, key))) => {
            let loaded = tls::load(cert, Some(key));
            Listen::Tcp(*address, Some(loaded.map_err(|_| UNCERTIFIED.to_owned())?))
        }
    };
    let options = Options {
        listen,
        token: config.token.clone(),
        lease_seconds: config.lease_seconds,
        limits: Limits::default(),
    };
    Feed::open(options, clock, log)
}

/// Ready once everything is that this process waits for.
pub(crate) struct Waits {
    ready: Readiness,
    python: AtomicBool,
    grants: AtomicBool,
}

impl Waits {
    /// Pass true for what is not used.
    pub fn new(ready: Readiness, python: bool, grants: bool) -> Arc<Self> {
        let waits = Self { ready, python: python.into(), grants: grants.into() };
        waits.tell();
        Arc::new(waits)
    }
    fn tell(&self) {
        self.ready.set(self.python.load(SeqCst) && self.grants.load(SeqCst));
    }
    /// Called again and again too, if every request needs Python.
    pub fn python(&self, up: bool) {
        self.python.store(up, SeqCst);
        self.tell();
    }
    /// Called again and again, so a crossing with the call above heals by itself.
    pub fn grants(&self, fresh: bool) {
        self.grants.store(fresh, SeqCst);
        self.tell();
    }
}
