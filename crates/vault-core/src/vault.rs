//! A vault in a GitHub repository: opening it, adding files, reading them back.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
};

use sha2::{Digest, Sha256};

use crate::{
    Error, Result,
    batch::{AssetReader, Batch, Failure},
    compact,
    github::{
        pace::Cancel,
        repo::{RemoteAsset, Repo, RepoInfo},
    },
    header::VaultHeader,
    hex,
    index::{Change, Entry, Index, check_path},
    keys::{self, MasterKey, RecoveryKey},
    object::ObjectId,
    read::Store,
    remote::{Claim, DATA_RELEASE, Remote, Room, lock},
    segment::{self, Head, Segment},
    storage::{HOME, Split, Storage, StoreRepo},
};

const HEADER: &str = "vault.json";
const INDEX_DIR: &str = "index/";
/// In a repository that gives extra room to a vault, says which one.
const MARKER: &str = "ghvault-storage.json";
/// Save the index after this many assets, so a crash loses little progress.
const SAVE_EVERY: usize = 16;
/// Or after this many bytes, which is one full asset.
const SAVE_EVERY_BYTES: u64 = 2_000_000_000;
/// Assets that no index mentions may belong to an upload on another computer,
/// unless they are older than this.
const LEFTOVER_AGE: i64 = 24 * 3600;
/// Check that uploads are still there if saving them took this long, well
/// before another computer could take them for leftovers.
const RECHECK_AFTER: u64 = 12 * 3600 * 1000;
const UPLOAD_TRIES: u32 = 5;
const SAVE_TRIES: u32 = 10;
const REMOVE_TRIES: u32 = 3;

const README: &str = "\
# GHVault

This repository holds an encrypted vault made with GHVault. Its files are in the
releases, and `index/` lists them in encrypted form.

To restore it on another computer: install GHVault from
https://ghvault.marshall.nexus, sign in to GitHub, choose this repository and
enter the vault's passphrase or recovery key. Nobody, including GitHub and the
makers of GHVault, can open the vault without one of those.

Do not edit or delete anything here by hand. Deleting a release destroys files.
";

const STORAGE_README: &str = "\
# GHVault storage

This repository gives extra room to an encrypted GHVault vault in another
repository, which `ghvault-storage.json` names. Its files are in the releases.

Do not edit or delete anything here by hand. Deleting a release destroys files.
";

/// What a repository is used for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// Nothing to do with GHVault.
    Nothing,
    Vault,
    /// It gives extra room to the vault in this repository. `id` is GitHub's
    /// number for that one, or 0.
    Part {
        main: String,
        id: u64,
    },
}

/// What opens a vault.
#[derive(Clone, Copy)]
pub enum Unlock<'a> {
    Passphrase(&'a str),
    RecoveryKey(&'a RecoveryKey),
}

/// What this computer remembers of a vault. It can be unlocked without a
/// network, which is how the saved login is reached.
pub struct Known {
    header: VaultHeader,
    master: MasterKey,
}

impl Known {
    /// Unlocks the local copy, or returns `None` if there is not one.
    pub fn unlock(cache_dir: &Path, repo: &str, unlock: Unlock<'_>) -> Result<Option<Self>> {
        let Some(header) = Cache::new(cache_dir, repo).header() else {
            return Ok(None);
        };
        let master = header.open(unlock)?;
        Ok(Some(Self { header, master }))
    }

    pub fn master(&self) -> &MasterKey {
        &self.master
    }
}

pub struct Vault {
    pub(crate) repo: Repo,
    master: MasterKey,
    header: VaultHeader,
    index: Arc<Index>,
    head: Option<Head>,
    commit: String,
    /// Index segments in the repository, with their blob ids. A segment we
    /// have just saved has no known blob id.
    segments: BTreeMap<ObjectId, Option<String>>,
    /// Encrypted size of each segment loaded or saved.
    sizes: BTreeMap<ObjectId, u64>,
    cache: Cache,
    remote: Arc<Remote>,
    /// Uploaded files that could not be added to the index yet.
    unsaved: Vec<Change>,
    /// When the oldest upload that is not saved yet was finished.
    unsaved_since: Option<u64>,
}

impl Vault {
    /// Makes a new vault. `cache_dir` is a folder on this computer that keeps
    /// an encrypted copy of the index.
    pub fn create(repo: Repo, cache_dir: &Path, passphrase: &str) -> Result<(Self, RecoveryKey)> {
        let (header, master, recovery) = VaultHeader::create(passphrase)?;
        let commit = match repo.head()? {
            Some(commit) => commit,
            None => {
                repo.create_first_file("README.md", README.as_bytes())?;
                repo.head()?.ok_or(Error::Conflict)?
            }
        };
        let files = repo.files(&commit)?;
        if files.contains_key(HEADER) {
            return Err(Error::VaultExists);
        }
        if files.contains_key(MARKER) {
            return Err(Error::StorageRepo);
        }
        let json = header.to_json();
        let add = [(HEADER.to_owned(), json.as_bytes())];
        let commit = match repo.commit(&commit, "Create vault", &add, &[]) {
            Ok(commit) => commit,
            // It may have worked without us hearing back. Giving up then would
            // leave a vault whose recovery key nobody has seen.
            Err(e) if may_have_saved(&e) => {
                repo.client.backoff(1)?;
                let commit = repo.head()?.ok_or(Error::NoVault)?;
                let files = repo.files(&commit)?;
                match files.get(HEADER) {
                    Some(sha) if repo.blob(sha)? == json.as_bytes() => commit,
                    Some(_) => return Err(Error::VaultExists),
                    None => return Err(e),
                }
            }
            Err(e) => return Err(e),
        };
        let remote = Remote::load(&repo)?;
        let vault = Self {
            cache: Cache::new(cache_dir, repo.name()),
            remote,
            repo,
            master,
            header,
            index: Arc::default(),
            head: None,
            commit,
            segments: BTreeMap::new(),
            sizes: BTreeMap::new(),
            unsaved: Vec::new(),
            unsaved_since: None,
        };
        vault.cache.clear()?;
        vault.cache.write_header(&vault.header)?;
        // Copies left by an earlier vault, if any, are of no use to this one.
        vault.remote.clear_copies()?;
        vault.copy_index()?;
        Ok((vault, recovery))
    }

    /// What a repository is used for.
    pub fn find(repo: &Repo) -> Result<Found> {
        let Some(commit) = repo.head()? else {
            return Ok(Found::Nothing);
        };
        let files = repo.files(&commit)?;
        if files.contains_key(HEADER) {
            return Ok(Found::Vault);
        }
        match files.get(MARKER) {
            Some(sha) => {
                let marker: serde_json::Value =
                    serde_json::from_slice(&repo.blob(sha)?).unwrap_or_default();
                Ok(Found::Part {
                    main: marker["vault"].as_str().unwrap_or_default().to_owned(),
                    id: marker["repo"].as_u64().unwrap_or_default(),
                })
            }
            None => Ok(Found::Nothing),
        }
    }

    /// Opens a vault whose main repository is lost, from the copy of the index
    /// in one of its others, which becomes the main one.
    pub fn restore(repo: Repo, cache_dir: &Path, unlock: Unlock<'_>) -> Result<Self> {
        let copies = Remote::load(&repo)?.read_copies()?;
        let header = VaultHeader::from_json(copies.get(HEADER).ok_or(Error::NoVault)?)?;
        let master = header.open(unlock)?;
        let segments: Vec<(ObjectId, &[u8])> = copies
            .iter()
            .filter_map(|(name, bytes)| Some((ObjectId::parse(name)?, bytes.as_slice())))
            .collect();
        // Make sure that it is complete before relying on it.
        segment::load(&master, segments.iter().copied(), None)?;
        let json = header.to_json();
        let mut add = vec![(HEADER.to_owned(), json.as_bytes())];
        add.extend(
            segments
                .iter()
                .map(|(id, bytes)| (segment_path(*id), *bytes)),
        );
        let commit = repo.head()?.ok_or(Error::NoVault)?;
        let files = repo.files(&commit)?;
        let delete = files.contains_key(MARKER).then(|| MARKER.to_owned());
        let delete: Vec<String> = delete.into_iter().collect();
        repo.commit(&commit, "Restore vault", &add, &delete)?;
        // Opening it does the rest.
        Self::open_known(repo, cache_dir, unlock, Some(Known { header, master }))
    }

    /// Finishes [`Vault::restore`]: the index still says that this repository is
    /// one of the others.
    fn settle_in(&mut self) -> Result<()> {
        let repos = self.index.repos();
        let own = repos.iter().find(|r| r.id != HOME && r.id == self.repo.id);
        let Some(own) = own.cloned() else {
            return Ok(());
        };
        for repo in self.remote.others() {
            if repo.id != own.id {
                match self.mark(&repo) {
                    // It has been put to another use, which is not our concern.
                    Ok(()) | Err(Error::StorageRepo | Error::VaultExists) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        let home = StoreRepo {
            id: HOME,
            name: String::new(),
            limit: own.limit,
        };
        self.save(vec![Change::DropRepo { id: own.id }, Change::SetRepo(home)])?;
        self.reload()
    }

    /// Notes in a repository that it belongs to this vault. Fails if another
    /// computer changes the repository at the same time.
    fn mark(&self, repo: &Repo) -> Result<()> {
        let tag = keys::derive(&self.master.0, &[], "ghvault/v1/storage");
        let marker = serde_json::json!({
            "vault": self.repo.name(),
            "repo": self.repo.id,
            "id": hex::encode(tag.as_slice()),
        });
        let commit = repo.head()?.ok_or(Error::Conflict)?;
        let files = repo.files(&commit)?;
        if files.contains_key(HEADER) {
            return Err(Error::VaultExists);
        }
        if let Some(sha) = files.get(MARKER) {
            let found: serde_json::Value =
                serde_json::from_slice(&repo.blob(sha)?).unwrap_or_default();
            if found == marker {
                return Ok(());
            }
            if found["id"] != marker["id"] {
                return Err(Error::StorageRepo);
            }
        } else {
            let mut releases = repo.releases()?.into_iter();
            if releases.any(|r| r.tag_name.starts_with(DATA_RELEASE)) {
                return Err(Error::StorageRepo);
            }
        }
        let marker = marker.to_string();
        let add = [(MARKER.to_owned(), marker.as_bytes())];
        repo.commit(&commit, "Give room to a vault", &add, &[])?;
        Ok(())
    }

    pub fn open(repo: Repo, cache_dir: &Path, unlock: Unlock<'_>) -> Result<Self> {
        Self::open_known(repo, cache_dir, unlock, None)
    }

    /// Opens a vault, without repeating the slow part if [`Known::unlock`] has
    /// already done it.
    pub fn open_known(
        repo: Repo,
        cache_dir: &Path,
        unlock: Unlock<'_>,
        known: Option<Known>,
    ) -> Result<Self> {
        let commit = repo.head()?.ok_or(Error::NoVault)?;
        let files = repo.files(&commit)?;
        let header = repo.blob(files.get(HEADER).ok_or(Error::NoVault)?)?;
        let header = VaultHeader::from_json(&header)?;
        let cache = Cache::new(cache_dir, repo.name());
        let master = match known {
            Some(known) if known.header == header => known.master,
            Some(_) => {
                let master = header.open(unlock);
                // The local copy is out of date, which would keep refusing the
                // new passphrase.
                cache.write_header(&header)?;
                master.map_err(|e| match e {
                    Error::WrongKey => Error::PassphraseChanged,
                    other => other,
                })?
            }
            None => header.open(unlock)?,
        };
        cache.write_header(&header)?;
        let remote = Remote::load(&repo)?;
        let mut vault = Self {
            head: cache.head(),
            remote,
            cache,
            repo,
            master,
            header,
            index: Arc::default(),
            commit: String::new(),
            segments: BTreeMap::new(),
            sizes: BTreeMap::new(),
            unsaved: Vec::new(),
            unsaved_since: None,
        };
        vault.load(commit, &files)?;
        vault.settle_in()?;
        Ok(vault)
    }

    pub fn index(&self) -> &Index {
        &self.index
    }

    /// The index as it is now, to use while the vault is busy.
    pub fn shared_index(&self) -> Arc<Index> {
        self.index.clone()
    }

    pub fn header(&self) -> &VaultHeader {
        &self.header
    }

    pub fn master(&self) -> &MasterKey {
        &self.master
    }

    /// Where to read files from, for [`crate::read`].
    pub fn store(&self) -> &impl Store {
        &*self.remote
    }

    /// The repositories this vault is spread over, and what is in them.
    pub fn storage(&self) -> Storage {
        self.remote.storage()
    }

    /// Changes how later uploads are spread over repositories and releases.
    /// What is stored already stays where it is.
    pub fn set_split(&mut self, split: Split) -> Result<()> {
        self.save(vec![Change::SetSplit(split)])
    }

    /// Changes how much a repository may hold. What is over it stays.
    pub fn set_limit(&mut self, id: u64, limit: u64) -> Result<()> {
        let mut repos = self.index.repos().into_iter();
        let repo = repos.find(|r| r.id == id).ok_or(Error::Conflict)?;
        self.save(vec![Change::SetRepo(StoreRepo { limit, ..repo })])
    }

    /// Lets the vault keep assets in another repository too.
    ///
    /// It must not be in use by another vault, because each vault takes assets
    /// that it does not know for leftovers.
    pub fn add_repo(&mut self, info: &RepoInfo, limit: u64) -> Result<()> {
        if info.id == HOME || !info.private {
            return Err(Error::Conflict);
        }
        if self.index.repos().iter().any(|r| r.id == info.id) {
            return Ok(());
        }
        let repo = Repo::new(self.repo.client.clone(), info);
        if repo.head()?.is_none() {
            repo.create_first_file("README.md", STORAGE_README.as_bytes())?;
        }
        self.mark(&repo)?;
        self.save(vec![Change::SetRepo(StoreRepo {
            id: info.id,
            name: info.full_name.clone(),
            limit,
        })])
    }

    /// Picks up changes saved by other computers.
    pub fn refresh(&mut self) -> Result<()> {
        for attempt in 0.. {
            let commit = self.repo.head()?.ok_or(Error::NoVault)?;
            if commit == self.commit {
                self.remote.sync(&self.index);
                return Ok(());
            }
            let files = self.repo.files(&commit)?;
            match self.load(commit, &files) {
                // GitHub can briefly show an old commit after a save.
                Err(Error::RolledBack) if attempt < 3 => self.repo.client.backoff(attempt)?,
                other => return other,
            }
        }
        unreachable!("the loop only ends by returning")
    }

    fn load(&mut self, commit: String, files: &BTreeMap<String, String>) -> Result<()> {
        let segments: BTreeMap<ObjectId, Option<String>> = files
            .iter()
            .filter_map(|(path, sha)| {
                let id = ObjectId::parse(path.strip_prefix(INDEX_DIR)?)?;
                Some((id, Some(sha.clone())))
            })
            .collect();

        let mut use_cache = true;
        let (bytes, index, head) = loop {
            let mut bytes = BTreeMap::new();
            for (id, sha) in &segments {
                let cached = use_cache.then(|| self.cache.read(*id)).flatten();
                let segment = match (cached, sha) {
                    (Some(cached), _) => cached,
                    (None, Some(sha)) => self.repo.blob(sha)?,
                    (None, None) => return Err(Error::Corrupt),
                };
                bytes.insert(*id, segment);
            }
            let all = bytes.iter().map(|(id, b)| (*id, b.as_slice()));
            match segment::load(&self.master, all, self.head) {
                Ok((index, head)) => break (bytes, index, head),
                // Our own copy may be damaged, so try GitHub's.
                Err(Error::Corrupt | Error::BadHeader(_) | Error::BadLength) if use_cache => {
                    use_cache = false;
                }
                Err(e) => return Err(e),
            }
        };
        self.cache.store(&bytes, head)?;
        self.sizes = bytes.iter().map(|(id, b)| (*id, b.len() as u64)).collect();
        self.segments = segments;
        self.index = Arc::new(index);
        self.head = head;
        self.commit = commit;
        self.remote.sync(&self.index);
        Ok(())
    }

    /// Saves changes, merging them if another computer saved first.
    pub fn save(&mut self, mut changes: Vec<Change>) -> Result<()> {
        self.save_from(&mut changes)
    }

    /// Adds uploaded files to the index. If that fails, they are kept and
    /// included in the next attempt, so nothing has to be uploaded again.
    ///
    /// `put` remembers how each file was last recorded, by the path it was
    /// planned for. Someone may have used or changed that path since.
    fn save_uploaded(
        &mut self,
        changes: Vec<Change>,
        put: &mut HashMap<String, Entry>,
    ) -> Result<()> {
        let mut pending = std::mem::take(&mut self.unsaved);
        let mut result = self.settle(&mut pending, changes, put);
        if result.is_ok() {
            match self.are_gone(&pending) {
                Ok(false) => result = self.save_from(&mut pending),
                Ok(true) => {
                    // They can never be saved, so do not try again.
                    self.unsaved_since = None;
                    return Err(Error::Io(
                        "The upload was paused for too long. Add the files again.".into(),
                    ));
                }
                Err(e) => result = Err(e),
            }
        }
        match result {
            Ok(()) => self.unsaved_since = None,
            Err(_) => self.unsaved = pending,
        }
        result
    }

    /// Adds changes to `pending`, at paths where they replace nothing but
    /// earlier versions of themselves.
    fn settle(
        &self,
        pending: &mut Vec<Change>,
        changes: Vec<Change>,
        put: &mut HashMap<String, Entry>,
    ) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let mut next = Index::clone(&self.index);
        let mut result = pending.iter().try_for_each(|change| next.apply(change));
        for mut change in changes {
            if let Change::Put { path, entry } = &mut change {
                let last = put.insert(path.clone(), entry.clone());
                let place = last.and_then(|last| {
                    if next.get(path) == Some(&last) {
                        return Some(path.clone());
                    }
                    let mut entries = next.entries();
                    let found = entries.find(|(_, entry)| **entry == last);
                    found.map(|(path, _)| path.to_owned())
                });
                *path = place.unwrap_or_else(|| next.unused_path(path));
            }
            result = result.and_then(|()| next.apply(&change));
            pending.push(change);
        }
        result
    }

    /// After a long pause, such as a computer asleep, finds out whether uploads
    /// were taken for leftovers in the meantime.
    fn are_gone(&mut self, changes: &[Change]) -> Result<bool> {
        let now = self.repo.client.now();
        let since = *self.unsaved_since.get_or_insert(now);
        if now.saturating_sub(since) < RECHECK_AFTER {
            return Ok(false);
        }
        self.reload()?;
        if !self.remote.is_complete() {
            // They may be in the part we cannot see.
            return Err(Error::Offline("a repository cannot be reached".into()));
        }
        let there = lock(&self.remote.assets);
        Ok(changes.iter().any(|change| match change {
            Change::AddAsset { id, .. } => !there.contains_key(id),
            _ => false,
        }))
    }

    /// Lists again what is in the releases.
    fn reload(&mut self) -> Result<()> {
        self.remote = Remote::load(&self.repo)?;
        self.remote.sync(&self.index);
        Ok(())
    }

    /// Tries again to add files that were uploaded but not saved.
    pub fn save_unsaved(&mut self) -> Result<()> {
        self.save_uploaded(Vec::new(), &mut HashMap::new())
    }

    /// Removes files, and folders with everything in them. Assets that nothing
    /// else uses are deleted straight away.
    pub fn remove(&mut self, paths: &[String]) -> Result<()> {
        let mut gone = BTreeSet::new();
        for path in paths {
            if self.index.get(path).is_some() {
                gone.insert(path.clone());
            }
            gone.extend(self.index.under(path).map(|(inner, _)| inner.to_owned()));
        }
        let entries = gone.iter().filter_map(|path| self.index.get(path));
        let used: HashSet<ObjectId> = entries.flat_map(Entry::extents).map(|e| e.asset).collect();
        let changes = gone.into_iter().map(|path| Change::Remove { path });
        self.save_and_free(changes.collect(), paths, used)
    }

    /// Moves files or folders into another folder, which need not exist yet.
    /// Returns where they ended up, numbered if a name was taken.
    pub fn move_into(&mut self, paths: &[String], folder: &str) -> Result<Vec<String>> {
        let mut next = Index::clone(&self.index);
        let mut changes = Vec::new();
        let mut places = Vec::new();
        for from in paths {
            let name = from.rsplit('/').next().unwrap_or(from);
            let to = match folder {
                "" => name.to_owned(),
                _ => format!("{folder}/{name}"),
            };
            if to == *from {
                places.push(to);
                continue;
            }
            let to = next.unused_path(&to);
            let change = Change::Move {
                from: from.clone(),
                to: to.clone(),
            };
            next.apply(&change)?;
            changes.push(change);
            places.push(to);
        }
        self.save_and_free(changes, paths, HashSet::new())?;
        Ok(places)
    }

    /// Gives a file or folder another name, and returns its new path. Fails
    /// with [`Error::Conflict`] if the name is taken.
    pub fn rename(&mut self, path: &str, name: &str) -> Result<String> {
        if name.contains('/') {
            return Err(Error::BadPath);
        }
        let to = match path.rsplit_once('/') {
            Some((folder, _)) => format!("{folder}/{name}"),
            None => name.to_owned(),
        };
        check_path(&to)?;
        if to != path {
            self.save(vec![Change::Move {
                from: path.to_owned(),
                to: to.clone(),
            }])?;
        }
        Ok(to)
    }

    /// Saves changes that take `paths` away, keeping the folders they were in,
    /// then deletes those of `candidates` that nothing uses any more.
    fn save_and_free(
        &mut self,
        mut changes: Vec<Change>,
        paths: &[String],
        candidates: HashSet<ObjectId>,
    ) -> Result<()> {
        let mut next = Index::clone(&self.index);
        for change in &changes {
            next.apply(change)?;
        }
        let is_taken = |folder: &str| {
            let inside = |p: &String| folder == p || folder.starts_with(&format!("{p}/"));
            paths.iter().any(inside)
        };
        for (folder, _) in paths.iter().filter_map(|p| p.rsplit_once('/')) {
            if !next.is_used(folder) && !is_taken(folder) {
                let change = Change::Put {
                    path: folder.to_owned(),
                    entry: Entry::Folder,
                };
                next.apply(&change)?;
                changes.push(change);
            }
        }
        let dead = drop_dead(&next, candidates, &mut changes);
        self.save(changes)?;
        self.free(&dead);
        Ok(())
    }

    /// Deletes assets that are no longer in the index. What cannot be deleted
    /// now is a leftover, which compacting deals with.
    fn free(&self, assets: &[ObjectId]) {
        for id in assets {
            // Another computer may have been using it after all.
            if self.index.asset(*id).is_some() {
                continue;
            }
            if self.remote.delete(*id).is_err() {
                break;
            }
        }
    }

    /// Assets on GitHub that no index mentions, left by interrupted work.
    fn leftovers(&self) -> Vec<(ObjectId, u64)> {
        self.remote.leftovers(&self.index, LEFTOVER_AGE)
    }

    /// What compacting would do now, or `None` if it is not worth it.
    pub fn waste(&self) -> Option<compact::Waste> {
        let mut waste = compact::plan(&self.index).waste(&self.index);
        for (_, size) in self.leftovers() {
            waste.assets += 1;
            waste.frees += size;
        }
        (waste.assets > 0).then_some(waste)
    }

    /// Packs what is still in use from part-empty assets into new ones, then
    /// deletes the old ones.
    ///
    /// An old asset is deleted only once the index no longer needs it, so
    /// stopping at any point loses nothing.
    pub fn compact(&mut self, options: &UploadOptions, progress: &Progress) -> TransferResult {
        let failed = |e| TransferResult {
            failures: Vec::new(),
            stopped: Some(e),
        };
        // In this order, an asset that is listed but not in the index is not
        // about to be mentioned by an index we have not seen.
        if let Err(e) = self.reload().and_then(|()| self.refresh()) {
            return failed(e);
        }
        let old = compact::plan(&self.index).rebuild.into_iter().collect();
        let result = self.repack(&old, Room::Any, options, progress);
        if result.stopped.is_none() {
            let leftovers: Vec<_> = self.leftovers().into_iter().map(|(id, _)| id).collect();
            self.free(&leftovers);
        }
        result
    }

    /// Takes a repository out of the vault, after moving what it holds into the
    /// others. Stopping at any point loses nothing.
    pub fn remove_repo(
        &mut self,
        id: u64,
        options: &UploadOptions,
        progress: &Progress,
    ) -> TransferResult {
        let mut result = TransferResult {
            failures: Vec::new(),
            stopped: None,
        };
        // Another computer may add to it while we empty it.
        for _ in 0..REMOVE_TRIES {
            let inside = match self.find_inside(id) {
                Ok(inside) => inside,
                Err(e) => {
                    result.stopped = Some(e);
                    return result;
                }
            };
            result = self.repack(&inside, Room::Without(id), options, progress);
            if result.stopped.is_some() || !result.failures.is_empty() {
                return result;
            }
            match self.save(vec![Change::DropRepo { id }]) {
                Ok(()) => {
                    // The vault no longer needs it, so tidying up may fail.
                    let _ = self.tidy_up(id);
                    return result;
                }
                Err(Error::Conflict) => result.stopped = Some(Error::Conflict),
                Err(e) => {
                    result.stopped = Some(e);
                    return result;
                }
            }
        }
        result
    }

    /// The vault's assets in a repository that is to be removed.
    fn find_inside(&mut self, id: u64) -> Result<HashSet<ObjectId>> {
        self.reload()?;
        self.refresh()?;
        if id == HOME || !self.index.repos().iter().any(|r| r.id == id) {
            return Err(Error::Conflict);
        }
        let storage = self.remote.storage();
        let reachable = storage.repos.iter().any(|r| r.id == id && r.reachable);
        let inside = self.remote.assets_in(id);
        let known = lock(&self.remote.assets);
        let mut wanted = self.index.assets();
        // What it holds is lost if it goes now.
        if !reachable && wanted.any(|(asset, _)| !known.contains_key(&asset)) {
            return Err(Error::Io(
                "That repository can't be reached, so its files can't be moved out of it. Give \
                 GHVault access to it first."
                    .into(),
            ));
        }
        drop(known);
        let ours = |asset: &ObjectId| self.index.asset(*asset).is_some();
        Ok(inside.into_iter().filter(ours).collect())
    }

    /// Leaves a repository that was removed as it was before it was added,
    /// apart from its history.
    fn tidy_up(&self, id: u64) -> Result<()> {
        let old = self.remote.leftovers_in(id, &self.index, LEFTOVER_AGE);
        for asset in old {
            self.remote.delete(asset)?;
        }
        let Some(repo) = self.remote.vacate(id)? else {
            return Ok(());
        };
        let commit = repo.head()?.ok_or(Error::Conflict)?;
        if repo.files(&commit)?.contains_key(MARKER) {
            repo.commit(&commit, "Leave the vault", &[], &[MARKER.to_owned()])?;
        }
        Ok(())
    }

    /// Stores the used parts of some assets again, elsewhere, and deletes the
    /// old ones.
    fn repack(
        &mut self,
        old: &HashSet<ObjectId>,
        room: Room,
        options: &UploadOptions,
        progress: &Progress,
    ) -> TransferResult {
        let ranges = compact::live_ranges(&self.index, old);
        let sources = ranges.iter().map(|range| {
            let len = self.index.asset(range.asset).map_or(0, |a| a.len);
            compact::Stored::new(
                self.remote.clone(),
                self.master.copy(),
                self.repo.client.cancelled_by(options.cancel.clone()),
                range.clone(),
                len,
            )
        });
        let batch = compact::batch(sources);
        let mut result = self.send(&batch, options, progress, room, &mut |vault, last| {
            let mut changes = compact::changes(&ranges, batch.take_changes(options.now));
            let mut next = Index::clone(&vault.index);
            for change in &changes {
                next.apply(change)?;
            }
            // At the end, also what earlier interruptions left empty.
            let candidates = match last && matches!(room, Room::Any) {
                true => next.assets().map(|(id, _)| id).collect(),
                false => old.clone(),
            };
            let dead = drop_dead(&next, candidates, &mut changes);
            vault.save(changes)?;
            vault.free(&dead);
            Ok(())
        });
        if self.unsaved.is_empty() {
            self.unsaved_since = None;
        }
        // Its parts have no names that mean anything to the user.
        result.failures.truncate(1);
        for failure in &mut result.failures {
            failure.path = "Some stored data could not be moved".into();
        }
        result
    }

    /// On failure, `changes` still holds what was not saved, in a form that
    /// fits the current index.
    fn save_from(&mut self, changes: &mut Vec<Change>) -> Result<()> {
        for attempt in 0..SAVE_TRIES {
            if changes.is_empty() {
                return Ok(());
            }
            self.check_repos(changes)?;
            let mut next = Index::clone(&self.index);
            for change in &*changes {
                next.apply(change)?;
            }
            let (new, head, replaces) = self.encode(&next, changes)?;
            let add: Vec<_> = new
                .iter()
                .map(|s| (segment_path(s.id), s.bytes.as_slice()))
                .collect();
            let delete: Vec<_> = replaces.iter().map(|id| segment_path(*id)).collect();
            match self
                .repo
                .commit(&self.commit, "Update vault", &add, &delete)
            {
                Ok(commit) => {
                    for id in &replaces {
                        self.segments.remove(id);
                        self.sizes.remove(id);
                    }
                    for segment in &new {
                        self.segments.insert(segment.id, None);
                        self.sizes.insert(segment.id, segment.bytes.len() as u64);
                    }
                    self.index = Arc::new(next);
                    self.head = Some(head);
                    self.commit = commit;
                    self.remote.sync(&self.index);
                    self.cache.add(&new, &replaces, head)?;
                    // The vault is saved. The spare copy is caught up by the
                    // next save if this fails.
                    let _ = self.copy_index();
                    return Ok(());
                }
                Err(e) if may_have_saved(&e) => {
                    if e != Error::Conflict || attempt > 0 {
                        self.repo.client.backoff(attempt)?;
                    }
                    let base = self.index.clone();
                    self.refresh()?;
                    if self.segments.contains_key(&head.id) {
                        return Ok(());
                    }
                    *changes = self.index.rebase(&base, changes)?;
                }
                Err(e) => return Err(e),
            }
        }
        Err(Error::Conflict)
    }

    /// Keeps the list of repositories true to where assets are, whatever other
    /// computers did in the meantime.
    fn check_repos(&self, changes: &mut Vec<Change>) -> Result<()> {
        let added = changes.iter().filter_map(|change| match change {
            Change::AddAsset { id, .. } => Some(*id),
            _ => None,
        });
        let added: Vec<ObjectId> = added.collect();
        // Another computer removed the repository that we were storing in.
        for repo in self.remote.unlisted(&self.index, &added) {
            if !changes.contains(&Change::SetRepo(repo.clone())) {
                changes.insert(0, Change::SetRepo(repo));
            }
        }
        for change in &*changes {
            // Or it stored something in the one that we are removing.
            if let Change::DropRepo { id } = change
                && *id != self.repo.id
                && self
                    .remote
                    .storage()
                    .repos
                    .iter()
                    .any(|r| r.id == *id && r.reachable)
            {
                self.remote.look_in(*id)?;
                let mut inside = self.remote.assets_in(*id).into_iter();
                if inside.any(|asset| self.index.asset(asset).is_some()) {
                    return Err(Error::Conflict);
                }
            }
        }
        Ok(())
    }

    /// Encodes a save as either a new segment or a snapshot. Also returns the
    /// segments that a snapshot makes redundant.
    fn encode(
        &self,
        next: &Index,
        changes: &[Change],
    ) -> Result<(Vec<Segment>, Head, Vec<ObjectId>)> {
        let total: u64 = self.sizes.values().sum();
        // The largest segment is taken to be the last snapshot.
        let snapshot = self.sizes.values().max().copied().unwrap_or(0);
        if segment::snapshot_is_due(snapshot, total - snapshot, self.sizes.len()) {
            let (new, head) = segment::snapshot(&self.master, self.head, next)?;
            return Ok((new, head, self.segments.keys().copied().collect()));
        }
        let (new, head) = segment::append(&self.master, self.head, changes)?;
        Ok((new, head, Vec::new()))
    }

    /// Makes the `index` release of every repository match what is in git.
    fn copy_index(&self) -> Result<()> {
        let segments = self.segments.keys().map(ObjectId::to_string);
        let wanted = segments.chain([HEADER.to_owned()]).collect();
        self.remote.copy_index(&wanted, &|name| match name {
            HEADER => Some(self.header.to_json().into_bytes()),
            // The cache holds every segment, unless its folder was cleared.
            _ => self.cache.read(ObjectId::parse(name)?),
        })
    }

    /// Uploads a batch, saving the index as it goes.
    ///
    /// Whatever was finished is kept even if this stops early.
    pub fn upload(
        &mut self,
        batch: &Batch,
        options: UploadOptions,
        progress: &Progress,
    ) -> TransferResult {
        let resumed = batch.resumed();
        let mut put = resumed.map(|(path, e)| (path.to_owned(), e)).collect();
        let result = self.send(batch, &options, progress, Room::Limited, &mut |vault, _| {
            vault.save_uploaded(batch.take_changes(options.now), &mut put)
        });
        if let Some(Error::Http { status: 404, .. }) = result.stopped {
            // Another computer may have removed the repository. Learn of it, so
            // that trying again works.
            let _ = self.refresh();
        }
        result
    }

    /// Uploads a batch, calling `save` now and then, and with `true` at the end.
    fn send(
        &mut self,
        batch: &Batch,
        options: &UploadOptions,
        progress: &Progress,
        room: Room,
        save: &mut dyn FnMut(&mut Self, bool) -> Result<()>,
    ) -> TransferResult {
        let next = AtomicU64::new(0);
        let stop = AtomicBool::new(false);
        let mut stopped = None;
        // Workers need the key and the releases while we change the index.
        let master = self.master.copy();
        let remote = self.remote.clone();

        std::thread::scope(|scope| {
            let (results, finished) = mpsc::channel();
            for _ in 0..options.at_once.clamp(1, 8) {
                let results = results.clone();
                let (next, stop, remote, master) = (&next, &stop, &*remote, &master);
                let cancel = &options.cancel;
                scope.spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let asset = next.fetch_add(1, Ordering::Relaxed) as usize;
                        if asset >= batch.asset_count() {
                            break;
                        }
                        if !batch.is_needed(asset) {
                            continue;
                        }
                        let sent = send_asset(remote, cancel, room, master, batch, asset, progress);
                        let failed = sent.is_err();
                        if results.send(sent).is_err() || failed {
                            stop.store(true, Ordering::Relaxed);
                        }
                    }
                });
            }
            drop(results);

            let (mut unsaved, mut unsaved_bytes) = (0, 0);
            for sent in finished {
                match sent {
                    Ok((id, claim, asset)) => {
                        unsaved += 1;
                        unsaved_bytes += asset.size;
                        self.remote.uploaded(id, &claim, &asset);
                        let now = self.repo.client.now();
                        self.unsaved_since.get_or_insert(now);
                    }
                    Err(e) => {
                        stopped.get_or_insert(e);
                    }
                }
                if unsaved == SAVE_EVERY || unsaved_bytes >= SAVE_EVERY_BYTES {
                    (unsaved, unsaved_bytes) = (0, 0);
                    if let Err(e) = save(self, false) {
                        stop.store(true, Ordering::Relaxed);
                        stopped = Some(e);
                        break;
                    }
                }
            }
        });
        if let Err(e) = save(self, true) {
            stopped.get_or_insert(e);
        }
        TransferResult {
            failures: batch.failures(),
            stopped,
        }
    }
}

/// Adds changes that drop those of `candidates` that nothing uses, and returns
/// them.
fn drop_dead(
    next: &Index,
    candidates: HashSet<ObjectId>,
    changes: &mut Vec<Change>,
) -> Vec<ObjectId> {
    let is_dead = |id: &ObjectId| next.asset(*id).is_some_and(|a| a.live == 0);
    let dead: Vec<ObjectId> = candidates.into_iter().filter(is_dead).collect();
    changes.extend(dead.iter().map(|id| Change::DropAsset { id: *id }));
    dead
}

/// Whether a failed save could have reached the repository, or could work if
/// tried again on the latest version.
fn may_have_saved(e: &Error) -> bool {
    matches!(
        e,
        Error::Conflict | Error::Offline(_) | Error::Http { status: 500.., .. }
    )
}

fn segment_path(id: ObjectId) -> String {
    format!("{INDEX_DIR}{id}")
}

pub struct UploadOptions {
    /// Assets to upload at the same time.
    pub at_once: usize,
    /// Recorded as when the files were added, in nanoseconds since 1970.
    pub now: i64,
    pub cancel: Cancel,
}

/// Bytes sent or received so far, for showing progress. Falls back when a try fails.
#[derive(Default)]
pub struct Progress(pub(crate) AtomicU64);

impl Progress {
    pub fn sent(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

pub struct TransferResult {
    /// Files that were skipped.
    pub failures: Vec<Failure>,
    /// Why it ended early, if it did.
    pub stopped: Option<Error>,
}

/// Feeds an asset to the HTTP client, hashing it on the way.
struct Body<'a> {
    reader: AssetReader<'a>,
    chunk: Vec<u8>,
    position: usize,
    hash: Sha256,
    sent: u64,
    progress: &'a Progress,
    cancel: &'a Cancel,
}

impl Read for Body<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.position == self.chunk.len() {
            self.cancel.check().map_err(io::Error::other)?;
            let more = self.reader.next_chunk(&mut self.chunk);
            if !more.map_err(io::Error::other)? {
                self.chunk.clear();
                self.position = 0;
                return Ok(0);
            }
            self.position = 0;
            self.hash.update(&self.chunk);
        }
        let len = out.len().min(self.chunk.len() - self.position);
        out[..len].copy_from_slice(&self.chunk[self.position..][..len]);
        self.position += len;
        self.sent += len as u64;
        self.progress.0.fetch_add(len as u64, Ordering::Relaxed);
        Ok(len)
    }
}

/// Uploads one asset, trying again under a new id if that fails.
fn send_asset(
    remote: &Remote,
    cancel: &Cancel,
    room: Room,
    master: &MasterKey,
    batch: &Batch,
    asset: usize,
    progress: &Progress,
) -> Result<(ObjectId, Claim, RemoteAsset)> {
    let mut attempt = 0;
    loop {
        let mut body = Body {
            reader: batch.asset(master, asset)?,
            chunk: Vec::new(),
            position: 0,
            hash: Sha256::new(),
            sent: 0,
            progress,
            cancel,
        };
        let id = body.reader.id();
        let len = body.reader.stored_len();
        let claim = remote.claim(cancel, len, room)?;
        let repo = &claim.repo;
        let result = repo
            .upload(claim.release, &id.to_string(), len, &mut body)
            .and_then(|stored| {
                let digest = format!("sha256:{}", hex::encode(&body.hash.finalize_reset()));
                let intact = stored.size == len
                    && stored.state == "uploaded"
                    && stored.digest.as_ref().is_none_or(|d| *d == digest);
                if intact {
                    return Ok(stored);
                }
                repo.delete_asset(stored.id)?;
                Err(Error::Offline("the upload was damaged on the way".into()))
            });
        let error = match result {
            Ok(stored) => {
                batch.complete(body.reader.finish()?);
                return Ok((id, claim, stored));
            }
            Err(e) => e,
        };
        progress.0.fetch_sub(body.sent, Ordering::Relaxed);
        // Another computer may have filled the release.
        let release_is_full = matches!(error, Error::Http { status: 422, .. });
        remote.give_back(&claim, release_is_full);
        match error {
            Error::Offline(_) => {}
            Error::Http {
                status: 401 | 403 | 422 | 429 | 500..,
                ..
            } => {}
            other => return Err(other),
        }
        attempt += 1;
        if attempt == UPLOAD_TRIES {
            return Err(error);
        }
        repo.client.backoff(attempt)?;
    }
}

/// Encrypted index segments kept on this computer.
struct Cache(PathBuf);

impl Cache {
    fn new(dir: &Path, repo: &str) -> Self {
        Self(dir.join(repo.replace('/', "~")))
    }

    fn head(&self) -> Option<Head> {
        serde_json::from_slice(&fs::read(self.0.join("head.json")).ok()?).ok()
    }

    fn header(&self) -> Option<VaultHeader> {
        VaultHeader::from_json(&fs::read(self.0.join(HEADER)).ok()?).ok()
    }

    fn write_header(&self, header: &VaultHeader) -> Result<()> {
        self.write(HEADER, header.to_json().as_bytes())
    }

    fn read(&self, id: ObjectId) -> Option<Vec<u8>> {
        fs::read(self.0.join(id.to_string())).ok()
    }

    /// Writes a file so that a crash leaves either the old or the new version.
    fn write(&self, name: &str, bytes: &[u8]) -> Result<()> {
        fs::create_dir_all(&self.0)?;
        let temporary = self.0.join(format!("{name}.tmp"));
        fs::write(&temporary, bytes)?;
        fs::rename(temporary, self.0.join(name))?;
        Ok(())
    }

    fn write_head(&self, head: Head) -> Result<()> {
        let json = serde_json::to_vec(&head).map_err(|e| Error::Io(e.to_string()))?;
        self.write("head.json", &json)
    }

    /// Makes the cache hold exactly these segments.
    fn store(&self, segments: &BTreeMap<ObjectId, Vec<u8>>, head: Option<Head>) -> Result<()> {
        for (id, bytes) in segments {
            if self.read(*id).as_ref() != Some(bytes) {
                self.write(&id.to_string(), bytes)?;
            }
        }
        if let Some(head) = head {
            self.write_head(head)?;
        }
        self.remove_segments(|id| !segments.contains_key(&id))
    }

    fn add(&self, new: &[Segment], replaced: &[ObjectId], head: Head) -> Result<()> {
        for segment in new {
            self.write(&segment.id.to_string(), &segment.bytes)?;
        }
        self.write_head(head)?;
        self.remove_segments(|id| replaced.contains(&id))
    }

    /// Forgets an earlier vault that was in the same repository.
    fn clear(&self) -> Result<()> {
        match fs::remove_file(self.0.join("head.json")) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        self.remove_segments(|_| true)
    }

    fn remove_segments(&self, unwanted: impl Fn(ObjectId) -> bool) -> Result<()> {
        let Ok(files) = fs::read_dir(&self.0) else {
            return Ok(());
        };
        for file in files {
            let file = file?;
            let id = file.file_name().to_str().and_then(ObjectId::parse);
            if id.is_some_and(&unwanted) {
                fs::remove_file(file.path())?;
            }
        }
        Ok(())
    }
}
