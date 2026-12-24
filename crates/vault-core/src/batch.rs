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
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{
    Error, Result,
    index::{Change, Entry, Extent, File, check_path},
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

struct Item {
    path: String,
    source: Box<dyn Source>,
    stamp: Stamp,
    /// Where it sits in the batch's bytes, counted across all assets.
    span: Range<u64>,
    failed: OnceLock<String>,
    reported: AtomicBool,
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
        let capacity = max_blocks.clamp(1, layout::MAX_BLOCKS) * layout::BLOCK_DATA;
        let mut items = Vec::with_capacity(files.len());
        let mut rejected = Vec::new();
        let mut total = 0;
        for (path, source) in files {
            let stamp = check_path(&path)
                .and_then(|()| Ok(source.stamp()?))
                .and_then(|s| Ok((s, s.size.checked_add(total).ok_or(Error::BadLength)?)));
            match stamp {
                Ok((stamp, end)) => {
                    items.push(Item {
                        path,
                        source,
                        stamp,
                        span: total..end,
                        failed: OnceLock::new(),
                        reported: AtomicBool::new(false),
                    });
                    total = end;
                }
                Err(e) => rejected.push(Failure {
                    path,
                    reason: e.to_string(),
                }),
            }
        }
        let assets = total.div_ceil(capacity) as usize;
        Self {
            items,
            rejected,
            capacity,
            total,
            slots: (0..assets).map(|_| Slot::default()).collect(),
        }
    }

    pub fn asset_count(&self) -> usize {
        self.slots.len()
    }

    /// Plaintext bytes of all the files together.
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

    /// The first item with bytes at or after `position`.
    fn item_at(&self, position: u64) -> usize {
        self.items.partition_point(|i| i.span.end <= position)
    }

    /// False if every file in this asset has failed, so it need not be sent.
    pub fn is_needed(&self, asset: usize) -> bool {
        let span = self.asset_span(asset);
        self.items[self.item_at(span.start)..]
            .iter()
            .take_while(|i| i.span.start < span.end)
            .any(|i| i.failed.get().is_none() && !i.span.is_empty())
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
            item: self.item_at(span.start),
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
            if let Some(extents) = extents(&item.span, self.capacity, &self.slots) {
                item.reported.store(true, Ordering::Relaxed);
                changes.push(Change::Put {
                    path: item.path.clone(),
                    entry: Entry::File(File {
                        size: item.stamp.size,
                        modified: item.stamp.modified,
                        added,
                        extents,
                    }),
                });
            }
        }
        changes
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

/// Where a file's bytes are, or `None` if some of them are not stored yet.
fn extents(span: &Range<u64>, capacity: u64, slots: &[Slot]) -> Option<Vec<Extent>> {
    let mut extents = Vec::new();
    let mut position = span.start;
    while position < span.end {
        let asset = position / capacity;
        let end = span.end.min((asset + 1) * capacity);
        extents.push(Extent {
            asset: *slots[asset as usize].stored.get()?,
            offset: position % capacity,
            len: end - position,
        });
        position = end;
    }
    Some(extents)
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
    item: usize,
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
            let item = &self.batch.items[self.item];
            let part_end = item.span.end.min(self.end);
            let len = (part_end - self.position).min(rest.len() as u64) as usize;
            let (now, later) = std::mem::take(&mut rest).split_at_mut(len);
            rest = later;
            self.fill(now);
            self.position += len as u64;
            if self.position == part_end {
                self.finish_item();
            }
        }
        self.sealer.seal_next(chunk)?;
        Ok(true)
    }

    fn item_failed(&self) -> bool {
        self.batch.items[self.item].failed.get().is_some()
            || self.failed.last().is_some_and(|(i, _)| *i == self.item)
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
            self.failed.push((self.item, reason));
        }
        if self.item_failed() {
            out.fill(0);
        }
    }

    fn read(&mut self, out: &mut [u8]) -> io::Result<()> {
        let item = &self.batch.items[self.item];
        if self.open.is_none() {
            let mut file = item.source.open()?;
            file.seek(io::SeekFrom::Start(self.position - item.span.start))?;
            self.open = Some(file);
        }
        match &mut self.open {
            Some(file) => file.read_exact(out),
            None => unreachable!("opened above"),
        }
    }

    /// Checks that the file is still the version the batch was planned with.
    fn finish_item(&mut self) {
        self.open = None;
        if !self.item_failed() {
            let item = &self.batch.items[self.item];
            let reason = match item.source.stamp() {
                Ok(stamp) if stamp == item.stamp => None,
                Ok(_) => Some(CHANGED.to_owned()),
                Err(e) => Some(e.to_string()),
            };
            self.failed.extend(reason.map(|r| (self.item, r)));
        }
        self.item = self.batch.item_at(self.position);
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
