//! Size arithmetic for encrypted objects. No I/O and no cryptography.

use std::ops::Range;

pub const HEADER_LEN: u64 = 64;
/// Plaintext bytes in every block except possibly the last.
pub const BLOCK_DATA: u64 = 1 << 20;
pub const TAG_LEN: u64 = 16;
/// Bytes a full block occupies once encrypted.
pub const BLOCK_STORED: u64 = BLOCK_DATA + TAG_LEN;
/// Most blocks that keep an object under GitHub's 2 GiB asset limit.
pub const MAX_BLOCKS: u64 = 2047;
/// Most plaintext bytes one object can hold.
pub const MAX_DATA: u64 = MAX_BLOCKS * BLOCK_DATA;

/// Blocks needed for `data_len` bytes. Empty objects still have one block, so
/// that their emptiness is authenticated.
pub fn block_count(data_len: u64) -> u64 {
    data_len.div_ceil(BLOCK_DATA).max(1)
}

/// Encrypted size of an object, or `None` if the data does not fit in one.
pub fn stored_len(data_len: u64) -> Option<u64> {
    (data_len <= MAX_DATA).then(|| HEADER_LEN + data_len + block_count(data_len) * TAG_LEN)
}

/// Plaintext size of an object, or `None` if no object has this encrypted size.
pub fn data_len(stored_len: u64) -> Option<u64> {
    let body = stored_len.checked_sub(HEADER_LEN)?;
    let data = body.checked_sub(body.div_ceil(BLOCK_STORED) * TAG_LEN)?;
    (self::stored_len(data) == Some(stored_len)).then_some(data)
}

/// Rounds an asset's size up so that it only hints at how much is inside.
///
/// This is the Padmé scheme: it leaves few distinct sizes and adds at most
/// about 12%, less for larger assets. Tiny assets all become 4 KiB.
pub fn padded_len(data_len: u64) -> u64 {
    if data_len == 0 {
        return 0;
    }
    let len = data_len.max(4096);
    let exponent = len.ilog2();
    let keep = exponent.ilog2() + 1;
    let unit = 1u64 << (exponent - keep);
    len.next_multiple_of(unit).min(MAX_DATA.max(data_len))
}

/// The blocks to fetch in order to read a range of an object's plaintext.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockSpan {
    pub blocks: Range<u64>,
    /// Where those blocks sit in the encrypted object, for an HTTP range request.
    pub stored: Range<u64>,
    /// Bytes to discard from the start of the first decrypted block.
    pub skip: usize,
}

/// Returns `None` if the range is empty or reaches past the end of the object.
pub fn span(data_len: u64, range: Range<u64>) -> Option<BlockSpan> {
    if range.is_empty() || range.end > data_len {
        return None;
    }
    let stored_len = stored_len(data_len)?;
    let blocks = range.start / BLOCK_DATA..range.end.div_ceil(BLOCK_DATA);
    let stored = HEADER_LEN + blocks.start * BLOCK_STORED
        ..(HEADER_LEN + blocks.end * BLOCK_STORED).min(stored_len);
    Some(BlockSpan {
        blocks,
        stored,
        skip: (range.start % BLOCK_DATA) as usize,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_object_stays_under_the_github_limit() {
        assert_eq!(stored_len(MAX_DATA), Some(2_146_467_888));
        assert_eq!(stored_len(MAX_DATA + 1), None);
        const { assert!(HEADER_LEN + MAX_BLOCKS * BLOCK_STORED < 1 << 31) };
        const { assert!(HEADER_LEN + (MAX_BLOCKS + 1) * BLOCK_STORED >= 1 << 31) };
    }

    #[test]
    fn sizes_convert_both_ways() {
        let b = BLOCK_DATA;
        for len in [0, 1, b - 1, b, b + 1, 2 * b - 1, 2 * b, 2 * b + 1, MAX_DATA] {
            assert_eq!(data_len(stored_len(len).unwrap()), Some(len));
        }
    }

    #[test]
    fn padding_hides_sizes_at_little_cost() {
        assert_eq!(padded_len(0), 0);
        assert_eq!(padded_len(1), 4096);
        assert_eq!(padded_len(MAX_DATA), MAX_DATA);
        assert_eq!(padded_len(MAX_DATA - 1), MAX_DATA);
        let mut sizes = std::collections::BTreeSet::new();
        for len in (4096..4 * BLOCK_DATA).step_by(997) {
            let padded = padded_len(len);
            assert!(padded >= len && padded as f64 <= len as f64 * 1.12, "{len}");
            sizes.insert(padded);
        }
        assert!(sizes.len() < 250, "{} distinct sizes", sizes.len());
    }

    #[test]
    fn impossible_stored_sizes_are_rejected() {
        let one_full_block = HEADER_LEN + BLOCK_STORED;
        for len in [
            0,
            63,
            64,
            79,
            one_full_block + 1,
            one_full_block + 16,
            u64::MAX,
        ] {
            assert_eq!(data_len(len), None, "{len}");
        }
    }

    #[test]
    fn spans_cover_only_the_blocks_needed() {
        let len = 3 * BLOCK_DATA + 10;
        let s = span(len, BLOCK_DATA - 1..BLOCK_DATA + 1).unwrap();
        assert_eq!(s.blocks, 0..2);
        assert_eq!(s.stored, 64..64 + 2 * BLOCK_STORED);
        assert_eq!(s.skip, (BLOCK_DATA - 1) as usize);

        let s = span(len, 3 * BLOCK_DATA + 4..len).unwrap();
        assert_eq!(s.blocks, 3..4);
        assert_eq!(s.stored, 64 + 3 * BLOCK_STORED..stored_len(len).unwrap());
        assert_eq!(s.skip, 4);

        assert_eq!(span(len, 5..5), None);
        assert_eq!(span(len, 0..len + 1), None);
    }
}
