//! The master key and the two ways to unlock it.

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305,
    aead::{Aead, Payload},
};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroizing;

use crate::{Error, Result, hex};

pub(crate) type Key = Zeroizing<[u8; 32]>;

pub(crate) fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| Error::Random)?;
    Ok(bytes)
}

fn random_key() -> Result<Key> {
    let mut key = Key::default();
    getrandom::fill(key.as_mut_slice()).map_err(|_| Error::Random)?;
    Ok(key)
}

/// HKDF-SHA256 to a 256-bit key.
pub(crate) fn derive(secret: &[u8; 32], salt: &[u8], info: &str) -> Key {
    let mut key = Key::default();
    Hkdf::<Sha256>::new(Some(salt), secret)
        .expand(info.as_bytes(), key.as_mut_slice())
        .expect("32 bytes is a valid HKDF output length");
    key
}

/// Encrypts everything in a vault. Wiped from memory when dropped.
pub struct MasterKey(pub(crate) Key);

impl MasterKey {
    pub(crate) fn generate() -> Result<Self> {
        random_key().map(Self)
    }

    /// For another thread. The copy is wiped too.
    pub(crate) fn copy(&self) -> Self {
        Self(self.0.clone())
    }
}

/// Digits and capitals without I, L, O and U, which are easily confused.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Unlocks a vault without the passphrase. Shown to the user once, at setup.
pub struct RecoveryKey(Key);

impl RecoveryKey {
    pub(crate) fn generate() -> Result<Self> {
        random_key().map(Self)
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// The key as text to write down: 14 groups of 4 letters and digits. The
    /// last 20 bits are a checksum, so that typing mistakes are noticed.
    pub fn to_text(&self) -> Zeroizing<String> {
        let mut bits = Zeroizing::new([0u8; 35]);
        bits[..32].copy_from_slice(self.0.as_slice());
        bits[32..].copy_from_slice(&Self::checksum(&self.0));
        // Allocated in full, so that growing leaves no copies in memory.
        let mut text = Zeroizing::new(String::with_capacity(69));
        for i in 0..56 {
            if i > 0 && i % 4 == 0 {
                text.push('-');
            }
            let value = (0..5).fold(0, |v, b| {
                let bit = i * 5 + b;
                v << 1 | (bits[bit / 8] >> (7 - bit % 8) & 1)
            });
            text.push(char::from(ALPHABET[usize::from(value)]));
        }
        text
    }

    /// Reads a key back, forgiving case, spacing and lookalike letters.
    pub fn from_text(text: &str) -> Option<Self> {
        let mut bits = Zeroizing::new([0u8; 35]);
        let mut count = 0;
        for c in text.chars().filter(|c| !c.is_whitespace() && *c != '-') {
            let c = match c.to_ascii_uppercase() {
                'O' => '0',
                'I' | 'L' => '1',
                other => other,
            };
            let value = ALPHABET.iter().position(|a| char::from(*a) == c)?;
            if count == 56 {
                return None;
            }
            for b in 0..5 {
                let bit = count * 5 + b;
                bits[bit / 8] |= ((value >> (4 - b) & 1) as u8) << (7 - bit % 8);
            }
            count += 1;
        }
        let mut key = Key::default();
        key.copy_from_slice(&bits[..32]);
        (count == 56 && bits[32..] == Self::checksum(&key)).then_some(Self(key))
    }

    fn checksum(key: &[u8; 32]) -> [u8; 3] {
        let hash = Sha256::digest(key);
        [hash[0], hash[1], hash[2] & 0xf0]
    }

    pub(crate) fn wrapping_key(&self) -> Key {
        derive(&self.0, b"", "ghvault/v1/recovery")
    }
}

/// Argon2id settings, stored so that they can be raised for new vaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Kdf {
    memory_kib: u32,
    passes: u32,
    lanes: u32,
    #[serde(with = "hex")]
    salt: [u8; 16],
}

impl Kdf {
    pub fn generate() -> Result<Self> {
        Ok(Self {
            memory_kib: 64 * 1024,
            passes: 3,
            lanes: 4,
            salt: random()?,
        })
    }

    pub fn derive(&self, passphrase: &str) -> Result<Key> {
        // `vault.json` comes from the network, so do not let it demand
        // unbounded memory or time.
        if self.memory_kib > 1024 * 1024 || self.passes > 16 || self.lanes > 16 {
            return Err(Error::BadHeader("key derivation settings are too high"));
        }
        let params = Params::new(self.memory_kib, self.passes, self.lanes, Some(32))
            .map_err(|_| Error::BadHeader("key derivation settings"))?;
        // Systems store accented letters in different ways. NFC makes the same
        // passphrase give the same key on all of them.
        let passphrase: Zeroizing<String> = Zeroizing::new(passphrase.nfc().collect());
        let mut key = Key::default();
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(passphrase.as_bytes(), &self.salt, key.as_mut_slice())
            .map_err(|_| Error::BadHeader("key derivation settings"))?;
        Ok(key)
    }
}

/// The master key, encrypted under a passphrase or recovery key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WrappedKey {
    #[serde(with = "hex")]
    nonce: [u8; 24],
    #[serde(with = "hex")]
    ciphertext: [u8; 48],
}

impl WrappedKey {
    pub fn wrap(master: &MasterKey, key: &Key, purpose: &str) -> Result<Self> {
        let nonce = random()?;
        let payload = Payload {
            msg: master.0.as_slice(),
            aad: purpose.as_bytes(),
        };
        let ciphertext = XChaCha20Poly1305::new((&**key).into())
            .encrypt((&nonce).into(), payload)
            .expect("a 32-byte message is within the cipher's limits");
        Ok(Self {
            nonce,
            ciphertext: ciphertext.try_into().expect("32 bytes plus a 16-byte tag"),
        })
    }

    pub fn unwrap(&self, key: &Key, purpose: &str) -> Result<MasterKey> {
        let payload = Payload {
            msg: &self.ciphertext,
            aad: purpose.as_bytes(),
        };
        let plain = XChaCha20Poly1305::new((&**key).into())
            .decrypt((&self.nonce).into(), payload)
            .map(Zeroizing::new)
            .map_err(|_| Error::WrongKey)?;
        let mut master = Key::default();
        master.copy_from_slice(&plain);
        Ok(MasterKey(master))
    }
}
