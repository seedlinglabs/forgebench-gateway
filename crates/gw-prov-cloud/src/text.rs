//! The credentials to hide.

use gw_types::{Secret, Target, mask};

/// Every credential a provider could echo in a reply to this target.
pub(crate) fn secrets(target: &Target) -> Vec<Secret> {
    let mut all: Vec<_> = target.replicas.iter().map(|replica| replica.key.clone()).collect();
    all.push(target.key.clone());
    all
}

/// `text` without these and anything that looks like a key.
pub(crate) fn hide(text: &str, secrets: &[Secret]) -> String {
    mask(text, secrets.iter().map(Secret::expose))
}
