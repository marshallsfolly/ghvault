//! Packs queued files into assets, reading them only as the assets are sent.
//!
//! The layout of a batch is fixed up front from the file sizes, because an
//! upload has to declare its length. Any asset can then be produced on its own,
//! so a failed upload restarts just that one.

use std::{
    collections::BTreeSet,
    fs, io,
    ops::Range,
    path::PathBuf,
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{
    Error, Result,
    index::{Change, Entry, Extent, File, Partial, Piece, check_path},
    keys::MasterKey,
    layout,
    object::{Kind, ObjectId, Sealer},
};

/// Identifies a version of a source file. A different stamp means it changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub size: u64,
    /// Nanoseconds since 1970.
    pub modified: i64,
}

pub trait ReadSeek: io::Read + io::Seek + Send {}
impl<T: io::Read + io::Seek + Send> ReadSeek for T {}

/// Something that can be read into a vault, more than once if need be.
pub trait Source: Send + Sync {
    fn stamp(&self) -> io::Result<Stamp>;
    fn open(&self) -> io::Result<Box<dyn ReadSeek>>;
}

/// A file on this computer.
pub struct DiskFile(pub PathBuf);

impl Source for DiskFile {
    fn stamp(&self) -> io::Result<Stamp> {
        let meta = fs::metadata(&self.0)?;
        if !meta.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        Ok(Stamp {
            size: meta.len(),
            modified: nanos(meta.modified()?),
        })
    }

    fn open(&self) -> io::Result<Box<dyn ReadSeek>> {
        Ok(Box::new(fs::File::open(&self.0)?))
    }
}

fn nanos(time: SystemTime) -> i64 {
    let signed = |d: std::time::Duration| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX);
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => signed(after),
        Err(before) => -signed(before.duration()),
    }
}

/// A file that will not be stored, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub path: String,
    pub reason: String,
}

const CHANGED: &str = "the file changed while it was being read";

/// A file to store.
pub struct Queued {
    pub path: String,
    pub source: Box<dyn Source>,
    /// What the vault already has of it.
    pub have: Option<Partial>,
}

struct Item {
    path: String,
    source: Box<dyn Source>,
    stamp: Stamp,
    have: Option<Partial>,
    /// Which of the batch's parts belong to it.
    parts: Range<usize>,
    failed: OnceLock<String>,
    reported: AtomicBool,
    /// Pieces stored when it was last reported as unfinished.
    noted: AtomicUsize,
}

/// A run of bytes from one file.
struct Part {
    item: usize,
    /// Where it starts in the file.
    start: u64,
    /// Where it sits in the batch's bytes, counted across all assets.
    span: Range<u64>,
}

#[derive(Default)]
struct Slot {
    stored: OnceLock<ObjectId>,
    /// Encrypted bytes produced by the current try.
    sent: AtomicU64,
    reported: AtomicBool,
}

/// Can be shared between threads that each upload a different asset.
pub struct Batch {
    items: Vec<Item>,
    parts: Vec<Part>,
    rejected: Vec<Failure>,
    /// Plaintext bytes per asset, except perhaps the last.
    capacity: u64,
    total: u64,
    slots: Vec<Slot>,
}

impl Batch {
    /// `max_blocks` is the most 1 MiB blocks to put in an asset, at most
    /// [`layout::MAX_BLOCKS`].
    pub fn new(files: Vec<(String, Box<dyn Source>)>, max_blocks: u64) -> Self {
        let queued = files.into_iter().map(|(path, source)| Queued {
            path,
            source,
            have: None,
        });
        Self::resuming(queued.collect(), max_blocks)
    }

    /// Like [`Batch::new`], leaving out what the vault has of unfinished files.
    pub fn resuming(files: Vec<Queued>, max_blocks: u64) -> Self {
        let capacity = max_blocks.clamp(1, layout::MAX_BLOCKS) * layout::BLOCK_DATA;
        let mut items = Vec::with_capacity(files.len());
        let mut parts = Vec::with_capacity(files.len());
        let mut rejected = Vec::new();
        let mut total = 0u64;
        for Queued { path, source, have } in files {
            let stamp = check_path(&path)
                .and_then(|()| Ok(source.stamp()?))
                .and_then(|s| match s.size.checked_add(total) {
                    Some(_) => Ok(s),
                    None => Err(Error::BadLength),
                });
            let stamp = match stamp {
                Ok(stamp) => stamp,
                Err(e) => {
                    rejected.push(Failure {
                        path,
                        reason: e.to_string(),
                    });
                    continue;
                }
            };
            // Pieces of a different version are of no use.
            let have = have.filter(|h| (h.size, h.modified) == (stamp.size, stamp.modified));
            let missing = match &have {
                Some(have) => have.missing(),
                None if stamp.size == 0 => Vec::new(),
                None => std::iter::once(0..stamp.size).collect(),
            };
            let first = parts.len();
            for range in missing {
                let end = total + (range.end - range.start);
                parts.push(Part {
                    item: items.len(),
                    start: range.start,
                    span: total..end,
                });
                total = end;
            }
            items.push(Item {
                path,
                source,
                stamp,
                have,
                parts: first..parts.len(),
                failed: OnceLock::new(),
                reported: AtomicBool::new(false),
                noted: AtomicUsize::new(0),
            });
        }
        let assets = total.div_ceil(capacity) as usize;
        Self {
            items,
            parts,
            rejected,
            capacity,
            total,
            slots: (0..assets).map(|_| Slot::default()).collect(),
        }
    }

    /// Unfinished files that this batch carries on with, as the vault has them.
    pub fn resumed(&self) -> impl Iterator<Item = (&str, Entry)> {
        self.items.iter().filter_map(|item| {
            let have = item.have.clone()?;
            Some((item.path.as_str(), Entry::Partial(have)))
        })
    }

    pub fn asset_count(&self) -> usize {
        self.slots.len()
    }

    /// The size each asset will have on GitHub.
    pub fn stored_sizes(&self) -> Vec<u64> {
        let sizes = (0..self.asset_count()).map(|n| layout::stored_len(self.asset_len(n)));
        sizes.map(|size| size.unwrap_or(0)).collect()
    }

    /// Plaintext bytes to upload.
    pub fn total(&self) -> u64 {
        self.total
    }

    /// Files that will be stored, unless reading them fails.
    pub fn file_count(&self) -> usize {
        self.items.len()
    }

    /// Encrypted bytes of all the assets together.
    pub fn stored_total(&self) -> u64 {
        (0..self.slots.len()).map(|a| self.stored_len(a)).sum()
    }

    /// How much of each asset has been sent, from 0 to 1.
    pub fn sent(&self) -> impl Iterator<Item = f32> {
        self.slots.iter().enumerate().map(|(asset, slot)| {
            let sent = slot.sent.load(Ordering::Relaxed);
            (sent as f64 / self.stored_len(asset) as f64) as f32
        })
    }

    fn stored_len(&self, asset: usize) -> u64 {
        layout::stored_len(self.asset_len(asset)).expect("sized to fit in an asset")
    }

    fn asset_span(&self, asset: usize) -> Range<u64> {
        let start = asset as u64 * self.capacity;
        start..(start + self.capacity).min(self.total)
    }

    /// Size of an asset's contents. Only the last one needs rounding up.
    fn asset_len(&self, asset: usize) -> u64 {
        let span = self.asset_span(asset);
        layout::padded_len(span.end - span.start).min(self.capacity)
    }

    /// The part that holds `position`.
    fn part_at(&self, position: u64) -> usize {
        self.parts.partition_point(|p| p.span.end <= position)
    }

    /// False if every file in this asset has failed, so it need not be sent.
    pub fn is_needed(&self, asset: usize) -> bool {
        let span = self.asset_span(asset);
        self.parts[self.part_at(span.start)..]
            .iter()
            .take_while(|p| p.span.start < span.end)
            .any(|p| self.items[p.item].failed.get().is_none())
    }

    /// Starts producing an asset. Each call gives it a new id, so call this
    /// again to retry a failed upload.
    pub fn asset(&self, master: &MasterKey, asset: usize) -> Result<AssetReader<'_>> {
        if asset >= self.slots.len() {
            return Err(Error::BadLength);
        }
        self.slots[asset].sent.store(0, Ordering::Relaxed);
        let span = self.asset_span(asset);
        let sealer = Sealer::new(master, Kind::Asset, self.asset_len(asset))?;
        Ok(AssetReader {
            batch: self,
            asset,
            sealer,
            header_sent: false,
            part: self.part_at(span.start),
            position: span.start,
            end: span.end,
            open: None,
            failed: Vec::new(),
        })
    }

    /// Records that an asset is safely stored.
    pub fn complete(&self, sent: Sent) {
        for (item, reason) in sent.failed {
            self.items[item].failed.get_or_init(|| reason);
        }
        self.slots[sent.asset].stored.get_or_init(|| sent.id);
    }

    /// Index changes for whatever has become fully stored since the last call.
    pub fn take_changes(&self, added: i64) -> Vec<Change> {
        let mut changes = Vec::new();
        for (asset, slot) in self.slots.iter().enumerate() {
            if let Some(id) = slot.stored.get()
                && !slot.reported.swap(true, Ordering::Relaxed)
            {
                changes.push(Change::AddAsset {
                    id: *id,
                    len: self.asset_len(asset),
                });
            }
        }
        for item in &self.items {
            if item.reported.load(Ordering::Relaxed) || item.failed.get().is_some() {
                continue;
            }
            let mut pieces = Vec::new();
            let mut finished = true;
            for part in &self.parts[item.parts.clone()] {
                finished &= self.stored_pieces(part, &mut pieces);
            }
            let stored = pieces.len();
            pieces.extend(item.have.iter().flat_map(|h| h.pieces.iter().cloned()));
            pieces.sort_by_key(|p| p.start);
            let Stamp { size, modified } = item.stamp;
            let entry = if finished {
                item.reported.store(true, Ordering::Relaxed);
                Entry::File(File {
                    size,
                    modified,
                    added,
                    extents: pieces.into_iter().map(|p| p.extent).collect(),
                })
            } else if item.noted.swap(stored, Ordering::Relaxed) < stored {
                Entry::Partial(Partial {
                    size,
                    modified,
                    added,
                    pieces,
                })
            } else {
                continue;
            };
            changes.push(Change::Put {
                path: item.path.clone(),
                entry,
            });
        }
        changes
    }

    /// Adds the pieces of a part that are stored. Returns whether all are.
    fn stored_pieces(&self, part: &Part, pieces: &mut Vec<Piece>) -> bool {
        let mut all = true;
        let mut position = part.span.start;
        while position < part.span.end {
            let asset = position / self.capacity;
            let end = part.span.end.min((asset + 1) * self.capacity);
            match self.slots[asset as usize].stored.get() {
                Some(id) => pieces.push(Piece {
                    start: part.start + (position - part.span.start),
                    extent: Extent {
                        asset: *id,
                        offset: position % self.capacity,
                        len: end - position,
                    },
                }),
                None => all = false,
            }
            position = end;
        }
        all
    }

    pub fn failures(&self) -> Vec<Failure> {
        let failed = self.items.iter().filter_map(|i| {
            Some(Failure {
                path: i.path.clone(),
                reason: i.failed.get()?.clone(),
            })
        });
        self.rejected.iter().cloned().chain(failed).collect()
    }
}

/// Proof that an asset was produced in full, for [`Batch::complete`].
pub struct Sent {
    asset: usize,
    id: ObjectId,
    failed: Vec<(usize, String)>,
}

/// Produces one encrypted asset, a chunk at a time.
pub struct AssetReader<'a> {
    batch: &'a Batch,
    asset: usize,
    sealer: Sealer,
    header_sent: bool,
    part: usize,
    position: u64,
    end: u64,
    open: Option<Box<dyn ReadSeek>>,
    failed: Vec<(usize, String)>,
}

impl AssetReader<'_> {
    pub fn id(&self) -> ObjectId {
        self.sealer.id()
    }

    /// Exact number of bytes the chunks will add up to.
    pub fn stored_len(&self) -> u64 {
        self.batch.stored_len(self.asset)
    }

    /// Replaces `chunk` with the next bytes to send. Returns false when done.
    /// Pass the same buffer each time to avoid allocating.
    ///
    /// A file that cannot be read, or that changed, does not stop the asset:
    /// its bytes become zeros and it is left out of the index.
    pub fn next_chunk(&mut self, chunk: &mut Vec<u8>) -> Result<bool> {
        let more = self.produce(chunk)?;
        if more {
            let sent = &self.batch.slots[self.asset].sent;
            sent.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
        Ok(more)
    }

    fn produce(&mut self, chunk: &mut Vec<u8>) -> Result<bool> {
        if !self.header_sent {
            self.header_sent = true;
            chunk.clear();
            chunk.extend_from_slice(self.sealer.header());
            return Ok(true);
        }
        let Some(len) = self.sealer.next_len() else {
            return Ok(false);
        };
        chunk.resize(len, 0);
        let mut rest = chunk.as_mut_slice();
        while !rest.is_empty() {
            if self.position == self.end {
                // Padding, which no file refers to.
                rest.fill(0);
                break;
            }
            let part_end = self.batch.parts[self.part].span.end.min(self.end);
            let len = (part_end - self.position).min(rest.len() as u64) as usize;
            let (now, later) = std::mem::take(&mut rest).split_at_mut(len);
            rest = later;
            self.fill(now);
            self.position += len as u64;
            if self.position == part_end {
                self.finish_part();
            }
        }
        self.sealer.seal_next(chunk)?;
        Ok(true)
    }

    fn item(&self) -> usize {
        self.batch.parts[self.part].item
    }

    fn item_failed(&self) -> bool {
        self.batch.items[self.item()].failed.get().is_some()
            || self.failed.last().is_some_and(|(i, _)| *i == self.item())
    }

    fn fill(&mut self, out: &mut [u8]) {
        if !self.item_failed()
            && let Err(e) = self.read(out)
        {
            let reason = match e.kind() {
                // It was long enough when the batch was planned.
                io::ErrorKind::UnexpectedEof => CHANGED.to_owned(),
                _ => e.to_string(),
            };
            self.failed.push((self.item(), reason));
        }
        if self.item_failed() {
            out.fill(0);
        }
    }

    fn read(&mut self, out: &mut [u8]) -> io::Result<()> {
        if self.open.is_none() {
            let part = &self.batch.parts[self.part];
            let mut file = self.batch.items[part.item].source.open()?;
            let position = part.start + (self.position - part.span.start);
            file.seek(io::SeekFrom::Start(position))?;
            self.open = Some(file);
        }
        match &mut self.open {
            Some(file) => file.read_exact(out),
            None => unreachable!("opened above"),
        }
    }

    /// Checks that the file is still the version the batch was planned with.
    fn finish_part(&mut self) {
        self.open = None;
        if !self.item_failed() {
            let item = &self.batch.items[self.item()];
            let reason = match item.source.stamp() {
                Ok(stamp) if stamp == item.stamp => None,
                Ok(_) => Some(CHANGED.to_owned()),
                Err(e) => Some(e.to_string()),
            };
            let number = self.item();
            self.failed.extend(reason.map(|r| (number, r)));
        }
        self.part = self.batch.part_at(self.position);
    }

    /// Call once the server has confirmed the upload.
    pub fn finish(self) -> Result<Sent> {
        if !self.header_sent || self.sealer.next_len().is_some() {
            return Err(Error::BadLength);
        }
        Ok(Sent {
            asset: self.asset,
            id: self.sealer.id(),
            failed: self.failed,
        })
    }
}

/// Paths queued more than once. The last one would win, so callers should ask.
pub fn repeated_paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> BTreeSet<&'a str> {
    let mut seen = BTreeSet::new();
    paths.into_iter().filter(|p| !seen.insert(*p)).collect()
}
