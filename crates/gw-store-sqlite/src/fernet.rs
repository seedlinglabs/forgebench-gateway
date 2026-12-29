//! Fernet tokens, as Python's `cryptography` writes them: AES-128-CBC, then HMAC-SHA256. Stored
//! responses and batches encrypt their records with them. `github.com/fernet/spec` describes the format.

use aes::Aes128;
use base64::Engine;
use base64::alphabet::URL_SAFE as ALPHABET;
use base64::engine::general_purpose::URL_SAFE;
use base64::engine::{GeneralPurpose, GeneralPurposeConfig};
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use hmac::{Hmac, Mac};
use rand::TryRngCore;
use rand::rngs::OsRng;
use sha2::Sha256;
use std::time::{SystemTime, UNIX_EPOCH};

const VERSION: u8 = 0x80;
/// Version, time and IV.
const HEAD: usize = 1 + 8 + 16;
const TAG: usize = 32;

/// An encryption key. Never printed.
#[derive(Clone)]
pub struct Fernet {
    signing: [u8; 16],
    encryption: [u8; 16],
}

impl Fernet {
    /// 43 characters of `A-Za-z0-9_-` and one `=`, as the policy requires.
    pub fn new(key: &str) -> Option<Self> {
        // Python ignores the two unused bits of the last character.
        let lenient = GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true);
        let key = GeneralPurpose::new(&ALPHABET, lenient).decode(key).ok()?;
        let (signing, encryption) = key.split_at_checked(16)?;
        Some(Self { signing: signing.try_into().ok()?, encryption: encryption.try_into().ok()? })
    }

    fn tag(&self, signed: &[u8]) -> Option<Hmac<Sha256>> {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&self.signing).ok()?;
        mac.update(signed);
        Some(mac)
    }

    /// `None` only if the system has no randomness.
    pub fn encrypt(&self, data: &[u8]) -> Option<String> {
        let mut iv = [0; 16];
        OsRng.try_fill_bytes(&mut iv).ok()?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        self.seal(data, now, iv)
    }

    fn seal(&self, data: &[u8], time: u64, iv: [u8; 16]) -> Option<String> {
        let mut token = vec![VERSION];
        token.extend(time.to_be_bytes());
        token.extend(iv);
        let cipher = cbc::Encryptor::<Aes128>::new(&self.encryption.into(), &iv.into());
        token.extend(cipher.encrypt_padded_vec_mut::<Pkcs7>(data));
        let tag = self.tag(&token)?.finalize().into_bytes();
        token.extend(tag);
        Some(URL_SAFE.encode(token))
    }

    /// `None` if the token was made with another key or changed. Its age doesn't matter.
    pub fn decrypt(&self, token: &[u8]) -> Option<Vec<u8>> {
        let token = URL_SAFE.decode(token).ok()?;
        let (signed, tag) = token.split_at_checked(token.len().checked_sub(TAG)?)?;
        self.tag(signed)?.verify_slice(tag).ok()?;
        let (head, data) = signed.split_at_checked(HEAD)?;
        let iv: [u8; 16] = head.get(9..)?.try_into().ok()?;
        if head.first() != Some(&VERSION) {
            return None;
        }
        let cipher = cbc::Decryptor::<Aes128>::new(&self.encryption.into(), &iv.into());
        cipher.decrypt_padded_vec_mut::<Pkcs7>(data).ok()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// From the Fernet specification, `generate.json` and `verify.json`.
    #[test]
    fn the_published_vector() {
        let fernet = Fernet::new("cw_0x689RpI-jtRR7oE8h_eQsKImvJapLeSbXpwF4e4=").unwrap();
        let token = "gAAAAAAdwJ6wAAECAwQFBgcICQoLDA0ODy021cpGVWKZ_eEwCGM4BLLF_5CV9dOPmrhuVUPgJobwOz7JcbmrR64jVmpU4IwqDA==";
        let iv = std::array::from_fn(|i| i as u8);
        assert_eq!(fernet.seal(b"hello", 499_162_800, iv).unwrap(), token);
        assert_eq!(fernet.decrypt(token.as_bytes()).unwrap(), b"hello");
    }

    #[test]
    fn every_changed_byte_is_noticed() {
        let fernet = Fernet::new(&format!("{}=", "A".repeat(43))).unwrap();
        let other = Fernet::new(&format!("{}=", "B".repeat(43))).unwrap();
        let token = fernet.encrypt(&[7; 100]).unwrap();
        assert_eq!(fernet.decrypt(token.as_bytes()).unwrap(), [7; 100]);
        assert!(other.decrypt(token.as_bytes()).is_none());
        for at in 0..token.len() {
            let mut bad = token.clone().into_bytes();
            bad[at] = if bad[at] == b'A' { b'B' } else { b'A' };
            assert!(fernet.decrypt(&bad).is_none(), "{at}");
            assert!(fernet.decrypt(&token.as_bytes()[..at]).is_none(), "{at}");
        }
    }
}
