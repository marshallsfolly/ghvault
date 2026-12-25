//! Everything the app does that can be slow, and which screen follows.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use vault_core::{
    Error, Result,
    batch::Failure,
    compact::Waste,
    download::{Wanted, local_path, unused},
    github::{
        INSTALL_URL,
        client::Client,
        pace::Cancel,
        repo::{Repo, RepoInfo},
    },
    index::{Entry, Index, numbered},
    keys::RecoveryKey,
    login::LoginFile,
    storage::{DEFAULT_LIMIT, Split, Storage},
    vault::{Found, Known, TransferResult, Unlock, UploadOptions, Vault},
};
use zeroize::Zeroizing;

use crate::{
    local::Plan,
    passphrase,
    storage::{Folders, Settings},
    text::{name, size},
    transfer::{Job, Report},
};

/// Large assets fill a home connection with few at once, and small ones gain
/// from a few more.
const UPLOADS_AT_ONCE: usize = 3;
const DOWNLOADS_AT_ONCE: usize = 4;

pub type Secret = Zeroizing<String>;

pub enum Command {
    Start,
    Connect(Cancel),
    ListRepos,
    /// Looks quietly for a repository the user has just let the app use, and
    /// carries on with it.
    CheckRepos,
    ChooseRepo(String),
    CreateVault(Secret),
    RecoveryKeySaved,
    Unlock(Secret),
    UnlockWithRecoveryKey(Secret),
    /// Stores planned files.
    Upload(Plan, Arc<Job>),
    /// Saves files or folders from the vault into a folder on this computer.
    Download {
        paths: Vec<String>,
        to: PathBuf,
        job: Arc<Job>,
    },
    /// Deletes files or folders for good.
    Remove(Vec<String>),
    Rename {
        path: String,
        name: String,
    },
    /// Moves files or folders into a folder in the vault, making it if needed.
    MoveInto {
        paths: Vec<String>,
        folder: String,
    },
    /// Frees space left by removed files.
    Compact(Arc<Job>),
    /// Changes how much one of the vault's repositories may hold.
    SetLimit {
        repo: u64,
        limit: u64,
    },
    SetSplit(Split),
    /// Looks for repositories that could give the vault more room.
    FindSpare,
    AddRepo(String),
    /// Moves files out of a repository, and stops using it.
    RemoveRepo(u64, Arc<Job>),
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
    Repos {
        repos: Vec<RepoChoice>,
        /// Where the user gives the app access to one.
        access_url: String,
    },
    NewPassphrase {
        repo: String,
    },
    RecoveryKey {
        repo: String,
        key: Secret,
    },
    Unlock {
        repo: String,
        /// The vault's main repository, if it is lost and this one is to take
        /// its place.
        lost: Option<String>,
    },
    Open {
        repo: String,
        index: Arc<Index>,
        /// The repositories it is spread over.
        storage: Storage,
        /// Repositories that could be added, if the user asked for them.
        spare: Option<Vec<String>>,
        /// How a transfer went, if one just ended.
        report: Option<Report>,
        /// Entries to go to and select.
        reveal: Vec<String>,
        /// What compacting would do, if it is worth it.
        waste: Option<Waste>,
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
    /// The main repository that `repo` is to take the place of.
    lost: Option<String>,
    /// The latest list, to look up the one the user picks.
    repos: Vec<RepoInfo>,
    access_url: String,
    /// The user is looking at the list of repositories.
    choosing: bool,
    vault: Option<Vault>,
    patient: bool,
}

impl Flow {
    /// `login` must be the store that `client` was made with.
    pub fn new(client: Client, folders: Folders, login: LoginFile) -> Self {
        let settings = folders.load();
        Self {
            client,
            repo: settings.repo,
            lost: None,
            folders,
            login,
            repos: Vec::new(),
            access_url: INSTALL_URL.to_owned(),
            choosing: false,
            vault: None,
            patient: false,
        }
    }

    /// Waits for another GHVault on this computer to finish, instead of
    /// reporting that it is busy.
    pub fn be_patient(&mut self) {
        self.patient = true;
    }

    /// Carries out a command, showing progress and then where it led. Blocks,
    /// so call it off the UI thread.
    pub fn handle(&mut self, mut command: Command, show: &mut dyn FnMut(View)) {
        if matches!(command, Command::CheckRepos) {
            match self.new_repos() {
                None => return,
                Some(new) => match <[String; 1]>::try_from(new) {
                    Ok([name]) => command = Command::ChooseRepo(name),
                    Err(_) => {
                        return show(View {
                            screen: self.repos_screen(),
                            problem: None,
                        });
                    }
                },
            }
        }
        let retry = match &command {
            Command::CreateVault(_) => self
                .repo
                .clone()
                .map(|r| Screen::NewPassphrase { repo: r.full_name }),
            Command::Unlock(_) | Command::UnlockWithRecoveryKey(_) => Some(self.locked()),
            Command::ListRepos | Command::ChooseRepo(_) | Command::ChangeRepo => {
                Some(self.repos_screen())
            }
            // The vault is still open.
            Command::RecoveryKeySaved
            | Command::SetLimit { .. }
            | Command::SetSplit(_)
            | Command::FindSpare
            | Command::AddRepo(_)
            | Command::RemoveRepo(..)
            | Command::Upload(..)
            | Command::Download { .. }
            | Command::Remove(_)
            | Command::Rename { .. }
            | Command::MoveInto { .. }
            | Command::Compact(_) => self.opened(None, vec![]).ok(),
            _ => None,
        };
        // Another GHVault on this computer uses the same files. Held for one
        // command at a time, so that an open window is not in the way.
        let _alone = match uses_files(&command).then(|| self.folders.lock(self.patient)) {
            Some(Err(e)) => {
                return show(View {
                    screen: retry.unwrap_or_else(|| self.locked()),
                    problem: Some(explain(&e)),
                });
            }
            Some(Ok(lock)) => {
                self.catch_up();
                Some(lock)
            }
            None => None,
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
                screen: self.locked(),
                problem: Some(
                    "The passphrase was changed on another computer. Enter the new one.".into(),
                ),
            },
            // Someone deleted the vault, or made one, since we last looked.
            Err(Error::NoVault) => View {
                screen: self.repos_screen(),
                problem: Some("That repository no longer has a vault in it.".into()),
            },
            Err(Error::VaultExists) => View {
                screen: self.locked(),
                problem: Some("That repository already has a vault. Unlock it instead.".into()),
            },
            Err(e) => View {
                screen: retry.unwrap_or(Screen::Connect),
                problem: Some(explain(&e)),
            },
        };
        self.choosing = matches!(view.screen, Screen::Repos { .. });
        show(view);
    }

    fn run(&mut self, command: Command, busy: &mut dyn FnMut(Screen)) -> Result<Screen> {
        match command {
            Command::Start => {
                // Needs no network, so the app starts straight away.
                Ok(self.locked())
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
                    Some(_) => Ok(self.locked()),
                    None => self.list_repos(busy),
                }
            }
            Command::ListRepos | Command::CheckRepos => self.list_repos(busy),
            Command::ChooseRepo(name) => {
                let chosen = self.repos.iter().find(|r| r.full_name == name && r.private);
                let chosen = chosen.cloned().ok_or(Error::NoVault)?;
                busy(Screen::Busy("Looking for a vault"));
                self.lost = None;
                let find = |info: &RepoInfo| Vault::find(&Repo::new(self.client.clone(), info));
                match find(&chosen)? {
                    Found::Nothing => {
                        let repo = chosen.full_name.clone();
                        self.repo = Some(chosen);
                        return Ok(Screen::NewPassphrase { repo });
                    }
                    Found::Vault => self.repo = Some(chosen),
                    Found::Part { main, id } => {
                        let same = |r: &&RepoInfo| r.full_name == main || (id != 0 && r.id == id);
                        let found = self.repos.iter().find(same).cloned();
                        match found {
                            Some(found) if find(&found)? == Found::Vault => self.repo = Some(found),
                            _ => {
                                self.repo = Some(chosen);
                                self.lost = Some(main);
                            }
                        }
                    }
                }
                Ok(self.locked())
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
            Command::RecoveryKeySaved => self.opened(None, vec![]),
            Command::Unlock(passphrase) => self.unlock(Unlock::Passphrase(&passphrase), busy),
            Command::UnlockWithRecoveryKey(text) => {
                let key = RecoveryKey::from_text(&text).ok_or_else(|| {
                    Error::Io("That recovery key has a typing mistake or a missing part.".into())
                })?;
                self.unlock(Unlock::RecoveryKey(&key), busy)
            }
            Command::Upload(plan, job) => {
                let report = self.upload(&plan, &job)?;
                self.opened(Some(report), plan.top.into_iter().collect())
            }
            Command::Download { paths, to, job } => {
                let report = self.download(&paths, &to, &job)?;
                self.opened(Some(report), vec![])
            }
            Command::Remove(paths) => {
                self.vault()?.remove(&paths)?;
                self.opened(None, vec![])
            }
            Command::Rename { path, name } => {
                let place = self.vault()?.rename(&path, &name)?;
                self.opened(None, vec![place])
            }
            Command::MoveInto { paths, folder } => {
                let places = self.vault()?.move_into(&paths, &folder)?;
                self.opened(None, places)
            }
            Command::Compact(job) => {
                let report = self.compact(&job)?;
                self.opened(Some(report), vec![])
            }
            Command::SetLimit { repo, limit } => {
                self.vault()?.set_limit(repo, limit)?;
                self.opened(None, vec![])
            }
            Command::SetSplit(split) => {
                self.vault()?.set_split(split)?;
                self.opened(None, vec![])
            }
            Command::FindSpare => {
                self.repos = self.client.repositories()?;
                let mut screen = self.opened(None, vec![])?;
                if let Screen::Open { storage, spare, .. } = &mut screen {
                    let used = |r: &RepoInfo| storage.repos.iter().any(|s| s.name == r.full_name);
                    let free = self.repos.iter().filter(|r| r.private && !used(r));
                    *spare = Some(free.map(|r| r.full_name.clone()).collect());
                }
                Ok(screen)
            }
            Command::AddRepo(name) => {
                let chosen = self.repos.iter().find(|r| r.full_name == name);
                let chosen = chosen.cloned().ok_or(Error::Conflict)?;
                let added = self.vault()?.add_repo(&chosen, DEFAULT_LIMIT);
                added.map_err(|e| match e {
                    // It would otherwise be taken for the open vault's own.
                    Error::VaultExists => Error::Io(
                        "That repository has a vault of its own, so it can't be added.".into(),
                    ),
                    other => other,
                })?;
                self.opened(None, vec![])
            }
            Command::RemoveRepo(id, job) => {
                let result = self.vault()?.remove_repo(id, &options(&job), &job.progress);
                let complete = result.failures.is_empty();
                let mut report = report(
                    result,
                    (
                        &format!("{} is removed", job.name),
                        "Its files are in your other repositories. You can delete it on GitHub.",
                    ),
                    "Every file is still stored. Remove it again to finish.",
                );
                if !complete {
                    report.complete = false;
                    report.title = format!("{} is still in use", job.name);
                    report.note = "Some of its files could not be moved.".into();
                }
                self.opened(Some(report), vec![])
            }
            Command::Lock => {
                self.vault = None;
                self.suspend_login();
                Ok(self.locked())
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
                self.lost = None;
                self.repos.clear();
                self.remember()?;
                self.client.auth().sign_out()?;
                Ok(Screen::Connect)
            }
        }
    }

    /// GitHub accepts each renewal of a login once, so continue from the
    /// newest, which another GHVault may have saved.
    fn catch_up(&self) {
        if self.vault.is_some()
            && self.login.is_kept()
            && let Some(tokens) = self.login.load()
        {
            self.client.auth().resume(tokens);
        }
    }

    /// The unlock screen, or the first one if no vault is known.
    fn locked(&self) -> Screen {
        match &self.repo {
            Some(repo) => Screen::Unlock {
                repo: repo.full_name.clone(),
                lost: self.lost.clone(),
            },
            None => Screen::Connect,
        }
    }

    fn repos_screen(&self) -> Screen {
        let choice = |r: &RepoInfo| RepoChoice {
            name: r.full_name.clone(),
            private: r.private,
        };
        Screen::Repos {
            repos: self.repos.iter().map(choice).collect(),
            access_url: self.access_url.clone(),
        }
    }

    /// Names of private repositories that have appeared since the last look, or
    /// `None` if nothing changed.
    fn new_repos(&mut self) -> Option<Vec<String>> {
        if !self.choosing {
            return None;
        }
        // The user is on GitHub's site, so a passing problem is not news.
        let found = self.client.repositories().ok()?;
        if found == self.repos {
            return None;
        }
        let known = std::mem::replace(&mut self.repos, found);
        let is_new = |r: &&RepoInfo| r.private && !known.iter().any(|k| k.full_name == r.full_name);
        let new = self.repos.iter().filter(is_new);
        Some(new.map(|r| r.full_name.clone()).collect())
    }

    fn list_repos(&mut self, busy: &mut dyn FnMut(Screen)) -> Result<Screen> {
        busy(Screen::Busy("Finding your repositories"));
        self.repos = self.client.repositories()?;
        // The direct page is for the first time. After that GitHub has a page of
        // its own for changing the choice.
        self.access_url = match self.repos.is_empty() {
            true => self.client.permission_url().ok(),
            false => None,
        }
        .unwrap_or_else(|| INSTALL_URL.to_owned());
        Ok(self.repos_screen())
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
        let opened = match self.lost {
            Some(_) => Vault::restore(repo, &self.folders.index, unlock),
            None => Vault::open_known(repo, &self.folders.index, unlock, known),
        };
        let vault = match opened {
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
        self.lost = None;
        // Only a convenience, so not worth refusing to open the vault for.
        let _ = self.remember();
        self.opened(None, vec![])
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

    fn vault(&mut self) -> Result<&mut Vault> {
        self.vault.as_mut().ok_or(Error::NoVault)
    }

    fn opened(&self, report: Option<Report>, reveal: Vec<String>) -> Result<Screen> {
        let (_, repo) = self.current()?;
        let vault = self.vault.as_ref().ok_or(Error::NoVault)?;
        Ok(Screen::Open {
            repo,
            index: vault.shared_index(),
            storage: vault.storage(),
            spare: None,
            report,
            reveal,
            waste: vault.waste(),
        })
    }

    fn upload(&mut self, plan: &Plan, job: &Job) -> Result<Report> {
        let vault = self.vault()?;
        let mut result = vault.upload(&plan.batch, options(job), &job.progress);
        if result.stopped.is_none() {
            result.stopped = vault.save(plan.folder_changes()).err();
        }
        result.failures.extend(plan.skipped.iter().cloned());
        let done = match plan.batch.asset_count() {
            1 => "1 asset added.".to_owned(),
            n => format!("{n} assets added."),
        };
        Ok(report(
            result,
            (&format!("{} is stored", plan.name), &done),
            "Finished assets are kept. Add the same files again to carry on.",
        ))
    }

    fn compact(&mut self, job: &Job) -> Result<Report> {
        let vault = self.vault()?;
        let frees = |vault: &Vault| vault.waste().map_or(0, |w| w.frees);
        let before = frees(vault);
        let result = vault.compact(&options(job), &job.progress);
        let freed = before.saturating_sub(frees(vault));
        Ok(report(
            result,
            (
                "Vault compacted",
                &format!("{} freed on GitHub.", size(freed)),
            ),
            "Every file is still stored. Compact again to finish.",
        ))
    }

    fn download(&self, paths: &[String], to: &Path, job: &Job) -> Result<Report> {
        let vault = self.vault.as_ref().ok_or(Error::NoVault)?;
        let index = vault.index();
        let mut wanted = Vec::new();
        let mut folders = Vec::new();
        let mut unfinished = Vec::new();
        let mut roots: Vec<PathBuf> = Vec::new();
        for path in paths {
            // Search results from different folders can share a name.
            let names = std::iter::once(name(path).to_owned())
                .chain((2..).map(|n| numbered(name(path), n)));
            let root = names
                .map(|name| unused(&local_path(to, &name)))
                .find(|root| !roots.contains(root))
                .unwrap_or_else(|| to.to_owned());
            let own = index.get(path).map(|entry| (root.clone(), entry));
            let inside = index
                .under(path)
                .map(|(inner, entry)| (local_path(&root, &inner[path.len() + 1..]), entry));
            for (to, entry) in own.into_iter().chain(inside) {
                match entry {
                    Entry::File(file) => wanted.push(Wanted {
                        file: file.clone(),
                        to,
                    }),
                    Entry::Folder => folders.push(to),
                    Entry::Partial(_) => unfinished.push(Failure {
                        path: to.display().to_string(),
                        reason: "its upload is unfinished".into(),
                    }),
                }
            }
            roots.push(root);
        }
        let made = folders.iter().try_for_each(std::fs::create_dir_all);
        let mut result = match made {
            Ok(()) => vault.download(&wanted, DOWNLOADS_AT_ONCE, &job.cancel, &job.progress),
            Err(e) => TransferResult {
                failures: Vec::new(),
                stopped: Some(e.into()),
            },
        };
        result.failures.extend(unfinished);
        let (title, place) = match &roots[..] {
            [root] => (format!("{} is saved", job.name), root.as_path()),
            _ => (format!("{} are saved", job.name), to),
        };
        Ok(report(
            result,
            (&title, &format!("Look in {}.", place.display())),
            &format!("Files that finished are in {}.", to.display()),
        ))
    }
}

/// Whether a command reads or writes what is kept on this computer.
fn uses_files(command: &Command) -> bool {
    !matches!(
        command,
        Command::Start
            | Command::Connect(_)
            | Command::ListRepos
            | Command::CheckRepos
            | Command::ChooseRepo(_)
            | Command::ChangeRepo
            | Command::RecoveryKeySaved
            | Command::Lock
    )
}

fn options(job: &Job) -> UploadOptions {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    UploadOptions {
        at_once: UPLOADS_AT_ONCE,
        now: now.map_or(0, |d| d.as_nanos() as i64),
        cancel: job.cancel.clone(),
    }
}

/// Describes how a transfer ended. `kept` says what is left if it stopped.
fn report(result: TransferResult, (title, note): (&str, &str), kept: &str) -> Report {
    let TransferResult { failures, stopped } = result;
    let complete = stopped.is_none();
    let (title, note) = match stopped {
        None => (title.to_owned(), note.to_owned()),
        Some(Error::Cancelled) => ("Cancelled".to_owned(), kept.to_owned()),
        Some(e) => (
            "Stopped early".to_owned(),
            format!("{} {kept}", explain(&e)),
        ),
    };
    Report {
        title,
        note,
        failures,
        complete,
    }
}

/// A short list of what was left out.
pub fn describe(failures: &[Failure]) -> String {
    const SHOWN: usize = 3;
    let mut text = match failures.len() {
        0 => return String::new(),
        1 => "1 file was left out:".to_owned(),
        n => format!("{n} files were left out:"),
    };
    for failure in &failures[..failures.len().min(SHOWN)] {
        text += &format!("\n{}: {}", failure.path, failure.reason);
    }
    if failures.len() > SHOWN {
        text += &format!("\nand {} more", failures.len() - SHOWN);
    }
    text
}

/// An error in words that say what to do about it.
fn explain(error: &Error) -> String {
    match error {
        Error::WrongKey => "That is not the right key for this vault.".into(),
        Error::Offline(_) => {
            "GitHub cannot be reached. Check your connection and try again.".into()
        }
        Error::SignedOut => "Your GitHub login has ended. Lock the vault and connect again.".into(),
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
        Error::Conflict => {
            "That name is already taken, or the file changed on another computer.".into()
        }
        Error::Full => {
            "Your repositories have reached their limits. Raise one or add a repository in Storage."
                .into()
        }
        Error::StorageRepo => {
            "That repository gives extra room to a vault in another one. Choose a different one."
                .into()
        }
        Error::BadPath => "That name can't be used.".into(),
        Error::Io(why) => why.clone(),
        other => other.to_string(),
    }
}
