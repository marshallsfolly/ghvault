//! What happens between starting the app and having a vault open.

use vault_core::{
    Error, Result,
    github::{
        client::Client,
        pace::Cancel,
        repo::{Repo, RepoInfo},
    },
    index::Entry,
    keys::RecoveryKey,
    login::LoginFile,
    vault::{Known, Unlock, Vault},
};
use zeroize::Zeroizing;

use crate::{
    passphrase,
    storage::{Folders, Settings},
};

pub type Secret = Zeroizing<String>;

pub enum Command {
    Start,
    Connect(Cancel),
    ListRepos,
    ChooseRepo(String),
    CreateVault(Secret),
    RecoveryKeySaved,
    Unlock(Secret),
    UnlockWithRecoveryKey(Secret),
    Lock,
    /// Go back and pick another repository.
    ChangeRepo,
    SignOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoChoice {
    pub name: String,
    /// Vaults are only put in private repositories.
    pub private: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Screen {
    /// Something slow is happening. The text says what.
    Busy(&'static str),
    Connect,
    /// Waiting for the user to enter this code at this address.
    Code {
        code: String,
        address: String,
    },
    Repos(Vec<RepoChoice>),
    NewPassphrase {
        repo: String,
    },
    RecoveryKey {
        repo: String,
        key: Secret,
    },
    Unlock {
        repo: String,
    },
    Open {
        repo: String,
        files: usize,
        bytes: u64,
    },
}

/// A screen, with a problem to report on it if there is one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub screen: Screen,
    pub problem: Option<String>,
}

pub struct Flow {
    client: Client,
    folders: Folders,
    login: LoginFile,
    repo: Option<RepoInfo>,
    /// The latest list, to look up the one the user picks.
    repos: Vec<RepoInfo>,
    vault: Option<Vault>,
}

impl Flow {
    /// `login` must be the store that `client` was made with.
    pub fn new(client: Client, folders: Folders, login: LoginFile) -> Self {
        Self {
            client,
            repo: folders.load().repo,
            folders,
            login,
            repos: Vec::new(),
            vault: None,
        }
    }

    /// Carries out a command, showing progress and then where it led. Blocks,
    /// so call it off the UI thread.
    pub fn handle(&mut self, command: Command, show: &mut dyn FnMut(View)) {
        let retry = match &command {
            Command::CreateVault(_) => self
                .repo
                .clone()
                .map(|r| Screen::NewPassphrase { repo: r.full_name }),
            Command::Unlock(_) | Command::UnlockWithRecoveryKey(_) => self
                .repo
                .clone()
                .map(|r| Screen::Unlock { repo: r.full_name }),
            Command::ListRepos | Command::ChooseRepo(_) | Command::ChangeRepo => {
                Some(Screen::Repos(self.choices()))
            }
            _ => None,
        };
        let mut busy = |screen| {
            show(View {
                screen,
                problem: None,
            });
        };
        let view = match self.run(command, &mut busy) {
            Ok(screen) => View {
                screen,
                problem: None,
            },
            Err(Error::Cancelled) => View {
                screen: Screen::Connect,
                problem: None,
            },
            Err(Error::SignedOut) => View {
                screen: Screen::Connect,
                problem: Some("Your GitHub login has ended. Please connect again.".into()),
            },
            Err(Error::PassphraseChanged) => View {
                screen: retry_unlock(self.repo.as_ref()),
                problem: Some(
                    "The passphrase was changed on another computer. Enter the new one.".into(),
                ),
            },
            // Someone deleted the vault, or made one, since we last looked.
            Err(Error::NoVault) => View {
                screen: Screen::Repos(self.choices()),
                problem: Some("That repository no longer has a vault in it.".into()),
            },
            Err(Error::VaultExists) => View {
                screen: retry_unlock(self.repo.as_ref()),
                problem: Some("That repository already has a vault. Unlock it instead.".into()),
            },
            Err(e) => View {
                screen: retry.unwrap_or(Screen::Connect),
                problem: Some(explain(&e)),
            },
        };
        show(view);
    }

    fn run(&mut self, command: Command, busy: &mut dyn FnMut(Screen)) -> Result<Screen> {
        match command {
            Command::Start => {
                // Needs no network, so the app starts straight away.
                Ok(retry_unlock(self.repo.as_ref()))
            }
            Command::Connect(cancel) => {
                busy(Screen::Busy("Contacting GitHub"));
                let code = self.client.auth().start_login()?;
                busy(Screen::Code {
                    code: code.user_code.clone(),
                    address: code.verification_uri.clone(),
                });
                self.client.auth().finish_login(&code, &cancel)?;
                match &self.repo {
                    Some(repo) => Ok(Screen::Unlock {
                        repo: repo.full_name.clone(),
                    }),
                    None => self.list_repos(busy),
                }
            }
            Command::ListRepos => self.list_repos(busy),
            Command::ChooseRepo(name) => {
                let chosen = self.repos.iter().find(|r| r.full_name == name && r.private);
                let chosen = chosen.cloned().ok_or(Error::NoVault)?;
                busy(Screen::Busy("Looking for a vault"));
                let exists = Vault::exists(&Repo::new(self.client.clone(), &chosen))?;
                let repo = chosen.full_name.clone();
                self.repo = Some(chosen);
                Ok(if exists {
                    Screen::Unlock { repo }
                } else {
                    Screen::NewPassphrase { repo }
                })
            }
            Command::CreateVault(passphrase) => {
                if !passphrase::is_strong(&passphrase) {
                    return Err(Error::Io("Please choose a stronger passphrase.".into()));
                }
                busy(Screen::Busy("Creating your vault"));
                let (repo, name) = self.current()?;
                let (vault, recovery) = Vault::create(repo, &self.folders.index, &passphrase)?;
                self.keep_login(&vault);
                self.vault = Some(vault);
                // The key must be shown whatever happens to the settings.
                let _ = self.remember();
                Ok(Screen::RecoveryKey {
                    repo: name,
                    key: recovery.to_text(),
                })
            }
            Command::RecoveryKeySaved => self.opened(),
            Command::Unlock(passphrase) => self.unlock(Unlock::Passphrase(&passphrase), busy),
            Command::UnlockWithRecoveryKey(text) => {
                let key = RecoveryKey::from_text(&text).ok_or_else(|| {
                    Error::Io("That recovery key has a typing mistake or a missing part.".into())
                })?;
                self.unlock(Unlock::RecoveryKey(&key), busy)
            }
            Command::Lock => {
                self.vault = None;
                self.suspend_login();
                Ok(retry_unlock(self.repo.as_ref()))
            }
            Command::ChangeRepo => {
                self.vault = None;
                if !self.client.auth().signed_in() {
                    // The saved login is locked along with the vault.
                    self.repo = None;
                    return Ok(Screen::Connect);
                }
                self.list_repos(busy)
            }
            Command::SignOut => {
                self.vault = None;
                self.repo = None;
                self.repos.clear();
                self.folders.save(&Settings::default())?;
                self.client.auth().sign_out()?;
                Ok(Screen::Connect)
            }
        }
    }

    fn choices(&self) -> Vec<RepoChoice> {
        let choice = |r: &RepoInfo| RepoChoice {
            name: r.full_name.clone(),
            private: r.private,
        };
        self.repos.iter().map(choice).collect()
    }

    fn list_repos(&mut self, busy: &mut dyn FnMut(Screen)) -> Result<Screen> {
        busy(Screen::Busy("Finding your repositories"));
        self.repos = self.client.repositories()?;
        Ok(Screen::Repos(self.choices()))
    }

    fn current(&self) -> Result<(Repo, String)> {
        let info = self.repo.as_ref().ok_or(Error::NoVault)?;
        Ok((Repo::new(self.client.clone(), info), info.full_name.clone()))
    }

    fn remember(&self) -> Result<()> {
        self.folders.save(&Settings {
            repo: self.repo.clone(),
        })
    }

    fn unlock(&mut self, unlock: Unlock<'_>, busy: &mut dyn FnMut(Screen)) -> Result<Screen> {
        busy(Screen::Busy("Unlocking"));
        let (repo, name) = self.current()?;
        let known = if self.client.auth().signed_in() {
            None
        } else {
            let known = Known::unlock(&self.folders.index, &name, unlock)?;
            let known = known.ok_or(Error::SignedOut)?;
            self.login.unlock(known.master());
            let tokens = self.login.load().ok_or(Error::SignedOut)?;
            self.client.auth().resume(tokens);
            Some(known)
        };
        let resumed = known.is_some();
        let vault = match Vault::open_known(repo, &self.folders.index, unlock, known) {
            Ok(vault) => vault,
            Err(Error::SignedOut) => {
                self.client.auth().suspend();
                return Err(Error::SignedOut);
            }
            Err(e) => {
                if resumed {
                    self.suspend_login();
                }
                return Err(e);
            }
        };
        self.keep_login(&vault);
        self.vault = Some(vault);
        // Only a convenience, so not worth refusing to open the vault for.
        let _ = self.remember();
        self.opened()
    }

    fn keep_login(&self, vault: &Vault) {
        self.login.unlock(vault.master());
        // The login file reports trouble through `is_kept` instead.
        let _ = self.client.auth().keep();
    }

    /// Locks the login away with the vault, unless that would lose it.
    fn suspend_login(&self) {
        self.login.lock();
        if self.login.is_kept() {
            self.client.auth().suspend();
        }
    }

    fn opened(&self) -> Result<Screen> {
        let (_, repo) = self.current()?;
        let vault = self.vault.as_ref().ok_or(Error::NoVault)?;
        let sizes = vault
            .index()
            .entries()
            .filter_map(|(_, entry)| match entry {
                Entry::File(file) => Some(file.size),
                Entry::Folder => None,
            });
        let (files, bytes) = sizes.fold((0, 0), |(n, sum), size| (n + 1, sum + size));
        Ok(Screen::Open { repo, files, bytes })
    }
}

/// The unlock screen, or the first one if no vault is known.
fn retry_unlock(repo: Option<&RepoInfo>) -> Screen {
    match repo {
        Some(repo) => Screen::Unlock {
            repo: repo.full_name.clone(),
        },
        None => Screen::Connect,
    }
}

/// An error in words that say what to do about it.
fn explain(error: &Error) -> String {
    match error {
        Error::WrongKey => "That is not the right key for this vault.".into(),
        Error::Offline(_) => {
            "GitHub cannot be reached. Check your connection and try again.".into()
        }
        Error::RateLimited => "GitHub is busy limiting requests. Try again in a while.".into(),
        Error::Http {
            status: 403 | 404, ..
        } => "GitHub refused. Check that GHVault still has access to this repository.".into(),
        Error::RolledBack => {
            "GitHub returned an older version of this vault than this computer has seen. Someone \
             may have reset the repository. Nothing was changed."
                .into()
        }
        Error::Corrupt | Error::BadHeader(_) | Error::BadLength => {
            "Part of this vault is damaged or was altered.".into()
        }
        Error::UnsupportedVersion(_) => {
            "This vault was made by a newer GHVault. Please update.".into()
        }
        Error::Io(why) => why.clone(),
        other => other.to_string(),
    }
}
