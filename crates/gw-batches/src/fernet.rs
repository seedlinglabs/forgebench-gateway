//! Fernet tokens, as Python's `cryptography` makes them: AES-128-CBC and HMAC-SHA256.
//! `github.com/fernet/spec` describes the format.

use aes::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use base64::Engine;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, URL_SAFE};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::time::{SystemTime, UNIX_EPOCH};

/// Python ignores the spare bits at the end of a key.
const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::URL_SAFE,
    GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
);

pub(crate) struct Fernet {
    signing: [u8; 16],
    encryption: [u8; 16],
}

impl Fernet {
    /// `None` unless the key is 43 characters of URL-safe Base64 and `=`.
    pub fn new(key: &str) -> Option<Self> {
        let key = LENIENT.decode(key).ok()?;
        let (signing, encryption) = key.split_at_checked(16)?;
        Some(Self { signing: signing.try_into().ok()?, encryption: encryption.try_into().ok()? })
    }

    fn mac(&self, data: &[u8]) -> Option<Hmac<Sha256>> {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&self.signing).ok()?;
        mac.update(data);
        Some(mac)
    }

    pub fn encrypt(&self, data: &[u8]) -> Option<Vec<u8>> {
        let time = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        self.seal(data, time, rand::random())
    }

    fn seal(&self, data: &[u8], time: u64, iv: [u8; 16]) -> Option<Vec<u8>> {
        let cipher = cbc::Encryptor::<aes::Aes128>::new(&self.encryption.into(), &iv.into());
        let mut token = Vec::with_capacity(data.len() + 73);
        token.push(0x80);
        token.extend_from_slice(&time.to_be_bytes());
        token.extend_from_slice(&iv);
        token.extend_from_slice(&cipher.encrypt_padded_vec_mut::<Pkcs7>(data));
        let tag = self.mac(&token)?.finalize().into_bytes();
        token.extend_from_slice(&tag);
        Some(URL_SAFE.encode(token).into_bytes())
    }

    /// `None` for a token that this key didn't make or that was changed.
    pub fn decrypt(&self, token: &[u8]) -> Option<Vec<u8>> {
        let token = URL_SAFE.decode(token).ok()?;
        let (signed, tag) = token.split_at_checked(token.len().checked_sub(32)?)?;
        // Compares in constant time.
        self.mac(signed)?.verify_slice(tag).ok()?;
        let (&version, rest) = signed.split_first()?;
        let (iv, data) = rest.get(8..)?.split_at_checked(16)?;
        if version != 0x80 {
            return None;
        }
        let cipher = cbc::Decryptor::<aes::Aes128>::new_from_slices(&self.encryption, iv).ok()?;
        cipher.decrypt_padded_vec_mut::<Pkcs7>(data).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "cw_0x689RpI-jtRR7oE8h_eQsKImvJapLeSbXpwF4e4=";
    /// From the specification's `generate.json`.
    const TOKEN: &str = "gAAAAAAdwJ6wAAECAwQFBgcICQoLDA0ODy021cpGVWKZ_eEwCGM4BLLF_5CV9dOPmrhuVUPgJobwOz7JcbmrR64jVmpU4IwqDA==";

    #[test]
    fn the_specification_vector() -> Result<(), &'static str> {
        let fernet = Fernet::new(KEY).ok_or("key")?;
        let iv = std::array::from_fn(|at| at as u8);
        let made = fernet.seal(b"hello", 499_162_800, iv).ok_or("seal")?;
        assert_eq!(std::str::from_utf8(&made), Ok(TOKEN));
        assert_eq!(fernet.decrypt(&made).as_deref(), Some(&b"hello"[..]));
        for at in 0..made.len() {
            let mut bad = made.clone();
            bad[at] = if bad[at] == b'A' { b'B' } else { b'A' };
            assert_eq!(fernet.decrypt(&bad), None, "{at}");
            assert_eq!(fernet.decrypt(&made[..at]), None, "{at}");
        }
        assert!(Fernet::new("short").is_none());
        Ok(())
    }
}
