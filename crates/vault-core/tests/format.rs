//! Tests of the vault format through the public API.

mod common;

use std::sync::LazyLock;

use common::Rng;
use vault_core::{
    Error,
    header::VaultHeader,
    keys::{MasterKey, RecoveryKey},
    layout::{self, BLOCK_DATA, BLOCK_STORED, HEADER_LEN},
    object::{BLOCK_CAPACITY, Kind, ObjectId, Opener, Sealer},
};

const MIB: usize = BLOCK_DATA as usize;
const STORED: usize = BLOCK_STORED as usize;
const HEAD: usize = HEADER_LEN as usize;

/// One vault shared by the tests, because creating one is deliberately slow.
static VAULT: LazyLock<(VaultHeader, MasterKey, RecoveryKey)> =
    LazyLock::new(|| VaultHeader::create("correct horse").unwrap());

fn master() -> &'static MasterKey {
    &VAULT.1
}

fn seal(data: &[u8]) -> (ObjectId, Vec<u8>) {
    let mut sealer = Sealer::new(master(), Kind::Asset, data.len() as u64).unwrap();
    let mut out = sealer.header().to_vec();
    let mut rest = data;
    let mut block = Vec::with_capacity(BLOCK_CAPACITY);
    while let Some(len) = sealer.next_len() {
        let (now, later) = rest.split_at(len);
        rest = later;
        block.clear();
        block.extend(now);
        sealer.seal_next(&mut block).unwrap();
        out.extend(&block);
    }
    assert!(rest.is_empty());
    (sealer.id(), out)
}

fn open_as(key: &MasterKey, kind: Kind, id: ObjectId, stored: &[u8]) -> Result<Vec<u8>, Error> {
    let opener = Opener::new(key, kind, id, stored.len() as u64)?;
    let (header, body) = stored.split_at(HEAD);
    opener.check_header(header)?;
    let mut out = Vec::new();
    for (i, chunk) in body.chunks(STORED).enumerate() {
        let mut block = chunk.to_vec();
        opener.open(i as u64, &mut block)?;
        out.extend(block);
    }
    assert_eq!(out.len() as u64, opener.data_len());
    Ok(out)
}

fn open(id: ObjectId, stored: &[u8]) -> Result<Vec<u8>, Error> {
    open_as(master(), Kind::Asset, id, stored)
}

#[test]
fn round_trips_at_every_block_boundary() {
    for len in [0, 1, MIB - 1, MIB, MIB + 1, 3 * MIB, 3 * MIB + 17] {
        let data = Rng(len as u64 + 1).bytes(len);
        let (id, stored) = seal(&data);
        assert_eq!(Some(stored.len() as u64), layout::stored_len(len as u64));
        assert!(open(id, &stored).unwrap() == data, "length {len}");
    }
}

#[test]
fn sealer_rejects_wrong_block_sizes_and_oversized_objects() {
    let mut sealer = Sealer::new(master(), Kind::Asset, 10).unwrap();
    assert_eq!(sealer.seal_next(&mut vec![0; 9]), Err(Error::BadLength));
    sealer.seal_next(&mut vec![0; 10]).unwrap();
    assert_eq!(sealer.next_len(), None);
    assert_eq!(sealer.seal_next(&mut vec![]), Err(Error::BadLength));
    let too_big = Sealer::new(master(), Kind::Asset, layout::MAX_DATA + 1);
    assert_eq!(too_big.err(), Some(Error::BadLength));
}

#[test]
fn the_same_data_never_seals_the_same_way_twice() {
    let (a, b) = (seal(b"same"), seal(b"same"));
    assert_ne!(a.0, b.0);
    assert_ne!(a.1[HEAD..], b.1[HEAD..]);
}

#[test]
fn flipped_bits_are_detected() {
    let (id, stored) = seal(&Rng(7).bytes(MIB + 100));
    // Every header byte, then block starts, ends and tags.
    let spots = (0..HEAD).chain([
        HEAD,
        HEAD + MIB - 1,
        HEAD + MIB,
        HEAD + STORED - 1,
        HEAD + STORED,
        stored.len() - 1,
    ]);
    for spot in spots {
        let mut bad = stored.clone();
        bad[spot] ^= 1;
        assert!(open(id, &bad).is_err(), "byte {spot}");
    }
}

#[test]
fn moved_missing_and_truncated_blocks_are_detected() {
    let (id, stored) = seal(&Rng(8).bytes(3 * MIB));
    let block = |i: usize| HEAD + i * STORED..HEAD + (i + 1) * STORED;

    let mut swapped = stored.clone();
    swapped[block(0)].copy_from_slice(&stored[block(1)]);
    swapped[block(1)].copy_from_slice(&stored[block(0)]);
    assert_eq!(open(id, &swapped), Err(Error::Corrupt));

    // Cutting at a block boundary leaves a plausible size, so only the
    // "last block" flag can catch it.
    assert_eq!(open(id, &stored[..block(2).start]), Err(Error::Corrupt));

    let mut missing = stored.clone();
    missing.drain(block(1));
    assert_eq!(open(id, &missing), Err(Error::Corrupt));

    assert!(open(id, &stored[..stored.len() - 1]).is_err());
}

#[test]
fn objects_cannot_stand_in_for_each_other() {
    let (a, stored_a) = seal(b"first");
    let (b, stored_b) = seal(b"other");
    assert_eq!(open(a, &stored_b), Err(Error::Corrupt));

    // Even with a matching header, the block belongs to another object.
    let mut forged = stored_a.clone();
    forged[HEAD..].copy_from_slice(&stored_b[HEAD..]);
    assert_eq!(open(a, &forged), Err(Error::Corrupt));
    assert_eq!(open(b, &stored_b).unwrap(), b"other");

    let as_index = Opener::new(master(), Kind::Index, a, stored_a.len() as u64).unwrap();
    let mut block = stored_a[HEAD..].to_vec();
    assert_eq!(as_index.open(0, &mut block), Err(Error::Corrupt));
}

#[test]
fn random_ranges_match_the_original() {
    let mut rng = Rng(9);
    let data = rng.bytes(4 * MIB + 12_345);
    let len = data.len() as u64;
    let (id, stored) = seal(&data);
    let opener = Opener::new(master(), Kind::Asset, id, stored.len() as u64).unwrap();
    for _ in 0..40 {
        let start = rng.next() % len;
        let end = start + 1 + rng.next() % (len - start);
        let span = layout::span(len, start..end).unwrap();
        let fetched = &stored[span.stored.start as usize..span.stored.end as usize];
        let mut plain = Vec::new();
        for (index, chunk) in span.blocks.zip(fetched.chunks(STORED)) {
            let mut block = chunk.to_vec();
            opener.open(index, &mut block).unwrap();
            plain.extend(block);
        }
        let got = &plain[span.skip..][..(end - start) as usize];
        assert!(got == &data[start as usize..end as usize], "{start}..{end}");
    }
}

#[test]
fn both_keys_unlock_and_wrong_ones_fail() {
    let (header, _, recovery) = &*VAULT;
    let (id, stored) = seal(b"hello");
    let header = VaultHeader::from_json(header.to_json().as_bytes()).unwrap();

    let by_passphrase = header.unlock("correct horse").unwrap();
    let by_recovery = header.unlock_with_recovery_key(recovery).unwrap();
    for key in [&by_passphrase, &by_recovery] {
        assert_eq!(open_as(key, Kind::Asset, id, &stored).unwrap(), b"hello");
    }

    assert_eq!(header.unlock("Correct horse").err(), Some(Error::WrongKey));
    let wrong = RecoveryKey::from_bytes([1; 32]);
    assert_eq!(
        header.unlock_with_recovery_key(&wrong).err(),
        Some(Error::WrongKey)
    );
}

#[test]
fn recovery_keys_can_be_written_down_and_typed_back() {
    let text = VAULT.2.to_text();
    assert_eq!(text.len(), 69);
    let sloppy = text
        .to_lowercase()
        .replace('-', " ")
        .replace('0', "o")
        .replace('1', "l");
    for typed in [text.as_str(), &sloppy] {
        let key = RecoveryKey::from_text(typed).unwrap();
        assert_eq!(key.as_bytes(), VAULT.2.as_bytes());
    }
    // Any one wrong character is noticed, as is one missing or added.
    for (i, c) in text.char_indices().filter(|(_, c)| *c != '-') {
        let mut wrong = text.to_string();
        wrong.replace_range(i..=i, if c == 'Z' { "Y" } else { "Z" });
        assert!(RecoveryKey::from_text(&wrong).is_none(), "{i}");
    }
    assert!(RecoveryKey::from_text(&text[1..]).is_none());
    assert!(RecoveryKey::from_text(&format!("{}0", *text)).is_none());
    assert!(RecoveryKey::from_text("").is_none());
}

#[test]
fn changing_the_passphrase_keeps_data_readable() {
    let (header, master, recovery) = &*VAULT;
    let (id, stored) = seal(b"still here");
    let mut header = header.clone();
    header.set_passphrase(master, "new one").unwrap();

    assert_eq!(header.unlock("correct horse").err(), Some(Error::WrongKey));
    let key = header.unlock("new one").unwrap();
    assert_eq!(
        open_as(&key, Kind::Asset, id, &stored).unwrap(),
        b"still here"
    );
    let key = header.unlock_with_recovery_key(recovery).unwrap();
    assert_eq!(
        open_as(&key, Kind::Asset, id, &stored).unwrap(),
        b"still here"
    );
}

#[test]
fn accented_passphrases_work_however_they_are_stored() {
    let mut header = VAULT.0.clone();
    header.set_passphrase(master(), "caf\u{e9}").unwrap();
    assert!(header.unlock("cafe\u{301}").is_ok());
    assert!(header.unlock("cafe").is_err());
}

#[test]
fn hostile_or_newer_vault_headers_are_refused() {
    let json = VAULT.0.to_json();
    let edit = |from: &str, to: &str| {
        assert!(json.contains(from));
        VaultHeader::from_json(json.replace(from, to).as_bytes())
    };
    assert_eq!(
        edit("\"version\": 1", "\"version\": 2"),
        Err(Error::UnsupportedVersion(2))
    );
    let greedy = edit("\"memory_kib\": 65536", "\"memory_kib\": 4000000000").unwrap();
    assert!(matches!(greedy.unlock("x"), Err(Error::BadHeader(_))));
    assert!(VaultHeader::from_json(b"{}").is_err());
}

const SAMPLE_PASSPHRASE: &str = "sample vault passphrase";

fn sample_path(name: &str) -> std::path::PathBuf {
    [env!("CARGO_MANIFEST_DIR"), "tests/data", name]
        .iter()
        .collect()
}

/// If this fails, the change breaks every existing vault.
#[test]
fn sample_vault_from_version_1_still_opens() {
    let read = |name| std::fs::read(sample_path(name)).unwrap();
    let header = VaultHeader::from_json(&read("v1-vault.json")).unwrap();
    let recovery = RecoveryKey::from_bytes(read("v1-recovery.bin").try_into().unwrap());
    let id = ObjectId::parse(std::str::from_utf8(&read("v1-asset-id.txt")).unwrap()).unwrap();
    for key in [
        header.unlock(SAMPLE_PASSPHRASE).unwrap(),
        header.unlock_with_recovery_key(&recovery).unwrap(),
    ] {
        let plain = open_as(&key, Kind::Asset, id, &read("v1-asset.bin")).unwrap();
        assert!(plain == Rng(2026).bytes(3000));
    }
}

/// Wrote the sample vault above. It refuses to replace existing files.
#[test]
#[ignore = "only run by hand, once per format version"]
fn write_sample_vault() {
    let write = |name: &str, bytes: &[u8]| {
        use std::io::Write;
        let mut file = std::fs::File::create_new(sample_path(name)).unwrap();
        file.write_all(bytes).unwrap();
    };
    let (header, master, recovery) = VaultHeader::create(SAMPLE_PASSPHRASE).unwrap();
    let mut data = Rng(2026).bytes(3000);
    let mut sealer = Sealer::new(&master, Kind::Asset, 3000).unwrap();
    sealer.seal_next(&mut data).unwrap();
    write("v1-vault.json", header.to_json().as_bytes());
    write("v1-recovery.bin", recovery.as_bytes());
    write("v1-asset-id.txt", sealer.id().to_string().as_bytes());
    write(
        "v1-asset.bin",
        &[sealer.header().as_slice(), &data].concat(),
    );
}
