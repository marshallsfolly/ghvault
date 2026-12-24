//! A vault in a GitHub repository: opening it, adding files, reading them back.

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::{self, Read},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
};

use sha2::{Digest, Sha256};

use crate::{
    Error, Result,
    batch::{AssetReader, Batch, Failure},
    github::{
        pace::Cancel,
        repo::{Link, RemoteAsset, Repo},
    },
    header::VaultHeader,
    hex,
    index::{Change, Index},
    keys::{MasterKey, RecoveryKey},
    object::ObjectId,
    read::Store,
    segment::{self, Head, Segment},
};

const HEADER: &str = "vault.json";
const INDEX_DIR: &str = "index/";
const INDEX_RELEASE: &str = "index";
const DATA_RELEASE: &str = "vault-";
/// GitHub's limit on assets in one release.
const RELEASE_CAPACITY: usize = 1000;
/// Save the index after this many assets, so a crash loses little progress.
const SAVE_EVERY: usize = 16;
const UPLOAD_TRIES: u32 = 5;
const SAVE_TRIES: u32 = 10;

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

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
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
    remote: Remote,
    /// Uploaded files that could not be added to the index yet.
    unsaved: Vec<Change>,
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
        let mut vault = Self {
            cache: Cache::new(cache_dir, repo.name()),
            remote: Remote::load(&repo)?,
            repo,
            master,
            header,
            index: Arc::default(),
            head: None,
            commit,
            segments: BTreeMap::new(),
            sizes: BTreeMap::new(),
            unsaved: Vec::new(),
        };
        vault.cache.clear()?;
        vault.cache.write_header(&vault.header)?;
        // Copies left by an earlier vault, if any, are of no use to this one.
        for (_, asset) in std::mem::take(&mut vault.remote.index_copies) {
            vault.repo.delete_asset(asset.id)?;
        }
        vault.copy_index()?;
        Ok((vault, recovery))
    }

    /// Whether a repository already has a vault in it.
    pub fn exists(repo: &Repo) -> Result<bool> {
        match repo.head()? {
            Some(commit) => Ok(repo.files(&commit)?.contains_key(HEADER)),
            None => Ok(false),
        }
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
        let mut vault = Self {
            head: cache.head(),
            remote: Remote::load(&repo)?,
            cache,
            repo,
            master,
            header,
            index: Arc::default(),
            commit: String::new(),
            segments: BTreeMap::new(),
            sizes: BTreeMap::new(),
            unsaved: Vec::new(),
        };
        vault.load(commit, &files)?;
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
        &self.remote
    }

    /// Picks up changes saved by other computers.
    pub fn refresh(&mut self) -> Result<()> {
        for attempt in 0.. {
            let commit = self.repo.head()?.ok_or(Error::NoVault)?;
            if commit == self.commit {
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
        Ok(())
    }

    /// Saves changes, merging them if another computer saved first.
    pub fn save(&mut self, mut changes: Vec<Change>) -> Result<()> {
        self.save_from(&mut changes)
    }

    /// Adds uploaded files to the index. If that fails, they are kept and
    /// included in the next attempt, so nothing has to be uploaded again.
    fn save_uploaded(&mut self, changes: Vec<Change>) -> Result<()> {
        let mut pending = std::mem::take(&mut self.unsaved);
        pending.extend(changes);
        let result = self.save_from(&mut pending);
        if result.is_err() {
            self.unsaved = pending;
        }
        result
    }

    /// Tries again to add files that were uploaded but not saved.
    pub fn save_unsaved(&mut self) -> Result<()> {
        self.save_uploaded(Vec::new())
    }

    /// On failure, `changes` still holds what was not saved, in a form that
    /// fits the current index.
    fn save_from(&mut self, changes: &mut Vec<Change>) -> Result<()> {
        for attempt in 0..SAVE_TRIES {
            if changes.is_empty() {
                return Ok(());
            }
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

    /// Makes the `index` release match what is in git.
    fn copy_index(&mut self) -> Result<()> {
        let mut copies = std::mem::take(&mut self.remote.index_copies);
        let result = self.copy_index_into(&mut copies);
        self.remote.index_copies = copies;
        result
    }

    fn copy_index_into(&self, copies: &mut BTreeMap<String, RemoteAsset>) -> Result<()> {
        let release = self.remote.index_release()?;
        let mut wanted = BTreeMap::from([(HEADER.to_owned(), None)]);
        wanted.extend(self.segments.keys().map(|id| (id.to_string(), Some(*id))));
        for (name, segment) in &wanted {
            if copies.contains_key(name) {
                continue;
            }
            let bytes = match segment {
                None => self.header.to_json().into_bytes(),
                // The cache holds every segment, unless its folder was cleared.
                Some(id) => match self.cache.read(*id) {
                    Some(bytes) => bytes,
                    None => continue,
                },
            };
            let len = bytes.len() as u64;
            let asset = self
                .repo
                .upload(release, name, len, &mut bytes.as_slice())?;
            copies.insert(name.clone(), asset);
        }
        // Only now, so that there is always one complete copy.
        while let Some(name) = copies.keys().find(|n| !wanted.contains_key(*n)).cloned() {
            if let Some(asset) = copies.get(&name) {
                self.repo.delete_asset(asset.id)?;
            }
            copies.remove(&name);
        }
        Ok(())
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
        let next = AtomicU64::new(0);
        let stop = AtomicBool::new(false);
        let repo = self.repo.cancelled_by(options.cancel.clone());
        let mut stopped = None;
        // Workers need the key and the asset list while we change the index.
        let master = MasterKey(self.master.0.clone());
        let releases = self.remote.take_releases();

        std::thread::scope(|scope| {
            let (results, finished) = mpsc::channel();
            for _ in 0..options.at_once.clamp(1, 8) {
                let results = results.clone();
                let (next, stop, repo, master, releases) =
                    (&next, &stop, &repo, &master, &releases);
                scope.spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let asset = next.fetch_add(1, Ordering::Relaxed) as usize;
                        if asset >= batch.asset_count() {
                            break;
                        }
                        if !batch.is_needed(asset) {
                            continue;
                        }
                        let sent = send_asset(repo, master, releases, batch, asset, progress);
                        let failed = sent.is_err();
                        if results.send(sent).is_err() || failed {
                            stop.store(true, Ordering::Relaxed);
                        }
                    }
                });
            }
            drop(results);

            let mut unsaved = 0;
            for sent in finished {
                match sent {
                    Ok((id, asset)) => {
                        lock(&self.remote.assets).insert(id, asset.id);
                        unsaved += 1;
                    }
                    Err(e) => {
                        stopped.get_or_insert(e);
                    }
                }
                if unsaved == SAVE_EVERY {
                    unsaved = 0;
                    if let Err(e) = self.save_uploaded(batch.take_changes(options.now)) {
                        stop.store(true, Ordering::Relaxed);
                        stopped = Some(e);
                        break;
                    }
                }
            }
        });
        self.remote.releases = releases;
        if let Err(e) = self.save_uploaded(batch.take_changes(options.now)) {
            stopped.get_or_insert(e);
        }
        TransferResult {
            failures: batch.failures(),
            stopped,
        }
    }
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
    repo: &Repo,
    master: &MasterKey,
    releases: &Releases,
    batch: &Batch,
    asset: usize,
    progress: &Progress,
) -> Result<(ObjectId, RemoteAsset)> {
    let mut attempt = 0;
    loop {
        let release = releases.claim(repo)?;
        let mut body = Body {
            reader: batch.asset(master, asset)?,
            chunk: Vec::new(),
            position: 0,
            hash: Sha256::new(),
            sent: 0,
            progress,
            cancel: &repo.client.cancel,
        };
        let id = body.reader.id();
        let len = body.reader.stored_len();
        let result = repo
            .upload(release, &id.to_string(), len, &mut body)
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
                return Ok((id, stored));
            }
            Err(e) => e,
        };
        progress.0.fetch_sub(body.sent, Ordering::Relaxed);
        match error {
            Error::Offline(_) => {}
            // Another computer may have filled the release.
            Error::Http { status: 422, .. } => releases.mark_full(release),
            Error::Http {
                status: 401 | 403 | 429 | 500..,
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

/// The releases that hold assets, and how full each one is.
#[derive(Default)]
struct Releases(Mutex<Vec<Space>>);

struct Space {
    release: u64,
    number: u32,
    used: usize,
}

impl Releases {
    /// Picks a release with room and takes a place in it.
    fn claim(&self, repo: &Repo) -> Result<u64> {
        // Held while creating one, so that threads do not each create one.
        let mut spaces = lock(&self.0);
        if let Some(space) = spaces.iter_mut().find(|s| s.used < RELEASE_CAPACITY) {
            space.used += 1;
            return Ok(space.release);
        }
        let number = spaces.iter().map(|s| s.number).max().unwrap_or(0) + 1;
        let release = repo.create_release(&format!("{DATA_RELEASE}{number:04}"))?;
        spaces.push(Space {
            release: release.id,
            number,
            used: 1,
        });
        Ok(release.id)
    }

    fn mark_full(&self, release: u64) {
        for space in lock(&self.0).iter_mut().filter(|s| s.release == release) {
            space.used = RELEASE_CAPACITY;
        }
    }
}

/// What is in the repository's releases, and links for downloading it.
struct Remote {
    repo: Repo,
    releases: Releases,
    assets: Mutex<HashMap<ObjectId, u64>>,
    links: Mutex<HashMap<ObjectId, Link>>,
    index_release: Mutex<Option<u64>>,
    index_copies: BTreeMap<String, RemoteAsset>,
}

impl Remote {
    fn load(repo: &Repo) -> Result<Self> {
        let mut remote = Self {
            repo: repo.clone(),
            releases: Releases::default(),
            assets: Mutex::default(),
            links: Mutex::default(),
            index_release: Mutex::default(),
            index_copies: BTreeMap::new(),
        };
        let mut spaces = Vec::new();
        for release in repo.releases()? {
            let number = release.tag_name.strip_prefix(DATA_RELEASE);
            if release.tag_name == INDEX_RELEASE {
                *lock(&remote.index_release) = Some(release.id);
                let copies = repo.assets(release.id)?.into_iter();
                remote.index_copies = copies.map(|a| (a.name.clone(), a)).collect();
            } else if let Some(number) = number.and_then(|n| n.parse().ok()) {
                let assets = repo.assets(release.id)?;
                spaces.push(Space {
                    release: release.id,
                    number,
                    used: assets.len(),
                });
                remote.note(&assets);
            }
        }
        remote.releases = Releases(Mutex::new(spaces));
        Ok(remote)
    }

    fn note(&self, assets: &[RemoteAsset]) {
        let done = assets.iter().filter(|a| a.state == "uploaded");
        let ids = done.filter_map(|a| Some((ObjectId::parse(&a.name)?, a.id)));
        lock(&self.assets).extend(ids);
    }

    fn take_releases(&mut self) -> Releases {
        std::mem::take(&mut self.releases)
    }

    fn index_release(&self) -> Result<u64> {
        let mut release = lock(&self.index_release);
        if let Some(id) = *release {
            return Ok(id);
        }
        let id = self.repo.create_release(INDEX_RELEASE)?.id;
        *release = Some(id);
        Ok(id)
    }

    /// Finds an asset, looking again in case another computer added it.
    fn find(&self, id: ObjectId) -> Result<u64> {
        if let Some(found) = lock(&self.assets).get(&id) {
            return Ok(*found);
        }
        for release in self.repo.releases()? {
            if release.tag_name.starts_with(DATA_RELEASE) {
                self.note(&self.repo.assets(release.id)?);
            }
        }
        lock(&self.assets).get(&id).copied().ok_or(Error::Http {
            status: 404,
            message: format!("asset {id} is missing"),
        })
    }
}

impl Store for Remote {
    fn open(&self, asset: ObjectId, range: Range<u64>) -> Result<Box<dyn Read + '_>> {
        let known = lock(&self.links).get(&asset).cloned();
        if let Some(link) = known
            && let Some(body) = self.repo.open_link(&link, range.start, range.end)?
        {
            return Ok(Box::new(body));
        }
        let link = self.repo.link(self.find(asset)?)?;
        let body = self.repo.open_link(&link, range.start, range.end)?;
        lock(&self.links).insert(asset, link);
        match body {
            Some(body) => Ok(Box::new(body)),
            None => Err(Error::Offline("the download link did not work".into())),
        }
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
