//! Reads files back, in whole or in part.

use std::{
    io::{Read, Write},
    ops::Range,
};

use crate::{
    Error, Result,
    index::{File, Index},
    keys::MasterKey,
    layout,
    object::{BLOCK_CAPACITY, Kind, ObjectId, Opener},
};

/// Where encrypted assets are fetched from.
pub trait Store {
    /// Opens a byte range of an asset as stored, for one request per call.
    fn open(&self, asset: ObjectId, range: Range<u64>) -> Result<Box<dyn Read + '_>>;
}

/// Writes part of a file to `out`, fetching only the blocks that hold it.
///
/// Every block is checked before any of it is written. If this fails part way,
/// what was already written is genuine but incomplete.
pub fn read_range(
    store: &dyn Store,
    master: &MasterKey,
    index: &Index,
    file: &File,
    range: Range<u64>,
    out: &mut dyn Write,
) -> Result<()> {
    if range.start > range.end || range.end > file.size {
        return Err(Error::BadLength);
    }
    let mut block = Vec::with_capacity(BLOCK_CAPACITY);
    let mut extent_start = 0;
    for extent in &file.extents {
        let wanted = range.start.max(extent_start)..range.end.min(extent_start + extent.len);
        let to_asset = |position: u64| position - extent_start + extent.offset;
        if !wanted.is_empty() {
            let within = to_asset(wanted.start)..to_asset(wanted.end);
            let len = index.asset(extent.asset).ok_or(Error::Conflict)?.len;
            let stored_len = layout::stored_len(len).ok_or(Error::BadLength)?;
            let opener = Opener::new(master, Kind::Asset, extent.asset, stored_len)?;
            let span = layout::span(len, within.clone()).ok_or(Error::BadLength)?;

            let mut body = store.open(extent.asset, span.stored.clone())?;
            let mut to_fetch = span.stored.end - span.stored.start;
            let mut skip = span.skip;
            let mut left = within.end - within.start;
            for number in span.blocks {
                let size = to_fetch.min(layout::BLOCK_STORED);
                to_fetch -= size;
                block.resize(size as usize, 0);
                body.read_exact(&mut block)?;
                opener.open(number, &mut block)?;
                let take = left.min((block.len() - skip) as u64);
                out.write_all(&block[skip..skip + take as usize])?;
                skip = 0;
                left -= take;
            }
        }
        extent_start += extent.len;
    }
    Ok(())
}

pub fn read_file(
    store: &dyn Store,
    master: &MasterKey,
    index: &Index,
    file: &File,
    out: &mut dyn Write,
) -> Result<()> {
    read_range(store, master, index, file, 0..file.size, out)
}
