//! Keeps the GitHub login on this computer, encrypted with the vault's key.
//!
//! The app does not depend on a system keychain. Unlocking the local copy of
//! `vault.json` gives the key, so the user only ever types their passphrase.

use std::{
    fs, io,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305,
    aead::{Aead, Payload},
};
use zeroize::Zeroizing;

use crate::{
    Error, Result,
    github::auth::{TokenStore, Tokens},
    keys::{self, Key, MasterKey},
};

const MAGIC: &[u8] = b"GHVLOGIN\x01";
const NONCE_LEN: usize = 24;

/// Clones share the same file and key.
#[derive(Clone)]
pub struct LoginFile(Arc<Inner>);

struct Inner {
    path: PathBuf,
    /// Present only while a vault is open.
    key: Mutex<Option<Key>>,
    /// The newest login is in this file, not just in memory.
    kept: AtomicBool,
}

impl LoginFile {
    pub fn new(path: PathBuf) -> Self {
        Self(Arc::new(Inner {
            path,
            key: Mutex::default(),
            kept: AtomicBool::new(false),
        }))
    }

    fn key(&self) -> MutexGuard<'_, Option<Key>> {
        self.0.key.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lets logins be read and written, using the key of the vault being opened.
    pub fn unlock(&self, master: &MasterKey) {
        *self.key() = Some(keys::derive(&master.0, b"", "ghvault/v1/login"));
    }

    /// Drops the key. New logins then stay in memory only.
    pub fn lock(&self) {
        *self.key() = None;
    }

    /// Whether the newest login can be read back later.
    pub fn is_kept(&self) -> bool {
        self.0.kept.load(Ordering::Relaxed)
    }

    /// The saved login, or `None` if there is none for this vault.
    pub fn load(&self) -> Option<Tokens> {
        let file = fs::read(&self.0.path).ok()?;
        let (nonce, msg) = file.strip_prefix(MAGIC)?.split_at_checked(NONCE_LEN)?;
        let nonce: [u8; NONCE_LEN] = nonce.try_into().ok()?;
        let guard = self.key();
        let key = guard.as_ref()?;
        let plain = XChaCha20Poly1305::new((&**key).into())
            .decrypt((&nonce).into(), Payload { msg, aad: MAGIC })
            .map(Zeroizing::new)
            .ok()?;
        let tokens = serde_json::from_slice(&plain).ok()?;
        self.0.kept.store(true, Ordering::Relaxed);
        Some(tokens)
    }

    fn write(&self, key: &Key, tokens: &Tokens) -> Result<()> {
        let json = serde_json::to_vec(tokens).map_err(|e| Error::Io(e.to_string()))?;
        let json = Zeroizing::new(json);
        let nonce: [u8; NONCE_LEN] = keys::random()?;
        let payload = Payload {
            msg: json.as_slice(),
            aad: MAGIC,
        };
        let sealed = XChaCha20Poly1305::new((&**key).into())
            .encrypt((&nonce).into(), payload)
            .map_err(|_| Error::BadLength)?;
        if let Some(folder) = self.0.path.parent() {
            fs::create_dir_all(folder)?;
        }
        // GitHub accepts each renewal once, so never leave a half-written file.
        let temporary = self.0.path.with_extension("tmp");
        fs::write(&temporary, [MAGIC, &nonce, &sealed].concat())?;
        fs::rename(temporary, &self.0.path)?;
        Ok(())
    }
}

impl TokenStore for LoginFile {
    /// Never fails: a login that cannot be written still works until the app
    /// closes, and [`LoginFile::is_kept`] tells the difference.
    fn save(&self, tokens: &Tokens) -> Result<()> {
        let kept = match self.key().as_ref() {
            Some(key) => self.write(key, tokens).is_ok(),
            None => false,
        };
        self.0.kept.store(kept, Ordering::Relaxed);
        Ok(())
    }

    fn forget(&self) -> Result<()> {
        self.lock();
        self.0.kept.store(false, Ordering::Relaxed);
        match fs::remove_file(&self.0.path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
}
