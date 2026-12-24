//! Files on this computer: browsing them, and working out what adding some of
//! them to a vault involves.

use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use vault_core::{
    Error, Result,
    batch::{Batch, DiskFile, Failure, Queued, Source, Stamp},
    github::pace::Cancel,
    index::{Change, Entry, Index, numbered},
    layout::MAX_BLOCKS,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub name: String,
    pub path: PathBuf,
    pub folder: bool,
    pub size: u64,
    /// Nanoseconds since 1970.
    pub modified: i64,
}

/// What is in a folder, folders first. Hidden files are left out.
pub fn list(folder: &Path, with_files: bool) -> io::Result<Vec<Item>> {
    let mut items = Vec::new();
    for entry in fs::read_dir(folder)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        // Broken links and the like cannot be chosen anyway.
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if name.starts_with('.') || !(meta.is_dir() || with_files && meta.is_file()) {
            continue;
        }
        let stamp = DiskFile(path.clone()).stamp();
        items.push(Item {
            name,
            path,
            folder: meta.is_dir(),
            size: stamp.as_ref().map_or(0, |s| s.size),
            modified: stamp.map_or(i64::MIN, |s| s.modified),
        });
    }
    items.sort_by_cached_key(|i| (!i.folder, i.name.to_lowercase(), i.name.clone()));
    Ok(items)
}

/// Folders worth jumping to, including any drives that are plugged in.
pub fn places() -> Vec<(String, PathBuf)> {
    let known = [
        ("Home", dirs::home_dir()),
        ("Desktop", dirs::desktop_dir()),
        ("Documents", dirs::document_dir()),
        ("Downloads", dirs::download_dir()),
        ("Pictures", dirs::picture_dir()),
        ("Music", dirs::audio_dir()),
        ("Videos", dirs::video_dir()),
    ];
    let mut places: Vec<(String, PathBuf)> = Vec::new();
    for (name, path) in known {
        if let Some(path) = path.filter(|p| p.is_dir())
            && !places.iter().any(|(_, p)| *p == path)
        {
            places.push((name.to_owned(), path));
        }
    }
    places.extend(drives());
    places
}

#[cfg(windows)]
fn drives() -> Vec<(String, PathBuf)> {
    let roots = ('A'..='Z').map(|letter| format!("{letter}:\\"));
    let present = roots.filter(|root| Path::new(root).is_dir());
    present
        .map(|r| (format!("Drive {}", &r[..2]), r.into()))
        .collect()
}

#[cfg(not(windows))]
fn drives() -> Vec<(String, PathBuf)> {
    let mut parents = vec![PathBuf::from("/Volumes"), PathBuf::from("/mnt")];
    if let Some(user) = dirs::home_dir().and_then(|h| Some(h.file_name()?.to_owned())) {
        parents.push(Path::new("/run/media").join(&user));
        parents.push(Path::new("/media").join(&user));
    }
    let found = parents.iter().filter_map(|p| list(p, false).ok()).flatten();
    found.map(|item| (item.name, item.path)).collect()
}

/// Files about to be added to a vault.
pub struct Plan {
    /// What the user picked, in a few words.
    pub name: String,
    pub batch: Arc<Batch>,
    /// Folders to record because nothing is in them.
    folders: Vec<String>,
    /// Files left out because the vault has them, unchanged.
    pub already: usize,
    /// Unfinished files that this carries on with.
    pub resumed: usize,
    /// Files that cannot be stored.
    pub skipped: Vec<Failure>,
    /// Where the first pick ends up.
    pub top: Option<String>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.batch.file_count() == 0 && self.folders.is_empty()
    }

    pub fn folder_changes(&self) -> Vec<Change> {
        let put = |path: &String| Change::Put {
            path: path.clone(),
            entry: Entry::Folder,
        };
        self.folders.iter().map(put).collect()
    }
}

struct Scan<'a> {
    index: &'a Index,
    cancel: &'a Cancel,
    files: Vec<Queued>,
    /// Paths given to files so far.
    taken: HashSet<String>,
    folders: Vec<String>,
    already: usize,
    skipped: Vec<Failure>,
}

/// Finds everything in the picked files and folders, to go into the vault
/// folder `into`.
///
/// Nothing in the vault is replaced. A file it already has is left out, which
/// also lets an interrupted upload carry on, and a different file with the same
/// name gets a number.
pub fn plan(picks: &[PathBuf], into: &str, index: &Index, cancel: &Cancel) -> Result<Plan> {
    let mut scan = Scan {
        index,
        cancel,
        files: Vec::new(),
        taken: HashSet::new(),
        folders: Vec::new(),
        already: 0,
        skipped: Vec::new(),
    };
    let mut top = None;
    for pick in picks {
        let reached = scan.visit(pick, into, true)?;
        top = top.or(reached);
    }
    let name = match picks {
        [one] => one
            .file_name()
            .map_or("files".into(), |n| n.to_string_lossy().into_owned()),
        many => format!("{} items", many.len()),
    };
    Ok(Plan {
        name,
        resumed: scan.files.iter().filter(|f| f.have.is_some()).count(),
        batch: Arc::new(Batch::resuming(scan.files, MAX_BLOCKS)),
        folders: scan.folders,
        already: scan.already,
        skipped: scan.skipped,
        top,
    })
}

impl Scan<'_> {
    fn skip(&mut self, path: &Path, reason: impl ToString) {
        self.skipped.push(Failure {
            path: path.display().to_string(),
            reason: reason.to_string(),
        });
    }

    /// Returns where the file or folder ends up in the vault.
    fn visit(&mut self, path: &Path, into: &str, picked: bool) -> Result<Option<String>> {
        self.cancel.check()?;
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            self.skip(path, "its name is not valid text");
            return Ok(None);
        };
        let target = match into {
            "" => name.to_owned(),
            _ => format!("{into}/{name}"),
        };
        // Links inside a folder could lead anywhere, even back to the folder.
        let meta = match picked {
            true => fs::metadata(path),
            false => fs::symlink_metadata(path),
        };
        match meta {
            Ok(meta) if meta.is_dir() => self.folder(path, target).map(Some),
            Ok(meta) if meta.is_file() => {
                let source = DiskFile(path.to_owned());
                match source.stamp() {
                    Ok(stamp) => Ok(Some(self.file(source, stamp, target))),
                    Err(e) => {
                        self.skip(path, e);
                        Ok(None)
                    }
                }
            }
            Ok(meta) if meta.is_symlink() => {
                self.skip(path, "links are not stored");
                Ok(None)
            }
            Ok(_) => {
                self.skip(path, "it is not an ordinary file");
                Ok(None)
            }
            Err(e) => {
                self.skip(path, e);
                Ok(None)
            }
        }
    }

    fn folder(&mut self, path: &Path, target: String) -> Result<String> {
        // A file in the vault may have this name.
        let target = match self.index.get(&target) {
            Some(Entry::File(_) | Entry::Partial(_)) => self.index.unused_path(&target),
            _ => target,
        };
        let entries = fs::read_dir(path).and_then(Iterator::collect::<io::Result<Vec<_>>>);
        let mut entries: Vec<PathBuf> = match entries {
            Ok(entries) => entries.iter().map(fs::DirEntry::path).collect(),
            Err(e) => {
                self.skip(path, e);
                return Ok(target);
            }
        };
        entries.sort();
        if entries.is_empty() && !self.index.is_used(&target) {
            self.folders.push(target.clone());
        }
        for entry in entries {
            self.visit(&entry, &target, false)?;
        }
        Ok(target)
    }

    fn file(&mut self, source: DiskFile, stamp: Stamp, target: String) -> String {
        let mut path = target.clone();
        let mut have = None;
        for n in 2.. {
            match self.index.get(&path) {
                Some(Entry::Partial(p))
                    if (p.size, p.modified) == (stamp.size, stamp.modified)
                        && !self.taken.contains(&path) =>
                {
                    have = Some(p.clone());
                    break;
                }
                Some(Entry::File(f)) if (f.size, f.modified) == (stamp.size, stamp.modified) => {
                    self.already += 1;
                    return path;
                }
                _ if self.index.is_used(&path) || self.taken.contains(&path) => {
                    path = numbered(&target, n);
                }
                _ => break,
            }
        }
        self.taken.insert(path.clone());
        self.files.push(Queued {
            path: path.clone(),
            source: Box::new(source),
            have,
        });
        path
    }
}

/// Bytes of the finished files among some vault paths.
pub fn bytes_to_download(index: &Index, paths: &[String]) -> u64 {
    let entries = paths.iter().flat_map(|path| {
        let inside = index.under(path).map(|(_, entry)| entry);
        index.get(path).into_iter().chain(inside)
    });
    entries
        .map(|entry| match entry {
            Entry::File(file) => file.size,
            _ => 0,
        })
        .sum()
}

/// A folder's name for people, where the root of a disk has none.
pub fn folder_name(path: &Path) -> String {
    match path.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => path.display().to_string(),
    }
}

/// The problem of a folder that cannot be shown, in words.
pub fn list_problem(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::PermissionDenied => "You don't have permission to open this folder.".into(),
        io::ErrorKind::NotFound => "This folder no longer exists.".into(),
        _ => Error::from(io::Error::new(e.kind(), e.to_string())).to_string(),
    }
}
