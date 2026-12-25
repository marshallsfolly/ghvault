//! Recovering the space that removed files leave behind.
//!
//! Assets cannot be edited, so what is still in use is copied from part-empty
//! assets into new ones, encrypted afresh, without touching this computer's
//! disk.

use std::{
    collections::HashSet,
    io::{self, Read, Seek, SeekFrom},
    sync::Arc,
};

use crate::{
    Error, Result,
    batch::{Batch, ReadSeek, Source, Stamp},
    github::client::Client,
    index::{Change, Entry, Extent, Index, Moved},
    keys::MasterKey,
    layout::{self, BLOCK_STORED, MAX_BLOCKS, MAX_DATA},
    object::{Kind, ObjectId, Opener},
    remote::Remote,
};

/// Bytes are moved in runs of up to about this many, so that damage to one
/// place holds back little else.
const RUN: u64 = 64 << 20;
const TRIES: u32 = 5;

/// What compacting would achieve.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Waste {
    /// Assets that would go.
    pub assets: usize,
    /// New assets that would take their place.
    pub into: usize,
    /// Bytes to download, and then upload again.
    pub moves: u64,
    /// Bytes saved on GitHub in the end.
    pub frees: u64,
}

pub(crate) struct Plan {
    /// Assets to copy the used parts of.
    pub rebuild: Vec<ObjectId>,
    /// Assets with nothing in them.
    dead: Vec<ObjectId>,
}

/// Picks assets worth rebuilding: those at least a fifth unused, and small ones
/// if merging them makes fewer.
pub(crate) fn plan(index: &Index) -> Plan {
    let mut plan = Plan {
        rebuild: Vec::new(),
        dead: Vec::new(),
    };
    let mut small = Vec::new();
    let (mut live, mut small_live) = (0, 0);
    for (id, asset) in index.assets() {
        // Rounding up is not waste, because a new asset would have it too.
        let needed = layout::padded_len(asset.live);
        if asset.live == 0 {
            plan.dead.push(id);
        } else if needed <= asset.len / 5 * 4 {
            plan.rebuild.push(id);
            live += asset.live;
        } else if asset.live < MAX_DATA / 2 {
            small.push(id);
            small_live += asset.live;
        }
    }
    let assets = |bytes: u64| bytes.div_ceil(MAX_DATA) as usize;
    if assets(live + small_live) < assets(live) + small.len() {
        plan.rebuild.append(&mut small);
    }
    plan
}

impl Plan {
    pub fn waste(&self, index: &Index) -> Waste {
        let assets = |ids: &[ObjectId]| {
            let assets = ids.iter().filter_map(|id| index.asset(*id));
            assets.fold((0, 0), |(len, live), a| (len + a.len, live + a.live))
        };
        let (dead, _) = assets(&self.dead);
        let (old, live) = assets(&self.rebuild);
        let new = live / MAX_DATA * MAX_DATA + layout::padded_len(live % MAX_DATA);
        Waste {
            assets: self.dead.len() + self.rebuild.len(),
            into: live.div_ceil(MAX_DATA) as usize,
            moves: live,
            frees: (dead + old).saturating_sub(new),
        }
    }
}

/// The parts of some assets that are in use, in order. Whole extents are kept
/// together.
pub(crate) fn live_ranges(index: &Index, assets: &HashSet<ObjectId>) -> Vec<Extent> {
    let entries = index.entries().flat_map(|(_, entry)| entry.extents());
    let mut extents: Vec<&Extent> = entries.filter(|e| assets.contains(&e.asset)).collect();
    extents.sort_by_key(|e| (e.asset, e.offset));
    let mut ranges: Vec<Extent> = Vec::new();
    for extent in extents {
        match ranges.last_mut() {
            Some(last)
                if last.asset == extent.asset
                    && last.offset + last.len == extent.offset
                    && last.len < RUN =>
            {
                last.len += extent.len;
            }
            _ => ranges.push(extent.clone()),
        }
    }
    ranges
}

/// Queues ranges to be stored again. Each is named after its position.
pub(crate) fn batch(sources: impl Iterator<Item = Stored>) -> Batch {
    let named = sources.enumerate().map(|(number, source)| {
        let source: Box<dyn Source> = Box::new(source);
        (number.to_string(), source)
    });
    Batch::new(named.collect(), MAX_BLOCKS)
}

/// Turns what a [`batch`] reports as stored into changes to a vault's index.
pub(crate) fn changes(ranges: &[Extent], stored: Vec<Change>) -> Vec<Change> {
    let mut changes = Vec::new();
    let mut moves = Vec::new();
    for change in stored {
        match change {
            Change::Put {
                path,
                entry: Entry::File(file),
            } => {
                let range = path.parse().ok().and_then(|n: usize| ranges.get(n));
                let Some(range) = range else { continue };
                let mut offset = range.offset;
                for extent in file.extents {
                    moves.push(Moved {
                        from: Extent {
                            asset: range.asset,
                            offset,
                            len: extent.len,
                        },
                        asset: extent.asset,
                        offset: extent.offset,
                    });
                    offset += extent.len;
                }
            }
            // A range that is only partly copied stays where it was.
            Change::Put { .. } => {}
            other => changes.push(other),
        }
    }
    if !moves.is_empty() {
        changes.push(Change::Repoint { moves });
    }
    changes
}

/// Bytes in a vault, as something that can be uploaded.
pub(crate) struct Stored(Arc<Place>);

struct Place {
    remote: Arc<Remote>,
    master: MasterKey,
    client: Client,
    extent: Extent,
    /// Plaintext bytes in the whole asset.
    asset_len: u64,
}

impl Stored {
    pub fn new(
        remote: Arc<Remote>,
        master: MasterKey,
        client: Client,
        extent: Extent,
        asset_len: u64,
    ) -> Self {
        Self(Arc::new(Place {
            remote,
            master,
            client,
            extent,
            asset_len,
        }))
    }
}

impl Source for Stored {
    fn stamp(&self) -> io::Result<Stamp> {
        Ok(Stamp {
            size: self.0.extent.len,
            modified: 0,
        })
    }

    fn open(&self) -> io::Result<Box<dyn ReadSeek>> {
        Ok(Box::new(Reader {
            place: self.0.clone(),
            position: 0,
            body: None,
            block: Vec::new(),
            used: 0,
        }))
    }
}

/// Downloads and decrypts a block at a time.
struct Reader {
    place: Arc<Place>,
    /// Of the next byte to return, within the extent.
    position: u64,
    /// The download, if it is at the block that comes next.
    body: Option<Box<dyn Read + Send>>,
    block: Vec<u8>,
    /// How much of `block` has been returned.
    used: usize,
}

impl Reader {
    fn load(&mut self) -> Result<()> {
        let mut tries = 0;
        loop {
            let error = match self.try_load() {
                Ok(()) => return Ok(()),
                Err(e) => e,
            };
            self.body = None;
            self.block.clear();
            self.used = 0;
            let may_pass = matches!(
                error,
                Error::Io(_)
                    | Error::Offline(_)
                    | Error::Http {
                        status: 403 | 429 | 500..,
                        ..
                    }
            );
            tries += 1;
            if !may_pass || tries == TRIES {
                return Err(error);
            }
            self.place.client.backoff(tries)?;
        }
    }

    fn try_load(&mut self) -> Result<()> {
        let place = &*self.place;
        let extent = &place.extent;
        let wanted = extent.offset + self.position..extent.offset + extent.len;
        let left = (wanted.end - wanted.start) as usize;
        let span = layout::span(place.asset_len, wanted).ok_or(Error::BadLength)?;
        let size = (span.stored.end - span.stored.start).min(BLOCK_STORED);
        let body = match &mut self.body {
            Some(body) => body,
            None => {
                let body = place.remote.fetch(extent.asset, span.stored)?;
                self.body.insert(body)
            }
        };
        self.block.resize(size as usize, 0);
        body.read_exact(&mut self.block)?;
        let stored_len = layout::stored_len(place.asset_len).ok_or(Error::BadLength)?;
        let opener = Opener::new(&place.master, Kind::Asset, extent.asset, stored_len)?;
        opener.open(span.blocks.start, &mut self.block)?;
        self.block.truncate(span.skip + left);
        self.used = span.skip;
        Ok(())
    }
}

impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.used == self.block.len() {
            if self.position == self.place.extent.len {
                return Ok(0);
            }
            self.load().map_err(io::Error::other)?;
        }
        let len = out.len().min(self.block.len() - self.used);
        out[..len].copy_from_slice(&self.block[self.used..][..len]);
        self.used += len;
        self.position += len as u64;
        Ok(len)
    }
}

impl Seek for Reader {
    /// Only from the start, which is all that a batch does.
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let SeekFrom::Start(position) = to else {
            return Err(io::ErrorKind::Unsupported.into());
        };
        if position > self.place.extent.len {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.body = None;
        self.block.clear();
        self.used = 0;
        self.position = position;
        Ok(position)
    }
}
