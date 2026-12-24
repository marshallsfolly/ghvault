//! Storing files and getting them back, with a map standing in for GitHub.

mod common;

use std::{
    cell::RefCell,
    collections::BTreeMap,
    io::{self, Read},
    ops::Range,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicUsize, Ordering},
    },
};

use common::Rng;
use vault_core::{
    Error, Result,
    batch::{Batch, DiskFile, ReadSeek, Source, Stamp},
    header::VaultHeader,
    index::{Change, Entry, File, Index},
    keys::MasterKey,
    layout::{BLOCK_DATA, BLOCK_STORED},
    object::ObjectId,
    read::{self, Store},
    segment::{self, Head, Segment},
};

const MIB: usize = BLOCK_DATA as usize;

static MASTER: LazyLock<MasterKey> = LazyLock::new(|| VaultHeader::create("x").unwrap().1);

/// Assets in memory, with a record of what was fetched.
#[derive(Default)]
struct Cloud {
    assets: BTreeMap<ObjectId, Vec<u8>>,
    fetched: RefCell<Vec<Range<u64>>>,
}

impl Store for Cloud {
    fn open(&self, asset: ObjectId, range: Range<u64>) -> Result<Box<dyn Read + '_>> {
        self.fetched.borrow_mut().push(range.clone());
        let bytes = self.assets.get(&asset).ok_or(Error::Conflict)?;
        Ok(Box::new(&bytes[range.start as usize..range.end as usize]))
    }
}

impl Cloud {
    fn upload(&mut self, batch: &Batch, asset: usize) {
        let mut reader = batch.asset(&MASTER, asset).unwrap();
        let (mut chunk, mut bytes) = (Vec::new(), Vec::new());
        while reader.next_chunk(&mut chunk).unwrap() {
            bytes.extend(&chunk);
        }
        assert_eq!(bytes.len() as u64, reader.stored_len());
        self.assets.insert(reader.id(), bytes);
        let sent = reader.finish().unwrap();
        batch.complete(sent);
    }

    /// Uploads a batch and returns the index changes.
    fn store(&mut self, batch: &Batch) -> Vec<Change> {
        for asset in 0..batch.asset_count() {
            if batch.is_needed(asset) {
                self.upload(batch, asset);
            }
        }
        batch.take_changes(1)
    }

    fn read(&self, index: &Index, path: &str) -> Vec<u8> {
        let mut out = Vec::new();
        read::read_file(self, &MASTER, index, file(index, path), &mut out).unwrap();
        out
    }
}

fn file<'a>(index: &'a Index, path: &str) -> &'a File {
    match index.get(path) {
        Some(Entry::File(file)) => file,
        other => panic!("{path}: {other:?}"),
    }
}

fn apply(index: &mut Index, changes: &[Change]) {
    for change in changes {
        index.apply(change).unwrap();
    }
}

fn paths(index: &Index) -> Vec<&str> {
    index.entries().map(|(p, _)| p).collect()
}

fn stored(segments: &[Segment]) -> impl Iterator<Item = (ObjectId, &[u8])> {
    segments.iter().map(|s| (s.id, s.bytes.as_slice()))
}

/// A file in memory. `changes_after` makes its stamp change after that many
/// checks, as if it were edited during the upload.
struct Fake {
    data: Arc<Vec<u8>>,
    checks: AtomicUsize,
    changes_after: usize,
}

impl Source for Fake {
    fn stamp(&self) -> io::Result<Stamp> {
        let changed = self.checks.fetch_add(1, Ordering::Relaxed) >= self.changes_after;
        Ok(Stamp {
            size: self.data.len() as u64,
            modified: if changed { 2 } else { 1 },
        })
    }

    fn open(&self) -> io::Result<Box<dyn ReadSeek>> {
        Ok(Box::new(io::Cursor::new(self.data.to_vec())))
    }
}

fn fake(path: &str, data: &[u8], changes_after: usize) -> (String, Box<dyn Source>) {
    let source = Fake {
        data: Arc::new(data.to_vec()),
        checks: AtomicUsize::new(0),
        changes_after,
    };
    (path.to_owned(), Box::new(source))
}

fn steady(path: &str, data: &[u8]) -> (String, Box<dyn Source>) {
    fake(path, data, usize::MAX)
}

/// Stores small files in one go and returns the changes.
fn add(cloud: &mut Cloud, files: &[(&str, &[u8])]) -> Vec<Change> {
    let files = files.iter().map(|(p, d)| steady(p, d)).collect();
    cloud.store(&Batch::new(files, 4))
}

#[test]
fn files_of_all_sizes_survive_packing_across_assets() {
    let mut rng = Rng(1);
    let sizes = [0, 1, 5 * MIB + 3, 100, 0, 2 * MIB, MIB - 1, 7];
    let files: Vec<_> = (0..)
        .zip(sizes)
        .map(|(i, n)| (format!("dir/{i}"), rng.bytes(n)))
        .collect();
    let batch = Batch::new(files.iter().map(|(p, d)| steady(p, d)).collect(), 2);
    assert_eq!(batch.asset_count(), 5);

    let mut cloud = Cloud::default();
    let mut index = Index::default();
    apply(&mut index, &cloud.store(&batch));
    assert!(batch.failures().is_empty());
    assert_eq!(file(&index, "dir/2").extents.len(), 3);
    for (path, data) in &files {
        assert!(cloud.read(&index, path) == *data, "{path}");
    }
    let live: u64 = index.assets().map(|(_, a)| a.live).sum();
    assert_eq!(live, sizes.iter().sum::<usize>() as u64);
}

#[test]
fn partial_reads_match_and_fetch_only_what_they_need() {
    let mut rng = Rng(2);
    let data = rng.bytes(5 * MIB + 99);
    let mut cloud = Cloud::default();
    let mut index = Index::default();
    let files = vec![steady("pad", &rng.bytes(1000)), steady("big", &data)];
    apply(&mut index, &cloud.store(&Batch::new(files, 2)));
    let big = file(&index, "big");

    let mut ranges = vec![0..0, 0..1, big.size - 1..big.size, 0..big.size];
    for _ in 0..30 {
        let start = rng.next() % big.size;
        ranges.push(start..start + rng.next() % (big.size - start + 1));
    }
    for range in ranges {
        let mut out = Vec::new();
        read::read_range(&cloud, &MASTER, &index, big, range.clone(), &mut out).unwrap();
        assert!(
            out == data[range.start as usize..range.end as usize],
            "{range:?}"
        );
    }

    cloud.fetched.borrow_mut().clear();
    read::read_range(&cloud, &MASTER, &index, big, 10..20, &mut Vec::new()).unwrap();
    let fetched = cloud.fetched.borrow();
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0].end - fetched[0].start, BLOCK_STORED);

    let past_end = 0..big.size + 1;
    assert!(read::read_range(&cloud, &MASTER, &index, big, past_end, &mut Vec::new()).is_err());
}

#[test]
fn thousands_of_tiny_files_share_one_asset() {
    let mut rng = Rng(3);
    let files: Vec<_> = (0..5000)
        .map(|i| {
            let len = rng.next() % 200;
            (format!("notes/{i}.txt"), rng.bytes(len as usize))
        })
        .collect();
    let batch = Batch::new(files.iter().map(|(p, d)| steady(p, d)).collect(), 2047);
    assert_eq!(batch.asset_count(), 1);
    let mut cloud = Cloud::default();
    let changes = cloud.store(&batch);

    // Restore from the encrypted segments alone, as on a new computer.
    let (segments, _) = segment::append(&MASTER, None, &changes).unwrap();
    let (index, _) = segment::load(&MASTER, stored(&segments), None).unwrap();
    assert_eq!(index.entries().count(), files.len());
    for (path, data) in files.iter().step_by(250) {
        assert!(cloud.read(&index, path) == *data, "{path}");
    }
}

#[test]
fn a_batch_of_only_empty_files_uploads_nothing() {
    let mut cloud = Cloud::default();
    let changes = add(&mut cloud, &[("a", b""), ("b", b"")]);
    assert!(cloud.assets.is_empty());
    let mut index = Index::default();
    apply(&mut index, &changes);
    assert_eq!(cloud.read(&index, "a"), b"");
}

#[test]
fn a_file_that_changes_is_left_out_and_its_neighbours_are_kept() {
    let mut rng = Rng(4);
    let (before, moving, after) = (rng.bytes(1000), rng.bytes(3 * MIB), rng.bytes(2000));
    // The first check is at planning and the second at the end of asset 0.
    let batch = Batch::new(
        vec![
            steady("before", &before),
            fake("moving", &moving, 2),
            steady("after", &after),
        ],
        1,
    );
    let mut cloud = Cloud::default();
    let mut index = Index::default();
    let changes = cloud.store(&batch);
    apply(&mut index, &changes);

    assert_eq!(paths(&index), ["after", "before"]);
    assert_eq!(batch.failures().len(), 1);
    assert_eq!(batch.failures()[0].path, "moving");
    assert_eq!(cloud.read(&index, "before"), before);
    assert_eq!(cloud.read(&index, "after"), after);
    // Asset 2 held nothing but the failed file, so it was not sent.
    assert_eq!((batch.asset_count(), cloud.assets.len()), (4, 3));
}

#[test]
fn files_on_disk_are_read_and_checked() {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("disk-files");
    std::fs::create_dir_all(&dir).unwrap();
    let write = |name: &str, data: &[u8]| std::fs::write(dir.join(name), data).unwrap();
    write("kept", b"kept");
    write("shrinks", b"long enough");
    let disk = |name: &str| -> (String, Box<dyn Source>) {
        (name.to_owned(), Box::new(DiskFile(dir.join(name))))
    };
    let batch = Batch::new(
        vec![
            disk("shrinks"),
            disk("kept"),
            disk("missing"),
            ("../escape".to_owned(), disk("kept").1),
        ],
        1,
    );
    write("shrinks", b"short");

    let mut cloud = Cloud::default();
    let mut index = Index::default();
    apply(&mut index, &cloud.store(&batch));
    assert_eq!(paths(&index), ["kept"]);
    assert_eq!(cloud.read(&index, "kept"), b"kept");
    let failed: Vec<_> = batch.failures().into_iter().map(|f| f.path).collect();
    assert_eq!(failed, ["missing", "../escape", "shrinks"]);
}

#[test]
fn retries_get_new_ids_and_progress_can_be_saved_part_way() {
    let data = Rng(5).bytes(2 * MIB);
    let batch = Batch::new(vec![steady("early", b"hi"), steady("late", &data)], 1);
    let mut cloud = Cloud::default();

    let mut dropped = batch.asset(&MASTER, 0).unwrap();
    dropped.next_chunk(&mut Vec::new()).unwrap();
    let dropped_id = dropped.id();
    assert!(dropped.finish().is_err());

    let mut index = Index::default();
    cloud.upload(&batch, 0);
    assert!(!cloud.assets.contains_key(&dropped_id));
    apply(&mut index, &batch.take_changes(1));
    assert_eq!(paths(&index), ["early"]);

    cloud.upload(&batch, 2);
    apply(&mut index, &batch.take_changes(1));
    assert_eq!(paths(&index), ["early"]);

    cloud.upload(&batch, 1);
    apply(&mut index, &batch.take_changes(1));
    assert!(cloud.read(&index, "late") == data);
    assert!(batch.take_changes(1).is_empty());
}

#[test]
fn moving_replacing_and_removing_track_unused_space() {
    let mut cloud = Cloud::default();
    let mut index = Index::default();
    apply(
        &mut index,
        &add(&mut cloud, &[("a/x", b"one"), ("a/b/y", b"four")]),
    );
    let (id, asset) = index.assets().next().unwrap();
    assert_eq!((asset.len, asset.live), (4096, 7));

    let mv = |from: &str, to: &str| Change::Move {
        from: from.into(),
        to: to.into(),
    };
    index.apply(&mv("a", "z/a")).unwrap();
    assert_eq!(paths(&index), ["z/a/b/y", "z/a/x"]);
    assert_eq!(cloud.read(&index, "z/a/x"), b"one");
    for (from, to) in [
        ("z", "z/a/in"),
        ("z/a/x", "z/a/b"),
        ("gone", "new"),
        ("z", "../up"),
    ] {
        let unchanged = index.clone();
        assert!(index.apply(&mv(from, to)).is_err(), "{from} to {to}");
        assert_eq!(index, unchanged);
    }

    assert!(index.apply(&Change::DropAsset { id }).is_err());
    apply(&mut index, &add(&mut cloud, &[("z/a/x", b"new")]));
    assert_eq!(cloud.read(&index, "z/a/x"), b"new");
    assert_eq!(index.asset(id).unwrap().live, 4);
    let remove = Change::Remove {
        path: "z/a/b/y".into(),
    };
    apply(&mut index, &[remove, Change::DropAsset { id }]);
    assert_eq!(index.asset(id), None);
}

#[test]
fn segments_replay_and_snapshots_replace_them() {
    let mut cloud = Cloud::default();
    let mut index = Index::default();
    let (mut log, mut head) = (Vec::new(), None);
    for (path, data) in [("a", b"1"), ("b", b"2"), ("a", b"3")] {
        let changes = add(&mut cloud, &[(path, data)]);
        apply(&mut index, &changes);
        let (segments, newest) = segment::append(&MASTER, head, &changes).unwrap();
        log.extend(segments);
        head = Some(newest);
    }
    // Storage may list them in any order.
    let loaded = segment::load(&MASTER, stored(&log).rev_vec(), head).unwrap();
    assert_eq!(loaded, (index.clone(), head));

    let (snapshot, newest) = segment::snapshot(&MASTER, head, &index).unwrap();
    let alone = segment::load(&MASTER, stored(&snapshot), head).unwrap();
    assert_eq!(alone, (index.clone(), Some(newest)));
    // Old segments that were not cleaned up yet do no harm.
    log.extend(snapshot);
    assert_eq!(segment::load(&MASTER, stored(&log), head).unwrap(), alone);
}

trait RevVec: Iterator + Sized {
    fn rev_vec(self) -> Vec<Self::Item> {
        let mut all: Vec<_> = self.collect();
        all.reverse();
        all
    }
}
impl<I: Iterator> RevVec for I {}

#[test]
fn old_missing_or_forked_segments_are_refused() {
    let folder = |name: &str| {
        [Change::Put {
            path: name.into(),
            entry: Entry::Folder,
        }]
    };
    let (mut log, mut heads): (Vec<Segment>, Vec<Head>) = (Vec::new(), Vec::new());
    for name in ["a", "b", "c"] {
        let last = heads.last().copied();
        let (segments, head) = segment::append(&MASTER, last, &folder(name)).unwrap();
        log.extend(segments);
        heads.push(head);
    }
    let newest = Some(heads[2]);
    let old = segment::load(&MASTER, stored(&log[..2]), newest);
    assert_eq!(old, Err(Error::RolledBack));
    let empty = segment::load(&MASTER, [], newest);
    assert_eq!(empty, Err(Error::RolledBack));
    let gap = segment::load(&MASTER, stored(&log).filter(|s| s.0 != heads[1].id), None);
    assert_eq!(gap, Err(Error::Corrupt));

    let (fork, _) = segment::append(&MASTER, Some(heads[1]), &folder("d")).unwrap();
    let forked = segment::load(&MASTER, stored(&log[..2]).chain(stored(&fork)), newest);
    assert_eq!(forked, Err(Error::RolledBack));
}

/// Two computers change the same vault, and the second to save has to merge.
fn merge(base: &Index, theirs: &[Change], ours: &[Change]) -> Index {
    let mut latest = base.clone();
    apply(&mut latest, theirs);
    let adapted = latest.rebase(base, ours).unwrap();
    apply(&mut latest, &adapted);
    latest
}

#[test]
fn two_computers_saving_at_once_lose_nothing() {
    let mut cloud = Cloud::default();
    let mut base = Index::default();
    apply(
        &mut base,
        &add(&mut cloud, &[("shared.txt", b"old"), ("dir/f", b"f")]),
    );
    let put = |cloud: &mut Cloud, path: &str, data: &[u8]| add(cloud, &[(path, data)]);
    let remove = |path: &str| vec![Change::Remove { path: path.into() }];
    let mv = |from: &str, to: &str| {
        vec![Change::Move {
            from: from.into(),
            to: to.into(),
        }]
    };

    // Different files: both are simply added.
    let (a, b) = (put(&mut cloud, "a", b"A"), put(&mut cloud, "b", b"B"));
    assert_eq!(
        paths(&merge(&base, &a, &b)),
        ["a", "b", "dir/f", "shared.txt"]
    );

    // The same path: both versions are kept.
    let theirs = put(&mut cloud, "shared.txt", b"theirs");
    let ours = put(&mut cloud, "shared.txt", b"ours");
    let merged = merge(&base, &theirs, &ours);
    assert_eq!(cloud.read(&merged, "shared.txt"), b"theirs");
    assert_eq!(cloud.read(&merged, "shared (2).txt"), b"ours");

    // They changed a file that we removed: it stays.
    let merged = merge(&base, &theirs, &remove("shared.txt"));
    assert_eq!(cloud.read(&merged, "shared.txt"), b"theirs");
    // They removed a file that we replaced: ours stays.
    let merged = merge(&base, &remove("shared.txt"), &ours);
    assert!(
        paths(&merged)
            .iter()
            .any(|p| cloud.read(&merged, p) == b"ours")
    );
    // Both removed it.
    assert_eq!(
        paths(&merge(&base, &remove("dir/f"), &remove("dir/f"))),
        ["shared.txt"]
    );

    // They added to a folder that we renamed: their file moves with it.
    let theirs = put(&mut cloud, "dir/g", b"g");
    let merged = merge(&base, &theirs, &mv("dir", "new"));
    assert_eq!(paths(&merged), ["new/f", "new/g", "shared.txt"]);
    // Both renamed the same folder: theirs wins and nothing is copied.
    let merged = merge(&base, &mv("dir", "one"), &mv("dir", "two"));
    assert_eq!(paths(&merged), ["one/f", "shared.txt"]);

    // Their file has the name of our folder.
    let theirs = put(&mut cloud, "trip", b"a file");
    let ours = add(&mut cloud, &[("trip/1", b"1"), ("trip/2", b"2")]);
    let merged = merge(&base, &theirs, &ours);
    assert_eq!(
        paths(&merged),
        ["dir/f", "shared.txt", "trip", "trip (2)/1", "trip (2)/2"]
    );
    // And the other way round.
    let merged = merge(&base, &ours, &theirs);
    assert_eq!(cloud.read(&merged, "trip (2)"), b"a file");
}

#[test]
fn random_simultaneous_edits_always_merge_and_keep_new_files() {
    let mut rng = Rng(6);
    let names = ["a", "b", "a/c", "a/d", "b/c", "a/c/e"];
    let mut cloud = Cloud::default();
    for round in 0..150 {
        let mut edits = |start: &Index, count: usize, rng: &mut Rng| {
            let (mut index, mut log) = (start.clone(), Vec::new());
            for _ in 0..count {
                let mut pick = || names[rng.next() as usize % names.len()].to_owned();
                let (path, to) = (pick(), pick());
                let changes = match rng.next() % 5 {
                    0 => vec![Change::Remove { path }],
                    1 => vec![Change::Move { from: path, to }],
                    2 => vec![Change::Put {
                        path,
                        entry: Entry::Folder,
                    }],
                    _ => add(&mut cloud, &[(&path, &rng.next().to_le_bytes())]),
                };
                // Keep only edits that were possible at the time.
                let mut next = index.clone();
                if changes.iter().all(|c| next.apply(c).is_ok()) {
                    index = next;
                    log.extend(changes);
                }
            }
            (index, log)
        };
        let (base, _) = edits(&Index::default(), 4, &mut rng);
        let (theirs, their_log) = edits(&base, 5, &mut rng);
        let (ours, our_log) = edits(&base, 5, &mut rng);
        let merged = merge(&base, &their_log, &our_log);

        let contents = |index: &Index| -> Vec<Entry> {
            let files = index.entries().filter(|(_, e)| **e != Entry::Folder);
            files.map(|(_, e)| e.clone()).collect()
        };
        let (old, all) = (contents(&base), contents(&merged));
        for side in [&theirs, &ours] {
            for file in contents(side).iter().filter(|f| !old.contains(f)) {
                assert!(all.contains(file), "round {round} lost {file:?}");
            }
        }
        let (snapshot, _) = segment::snapshot(&MASTER, None, &merged).unwrap();
        let loaded = segment::load(&MASTER, stored(&snapshot), None).unwrap();
        assert_eq!(loaded.0, merged);
    }
}
