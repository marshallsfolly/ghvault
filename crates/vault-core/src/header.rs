//! `vault.json`: everything needed to unlock a vault, apart from the secret.

use serde::{Deserialize, Serialize};

use crate::{
    Error, Result,
    keys::{Kdf, MasterKey, RecoveryKey, WrappedKey},
    vault::Unlock,
};

const VERSION: u32 = 1;
const PASSPHRASE: &str = "ghvault/v1/wrap/passphrase";
const RECOVERY: &str = "ghvault/v1/wrap/recovery";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaultHeader {
    version: u32,
    kdf: Kdf,
    passphrase: WrappedKey,
    recovery: WrappedKey,
}

impl VaultHeader {
    /// Creates a vault with a new random master key.
    pub fn create(passphrase: &str) -> Result<(Self, MasterKey, RecoveryKey)> {
        let master = MasterKey::generate()?;
        let recovery_key = RecoveryKey::generate()?;
        let kdf = Kdf::generate()?;
        let header = Self {
            version: VERSION,
            passphrase: WrappedKey::wrap(&master, &kdf.derive(passphrase)?, PASSPHRASE)?,
            recovery: WrappedKey::wrap(&master, &recovery_key.wrapping_key(), RECOVERY)?,
            kdf,
        };
        Ok((header, master, recovery_key))
    }

    /// Deliberately slow, so call it off the UI thread.
    pub fn unlock(&self, passphrase: &str) -> Result<MasterKey> {
        self.passphrase
            .unwrap(&self.kdf.derive(passphrase)?, PASSPHRASE)
    }

    pub fn unlock_with_recovery_key(&self, key: &RecoveryKey) -> Result<MasterKey> {
        self.recovery.unwrap(&key.wrapping_key(), RECOVERY)
    }

    /// Replaces the passphrase. The recovery key and stored data are unaffected.
    pub fn set_passphrase(&mut self, master: &MasterKey, passphrase: &str) -> Result<()> {
        let kdf = Kdf::generate()?;
        self.passphrase = WrappedKey::wrap(master, &kdf.derive(passphrase)?, PASSPHRASE)?;
        self.kdf = kdf;
        Ok(())
    }

    pub fn open(&self, unlock: Unlock<'_>) -> Result<MasterKey> {
        match unlock {
            Unlock::Passphrase(passphrase) => self.unlock(passphrase),
            Unlock::RecoveryKey(key) => self.unlock_with_recovery_key(key),
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("the header has only string and number fields")
    }

    pub fn from_json(json: &[u8]) -> Result<Self> {
        #[derive(Deserialize)]
        struct Probe {
            version: u32,
        }
        // Check the version first: a newer header may have fields we reject.
        let probe: Probe =
            serde_json::from_slice(json).map_err(|_| Error::BadHeader("vault.json"))?;
        if probe.version != VERSION {
            return Err(Error::UnsupportedVersion(probe.version));
        }
        serde_json::from_slice(json).map_err(|_| Error::BadHeader("vault.json"))
    }
}
