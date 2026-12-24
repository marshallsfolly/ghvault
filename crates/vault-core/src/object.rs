//! Encrypted objects: release assets and index segments.

use std::fmt;

use chacha20poly1305::{KeyInit, XChaCha20Poly1305, aead::AeadInOut};
use serde::{Deserialize, Serialize};

use crate::{
    Error, Result, hex,
    keys::{self, MasterKey},
    layout,
};

const MAGIC: &[u8; 8] = b"GHVAULT\0";
const VERSION: u8 = 1;
const HEADER_LEN: usize = layout::HEADER_LEN as usize;
const AAD_LEN: usize = HEADER_LEN + 9;

/// Room for one encrypted block. Reuse a `Vec` with this capacity for each one.
pub const BLOCK_CAPACITY: usize = layout::BLOCK_STORED as usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Asset = 1,
    Index = 2,
}

/// Random name of an object, which also selects its encryption key.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ObjectId([u8; 16]);

impl ObjectId {
    pub fn parse(text: &str) -> Option<Self> {
        hex::decode(text).map(Self)
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(&self.0))
    }
}

impl fmt::Debug for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjectId({self})")
    }
}

/// What sealing and opening share: the key, the header and the expected sizes.
struct Object {
    cipher: XChaCha20Poly1305,
    header: [u8; HEADER_LEN],
    data_len: u64,
}

impl Object {
    fn new(master: &MasterKey, kind: Kind, id: ObjectId, data_len: u64) -> Self {
        let mut header = [0; HEADER_LEN];
        header[..8].copy_from_slice(MAGIC);
        header[8] = VERSION;
        header[9] = kind as u8;
        header[10..26].copy_from_slice(&id.0);
        let info = match kind {
            Kind::Asset => "ghvault/v1/asset",
            Kind::Index => "ghvault/v1/index",
        };
        let key = keys::derive(&master.0, &id.0, info);
        Self {
            cipher: XChaCha20Poly1305::new((&*key).into()),
            header,
            data_len,
        }
    }

    /// Plaintext length of a block, or `None` if the object has no such block.
    fn block_len(&self, block: u64) -> Option<usize> {
        (block < layout::block_count(self.data_len))
            .then(|| (self.data_len - block * layout::BLOCK_DATA).min(layout::BLOCK_DATA) as usize)
    }

    fn nonce(block: u64) -> [u8; 24] {
        let mut nonce = [0; 24];
        nonce[..8].copy_from_slice(&block.to_le_bytes());
        nonce
    }

    fn aad(&self, block: u64) -> [u8; AAD_LEN] {
        let mut aad = [0; AAD_LEN];
        aad[..HEADER_LEN].copy_from_slice(&self.header);
        aad[HEADER_LEN..HEADER_LEN + 8].copy_from_slice(&block.to_le_bytes());
        aad[HEADER_LEN + 8] = u8::from(block + 1 == layout::block_count(self.data_len));
        aad
    }
}

/// Encrypts one new object, block by block.
///
/// Each sealer picks its own random id and therefore its own key. To retry a
/// failed upload, make a new sealer: resealing under the old id could encrypt
/// different data with the same key and nonce.
pub struct Sealer {
    object: Object,
    id: ObjectId,
    next: u64,
}

impl Sealer {
    pub fn new(master: &MasterKey, kind: Kind, data_len: u64) -> Result<Self> {
        if data_len > layout::MAX_DATA {
            return Err(Error::BadLength);
        }
        let id = ObjectId(keys::random()?);
        Ok(Self {
            object: Object::new(master, kind, id, data_len),
            id,
            next: 0,
        })
    }

    pub fn id(&self) -> ObjectId {
        self.id
    }

    /// The first bytes of the object, sent before any block.
    pub fn header(&self) -> &[u8; HEADER_LEN] {
        &self.object.header
    }

    /// Plaintext bytes the next block must hold, or `None` when finished.
    pub fn next_len(&self) -> Option<usize> {
        self.object.block_len(self.next)
    }

    /// Encrypts the next block in place and appends its tag.
    pub fn seal_next(&mut self, block: &mut Vec<u8>) -> Result<()> {
        if self.next_len() != Some(block.len()) {
            return Err(Error::BadLength);
        }
        let nonce = Object::nonce(self.next);
        let aad = self.object.aad(self.next);
        // Advance first, so that no error path can use this nonce again.
        self.next += 1;
        self.object
            .cipher
            .encrypt_in_place((&nonce).into(), &aad, block)
            .map_err(|_| Error::BadLength)
    }
}

/// Decrypts any block of an existing object, in any order.
pub struct Opener {
    object: Object,
}

impl Opener {
    /// `kind`, `id` and `stored_len` are what the index says this object is.
    /// The object's own header is authenticated along with every block.
    pub fn new(master: &MasterKey, kind: Kind, id: ObjectId, stored_len: u64) -> Result<Self> {
        let data_len = layout::data_len(stored_len).ok_or(Error::BadLength)?;
        Ok(Self {
            object: Object::new(master, kind, id, data_len),
        })
    }

    pub fn data_len(&self) -> u64 {
        self.object.data_len
    }

    /// Checks the first bytes of a downloaded object. Not needed for range
    /// reads, which never fetch the header.
    pub fn check_header(&self, header: &[u8]) -> Result<()> {
        if header.len() != HEADER_LEN || !header.starts_with(MAGIC) {
            return Err(Error::BadHeader("not a GHVault object"));
        }
        if header[8] != VERSION {
            return Err(Error::UnsupportedVersion(header[8].into()));
        }
        if header != self.object.header {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// Checks and decrypts a block in place, removing its tag. On failure the
    /// contents of `block` must not be used.
    pub fn open(&self, index: u64, block: &mut Vec<u8>) -> Result<()> {
        let len = self.object.block_len(index).ok_or(Error::BadLength)?;
        if block.len() != len + layout::TAG_LEN as usize {
            return Err(Error::BadLength);
        }
        self.object
            .cipher
            .decrypt_in_place(
                (&Object::nonce(index)).into(),
                &self.object.aad(index),
                block,
            )
            .map_err(|_| Error::Corrupt)
    }
}

/// Seals a small object held in memory.
pub fn seal(master: &MasterKey, kind: Kind, data: &[u8]) -> Result<(ObjectId, Vec<u8>)> {
    let mut sealer = Sealer::new(master, kind, data.len() as u64)?;
    let mut out = sealer.header().to_vec();
    let mut rest = data;
    let mut block = Vec::new();
    while let Some(len) = sealer.next_len() {
        let (now, later) = rest.split_at(len);
        rest = later;
        block.clear();
        block.extend_from_slice(now);
        sealer.seal_next(&mut block)?;
        out.extend_from_slice(&block);
    }
    Ok((sealer.id(), out))
}

/// Opens a small object held in memory.
pub fn open(master: &MasterKey, kind: Kind, id: ObjectId, stored: &[u8]) -> Result<Vec<u8>> {
    let opener = Opener::new(master, kind, id, stored.len() as u64)?;
    let (header, body) = stored.split_at(HEADER_LEN);
    opener.check_header(header)?;
    let mut out = Vec::with_capacity(opener.data_len() as usize);
    let mut block = Vec::new();
    for (index, chunk) in (0..).zip(body.chunks(BLOCK_CAPACITY)) {
        block.clear();
        block.extend_from_slice(chunk);
        opener.open(index, &mut block)?;
        out.extend_from_slice(&block);
    }
    Ok(out)
}
