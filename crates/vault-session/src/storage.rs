//! What the app keeps on this computer, besides the encrypted login: which
//! repository was used last.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use vault_core::{Error, Result, github::repo::RepoInfo};

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Settings {
    pub repo: Option<RepoInfo>,
}

/// Folders the app may write to.
#[derive(Clone)]
pub struct Folders {
    pub settings: PathBuf,
    /// Encrypted copies of vault indexes.
    pub index: PathBuf,
    /// The encrypted GitHub login.
    pub login: PathBuf,
    /// Locked by whoever is using the others.
    pub lock: PathBuf,
}

impl Folders {
    pub fn standard() -> Option<Self> {
        let data = dirs::data_local_dir()?.join("ghvault");
        Some(Self {
            settings: dirs::config_dir()?.join("ghvault"),
            index: data.join("index"),
            login: data.join("login"),
            lock: data.join("lock"),
        })
    }

    /// Keeps other GHVaults on this computer from using the folders until the
    /// result is dropped, or this program ends.
    pub fn lock(&self, wait: bool) -> Result<fs::File> {
        if let Some(folder) = self.lock.parent() {
            fs::create_dir_all(folder)?;
        }
        let mut options = fs::OpenOptions::new();
        let file = options.create(true).append(true).open(&self.lock)?;
        let busy = match wait {
            true => {
                file.lock()?;
                false
            }
            false => match file.try_lock() {
                Ok(()) => false,
                Err(fs::TryLockError::WouldBlock) => true,
                Err(fs::TryLockError::Error(e)) => return Err(e.into()),
            },
        };
        match busy {
            true => Err(Error::Io(
                "GHVault is busy elsewhere on this computer, in a window or a terminal. Try again \
                 when that is done."
                    .into(),
            )),
            false => Ok(file),
        }
    }

    /// Unreadable settings only mean choosing the repository again.
    pub fn load(&self) -> Settings {
        let json = fs::read(self.settings.join("settings.json")).unwrap_or_default();
        serde_json::from_slice(&json).unwrap_or_default()
    }

    pub fn save(&self, settings: &Settings) -> Result<()> {
        fs::create_dir_all(&self.settings)?;
        let json = serde_json::to_vec_pretty(settings).map_err(|e| Error::Io(e.to_string()))?;
        let temporary = self.settings.join("settings.json.tmp");
        fs::write(&temporary, json)?;
        fs::rename(temporary, self.settings.join("settings.json"))?;
        Ok(())
    }
}

/// Saves a recovery key as a text file that other accounts on this computer
/// cannot read, without replacing an earlier one. Returns where it is.
pub fn save_recovery_key(folder: &Path, repo: &str, key: &str) -> std::io::Result<PathBuf> {
    let text = format!(
        "GHVault recovery key\n\nRepository: {repo}\nKey: {key}\n\n\
         Anyone with this key and access to the repository can open the vault.\n\
         Keep it somewhere safe, away from this computer.\n"
    );
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut number = 1;
    loop {
        let name = match number {
            1 => "ghvault-recovery-key.txt".to_owned(),
            n => format!("ghvault-recovery-key-{n}.txt"),
        };
        let path = folder.join(name);
        match options.open(&path) {
            Ok(mut file) => {
                file.write_all(text.as_bytes())?;
                file.sync_all()?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => number += 1,
            Err(e) => return Err(e),
        }
    }
}
