//! What is in a vault: files, folders and the assets that hold their bytes.
//!
//! The index is changed only through [`Change`]s, which are also what gets
//! stored. Replaying them always gives the same index.

use std::{collections::BTreeMap, ops::Range};

use serde::{Deserialize, Serialize};

use crate::{
    Error, Result, layout,
    object::ObjectId,
    storage::{DEFAULT_LIMIT, HOME, MAX_LIMIT, Split, StoreRepo},
};

/// A run of plaintext bytes inside one asset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Extent {
    pub asset: ObjectId,
    pub offset: u64,
    pub len: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct File {
    pub size: u64,
    /// Nanoseconds since 1970, from the source file.
    pub modified: i64,
    /// Nanoseconds since 1970, when it was stored.
    pub added: i64,
    /// Where the bytes are, in file order.
    pub extents: Vec<Extent>,
}

/// Part of an unfinished file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Piece {
    /// Where in the file it belongs.
    pub start: u64,
    pub extent: Extent,
}

/// A file whose upload stopped part way. Adding the same file again carries on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Partial {
    /// Of the whole file.
    pub size: u64,
    pub modified: i64,
    pub added: i64,
    /// What is stored so far, in file order.
    pub pieces: Vec<Piece>,
}

impl Partial {
    /// Bytes stored so far.
    pub fn stored(&self) -> u64 {
        self.pieces.iter().map(|p| p.extent.len).sum()
    }

    /// The parts of the file that are not stored yet.
    pub fn missing(&self) -> Vec<Range<u64>> {
        let mut missing = Vec::new();
        let mut position = 0;
        for piece in &self.pieces {
            missing.push(position..piece.start);
            position = piece.start + piece.extent.len;
        }
        missing.push(position..self.size);
        missing.retain(|range| !range.is_empty());
        missing
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Entry {
    /// Folders exist by having files in them. This keeps an empty one.
    Folder,
    File(File),
    Partial(Partial),
}

impl Entry {
    /// Where its bytes are, if it has any.
    pub fn extents(&self) -> impl Iterator<Item = &Extent> {
        let (whole, pieces): (&[Extent], &[Piece]) = match self {
            Self::Folder => (&[], &[]),
            Self::File(file) => (&file.extents, &[]),
            Self::Partial(partial) => (&[], &partial.pieces),
        };
        whole.iter().chain(pieces.iter().map(|p| &p.extent))
    }
}

/// Bytes that have been copied from one asset to another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Moved {
    pub from: Extent,
    pub asset: ObjectId,
    pub offset: u64,
}

/// Paths use `/` between parts and have no leading or trailing `/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Change {
    AddAsset {
        id: ObjectId,
        len: u64,
    },
    /// Forgets an asset that no file uses.
    DropAsset {
        id: ObjectId,
    },
    /// Adds an entry or replaces a file.
    Put {
        path: String,
        entry: Entry,
    },
    /// Removes one entry, not what is inside a folder.
    Remove {
        path: String,
    },
    /// Moves a file, or a folder with everything in it, to an unused path.
    Move {
        from: String,
        to: String,
    },
    /// Makes files use copies of their bytes in other assets. It names no
    /// files, so it still holds if another computer renames or removes some.
    Repoint {
        moves: Vec<Moved>,
    },
    /// Adds a repository to keep assets in, or changes the limit of one.
    SetRepo(StoreRepo),
    /// Changes how later assets are spread out.
    SetSplit(Split),
    /// Stops keeping assets in a repository, which has none by now.
    DropRepo {
        id: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asset {
    /// Plaintext bytes in the asset.
    pub len: u64,
    /// How many of them belong to files.
    pub live: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Index {
    entries: BTreeMap<String, Entry>,
    assets: BTreeMap<ObjectId, Asset>,
    /// In the order they were added. The vault's own is here only if its limit
    /// was changed.
    repos: Vec<StoreRepo>,
    split: Split,
}

/// Rejects paths that could escape the folder a vault is restored into.
pub fn check_path(path: &str) -> Result<()> {
    let bad = |part: &str| matches!(part, "" | "." | "..") || part.contains('\0');
    if path.split('/').any(bad) {
        return Err(Error::BadPath);
    }
    Ok(())
}

/// Every folder above `path`, outermost first.
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(i, _)| &path[..i])
}

/// `path` moved from `from` to `to`, if it is `from` or inside it.
fn rebased(path: &str, from: &str, to: &str) -> Option<String> {
    let rest = path.strip_prefix(from)?;
    (rest.is_empty() || rest.starts_with('/')).then(|| format!("{to}{rest}"))
}

/// `photo.jpg` becomes `photo (2).jpg`.
pub fn numbered(path: &str, n: u32) -> String {
    let name_start = path.rfind('/').map_or(0, |i| i + 1);
    let (stem, extension) = match path[name_start..].rfind('.') {
        Some(dot) if dot > 0 => path.split_at(name_start + dot),
        _ => (path, ""),
    };
    format!("{stem} ({n}){extension}")
}

/// Where all of an extent has gone, or `None` if some of it was not moved.
/// `moves` are for its asset, in order.
fn moved_extent(extent: &Extent, moves: &[&Moved]) -> Option<Vec<Extent>> {
    let mut found = Vec::new();
    let mut position = extent.offset;
    let end = extent.offset + extent.len;
    let first = moves.partition_point(|m| m.from.offset + m.from.len <= position);
    for moved in &moves[first..] {
        if position == end || moved.from.offset > position {
            break;
        }
        let len = (moved.from.offset + moved.from.len).min(end) - position;
        found.push(Extent {
            asset: moved.asset,
            offset: moved.offset + (position - moved.from.offset),
            len,
        });
        position += len;
    }
    (position == end).then_some(found)
}

impl Index {
    pub fn get(&self, path: &str) -> Option<&Entry> {
        self.entries.get(path)
    }

    /// All entries, in path order.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &Entry)> {
        self.entries.iter().map(|(p, e)| (p.as_str(), e))
    }

    pub fn asset(&self, id: ObjectId) -> Option<Asset> {
        self.assets.get(&id).copied()
    }

    pub fn assets(&self) -> impl Iterator<Item = (ObjectId, Asset)> {
        self.assets.iter().map(|(id, a)| (*id, *a))
    }

    /// Where assets may be, starting with the vault's own repository.
    pub fn repos(&self) -> Vec<StoreRepo> {
        let own = self.repos.iter().find(|r| r.id == HOME);
        let own = own.cloned().unwrap_or(StoreRepo {
            id: HOME,
            name: String::new(),
            limit: DEFAULT_LIMIT,
        });
        let others = self.repos.iter().filter(|r| r.id != HOME);
        std::iter::once(own).chain(others.cloned()).collect()
    }

    pub fn split(&self) -> Split {
        self.split
    }

    /// The changes that rebuild this index from nothing.
    pub fn snapshot(&self) -> impl Iterator<Item = Change> {
        // Left out while they are the default, which older versions can read.
        let split = (self.split != Split::default()).then_some(Change::SetSplit(self.split));
        let repos = self.repos.iter().cloned().map(Change::SetRepo);
        let assets = self
            .assets()
            .map(|(id, a)| Change::AddAsset { id, len: a.len });
        let entries = self.entries().map(|(path, entry)| Change::Put {
            path: path.to_owned(),
            entry: entry.clone(),
        });
        repos.chain(split).chain(assets).chain(entries)
    }

    fn is_file(&self, path: &str) -> bool {
        !matches!(self.get(path), None | Some(Entry::Folder))
    }

    /// Everything inside a folder, at any depth, in path order. An empty path
    /// means the whole vault.
    pub fn under(&self, folder: &str) -> impl Iterator<Item = (&str, &Entry)> {
        let prefix = match folder {
            "" => String::new(),
            _ => format!("{folder}/"),
        };
        self.entries
            .range(prefix.clone()..)
            .map(|(path, entry)| (path.as_str(), entry))
            .take_while(move |(path, _)| path.starts_with(&prefix))
    }

    /// Paths inside a folder, at any depth.
    fn inside(&self, folder: &str) -> impl Iterator<Item = &str> {
        self.under(folder).map(|(path, _)| path)
    }

    /// Whether there is a file or folder here.
    pub fn is_used(&self, path: &str) -> bool {
        self.get(path).is_some() || self.inside(path).next().is_some()
    }

    /// Whether `entry` could be put here without displacing something else.
    fn has_room(&self, path: &str, entry: &Entry) -> bool {
        !ancestors(path).any(|p| self.is_file(p))
            && match entry {
                Entry::Folder => !self.is_file(path),
                _ => self.is_file(path) || !self.is_used(path),
            }
    }

    fn check_entry(&self, entry: &Entry) -> Result<()> {
        let mut size = 0u64;
        for extent in entry.extents() {
            let asset = self.assets.get(&extent.asset).ok_or(Error::Conflict)?;
            let end = extent.offset.checked_add(extent.len);
            if extent.len == 0 || end.is_none_or(|end| end > asset.len) {
                return Err(Error::Corrupt);
            }
            size = size.checked_add(extent.len).ok_or(Error::Corrupt)?;
        }
        let fits = match entry {
            Entry::Folder => true,
            Entry::File(file) => size == file.size,
            Entry::Partial(partial) => {
                let mut end = 0;
                partial.pieces.iter().all(|piece| {
                    let in_order = piece.start >= end;
                    end = piece.start.saturating_add(piece.extent.len);
                    in_order && end <= partial.size
                })
            }
        };
        if !fits {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    fn insert(&mut self, path: String, entry: Entry) {
        for extent in entry.extents() {
            if let Some(asset) = self.assets.get_mut(&extent.asset) {
                asset.live += extent.len;
            }
        }
        self.entries.insert(path, entry);
    }

    fn take(&mut self, path: &str) -> Option<Entry> {
        let entry = self.entries.remove(path)?;
        for extent in entry.extents() {
            if let Some(asset) = self.assets.get_mut(&extent.asset) {
                asset.live -= extent.len;
            }
        }
        Some(entry)
    }

    /// Applies a change, or returns an error and leaves the index as it was.
    pub fn apply(&mut self, change: &Change) -> Result<()> {
        match change {
            Change::AddAsset { id, len } => {
                if *len > layout::MAX_DATA {
                    return Err(Error::BadLength);
                }
                if self.assets.contains_key(id) {
                    return Err(Error::Conflict);
                }
                self.assets.insert(*id, Asset { len: *len, live: 0 });
            }
            Change::DropAsset { id } => {
                if self.assets.get(id).is_none_or(|a| a.live > 0) {
                    return Err(Error::Conflict);
                }
                self.assets.remove(id);
            }
            Change::Put { path, entry } => {
                check_path(path)?;
                self.check_entry(entry)?;
                if !self.has_room(path, entry) {
                    return Err(Error::Conflict);
                }
                self.take(path);
                self.insert(path.clone(), entry.clone());
            }
            Change::Remove { path } => {
                self.take(path).ok_or(Error::Conflict)?;
            }
            Change::Move { from, to } => {
                check_path(to)?;
                let free = !self.is_used(to)
                    && !ancestors(to).any(|p| self.is_file(p))
                    && rebased(to, from, "").is_none();
                if !free || !self.is_used(from) {
                    return Err(Error::Conflict);
                }
                let mut paths: Vec<String> = self.inside(from).map(str::to_owned).collect();
                paths.push(from.clone());
                for path in paths {
                    // The folder itself often has no entry of its own.
                    if let (Some(entry), Some(new)) =
                        (self.entries.remove(&path), rebased(&path, from, to))
                    {
                        self.entries.insert(new, entry);
                    }
                }
            }
            Change::Repoint { moves } => self.repoint(moves)?,
            Change::SetRepo(repo) => {
                if repo.limit > MAX_LIMIT {
                    return Err(Error::BadLength);
                }
                match self.repos.iter_mut().find(|r| r.id == repo.id) {
                    Some(known) => *known = repo.clone(),
                    None => self.repos.push(repo.clone()),
                }
            }
            Change::SetSplit(split) => {
                split.check()?;
                self.split = *split;
            }
            Change::DropRepo { id } => {
                let known = self.repos.iter().position(|r| r.id == *id && *id != HOME);
                self.repos.remove(known.ok_or(Error::Conflict)?);
            }
        }
        Ok(())
    }

    fn repoint(&mut self, moves: &[Moved]) -> Result<()> {
        let mut by_asset: BTreeMap<ObjectId, Vec<&Moved>> = BTreeMap::new();
        for moved in moves {
            let asset = self.assets.get(&moved.asset).ok_or(Error::Conflict)?;
            let end = moved.offset.checked_add(moved.from.len);
            let from_end = moved.from.offset.checked_add(moved.from.len);
            if moved.from.len == 0 || from_end.is_none() || end.is_none_or(|e| e > asset.len) {
                return Err(Error::Corrupt);
            }
            by_asset.entry(moved.from.asset).or_default().push(moved);
        }
        for moves in by_asset.values_mut() {
            moves.sort_by_key(|m| m.from.offset);
        }
        let mut changed = Vec::new();
        for (path, entry) in &self.entries {
            if !entry.extents().any(|e| by_asset.contains_key(&e.asset)) {
                continue;
            }
            // Bytes that were not copied in full stay where they are.
            let follow = |extent: &Extent| {
                by_asset
                    .get(&extent.asset)
                    .and_then(|moves| moved_extent(extent, moves))
                    .unwrap_or_else(|| vec![extent.clone()])
            };
            let entry = match entry {
                Entry::Folder => continue,
                Entry::File(file) => Entry::File(File {
                    extents: file.extents.iter().flat_map(follow).collect(),
                    ..*file
                }),
                Entry::Partial(partial) => {
                    let mut pieces = Vec::new();
                    for piece in &partial.pieces {
                        let mut start = piece.start;
                        for extent in follow(&piece.extent) {
                            let len = extent.len;
                            pieces.push(Piece { start, extent });
                            start += len;
                        }
                    }
                    Entry::Partial(Partial { pieces, ..*partial })
                }
            };
            changed.push((path.clone(), entry));
        }
        for (path, entry) in changed {
            self.take(&path);
            self.insert(path, entry);
        }
        Ok(())
    }

    /// The nearest unused path, numbering whichever part is in the way.
    pub fn unused_path(&self, path: &str) -> String {
        let mut path = path.to_owned();
        loop {
            let blocker = ancestors(&path)
                .find(|p| self.is_file(p))
                .map(str::to_owned);
            let renamed = if let Some(blocker) = blocker {
                let folder = (2..)
                    .map(|n| numbered(&blocker, n))
                    .find(|p| !self.is_file(p));
                folder.and_then(|folder| rebased(&path, &blocker, &folder))
            } else if self.is_used(&path) {
                (2..).map(|n| numbered(&path, n)).find(|p| !self.is_used(p))
            } else {
                return path;
            };
            path = renamed.expect("a vault has fewer than four billion copies of a name");
        }
    }

    /// Adapts changes made against `base` to fit `self`, where another computer
    /// has saved in the meantime.
    ///
    /// Neither side's files are lost: if both used the same path, ours gets a
    /// number, and a file they changed is not removed by us.
    pub fn rebase(&self, base: &Index, changes: &[Change]) -> Result<Vec<Change>> {
        let mut before = base.clone();
        let mut now = self.clone();
        let mut out = Vec::new();
        let mut renames: Vec<(String, String)> = Vec::new();

        for change in changes {
            let current = |path: &str| {
                renames.iter().fold(path.to_owned(), |path, (from, to)| {
                    rebased(&path, from, to).unwrap_or(path)
                })
            };
            let adapted = match change {
                Change::Repoint { .. } | Change::SetRepo(_) | Change::SetSplit(_) => {
                    Some(change.clone())
                }
                Change::DropRepo { id } => {
                    let known = now.repos.iter().any(|r| r.id == *id);
                    known.then(|| change.clone())
                }
                Change::AddAsset { id, .. } => now.asset(*id).is_none().then(|| change.clone()),
                Change::DropAsset { id } => now
                    .asset(*id)
                    .is_some_and(|a| a.live == 0)
                    .then(|| change.clone()),
                Change::Put { path, entry } => {
                    let mut target = current(path);
                    let theirs = now.get(&target);
                    if theirs == Some(entry) {
                        None
                    } else {
                        let expected = theirs == before.get(path) || *entry == Entry::Folder;
                        if !expected || !now.has_room(&target, entry) {
                            let free = now.unused_path(&target);
                            renames.push((target, free.clone()));
                            target = free;
                        }
                        Some(Change::Put {
                            path: target,
                            entry: entry.clone(),
                        })
                    }
                }
                Change::Remove { path } => {
                    let target = current(path);
                    let same = now.get(&target).is_some() && now.get(&target) == before.get(path);
                    same.then_some(Change::Remove { path: target })
                }
                Change::Move { from, to } => {
                    let source = current(from);
                    let mut target = current(to);
                    if !now.is_used(&source) {
                        None
                    } else {
                        let free = now.unused_path(&target);
                        if free != target {
                            renames.push((target, free.clone()));
                            target = free;
                        }
                        Some(Change::Move {
                            from: source,
                            to: target,
                        })
                    }
                }
            };
            before.apply(change)?;
            if let Some(change) = adapted {
                now.apply(&change)?;
                out.push(change);
            }
        }
        Ok(out)
    }
}
