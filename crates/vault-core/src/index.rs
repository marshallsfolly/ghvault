//! What is in a vault: files, folders and the assets that hold their bytes.
//!
//! The index is changed only through [`Change`]s, which are also what gets
//! stored. Replaying them always gives the same index.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{Error, Result, layout, object::ObjectId};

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Entry {
    /// Folders exist by having files in them. This keeps an empty one.
    Folder,
    File(File),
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

    /// The changes that rebuild this index from nothing.
    pub fn snapshot(&self) -> impl Iterator<Item = Change> {
        let assets = self
            .assets()
            .map(|(id, a)| Change::AddAsset { id, len: a.len });
        let entries = self.entries().map(|(path, entry)| Change::Put {
            path: path.to_owned(),
            entry: entry.clone(),
        });
        assets.chain(entries)
    }

    fn is_file(&self, path: &str) -> bool {
        matches!(self.get(path), Some(Entry::File(_)))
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
                Entry::File(_) => self.is_file(path) || !self.is_used(path),
            }
    }

    fn check_file(&self, file: &File) -> Result<()> {
        let mut size = 0u64;
        for extent in &file.extents {
            let asset = self.assets.get(&extent.asset).ok_or(Error::Conflict)?;
            let end = extent.offset.checked_add(extent.len);
            if extent.len == 0 || end.is_none_or(|end| end > asset.len) {
                return Err(Error::Corrupt);
            }
            size = size.checked_add(extent.len).ok_or(Error::Corrupt)?;
        }
        if size != file.size {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    fn insert(&mut self, path: String, entry: Entry) {
        if let Entry::File(file) = &entry {
            for extent in &file.extents {
                if let Some(asset) = self.assets.get_mut(&extent.asset) {
                    asset.live += extent.len;
                }
            }
        }
        self.entries.insert(path, entry);
    }

    fn take(&mut self, path: &str) -> Option<Entry> {
        let entry = self.entries.remove(path)?;
        if let Entry::File(file) = &entry {
            for extent in &file.extents {
                if let Some(asset) = self.assets.get_mut(&extent.asset) {
                    asset.live -= extent.len;
                }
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
                if let Entry::File(file) = entry {
                    self.check_file(file)?;
                }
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
