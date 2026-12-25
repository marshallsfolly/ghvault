//! What is in the releases of a vault's repositories.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io::Read,
    ops::Range,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use crate::{
    Error, Result,
    github::{
        pace::Cancel,
        repo::{Link, RemoteAsset, Repo},
    },
    index::Index,
    object::ObjectId,
    read::Store,
    storage::{DEFAULT_LIMIT, HOME, MAX_PER_RELEASE, RepoSpace, Split, Storage, StoreRepo, pick},
};

const INDEX_RELEASE: &str = "index";
pub(crate) const DATA_RELEASE: &str = "vault-";
/// Looking for a missing asset lists everything, so do it only this often.
const LOOK_EVERY: u64 = 60 * 1000;

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An asset as GitHub has it.
pub(crate) struct Held {
    id: u64,
    /// The repository and release it is in.
    store: u64,
    release: u64,
    pub size: u64,
    pub created: Option<i64>,
}

struct Release {
    id: u64,
    number: u32,
    used: usize,
}

struct Shelf {
    space: RepoSpace,
    /// Whether the index still lists it.
    listed: bool,
    /// `None` while it cannot be reached.
    repo: Option<Repo>,
    releases: Vec<Release>,
    copies: Copies,
}

/// Spare copies of the index and the header, in a release of their own.
#[derive(Clone, Default)]
struct Copies {
    release: Option<u64>,
    /// By name.
    assets: BTreeMap<String, RemoteAsset>,
}

/// Which repositories an upload may use.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Room {
    /// Those below their limits.
    Limited,
    /// Any, if there is no room otherwise. Compacting needs some for a moment
    /// before it frees more.
    Any,
    /// Those below their limits, apart from one that is being emptied.
    Without(u64),
}

/// A place in a release for one asset.
pub(crate) struct Claim {
    pub repo: Repo,
    pub release: u64,
    store: u64,
    size: u64,
}

/// What is in the repositories' releases, and links for downloading it.
pub(crate) struct Remote {
    home: Repo,
    /// The vault's own repository first, then in the order they were added.
    shelves: Mutex<Vec<Shelf>>,
    split: Mutex<Split>,
    pub assets: Mutex<HashMap<ObjectId, Held>>,
    links: Mutex<HashMap<ObjectId, Link>>,
    /// When we last listed everything to find a missing asset.
    looked: Mutex<Option<u64>>,
}

struct Listing {
    copies: Copies,
    releases: Vec<Release>,
    assets: HashMap<ObjectId, Held>,
    used: u64,
}

fn list(store: u64, repo: &Repo) -> Result<Listing> {
    let mut listing = Listing {
        copies: Copies::default(),
        releases: Vec::new(),
        assets: HashMap::new(),
        used: 0,
    };
    for release in repo.releases()? {
        if release.tag_name == INDEX_RELEASE {
            let assets = repo.assets(release.id)?.into_iter();
            listing.copies = Copies {
                release: Some(release.id),
                assets: assets.map(|a| (a.name.clone(), a)).collect(),
            };
        }
        let number = release.tag_name.strip_prefix(DATA_RELEASE);
        let Some(number) = number.and_then(|n| n.parse().ok()) else {
            continue;
        };
        let assets = repo.assets(release.id)?;
        listing.releases.push(Release {
            id: release.id,
            number,
            used: assets.len(),
        });
        for asset in assets.iter().filter(|a| a.state == "uploaded") {
            listing.used += asset.size;
            if let Some(id) = ObjectId::parse(&asset.name) {
                let held = Held::new(asset, store, release.id);
                listing.assets.insert(id, held);
            }
        }
    }
    Ok(listing)
}

impl Copies {
    fn update(
        &mut self,
        repo: &Repo,
        wanted: &BTreeSet<String>,
        contents: &dyn Fn(&str) -> Option<Vec<u8>>,
    ) -> Result<()> {
        let release = match self.release {
            Some(id) => id,
            None => repo.create_release(INDEX_RELEASE)?.id,
        };
        self.release = Some(release);
        for name in wanted {
            if self.assets.contains_key(name) {
                continue;
            }
            let Some(bytes) = contents(name) else {
                continue;
            };
            let len = bytes.len() as u64;
            match repo.upload(release, name, len, &mut bytes.as_slice()) {
                Ok(asset) => {
                    self.assets.insert(name.clone(), asset);
                }
                // Another computer has copied it already. Anything else it has
                // copied may be newer than what we know, so leave that alone.
                Err(Error::Http { status: 422, .. }) => {
                    let there = repo.assets(release)?.into_iter();
                    let there = there.filter(|a| wanted.contains(&a.name));
                    self.assets.extend(there.map(|a| (a.name.clone(), a)));
                }
                Err(e) => return Err(e),
            }
        }
        // Only now, so that there is always one complete copy.
        while let Some(name) = self.assets.keys().find(|n| !wanted.contains(*n)).cloned() {
            if let Some(asset) = self.assets.get(&name) {
                repo.delete_asset(asset.id)?;
            }
            self.assets.remove(&name);
        }
        Ok(())
    }
}

impl Held {
    fn new(asset: &RemoteAsset, store: u64, release: u64) -> Self {
        Self {
            id: asset.id,
            store,
            release,
            size: asset.size,
            created: asset.created(),
        }
    }
}

impl Remote {
    /// Lists the vault's own repository. [`Remote::sync`] adds the others.
    pub fn load(home: &Repo) -> Result<Arc<Self>> {
        let listing = list(HOME, home)?;
        Ok(Arc::new(Self {
            home: home.clone(),
            shelves: Mutex::new(vec![Shelf {
                space: RepoSpace {
                    id: HOME,
                    name: home.name().to_owned(),
                    limit: DEFAULT_LIMIT,
                    used: listing.used,
                    releases: 0,
                    reachable: true,
                },
                listed: true,
                repo: Some(home.clone()),
                releases: listing.releases,
                copies: listing.copies,
            }]),
            split: Mutex::default(),
            assets: Mutex::new(listing.assets),
            links: Mutex::default(),
            looked: Mutex::default(),
        }))
    }

    /// Follows the index's choice of repositories. One that cannot be reached
    /// is tried again next time, and the rest works without it.
    pub fn sync(&self, index: &Index) {
        *lock(&self.split) = index.split();
        *lock(&self.looked) = None;
        let mut shelves = lock(&self.shelves);
        let repos = index.repos();
        for shelf in shelves.iter_mut() {
            let listed = repos.iter().any(|r| r.id == shelf.space.id);
            if listed && !shelf.listed {
                // It was gone for a while, so what we knew may be wrong.
                shelf.repo = None;
                shelf.space.reachable = false;
            }
            // Uploads to it may still be under way, so it is not forgotten.
            shelf.listed = listed;
        }
        for wanted in repos {
            match shelves.iter_mut().find(|s| s.space.id == wanted.id) {
                Some(shelf) => shelf.space.limit = wanted.limit,
                None => shelves.push(Shelf {
                    space: RepoSpace {
                        id: wanted.id,
                        name: wanted.name,
                        limit: wanted.limit,
                        used: 0,
                        releases: 0,
                        reachable: false,
                    },
                    listed: true,
                    repo: None,
                    releases: Vec::new(),
                    copies: Copies::default(),
                }),
            }
        }
        drop(shelves);
        self.reach();
    }

    /// Tries to reach the repositories that could not be reached so far.
    fn reach(&self) {
        let shelves = lock(&self.shelves);
        let away = shelves.iter().filter(|s| s.listed && s.repo.is_none());
        let away: Vec<u64> = away.map(|s| s.space.id).collect();
        drop(shelves);
        if away.is_empty() {
            return;
        }
        let Ok(found) = self.home.client.repositories() else {
            return;
        };
        for info in found.iter().filter(|r| away.contains(&r.id)) {
            let repo = Repo::new(self.home.client.clone(), info);
            let Ok(listing) = list(info.id, &repo) else {
                continue;
            };
            let mut shelves = lock(&self.shelves);
            let shelf = shelves.iter_mut().find(|s| s.space.id == info.id);
            if let Some(shelf) = shelf.filter(|s| s.repo.is_none()) {
                shelf.space.name = info.full_name.clone();
                shelf.space.used = listing.used;
                shelf.space.reachable = true;
                shelf.releases = listing.releases;
                shelf.copies = listing.copies;
                shelf.repo = Some(repo);
                lock(&self.assets).extend(listing.assets);
            }
        }
    }

    /// Whether every repository could be listed.
    pub fn is_complete(&self) -> bool {
        let shelves = lock(&self.shelves);
        shelves.iter().all(|s| !s.listed || s.repo.is_some())
    }

    pub fn storage(&self) -> Storage {
        let split = *lock(&self.split);
        let shelves = lock(&self.shelves);
        let shelves = shelves.iter().filter(|s| s.listed);
        let spaces = shelves.map(|shelf| RepoSpace {
            releases: shelf.releases.len(),
            ..shelf.space.clone()
        });
        Storage {
            repos: spaces.collect(),
            split,
        }
    }

    /// Takes a place for an asset.
    pub fn claim(&self, cancel: &Cancel, size: u64, room: Room) -> Result<Claim> {
        let split = *lock(&self.split);
        // Held while creating a release, so that threads do not each create one.
        let mut shelves = lock(&self.shelves);
        let spaces = shelves.iter().map(|shelf| {
            let avoid = matches!(room, Room::Without(id) if id == shelf.space.id);
            RepoSpace {
                reachable: shelf.repo.is_some() && shelf.listed && !avoid,
                ..shelf.space.clone()
            }
        });
        let spaces: Vec<RepoSpace> = spaces.collect();
        let any = || match room {
            Room::Any => spaces.iter().position(|s| s.reachable),
            _ => None,
        };
        let chosen = pick(&spaces, split.fill, size).or_else(any);
        let shelf = &mut shelves[chosen.ok_or(Error::Full)?];
        let repo = shelf.repo.as_ref().ok_or(Error::Full)?;
        let repo = repo.cancelled_by(cancel.clone());
        let has_room = |r: &&mut Release| r.used < split.per_release as usize;
        let release = match shelf.releases.iter_mut().find(has_room) {
            Some(release) => {
                release.used += 1;
                release.id
            }
            None => {
                let number = shelf.releases.iter().map(|r| r.number).max().unwrap_or(0) + 1;
                let made = repo.create_release(&format!("{DATA_RELEASE}{number:04}"))?;
                shelf.releases.push(Release {
                    id: made.id,
                    number,
                    used: 1,
                });
                made.id
            }
        };
        shelf.space.used += size;
        Ok(Claim {
            repo,
            release,
            store: shelf.space.id,
            size,
        })
    }

    /// Gives back the room of an upload that failed. GitHub may still count it
    /// towards the release.
    pub fn give_back(&self, claim: &Claim, release_is_full: bool) {
        let mut shelves = lock(&self.shelves);
        let shelf = shelves.iter_mut().find(|s| s.space.id == claim.store);
        let Some(shelf) = shelf else { return };
        shelf.space.used = shelf.space.used.saturating_sub(claim.size);
        let mut releases = shelf.releases.iter_mut();
        if let Some(release) = releases.find(|r| release_is_full && r.id == claim.release) {
            release.used = MAX_PER_RELEASE as usize;
        }
    }

    /// Remembers an asset that was uploaded to a claimed place.
    pub fn uploaded(&self, id: ObjectId, claim: &Claim, asset: &RemoteAsset) {
        let held = Held::new(asset, claim.store, claim.release);
        lock(&self.assets).insert(id, held);
    }

    /// Deletes an asset from GitHub, if it is there.
    pub fn delete(&self, id: ObjectId) -> Result<()> {
        let found = lock(&self.assets)
            .get(&id)
            .map(|h| (h.id, h.store, h.release, h.size));
        let Some((asset, store, release, size)) = found else {
            return Ok(());
        };
        let Some(repo) = self.repo(store) else {
            return Ok(());
        };
        repo.delete_asset(asset)?;
        lock(&self.assets).remove(&id);
        lock(&self.links).remove(&id);
        let mut shelves = lock(&self.shelves);
        if let Some(shelf) = shelves.iter_mut().find(|s| s.space.id == store) {
            shelf.space.used = shelf.space.used.saturating_sub(size);
            if let Some(release) = shelf.releases.iter_mut().find(|r| r.id == release) {
                release.used = release.used.saturating_sub(1);
            }
        }
        Ok(())
    }

    /// Assets that are in one repository.
    pub fn assets_in(&self, store: u64) -> HashSet<ObjectId> {
        let assets = lock(&self.assets);
        let inside = assets.iter().filter(|(_, held)| held.store == store);
        inside.map(|(id, _)| *id).collect()
    }

    /// Lists a repository again, to see what other computers added.
    pub fn look_in(&self, store: u64) -> Result<()> {
        match self.repo(store) {
            Some(repo) => {
                self.note(store, list(store, &repo)?);
                Ok(())
            }
            None => Err(Error::Offline("a repository cannot be reached".into())),
        }
    }

    /// Repositories that these assets are in and that the index does not list.
    pub fn unlisted(&self, index: &Index, assets: &[ObjectId]) -> Vec<StoreRepo> {
        let listed = index.repos();
        let held = lock(&self.assets);
        let stores = assets.iter().filter_map(|id| Some(held.get(id)?.store));
        let stores: HashSet<u64> = stores.collect();
        drop(held);
        let shelves = lock(&self.shelves);
        let missing = shelves.iter().map(|s| &s.space);
        let missing =
            missing.filter(|s| stores.contains(&s.id) && !listed.iter().any(|r| r.id == s.id));
        missing
            .map(|s| StoreRepo {
                id: s.id,
                name: s.name.clone(),
                limit: s.limit,
            })
            .collect()
    }

    /// Assets on GitHub that no index mentions, and that are older by GitHub's
    /// clock than `age` seconds. This computer's clock may be wrong.
    pub fn leftovers(&self, index: &Index, age: i64) -> Vec<(ObjectId, u64)> {
        let shelves = lock(&self.shelves);
        let listed = shelves.iter().filter(|s| s.listed).map(|s| s.space.id);
        let listed: HashSet<u64> = listed.collect();
        drop(shelves);
        self.unused(index, age, |store| listed.contains(&store))
    }

    /// The same, for one repository, whether the index lists it or not.
    pub fn leftovers_in(&self, store: u64, index: &Index, age: i64) -> Vec<ObjectId> {
        let unused = self.unused(index, age, |s| s == store).into_iter();
        unused.map(|(id, _)| id).collect()
    }

    fn unused(
        &self,
        index: &Index,
        age: i64,
        wanted: impl Fn(u64) -> bool,
    ) -> Vec<(ObjectId, u64)> {
        let shelves = lock(&self.shelves);
        let copies = shelves.iter().flat_map(|s| s.copies.assets.values());
        let newest_copy = copies.filter_map(RemoteAsset::created).max();
        drop(shelves);
        let assets = lock(&self.assets);
        let newest = assets.values().filter_map(|a| a.created).max();
        let now = newest.max(newest_copy);
        let old = |created: Option<i64>| match (created, now) {
            (Some(created), Some(now)) => now - created > age,
            _ => false,
        };
        assets
            .iter()
            .filter(|(id, held)| {
                wanted(held.store) && old(held.created) && index.asset(**id).is_none()
            })
            .map(|(id, held)| (*id, held.size))
            .collect()
    }

    /// Makes the spare copies in every repository match `wanted`, which gives a
    /// name and, unless it is not to hand, the contents. If one repository
    /// fails, the others are still done.
    pub fn copy_index(
        &self,
        wanted: &BTreeSet<String>,
        contents: &dyn Fn(&str) -> Option<Vec<u8>>,
    ) -> Result<()> {
        let shelves = lock(&self.shelves);
        let there = shelves.iter().filter(|s| s.listed);
        let there = there.filter_map(|s| Some((s.space.id, s.repo.clone()?, s.copies.clone())));
        let there: Vec<_> = there.collect();
        drop(shelves);
        let mut result = Ok(());
        for (store, repo, mut copies) in there {
            let done = copies.update(&repo, wanted, contents);
            let mut shelves = lock(&self.shelves);
            if let Some(shelf) = shelves.iter_mut().find(|s| s.space.id == store) {
                shelf.copies = copies;
            }
            result = result.and(done);
        }
        result
    }

    /// Deletes the spare copies that an earlier vault left in this repository.
    pub fn clear_copies(&self) -> Result<()> {
        let mut shelves = lock(&self.shelves);
        for (_, asset) in std::mem::take(&mut shelves[0].copies.assets) {
            self.home.delete_asset(asset.id)?;
        }
        Ok(())
    }

    /// Reads the spare copies in the vault's own repository.
    pub fn read_copies(&self) -> Result<BTreeMap<String, Vec<u8>>> {
        let assets = lock(&self.shelves)[0].copies.assets.clone();
        let mut found = BTreeMap::new();
        for (name, asset) in assets.into_iter().filter(|(_, a)| a.state == "uploaded") {
            let mut bytes = Vec::new();
            if asset.size > 0 {
                let link = self.home.link(asset.id)?;
                let body = self.home.open_link(&link, 0, asset.size)?;
                let mut body =
                    body.ok_or_else(|| Error::Offline("the download link did not work".into()))?;
                body.read_to_end(&mut bytes)
                    .map_err(|e| Error::Offline(e.to_string()))?;
            }
            found.insert(name, bytes);
        }
        Ok(found)
    }

    /// Repositories other than the vault's own that can be reached.
    pub fn others(&self) -> Vec<Repo> {
        let shelves = lock(&self.shelves);
        let others = shelves.iter().filter(|s| s.listed && s.space.id != HOME);
        others.filter_map(|s| s.repo.clone()).collect()
    }

    /// Takes our releases out of a repository that the vault no longer uses, and
    /// returns it if nothing is left. An asset that another computer is storing
    /// there right now stays.
    pub fn vacate(&self, store: u64) -> Result<Option<Repo>> {
        let Some(repo) = self.repo(store) else {
            return Ok(None);
        };
        let releases = repo.releases()?;
        let is_ours = |tag: &str| tag == INDEX_RELEASE || tag.starts_with(DATA_RELEASE);
        for release in releases.iter().filter(|r| is_ours(&r.tag_name)) {
            if release.tag_name != INDEX_RELEASE && !repo.assets(release.id)?.is_empty() {
                return Ok(None);
            }
        }
        for release in releases.iter().filter(|r| is_ours(&r.tag_name)) {
            repo.delete_release(release.id)?;
        }
        lock(&self.shelves).retain(|s| s.space.id != store);
        Ok(Some(repo))
    }

    fn repo(&self, store: u64) -> Option<Repo> {
        let shelves = lock(&self.shelves);
        let shelf = shelves.iter().find(|s| s.space.id == store)?;
        shelf.repo.clone()
    }

    fn known(&self, id: ObjectId) -> Option<(Repo, u64)> {
        let (store, asset) = lock(&self.assets).get(&id).map(|h| (h.store, h.id))?;
        Some((self.repo(store)?, asset))
    }

    /// Finds an asset, looking again in case another computer added it.
    fn find(&self, id: ObjectId) -> Result<(Repo, u64)> {
        if let Some(found) = self.known(id) {
            return Ok(found);
        }
        // Held while looking, so that others wait for the result.
        let mut looked = lock(&self.looked);
        let now = self.home.client.now();
        if looked.is_none_or(|then| now.saturating_sub(then) >= LOOK_EVERY) {
            self.reach();
            let shelves = lock(&self.shelves);
            let repos = shelves.iter().map(|s| (s.space.id, s.repo.clone()));
            let repos: Vec<_> = repos.collect();
            drop(shelves);
            for (store, repo) in repos {
                if let Some(repo) = repo {
                    self.note(store, list(store, &repo)?);
                }
            }
            *looked = Some(now);
        }
        if let Some(found) = self.known(id) {
            return Ok(found);
        }
        let shelves = lock(&self.shelves);
        let away = shelves.iter().filter(|s| s.listed && s.repo.is_none());
        let away: Vec<&str> = away.map(|s| s.space.name.as_str()).collect();
        Err(Error::Http {
            status: 404,
            message: match away[..] {
                [] => format!("asset {id} is missing"),
                _ => format!("no access to {}", away.join(", ")),
            },
        })
    }

    /// Adds what another computer has uploaded. Our own uploads may be under
    /// way, so counts are added to and not replaced.
    fn note(&self, store: u64, listing: Listing) {
        let mut added = 0;
        let mut assets = lock(&self.assets);
        for (id, held) in listing.assets {
            assets.entry(id).or_insert_with(|| {
                added += held.size;
                held
            });
        }
        drop(assets);
        let mut shelves = lock(&self.shelves);
        if let Some(shelf) = shelves.iter_mut().find(|s| s.space.id == store) {
            shelf.space.used += added;
        }
    }

    /// Opens a byte range of an asset as stored.
    pub fn fetch(&self, asset: ObjectId, range: Range<u64>) -> Result<Box<dyn Read + Send>> {
        let known = lock(&self.links).get(&asset).cloned();
        if let Some(link) = known
            && let Some(body) = self.home.open_link(&link, range.start, range.end)?
        {
            return Ok(Box::new(body));
        }
        let (repo, id) = self.find(asset)?;
        let link = repo.link(id)?;
        let body = repo.open_link(&link, range.start, range.end)?;
        lock(&self.links).insert(asset, link);
        match body {
            Some(body) => Ok(Box::new(body)),
            None => Err(Error::Offline("the download link did not work".into())),
        }
    }
}

impl Store for Remote {
    fn open(&self, asset: ObjectId, range: Range<u64>) -> Result<Box<dyn Read + '_>> {
        Ok(self.fetch(asset, range)?)
    }
}
