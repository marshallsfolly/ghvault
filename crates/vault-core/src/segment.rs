//! Index changes as encrypted segments.
//!
//! Segments form a chain: each one names the one before it. A snapshot starts
//! the chain afresh, so everything before it can be deleted.

use serde::{Deserialize, Serialize};

use crate::{
    Error, Result,
    index::{Change, Index},
    keys::MasterKey,
    object::{self, Kind, ObjectId},
};

/// Uncompressed size at which a segment is split.
const SPLIT_AT: usize = 16 << 20;
const COMPRESSION_LEVEL: i32 = 3;

/// The newest segment. Remember it between runs to detect an old index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Head {
    pub seq: u64,
    pub id: ObjectId,
}

/// Stored at the start of a segment, before its changes.
#[derive(Serialize, Deserialize)]
struct Prefix {
    seq: u64,
    previous: Option<ObjectId>,
    /// Starts from an empty index and ignores all earlier segments.
    snapshot: bool,
    /// The next segment is part of the same save.
    more: bool,
}

/// An encrypted segment, ready to store under its id.
pub struct Segment {
    pub id: ObjectId,
    pub bytes: Vec<u8>,
}

/// Whether to save a snapshot rather than let the log grow. Keeps the total
/// uploaded for the index proportional to what changed.
///
/// The count matters too, because opening a vault on a new computer takes one
/// request per segment.
pub fn snapshot_is_due(snapshot_bytes: u64, log_bytes: u64, log_segments: usize) -> bool {
    log_segments >= 64 || log_bytes > snapshot_bytes.max(256 * 1024)
}

/// Encrypts changes to follow `head`. All the segments must be stored together.
pub fn append(
    master: &MasterKey,
    head: Option<Head>,
    changes: &[Change],
) -> Result<(Vec<Segment>, Head)> {
    write(master, head, false, changes.iter().cloned(), SPLIT_AT)
}

/// Encrypts a whole index to follow `head`. Once stored, earlier segments are
/// no longer needed.
pub fn snapshot(
    master: &MasterKey,
    head: Option<Head>,
    index: &Index,
) -> Result<(Vec<Segment>, Head)> {
    write(master, head, true, index.snapshot(), SPLIT_AT)
}

fn write(
    master: &MasterKey,
    mut head: Option<Head>,
    snapshot: bool,
    changes: impl Iterator<Item = Change>,
    split_at: usize,
) -> Result<(Vec<Segment>, Head)> {
    let mut segments = Vec::new();
    let mut changes = changes.peekable();
    loop {
        let mut body = Vec::new();
        while body.len() < split_at
            && let Some(change) = changes.next()
        {
            body = postcard::to_extend(&change, body).map_err(|_| Error::BadLength)?;
        }
        let more = changes.peek().is_some();
        let seq = head.map_or(0, |h| h.seq + 1);
        let prefix = Prefix {
            seq,
            previous: head.map(|h| h.id),
            snapshot: snapshot && segments.is_empty(),
            more,
        };
        let mut plain = postcard::to_stdvec(&prefix).map_err(|_| Error::BadLength)?;
        plain.append(&mut body);
        let packed = zstd::encode_all(plain.as_slice(), COMPRESSION_LEVEL)?;
        let (id, bytes) = object::seal(master, Kind::Index, &packed)?;
        segments.push(Segment { id, bytes });
        let newest = Head { seq, id };
        head = Some(newest);
        if !more {
            return Ok((segments, newest));
        }
    }
}

/// Rebuilds the index from stored segments, given in any order.
///
/// `last_seen` is the newest segment this computer knows of. An index that does
/// not include it is refused.
pub fn load<'a>(
    master: &MasterKey,
    segments: impl IntoIterator<Item = (ObjectId, &'a [u8])>,
    last_seen: Option<Head>,
) -> Result<(Index, Option<Head>)> {
    let mut chain = Vec::new();
    for (id, bytes) in segments {
        let packed = object::open(master, Kind::Index, id, bytes)?;
        let plain = zstd::decode_all(packed.as_slice()).map_err(|_| Error::Corrupt)?;
        let (prefix, body) =
            postcard::take_from_bytes::<Prefix>(&plain).map_err(|_| Error::Corrupt)?;
        let start = plain.len() - body.len();
        chain.push((prefix, id, plain, start));
    }
    chain.sort_by_key(|(prefix, ..)| prefix.seq);
    let start = chain.iter().rposition(|(p, ..)| p.snapshot).unwrap_or(0);
    let chain = &chain[start..];

    let mut index = Index::default();
    let mut head: Option<Head> = None;
    for (prefix, id, plain, body) in chain {
        let follows = match head {
            Some(h) => prefix.seq == h.seq + 1 && prefix.previous == Some(h.id),
            None => prefix.snapshot || prefix.seq == 0,
        };
        if !follows {
            return Err(Error::Corrupt);
        }
        if last_seen.is_some_and(|seen| seen.seq == prefix.seq && seen.id != *id) {
            return Err(Error::RolledBack);
        }
        let mut rest = &plain[*body..];
        while !rest.is_empty() {
            let (change, later) =
                postcard::take_from_bytes::<Change>(rest).map_err(|_| Error::Corrupt)?;
            index.apply(&change).map_err(|_| Error::Corrupt)?;
            rest = later;
        }
        head = Some(Head {
            seq: prefix.seq,
            id: *id,
        });
    }
    if last_seen.is_some_and(|seen| head.is_none_or(|h| h.seq < seen.seq)) {
        return Err(Error::RolledBack);
    }
    if chain.last().is_some_and(|(prefix, ..)| prefix.more) {
        return Err(Error::Corrupt);
    }
    Ok((index, head))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Entry;

    fn folders(names: std::ops::Range<u32>) -> Vec<Change> {
        names
            .map(|n| Change::Put {
                path: format!("folder {n}"),
                entry: Entry::Folder,
            })
            .collect()
    }

    fn stored(segments: &[Segment]) -> impl Iterator<Item = (ObjectId, &[u8])> {
        segments.iter().map(|s| (s.id, s.bytes.as_slice()))
    }

    #[test]
    fn large_saves_are_split_and_must_be_complete() {
        let master = MasterKey::generate().unwrap();
        let changes = folders(0..100);
        let (parts, head) = write(&master, None, true, changes.into_iter(), 200).unwrap();
        assert!(parts.len() > 3);
        let (index, loaded) = load(&master, stored(&parts), None).unwrap();
        assert_eq!(loaded, Some(head));
        assert_eq!(index.entries().count(), 100);

        let cut = load(&master, stored(&parts[..parts.len() - 1]), None);
        assert_eq!(cut, Err(Error::Corrupt));
        let gap = load(&master, stored(&parts).filter(|p| p.0 != parts[1].id), None);
        assert_eq!(gap, Err(Error::Corrupt));
    }
}
